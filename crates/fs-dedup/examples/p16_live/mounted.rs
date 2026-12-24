use super::*;
use crate::{engine::Engine, files::identity};
use fs_dedup::DedupStore;
use fs_winfsp::{
    abi::VolumeInfo,
    loader::default_library,
    mounted::{mount_serving_with_options, MountOptions},
};
use std::{
    io::{self, BufRead, Write},
    time::Instant,
};
type Gc = Option<std::thread::JoinHandle<std::result::Result<(), String>>>;
fn drain(job: &mut Gc) -> std::result::Result<(), String> {
    if let Some(j) = job.take() {
        j.join().map_err(|_| "collector panic".to_owned())??;
    }
    Ok(())
}
pub fn mount(dir: &Path, mode: &str) -> Result {
    let point = dir.join("mnt");
    let store = dir.join("fixture");
    let mut live = None;
    let backend: DynOps = if mode == "v2" {
        let api = DedupWorkspaceBackend::open_resident(&store, "main", 64 << 20)?;
        api.mkdir(&VPath::new(b"/main")).unwrap();
        Box::new(api)
    } else if mode == "p16" {
        let api = Arc::new(Engine::new(dir)?);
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
            let mut tree = api.meta.tree.write().unwrap();
            tree.base = Some(base);
            tree.bind_pack(source.file_id, source.size).unwrap();
        }
        api.flush().unwrap();
        live = Some(api.clone());
        Box::new(api)
    } else {
        return Err("unknown mount mode".into());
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
    let mut job: Gc = None;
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
                    "clone-dir" | "fork" if live.is_some() => {
                        let api = live.as_ref().unwrap();
                        let (source, dest, name) = if cmd == "fork" {
                            (identity(1, 0), 0, "copy")
                        } else {
                            let lookup =
                                |p| api.open_dir(&VPath::new(p)).map_err(|e| format!("{e:?}"));
                            (
                                lookup(b"/main/assets")?,
                                lookup(b"/main/snapshots")?,
                                "snapshot",
                            )
                        };
                        let stats = api
                            .copy(source, dest, name.as_bytes(), crate::copy::progress_bar())
                            .map_err(|e| format!("{e:?}"))?;
                        eprintln!("{}", serde_json::json!({"copy": stats}));
                    }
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
                        let api = live.as_ref().unwrap().clone();
                        api.retire(cmd == "retire-dir")
                            .map_err(|e| format!("{e:?}"))?;
                        drop(admission);
                        let mut prior = job.take();
                        job = Some(std::thread::spawn(move || {
                            drain(&mut prior)?;
                            let gc = Instant::now();
                            let removed = api.collect().map_err(|e| format!("{e:?}"))?;
                            eprintln!(
                                "{}",
                                serde_json::json!({
                                    "gc_ms": gc.elapsed().as_secs_f64() * 1000.,
                                    "objects": removed
                                })
                            );
                            Ok(())
                        }));
                    }
                    "collect" if live.is_some() => drain(&mut job)?,
                    "flush" => shared.flush().map_err(|e| format!("{e:?}"))?,
                    _ => return Err("unexpected command".into()),
                }
                println!("{}", start.elapsed().as_secs_f64() * 1000.);
                io::stdout().flush().unwrap();
            }
            Ok(())
        },
    )
    .map_err(|e| format!("{e:?}"))?;
    drain(&mut job)?;
    shared.flush().map_err(|e| format!("{e:?}"))?;
    if let Some(api) = &live {
        api.collect().map_err(|e| format!("{e:?}"))?;
    }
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
    if mode == "p16" {
        verify::reopen(dir)?;
    }
    {
        let root = store;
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
