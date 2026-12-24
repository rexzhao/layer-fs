//! Isolated P16 experiment. P15-J is imported read-only for the control and
//! its directory B+Tree. Every command requires a fresh absolute directory.
#[allow(dead_code)]
#[path = "../p15_live/blocks.rs"]
mod blocks;
mod copy;
mod direct;
#[path = "../p15_live/disk.rs"]
mod disk;
mod engine;
#[path = "../p15_live/files.rs"]
mod files;
#[allow(dead_code)]
#[path = "../p3_probe/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "../p15_live/live.rs"]
mod live;
mod meter;
mod mounted;
#[path = "../p15_live/pages.rs"]
mod pages;
mod scale;
mod verify;
use fs_dedup::DedupWorkspaceBackend;
use fs_winfsp::ops::{DynOps, Path as VPath, WorkspaceOps};
use std::{env, fs, path::Path, sync::Arc};
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
fn main() -> Result {
    let args: Vec<_> = env::args().skip(1).collect();
    let [cmd, dir, mode] = args.as_slice() else {
        return Err(
            "direct|nosync|mount|tiers|million NEW_ABSOLUTE_DIR v2|p16|j8|j8-nockpt".into(),
        );
    };
    let dir = Path::new(dir);
    if !dir.is_absolute() {
        return Err("absolute scratch directory required".into());
    }
    fs::create_dir(dir)?;
    let store = dir.join("fixture");
    let wide = cmd == "million";
    let width = if wide { 1_000_000 } else { 2048 };
    fixture::generate_wide(&store, 2 * width, width)?;
    if wide || cmd == "tiers" {
        return scale::run(dir, mode, wide);
    }
    if cmd == "mount" {
        return mounted::mount(dir, mode);
    }
    let api: DynOps = match mode.as_str() {
        "p16" => Box::new(engine::Engine::new(dir)?),
        "v2" => {
            let v = DedupWorkspaceBackend::open_resident(&store, "main", 64 << 20)?;
            v.mkdir(&VPath::new(b"/main")).unwrap();
            Box::new(v)
        }
        "j8" | "j8-nockpt" => {
            let j = live::Live::new(&dir.join("j.db"), 8192)?;
            if mode == "j8-nockpt" {
                j.db.lock()
                    .unwrap()
                    .execute_batch("PRAGMA wal_autocheckpoint=0")?;
            }
            Box::new(j)
        }
        _ => return Err("unknown mode".into()),
    };
    let shared = Arc::new(api);
    match cmd.as_str() {
        "direct" => direct::run(&shared, mode, 512),
        "nosync" => direct::run(&shared, mode, 16384),
        _ => return Err("unknown experiment".into()),
    }
    shared.flush().unwrap();
    drop(shared);
    if mode == "p16" {
        verify::reopen(dir)?;
    }
    if mode.starts_with('j') {
        disk::recover(&dir.join("j.db"))?.1.check_files();
    }
    Ok(())
}
