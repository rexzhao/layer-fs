//! Matched store-internal copy/delete benchmarks, outside WinFsp.
use super::*;
use crate::{engine::Engine, files::identity};
use fs_semantics::disposition::Disposition;
use fs_winfsp::ops::Kind;
use std::time::Instant;
fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.
}

pub fn run(dir: &Path, mode: &str, wide: bool) -> Result {
    let root = dir.join("fixture");
    let base = Arc::new(DedupWorkspaceBackend::open_resident(
        &root,
        "main",
        64 << 20,
    )?);
    let live = match mode {
        "p16" => Some(Engine::new(dir)?),
        "v2" => None,
        _ => return Err("v2 or p16 required".into()),
    };
    let api: &dyn WorkspaceOps = match &live {
        Some(e) => e,
        None => base.as_ref(),
    };
    let dest = if live.is_some() {
        api.mkdir(&VPath::new(b"/main/snapshots")).unwrap()
    } else {
        0
    };
    let mut cases = vec![
        ("slab", 1024, 16384),
        ("medium", 16, 4 << 20),
        ("large", 1, 1 << 30),
        ("sparse", 1, 256 << 20),
    ];
    if wide {
        cases = vec![("Dir_00000001", 0, 0)];
    }
    let mut buf = vec![0; 1 << 20];
    blake3::Hasher::new()
        .update(b"p16")
        .finalize_xof()
        .fill(&mut buf);
    for (name, count, len) in cases {
        let source = if live.is_some() {
            format!("/main/{name}")
        } else {
            format!("/{name}")
        };
        let target = if live.is_some() {
            "/main/snapshots/snapshot"
        } else {
            "/tmpcopy"
        };
        let src = if wide {
            let base_dir = base.open_dir(&VPath::new(b"/Dir_00000001")).unwrap();
            if let Some(e) = &live {
                let mut t = e.meta.tree.write().unwrap();
                t.base = Some(base.clone());
                let src = t
                    .create(identity(1, 0), name.as_bytes(), Kind::Directory)
                    .unwrap()
                    .file_id;
                let contents = base.read_dir_with_info(base_dir).unwrap();
                assert_eq!(contents.len(), 1_000_000);
                for (key, n) in contents {
                    assert_eq!(n.kind, Kind::File);
                    let mut file = t.create(src, &key, Kind::File).unwrap();
                    file.size = n.size;
                    t.save_info(&file);
                    let mut binding = vec![3];
                    binding.extend((file.file_id as u32).to_be_bytes());
                    let mut v = n.file_id.to_be_bytes().to_vec();
                    v.extend(n.size.to_be_bytes());
                    t.put(files::branch(file.file_id), binding, Some(v));
                    if t.dirty.len() > 512 {
                        e.meta.persist(&mut t).unwrap();
                    }
                }
                src
            } else {
                base_dir
            }
        } else {
            let src = api.mkdir(&VPath::new(source.as_bytes())).unwrap();
            for i in 0..count {
                let id = api
                    .create_or_open(
                        &VPath::new(format!("{source}/f{i}").as_bytes()),
                        Disposition::Create,
                    )
                    .unwrap()
                    .file_id;
                if name == "sparse" {
                    api.set_size(id, len).unwrap();
                    api.write(id, len - 4096, &buf[..4096]).unwrap();
                } else {
                    let mut off = 0;
                    while off < len {
                        let take = buf.len().min((len - off) as usize);
                        assert_eq!(api.write(id, off, &buf[..take]).unwrap(), take);
                        off += take as u64;
                    }
                }
            }
            src
        };
        api.flush().unwrap();
        for round in 0..if wide && live.is_none() { 1 } else { 3 } {
            let start = Instant::now();
            let bytes = if let Some(e) = &live {
                e.copy(src, dest, b"snapshot", crate::copy::progress_bar())
                    .unwrap()
                    .bytes
            } else {
                let result = base.copy_tree(name, "tmpcopy", Default::default())?;
                assert!(result.errors.is_empty());
                if wide {
                    assert_eq!(result.chunk_files, 1_000_000);
                }
                result.overlay_bytes
            };
            let copy_ms = ms(start);
            api.flush().unwrap();
            let synced_ms = ms(start);
            assert_eq!(bytes, len * count);
            let key = if wide {
                "资源_0000000000_MixedCase.asset"
            } else {
                "f0"
            };
            let lookup = |dir: &str| {
                api.lookup_info(&VPath::new(format!("{dir}/{key}").as_bytes()))
                    .unwrap()
            };
            let (a, b) = (lookup(&source), lookup(target));
            assert_ne!(a.file_id, b.file_id);
            assert_eq!(a.size, b.size);
            for pos in [0, a.size / 2, a.size - 4096] {
                assert_eq!(
                    api.read(a.file_id, pos, 4096).unwrap(),
                    api.read(b.file_id, pos, 4096).unwrap()
                );
            }
            if !wide {
                let before = api.read(a.file_id, 1, 4096).unwrap();
                api.write(b.file_id, 1, &[3; 4096]).unwrap();
                api.flush_file(b.file_id).unwrap();
                assert_eq!(api.read(a.file_id, 1, 4096).unwrap(), before);
                assert_eq!(api.read(b.file_id, 1, 4096).unwrap(), [3; 4096]);
            }
            let start = Instant::now();
            if let Some(e) = &live {
                e.retire(true).unwrap();
            } else {
                base.remove_tree("tmpcopy", |_| false)?;
            }
            let delete_ms = ms(start);
            assert!(api.lookup_info(&VPath::new(target.as_bytes())).is_err());
            let start = Instant::now();
            let gc_ms = if let Some(e) = &live {
                assert_eq!(e.collect().unwrap(), count as usize);
                ms(start)
            } else {
                0.
            };
            println!(
                "{}",
                serde_json::json!({"mode":mode,"name":name,"round":round,"files":if wide{1000000}else{count},
                "bytes":bytes,"copy_ms":copy_ms,"synced_ms":synced_ms,"delete_ms":delete_ms,"gc_ms":gc_ms})
            );
        }
    }
    drop(live);
    drop(base);
    if mode == "p16" {
        verify::reopen(dir)?;
    }
    let store = fs_dedup::DedupStore::open(&root)?;
    let ck = store.fsck_with_options(false, true)?;
    assert_eq!(
        ck.missing_chunks
            + ck.mismatched_refcounts
            + ck.orphan_chunks
            + ck.pack_accounting_diffs
            + ck.corrupt_chunks,
        0
    );
    Ok(())
}
