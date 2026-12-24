//! P15-F..J isolated prototype. Every invocation creates a new disposable directory.
mod blocks;
mod disk;
mod files;
#[allow(dead_code)]
#[path = "../p3_probe/fixture.rs"]
mod fixture;
mod live;
mod pages;

use files::identity;
use fs_dedup::{DedupStore, DedupWorkspaceBackend};
use fs_winfsp::{
    abi::VolumeInfo,
    loader::default_library,
    mounted::{mount_serving_with_options, MountOptions},
    ops::{DynOps, Kind, Path as VPath, WorkspaceOps},
};
use live::Live;
use serde_json::json;
use std::{
    env, fs,
    io::{self, BufRead, Write},
    path::Path,
    sync::Arc,
    time::Instant,
};
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn main() -> Result {
    let args: Vec<_> = env::args().skip(1).collect();
    let [cmd, dir, mode] = args.as_slice() else {
        return Err("mount|scale NEW_ABSOLUTE_DIR v2|4|8".into());
    };
    let dir = Path::new(dir);
    if !dir.is_absolute() || !matches!(mode.as_str(), "v2" | "4" | "8") {
        return Err("bad arguments".into());
    }
    fs::create_dir(dir)?;
    match cmd.as_str() {
        "mount" => mount(dir, mode),
        "scale" if mode != "v2" => scale(dir, mode.parse::<usize>()? * 1024),
        _ => Err("bad experiment".into()),
    }
}
fn mount(dir: &Path, mode: &str) -> Result {
    let point = dir.join("mnt");
    let file = dir.join("live.db");
    let store = dir.join("v2");
    fixture::generate_wide(&store, 4096, 2048)?;
    let mut live = None;
    let backend: DynOps = if mode == "v2" {
        let api = DedupWorkspaceBackend::open_resident(&store, "main", 64 << 20)?;
        api.mkdir(&VPath::new(b"/main")).unwrap();
        Box::new(api)
    } else {
        let api = Arc::new(Live::new(&file, mode.parse::<usize>()? * 1024)?);
        let base = Arc::new(DedupWorkspaceBackend::open_resident(
            &store,
            "main",
            64 << 20,
        )?);
        let source = base
            .lookup_info(&VPath::new(
                "/Dir_00000001/资源_0000000000_MixedCase.asset".as_bytes(),
            ))
            .unwrap();
        {
            let mut tree = api.tree.write().unwrap();
            tree.base = Some(base);
            tree.bind_pack(source.file_id, source.size).unwrap();
        }
        api.flush().unwrap();
        live = Some(api.clone());
        Box::new(api)
    };
    let shared = Arc::new(backend);
    let opts = MountOptions {
        file_info_timeout_ms: 0,
        post_cleanup_when_modified_only: true,
        ..Default::default()
    };
    let volume = VolumeInfo {
        total_size: 8 << 30,
        free_size: 4 << 30,
        volume_label_length: 0,
        volume_label: [0; 32],
    };
    assert!(point.symlink_metadata().is_err());
    let status = mount_serving_with_options(
        &default_library(),
        &point,
        Box::new(shared.clone()),
        volume,
        None,
        &opts,
        |mounted| {
            println!("ready");
            io::stdout().flush().unwrap();
            for cmd in io::stdin().lock().lines() {
                let cmd = cmd.map_err(|e| e.to_string())?;
                let start = Instant::now();
                match cmd.as_str() {
                    "quit" => break,
                    "clone-dir" if live.is_some() => live
                        .as_ref()
                        .unwrap()
                        .clone_subtree()
                        .map_err(|e| format!("{e:?}"))?,
                    "retire" | "retire-dir" if live.is_some() => {
                        use fs_winfsp::admission::{Quiesce, QuiesceKind};
                        let adapter = mounted.adapter();
                        let admission = adapter
                            .quiesce(QuiesceKind::Restore, std::time::Duration::from_secs(1));
                        if !matches!(admission, Quiesce::Quiesced(_)) || mounted.open_handles() != 0
                        {
                            println!("-1");
                            io::stdout().flush().unwrap();
                            continue;
                        }
                        live.as_ref()
                            .unwrap()
                            .retire_copy(cmd == "retire-dir")
                            .map_err(|e| format!("{e:?}"))?;
                    }
                    "collect" if live.is_some() => {
                        while live
                            .as_ref()
                            .unwrap()
                            .gc_batch()
                            .map_err(|e| format!("{e:?}"))?
                            > 0
                        {
                            std::thread::yield_now();
                        }
                    }
                    "fork" => {
                        live.as_ref()
                            .unwrap()
                            .fork(1, b"copy")
                            .map_err(|e| format!("{e:?}"))?;
                    }
                    "flush" => shared.flush().map_err(|e| format!("{e:?}"))?,
                    _ => return Err("unexpected command".into()),
                }
                println!("{}", ms(start));
                io::stdout().flush().unwrap();
            }
            Ok(())
        },
    )
    .map_err(|e| format!("{e:?}"))?;
    shared.flush().map_err(|e| format!("{e:?}"))?;
    drop(shared);
    drop(live);
    if !status.looked_like_a_mount
        || !status.released_after_delete
        || [
            status.create,
            status.mount,
            status.start,
            status.unmount,
            status.dispatcher_result,
        ]
        .iter()
        .any(|&x| x != 0)
    {
        return Err(format!("{status:?}").into());
    }
    if mode != "v2" {
        let (db, t) = disk::recover(&file)?;
        assert_eq!(
            db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        t.check_files();
        eprintln!("cache (entries, misses) {:?}", t.payloads.stats());
    }
    {
        let root = dir.join("v2");
        let db = DedupStore::open(&root)?;
        let ck = db.fsck_with_options(false, true)?;
        assert_eq!(
            ck.missing_chunks
                + ck.mismatched_refcounts
                + ck.orphan_chunks
                + ck.pack_accounting_diffs
                + ck.corrupt_chunks,
            0
        );
        drop(db);
        DedupStore::verify_stats_readonly(&root)?;
    }
    println!("verified");
    Ok(())
}

fn scale(dir: &Path, size: usize) -> Result {
    let path = dir.join("live.db");
    let api = Live::new(&path, size)?;
    let mut t = api.tree.write().unwrap();
    let start = Instant::now();
    let root = identity(1, 0);
    let project = t.create(root, b"project", Kind::Directory).unwrap().file_id;
    let dest = t.create(root, b"target", Kind::Directory).unwrap().file_id;
    let mut parent = 0;
    let mut sample = 0;
    let mut touched = vec![];
    for i in 0..1_000_000 {
        if i % 48 == 0 {
            parent = t
                .create(project, format!("Dir{i:07}").as_bytes(), Kind::Directory)
                .unwrap()
                .file_id;
        }
        let id = t
            .create(
                parent,
                format!("Asset{i:07}.prefab.meta").as_bytes(),
                Kind::File,
            )
            .unwrap()
            .file_id;
        if i == 0 {
            sample = id;
        }
        if i % 100 == 0 {
            if i > 0 && touched.len() < 900 {
                touched.push(id);
            }
            t.write_at(id, 0, &[17; 4096]).unwrap();
        }
        if t.dirty.len() >= 128 || t.staged.len() >= blocks::WATERMARK {
            api.persist(&mut t).unwrap();
        }
    }
    api.persist(&mut t).unwrap();
    let load = ms(start);
    t.check();
    let pages = t.pages.len();
    let bytes: i64 = api.db.lock().unwrap().query_row(
        "SELECT page_count*page_size FROM pragma_page_count, pragma_page_size",
        [],
        |r| r.get(0),
    )?;
    let mut clone = Vec::new();
    let mut remove = Vec::new();
    for i in 0..100 {
        let name = format!("clone{i}");
        let start = Instant::now();
        let copy = t.clone_dir(project, dest, name.as_bytes()).unwrap();
        api.persist(&mut t).unwrap();
        clone.push(ms(start));
        assert_eq!(t.pages.len(), pages);
        let start = Instant::now();
        t.remove(dest, name.as_bytes(), copy, true).unwrap();
        api.persist(&mut t).unwrap();
        remove.push(ms(start));
    }
    clone.sort_by(f64::total_cmp);
    remove.sort_by(f64::total_cmp);
    for i in 0..1000 {
        t.write_at(sample, 0, &[i as u8; 4096]).unwrap();
    }
    let dirty = t.dirty.len();
    drop(t);
    let start = Instant::now();
    api.fork(1, b"written").unwrap();
    let dirty_ms = ms(start);
    let mut t = api.tree.write().unwrap();
    let begin = t.pages.len();
    t.write_at(sample, 4095, &[42]).unwrap();
    let detached = t.pages.len() - begin;
    api.persist(&mut t).unwrap();
    drop(t);
    let start = Instant::now();
    for id in touched {
        api.write(id, 0, &[99; 4096]).unwrap();
    }
    let spread_writes_ms = ms(start);
    let spread = api.tree.read().unwrap().dirty.len();
    let start = Instant::now();
    api.fork(1, b"spread").unwrap();
    let spread_ms = ms(start);
    drop(api);
    let start = Instant::now();
    let (mut c, mut t) = disk::recover(&path)?;
    let reopen = ms(start);
    t.check_files();
    let mut v = [0];
    let mut other = identity(2, 0);
    for name in ["project", "Dir0000000", "Asset0000000.prefab.meta"] {
        other = t.child(other, name.as_bytes()).unwrap().0;
    }
    t.read_at(other, 4095, &mut v).unwrap();
    assert_eq!(v, [231]);
    t.read_at(sample, 4095, &mut v).unwrap();
    assert_eq!(v, [42]);
    t.unlink(3);
    disk::save(&mut c, &mut t)?;
    let start = Instant::now();
    t.unlink(1);
    t.unlink(2);
    disk::save(&mut c, &mut t)?;
    let last = ms(start);
    let start = Instant::now();
    let mut batches = 0;
    while t.collect(256) > 0 {
        disk::save(&mut c, &mut t)?;
        batches += 1;
    }
    let gc = ms(start);
    drop(c);
    let (_, t) = disk::recover(&path)?;
    assert!(t.pages.is_empty() && t.heads.is_empty());
    println!(
        "{}",
        json!({"page":size,"build_ms":load,"db_bytes":bytes,"pages":pages,"clone_p50":clone[49],"clone_p99":clone[98],
 "delete_p50":remove[49],"delete_p99":remove[98],"coalesced":dirty,"dirty_fork":dirty_ms,"first_write_pages":detached,"reload_ms":reopen,
 "spread_writes_ms":spread_writes_ms,"spread_dirty":spread,"spread_ms":spread_ms,"last_two_delete_ms":last,"gc_ms":gc,"gc_batches":batches})
    );
    Ok(())
}
#[cfg(test)]
mod stress {
    use super::*;

    #[test]
    fn fork_chain_with_sparse_rewrites_and_restart() -> Result {
        for size in [4096, 8192] {
            let path =
                std::env::temp_dir().join(format!("p15-random-{}-{size}.db", std::process::id()));
            let (mut db, mut t) = disk::new(&path, size)?;
            let id = t
                .create(identity(1, 0), b"random", Kind::File)
                .unwrap()
                .file_id;
            let mut seed = 41u64;
            let mut next = || {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (seed >> 32) as usize
            };
            let mut model = vec![Vec::new()];
            for step in 0..3000 {
                let b = model.len() as u32;
                let current = identity(b, id as u32);
                let bytes = model.last_mut().unwrap();
                match step % 30 {
                    0 => {
                        let copy = bytes.clone();
                        assert_eq!(t.fork(b, format!("copy{step}").as_bytes()), b + 1);
                        model.push(copy);
                    }
                    2 | 8 | 14 | 19 | 23 => {
                        let len = next() % 65536;
                        bytes.resize(len, 0);
                        t.resize(current, len as u64).unwrap();
                    }
                    _ => {
                        let offset = next() % 65536;
                        let data = vec![next() as u8; 1 + next() % 12000];
                        let end = offset + data.len();
                        bytes.resize(bytes.len().max(end), 0);
                        bytes[offset..end].copy_from_slice(&data);
                        t.write_at(current, offset as u64, &data).unwrap();
                    }
                }
                t.collect(7);
                if step % 100 == 0 {
                    disk::save(&mut db, &mut t)?;
                }
            }
            disk::save(&mut db, &mut t)?;
            drop(t);
            drop(db);
            let (mut db, mut t) = disk::recover(&path)?;
            t.check_files();
            for (i, bytes) in model.into_iter().enumerate() {
                let b = 1 + i as u32;
                let file = identity(b, id as u32);
                let mut actual = vec![255; bytes.len() + 1];
                assert_eq!(t.read_at(file, 0, &mut actual).unwrap(), bytes.len());
                assert_eq!(actual[..bytes.len()], bytes);
                t.unlink(b);
                t.collect(11);
            }
            t.collect(usize::MAX);
            disk::save(&mut db, &mut t)?;
            drop(t);
            drop(db);
            let (db, t) = disk::recover(&path)?;
            assert!(t.pages.is_empty());
            drop(t);
            drop(db);
            fs::remove_file(path.with_extension("blocks"))?;
            fs::remove_file(path)?;
        }
        Ok(())
    }

    #[test]
    fn bad_page_rejected_on_reopen() -> Result {
        let path = std::env::temp_dir().join(format!("p15-page-{}.db", std::process::id()));
        let (db, _) = disk::new(&path, 8192)?;
        assert_eq!(db.execute("UPDATE pages SET hash=zeroblob(32)", [])?, 1);
        drop(db);
        assert!(disk::recover(&path).is_err());
        fs::remove_file(path.with_extension("blocks"))?;
        fs::remove_file(path)?;
        Ok(())
    }
}
