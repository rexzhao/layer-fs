//! End-to-end tests for `fs-dedup`:
//! 1. All 6 `fs_winfsp::scenarios` WinFsp backend contract tests.
//! 2. Parallel `import_dir` with cross-workspace dedup, Windows `nul` + >280-char long path,
//!    and automatic hot-DB overlay pinning (`ArtifactDB`, `wc.db`).
//! 3. Instant CoW `clone_workspace`, CoW write isolation, background cold-file `dedup_workspace`
//!    with busy-handle safety, and pack `gc` reclamation.
//! 4. Live Windows WinFsp mount, real OS file read/write, and named-pipe `umount`.

use fs_dedup::{Codec, DedupStore, DedupWorkspaceBackend, StoreConfig};
use fs_semantics::disposition::Disposition;
use fs_winfsp::ops::{Path as OpsPath, WorkspaceOps};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fs-dedup-test-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn dedup_backend_satisfies_all_winfsp_contract_scenarios() {
    let run_one = |label: &str, f: fn(&DedupWorkspaceBackend)| {
        let tmp = TempDir::new(label);
        let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
        store.create_workspace("ws").unwrap();
        let backend = DedupWorkspaceBackend::open(store, "ws").unwrap();
        f(&backend);
    };

    run_one("rename", fs_winfsp::scenarios::scenario_identity_across_rename::<DedupWorkspaceBackend>);
    run_one(
        "supersede",
        fs_winfsp::scenarios::scenario_supersede_truncates_in_place::<DedupWorkspaceBackend>,
    );
    run_one("removal", fs_winfsp::scenarios::scenario_removal_cases::<DedupWorkspaceBackend>);
    run_one("readdir", fs_winfsp::scenarios::scenario_read_dir_by_id::<DedupWorkspaceBackend>);
    run_one(
        "nonempty",
        fs_winfsp::scenarios::scenario_remove_non_empty_directory::<DedupWorkspaceBackend>,
    );
    run_one("case", fs_winfsp::scenarios::scenario_case_insensitive_names::<DedupWorkspaceBackend>);
}

#[test]
fn import_cross_workspace_dedup_cow_clone_background_dedup_and_gc() {
    let tmp = TempDir::new("full_lifecycle");
    let src1 = tmp.0.join("src1");
    let src2 = tmp.0.join("src2");
    std::fs::create_dir_all(src1.join("Assets")).unwrap();
    std::fs::create_dir_all(src1.join("Library")).unwrap();
    std::fs::create_dir_all(src1.join(".svn")).unwrap();
    std::fs::create_dir_all(src2.join("Assets")).unwrap();
    std::fs::create_dir_all(src2.join("Library")).unwrap();

    // 1.5 MiB deterministic payload (spans multiple FastCDC-256K chunks).
    let mut big_v1 = vec![0u8; 1_500_000];
    let mut rng = 0xCAFE_BABE_1234_5678u64;
    for chunk in big_v1.chunks_mut(8) {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        let b = rng.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&b[..n]);
    }
    // v2 inserts 97 bytes at the beginning — FastCDC should still deduplicate >80% of the tail!
    let mut big_v2 = vec![0x5Au8; 97];
    big_v2.extend_from_slice(&big_v1);

    let yaml = b"UnityPrefab:\n  m_Name: HeroController\n  m_Speed: 12.5\n".repeat(3000);
    std::fs::write(src1.join("Assets").join("Big.bin"), &big_v1).unwrap();
    std::fs::write(src1.join("Assets").join("Hero.prefab"), &yaml).unwrap();
    std::fs::write(src1.join("Library").join("ArtifactDB"), b"lmdb-hot-db-v1").unwrap();
    std::fs::write(src1.join(".svn").join("wc.db"), b"sqlite-wc-db-v1").unwrap();

    std::fs::write(src2.join("Assets").join("Big.bin"), &big_v2).unwrap();
    std::fs::write(src2.join("Assets").join("Hero.prefab"), &yaml).unwrap();
    std::fs::write(src2.join("Assets").join("OnlyV2.txt"), b"unique-to-v2").unwrap();

    // Windows reserved device name (`nul`) + >280-char long path!
    #[cfg(windows)]
    let _nul_cleanup = {
        let canon1 = std::fs::canonicalize(&src1).unwrap();
        let verbatim_nul = canon1.join("nul");
        let seg = "x".repeat(75);
        let deep_dir = canon1.join(&seg).join(&seg).join(&seg).join(&seg);
        std::fs::create_dir_all(&deep_dir).unwrap();
        let deep_file = deep_dir.join("deep.txt");
        assert!(deep_file.as_os_str().len() > 280);
        std::fs::write(&verbatim_nul, b"literal-nul-data").unwrap();
        std::fs::write(&deep_file, b"deep-long-path-data").unwrap();
        struct Guard(PathBuf, PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
                let _ = std::fs::remove_dir_all(&self.1);
            }
        }
        Guard(verbatim_nul, canon1.join(&seg))
    };

    let cfg = StoreConfig {
        codec: Codec::Zstd1,
        pack_target_bytes: 1024 * 1024, // 1 MiB packs so GC exercises multi-pack compaction!
        ..StoreConfig::default()
    };
    let store = DedupStore::init(tmp.0.join("store"), cfg).unwrap();

    let s1 = store.import_dir(&src1, "v1", 4, None).unwrap();
    assert_eq!(s1.errors, 0);
    assert_eq!(s1.overlay_pinned_files, 2, "ArtifactDB + wc.db must stay pinned in overlay");

    let s2 = store.import_dir(&src2, "v2", 4, None).unwrap();
    assert_eq!(s2.errors, 0);
    assert!(
        s2.new_unique_bytes < s2.logical_bytes / 2,
        "FastCDC + dedup should keep v2 incremental < 50% of logical (got {} / {})",
        s2.new_unique_bytes,
        s2.logical_bytes
    );

    // Verify exact readback of v1 (including nul + long path on Windows) and v2.
    let b1 = DedupWorkspaceBackend::open(store.clone(), "v1").unwrap();
    let f_big1 = b1
        .create_or_open(&OpsPath::new(b"/Assets/Big.bin"), Disposition::Open)
        .unwrap();
    assert_eq!(b1.read(f_big1.file_id, 0, big_v1.len()).unwrap(), big_v1);
    let f_db = b1
        .create_or_open(&OpsPath::new(b"/Library/ArtifactDB"), Disposition::Open)
        .unwrap();
    assert_eq!(
        b1.read(f_db.file_id, 0, f_db.size as usize).unwrap(),
        b"lmdb-hot-db-v1"
    );
    #[cfg(windows)]
    {
        let f_nul = b1
            .create_or_open(&OpsPath::new(b"/nul"), Disposition::Open)
            .unwrap();
        assert_eq!(
            b1.read(f_nul.file_id, 0, f_nul.size as usize).unwrap(),
            b"literal-nul-data"
        );
    }

    let b2 = DedupWorkspaceBackend::open(store.clone(), "v2").unwrap();
    let f_big2 = b2
        .create_or_open(&OpsPath::new(b"/Assets/Big.bin"), Disposition::Open)
        .unwrap();
    assert_eq!(b2.read(f_big2.file_id, 0, big_v2.len()).unwrap(), big_v2);

    // Instant CoW clone of v1 -> feature_branch.
    store.clone_workspace("v1", "feature").unwrap();
    let bf = DedupWorkspaceBackend::open(store.clone(), "feature").unwrap();

    // CoW write inside `feature` must NOT affect `v1`.
    let f_prefab = bf
        .create_or_open(&OpsPath::new(b"/Assets/Hero.prefab"), Disposition::Open)
        .unwrap();
    bf.write(f_prefab.file_id, 0, b"MODIFIED_HEADER").unwrap();
    let modified_read = bf.read(f_prefab.file_id, 0, 15).unwrap();
    assert_eq!(modified_read, b"MODIFIED_HEADER");

    let f_prefab_v1 = b1
        .create_or_open(&OpsPath::new(b"/Assets/Hero.prefab"), Disposition::Open)
        .unwrap();
    assert_eq!(
        b1.read(f_prefab_v1.file_id, 0, 12).unwrap(),
        b"UnityPrefab:"
    );

    // Also create a brand-new file in `feature` whose content matches `v1`'s Hero.prefab.
    let f_dup = bf
        .create_or_open(&OpsPath::new(b"/Assets/CloneCopy.prefab"), Disposition::Create)
        .unwrap();
    bf.write(f_dup.file_id, 0, &yaml).unwrap();

    // Flush buffered overlay metadata before running background dedup directly on `store`.
    bf.flush().unwrap();

    // Background dedup skips busy inodes when `is_busy` reports true!
    let busy_sum = store
        .dedup_workspace(Some("feature"), 0, |_, id| id == f_prefab.file_id)
        .unwrap();
    assert_eq!(busy_sum.skipped_busy, 1);
    assert_eq!(busy_sum.deduped_files, 1, "only non-busy CloneCopy.prefab should dedup");
    assert_eq!(
        busy_sum.new_unique_bytes, 0,
        "CloneCopy.prefab matches existing chunks so 0 new unique bytes!"
    );

    // Now release busy handle and dedup the modified Hero.prefab too; hot DBs must remain untouched.
    let cold_sum = store
        .dedup_workspace(Some("feature"), 0, |_, _| false)
        .unwrap();
    assert_eq!(cold_sum.deduped_files, 1);
    assert!(
        !store.overlay().exists(bf.ws_id(), f_prefab.file_id),
        "overlay payload must be deleted after dedup"
    );
    assert_eq!(
        bf.read(f_prefab.file_id, 0, 15).unwrap(),
        b"MODIFIED_HEADER",
        "deduped file reads back identically from pack store"
    );
    // Pinned ArtifactDB must still be in overlay!
    let f_db_feat = bf
        .create_or_open(&OpsPath::new(b"/Library/ArtifactDB"), Disposition::Open)
        .unwrap();
    assert!(
        store.overlay().exists(bf.ws_id(), f_db_feat.file_id),
        "pinned ArtifactDB must remain in local overlay"
    );

    // Drop `v2` and `feature` so dead bytes accumulate, then run pack GC and verify `v1` stays intact.
    drop(b2);
    drop(bf);
    store.remove_workspace("v2").unwrap();
    store.remove_workspace("feature").unwrap();
    let gc = store.gc(1).unwrap();
    assert!(
        gc.deleted_empty_packs + gc.compacted_packs >= 1,
        "expected GC to delete or compact packs, got {gc:?}"
    );
    assert_eq!(
        b1.read(f_big1.file_id, 0, big_v1.len()).unwrap(),
        big_v1,
        "v1 must remain 100% intact and BLAKE3-verified after GC"
    );
}

#[cfg(windows)]
#[test]
fn live_winfsp_fast_read_cleanup_preserves_busy_unmount() {
    use std::io::Read;
    use std::process::Command;

    let tmp = TempDir::new("fast_read_cleanup");
    let root = tmp.0.join("store");
    let src = tmp.0.join("src");
    let point = tmp.0.join("mnt");
    let mount = point.to_str().unwrap();
    std::fs::create_dir(&src).unwrap();
    let data = [42u8; 4096];
    std::fs::write(src.join("data"), data).unwrap();
    let store = DedupStore::init(&root, StoreConfig::default()).unwrap();
    store.import_dir(&src, "ws", 1, None).unwrap();
    drop(store);

    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_dedupfs"))
            .env("LOCALAPPDATA", &tmp.0)
            .arg("--store")
            .arg(&root)
            .args(args)
            .output()
            .unwrap()
    };
    let started = cli(&[
        "mount", "ws", mount, "--daemon", "--fast-read", "--meta-mode", "resident",
        "--dedup-interval", "0",
    ]);
    assert!(started.status.success(), "{started:?}");
    let result = std::panic::catch_unwind(|| {
        let path = point.join("data");
        let mut held = std::fs::File::open(&path).unwrap();
        let mut buf = [0u8; 4096];
        held.read_exact(&mut buf).unwrap();
        assert_eq!(buf, data);
        // Cleanup of a second open must not hide the first, still-live handle.
        assert_eq!(std::fs::read(&path).unwrap(), data);
        let busy = cli(&["umount", mount]);
        assert!(!busy.status.success());
        assert!(String::from_utf8_lossy(&busy.stderr).contains("open file handle"));
        drop(held);
        assert_eq!(std::fs::read(&path).unwrap(), data);
        // Leave a Windows-cached write pending. A normal unmount must drain it.
        std::fs::write(point.join("delayed"), data).unwrap();
    });
    let closed = cli(&["umount", mount]);
    if !closed.status.success() {
        // A regression must not leave this test daemon running.
        let _ = cli(&["umount", mount, "--force"]);
    }
    result.unwrap();
    assert!(closed.status.success(), "{closed:?}");
    let backend = DedupWorkspaceBackend::open(DedupStore::open(&root).unwrap(), "ws").unwrap();
    let file = backend
        .create_or_open(&OpsPath::new(b"/delayed"), Disposition::Open)
        .unwrap();
    assert!(backend.read(file.file_id, 0, data.len()).unwrap() == data);
}

#[cfg(windows)]
#[test]
fn live_winfsp_mount_io_background_dedup_and_umount() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let tmp = TempDir::new("live_mount");
    let store_dir = tmp.0.join("store");
    let src_dir = tmp.0.join("src");
    let mount_point = tmp.0.join("mnt");
    std::fs::create_dir_all(src_dir.join("Assets")).unwrap();
    std::fs::create_dir_all(src_dir.join(".claude").join(".session-state")).unwrap();
    std::fs::write(src_dir.join("Assets").join("hello.txt"), b"hello unity dedupfs").unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.import_dir(&src_dir, "main_ws", 2, None).unwrap();
    drop(store);

    let bin = env!("CARGO_BIN_EXE_dedupfs");
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child_guard = ChildGuard(Some(
        Command::new(bin)
            .args([
                "--store",
                store_dir.to_str().unwrap(),
                "mount",
                "main_ws",
                mount_point.to_str().unwrap(),
                "--cache",
                "32M",
                "--dedup-interval",
                "1",
                "--dedup-idle",
                "0",
            ])
            .spawn()
            .expect("spawn dedupfs mount"),
    ));

    // Wait up to 10s for WinFsp mount point to become readable.
    let deadline = Instant::now() + Duration::from_secs(10);
    let hello_path = mount_point.join("Assets").join("hello.txt");
    while Instant::now() < deadline {
        if let Ok(bytes) = std::fs::read(&hello_path) {
            assert_eq!(bytes, b"hello unity dedupfs");
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        std::fs::read(&hello_path).expect("read imported file through WinFsp"),
        b"hello unity dedupfs"
    );

    let route = |ws: &str| fs_dedup::mount::forward_dedup_if_mounted(&store_dir, Some(ws), 0);
    assert!(route("not-mounted").is_err());
    assert!(route("main_ws").unwrap().unwrap().contains("OK deduped_files="));

    // Walk a nested directory symlink and a relative file symlink through WinFsp.
    let alias = mount_point.join("Assets/alias");
    let file_link = mount_point.join("file-link");
    std::os::windows::fs::symlink_dir(r"..\Assets", &alias).unwrap();
    std::os::windows::fs::symlink_file(r"Assets\hello.txt", &file_link).unwrap();
    assert_eq!(std::fs::read(alias.join("hello.txt")).unwrap(), b"hello unity dedupfs");
    assert_eq!(std::fs::read(&file_link).unwrap(), b"hello unity dedupfs");
    std::fs::remove_dir(alias).unwrap();
    std::fs::remove_file(file_link).unwrap();
    assert!(hello_path.is_file());

    // Verify empty subdirectory emits `.` and `..` so `git status` / `FindFirstFileW("*")`
    // never fails with ENOENT ("could not open directory ...: No such file or directory")!
    let empty_dir = mount_point.join(".claude").join(".session-state");
    assert_eq!(std::fs::read_dir(&empty_dir).unwrap().count(), 0);
    let git_init = Command::new("git")
        .current_dir(&mount_point)
        .args(["init", "-q"])
        .output();
    if let Ok(out) = git_init {
        if out.status.success() {
            let st = Command::new("git")
                .current_dir(&mount_point)
                .args(["status"])
                .output()
                .expect("run git status");
            let stderr = String::from_utf8_lossy(&st.stderr);
            assert!(
                !stderr.contains("could not open directory"),
                "git status must not fail on empty subdirectories, got stderr: {stderr}"
            );
        }
    }

    // Write a new file through Windows filesystem APIs (lands in sparse overlay).
    let created_path = mount_point.join("Assets").join("new_asset.txt");
    let payload = b"newly written asset through WinFsp!\n".repeat(200);
    std::fs::write(&created_path, &payload).expect("write through WinFsp");
    assert_eq!(std::fs::read(&created_path).unwrap(), payload);

    // Wait briefly so the 1s background dedup sweep moves `new_asset.txt` into the pack pool.
    std::thread::sleep(Duration::from_millis(2200));
    assert_eq!(
        std::fs::read(&created_path).unwrap(),
        payload,
        "file must remain readable after background dedup moves it to pack CAS"
    );

    let held: Vec<_> = (0..128).map(|_| std::fs::File::open(&hello_path).unwrap()).collect();
    let mount = fs_dedup::mount::list_active_mounts().into_iter()
        .find(|m| std::path::Path::new(&m.mount_point) == mount_point).unwrap();
    assert!(mount.responsive);
    let stats = mount.runtime.unwrap();
    assert!(stats.open_files >= 128);
    assert_eq!(stats.cache.limit, 32 * 1024 * 1024);
    assert!(stats.cache.misses > 0);
    assert!(stats.maintenance.flush.unwrap().1);
    assert!(stats.maintenance.dedup.unwrap().2.is_some());
    assert_eq!(stats.maintenance.errors, 0);
    let blocked = fs_dedup::request_umount(&mount_point, false).unwrap_err();
    assert!(blocked.to_string().contains("open file handle"));
    drop(held);

    // Unmount cleanly via `dedupfs umount <mount_point>`.
    let umount_out = Command::new(bin)
        .args(["umount", mount_point.to_str().unwrap()])
        .output()
        .expect("run dedupfs umount");
    assert!(
        umount_out.status.success(),
        "umount failed: stdout={} stderr={}",
        String::from_utf8_lossy(&umount_out.stdout),
        String::from_utf8_lossy(&umount_out.stderr)
    );

    assert_eq!(String::from_utf8_lossy(&umount_out.stdout).trim(), "OK unmounted");
    let mut child = child_guard.0.take().unwrap();
    assert!(child.try_wait().unwrap().unwrap().success());
    assert!(fs_dedup::mount::has_active_mount_lock(&store_dir).is_none());
    DedupStore::open(&store_dir).unwrap().gc(100).unwrap();

    // Reopen store offline and confirm `new_asset.txt` was deduplicated into pack CAS (0 overlay files left!).
    let reopened = DedupStore::open(&store_dir).unwrap();
    let stats = reopened.stats().unwrap();
    assert_eq!(
        stats.overlay_files, 0,
        "background dedup should have moved new_asset.txt out of overlay into packs"
    );
    assert!(stats.unique_chunks >= 2);
}

#[cfg(windows)]
#[test]
fn live_winfsp_mount_reports_failed_shutdown_marker() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Command;
    use std::time::{Duration, Instant};

    let tmp = TempDir::new("shutdown_marker");
    let root = tmp.0.join("store");
    let src = tmp.0.join("src");
    let mount = tmp.0.join("mnt");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a"), b"a").unwrap();
    let store = DedupStore::init(&root, StoreConfig::default()).unwrap();
    store.import_dir(&src, "ws", 1, None).unwrap();
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    let marker = store.overlay().clean_marker_path(backend.ws_id());
    drop(backend);
    let block_marker = || std::fs::OpenOptions::new().read(true).share_mode(1).open(&marker).unwrap();
    let held = block_marker();
    assert!(DedupWorkspaceBackend::open(store.clone(), "ws").is_err());
    drop(held);
    drop(store);

    let mut child = Command::new(env!("CARGO_BIN_EXE_dedupfs"))
        .arg("--store").arg(&root).args(["mount", "ws"]).arg(&mount).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs_dedup::mount::active_mount_info_for_store(&root).is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("test mount failed to start");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let held = block_marker();
    let result = fs_dedup::request_umount(&mount, false);
    if child.try_wait().unwrap().is_none() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("unmount returned before exit: {result:?}");
    }
    drop(held);
    assert!(result.unwrap_err().to_string().contains("异常退出"));
    assert_eq!(std::fs::read(&marker).unwrap(), b"dirty");
    let reopened = DedupStore::open(&root).unwrap();
    drop(DedupWorkspaceBackend::open(reopened, "ws").unwrap());
    assert_eq!(std::fs::read(&marker).unwrap(), b"clean");
}

#[test]
fn live_winfsp_mount_startup_window_blocks_import_and_cleans_lock() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let tmp = TempDir::new("live_mount_startup_lock");
    let store_dir = tmp.0.join("store");
    let src1 = tmp.0.join("src1");
    let src2 = tmp.0.join("src2");
    let mount_point = tmp.0.join("mnt");
    std::fs::create_dir_all(&src1).unwrap();
    std::fs::create_dir_all(&src2).unwrap();
    std::fs::write(src1.join("hello.txt"), b"startup-lock-ws1").unwrap();
    std::fs::write(src2.join("other.txt"), b"startup-lock-ws2").unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.import_dir(&src1, "ws1", 2, None).unwrap();

    let bin = env!("CARGO_BIN_EXE_dedupfs");
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut child_guard = ChildGuard(Some(
        Command::new(bin)
            .args([
                "--store",
                store_dir.to_str().unwrap(),
                "mount",
                "ws1",
                mount_point.to_str().unwrap(),
                "--cache",
                "16M",
                "--dedup-interval",
                "0",
            ])
            .spawn()
            .expect("spawn dedupfs mount"),
    ));

    // Poll tightly (every 2ms) right from process launch so we catch the earliest moment the
    // liveness lock is created (even before the named pipe / WinFsp dispatcher is ready!).
    let lock_deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_lock = false;
    while Instant::now() < lock_deadline {
        if fs_dedup::mount::has_active_mount_lock(&store_dir).is_some() {
            saw_lock = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(saw_lock, "mount must create active liveness lock promptly");

    // Immediately attempt `import_dir` and `gc` while mount is starting/running: BOTH must fail!
    assert!(
        store.import_dir(&src2, "ws2", 2, None).is_err(),
        "import must be refused as soon as mount liveness lock is held"
    );
    assert!(
        store.gc(0).is_err(),
        "gc must be refused as soon as mount liveness lock is held"
    );

    // Wait for WinFsp mount point & control pipe to come up, then cleanly unmount.
    let ready_deadline = Instant::now() + Duration::from_secs(10);
    let hello_path = mount_point.join("hello.txt");
    while Instant::now() < ready_deadline {
        if std::fs::read(&hello_path).is_ok()
            && fs_dedup::mount::active_mount_info_for_store(&store_dir).is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(std::fs::read(&hello_path).unwrap(), b"startup-lock-ws1");

    let umount_out = Command::new(bin)
        .args(["umount", mount_point.to_str().unwrap()])
        .output()
        .expect("run dedupfs umount");
    assert!(
        umount_out.status.success(),
        "umount failed: stdout={} stderr={}",
        String::from_utf8_lossy(&umount_out.stdout),
        String::from_utf8_lossy(&umount_out.stderr)
    );

    let mut child = child_guard.0.take().unwrap();
    let wait_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "mount exited with {status:?}");
            break;
        }
        if Instant::now() >= wait_deadline {
            let _ = child.kill();
            panic!("mount process did not exit after umount");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // After clean unmount, liveness lock must be removed and `import_dir` succeeds again!
    assert!(fs_dedup::mount::has_active_mount_lock(&store_dir).is_none());
    let lock_files: usize = std::fs::read_dir(store_dir.join("mounts"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("lock"))
        .count();
    assert_eq!(lock_files, 0, "clean unmount must delete liveness lock file");
    store.import_dir(&src2, "ws2", 2, None).unwrap();
}

#[test]
fn import_update_skips_unchanged_updates_modified_adds_new_and_deletes_removed() {
    let tmp = TempDir::new("import_update");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(src.join("keep_dir")).unwrap();
    std::fs::create_dir_all(src.join("drop_dir")).unwrap();
    std::fs::write(src.join("keep_dir").join("same.txt"), b"unchanged content").unwrap();
    std::fs::write(src.join("keep_dir").join("edit.txt"), b"version 1").unwrap();
    std::fs::write(src.join("drop_dir").join("gone.txt"), b"will be deleted").unwrap();
    std::fs::write(src.join("Library_ArtifactDB.db"), b"hot-db-v1").unwrap();

    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();

    // First `--update` on a non-existent workspace creates it cleanly.
    let first = store.import_dir_update(&src, "proj", 2, None).unwrap();
    assert_eq!(first.files, 4);
    assert_eq!(first.unchanged_files, 0);

    // Second `--update` with zero changes skips all 4 files with zero new unique bytes!
    let noop = store.import_dir_update(&src, "proj", 2, None).unwrap();
    assert_eq!(noop.files, 4);
    assert_eq!(noop.unchanged_files, 4);
    assert_eq!(noop.updated_files, 0);
    assert_eq!(noop.removed_entries, 0);
    assert_eq!(noop.new_unique_bytes, 0);

    // Mutate host source: modify `edit.txt` & hot DB, add `new_dir/added.txt`, delete `drop_dir/`.
    std::fs::write(src.join("keep_dir").join("edit.txt"), b"version 2 - longer payload!").unwrap();
    std::fs::write(src.join("Library_ArtifactDB.db"), b"hot-db-v2-updated").unwrap();
    std::fs::create_dir_all(src.join("new_dir")).unwrap();
    std::fs::write(src.join("new_dir").join("added.txt"), b"brand new file").unwrap();
    std::fs::remove_dir_all(src.join("drop_dir")).unwrap();

    let upd = store.import_dir_update(&src, "proj", 2, None).unwrap();
    assert_eq!(upd.unchanged_files, 1, "only same.txt should be unchanged");
    assert_eq!(upd.updated_files, 2, "edit.txt + Library_ArtifactDB.db updated");
    assert_eq!(upd.files, 4, "same + edit + hot-db + added");
    assert_eq!(upd.removed_entries, 2, "drop_dir + drop_dir/gone.txt removed");

    // Verify exact contents in workspace after update.
    let backend = DedupWorkspaceBackend::open(store.clone(), "proj").unwrap();
    let f_same = backend
        .create_or_open(&OpsPath::new(b"/keep_dir/same.txt"), Disposition::Open)
        .unwrap();
    assert_eq!(
        backend.read(f_same.file_id, 0, f_same.size as usize).unwrap(),
        b"unchanged content"
    );
    let f_edit = backend
        .create_or_open(&OpsPath::new(b"/keep_dir/edit.txt"), Disposition::Open)
        .unwrap();
    assert_eq!(
        backend.read(f_edit.file_id, 0, f_edit.size as usize).unwrap(),
        b"version 2 - longer payload!"
    );
    let f_db = backend
        .create_or_open(&OpsPath::new(b"/Library_ArtifactDB.db"), Disposition::Open)
        .unwrap();
    assert_eq!(
        backend.read(f_db.file_id, 0, f_db.size as usize).unwrap(),
        b"hot-db-v2-updated"
    );
    let f_add = backend
        .create_or_open(&OpsPath::new(b"/new_dir/added.txt"), Disposition::Open)
        .unwrap();
    assert_eq!(
        backend.read(f_add.file_id, 0, f_add.size as usize).unwrap(),
        b"brand new file"
    );
    assert!(
        backend
            .create_or_open(&OpsPath::new(b"/drop_dir/gone.txt"), Disposition::Open)
            .is_err(),
        "deleted file must no longer exist in workspace"
    );
}

#[test]
fn cli_auto_discovers_store_from_cwd_and_env() {
    use std::process::Command;

    let tmp = TempDir::new("cli_discover");
    let store_dir = tmp.0.join("my_store");
    let src_dir = tmp.0.join("src");
    let other_dir = tmp.0.join("elsewhere");
    std::fs::create_dir_all(&store_dir).unwrap();
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    std::fs::write(src_dir.join("a.txt"), b"hello auto discovery").unwrap();

    let bin = env!("CARGO_BIN_EXE_dedupfs");
    let run_in = |cwd: &std::path::Path, args: &[&str], env_store: Option<&std::path::Path>| {
        let mut cmd = Command::new(bin);
        cmd.current_dir(cwd).args(args).env_remove("DEDUPFS_STORE");
        if let Some(s) = env_store {
            cmd.env("DEDUPFS_STORE", s);
        }
        let out = cmd.output().expect("run dedupfs");
        assert!(
            out.status.success(),
            "dedupfs {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // Inside store dir: omit `<store>` everywhere! (`init` auto-creates default `main` workspace.)
    run_in(&store_dir, &["init"], None);
    let out = run_in(
        &store_dir,
        &["import", src_dir.to_str().unwrap(), "--name", "ws1", "--update"],
        None,
    );
    assert!(out.contains("updated `ws1`"));
    let list_out = run_in(&store_dir, &["list"], None);
    assert!(list_out.contains("main"));
    assert!(list_out.contains("ws1"));
    run_in(&store_dir, &["clone", "ws1", "ws2"], None);
    let stats_out = run_in(&store_dir, &["stats"], None);
    assert!(stats_out.contains("workspaces     : 3"));
    run_in(&store_dir, &["dedup"], None);
    run_in(&store_dir, &["gc"], None);
    run_in(&store_dir, &["rm", "ws2"], None);

    // Outside store dir: discovered via DEDUPFS_STORE and explicit `--store`!
    let env_stats = run_in(&other_dir, &["stats"], Some(&store_dir));
    assert!(env_stats.contains("workspaces     : 2"));
    let flag_stats = run_in(
        &other_dir,
        &["--store", store_dir.to_str().unwrap(), "stats"],
        None,
    );
    assert!(flag_stats.contains("workspaces     : 2"));
}

#[test]
fn directory_filters_exclude_on_import_and_skip_dedup_at_runtime() {
    let tmp = TempDir::new("dir_filters");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(src.join("Assets")).unwrap();
    std::fs::create_dir_all(src.join("Temp")).unwrap();
    std::fs::create_dir_all(src.join("Library").join("ShaderCache")).unwrap();
    std::fs::create_dir_all(src.join("Library").join("Artifacts")).unwrap();
    std::fs::write(src.join("Assets").join("hero.txt"), b"keep-hero").unwrap();
    std::fs::write(src.join("Temp").join("UnityLockfile"), b"ephemeral-temp").unwrap();
    std::fs::write(
        src.join("Library").join("ShaderCache").join("s.bin"),
        b"shader-cache",
    )
    .unwrap();
    std::fs::write(
        src.join("Library").join("Artifacts").join("a.bin"),
        b"artifact-data",
    )
    .unwrap();

    let cfg = StoreConfig {
        import_exclude: vec!["Temp".to_owned(), "Library/ShaderCache".to_owned()],
        no_dedup: vec!["Temp".to_owned(), "Logs".to_owned()],
        ..StoreConfig::default()
    };
    let store = DedupStore::init(&store_dir, cfg).unwrap();

    // 1. Import skips Temp/ and Library/ShaderCache/, keeps Assets/ and Library/Artifacts/.
    let sum = store.import_dir(&src, "unity", 2, None).unwrap();
    assert_eq!(sum.files, 2, "only hero.txt and Artifacts/a.bin imported");
    assert_eq!(sum.excluded_entries, 2, "Temp and Library/ShaderCache excluded");

    let backend = DedupWorkspaceBackend::open(store.clone(), "unity").unwrap();
    assert!(backend
        .open_dir(&OpsPath::new(b"/Temp"))
        .is_err());
    assert!(backend
        .open_dir(&OpsPath::new(b"/Library/ShaderCache"))
        .is_err());
    assert!(backend
        .create_or_open(&OpsPath::new(b"/Assets/hero.txt"), Disposition::Open)
        .is_ok());

    // 2. At runtime (e.g. Unity opens project), Unity creates `/Temp/runtime.tmp` and `/Assets/new.txt`.
    //    `dedup_workspace` must deduplicate `/Assets/new.txt` into packs, while keeping `/Temp/runtime.tmp`
    //    in the local loose overlay (skipped via `no_dedup`)!
    backend.mkdir(&OpsPath::new(b"/Temp")).unwrap();
    let f_temp = backend
        .create_or_open(&OpsPath::new(b"/Temp/runtime.tmp"), Disposition::Create)
        .unwrap();
    backend.write(f_temp.file_id, 0, b"unity-temp-scratch").unwrap();

    let f_new = backend
        .create_or_open(&OpsPath::new(b"/Assets/new.txt"), Disposition::Create)
        .unwrap();
    backend.write(f_new.file_id, 0, b"real-asset-change").unwrap();
    backend.flush().unwrap();

    let dsum = store
        .dedup_workspace(Some("unity"), 0, |_, _| false)
        .unwrap();
    assert_eq!(dsum.deduped_files, 1, "Assets/new.txt should be deduped");
    assert_eq!(dsum.skipped_filtered, 1, "Temp/runtime.tmp must skip dedup");
    assert!(
        store.overlay().exists(backend.ws_id(), f_temp.file_id),
        "Temp/runtime.tmp stays in local overlay (staged in slab)"
    );
    assert!(
        !store
            .overlay()
            .file_path(backend.ws_id(), f_temp.file_id)
            .exists(),
        "small Temp/runtime.tmp stays in staging slab without creating a loose NTFS file"
    );
    assert!(
        !store.overlay().exists(backend.ws_id(), f_new.file_id),
        "Assets/new.txt overlay payload reclaimed after dedup"
    );

    // 3. `DedupStore::update_config` persists config updates cleanly to `store.json`.
    let updated = DedupStore::update_config(&store_dir, |c| {
        c.import_exclude.push("Logs".to_owned());
    })
    .unwrap();
    assert!(updated.import_exclude.iter().any(|p| p == "Logs"));
    let reopened = DedupStore::open(&store_dir).unwrap();
    assert!(reopened
        .config()
        .import_exclude
        .iter()
        .any(|p| p == "Logs"));
}

#[test]
fn overview_matches_standalone_queries_with_empty_packed_and_overlay_workspaces() {
    let tmp = TempDir::new("overview");
    let dir = tmp.0.join("store");
    let store = DedupStore::init(&dir, StoreConfig::default()).unwrap();
    let check = || {
        let (stats, rows) = DedupStore::read_overview_readonly(&dir).unwrap();
        let expected = DedupStore::read_stats_readonly(&dir).unwrap();
        let workspaces = DedupStore::list_workspaces_readonly(&dir).unwrap();
        assert_eq!(serde_json::to_value(stats).unwrap(), serde_json::to_value(expected).unwrap());
        assert_eq!(serde_json::to_value(rows).unwrap(), serde_json::to_value(workspaces).unwrap());
    };
    check();
    store.create_workspace("empty").unwrap();
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("packed"), b"packed bytes").unwrap();
    store.import_dir(&src, "other", 1, None).unwrap();
    let backend = DedupWorkspaceBackend::open(store.clone(), "other").unwrap();
    let f = backend.create_or_open(&OpsPath::new(b"/loose"), Disposition::Create).unwrap();
    backend.write(f.file_id, 0, b"new").unwrap();
    backend.flush().unwrap();
    check();
    let (stats, rows) = DedupStore::read_overview_readonly(&dir).unwrap();
    assert_eq!((rows.len(), stats.total_files, stats.overlay_bytes), (2, 2, 3));
    assert!(stats.unique_chunks > 0);
}

#[test]
fn metadata_only_point_lookup_and_combined_io_survive_cache_eviction() {
    use fs_winfsp::ops::{Attributes, BasicInfoUpdate, OpenTarget, OpsError};
    use std::sync::Arc;

    let tmp = TempDir::new("combined_io");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(src.join("Sub")).unwrap();
    std::fs::write(src.join("Sub").join("Data"), b"abc").unwrap();
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.import_dir(&src, "ws", 1, None).unwrap();
    let backend = Arc::new(DedupWorkspaceBackend::open(store.clone(), "ws").unwrap());
    let ws = backend.ws_id();
    let ops: Box<dyn WorkspaceOps + Send + Sync> = Box::new(backend);
    let path = OpsPath::new(b"\\sUB/data");
    let id = ops.lookup_info(&path).unwrap().file_id;
    let (opened, canonical) = ops.open_entry_normalized(&path, Disposition::Open, OpenTarget::FileOnly).unwrap();
    assert_eq!(canonical.as_deref(), Some("\\Sub\\Data"));
    assert_eq!(opened.file_id, id);
    assert_eq!(ops.lookup_info(&OpsPath::new(b"/missing/../data")), Err(OpsError::InvalidParameter));
    let mut buf = [0x55; 6];
    assert_eq!(ops.read_file(id, 3, &mut buf).unwrap(), 0);
    assert!(store.get_cached_inode(ws, id).unwrap().entries.is_none());
    assert_eq!(ops.read_file(id, 1, &mut buf).unwrap(), 2);
    assert_eq!(&buf, b"bcUUUU");
    assert!(store.get_cached_inode(ws, id).unwrap().inline_chunk_id > 0);
    store.invalidate_inode(ws, id);
    ops.open_entry_normalized(&path, Disposition::Open, OpenTarget::Any).unwrap();
    let cached = store.get_cached_inode(ws, id).unwrap();
    assert!(cached.inline_chunk_id > 0 && cached.entries.is_none() && cached.chunk_offsets.is_none());
    // SetBasicInfo can still be buffered when the first write turns a packed file into an overlay.
    ops.set_basic_info(id, BasicInfoUpdate {
        attributes: Some(Attributes(2)),
        created: Some(90),
        accessed: Some(91),
        ..Default::default()
    }).unwrap();
    let (at, n, info) = ops.write_with_info(id, None, b"def").unwrap();
    assert_eq!((at, n, info.size), (3, 3, 6));
    ops.flush_file(id).unwrap();
    store.invalidate_inode(ws, id);
    assert_eq!(info, ops.get_info(id).unwrap());
    let (at, n, info) = ops.write_with_info(id, Some(1), b"!").unwrap();
    assert_eq!((at, n, info.size), (1, 1, 6));
    let update = BasicInfoUpdate {
        attributes: Some(Attributes(2)),
        created: Some(100),
        changed: Some(200),
        ..Default::default()
    };
    let changed = ops.set_basic_info(id, update).unwrap();
    assert_eq!(changed.attributes.0 & 2, 2);
    assert_eq!((changed.times.created, changed.times.changed), (100, 200));
    assert_eq!(changed.times.written, info.times.written);
    ops.flush_file(id).unwrap();
    store.invalidate_inode(ws, id);
    assert_eq!(ops.get_info(id).unwrap(), changed);
    assert_eq!(ops.read_file(id, 0, &mut buf).unwrap(), 6);
    assert_eq!(&buf, b"a!cdef");

    ops.set_basic_info(id, BasicInfoUpdate {
        attributes: Some(Attributes(32)),
        accessed: Some(300),
        ..Default::default()
    }).unwrap();
    ops.create_or_open(&path, Disposition::Overwrite).unwrap();
    store.invalidate_inode(ws, id);
    let truncated = ops.get_info(id).unwrap();
    assert_eq!((truncated.size, truncated.attributes.0, truncated.times.accessed), (0, 32, 300));
}

#[test]
fn combined_read_observes_eof_during_concurrent_truncation() {
    let tmp = TempDir::new("read_truncate");
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = DedupWorkspaceBackend::open(store, "ws").unwrap();
    let id = backend
        .create_or_open(&OpsPath::new(b"/data"), Disposition::Create)
        .unwrap()
        .file_id;
    backend.write(id, 0, b"abcd").unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for _ in 0..100 {
                backend.set_size(id, 2).unwrap();
                backend.write(id, 2, b"cd").unwrap();
            }
        });
        start.wait();
        for _ in 0..200 {
            let mut buf = [0x55; 6];
            let n = backend.read_file(id, 1, &mut buf).unwrap();
            assert!(n == 1 || n == 3);
            assert_eq!(&buf[..n], &b"bcd"[..n]);
            assert!(buf[n..].iter().all(|&b| b == 0x55));
        }
    });
}

#[test]
fn sparse_listing_repair_preserves_names_and_dirty_metadata() {
    let tmp = TempDir::new("sparse_listing");
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    let dir = backend.mkdir(&OpsPath::new(b"/dir")).unwrap();
    for i in 0..64 {
        let name = format!("/dir/item{i:02}");
        backend.create_or_open(&OpsPath::new(name.as_bytes()), Disposition::Create).unwrap();
    }
    let first = backend.read_dir_utf16_cached(dir).unwrap();
    let id = first[10].1.file_id;
    backend.write(id, 0, b"dirty").unwrap();
    for index in [3, 10, 63] {
        store.invalidate_inode(backend.ws_id(), first[index].1.file_id);
    }
    let next = backend.read_dir_utf16_cached(dir).unwrap();
    assert_eq!(next.len(), first.len());
    assert_eq!(next[10].1.size, 5);
    for (left, right) in first.iter().zip(next.iter()) {
        assert!(std::sync::Arc::ptr_eq(&left.0, &right.0));
        assert_eq!(left.1.file_id, right.1.file_id);
    }
    // Many missing rows use the JOIN, still honoring unflushed metadata and ordering.
    store.invalidate_workspace_inodes(backend.ws_id());
    let cold = backend.read_dir_utf16_cached(dir).unwrap();
    assert_eq!(cold, next);
}

#[test]
fn read_dir_prefetches_metadata_without_manifest_and_read_lazy_loads_bytes() {
    let tmp = TempDir::new("lazy_manifest");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(src.join("dir")).unwrap();
    let payload_a = b"hello-from-pack-file-A".repeat(1000);
    let payload_b = b"hello-from-pack-file-B".repeat(500);
    std::fs::write(src.join("dir").join("a.bin"), &payload_a).unwrap();
    std::fs::write(src.join("dir").join("b.bin"), &payload_b).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.import_dir(&src, "ws", 2, None).unwrap();

    // Fresh backend with empty inode/dentry caches (cold start).
    let backend = DedupWorkspaceBackend::open(store, "ws").unwrap();
    let dir_id = backend.open_dir(&OpsPath::new(b"/dir")).unwrap();
    let entries = backend.read_dir(dir_id).unwrap();
    assert_eq!(entries.len(), 2);

    // Metadata (`get_info`) is already hot from `read_dir` prefetch.
    let a_id = entries
        .iter()
        .find(|e| e.name.as_slice() == b"a.bin")
        .unwrap()
        .file_id;
    let b_id = entries
        .iter()
        .find(|e| e.name.as_slice() == b"b.bin")
        .unwrap()
        .file_id;
    assert_eq!(backend.get_info(a_id).unwrap().size, payload_a.len() as u64);
    assert_eq!(backend.get_info(b_id).unwrap().size, payload_b.len() as u64);

    // `read()` must transparently lazy-load the manifest BLOB from SQLite and return exact bytes.
    let got_a = backend.read(a_id, 0, payload_a.len()).unwrap();
    assert_eq!(got_a, payload_a);
    let got_b = backend.read(b_id, 0, payload_b.len()).unwrap();
    assert_eq!(got_b, payload_b);
}

#[test]
fn overlay_pooled_handles_support_concurrent_reads_and_clean_eviction_on_delete() {
    let tmp = TempDir::new("overlay_pool");
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = std::sync::Arc::new(DedupWorkspaceBackend::open(store.clone(), "ws").unwrap());

    // Create a hot overlay DB file (like Unity's ArtifactDB) and write 256 KiB of patterned bytes.
    let opened = backend
        .create_or_open(&OpsPath::new(b"/ArtifactDB"), Disposition::Create)
        .unwrap();
    let mut payload = vec![0u8; 256 * 1024];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(31) ^ (i >> 8)) & 0xff) as u8;
    }
    backend.write(opened.file_id, 0, &payload).unwrap();

    // 8 threads perform 200 concurrent random reads each against the pooled handle.
    std::thread::scope(|s| {
        for tid in 0..8usize {
            let b = backend.clone();
            let p = &payload;
            let fid = opened.file_id;
            s.spawn(move || {
                for iter in 0..200usize {
                    let off = ((tid * 13 + iter * 97) % 60) * 4096;
                    let got = b.read(fid, off as u64, 4096).unwrap();
                    assert_eq!(&got[..], &p[off..off + 4096]);
                }
            });
        }
    });

    // Truncating and deleting the pooled overlay file must succeed cleanly without Windows sharing errors.
    backend.set_size(opened.file_id, 4096).unwrap();
    assert_eq!(backend.get_info(opened.file_id).unwrap().size, 4096);
    backend
        .remove_at(opened.binding.0, &opened.binding.1, opened.file_id)
        .unwrap();
    assert!(
        !store
            .overlay()
            .file_path(backend.ws_id(), opened.file_id)
            .exists(),
        "overlay file must be deleted cleanly after pool eviction"
    );
}

#[test]
fn parallel_import_preserves_exact_refcounts_and_fsck_repairs_drift() {
    let tmp = TempDir::new("p0_refcounts_fsck");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();

    // Create 60 duplicate files sharing the exact same payload across 8 parallel import workers
    // (including a larger file that shares chunks with smaller files to stress out-of-order commits).
    let shared_block = b"DEDUP-SHARED-CHUNK-DATA-0123456789ABCDEF".repeat(8000); // ~320 KiB
    let mut big_with_shared = shared_block.clone();
    big_with_shared.extend_from_slice(&vec![0xABu8; 2 * 1024 * 1024]);
    std::fs::write(src.join("00_big.bin"), &big_with_shared).unwrap();
    for i in 1..=60 {
        std::fs::write(src.join(format!("dup_{i:02}.bin")), &shared_block).unwrap();
    }

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    let sum = store.import_dir(&src, "ws", 8, None).unwrap();
    assert_eq!(sum.files, 61);

    // `fsck(false)` must report zero missing chunks, zero mismatched refcounts, and zero orphans!
    let check = store.fsck(false).unwrap();
    assert_eq!(check.files_scanned, 61);
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.orphan_chunks, 0);
    assert_eq!(check.pack_accounting_diffs, 0);

    // Deliberately corrupt a refcount in SQLite and verify `fsck(true)` detects and repairs it!
    {
        let conn = store.open_conn().unwrap();
        conn.execute("UPDATE chunks SET refcount = 1", []).unwrap();
    }
    store.open_conn().unwrap().execute("UPDATE packs SET dead_bytes = dead_bytes + 1", []).unwrap();
    let broken = store.fsck(false).unwrap();
    assert!(broken.mismatched_refcounts > 0);
    assert!(broken.pack_accounting_diffs > 0);
    assert_eq!(broken.pack_accounting_fixed, 0);
    assert!(!broken.fixed);

    let fixed = store.fsck(true).unwrap();
    assert!(fixed.mismatched_refcounts > 0);
    assert!(fixed.fixed);
    assert_eq!(fixed.pack_accounting_fixed, broken.pack_accounting_diffs);
    assert!(!store.fsck(true).unwrap().fixed);
    let after = store.fsck(false).unwrap();
    assert_eq!(after.mismatched_refcounts, 0);
    assert_eq!(after.missing_chunks, 0);
    assert_eq!(after.pack_accounting_diffs, 0);
}

#[test]
fn batched_write_prefix_cow_read_into_and_dir_negative_cache() {
    let tmp = TempDir::new("p1_p2_cow_neg_cache");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();

    // Create a multi-chunk (~2 MiB) pseudo-random file so it spans many chunks in packs.
    let mut big = vec![0u8; 2 * 1024 * 1024];
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for b in &mut big {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x & 0xff) as u8;
    }
    std::fs::write(src.join("sub").join("multi.bin"), &big).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.import_dir(&src, "ws", 4, None).unwrap();

    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();

    // 1. Directory `complete` negative cache: read_dir loads /sub completely.
    let sub_id = backend.open_dir(&OpsPath::new(b"/sub")).unwrap();
    let entries = backend.read_dir_with_info(sub_id).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].1.size, big.len() as u64);

    // Missing lookup must hit negative cache and return NotFound.
    assert!(backend
        .create_or_open(&OpsPath::new(b"/sub/missing.meta"), Disposition::Open)
        .is_err());

    // Creating that file must invalidate/update the negative cache so Open finds it.
    let created = backend
        .create_or_open(&OpsPath::new(b"/sub/missing.meta"), Disposition::Create)
        .unwrap();
    backend.write(created.file_id, 0, b"hello-meta").unwrap();
    assert_eq!(backend.get_info(created.file_id).unwrap().size, 10);

    // `read_dir_with_info` must reflect buffered dirty write size immediately even before flush!
    let entries2 = backend.read_dir_with_info(sub_id).unwrap();
    let meta_entry = entries2
        .iter()
        .find(|(name, _)| name.as_slice() == b"missing.meta")
        .unwrap();
    assert_eq!(meta_entry.1.size, 10);

    // Per-file flush persists metadata + syncs data cleanly.
    backend.flush_file(created.file_id).unwrap();

    // Removing the file must return NotFound on subsequent open (negative cache stays consistent).
    backend
        .remove_at(created.binding.0, &created.binding.1, created.file_id)
        .unwrap();
    assert!(backend
        .create_or_open(&OpsPath::new(b"/sub/missing.meta"), Disposition::Open)
        .is_err());

    // 2. Zero-copy `read_into` across multi-chunk boundaries using binary search over chunk_offsets.
    let multi = backend
        .create_or_open(&OpsPath::new(b"/sub/multi.bin"), Disposition::Open)
        .unwrap();
    let mut slice_buf = vec![0u8; 300_000];
    let n = backend
        .read_into(multi.file_id, 900_000, &mut slice_buf)
        .unwrap();
    assert_eq!(n, 300_000);
    assert_eq!(&slice_buf[..], &big[900_000..1_200_000]);

    // 3. Prefix-only CoW truncation on pack-backed multi-chunk file (`set_size`).
    let prefix_len = 500_000usize;
    backend.set_size(multi.file_id, prefix_len as u64).unwrap();
    assert_eq!(
        backend.get_info(multi.file_id).unwrap().size,
        prefix_len as u64
    );
    let mut got_prefix = vec![0u8; prefix_len];
    let n2 = backend.read_into(multi.file_id, 0, &mut got_prefix).unwrap();
    assert_eq!(n2, prefix_len);
    assert_eq!(&got_prefix[..], &big[..prefix_len]);

    // Refcounts must remain exact after prefix CoW released all pack chunks!
    let check = store.fsck(false).unwrap();
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.orphan_chunks, 0);
}

#[test]
fn r2_1_concurrent_overwrite_and_write_has_no_abba_deadlock() {
    let tmp = TempDir::new("r2_1_no_deadlock");
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = std::sync::Arc::new(DedupWorkspaceBackend::open(store, "ws").unwrap());

    let f = backend
        .create_or_open(&OpsPath::new(b"/hot.bin"), Disposition::Create)
        .unwrap();
    backend.write(f.file_id, 0, &[0x42u8; 4096]).unwrap();

    // Hammer concurrent Overwrite/Supersede (which used to lock write_conn -> inode) against
    // concurrent write/set_size/flush_file (which lock inode -> write_conn).
    std::thread::scope(|s| {
        for tid in 0..4usize {
            let b = backend.clone();
            s.spawn(move || {
                let path = OpsPath::new(b"/hot.bin");
                for i in 0..100usize {
                    let disp = if (tid + i) % 2 == 0 {
                        Disposition::Overwrite
                    } else {
                        Disposition::Supersede
                    };
                    let out = b.create_or_open(&path, disp).unwrap();
                    assert_eq!(out.file_id, f.file_id);
                }
            });
        }
        for tid in 0..4usize {
            let b = backend.clone();
            s.spawn(move || {
                let payload = vec![(tid as u8) + 1; 2048];
                for i in 0..100usize {
                    b.write(f.file_id, (i as u64) * 16, &payload).unwrap();
                    if i % 10 == 0 {
                        b.set_size(f.file_id, 512).unwrap();
                    }
                    if i % 15 == 0 {
                        b.flush_file(f.file_id).unwrap();
                    }
                }
            });
        }
    });
}

#[test]
fn r2_2_concurrent_read_dir_and_create_remove_never_hides_or_resurrects_files() {
    let tmp = TempDir::new("r2_2_neg_cache_race");
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = std::sync::Arc::new(DedupWorkspaceBackend::open(store, "ws").unwrap());

    let dir_id = backend.mkdir(&OpsPath::new(b"/race")).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    std::thread::scope(|s| {
        let mut readers = Vec::new();
        for _ in 0..4 {
            let b = backend.clone();
            let st = stop.clone();
            readers.push(s.spawn(move || {
                while !st.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = b.read_dir_with_info(dir_id).unwrap();
                }
            }));
        }
        let mut writers = Vec::new();
        for tid in 0..2usize {
            let b = backend.clone();
            writers.push(s.spawn(move || {
                for i in 0..80usize {
                    let keep_name = format!("/race/live_{tid}_{i}.txt");
                    let created = b
                        .create_or_open(&OpsPath::new(keep_name.as_bytes()), Disposition::Create)
                        .unwrap();
                    b.write(created.file_id, 0, b"live").unwrap();

                    let gone_name = format!("/race/gone_{tid}_{i}.txt");
                    let gone = b
                        .create_or_open(&OpsPath::new(gone_name.as_bytes()), Disposition::Create)
                        .unwrap();
                    b.remove_at(gone.binding.0, &gone.binding.1, gone.file_id)
                        .unwrap();
                }
            }));
        }
        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }
    });

    // EVERY created `live_*` file must be visible via Open (not hidden by stale negative cache),
    // and EVERY deleted `gone_*` file must return NotFound (not resurrected by stale snapshot).
    for tid in 0..2usize {
        for i in 0..80usize {
            let keep_name = format!("/race/live_{tid}_{i}.txt");
            assert!(
                backend
                    .create_or_open(&OpsPath::new(keep_name.as_bytes()), Disposition::Open)
                    .is_ok(),
                "created file {keep_name} must never be hidden by negative cache!"
            );
            let gone_name = format!("/race/gone_{tid}_{i}.txt");
            assert!(
                backend
                    .create_or_open(&OpsPath::new(gone_name.as_bytes()), Disposition::Open)
                    .is_err(),
                "deleted file {gone_name} must never be resurrected by read_dir cache!"
            );
        }
    }
}

#[test]
fn r2_3_r2_4_r2_5_dirty_authority_dedup_guard_cleanup_flush_and_mount_reconcile() {
    let tmp = TempDir::new("r2_3_4_5_dirty_authority");
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = std::sync::Arc::new(DedupWorkspaceBackend::open(store.clone(), "ws").unwrap());

    let f = backend
        .create_or_open(&OpsPath::new(b"/grow.bin"), Disposition::Create)
        .unwrap();
    // Write 10 KiB (buffered in dirty_inodes, DB still has size=0).
    let initial = vec![0xAAu8; 10_240];
    backend.write(f.file_id, 0, &initial).unwrap();
    assert!(backend.is_file_dirty(f.file_id));

    // 1. R2-3: Even if inode_cache loses the entry, `get_info`, `read_into`, and slow-path
    //    `write(offset=0, small)` MUST consult `dirty_inodes` and NEVER regress size!
    store.invalidate_inode(backend.ws_id(), f.file_id);
    assert_eq!(backend.get_info(f.file_id).unwrap().size, 10_240);

    store.invalidate_inode(backend.ws_id(), f.file_id);
    let mut rbuf = vec![0u8; 10_240];
    assert_eq!(backend.read_into(f.file_id, 0, &mut rbuf).unwrap(), 10_240);
    assert_eq!(rbuf, initial);

    // Slow-path overwrite of first 16 bytes when cache is cold must preserve full 10_240 size!
    store.invalidate_inode(backend.ws_id(), f.file_id);
    backend.write(f.file_id, 0, b"0123456789ABCDEF").unwrap();
    assert_eq!(backend.get_info(f.file_id).unwrap().size, 10_240);

    // Concurrent appending writes + `read_dir_with_info` must never cause size regression.
    let root_id = backend.open_dir(&OpsPath::new(b"/")).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    std::thread::scope(|s| {
        let b1 = backend.clone();
        let st = stop.clone();
        let reader = s.spawn(move || {
            while !st.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = b1.read_dir_with_info(root_id).unwrap();
            }
        });
        for i in 0..50u64 {
            let off = 10_240 + i * 512;
            backend.write(f.file_id, off, &[0xBBu8; 512]).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        reader.join().unwrap();
    });
    let expected_size = 10_240 + 50 * 512;
    assert_eq!(backend.get_info(f.file_id).unwrap().size, expected_size);

    // 2. R2-4: Same-size dirty overwrite after flush must be skipped by dedup when `is_busy`
    //    checks `is_file_dirty`, and `on_cleanup` must persist it so subsequent dedup stores NEW data!
    backend.flush().unwrap();
    assert!(!backend.is_file_dirty(f.file_id));
    backend.write(f.file_id, 0, b"NEW_HEADER_16B!!").unwrap();
    assert!(backend.is_file_dirty(f.file_id));

    let skipped = store
        .dedup_workspace(Some("ws"), 0, |_, id| backend.is_file_dirty(id))
        .unwrap();
    assert_eq!(skipped.skipped_busy, 1);
    assert_eq!(skipped.deduped_files, 0);

    // `on_cleanup` keeps small-file closes off synchronous SQLite transactions; background `flush()`
    // (or explicit `flush_file`) persists dirty metadata before dedup sweeps run.
    backend.on_cleanup(f.file_id).unwrap();
    assert!(backend.is_file_dirty(f.file_id));
    backend.flush_file(f.file_id).unwrap();
    assert!(!backend.is_file_dirty(f.file_id));

    let deduped = store
        .dedup_workspace(Some("ws"), 0, |_, id| backend.is_file_dirty(id))
        .unwrap();
    assert_eq!(deduped.deduped_files, 1);
    assert_eq!(
        backend.read(f.file_id, 0, 16).unwrap(),
        b"NEW_HEADER_16B!!"
    );

    // 3. R2-9: `flush_file` succeeds even when overlay handle was evicted from the pool.
    let f2 = backend
        .create_or_open(&OpsPath::new(b"/sync_evicted.bin"), Disposition::Create)
        .unwrap();
    backend.write(f2.file_id, 0, b"durable-after-evict").unwrap();
    store.overlay().evict_handle(backend.ws_id(), f2.file_id);
    backend.flush_file(f2.file_id).unwrap();
    assert!(!backend.is_file_dirty(f2.file_id));

    // 4. R2-5: Mount-time overlay reconcile recovers file size if SQLite lagged behind NTFS after a crash.
    {
        let conn = store.open_conn().unwrap();
        conn.execute(
            "UPDATE inodes SET size = 0 WHERE ws_id = ?1 AND inode_id = ?2",
            rusqlite::params![backend.ws_id() as i64, f2.file_id as i64],
        )
        .unwrap();
    }
    store.invalidate_inode(backend.ws_id(), f2.file_id);
    let reopened = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    assert_eq!(
        reopened.get_info(f2.file_id).unwrap().size,
        b"durable-after-evict".len() as u64
    );
}

#[test]
fn r3_parallel_overlapped_pack_reads_and_single_flight_decompress() {
    let tmp = TempDir::new("r3_parallel_overlapped");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();

    // 2 MiB pseudo-random multi-chunk file stored in packs.
    let mut big = vec![0u8; 2 * 1024 * 1024];
    let mut x: u64 = 0x517c_c1b7_2722_0a95;
    for b in &mut big {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x & 0xff) as u8;
    }
    std::fs::write(src.join("blob.bin"), &big).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.import_dir(&src, "ws", 4, None).unwrap();
    drop(store);

    // Reopen fresh store so chunk cache is 100% cold and triggers single-flight decompression +
    // concurrent Windows FILE_FLAG_OVERLAPPED reads on the same .pack handle.
    let cold_store = DedupStore::open(&store_dir).unwrap();
    let backend = std::sync::Arc::new(DedupWorkspaceBackend::open(cold_store, "ws").unwrap());
    let opened = backend
        .create_or_open(&OpsPath::new(b"/blob.bin"), Disposition::Open)
        .unwrap();

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
    std::thread::scope(|s| {
        for tid in 0..16usize {
            let b = backend.clone();
            let bar = barrier.clone();
            let data = &big;
            let fid = opened.file_id;
            s.spawn(move || {
                bar.wait();
                // First wave: all 16 threads hammer the exact same cold chunks simultaneously (single-flight).
                let mut same_buf = vec![0u8; 128 * 1024];
                let n = b.read_into(fid, 0, &mut same_buf).unwrap();
                assert_eq!(n, same_buf.len());
                assert_eq!(&same_buf[..], &data[..same_buf.len()]);

                // Second wave: parallel scattered overlapped reads across the full 2 MiB pack-backed file.
                for iter in 0..40usize {
                    let off = ((tid * 37 + iter * 73) % 450) * 4096;
                    let len = 8192usize.min(data.len() - off);
                    let mut buf = vec![0u8; len];
                    let got = b.read_into(fid, off as u64, &mut buf).unwrap();
                    assert_eq!(got, len);
                    assert_eq!(&buf[..], &data[off..off + len]);
                }
            });
        }
    });
}

#[test]
fn r3_atomic_concurrent_write_append_has_no_lost_records() {
    let tmp = TempDir::new("r3_atomic_append");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let seed = b"SEED_HEADER_16B!";
    std::fs::write(src.join("packed.log"), seed).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.import_dir(&src, "ws", 2, None).unwrap();
    let backend = std::sync::Arc::new(DedupWorkspaceBackend::open(store, "ws").unwrap());

    // Test both a fresh empty overlay file AND a pack-backed file (CoW on first append).
    let fresh = backend
        .create_or_open(&OpsPath::new(b"/fresh.log"), Disposition::Create)
        .unwrap();
    let packed = backend
        .create_or_open(&OpsPath::new(b"/packed.log"), Disposition::Open)
        .unwrap();

    for (fid, prefix_len) in [(fresh.file_id, 0usize), (packed.file_id, seed.len())] {
        let threads = 8usize;
        let per_thread = 50usize;
        let rec_len = 16usize;
        let offsets = std::sync::Mutex::new(Vec::<u64>::new());

        std::thread::scope(|s| {
            for tid in 0..threads {
                let b = backend.clone();
                let offs = &offsets;
                s.spawn(move || {
                    for iter in 0..per_thread {
                        let mut rec = [0u8; 16];
                        rec[0] = tid as u8;
                        rec[1] = iter as u8;
                        for (k, slot) in rec[2..].iter_mut().enumerate() {
                            *slot = ((tid * 17 + iter * 31 + k) & 0xff) as u8;
                        }
                        let (at, written) = if iter % 2 == 0 {
                            b.write_append(fid, &rec).unwrap()
                        } else {
                            let (at, n, info) = b.write_with_info(fid, None, &rec).unwrap();
                            assert_eq!(info.size, at + n as u64);
                            (at, n)
                        };
                        assert_eq!(written, rec_len);
                        offs.lock().unwrap().push(at);
                    }
                });
            }
        });

        let expected_size = (prefix_len + threads * per_thread * rec_len) as u64;
        assert_eq!(backend.get_info(fid).unwrap().size, expected_size);

        // Every returned append offset must be unique and tightly packed at 16-byte stride.
        let mut offs = offsets.into_inner().unwrap();
        offs.sort_unstable();
        for (idx, off) in offs.iter().enumerate() {
            assert_eq!(*off, (prefix_len + idx * rec_len) as u64);
        }

        // Read back the entire file and verify every (tid, iter) record is intact and present once.
        let all = backend.read(fid, 0, expected_size as usize).unwrap();
        assert_eq!(all.len(), expected_size as usize);
        if prefix_len > 0 {
            assert_eq!(&all[..prefix_len], seed);
        }
        let mut seen = vec![vec![false; per_thread]; threads];
        for chunk in all[prefix_len..].chunks_exact(rec_len) {
            let tid = chunk[0] as usize;
            let iter = chunk[1] as usize;
            assert!(!seen[tid][iter], "duplicate record ({tid}, {iter})");
            for (k, &byte) in chunk[2..].iter().enumerate() {
                assert_eq!(byte, ((tid * 17 + iter * 31 + k) & 0xff) as u8);
            }
            seen[tid][iter] = true;
        }
        assert!(seen.into_iter().flatten().all(|v| v));
    }
}

#[test]
fn r3_clean_marker_cached_read_dir_noop_basic_info_and_wal_checkpoint() {
    let tmp = TempDir::new("r3_clean_marker_and_caches");
    let store_dir = tmp.0.join("store");
    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();

    let ws_id = {
        let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
        let ws_id = backend.ws_id();
        // M3: Marker is durably overwritten with `"dirty"` while workspace is mounted/open.
        assert_eq!(
            std::fs::read(store.overlay().clean_marker_path(ws_id)).unwrap(),
            b"dirty"
        );

        let dir_id = backend.mkdir(&OpsPath::new(b"/dir")).unwrap();
        for i in 0..5 {
            let p = format!("/dir/f{i}.txt");
            let f = backend
                .create_or_open(&OpsPath::new(p.as_bytes()), Disposition::Create)
                .unwrap();
            backend.write(f.file_id, 0, format!("payload-{i}").as_bytes()).unwrap();
            backend.flush_file(f.file_id).unwrap();

            // No-op set_times and set_attributes short-circuit should succeed and preserve metadata.
            let info = backend.get_info(f.file_id).unwrap();
            backend
                .set_times(
                    f.file_id,
                    Some(info.times.accessed),
                    Some(info.times.written),
                    Some(info.times.changed),
                    Some(info.times.created),
                )
                .unwrap();
            backend
                .set_attributes(f.file_id, fs_winfsp::Attributes(info.attributes.0 & 0x27))
                .unwrap();
            let after = backend.get_info(f.file_id).unwrap();
            assert_eq!(after.times, info.times);
            assert_eq!(after.attributes, info.attributes);
        }

        // First read_dir warms the dir cache; second hits the zero-SQLite cache path.
        let first = backend.read_dir_with_info(dir_id).unwrap();
        let second = backend.read_dir_with_info(dir_id).unwrap();
        assert_eq!(first.len(), 5);
        assert_eq!(first.len(), second.len());
        for ((n1, i1), (n2, i2)) in first.iter().zip(second.iter()) {
            assert_eq!(n1, n2);
            assert_eq!(i1.size, i2.size);
        }

        // Explicit WAL checkpoint works cleanly.
        backend.checkpoint_wal().unwrap();
        ws_id
    };

    // Dropping the backend cleanly must write `"clean"` to the marker.
    assert_eq!(
        std::fs::read(store.overlay().clean_marker_path(ws_id)).unwrap(),
        b"clean"
    );

    // Reopening overwrites the marker with `"dirty"` + sync_all and skips reconcile cleanly.
    let reopened = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    assert_eq!(
        std::fs::read(store.overlay().clean_marker_path(ws_id)).unwrap(),
        b"dirty"
    );
    let dir_id = reopened.open_dir(&OpsPath::new(b"/dir")).unwrap();
    assert_eq!(reopened.read_dir_with_info(dir_id).unwrap().len(), 5);
    drop(reopened);

    // Durable dedup + gc path (Safety A: sync_data + synchronous=FULL) keeps fsck clean.
    let dsum = store.dedup_workspace(Some("ws"), 0, |_, _| false).unwrap();
    assert_eq!(dsum.deduped_files, 5);
    let gsum = store.gc(50).unwrap();
    assert_eq!(gsum.deleted_empty_packs, 0);
    let check = store.fsck(false).unwrap();
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.orphan_chunks, 0);
}

#[test]
fn r4_single_write_conn_concurrent_foreground_and_dedup_plus_single_pass_open_entry() {
    use fs_winfsp::ops::{Kind, OpenTarget, OpsError};

    let tmp = TempDir::new("r4_single_conn_open_entry");
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = std::sync::Arc::new(DedupWorkspaceBackend::open(store.clone(), "ws").unwrap());

    // 1. Single-pass `open_entry` and `lookup_info` for root, dirs, files, and OpenTarget rules.
    let root_info = backend.lookup_info(&OpsPath::new(b"/")).unwrap();
    assert_eq!(root_info.kind, Kind::Directory);
    let root_open = backend
        .open_entry(&OpsPath::new(b"/"), Disposition::Open, OpenTarget::Any)
        .unwrap();
    assert_eq!(root_open.kind, Kind::Directory);
    assert!(root_open.binding.1.is_empty());

    let dir_out = backend
        .open_entry(
            &OpsPath::new(b"/Assets"),
            Disposition::Create,
            OpenTarget::DirOnly,
        )
        .unwrap();
    assert_eq!(dir_out.kind, Kind::Directory);
    assert_eq!(dir_out.binding.1, b"Assets");

    // Re-opening existing dir with OpenIf + DirOnly returns same id; FileOnly must return IsADirectory.
    let dir_again = backend
        .open_entry(
            &OpsPath::new(b"/assets"),
            Disposition::OpenIf,
            OpenTarget::DirOnly,
        )
        .unwrap();
    assert_eq!(dir_again.file_id, dir_out.file_id);
    assert_eq!(
        backend
            .open_entry(
                &OpsPath::new(b"/assets"),
                Disposition::OpenIf,
                OpenTarget::FileOnly,
            )
            .unwrap_err(),
        OpsError::IsADirectory
    );

    let file_out = backend
        .open_entry(
            &OpsPath::new(b"/Assets/Scene.unity"),
            Disposition::Create,
            OpenTarget::FileOnly,
        )
        .unwrap();
    assert_eq!(file_out.kind, Kind::File);
    assert_eq!(
        backend
            .open_entry(
                &OpsPath::new(b"/Assets/Scene.unity"),
                Disposition::Open,
                OpenTarget::DirOnly,
            )
            .unwrap_err(),
        OpsError::NotADirectory
    );
    assert_eq!(
        backend
            .lookup_info(&OpsPath::new(b"/assets/scene.unity"))
            .unwrap()
            .file_id,
        file_out.file_id
    );

    // 2. Concurrent foreground writes + flushes + checkpoint_wal + background dedup sharing the
    //    single unified `DedupStore::meta` write connection (zero SQLITE_BUSY, zero deadlock).
    let stop2 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    std::thread::scope(|s| {
        let mut writers = Vec::new();
        for tid in 0..4usize {
            let b = backend.clone();
            writers.push(s.spawn(move || {
                let payload = vec![(tid as u8).wrapping_add(0x60); 8192];
                for i in 0..30usize {
                    let p = format!("/Assets/g_{tid}_{i}.bin");
                    let out = b
                        .open_entry(
                            &OpsPath::new(p.as_bytes()),
                            Disposition::Create,
                            OpenTarget::FileOnly,
                        )
                        .unwrap();
                    b.write(out.file_id, 0, &payload).unwrap();
                    b.on_cleanup(out.file_id).unwrap();
                }
            }));
        }
        let bg_stop = stop2.clone();
        let bg_store = store.clone();
        let bg_backend = backend.clone();
        let bg = s.spawn(move || {
            while !bg_stop.load(std::sync::atomic::Ordering::Relaxed) {
                bg_backend.flush().unwrap();
                bg_backend.checkpoint_wal().unwrap();
                bg_store
                    .dedup_workspace(Some("ws"), 0, |_, id| bg_backend.is_file_dirty(id))
                    .unwrap();
            }
        });
        for w in writers {
            w.join().unwrap();
        }
        stop2.store(true, std::sync::atomic::Ordering::Relaxed);
        bg.join().unwrap();
    });

    backend.flush().unwrap();
    let check = store.fsck(false).unwrap();
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.orphan_chunks, 0);
}

#[test]
fn r4_n3_n12_cow_overlay_sync_and_durable_import() {
    let tmp = TempDir::new("r4_n3_n12_durability");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();

    // Include both pack-backed files AND multiple pinned overlay hot DB files (`ArtifactDB`, `*.db`).
    let pack_payload = b"DURABLE-IMPORT-CHUNK-0123456789ABCDEF".repeat(2000);
    std::fs::write(src.join("asset.bin"), &pack_payload).unwrap();
    std::fs::write(src.join("trunc.bin"), &pack_payload).unwrap();
    std::fs::write(src.join("ArtifactDB"), b"sqlite-hot-db-payload").unwrap();
    for i in 0..8usize {
        std::fs::write(
            src.join(format!("hot_{i}.db")),
            format!("pinned-db-payload-{i}"),
        )
        .unwrap();
    }

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    let sum = store.import_dir(&src, "ws", 4, None).unwrap();
    assert_eq!(sum.files, 11);
    assert_eq!(sum.overlay_pinned_files, 9);

    // N12: `PRAGMA synchronous` must be restored to NORMAL (1) after the final FULL commit.
    {
        let conn = store.open_conn().unwrap();
        let sync_mode: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(sync_mode, 1);
    }

    // N3: CoW write & CoW set_size sync overlay before releasing old chunks.
    {
        let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
        let f1 = backend
            .create_or_open(&OpsPath::new(b"/asset.bin"), Disposition::Open)
            .unwrap();
        backend.write(f1.file_id, 0, b"PATCHED!").unwrap();

        let f2 = backend
            .create_or_open(&OpsPath::new(b"/trunc.bin"), Disposition::Open)
            .unwrap();
        backend.set_size(f2.file_id, 4096).unwrap();
    }

    // GC must reclaim dead pack space without losing either CoW overlay file.
    let _ = store.gc(0).unwrap();
    drop(store);

    let reopened = DedupStore::open(&store_dir).unwrap();
    let check = reopened.fsck(false).unwrap();
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.orphan_chunks, 0);

    let backend2 = DedupWorkspaceBackend::open(reopened, "ws").unwrap();
    let f1 = backend2
        .create_or_open(&OpsPath::new(b"/asset.bin"), Disposition::Open)
        .unwrap();
    assert_eq!(backend2.read(f1.file_id, 0, 8).unwrap(), b"PATCHED!");
    assert_eq!(
        backend2.read(f1.file_id, 8, 32).unwrap(),
        &pack_payload[8..40]
    );
    let f2 = backend2
        .create_or_open(&OpsPath::new(b"/trunc.bin"), Disposition::Open)
        .unwrap();
    assert_eq!(backend2.get_info(f2.file_id).unwrap().size, 4096);
    assert_eq!(backend2.read(f2.file_id, 0, 4096).unwrap(), &pack_payload[..4096]);
    let db = backend2
        .create_or_open(&OpsPath::new(b"/ArtifactDB"), Disposition::Open)
        .unwrap();
    assert_eq!(backend2.read(db.file_id, 0, 21).unwrap(), b"sqlite-hot-db-payload");
}

#[test]
fn r4_n1_n2_batched_dedup_and_nonblocking_wal_checkpoint() {
    let tmp = TempDir::new("r4_n1_n2_batch_dedup");
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();

    // Create 80 files (> DEDUP_BATCH_MAX_FILES=64) including duplicates across batches + busy file.
    let shared = b"SHARED-BATCH-DEDUP-BLOCK-0123456789ABCDEF".repeat(512);
    let mut busy_id = 0u64;
    for i in 0..80usize {
        let p = format!("/f_{i:03}.bin");
        let f = backend
            .create_or_open(&OpsPath::new(p.as_bytes()), Disposition::Create)
            .unwrap();
        let data = if i % 3 == 0 {
            shared.clone()
        } else {
            format!("unique-payload-{i:03}-{}", "X".repeat(2048)).into_bytes()
        };
        backend.write(f.file_id, 0, &data).unwrap();
        if i == 10 {
            busy_id = f.file_id;
        }
    }
    backend.flush().unwrap();

    // Run 12 checkpoints (crossing the 10-tick idle TRUNCATE threshold) without blocking `lock_meta`.
    for _ in 0..12 {
        backend.checkpoint_wal().unwrap();
    }

    // Batched dedup skips `busy_id` and commits remaining 79 files cleanly across 2 batches.
    let dsum = store
        .dedup_workspace(Some("ws"), 0, |_, id| id == busy_id)
        .unwrap();
    assert_eq!(dsum.deduped_files, 79);
    assert_eq!(dsum.skipped_busy, 1);

    // Verify all 80 files read back identically and fsck reports zero drift.
    for i in 0..80usize {
        let p = format!("/f_{i:03}.bin");
        let f = backend
            .create_or_open(&OpsPath::new(p.as_bytes()), Disposition::Open)
            .unwrap();
        let expected = if i % 3 == 0 {
            shared.clone()
        } else {
            format!("unique-payload-{i:03}-{}", "X".repeat(2048)).into_bytes()
        };
        assert_eq!(backend.read(f.file_id, 0, expected.len()).unwrap(), expected);
    }
    let check = store.fsck(false).unwrap();
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.orphan_chunks, 0);
}

#[test]
fn r4_n7_n9_n10_n11_cached_utf16_listing_sparse_once_dir_error_codes_and_clean_truncate() {
    use fs_winfsp::ops::{OpenTarget, OpsError};

    let tmp = TempDir::new("r4_n7_n9_n10_n11");
    let store_dir = tmp.0.join("store");
    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();

    let ws_id = {
        let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
        let ws_id = backend.ws_id();

        let dir = backend
            .open_entry(&OpsPath::new(b"/Sub"), Disposition::Create, OpenTarget::DirOnly)
            .unwrap();
        let other_dir = backend
            .open_entry(&OpsPath::new(b"/Other"), Disposition::Create, OpenTarget::DirOnly)
            .unwrap();
        let f = backend
            .open_entry(&OpsPath::new(b"/Sub/a.txt"), Disposition::Create, OpenTarget::FileOnly)
            .unwrap();
        backend.write(f.file_id, 0, b"hello").unwrap();

        // M2 / N7: Populates per-directory cached sorted UTF-16 `(name, child_id)` table.
        let l1 = backend.read_dir_utf16_cached(dir.file_id).unwrap();
        let _ = backend.read_dir_utf16_cached(other_dir.file_id).unwrap();
        let ptr_sub_1 = backend
            .cached_sorted_names_ptr(dir.file_id)
            .expect("Sub sorted_names must be cached");
        let ptr_other_1 = backend
            .cached_sorted_names_ptr(other_dir.file_id)
            .expect("Other sorted_names must be cached");
        // Includes `.` and `..` plus `a.txt`.
        assert_eq!(l1.len(), 3);

        // M2: Writing to `a.txt` AND creating/writing files in `/Other` MUST NOT invalidate
        // `/Sub`'s cached `sorted_names`, while `read_dir_utf16_cached(/Sub)` still reflects
        // the live updated size of `a.txt` directly from `inode_cache`!
        backend.write(f.file_id, 5, b"-world").unwrap();
        let other_f = backend
            .open_entry(&OpsPath::new(b"/Other/x.bin"), Disposition::Create, OpenTarget::FileOnly)
            .unwrap();
        backend.write(other_f.file_id, 0, b"unrelated").unwrap();
        assert_eq!(
            backend.cached_sorted_names_ptr(dir.file_id),
            Some(ptr_sub_1),
            "file content writes & sibling dir mutations must NOT invalidate /Sub sorted_names"
        );
        assert_eq!(
            backend.cached_sorted_names_ptr(other_dir.file_id),
            None,
            "creating /Other/x.bin must invalidate /Other sorted_names"
        );
        let l2 = backend.read_dir_utf16_cached(dir.file_id).unwrap();
        assert_eq!(backend.cached_sorted_names_ptr(dir.file_id), Some(ptr_sub_1));
        let a_entry_1 = l1
            .iter()
            .find(|(name, _)| String::from_utf16_lossy(name) == "a.txt")
            .unwrap();
        let a_entry = l2
            .iter()
            .find(|(name, _)| String::from_utf16_lossy(name) == "a.txt")
            .unwrap();
        // Q6: Cached UTF-16 filename shares the exact same `Arc<[u16]>` allocation!
        assert!(
            std::sync::Arc::ptr_eq(&a_entry_1.0, &a_entry.0),
            "cached UTF-16 filename must share Arc<[u16]> without per-entry cloning"
        );
        assert_eq!(a_entry.1.size, 11);

        // Re-populating `/Other` then creating a file inside `/Sub` invalidates ONLY `/Sub`!
        let _ = backend.read_dir_utf16_cached(other_dir.file_id).unwrap();
        let ptr_other_2 = backend.cached_sorted_names_ptr(other_dir.file_id).unwrap();
        assert_ne!(ptr_other_1, 0);
        let _f2 = backend
            .open_entry(&OpsPath::new(b"/Sub/b.txt"), Disposition::Create, OpenTarget::FileOnly)
            .unwrap();
        assert_eq!(backend.cached_sorted_names_ptr(dir.file_id), None);
        assert_eq!(
            backend.cached_sorted_names_ptr(other_dir.file_id),
            Some(ptr_other_2),
            "creating /Sub/b.txt must NOT invalidate /Other sorted_names"
        );
        let l3 = backend.read_dir_utf16_cached(dir.file_id).unwrap();
        assert_eq!(l3.len(), 4);

        // N9: Large sparse `set_size` extensions work cleanly.
        backend.set_size(f.file_id, 128 * 1024).unwrap();
        backend.set_size(f.file_id, 256 * 1024).unwrap();
        assert_eq!(backend.get_info(f.file_id).unwrap().size, 256 * 1024);

        // N10: Targeting an existing directory with Supersede/Overwrite/OverwriteIf returns IsADirectory!
        for target in [OpenTarget::FileOnly, OpenTarget::Any] {
            for disp in [
                Disposition::Supersede,
                Disposition::Overwrite,
                Disposition::OverwriteIf,
            ] {
                assert_eq!(
                    backend
                        .open_entry(&OpsPath::new(b"/Sub"), disp, target)
                        .unwrap_err(),
                    OpsError::IsADirectory,
                    "target={target:?} disp={disp:?} on directory must return IsADirectory"
                );
            }
        }
        ws_id
    };

    // N11 / M3: After clean Drop, `.clean` marker contains `"clean"` AND WAL was truncated to 0 bytes.
    assert_eq!(
        std::fs::read(store.overlay().clean_marker_path(ws_id)).unwrap(),
        b"clean"
    );
    let wal_path = store_dir.join("meta.v2.sqlite-wal");
    if wal_path.exists() {
        assert_eq!(
            std::fs::metadata(&wal_path).unwrap().len(),
            0,
            "WAL must be truncated before writing .clean marker"
        );
    }
}

#[test]
fn r5_m1_m3_m6_dedup_duplicate_spill_accounting_and_blocked_checkpoint_clean_marker() {
    let tmp = TempDir::new("r5_m1_m3_m6");
    let store_dir = tmp.0.join("store");
    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();

    // 1. M6: Two identical ~5 MiB incompressible files (> DEDUP_MAX_BUFFER_BYTES = 4 MiB) in
    //    the SAME dedup batch both speculatively spill identical chunks into `.pack`.
    //    `packs.live_bytes + dead_bytes` must stay 100% exact (`pack_accounting_diffs == 0`).
    let mut big = vec![0u8; 5 * 1024 * 1024];
    let mut rng: u64 = 0x1234_5678_9ABC_DEF0;
    for chunk in big.chunks_exact_mut(8) {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        chunk.copy_from_slice(&rng.to_le_bytes());
    }
    {
        let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
        let f1 = backend
            .create_or_open(&OpsPath::new(b"/big_a.bin"), Disposition::Create)
            .unwrap();
        backend.write(f1.file_id, 0, &big).unwrap();
        let f2 = backend
            .create_or_open(&OpsPath::new(b"/big_b.bin"), Disposition::Create)
            .unwrap();
        backend.write(f2.file_id, 0, &big).unwrap();
        backend.flush().unwrap();
    }

    let dsum = store.dedup_workspace(Some("ws"), 0, |_, _| false).unwrap();
    assert_eq!(dsum.deduped_files, 2);
    let check = store.fsck(false).unwrap();
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.orphan_chunks, 0);
    assert_eq!(
        check.pack_accounting_diffs, 0,
        "duplicate speculative spills in the same dedup batch must be accounted in dead_bytes"
    );

    // 2. M3: Hold an active SQLite read transaction on another connection so
    //    `PRAGMA wal_checkpoint(TRUNCATE)` returns `busy == 1` during backend `Drop`.
    //    The marker MUST remain `"dirty"` (never falsely marked `"clean"`).
    let ws_id = {
        let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
        let ws_id = backend.ws_id();
        assert_eq!(
            std::fs::read(store.overlay().clean_marker_path(ws_id)).unwrap(),
            b"dirty"
        );
        // Pin an older WAL read snapshot on a separate RO connection BEFORE writing new frames.
        let ro_blocker = store.open_readonly_conn().unwrap();
        ro_blocker.execute_batch("BEGIN DEFERRED;").unwrap();
        let _: i64 = ro_blocker
            .query_row("SELECT COUNT(*) FROM inodes", [], |r| r.get(0))
            .unwrap();

        // Create a new file so WAL has uncheckpointed frames newer than `ro_blocker`'s snapshot.
        let f3 = backend
            .create_or_open(&OpsPath::new(b"/wal_pinned.txt"), Disposition::Create)
            .unwrap();
        backend.write(f3.file_id, 0, b"pinned-wal-frame").unwrap();
        backend.flush().unwrap();

        // Drop `backend` while `ro_blocker` still holds its read transaction!
        drop(backend);
        assert_eq!(
            std::fs::read(store.overlay().clean_marker_path(ws_id)).unwrap(),
            b"dirty",
            "blocked wal_checkpoint(TRUNCATE) must NOT write clean marker"
        );

        ro_blocker.execute_batch("COMMIT;").unwrap();
        ws_id
    };

    // Reopen + clean drop without any blocker must now truncate WAL and write `"clean"`.
    {
        let _backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    }
    assert_eq!(
        std::fs::read(store.overlay().clean_marker_path(ws_id)).unwrap(),
        b"clean"
    );
}

#[test]
fn r6_q3_interrupted_import_marker_forces_reverify_and_heals_torn_pack_and_overlay() {
    let tmp = TempDir::new("r6_q3_import_recovery");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();

    let chunk_payload = b"Q3-RECOVERY-PACK-DATA-0123456789ABCDEF".repeat(1024);
    let hot_payload = b"Q3-HOT-PINNED-DB-CONTENT-0123456789";
    std::fs::write(src.join("data.bin"), &chunk_payload).unwrap();
    std::fs::write(src.join("ArtifactDB"), hot_payload).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    let s1 = store.import_dir(&src, "ws", 2, None).unwrap();
    assert_eq!(s1.files, 2);
    let ws_id = s1.ws_id;

    // After a clean import, `import_state` must be empty and a no-op `--update` skips both files.
    let noop = store.import_dir_update(&src, "ws", 2, None).unwrap();
    assert_eq!(noop.unchanged_files, 2);
    assert_eq!(noop.updated_files, 0);

    // Simulate a mid-import power loss:
    // 1. Leave `import_state.in_progress = 1` in SQLite.
    // 2. Corrupt BOTH the unsealed pack file payload AND the pinned overlay file on disk,
    //    while keeping the source files' size and mtime completely unchanged!
    let (pack_id, offset, hot_inode_id) = {
        let conn = store.open_conn().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO import_state (ws_id, in_progress) VALUES (?1, 1)",
            rusqlite::params![ws_id as i64],
        )
        .unwrap();
        let (pid, off): (i64, i64) = conn
            .query_row("SELECT pack_id, offset FROM chunks LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let hot_id: i64 = conn
            .query_row(
                "SELECT inode_id FROM inodes WHERE ws_id = ?1 AND pinned_overlay = 1",
                rusqlite::params![ws_id as i64],
                |r| r.get(0),
            )
            .unwrap();
        (pid as u64, off as usize, hot_id as u64)
    };

    let pack_file = fs_dedup::pack::pack_path(&store_dir.join("packs"), pack_id);
    let mut pack_bytes = std::fs::read(&pack_file).unwrap();
    pack_bytes[offset + 48 + 5] ^= 0xFF; // corrupt compressed/raw chunk payload
    std::fs::write(&pack_file, &pack_bytes).unwrap();

    let hot_ov = store.overlay().file_path(ws_id, hot_inode_id);
    std::fs::write(&hot_ov, vec![0u8; hot_payload.len()]).unwrap(); // zeroed torn overlay

    // Reopen store (fresh cache) and run `import --update`:
    // MUST ignore size/mtime fast-skip, evict the corrupt unsealed chunk, re-write it from source,
    // re-copy + sync the pinned overlay, and clear `import_state`!
    drop(store);
    let reopened = DedupStore::open(&store_dir).unwrap();
    let healed = reopened.import_dir_update(&src, "ws", 2, None).unwrap();
    assert_eq!(
        healed.unchanged_files, 0,
        "interrupted import marker must disable size/mtime fast-skip"
    );
    assert_eq!(healed.updated_files, 2);

    // Verify both files now read back 100% intact and fsck reports zero issues.
    let backend = DedupWorkspaceBackend::open(reopened.clone(), "ws").unwrap();
    let f_data = backend
        .create_or_open(&OpsPath::new(b"/data.bin"), Disposition::Open)
        .unwrap();
    assert_eq!(
        backend.read(f_data.file_id, 0, chunk_payload.len()).unwrap(),
        chunk_payload
    );
    let f_hot = backend
        .create_or_open(&OpsPath::new(b"/ArtifactDB"), Disposition::Open)
        .unwrap();
    assert_eq!(
        backend.read(f_hot.file_id, 0, hot_payload.len()).unwrap(),
        hot_payload
    );
    drop(backend);

    let check = reopened.fsck(false).unwrap();
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.orphan_chunks, 0);
    assert_eq!(check.pack_accounting_diffs, 0);

    // Subsequent `--update` sees the cleared marker and takes the fast path again!
    let fast_again = reopened.import_dir_update(&src, "ws", 2, None).unwrap();
    assert_eq!(fast_again.unchanged_files, 2);
}

#[test]
fn r6_q5_verify_reads_config_fsck_verify_packs_and_gc_rejects_corrupt_pack() {
    let tmp = TempDir::new("r6_q5_verify_packs");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();

    // Each payload is ~35 KiB with `pack_target_bytes = 60 KiB`:
    // - `keep.bin` + `drop.bin` (~70 KiB) fill and seal pack 1,
    // - `p2_keep.bin` + `p2_drop.bin` (~70 KiB) fill and seal pack 2.
    let payload_keep = b"Q5-KEEP-CHUNK-0123456789ABCDEF01234".repeat(1024); // 35 KiB
    let payload_drop = b"Q5-DROP-CHUNK-FEDCBA987654321098765".repeat(1024); // 35 KiB
    std::fs::write(src.join("keep.bin"), &payload_keep).unwrap();
    std::fs::write(src.join("drop.bin"), &payload_drop).unwrap();

    let cfg = StoreConfig {
        codec: Codec::None,
        pack_target_bytes: 60 * 1024,
        verify_reads: true,
        ..StoreConfig::default()
    };
    let store = DedupStore::init(&store_dir, cfg).unwrap();
    store.import_dir(&src, "ws", 2, None).unwrap();
    // Seal pack 1 cleanly so the next batch is guaranteed to land in a separate pack 2.
    let seal_only = store.gc(99).unwrap();
    assert_eq!(seal_only.compacted_packs, 0);

    // Add a second batch of files into pack 2 (both a live chunk and a dead chunk).
    let payload_p2_keep = b"Q5-R4-PACK2-KEEP-0123456789ABCDEF01".repeat(1024); // 35 KiB
    let payload_p2_drop = b"Q5-R4-PACK2-DROP-FEDCBA987654321098".repeat(1024); // 35 KiB
    std::fs::write(src.join("p2_keep.bin"), &payload_p2_keep).unwrap();
    std::fs::write(src.join("p2_drop.bin"), &payload_p2_drop).unwrap();
    store.import_dir_update(&src, "ws", 2, None).unwrap();

    // Clean store passes `fsck --verify-packs` with 0 corrupt chunks.
    let clean = store.fsck_with_options(false, true).unwrap();
    assert!(clean.verified_chunks >= 4);
    assert_eq!(clean.corrupt_chunks, 0);

    // Delete `drop.bin` and `p2_drop.bin` so BOTH pack 1 and the later healthy pack are eligible for GC compaction.
    {
        let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
        let f1 = backend
            .create_or_open(&OpsPath::new(b"/drop.bin"), Disposition::Open)
            .unwrap();
        backend.remove_at(0, b"drop.bin", f1.file_id).unwrap();
        let f2 = backend
            .create_or_open(&OpsPath::new(b"/p2_drop.bin"), Disposition::Open)
            .unwrap();
        backend.remove_at(0, b"p2_drop.bin", f2.file_id).unwrap();
    }

    // Corrupt 1 payload byte of `keep.bin`'s live chunk in its pack.
    let (pack_id, offset) = {
        let conn = store.open_conn().unwrap();
        let manifest: Vec<u8> = conn
            .query_row(
                "SELECT i.manifest FROM dentries d JOIN inode_payloads i ON i.ws_id = d.ws_id AND i.inode_id = d.child_id
                 WHERE display_name(d.folded_name,d.case_mask) = X'6B6565702E62696E'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let (pid, off): (i64, i64) = conn
            .query_row(
                "SELECT pack_id, offset FROM chunks WHERE chunk_id = ?1",
                rusqlite::params![fs_dedup::meta::decode_manifest(&manifest).unwrap()[0].id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        (pid as u64, off as usize)
    };
    let pack_file = fs_dedup::pack::pack_path(&store_dir.join("packs"), pack_id);
    let mut bytes = std::fs::read(&pack_file).unwrap();
    bytes[offset + 48 + 7] ^= 0xFF;
    std::fs::write(&pack_file, &bytes).unwrap();

    // 1. `fsck --verify-packs` MUST detect the corrupted chunk!
    let scrubbed = store.fsck_with_options(false, true).unwrap();
    assert_eq!(scrubbed.corrupt_chunks, 1);

    // 2. R4: `gc(0)` MUST skip the corrupt pack (NOT migrate corrupt bytes AND NOT abort!)
    //    while STILL compacting the healthy pack(s) after it!
    let gc_sum = store.gc(0).unwrap();
    assert_eq!(gc_sum.skipped_corrupt_packs, 1);
    assert!(
        gc_sum.compacted_packs >= 1,
        "GC must still compact healthy packs after skipping a corrupt pack"
    );
    // Healthy `p2_keep.bin` remains intact after compaction.
    {
        let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
        let f = backend
            .create_or_open(&OpsPath::new(b"/p2_keep.bin"), Disposition::Open)
            .unwrap();
        assert_eq!(
            backend.read(f.file_id, 0, payload_p2_keep.len()).unwrap(),
            payload_p2_keep
        );
    }

    // 3. Reopening with `verify_reads = false` disables per-read BLAKE3 check (while `fsck --verify-packs` still checks).
    drop(store);
    DedupStore::update_config(&store_dir, |c| c.verify_reads = false).unwrap();
    let fast_store = DedupStore::open(&store_dir).unwrap();
    assert!(!fast_store.config().verify_reads);
    let backend = DedupWorkspaceBackend::open(fast_store.clone(), "ws").unwrap();
    let f = backend
        .create_or_open(&OpsPath::new(b"/keep.bin"), Disposition::Open)
        .unwrap();
    let raw = backend.read(f.file_id, 0, payload_keep.len()).unwrap();
    assert_eq!(raw.len(), payload_keep.len());
    assert_ne!(raw, payload_keep); // unverified read returned the flipped byte without failing
    drop(backend);
    assert_eq!(
        fast_store.fsck_with_options(false, true).unwrap().corrupt_chunks,
        1
    );
}

#[test]
fn r7_r1_r3_store_wide_unsealed_scrub_and_epoch_scoped_update_recovery() {
    let tmp = TempDir::new("r7_r1_r3");
    let store_dir = tmp.0.join("store");
    let src1 = tmp.0.join("src1");
    let src2 = tmp.0.join("src2");
    std::fs::create_dir_all(&src1).unwrap();
    std::fs::create_dir_all(&src2).unwrap();

    // 1. Epoch 1: clean import of `old_clean.bin` into `ws1`.
    let old_payload = b"R3-EPOCH1-OLD-CLEAN-FILE-0123456789".repeat(512);
    std::fs::write(src1.join("old_clean.bin"), &old_payload).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    let s1 = store.import_dir(&src1, "ws1", 2, None).unwrap();
    let ws1_id = s1.ws_id;

    // 2. Epoch 2: `--update` adds `new_torn.bin` into `ws1`.
    let torn_payload = b"R1-R3-SHARED-TORN-CHUNK-9876543210".repeat(1024);
    std::fs::write(src1.join("new_torn.bin"), &torn_payload).unwrap();
    let s2 = store.import_dir_update(&src1, "ws1", 2, None).unwrap();
    assert_eq!(s2.unchanged_files, 1);
    assert_eq!(s2.files, 2);

    // Simulate power loss of Epoch 2 in `ws1`:
    // - Mark `import_state(ws1, 1, epoch_of_new_torn)`
    // - Corrupt `new_torn.bin`'s chunk payload inside the unsealed pack!
    let (pack_id, offset, epoch2) = {
        let conn = store.open_conn().unwrap();
        let (ep2, manifest): (i64, Vec<u8>) = conn
            .query_row(
                "SELECT i.import_epoch, i.manifest
                 FROM dentries d JOIN inode_payloads i ON i.ws_id = d.ws_id AND i.inode_id = d.child_id
                 WHERE d.ws_id = ?1 AND display_name(d.folded_name,d.case_mask) = X'6E65775F746F726E2E62696E'",
                rusqlite::params![ws1_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(ep2 > 0);
        let first_id = fs_dedup::meta::decode_manifest(&manifest).unwrap()[0].id;
        let (pid, off): (i64, i64) = conn
            .query_row(
                "SELECT pack_id, offset FROM chunks WHERE chunk_id = ?1",
                rusqlite::params![first_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO import_state (ws_id, in_progress, epoch) VALUES (?1, 1, ?2)",
            rusqlite::params![ws1_id as i64, ep2],
        )
        .unwrap();
        (pid as u64, off as usize, ep2)
    };
    let pack_file = fs_dedup::pack::pack_path(&store_dir.join("packs"), pack_id);
    let mut pack_bytes = std::fs::read(&pack_file).unwrap();
    pack_bytes[offset + 48 + 3] ^= 0xFF;
    std::fs::write(&pack_file, &pack_bytes).unwrap();

    // 3. R1: Import into a DIFFERENT workspace `ws2` containing the EXACT same `torn_payload`
    //    (using the ALREADY-open store handle without even restarting!).
    //    `import_dir` into `ws2` MUST scrub the unsealed pack first, evict the corrupt chunk,
    //    and write a fresh valid copy instead of silently reusing the broken chunk!
    std::fs::write(src2.join("copy_of_torn.bin"), &torn_payload).unwrap();
    let ws2_sum = store.import_dir(&src2, "ws2", 2, None).unwrap();
    assert_eq!(ws2_sum.files, 1);

    // `ws2`'s file must read back 100% intact!
    {
        let b2 = DedupWorkspaceBackend::open(store.clone(), "ws2").unwrap();
        let f = b2
            .create_or_open(&OpsPath::new(b"/copy_of_torn.bin"), Disposition::Open)
            .unwrap();
        assert_eq!(
            b2.read(f.file_id, 0, torn_payload.len()).unwrap(),
            torn_payload
        );
    }

    // 4. R3 + R1: Now run recovery `import --update` on `ws1`:
    //    - `old_clean.bin` (epoch 1 < epoch2) MUST be fast-skipped (`unchanged_files == 1`)!
    //    - `new_torn.bin` (epoch 2 >= epoch2) MUST be re-verified (`updated_files == 1`)!
    //    - Cross-workspace refcount for `torn_payload` MUST be exact (2: ws1 + ws2)!
    assert!(epoch2 > 0);
    let healed = store.import_dir_update(&src1, "ws1", 2, None).unwrap();
    assert_eq!(
        healed.unchanged_files, 1,
        "R3: unchanged file from earlier clean epoch must keep fast-skip"
    );
    assert_eq!(
        healed.updated_files, 1,
        "R3: file from interrupted epoch must be re-verified"
    );

    let check = store.fsck_with_options(false, true).unwrap();
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.orphan_chunks, 0);
    assert_eq!(check.pack_accounting_diffs, 0);
    assert_eq!(check.corrupt_chunks, 0);
}

#[test]
fn concurrent_ro_pool_never_leaks_wal_read_locks_on_windows_local_paths() {
    let tmp = TempDir::new("wal_shm_lock_no_leak");
    let store_dir = tmp.0.join("store");
    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();

    #[cfg(windows)]
    {
        let meta_str = store.meta_path().to_string_lossy();
        assert!(
            !meta_str.starts_with(r"\\?\"),
            "store meta_path must strip Windows \\\\?\\ prefix so SQLite does not enter buggy UNC winShmLock path: {meta_str}"
        );
    }

    let backend = std::sync::Arc::new(DedupWorkspaceBackend::open(store.clone(), "ws").unwrap());
    let dir_id = backend.mkdir(&OpsPath::new(b"/work")).unwrap();

    // Seed initial files.
    for i in 0..32u32 {
        let p = format!("/work/seed_{i}.txt");
        let f = backend
            .create_or_open(&OpsPath::new(p.as_bytes()), Disposition::Create)
            .unwrap();
        backend.write(f.file_id, 0, b"seed-payload").unwrap();
    }
    backend.flush().unwrap();

    // Hammer the WAL concurrently with 8 reader threads (forcing concurrent RoConnPool lock/unlock
    // cycles on WAL READ1..READ4) + 1 writer thread generating WAL frames + periodic checkpoints.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for tid in 0..8usize {
        let b = std::sync::Arc::clone(&backend);
        let s = std::sync::Arc::clone(&store);
        let stop_r = std::sync::Arc::clone(&stop);
        readers.push(std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop_r.load(std::sync::atomic::Ordering::Relaxed) {
                // Alternate between `lookup_info` (cache misses on absent names hit SQLite RO pool)
                // and raw RO queries to ensure heavy `winShmLock` shared lock/unlock contention.
                let miss = format!("/work/absent_{tid}_{n}");
                let _ = b.lookup_info(&OpsPath::new(miss.as_bytes()));
                if n % 4 == 0 {
                    let conn = s.open_readonly_conn().unwrap();
                    let _: i64 = conn
                        .query_row("SELECT COUNT(*) FROM inodes", [], |r| r.get(0))
                        .unwrap();
                }
                n += 1;
            }
        }));
    }

    for i in 0..200u32 {
        let p = format!("/work/tmp_{i}.bin");
        let dst = format!("/work/final_{i}.bin");
        let f = backend
            .create_or_open(&OpsPath::new(p.as_bytes()), Disposition::Create)
            .unwrap();
        backend.write(f.file_id, 0, b"hello-wal-stress").unwrap();
        backend.set_size(f.file_id, 8).unwrap();
        backend
            .rename(&OpsPath::new(p.as_bytes()), &OpsPath::new(dst.as_bytes()), true)
            .unwrap();
        if i % 25 == 0 {
            backend.checkpoint_wal().unwrap();
        }
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    let _ = dir_id;

    // After all readers finish, NO WAL read-mark lock may remain leaked:
    // `PRAGMA wal_checkpoint(TRUNCATE)` MUST succeed completely (`busy == 0 && log == checkpointed`)
    // even while `backend` and its `RoConnPool` are still open!
    backend.flush().unwrap();
    let conn = store.open_conn().unwrap();
    let (busy, log, checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(
        busy, 0,
        "WAL checkpoint must not be blocked by leaked read locks (busy={busy}, log={log}, checkpointed={checkpointed})"
    );
    assert_eq!(
        log, checkpointed,
        "all WAL frames must be checkpointed (log={log}, checkpointed={checkpointed})"
    );
}

#[test]
fn buffered_set_size_merged_set_times_attrs_and_scoped_rename_flush() {
    let tmp = TempDir::new("fast_set_size_rename_flush");
    let store_dir = tmp.0.join("store");
    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();

    {
        let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();

        // 1. Overlay `set_size` stays buffered in `dirty_inodes` (no redundant SQLite write)
        //    and `set_times` merges dirty size + new times into one SQLite UPDATE.
        let f1 = backend
            .create_or_open(&OpsPath::new(b"/journal.db-journal"), Disposition::Create)
            .unwrap();
        backend.write(f1.file_id, 0, b"0123456789abcdef").unwrap();
        backend.set_size(f1.file_id, 0).unwrap();
        assert_eq!(backend.get_info(f1.file_id).unwrap().size, 0);
        assert!(backend.is_dirty(f1.file_id));
        backend.set_size(f1.file_id, 4096).unwrap();
        assert_eq!(backend.get_info(f1.file_id).unwrap().size, 4096);
        assert!(backend.is_dirty(f1.file_id));

        let custom_written = 1_700_000_000_000_000_000i64;
        backend
            .set_times(f1.file_id, None, Some(custom_written), None, None)
            .unwrap();
        assert!(
            backend.is_dirty(f1.file_id),
            "set_times must stay buffered in dirty_inodes (zero synchronous SQLite tx)"
        );
        let info1 = backend.get_info(f1.file_id).unwrap();
        assert_eq!(info1.size, 4096);
        assert_eq!(info1.times.written, custom_written);

        // 2. `set_attributes` also stays buffered in `dirty_inodes` until batched flush.
        let f2 = backend
            .create_or_open(&OpsPath::new(b"/ro_target.txt"), Disposition::Create)
            .unwrap();
        backend.write(f2.file_id, 0, b"readonly-body").unwrap();
        assert!(backend.is_dirty(f2.file_id));
        backend
            .set_attributes(f2.file_id, fs_winfsp::Attributes(0x01))
            .unwrap();
        assert!(
            backend.is_dirty(f2.file_id),
            "set_attributes must stay buffered in dirty_inodes (zero synchronous SQLite tx)"
        );
        let info2 = backend.get_info(f2.file_id).unwrap();
        assert_eq!(info2.size, 13);
        assert_eq!(info2.attributes.0 & 0x01, 0x01);

        // 3. `rename` persists the renamed file's dirty size inside its own transaction
        //    WITHOUT flushing unrelated dirty files (`other`).
        let other = backend
            .create_or_open(&OpsPath::new(b"/wc.db"), Disposition::Create)
            .unwrap();
        backend.write(other.file_id, 0, b"sqlite-page-data").unwrap();
        assert!(backend.is_dirty(other.file_id));

        let tmp_f = backend
            .create_or_open(&OpsPath::new(b"/svn-tmp-1"), Disposition::Create)
            .unwrap();
        backend.write(tmp_f.file_id, 0, b"checked-out-asset").unwrap();
        assert!(backend.is_dirty(tmp_f.file_id));

        backend
            .rename(&OpsPath::new(b"/svn-tmp-1"), &OpsPath::new(b"/asset.cs"), true)
            .unwrap();
        assert!(
            !backend.is_dirty(tmp_f.file_id),
            "renamed file's dirty size must be committed inside rename txn"
        );
        assert!(
            backend.is_dirty(other.file_id),
            "rename must NOT flush unrelated dirty files"
        );
        assert_eq!(backend.get_info(tmp_f.file_id).unwrap().size, 17);
    }

    // Reopen and confirm every size, time, attribute, and payload survived cleanly.
    let reopened = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    let f1 = reopened
        .create_or_open(&OpsPath::new(b"/journal.db-journal"), Disposition::Open)
        .unwrap();
    assert_eq!(f1.size, 4096);
    assert_eq!(f1.times.written, 1_700_000_000_000_000_000i64);

    let f2 = reopened
        .create_or_open(&OpsPath::new(b"/ro_target.txt"), Disposition::Open)
        .unwrap();
    assert_eq!(f2.size, 13);
    assert_eq!(f2.attributes.0 & 0x01, 0x01);
    assert_eq!(reopened.read(f2.file_id, 0, 13).unwrap(), b"readonly-body");

    let asset = reopened
        .create_or_open(&OpsPath::new(b"/asset.cs"), Disposition::Open)
        .unwrap();
    assert_eq!(asset.size, 17);
    assert_eq!(
        reopened.read(asset.file_id, 0, 17).unwrap(),
        b"checked-out-asset"
    );

    let wc = reopened
        .create_or_open(&OpsPath::new(b"/wc.db"), Disposition::Open)
        .unwrap();
    assert_eq!(wc.size, 16);
    assert_eq!(reopened.read(wc.file_id, 0, 16).unwrap(), b"sqlite-page-data");
}

#[test]
fn wal_checkpoint_escalates_and_caps_wal_under_active_writes() {
    let tmp = TempDir::new("wal_cap_active_writes");
    let store_dir = tmp.0.join("store");
    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();

    // Generate > 16,384 WAL frames (> 64 MiB) via repeated updates without waiting 60s idle.
    let f = backend
        .create_or_open(&OpsPath::new(b"/churn.bin"), Disposition::Create)
        .unwrap();
    let conn = store.open_conn().unwrap();
    let _ = conn.execute_batch("PRAGMA wal_autocheckpoint = 0;");
    conn.execute_batch("CREATE TABLE wal_churn(id INTEGER PRIMARY KEY, data BLOB);").unwrap();
    let mut big_blob = vec![0xABu8; 512 * 1024]; // ~128 overflow pages per update -> ~140 updates > 17,900 frames
    for i in 0..140u64 {
        let tag = i.to_le_bytes();
        for page in big_blob.chunks_exact_mut(4096) {
            page[..8].copy_from_slice(&tag);
        }
        conn.execute(
            "INSERT OR REPLACE INTO wal_churn VALUES (1, ?1)",
            rusqlite::params![big_blob.as_slice()],
        )
        .unwrap();
    }
    drop(conn);

    // Record active foreground write right now so `idle_secs == 0`.
    backend.write(f.file_id, 0, b"active-write").unwrap();

    let wal_path = store.meta_path().with_extension("sqlite-wal");
    let before_len = std::fs::metadata(&wal_path).unwrap().len();
    assert!(
        before_len >= 64 * 1024 * 1024,
        "expected WAL >= 64 MiB before checkpoint, got {before_len} bytes"
    );

    // Even while `idle_secs == 0` and `dirty_count > 0`, `checkpoint_wal()` MUST escalate
    // from PASSIVE to bounded TRUNCATE once WAL >= 64 MiB and truncate WAL back to 0 bytes.
    backend.checkpoint_wal().unwrap();

    let after_len = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        after_len, 0,
        "checkpoint_wal must truncate WAL once it exceeds 64 MiB even during active writes (before={before_len}, after={after_len})"
    );
}

#[test]
fn immediate_write_tx_prevents_sqlite_busy_during_concurrent_wal_truncate() {
    let tmp = TempDir::new("immediate_tx_vs_wal_truncate");
    let store_dir = tmp.0.join("store");
    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let backend = std::sync::Arc::new(DedupWorkspaceBackend::open(store.clone(), "ws").unwrap());

    // Seed files for dedup and replace-renames.
    for i in 0..80u32 {
        let p = format!("/d_{i:03}.bin");
        let f = backend
            .create_or_open(&OpsPath::new(p.as_bytes()), Disposition::Create)
            .unwrap();
        backend
            .write(f.file_id, 0, format!("dedup-payload-{i:03}-{}", "Z".repeat(2048)).as_bytes())
            .unwrap();
    }
    let dst = backend
        .create_or_open(&OpsPath::new(b"/replace_target.bin"), Disposition::Create)
        .unwrap();
    backend.write(dst.file_id, 0, b"initial-target").unwrap();
    backend.flush().unwrap();

    // Aggressively run `PRAGMA wal_checkpoint(TRUNCATE)` in a tight background loop on a separate
    // connection while simultaneously running `dedup_workspace` AND replacing `rename()` calls.
    // With `BEGIN IMMEDIATE`, SQLite honors `busy_timeout` instead of failing with `database is locked`!
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ckpt_handle = {
        let s = std::sync::Arc::clone(&store);
        let stop_c = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            let conn = s.open_conn().unwrap();
            let _ = conn.busy_timeout(std::time::Duration::from_millis(50));
            while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    r.get::<_, i64>(0)
                });
                std::thread::yield_now();
            }
        })
    };

    let rename_handle = {
        let b = std::sync::Arc::clone(&backend);
        std::thread::spawn(move || {
            for i in 0..100u32 {
                let tmp_p = format!("/tmp_r_{i}.bin");
                let f = b
                    .create_or_open(&OpsPath::new(tmp_p.as_bytes()), Disposition::Create)
                    .unwrap();
                b.write(f.file_id, 0, b"replacement-body").unwrap();
                b.rename(
                    &OpsPath::new(tmp_p.as_bytes()),
                    &OpsPath::new(b"/replace_target.bin"),
                    true,
                )
                .unwrap();
            }
        })
    };

    let dsum = store
        .dedup_workspace(Some("ws"), 0, |_, _| false)
        .expect("dedup_workspace must never fail with `database is locked` during concurrent wal_checkpoint(TRUNCATE)");
    assert!(dsum.deduped_files >= 80);

    rename_handle.join().unwrap();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    ckpt_handle.join().unwrap();
}

#[test]
fn default_main_workspace_cli_and_legacy_single_ws_fallback() {
    use std::process::Command;

    let tmp = TempDir::new("default_main_ws_cli");
    let store_dir = tmp.0.join("store");
    let src_dir = tmp.0.join("my_project");
    std::fs::create_dir_all(&store_dir).unwrap();
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(src_dir.join("a.txt"), b"hello default main").unwrap();

    let bin = env!("CARGO_BIN_EXE_dedupfs");
    let run_ok = |args: &[&str]| {
        let out = Command::new(bin)
            .current_dir(&store_dir)
            .args(args)
            .env_remove("DEDUPFS_STORE")
            .output()
            .expect("run dedupfs");
        assert!(
            out.status.success(),
            "dedupfs {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // 1. `dedupfs init` auto-creates `main`.
    let init_out = run_ok(&["init"]);
    assert!(init_out.contains("default_ws=main"));
    assert!(run_ok(&["list"]).contains("main"));

    // 2. `dedupfs import <src>` without `--name` imports directly into the empty `main` workspace.
    let imp_out = run_ok(&["import", src_dir.to_str().unwrap()]);
    assert!(imp_out.contains("imported `main`"));

    // 3. Re-running `import` without `--update` on non-empty `main` fails cleanly.
    let dup = Command::new(bin)
        .current_dir(&store_dir)
        .args(["import", src_dir.to_str().unwrap()])
        .env_remove("DEDUPFS_STORE")
        .output()
        .expect("run dedupfs");
    assert!(!dup.status.success());

    // 4. `import --update` without `--name` syncs into `main`.
    std::fs::write(src_dir.join("b.txt"), b"second file").unwrap();
    let upd_out = run_ok(&["import", src_dir.to_str().unwrap(), "--update"]);
    assert!(upd_out.contains("updated `main`"));

    // 5. `cp` without `--ws` defaults to `main`, and 1-arg `clone <new_ws>` clones `main`.
    let cp_out = run_ok(&["cp", "a.txt", "a_copy.txt"]);
    assert!(cp_out.contains("1 file(s)"));
    let clone_out = run_ok(&["clone", "snap1"]);
    assert!(clone_out.contains("cloned `main` -> `snap1`"));

    // 6. Legacy single-workspace store without `main` auto-resolves to that sole workspace,
    //    and an empty store auto-creates `main` on `ensure_default_workspace()`.
    let legacy_dir = tmp.0.join("legacy_store");
    let legacy_store = DedupStore::init(&legacy_dir, StoreConfig::default()).unwrap();
    assert_eq!(legacy_store.ensure_default_workspace().unwrap(), "main");
    legacy_store.remove_workspace("main").unwrap();
    legacy_store.create_workspace("BossLove_Client").unwrap();
    assert_eq!(
        legacy_store.resolve_default_workspace().unwrap(),
        "BossLove_Client"
    );
    legacy_store.create_workspace("Other").unwrap();
    assert!(legacy_store.resolve_default_workspace().is_err());
}

fn count_loose_overlay_files(ws_dir: &std::path::Path) -> usize {
    let mut count = 0usize;
    if let Ok(shards) = std::fs::read_dir(ws_dir) {
        for shard in shards.flatten() {
            if shard.path().is_dir() {
                if let Ok(files) = std::fs::read_dir(shard.path()) {
                    for f in files.flatten() {
                        if f.file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with('i') && n.ends_with(".dat"))
                        {
                            count += 1;
                        }
                    }
                }
            }
        }
    }
    count
}

#[test]
fn slab_small_file_lifecycle_creates_zero_loose_files_and_dedups_cleanly() {
    let tmp = TempDir::new("slab_lifecycle");
    let store = DedupStore::init(&tmp.0, StoreConfig::default()).unwrap();
    store.create_workspace("main").unwrap();
    let backend = DedupWorkspaceBackend::open(store.clone(), "main").unwrap();
    let ws_id = backend.ws_id();

    // 1. Multi-chunk 128 KiB file written in 32 x 4 KiB sequential chunks (stays in slab!).
    let big_small = backend
        .create_or_open(&OpsPath::new(b"/seq_128k.bin"), Disposition::Create)
        .unwrap();
    let mut expected_128k = vec![0u8; 128 * 1024];
    for (i, byte) in expected_128k.iter_mut().enumerate() {
        *byte = ((i * 31 + 7) & 0xff) as u8;
    }
    for chunk_idx in 0..32 {
        let off = chunk_idx * 4096;
        backend
            .write(big_small.file_id, off as u64, &expected_128k[off..off + 4096])
            .unwrap();
    }

    // 2. Small file with random overwrite + shrink + sparse zero-extend.
    let mut_file = backend
        .create_or_open(&OpsPath::new(b"/mut.txt"), Disposition::Create)
        .unwrap();
    backend.write(mut_file.file_id, 0, b"0123456789abcdef").unwrap();
    backend.write(mut_file.file_id, 4, b"XXXX").unwrap();
    backend.set_size(mut_file.file_id, 10).unwrap();
    backend.set_size(mut_file.file_id, 16).unwrap();
    let expected_mut = b"0123XXXX89\0\0\0\0\0\0".to_vec();

    // 3. Ephemeral temp file created, written, then immediately removed.
    let ephemeral = backend
        .create_or_open(&OpsPath::new(b"/ephemeral.tmp"), Disposition::Create)
        .unwrap();
    backend
        .write(ephemeral.file_id, 0, b"svn-temp-scratch-file")
        .unwrap();
    backend
        .remove_at(ephemeral.binding.0, &ephemeral.binding.1, ephemeral.file_id)
        .unwrap();

    // 4. Verify ZERO loose `i*.dat` files were created on host NTFS!
    let ws_dir = store.overlay().workspace_dir(ws_id);
    assert_eq!(
        count_loose_overlay_files(&ws_dir),
        0,
        "small files must stay inside staging-0.slab with zero loose NTFS files"
    );
    assert!(ws_dir.join("staging-0.slab").exists());

    // 5. Verify reads return exact bytes (including coalesced 32-extent read).
    let got_128k = backend.read(big_small.file_id, 0, expected_128k.len()).unwrap();
    assert_eq!(got_128k, expected_128k);

    let got_mut = backend.read(mut_file.file_id, 0, expected_mut.len()).unwrap();
    assert_eq!(got_mut, expected_mut);

    // 6. Dedup workspace: slab-staged files transition cleanly to `STORAGE_CHUNKS` and slab empties.
    backend.flush().unwrap();
    let dsum = store.dedup_workspace(Some("main"), 0, |_, _| false).unwrap();
    assert_eq!(dsum.deduped_files, 2);
    assert_eq!(store.overlay().slab(ws_id).unwrap().live_count(), 0);
    assert_eq!(count_loose_overlay_files(&ws_dir), 0);

    // Verify reads from deduped chunks still match byte-for-byte.
    assert_eq!(
        backend.read(big_small.file_id, 0, expected_128k.len()).unwrap(),
        expected_128k
    );
    assert_eq!(
        backend.read(mut_file.file_id, 0, expected_mut.len()).unwrap(),
        expected_mut
    );
}

#[test]
fn loose_promotion_truncates_stale_data_and_reopens_long_paths() {
    let tmp = TempDir::new("loose_promotion");
    for mut root in [tmp.0.join("short"), tmp.0.join("long")] {
        if root.ends_with("long") {
            for _ in 0..10 {
                root.push("long-overlay-component-123");
            }
        }
        let overlay = fs_dedup::overlay::OverlayStore::new(root);
        let data = vec![0x5a; 256 * 1024 + 1];
        for id in [1, 2] {
            overlay.create_empty_new(1, id).unwrap();
            let path = overlay.file_path(1, id);
            if id == 2 {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, vec![0xff; data.len() + 1024]).unwrap();
            }
            overlay.write_at_fast(1, id, 0, &data).unwrap();
            overlay.sync_data(1, id).unwrap();
            overlay.evict_handle(1, id);
            assert!(std::fs::read(&path).unwrap() == data);
        }
    }
}

#[test]
fn slab_seamless_promotion_on_size_and_extents() {
    let tmp = TempDir::new("slab_promote");
    let store = DedupStore::init(&tmp.0, StoreConfig::default()).unwrap();
    store.create_workspace("main").unwrap();
    let backend = DedupWorkspaceBackend::open(store.clone(), "main").unwrap();
    let ws_id = backend.ws_id();
    let slab = store.overlay().slab(ws_id).unwrap();

    // Case A: promote via write crossing 256 KiB.
    let fa = backend
        .create_or_open(&OpsPath::new(b"/grow_write.bin"), Disposition::Create)
        .unwrap();
    let part1 = vec![0xA5u8; 200 * 1024];
    backend.write(fa.file_id, 0, &part1).unwrap();
    assert!(slab.contains(fa.file_id));
    assert!(!store.overlay().file_path(ws_id, fa.file_id).exists());

    let part2 = vec![0x5Au8; 20 * 1024];
    backend.write(fa.file_id, 250 * 1024, &part2).unwrap();
    assert!(!slab.contains(fa.file_id), "promoted file removed from slab");
    assert!(
        store.overlay().file_path(ws_id, fa.file_id).exists(),
        "promoted file exists as loose NTFS file"
    );

    let mut expected_a = vec![0u8; 270 * 1024];
    expected_a[..200 * 1024].copy_from_slice(&part1);
    expected_a[250 * 1024..270 * 1024].copy_from_slice(&part2);
    assert_eq!(backend.read(fa.file_id, 0, expected_a.len()).unwrap(), expected_a);

    // Case B: promote via `set_size` crossing 256 KiB.
    let fb = backend
        .create_or_open(&OpsPath::new(b"/grow_setlen.bin"), Disposition::Create)
        .unwrap();
    let head_b = vec![0x3Cu8; 16 * 1024];
    backend.write(fb.file_id, 0, &head_b).unwrap();
    assert!(slab.contains(fb.file_id));
    backend.set_size(fb.file_id, 300 * 1024).unwrap();
    assert!(!slab.contains(fb.file_id));
    assert!(store.overlay().file_path(ws_id, fb.file_id).exists());

    let got_b = backend.read(fb.file_id, 0, 300 * 1024).unwrap();
    assert_eq!(got_b.len(), 300 * 1024);
    assert_eq!(&got_b[..16 * 1024], head_b.as_slice());
    assert!(got_b[16 * 1024..].iter().all(|&b| b == 0));

    // Case C: promote via > 64 fragmented writes while still < 256 KiB.
    let fc = backend
        .create_or_open(&OpsPath::new(b"/many_extents.bin"), Disposition::Create)
        .unwrap();
    let mut expected_c = vec![0u8; 70 * 1024];
    for i in 0..70usize {
        let block = vec![(i as u8).wrapping_add(1); 1024];
        expected_c[i * 1024..(i + 1) * 1024].copy_from_slice(&block);
        backend.write(fc.file_id, (i * 1024) as u64, &block).unwrap();
    }
    assert!(!slab.contains(fc.file_id), "70 extents must trigger promotion");
    assert!(store.overlay().file_path(ws_id, fc.file_id).exists());
    assert_eq!(backend.read(fc.file_id, 0, expected_c.len()).unwrap(), expected_c);
}

#[test]
fn slab_crash_recovery_truncates_torn_tail_and_reconciles_sizes() {
    let tmp = TempDir::new("slab_crash_recovery");
    let (ws_id, id1, id2, id_mid_promote);
    {
        let store = DedupStore::init(&tmp.0, StoreConfig::default()).unwrap();
        store.create_workspace("main").unwrap();
        let backend = DedupWorkspaceBackend::open(store.clone(), "main").unwrap();
        ws_id = backend.ws_id();

        let f1 = backend
            .create_or_open(&OpsPath::new(b"/one.txt"), Disposition::Create)
            .unwrap();
        let f2 = backend
            .create_or_open(&OpsPath::new(b"/two.txt"), Disposition::Create)
            .unwrap();
        let f3 = backend
            .create_or_open(&OpsPath::new(b"/mid_promote.txt"), Disposition::Create)
            .unwrap();
        id1 = f1.file_id;
        id2 = f2.file_id;
        id_mid_promote = f3.file_id;

        backend.write(id1, 0, b"hello slab crash recovery").unwrap();
        backend.write(id2, 0, b"second file with buffered size").unwrap();
        backend.write(id_mid_promote, 0, b"stale slab payload").unwrap();
        backend.flush().unwrap();
    }

    // Simulate unclean crash:
    // 1. Remove `.clean` marker so `reconcile_overlay_sizes` runs on reopen.
    // 2. Roll back `id2`'s SQLite size to 0 (simulating buffered write lost from SQLite).
    // 3. Append a torn/corrupted partial record to `staging-0.slab`.
    // 4. Write a newer loose file for `id_mid_promote` (simulating crash between loose write and
    //    `REC_DEL` in slab during promotion).
    let ws_dir = tmp.0.join("overlay").join(ws_id.to_string());
    let _ = std::fs::remove_file(ws_dir.join(".clean"));

    {
        let conn = rusqlite::Connection::open(tmp.0.join("meta.v2.sqlite")).unwrap();
        conn.execute(
            "UPDATE inodes SET size = 0 WHERE ws_id = ?1 AND inode_id = ?2",
            rusqlite::params![ws_id as i64, id2 as i64],
        )
        .unwrap();
    }

    let slab_path = ws_dir.join("staging-0.slab");
    let valid_len = std::fs::metadata(&slab_path).unwrap().len();
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&slab_path)
            .unwrap();
        f.write_all(&[1u8, 0, 0, 0, 99, 0, 0, 0, 0xde, 0xad, 0xbe, 0xef, 0x11, 0x22])
            .unwrap();
    }

    let loose_promoted = ws_dir
        .join(format!("{:02x}", (id_mid_promote & 0xff) as u8))
        .join(format!("i{id_mid_promote}.dat"));
    std::fs::create_dir_all(loose_promoted.parent().unwrap()).unwrap();
    std::fs::write(&loose_promoted, b"newer promoted loose payload!").unwrap();

    // Reopen and verify full recovery!
    let store = DedupStore::open(&tmp.0).unwrap();
    let backend = DedupWorkspaceBackend::open(store.clone(), "main").unwrap();

    // Torn tail truncated back to `valid_len` (+ 32-byte `REC_DEL` for `id_mid_promote`).
    let recovered_slab_len = std::fs::metadata(&slab_path).unwrap().len();
    assert_eq!(recovered_slab_len, valid_len + 32);

    let mut b1 = vec![0u8; 64];
    let n1 = backend.read_into(id1, 0, &mut b1).unwrap();
    assert_eq!(&b1[..n1], b"hello slab crash recovery");

    let info2 = backend.lookup_info(&OpsPath::new(b"/two.txt")).unwrap();
    assert_eq!(info2.size, b"second file with buffered size".len() as u64);
    let mut b2 = vec![0u8; 64];
    let n2 = backend.read_into(id2, 0, &mut b2).unwrap();
    assert_eq!(&b2[..n2], b"second file with buffered size");

    let info3 = backend
        .lookup_info(&OpsPath::new(b"/mid_promote.txt"))
        .unwrap();
    assert_eq!(info3.size, b"newer promoted loose payload!".len() as u64);
    let mut b3 = vec![0u8; 64];
    let n3 = backend.read_into(id_mid_promote, 0, &mut b3).unwrap();
    assert_eq!(&b3[..n3], b"newer promoted loose payload!");
}

#[test]
fn copy_progress_counts_only_overlay_payload_and_preserves_independent_writes() {
    let tmp = TempDir::new("copy_progress");
    let src = tmp.0.join("seed");
    std::fs::create_dir_all(src.join("project")).unwrap();
    std::fs::write(src.join("project/packed"), vec![2; 300_000]).unwrap();
    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    store.import_dir(&src, "main", 1, None).unwrap();
    let backend = DedupWorkspaceBackend::open(store, "main").unwrap();
    let loose = vec![4; 2 * 1024 * 1024 + 7];
    for (path, data) in [("/project/small", &b"abc"[..]), ("/project/large", &loose[..])] {
        let file = backend.create_or_open(&OpsPath::new(path.as_bytes()), Disposition::Create).unwrap();
        backend.write(file.file_id, 0, data).unwrap();
    }
    let mut events = vec![];
    let result = backend.copy_tree_with_progress("project", "snapshot", Default::default(), |p| {
        events.push(p);
    }).unwrap();
    assert_eq!(result.chunk_files, 1);
    assert_eq!(result.overlay_bytes, loose.len() as u64 + 3);
    let first = events.first().unwrap();
    assert_eq!((first.files, first.dirs, first.overlay_bytes, first.finalizing), (0, Some(0), 0, false));
    assert!(events.windows(2).all(|p| p[0].overlay_bytes <= p[1].overlay_bytes
        && p[0].files <= p[1].files && p[0].dirs <= p[1].dirs));
    let last = events.last().unwrap();
    assert!(last.finalizing);
    assert_eq!(last.dirs, Some(1));
    assert_eq!((last.files, last.overlay_bytes), (3, result.overlay_bytes));
    let id = |name: &[u8]| backend.lookup_info(&OpsPath::new(name)).unwrap().file_id;
    let copy = id(b"/snapshot/large");
    assert_eq!(backend.read(copy, 0, loose.len()).unwrap(), loose);
    backend.write(copy, 0, b"x").unwrap();
    assert_eq!(backend.read(id(b"/project/large"), 0, 1).unwrap(), [4]);
    assert_eq!(backend.read(id(b"/snapshot/small"), 0, 3).unwrap(), b"abc");
    assert!(backend.copy_tree_with_progress("project", "snapshot/small", Default::default(), |_| {}).is_err());
}

#[test]
fn copy_node_progress_includes_source_root_but_not_destination_parents() {
    let tmp = TempDir::new("copy_nodes");
    let dir = tmp.0.join("store");
    let store = DedupStore::init(&dir, StoreConfig::default()).unwrap();
    store.create_workspace("main").unwrap();
    let backend = DedupWorkspaceBackend::open(store, "main").unwrap();
    for path in ["/project", "/project/child", "/project/child/empty"] {
        backend.mkdir(&OpsPath::new(path.as_bytes())).unwrap();
    }
    backend.flush().unwrap();
    let preview = DedupStore::subtree_summary_readonly(&dir, "main", "project").unwrap();
    assert!(preview.root_is_dir);
    assert_eq!((preview.files, preview.dirs), (0, 2));
    let mut last = None;
    let result = backend.copy_tree_with_progress(
        "project", "new/parents/snapshot", Default::default(), |p| last = Some(p),
    ).unwrap();
    let progress = last.unwrap();
    assert_eq!(result.dirs, 5);
    assert_eq!((progress.files, progress.dirs), (0, Some(preview.dirs + 1)));
    assert!(progress.finalizing);
}

#[test]
fn slab_compaction_clone_and_copy_preserve_all_files() {
    let tmp = TempDir::new("slab_compact_clone_copy");
    let store = DedupStore::init(&tmp.0, StoreConfig::default()).unwrap();
    store.create_workspace("main").unwrap();
    let ws_id;
    {
        let backend = DedupWorkspaceBackend::open(store.clone(), "main").unwrap();
        ws_id = backend.ws_id();

        let keep = backend
            .create_or_open(&OpsPath::new(b"/keep.txt"), Disposition::Create)
            .unwrap();
        backend.write(keep.file_id, 0, b"survives compaction").unwrap();

        let sparse = backend
            .create_or_open(&OpsPath::new(b"/sparse.bin"), Disposition::Create)
            .unwrap();
        backend.set_size(sparse.file_id, 4096).unwrap();

        let gone = backend
            .create_or_open(&OpsPath::new(b"/gone.txt"), Disposition::Create)
            .unwrap();
        backend.write(gone.file_id, 0, &[0xEEu8; 8192]).unwrap();
        backend
            .remove_at(gone.binding.0, &gone.binding.1, gone.file_id)
            .unwrap();

        backend.flush().unwrap();

        // Force generation compaction: staging-0.slab -> staging-1.slab.
        let slab = store.overlay().slab(ws_id).unwrap();
        assert_eq!(slab.active_gen(), 0);
        slab.force_compact().unwrap();
        assert_eq!(slab.active_gen(), 1);
        let ws_dir = store.overlay().workspace_dir(ws_id);
        assert!(ws_dir.join("staging-1.slab").exists());
        assert!(!ws_dir.join("staging-0.slab").exists());

        // Copy slab-backed overlay file via `backend.copy_tree`.
        let cp_sum = backend
            .copy_tree("keep.txt", "keep_copy.txt", fs_dedup::CopyOptions::default())
            .unwrap();
        assert_eq!(cp_sum.files, 1);
    }

    // Clone workspace with slab-backed overlay files.
    let cloned_ws_id = store.clone_workspace("main", "cloned").unwrap();

    // Zero loose files in either original or cloned workspace!
    assert_eq!(
        count_loose_overlay_files(&store.overlay().workspace_dir(ws_id)),
        0
    );
    assert_eq!(
        count_loose_overlay_files(&store.overlay().workspace_dir(cloned_ws_id)),
        0
    );

    // Reopen fresh store to verify persisted generation-1 slab + cloned slab + copied file.
    drop(store);
    let store2 = DedupStore::open(&tmp.0).unwrap();
    {
        let main_b = DedupWorkspaceBackend::open(store2.clone(), "main").unwrap();
        let keep_id = main_b
            .lookup_info(&OpsPath::new(b"/keep.txt"))
            .unwrap()
            .file_id;
        let copy_id = main_b
            .lookup_info(&OpsPath::new(b"/keep_copy.txt"))
            .unwrap()
            .file_id;
        let sparse_id = main_b
            .lookup_info(&OpsPath::new(b"/sparse.bin"))
            .unwrap()
            .file_id;
        let mut buf = vec![0u8; 64];
        let n = main_b.read_into(keep_id, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"survives compaction");
        let n = main_b.read_into(copy_id, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"survives compaction");
        let mut sbuf = vec![1u8; 4096];
        let sn = main_b.read_into(sparse_id, 0, &mut sbuf).unwrap();
        assert_eq!(sn, 4096);
        assert!(sbuf.iter().all(|&b| b == 0));

        let clone_b = DedupWorkspaceBackend::open(store2.clone(), "cloned").unwrap();
        let c_keep = clone_b
            .lookup_info(&OpsPath::new(b"/keep.txt"))
            .unwrap()
            .file_id;
        let n = clone_b.read_into(c_keep, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"survives compaction");
    }

    // Verify `remove_workspace` closes the open staging slab handle cleanly on Windows!
    store2.remove_workspace("cloned").unwrap();
    assert!(!store2.overlay().workspace_dir(cloned_ws_id).exists());
}

#[test]
fn import_dir_to_target_subpath_requires_nonexistent_and_supports_update() {
    let tmp = TempDir::new("import_target_subpath");
    let store_dir = tmp.0.join("store");
    let base_src = tmp.0.join("base_src");
    let lib_src = tmp.0.join("lib_src");
    std::fs::create_dir_all(&base_src).unwrap();
    std::fs::create_dir_all(lib_src.join("sub")).unwrap();

    std::fs::write(base_src.join("root.txt"), b"existing-root-file").unwrap();
    let big_blob: Vec<u8> = (0..400_000usize).map(|i| ((i * 37 + 11) & 0xff) as u8).collect();
    std::fs::write(lib_src.join("bundle.bin"), &big_blob).unwrap();
    std::fs::write(lib_src.join("sub").join("manifest.json"), b"{\"v\":1}").unwrap();
    std::fs::write(lib_src.join("sub").join("old.txt"), b"to-be-removed").unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.import_dir(&base_src, "BossLove_Client", 2, None).unwrap();

    // 1. Fresh import into a nested non-existent target subpath inside an existing non-empty workspace.
    let s1 = store
        .import_dir_to_path(
            &lib_src,
            "BossLove_Client",
            Some("evol_release_261204/Library"),
            4,
            &[],
            false,
            None,
        )
        .unwrap();
    assert_eq!(s1.files, 3);
    assert!(s1.new_unique_bytes >= big_blob.len() as u64);

    // 2. Re-importing into the SAME existing target path without `--update` must fail with AlreadyExists!
    let dup_err = store
        .import_dir_to_path(
            &lib_src,
            "BossLove_Client",
            Some("evol_release_261204/Library"),
            4,
            &[],
            false,
            None,
        )
        .unwrap_err();
    assert!(
        matches!(dup_err, fs_dedup::Error::AlreadyExists(_)),
        "expected AlreadyExists, got {dup_err:?}"
    );

    // 3. Rejects OS drive path or `..` as target path.
    assert!(store
        .import_dir_to_path(&lib_src, "BossLove_Client", Some(r"D:\abs\path"), 2, &[], false, None)
        .is_err());
    assert!(store
        .import_dir_to_path(&lib_src, "BossLove_Client", Some("a/../b"), 2, &[], false, None)
        .is_err());

    // 4. Importing the same directory into a second target path achieves 100% dedup (0 new unique bytes).
    let s2 = store
        .import_dir_to_path(
            &lib_src,
            "BossLove_Client",
            Some("evol_release_261204/Library_v2"),
            4,
            &[],
            false,
            None,
        )
        .unwrap();
    assert_eq!(s2.files, 3);
    assert_eq!(s2.new_unique_bytes, 0);
    assert_eq!(s2.stored_bytes, 0);

    // Verify existing workspace root file AND newly imported subpath files all read back identically.
    {
        let backend = DedupWorkspaceBackend::open(store.clone(), "BossLove_Client").unwrap();
        let root_f = backend.lookup_info(&OpsPath::new(b"/root.txt")).unwrap();
        assert_eq!(
            backend.read(root_f.file_id, 0, root_f.size as usize).unwrap(),
            b"existing-root-file"
        );
        let big_f = backend
            .lookup_info(&OpsPath::new(b"/evol_release_261204/Library/bundle.bin"))
            .unwrap();
        assert_eq!(backend.read(big_f.file_id, 0, big_blob.len()).unwrap(), big_blob);
        let man_f = backend
            .lookup_info(&OpsPath::new(
                b"/evol_release_261204/Library/sub/manifest.json",
            ))
            .unwrap();
        assert_eq!(backend.read(man_f.file_id, 0, 7).unwrap(), b"{\"v\":1}");
    }

    // 5. `--update` on the target subpath skips unchanged files, updates modified, removes deleted.
    std::fs::write(lib_src.join("sub").join("manifest.json"), b"{\"v\":2,\"ok\":true}").unwrap();
    std::fs::remove_file(lib_src.join("sub").join("old.txt")).unwrap();
    std::fs::write(lib_src.join("sub").join("added.txt"), b"new-entry").unwrap();

    let s3 = store
        .import_dir_to_path(
            &lib_src,
            "BossLove_Client",
            Some("evol_release_261204/Library"),
            4,
            &[],
            true,
            None,
        )
        .unwrap();
    assert_eq!(s3.unchanged_files, 1, "bundle.bin must be skipped as unchanged");
    assert_eq!(s3.updated_files, 1, "manifest.json must be updated");
    assert_eq!(s3.removed_entries, 1, "old.txt must be removed");

    let backend = DedupWorkspaceBackend::open(store.clone(), "BossLove_Client").unwrap();
    let man2 = backend
        .lookup_info(&OpsPath::new(
            b"/evol_release_261204/Library/sub/manifest.json",
        ))
        .unwrap();
    assert_eq!(
        backend.read(man2.file_id, 0, man2.size as usize).unwrap(),
        b"{\"v\":2,\"ok\":true}"
    );
    let added = backend
        .lookup_info(&OpsPath::new(
            b"/evol_release_261204/Library/sub/added.txt",
        ))
        .unwrap();
    assert_eq!(backend.read(added.file_id, 0, 9).unwrap(), b"new-entry");
    assert!(backend
        .lookup_info(&OpsPath::new(b"/evol_release_261204/Library/sub/old.txt"))
        .is_err());

    let fsck = store.fsck(false).unwrap();
    assert_eq!(fsck.missing_chunks, 0);
    assert_eq!(fsck.mismatched_refcounts, 0);
}

#[test]
fn import_subpath_cli_auto_resolves_workspace_and_supports_at_syntax() {
    use std::process::Command;

    let tmp = TempDir::new("import_subpath_cli");
    let store_dir = tmp.0.join("store");
    let src_dir = tmp.0.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(src_dir.join("data.bin"), b"subpath-cli-payload").unwrap();

    let bin = env!("CARGO_BIN_EXE_dedupfs");
    let run_ok = |args: &[&str]| {
        let out = Command::new(bin)
            .args(args)
            .env_remove("DEDUPFS_STORE")
            .output()
            .expect("run dedupfs");
        assert!(
            out.status.success(),
            "dedupfs {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // Init store, remove `main`, and create a legacy single workspace `BossLove_Client`.
    run_ok(&["init", store_dir.to_str().unwrap()]);
    run_ok(&["--store", store_dir.to_str().unwrap(), "rm", "main"]);
    run_ok(&["--store", store_dir.to_str().unwrap(), "create", "BossLove_Client"]);

    // 1. Positional `target_path` auto-resolves sole workspace `BossLove_Client`.
    let out1 = run_ok(&[
        "--store",
        store_dir.to_str().unwrap(),
        "import",
        src_dir.to_str().unwrap(),
        "evol_release_261204/Library",
    ]);
    assert!(
        out1.contains("imported `BossLove_Client:evol_release_261204/Library`"),
        "unexpected output: {out1}"
    );

    // 2. Repeating without `--update` fails cleanly (target already exists).
    let dup = Command::new(bin)
        .args([
            "--store",
            store_dir.to_str().unwrap(),
            "import",
            src_dir.to_str().unwrap(),
            "evol_release_261204/Library",
        ])
        .env_remove("DEDUPFS_STORE")
        .output()
        .unwrap();
    assert!(!dup.status.success());

    // 3. `@ws:subpath` syntax works explicitly.
    let out2 = run_ok(&[
        "--store",
        store_dir.to_str().unwrap(),
        "import",
        src_dir.to_str().unwrap(),
        "@BossLove_Client:v2/Library",
    ]);
    assert!(
        out2.contains("imported `BossLove_Client:v2/Library`"),
        "unexpected output: {out2}"
    );

    // Verify both imported subpaths read identically.
    let store = DedupStore::open(&store_dir).unwrap();
    let backend = DedupWorkspaceBackend::open(store, "BossLove_Client").unwrap();
    for p in [
        b"/evol_release_261204/Library/data.bin".as_slice(),
        b"/v2/Library/data.bin".as_slice(),
    ] {
        let info = backend.lookup_info(&OpsPath::new(p)).unwrap();
        assert_eq!(
            backend.read(info.file_id, 0, info.size as usize).unwrap(),
            b"subpath-cli-payload"
        );
    }
}

#[test]
fn parent_dir_mtime_updates_on_all_directory_mutations_and_survives_flush_and_reopen() {
    use fs_dedup::copy::CopyOptions;

    let tmp = TempDir::new("parent_dir_mtime");
    let store_dir = tmp.0.join("store");
    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();

    let old_ts: i64 = 1_700_000_000_000_000_000;
    let final_parent_mtime;
    let final_other_mtime;

    {
        let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
        let parent_id = backend.mkdir(&OpsPath::new(b"/parent")).unwrap();
        let other_id = backend.mkdir(&OpsPath::new(b"/other")).unwrap();
        let src = backend
            .create_or_open(&OpsPath::new(b"/src.txt"), Disposition::Create)
            .unwrap();
        backend.write(src.file_id, 0, b"hello").unwrap();
        backend.flush().unwrap();

        // Warm grandparent listing cache (`/`) so we also verify `read_dir_utf16_cached`
        // reflects child directory mtime bumps immediately.
        let _ = backend.read_dir_utf16_cached(fs_dedup::meta::ROOT_INODE).unwrap();

        // 1. Set buffered (unflushed) old mtime on `parent`, then create a file inside it:
        //    `parent` mtime must advance AND a subsequent `flush()` must NOT roll it back!
        backend
            .set_times(parent_id, None, Some(old_ts), Some(old_ts), None)
            .unwrap();
        assert_eq!(backend.get_info(parent_id).unwrap().times.written, old_ts);

        let created = backend
            .create_or_open(&OpsPath::new(b"/parent/a.txt"), Disposition::Create)
            .unwrap();
        let after_create = backend.get_info(parent_id).unwrap().times;
        assert!(
            after_create.written > old_ts && after_create.changed > old_ts,
            "create must advance parent dir mtime/ctime: {after_create:?}"
        );
        // Verify cached grandparent listing sees the bumped mtime immediately.
        let root_listing = backend
            .read_dir_utf16_cached(fs_dedup::meta::ROOT_INODE)
            .unwrap();
        let listed_parent = root_listing
            .iter()
            .find(|(_, info)| info.file_id == parent_id)
            .expect("parent in root listing");
        assert_eq!(listed_parent.1.times.written, after_create.written);

        // Flush buffered dirty metadata and ensure `parent` did not revert to `old_ts`.
        backend.flush().unwrap();
        assert_eq!(
            backend.get_info(parent_id).unwrap().times.written,
            after_create.written,
            "flush must not overwrite parent dir mtime with stale buffered set_times"
        );

        // 2. `mkdir` inside `parent` advances `parent` mtime.
        backend
            .set_times(parent_id, None, Some(old_ts), Some(old_ts), None)
            .unwrap();
        backend.flush().unwrap();
        let _sub = backend.mkdir(&OpsPath::new(b"/parent/sub")).unwrap();
        let after_mkdir = backend.get_info(parent_id).unwrap().times;
        assert!(
            after_mkdir.written > old_ts && after_mkdir.changed > old_ts,
            "mkdir must advance parent dir mtime/ctime: {after_mkdir:?}"
        );

        // 3. Case-only rename inside `parent` advances `parent` mtime.
        backend
            .set_times(parent_id, None, Some(old_ts), Some(old_ts), None)
            .unwrap();
        backend.flush().unwrap();
        backend
            .rename(&OpsPath::new(b"/parent/a.txt"), &OpsPath::new(b"/parent/A.txt"), false)
            .unwrap();
        let after_case_rename = backend.get_info(parent_id).unwrap().times;
        assert!(
            after_case_rename.written > old_ts && after_case_rename.changed > old_ts,
            "case-only rename must advance parent dir mtime/ctime: {after_case_rename:?}"
        );

        // 4. Cross-directory rename advances BOTH `src_parent` and `dst_parent` mtimes.
        backend
            .set_times(parent_id, None, Some(old_ts), Some(old_ts), None)
            .unwrap();
        backend
            .set_times(other_id, None, Some(old_ts), Some(old_ts), None)
            .unwrap();
        backend.flush().unwrap();
        backend
            .rename(&OpsPath::new(b"/parent/A.txt"), &OpsPath::new(b"/other/A.txt"), false)
            .unwrap();
        let after_move_src = backend.get_info(parent_id).unwrap().times;
        let after_move_dst = backend.get_info(other_id).unwrap().times;
        assert!(
            after_move_src.written > old_ts && after_move_src.changed > old_ts,
            "cross-dir rename must advance src parent mtime/ctime: {after_move_src:?}"
        );
        assert!(
            after_move_dst.written > old_ts && after_move_dst.changed > old_ts,
            "cross-dir rename must advance dst parent mtime/ctime: {after_move_dst:?}"
        );

        // 5. `remove_at` advances `other` mtime.
        backend
            .set_times(other_id, None, Some(old_ts), Some(old_ts), None)
            .unwrap();
        backend.flush().unwrap();
        backend.remove_at(other_id, b"A.txt", created.file_id).unwrap();
        let after_remove = backend.get_info(other_id).unwrap().times;
        assert!(
            after_remove.written > old_ts && after_remove.changed > old_ts,
            "remove_at must advance parent dir mtime/ctime: {after_remove:?}"
        );

        // 6. Store-level `copy_tree` into `other` advances `other` mtime.
        backend
            .set_times(other_id, None, Some(old_ts), Some(old_ts), None)
            .unwrap();
        backend.flush().unwrap();
        backend
            .copy_tree("src.txt", "other/copied.txt", CopyOptions::default())
            .unwrap();
        let after_copy = backend.get_info(other_id).unwrap().times;
        assert!(
            after_copy.written > old_ts && after_copy.changed > old_ts,
            "copy_tree must advance destination parent dir mtime/ctime: {after_copy:?}"
        );

        final_parent_mtime = backend.get_info(parent_id).unwrap().times.written;
        final_other_mtime = backend.get_info(other_id).unwrap().times.written;
    }

    // 7. Reopen cleanly and verify the updated directory mtimes persisted in SQLite.
    drop(store);
    let reopened = DedupStore::open(&store_dir).unwrap();
    let backend = DedupWorkspaceBackend::open(reopened, "ws").unwrap();
    assert_eq!(
        backend.lookup_info(&OpsPath::new(b"/parent")).unwrap().times.written,
        final_parent_mtime
    );
    assert_eq!(
        backend.lookup_info(&OpsPath::new(b"/other")).unwrap().times.written,
        final_other_mtime
    );
}

#[cfg(windows)]
#[test]
fn live_mount_git_untracked_cache_sees_deleted_and_created_files() {
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    let dll = fs_winfsp::loader::default_library();
    if fs_winfsp::handshake::read_version(&dll).is_err() {
        eprintln!("SKIP: WinFsp DLL not loadable at {}", dll.display());
        return;
    }
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("SKIP: git not available in PATH");
        return;
    }

    struct KillOnDrop(Option<Child>);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    let tmp = TempDir::new("live_git_uc");
    let store_dir = tmp.0.join("store");
    let mount_point = tmp.0.join("mnt");

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    drop(store);

    let bin = env!("CARGO_BIN_EXE_dedupfs");
    let mut child_guard = KillOnDrop(Some(
        Command::new(bin)
            .args([
                "--store",
                store_dir.to_str().unwrap(),
                "mount",
                "ws",
                mount_point.to_str().unwrap(),
                "--cache",
                "16M",
                "--dedup-interval",
                "0",
            ])
            .spawn()
            .expect("spawn dedupfs mount"),
    ));

    let ready_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < ready_deadline {
        if std::fs::read_dir(&mount_point).is_ok()
            && fs_dedup::mount::active_mount_info_for_store(&store_dir).is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        std::fs::read_dir(&mount_point).is_ok(),
        "mount point did not become readable"
    );

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&mount_point)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    run_git(&["init"]);
    run_git(&["config", "user.name", "DedupFS Tester"]);
    run_git(&["config", "user.email", "tester@dedupfs.local"]);
    run_git(&["config", "core.untrackedCache", "true"]);

    // Verify Git's own untracked-cache mtime probe passes on a live dedupfs mount!
    run_git(&["update-index", "--test-untracked-cache"]);

    let tool_dir = mount_point.join("Design").join("server_tool_exe");
    std::fs::create_dir_all(&tool_dir).unwrap();
    std::fs::write(tool_dir.join("tracked.txt"), b"tracked").unwrap();
    run_git(&["add", "Design/server_tool_exe/tracked.txt"]);
    run_git(&["commit", "-m", "initial"]);

    // Create untracked files and populate Git's untracked cache via `git status`.
    let tmp_md5 = tool_dir.join("tmp_tables_md5.txt");
    let need_export = tool_dir.join("need_export_tables.txt");
    std::fs::write(&tmp_md5, b"md5-1").unwrap();
    std::fs::write(&need_export, b"export-1").unwrap();
    let st1 = run_git(&["status", "--short"]);
    assert!(
        st1.contains("Design/server_tool_exe/tmp_tables_md5.txt")
            && st1.contains("Design/server_tool_exe/need_export_tables.txt"),
        "expected untracked files in first git status: {st1:?}"
    );

    // Delete both files and immediately check `git status`: neither may linger in the cache!
    std::fs::remove_file(&tmp_md5).unwrap();
    std::fs::remove_file(&need_export).unwrap();
    let st2 = run_git(&["status", "--short"]);
    assert!(
        !st2.contains("tmp_tables_md5.txt") && !st2.contains("need_export_tables.txt"),
        "deleted files leaked from git untracked cache: {st2:?}"
    );

    // Create, rename, and delete another untracked file inside the same directory.
    let a_path = tool_dir.join("ephemeral_a.txt");
    let b_path = tool_dir.join("ephemeral_b.txt");
    std::fs::write(&a_path, b"a").unwrap();
    let st3 = run_git(&["status", "--short"]);
    assert!(st3.contains("Design/server_tool_exe/ephemeral_a.txt"), "st3={st3:?}");

    std::fs::rename(&a_path, &b_path).unwrap();
    let st4 = run_git(&["status", "--short"]);
    assert!(
        !st4.contains("ephemeral_a.txt") && st4.contains("Design/server_tool_exe/ephemeral_b.txt"),
        "rename not observed by git untracked cache: {st4:?}"
    );

    std::fs::remove_file(&b_path).unwrap();
    let st5 = run_git(&["status", "--short"]);
    assert!(
        st5.trim().is_empty(),
        "working tree should be clean after deleting renamed file: {st5:?}"
    );

    let umount_out = Command::new(bin)
        .args(["umount", mount_point.to_str().unwrap()])
        .output()
        .expect("run dedupfs umount");
    assert!(
        umount_out.status.success(),
        "umount failed: stdout={} stderr={}",
        String::from_utf8_lossy(&umount_out.stdout),
        String::from_utf8_lossy(&umount_out.stderr)
    );
    let mut child = child_guard.0.take().unwrap();
    let wait_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "mount exited with {status:?}");
            break;
        }
        if Instant::now() >= wait_deadline {
            let _ = child.kill();
            panic!("mount process did not exit after umount");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn reparse_roundtrip_copy_and_corruption() {
    use fs_winfsp::file_info::{file_info, REPARSE, SYMLINK_TAG};
    let tmp = TempDir::new("reparse");
    let root = tmp.0.join("store");
    let store = DedupStore::init(&root, StoreConfig::default()).unwrap();
    store.create_workspace("main").unwrap();
    // Stand in for a v2 store created before reparse points.
    store
        .open_conn()
        .unwrap()
        .execute_batch(
            "DROP TRIGGER no_link_child; DROP TRIGGER no_link_move;
         DROP TRIGGER drop_reparse; DROP TABLE inode_reparse;",
        )
        .unwrap();
    drop(store);
    let store = DedupStore::open(&root).unwrap();
    let backend = DedupWorkspaceBackend::open(store.clone(), "main").unwrap();
    let data = [
        12, 0, 0, 160, 14, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 1, 0, 0, 0, b'x', 0,
    ];
    let file = backend
        .create_or_open(&OpsPath::new(b"file"), Disposition::Create)
        .unwrap()
        .file_id;
    let dir = backend.mkdir(&OpsPath::new(b"dir")).unwrap();
    assert!(backend.change_reparse(0, &data, false).is_err());
    for id in [file, dir] {
        backend.change_reparse(id, &data, false).unwrap();
        backend
            .set_attributes(id, fs_winfsp::Attributes(2))
            .unwrap();
        let info = file_info(&backend.get_info(id).unwrap()).unwrap();
        assert_eq!(info.file_attributes & (REPARSE | 2), REPARSE | 2);
        assert_eq!(info.reparse_tag, SYMLINK_TAG);
        assert_eq!(backend.get_reparse(id).unwrap().unwrap(), data);
    }
    assert!(backend.write(file, 0, b"bad").is_err());
    assert!(backend.set_size(file, 1).is_err());
    assert!(backend.mkdir(&OpsPath::new(b"dir/child")).is_err());
    backend
        .copy_tree("dir", "other", Default::default())
        .unwrap();
    let copy = backend.open_dir(&OpsPath::new(b"other")).unwrap();
    assert_eq!(backend.get_reparse(copy).unwrap().unwrap(), data);
    let delete = [12, 0, 0, 160, 0, 0, 0, 0];
    backend.change_reparse(dir, &delete, true).unwrap();
    backend.mkdir(&OpsPath::new(b"dir/child")).unwrap();
    assert!(backend.change_reparse(dir, &data, false).is_err());
    drop(backend);
    store.clone_workspace("main", "clone").unwrap();
    let clone = DedupWorkspaceBackend::open(store.clone(), "clone").unwrap();
    assert_eq!(clone.get_reparse(file).unwrap().unwrap(), data);
    clone.change_reparse(file, &delete, true).unwrap();
    clone.write(file, 0, b"normal").unwrap();
    assert!(clone.change_reparse(file, &data, false).is_err());
    drop(clone);
    store.remove_workspace("clone").unwrap();
    store.fsck(false).unwrap();
    store
        .open_conn()
        .unwrap()
        .execute("UPDATE inode_reparse SET data=zeroblob(20)", [])
        .unwrap();
    assert!(store.fsck(false).is_err());
    assert!(store.fsck(true).is_err());
}

#[cfg(windows)]
#[test]
fn import_preserves_junction_without_traversing_its_target() {
    use fs_winfsp::file_info::{file_info, JUNCTION_TAG};
    let tmp = TempDir::new("junction");
    let source = tmp.0.join("source");
    let external = tmp.0.join("external");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&external).unwrap();
    std::fs::write(external.join("keep"), b"target").unwrap();
    let result = std::process::Command::new("cmd.exe")
        .current_dir(&source)
        .args(["/d", "/c", "mklink", "/J", "alias", r"..\external"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");

    let store = DedupStore::init(tmp.0.join("store"), StoreConfig::default()).unwrap();
    let first = store.import_dir(&source, "main", 1, None).unwrap();
    assert_eq!(first.files, 0);
    let inspect = || {
        let backend = DedupWorkspaceBackend::open(store.clone(), "main").unwrap();
        let id = backend.open_dir(&OpsPath::new(b"alias")).unwrap();
        let info = file_info(&backend.get_info(id).unwrap()).unwrap();
        assert_eq!(info.reparse_tag, JUNCTION_TAG);
        assert!(backend.read_dir(id).unwrap().is_empty());
        (id, backend.get_reparse(id).unwrap().unwrap())
    };
    let original = inspect();
    let update = store.import_dir_update(&source, "main", 1, None).unwrap();
    assert_eq!(update.removed_entries, 0);
    assert_eq!(inspect(), original);
    std::fs::remove_dir(source.join("alias")).unwrap();
    let update = store.import_dir_update(&source, "main", 1, None).unwrap();
    assert_eq!(update.removed_entries, 1);
    assert_eq!(std::fs::read(external.join("keep")).unwrap(), b"target");
    store.fsck(false).unwrap();
}

#[cfg(windows)]
#[test]
fn offline_rename_is_exclusive_atomic_and_preserves_identity() {
    let tmp = TempDir::new("offline-rename");
    let store = DedupStore::init(&tmp.0, StoreConfig::default()).unwrap();
    store.create_workspace("ws").unwrap();
    let b = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    let dir = b.mkdir(&OpsPath::new(b"A")).unwrap();
    b.mkdir(&OpsPath::new(b"B")).unwrap();
    let file = b.create_or_open(&OpsPath::new(b"A/x"), Disposition::Create).unwrap().file_id;
    b.write(file, 0, b"preserved").unwrap();
    let rename = |src, id, dst| DedupStore::rename_offline(&tmp.0, "ws", src, id, dst);
    assert!(rename("A", dir, "new").is_err());
    drop(b);
    let db = store.open_conn().unwrap();
    db.execute_batch("CREATE TRIGGER abort_rename AFTER UPDATE ON inodes BEGIN SELECT RAISE(ABORT,'fail'); END;").unwrap();
    drop(db);
    drop(store);
    assert!(rename("A", dir, "new").is_err());
    let store = DedupStore::open(&tmp.0).unwrap();
    let db = store.open_conn().unwrap();
    db.execute_batch("DROP TRIGGER abort_rename").unwrap();
    drop(db);
    drop(store);
    assert!(rename("A", dir + 1, "new").is_err());
    assert!(rename("A", dir, "../new").is_err());
    assert!(matches!(rename("A", dir, "b"), Err(fs_dedup::Error::AlreadyExists(_))));
    rename("A", dir, "a").unwrap();
    assert!(rename("A", dir, "stale").is_err());
    rename("a", dir, "项目").unwrap();
    rename("项目/x", file, "ArtifactDB").unwrap();
    let items = DedupStore::list_dir_readonly(&tmp.0, "ws", "项目").unwrap();
    assert_eq!(items[0].inode, file.to_string());
    assert_eq!(items[0].name, "ArtifactDB");
    let store = DedupStore::open(&tmp.0).unwrap();
    assert!(store.open_conn().unwrap().query_row(
        "SELECT pinned_overlay FROM inodes WHERE inode_id=?1", [file as i64], |r| r.get::<_, bool>(0),
    ).unwrap());
    let b = DedupWorkspaceBackend::open(store, "ws").unwrap();
    assert_eq!(b.read(file, 0, 9).unwrap(), b"preserved");
}
