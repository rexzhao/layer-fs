//! Regression tests for crash recovery, mount liveness detection, one-shot scrub,
//! GC/fsck concurrency & efficiency, and O(1) import epoch lookup.

use fs_dedup::{Codec, DedupStore, DedupWorkspaceBackend, Error, StoreConfig};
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
            "fs-dedup-rec-{label}-{}-{seq}",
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

/// Problem 1a: Scrub must mark corrupt chunks in-place (`corrupt = 1`) instead of deleting the
/// row, so re-importing identical content into a second workspace repairs the row in-place with
/// refcount = 2 (healing ws1 too) and removing ws1 leaves ws2's chunk intact after GC.
#[test]
fn p1a_corrupt_chunk_in_place_marking_preserves_refcounts_on_reimport_and_remove_ws() {
    let tmp = TempDir::new("p1a_corrupt_refcount");
    let store_dir = tmp.0.join("store");
    let src1 = tmp.0.join("src1");
    let src2 = tmp.0.join("src2");
    std::fs::create_dir_all(&src1).unwrap();
    std::fs::create_dir_all(&src2).unwrap();

    let payload = b"P1A-SHARED-CHUNK-DATA-0123456789ABCDEF".repeat(1024);
    std::fs::write(src1.join("shared.bin"), &payload).unwrap();
    std::fs::write(src2.join("shared.bin"), &payload).unwrap();

    let cfg = StoreConfig {
        codec: Codec::None,
        verify_reads: false, // Even with verify_reads=false, corrupt=1 MUST fail reads!
        ..StoreConfig::default()
    };
    let store = DedupStore::init(&store_dir, cfg).unwrap();
    let s1 = store.import_dir(&src1, "ws1", 2, None).unwrap();
    let ws1_id = s1.ws_id;

    // Simulate interrupted import on ws1 and flip a payload byte inside the unsealed pack.
    let (pack_id, offset) = {
        let conn = store.open_conn().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO import_state (ws_id, in_progress, epoch) VALUES (?1, 1, 1)",
            rusqlite::params![ws1_id as i64],
        )
        .unwrap();
        let (pid, off): (i64, i64) = conn
            .query_row("SELECT pack_id, offset FROM chunks LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        (pid as u64, off as usize)
    };
    let pack_file = fs_dedup::pack::pack_path(&store_dir.join("packs"), pack_id);
    let mut bytes = std::fs::read(&pack_file).unwrap();
    bytes[offset + 48 + 7] ^= 0xFF;
    std::fs::write(&pack_file, &bytes).unwrap();
    drop(store);

    // Reopen: scrub marks chunk corrupt=1 while keeping row and refcount=1 intact.
    let store = DedupStore::open(&store_dir).unwrap();
    {
        let conn = store.open_conn().unwrap();
        let (refcount, corrupt): (i64, i64) = conn
            .query_row("SELECT refcount, corrupt FROM chunks LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(refcount, 1, "corrupt chunk must keep its refcount");
        assert_eq!(corrupt, 1, "corrupt chunk must be marked corrupt = 1");
    }

    // Even with verify_reads = false, reading ws1/shared.bin MUST fail (never return corrupt bytes).
    {
        let b1 = DedupWorkspaceBackend::open(store.clone(), "ws1").unwrap();
        let f = b1
            .create_or_open(&OpsPath::new(b"/shared.bin"), Disposition::Open)
            .unwrap();
        assert!(
            b1.read(f.file_id, 0, payload.len()).is_err(),
            "reading a corrupt=1 chunk must return an error even when verify_reads=false"
        );
    }

    // `fsck(false)` (without --verify-packs) must report corrupt_chunks = 1 and zero drift.
    let check1 = store.fsck(false).unwrap();
    assert_eq!(check1.corrupt_chunks, 1);
    assert_eq!(check1.missing_chunks, 0);
    assert_eq!(check1.mismatched_refcounts, 0);
    assert_eq!(check1.pack_accounting_diffs, 0);

    // Import identical content into ws2 -> repairs the chunk row in-place with refcount = 2!
    store.import_dir(&src2, "ws2", 2, None).unwrap();
    {
        let conn = store.open_conn().unwrap();
        let (refcount, corrupt): (i64, i64) = conn
            .query_row("SELECT refcount, corrupt FROM chunks LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(refcount, 2, "repaired chunk must preserve ws1 + ws2 refs");
        assert_eq!(corrupt, 0, "repaired chunk must clear corrupt flag");
    }

    // Both ws1 and ws2 read back 100% intact!
    for ws in ["ws1", "ws2"] {
        let b = DedupWorkspaceBackend::open(store.clone(), ws).unwrap();
        let f = b
            .create_or_open(&OpsPath::new(b"/shared.bin"), Disposition::Open)
            .unwrap();
        assert_eq!(b.read(f.file_id, 0, payload.len()).unwrap(), payload);
    }

    // Removing ws1 must drop refcount 2 -> 1 (NOT 0!) and GC must keep ws2's data alive!
    store.remove_workspace("ws1").unwrap();
    store.gc(0).unwrap();
    {
        let b2 = DedupWorkspaceBackend::open(store.clone(), "ws2").unwrap();
        let f = b2
            .create_or_open(&OpsPath::new(b"/shared.bin"), Disposition::Open)
            .unwrap();
        assert_eq!(b2.read(f.file_id, 0, payload.len()).unwrap(), payload);
    }
    let check2 = store.fsck_with_options(false, true).unwrap();
    assert_eq!(check2.corrupt_chunks, 0);
    assert_eq!(check2.missing_chunks, 0);
    assert_eq!(check2.mismatched_refcounts, 0);
    assert_eq!(check2.orphan_chunks, 0);
    assert_eq!(check2.pack_accounting_diffs, 0);
}

/// Problem 1b: When a corrupt chunk is NOT repaired, deleting workspaces decrements its refcount
/// cleanly without double-counting `packs.dead_bytes`, and deletes the row once refcount hits 0.
#[test]
fn p1b_corrupt_chunk_survives_ws_delete_with_exact_refcount_when_not_repaired() {
    let tmp = TempDir::new("p1b_corrupt_remove");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();

    let payload = b"P1B-UNREPAIRED-CORRUPT-CHUNK-01234567".repeat(1024);
    std::fs::write(src.join("file.bin"), &payload).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    let s1 = store.import_dir(&src, "ws1", 2, None).unwrap();
    store.clone_workspace("ws1", "ws2").unwrap();

    let (pack_id, offset) = {
        let conn = store.open_conn().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO import_state (ws_id, in_progress, epoch) VALUES (?1, 1, 1)",
            rusqlite::params![s1.ws_id as i64],
        )
        .unwrap();
        let (pid, off): (i64, i64) = conn
            .query_row("SELECT pack_id, offset FROM chunks LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        (pid as u64, off as usize)
    };
    let pack_file = fs_dedup::pack::pack_path(&store_dir.join("packs"), pack_id);
    let mut bytes = std::fs::read(&pack_file).unwrap();
    bytes[offset + 48 + 3] ^= 0xFF;
    std::fs::write(&pack_file, &bytes).unwrap();
    drop(store);

    let store = DedupStore::open(&store_dir).unwrap();
    let c1 = store.fsck(false).unwrap();
    assert_eq!(c1.corrupt_chunks, 1);
    assert_eq!(c1.mismatched_refcounts, 0);
    assert_eq!(c1.pack_accounting_diffs, 0);

    // Delete ws1 -> refcount drops 2 -> 1, row stays corrupt = 1, pack accounting stays exact.
    store.remove_workspace("ws1").unwrap();
    {
        let conn = store.open_conn().unwrap();
        let (refcount, corrupt): (i64, i64) = conn
            .query_row("SELECT refcount, corrupt FROM chunks LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(refcount, 1);
        assert_eq!(corrupt, 1);
    }
    let c2 = store.fsck(false).unwrap();
    assert_eq!(c2.corrupt_chunks, 1);
    assert_eq!(c2.mismatched_refcounts, 0);
    assert_eq!(c2.pack_accounting_diffs, 0);

    // Delete ws2 -> refcount hits 0, row is deleted, dead_bytes is NOT double-counted!
    store.remove_workspace("ws2").unwrap();
    let c3 = store.fsck(false).unwrap();
    assert_eq!(c3.total_chunks, 0);
    assert_eq!(c3.corrupt_chunks, 0);
    assert_eq!(c3.missing_chunks, 0);
    assert_eq!(c3.pack_accounting_diffs, 0);
}

/// Problem 1c (S1b): A transient Windows sharing violation (`share_mode(0)`) on an unsealed pack
/// file during `DedupStore::open()` MUST NOT fail `open()` and MUST NOT falsely mark healthy
/// chunks as `corrupt = 1`.
#[cfg(windows)]
#[test]
fn p1c_transient_io_error_during_scrub_does_not_mark_corrupt_or_fail_open() {
    use std::os::windows::fs::OpenOptionsExt;

    let tmp = TempDir::new("p1c_transient_io");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();

    let payload = b"P1C-HEALTHY-PACK-LOCKED-BY-AV-SCANNER".repeat(1024);
    std::fs::write(src.join("keep.bin"), &payload).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    let s1 = store.import_dir(&src, "ws1", 2, None).unwrap();

    let pack_id: u64 = {
        let conn = store.open_conn().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO import_state (ws_id, in_progress, epoch) VALUES (?1, 1, 1)",
            rusqlite::params![s1.ws_id as i64],
        )
        .unwrap();
        conn.query_row("SELECT pack_id FROM chunks LIMIT 1", [], |r| {
            Ok(r.get::<_, i64>(0)? as u64)
        })
        .unwrap()
    };
    drop(store);

    // Hold an exclusive Windows file handle (`share_mode(0)`) on pack 1 to simulate an external
    // scanner/backup lock (OS error 32 ERROR_SHARING_VIOLATION).
    let pack_file = fs_dedup::pack::pack_path(&store_dir.join("packs"), pack_id);
    let exclusive_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&pack_file)
        .expect("lock pack exclusively");

    // 1. `DedupStore::open` must succeed (deferring scrub on transient I/O error).
    let opened = DedupStore::open(&store_dir).expect("open must not fail on transient pack lock");

    // 2. Healthy chunk MUST NOT have been marked `corrupt = 1`!
    {
        let conn = opened.open_conn().unwrap();
        let corrupt_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM chunks WHERE corrupt != 0", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            corrupt_count, 0,
            "transient sharing violation must NEVER mark healthy chunks corrupt"
        );
    }
    drop(opened);
    drop(exclusive_lock);

    // 3. Once the external lock is released, reopening verifies cleanly and data reads back intact.
    let recovered = DedupStore::open(&store_dir).unwrap();
    let backend = DedupWorkspaceBackend::open(recovered.clone(), "ws1").unwrap();
    let f = backend
        .create_or_open(&OpsPath::new(b"/keep.bin"), Disposition::Open)
        .unwrap();
    assert_eq!(backend.read(f.file_id, 0, payload.len()).unwrap(), payload);
    drop(backend);

    let check = recovered.fsck_with_options(false, true).unwrap();
    assert_eq!(check.corrupt_chunks, 0);
    assert_eq!(check.missing_chunks, 0);
    assert_eq!(check.mismatched_refcounts, 0);
    assert_eq!(check.pack_accounting_diffs, 0);

    // Reference `Error` so unused-import lint stays quiet across cfg targets.
    let _: fn() -> Option<Error> = || None;
}

/// Problem 2 (offline lock semantics): Stale `.lock` files under `<store>/mounts/` are cleaned
/// up automatically, while an open `FILE_SHARE_READ`-only `.lock` handle blocks `import`, `gc`,
/// and `fsck --fix` immediately even when no named pipe exists yet!
#[cfg(windows)]
#[test]
fn p2_mount_liveness_lock_detects_live_handle_and_cleans_stale_lock() {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;

    let tmp = TempDir::new("p2_liveness_lock");
    let store_dir = tmp.0.join("store");
    let src1 = tmp.0.join("src1");
    let src2 = tmp.0.join("src2");
    std::fs::create_dir_all(&src1).unwrap();
    std::fs::create_dir_all(&src2).unwrap();
    std::fs::write(src1.join("a.txt"), b"hello-ws1").unwrap();
    std::fs::write(src2.join("b.txt"), b"hello-ws2").unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.import_dir(&src1, "ws1", 2, None).unwrap();

    // 1. Stale (closed) lock file must be detected as dead and cleaned up automatically.
    let stale_lock = store_dir.join("mounts").join("mount-999999-stale.lock");
    std::fs::write(&stale_lock, b"stale").unwrap();
    assert!(
        fs_dedup::mount::has_active_mount_lock(&store_dir).is_none(),
        "stale closed lock file must not report active mount"
    );
    assert!(
        !stale_lock.exists(),
        "stale closed lock file must be cleaned up"
    );

    // 2. Live lock file held with FILE_SHARE_READ (no pipe, no LOCALAPPDATA record) MUST
    //    immediately block `import`, `gc`, and `fsck --fix`!
    let live_lock_path = store_dir.join("mounts").join("mount-123456-live.lock");
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    let mut live_handle = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .share_mode(FILE_SHARE_READ)
        .open(&live_lock_path)
        .unwrap();
    live_handle
        .write_all(br#"{"pid":123456,"store":"x","workspace":"ws1","mount_point":"M:\\mnt","pipe_name":"p"}"#)
        .unwrap();
    live_handle.flush().unwrap();

    assert_eq!(
        fs_dedup::mount::has_active_mount_lock(&store_dir).as_deref(),
        Some("M:\\mnt")
    );
    assert_eq!(
        fs_dedup::mount::active_mount_for_store(&store_dir).as_deref(),
        Some("M:\\mnt")
    );
    assert!(
        store.import_dir(&src2, "ws2", 1, None).is_err(),
        "import must be refused while liveness lock is held"
    );
    assert!(
        store.gc(0).is_err(),
        "gc must be refused while liveness lock is held"
    );
    assert!(
        store.fsck_with_options(true, false).is_err(),
        "fsck --fix must be refused while liveness lock is held"
    );

    // Even with no candidates, offline dedup can compact the overlay.
    assert!(store.dedup_workspace(None, 0, |_, _| false).unwrap_err()
        .to_string().contains("refusing offline dedup"));

    // 3. Releasing the handle simulates process exit/crash: next check cleans it up and unblocks ops.
    drop(live_handle);
    assert!(fs_dedup::mount::has_active_mount_lock(&store_dir).is_none());
    assert!(!live_lock_path.exists());
    store.dedup_workspace(None, 0, |_, _| false).unwrap();
    store.import_dir(&src2, "ws2", 1, None).unwrap();
}

/// Problem 3: Once an interrupted import's unsealed packs have been scrubbed, those packs are
/// sealed (`sealed = 1`), `import_state.scrubbed` is set to `1`, and subsequent `open()` /
/// `import` / `gc` calls do NOT re-scan those packs again (while R3 `--update` still sees
/// `in_progress = 1` & `epoch` for the interrupted workspace).
#[test]
fn p3_scrub_runs_once_seals_unsealed_packs_and_skips_reopen_rescan() {
    let tmp = TempDir::new("p3_one_shot_scrub");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();

    let payload = b"P3-ONE-SHOT-SCRUB-PACK-DATA-0123456789".repeat(1024);
    std::fs::write(src.join("file.bin"), &payload).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    let s1 = store.import_dir(&src, "ws1", 2, None).unwrap();
    let ws1_id = s1.ws_id;

    let (pack_id, offset) = {
        let conn = store.open_conn().unwrap();
        let (pid, off): (i64, i64) = conn
            .query_row("SELECT pack_id, offset FROM chunks LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        // Simulate an interrupted import (unsealed pack + in_progress = 1, scrubbed = 0).
        conn.execute(
            "INSERT OR REPLACE INTO import_state (ws_id, in_progress, epoch, scrubbed) VALUES (?1, 1, 1, 0)",
            rusqlite::params![ws1_id as i64],
        )
        .unwrap();
        (pid as u64, off as usize)
    };
    drop(store);

    // First open: scrubs pack 1 (healthy), seals pack 1 (`sealed = 1`), sets `scrubbed = 1`.
    let opened1 = DedupStore::open(&store_dir).unwrap();
    {
        let conn = opened1.open_conn().unwrap();
        let sealed: i64 = conn
            .query_row(
                "SELECT sealed FROM packs WHERE pack_id = ?1",
                rusqlite::params![pack_id as i64],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sealed, 1, "scrub must seal checked unsealed packs");
        let (in_prog, scrubbed): (i64, i64) = conn
            .query_row(
                "SELECT in_progress, scrubbed FROM import_state WHERE ws_id = ?1",
                rusqlite::params![ws1_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(in_prog, 1, "in_progress must remain 1 until recovery update finishes");
        assert_eq!(scrubbed, 1, "scrub must mark import_state.scrubbed = 1");
    }
    drop(opened1);

    // Now flip a byte in pack 1 (simulating post-scrub bitrot — NOT an interrupted import) and
    // reopen: because scrub already completed (`scrubbed = 1` and `sealed = 1`), the second open
    // MUST NOT re-run scrub, so `chunks.corrupt` remains 0!
    let pack_file = fs_dedup::pack::pack_path(&store_dir.join("packs"), pack_id);
    let mut bytes = std::fs::read(&pack_file).unwrap();
    bytes[offset + 48 + 4] ^= 0xFF;
    std::fs::write(&pack_file, &bytes).unwrap();

    let opened2 = DedupStore::open(&store_dir).unwrap();
    {
        let conn = opened2.open_conn().unwrap();
        let corrupt: i64 = conn
            .query_row("SELECT corrupt FROM chunks LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            corrupt, 0,
            "second open must NOT re-run unsealed scrub once scrubbed = 1"
        );
    }

    // `fsck --verify-packs` still catches the post-scrub corruption on explicit demand!
    assert_eq!(opened2.fsck_with_options(false, true).unwrap().corrupt_chunks, 1);

    // And R3 `--update` on `ws1` STILL sees `in_progress = 1` and re-verifies `file.bin`!
    let src2 = tmp.0.join("src2");
    std::fs::create_dir_all(&src2).unwrap();
    std::fs::write(src2.join("other.bin"), b"P3-NEW-PACK-CONTENT-0123456789".repeat(512)).unwrap();
    opened2.import_dir(&src2, "ws2", 2, None).unwrap();
    // Verify ws2 wrote to a NEW pack (> pack_id) instead of resuming the sealed pack 1.
    {
        let conn = opened2.open_conn().unwrap();
        let max_pack_id: i64 = conn
            .query_row("SELECT MAX(pack_id) FROM packs", [], |r| r.get(0))
            .unwrap();
        assert!(
            max_pack_id as u64 > pack_id,
            "new writes after scrub must roll to a new pack rather than resuming sealed pack {pack_id}"
        );
    }
}

/// Problem 4b: Read-only `fsck --verify-packs` runs lock-free on healthy stores without blocking
/// on `pack.lock`, and acquires `pack.lock` only to re-verify suspects so real corruption is
/// still detected cleanly.
#[cfg(windows)]
#[test]
fn p4_fsck_verify_packs_runs_without_holding_pack_lock_and_rechecks_suspects() {
    use std::os::windows::fs::OpenOptionsExt;

    let tmp = TempDir::new("p4_fsck_lockfree");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.bin"), b"P4-FSCK-LOCKFREE-AAA".repeat(1024)).unwrap();
    std::fs::write(src.join("b.bin"), b"P4-FSCK-LOCKFREE-BBB".repeat(1024)).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    store.import_dir(&src, "ws1", 2, None).unwrap();

    // Hold `<store>/pack.lock` exclusively to simulate a concurrent writer: read-only
    // `fsck --verify-packs` on healthy packs MUST succeed without waiting on `pack.lock`!
    let pack_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .share_mode(0)
        .open(store_dir.join("pack.lock"))
        .unwrap();

    let clean = store
        .fsck_with_options(false, true)
        .expect("read-only fsck --verify-packs must not block on pack.lock for healthy store");
    assert!(clean.verified_chunks >= 2);
    assert_eq!(clean.corrupt_chunks, 0);
    drop(pack_lock);

    // Corrupt 1 chunk byte -> `fsck --verify-packs` re-checks under `pack.lock` and confirms it.
    let (pack_id, offset) = {
        let conn = store.open_conn().unwrap();
        let (pid, off): (i64, i64) = conn
            .query_row("SELECT pack_id, offset FROM chunks LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        (pid as u64, off as usize)
    };
    let pack_file = fs_dedup::pack::pack_path(&store_dir.join("packs"), pack_id);
    let mut bytes = std::fs::read(&pack_file).unwrap();
    bytes[offset + 48 + 5] ^= 0xFF;
    std::fs::write(&pack_file, &bytes).unwrap();

    let dirty = store.fsck_with_options(false, true).unwrap();
    assert_eq!(dirty.corrupt_chunks, 1);
}

/// Problem 5: Clean import completion retains the `import_state` row with `in_progress = 0` and
/// `epoch = current_epoch`, so subsequent imports compute the next monotonic epoch in O(1)
/// without scanning `inodes` and without falsely triggering interrupted-import recovery.
#[test]
fn p5_import_state_persists_completed_epoch_for_o1_lookup() {
    let tmp = TempDir::new("p5_import_epoch");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.bin"), b"P5-EPOCH-FILE-A-0123456789".repeat(256)).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    let s1 = store.import_dir(&src, "ws1", 2, None).unwrap();
    let ws1_id = s1.ws_id;

    // Clean import must keep row `(ws1_id, in_progress=0, epoch>0, scrubbed=1)`.
    let epoch1: i64 = {
        let conn = store.open_conn().unwrap();
        let (in_prog, ep, scrubbed): (i64, i64, i64) = conn
            .query_row(
                "SELECT in_progress, epoch, scrubbed FROM import_state WHERE ws_id = ?1",
                rusqlite::params![ws1_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(in_prog, 0, "clean import must set in_progress = 0");
        assert_eq!(scrubbed, 1, "clean import must set scrubbed = 1");
        assert!(ep > 0, "clean import must persist positive epoch");
        ep
    };

    // Advance `import_state.epoch` far ahead of wall clock (`inodes` still has `epoch1`), then
    // add `b.bin` and run `--update`. Next epoch MUST advance past the bumped `import_state.epoch`
    // (proving O(1) lookup from `import_state`), while `a.bin` keeps its fast-skip (`unchanged = 1`)!
    let bumped_epoch = epoch1 + 10_000_000_000_000;
    {
        let conn = store.open_conn().unwrap();
        conn.execute(
            "UPDATE import_state SET epoch = ?1 WHERE ws_id = ?2",
            rusqlite::params![bumped_epoch, ws1_id as i64],
        )
        .unwrap();
    }
    std::fs::write(src.join("b.bin"), b"P5-EPOCH-FILE-B-9876543210".repeat(256)).unwrap();
    let s2 = store.import_dir_update(&src, "ws1", 2, None).unwrap();
    assert_eq!(
        s2.unchanged_files, 1,
        "in_progress=0 row must NOT disable size/mtime fast-skip"
    );
    assert_eq!(s2.files, 2);

    {
        let conn = store.open_conn().unwrap();
        let (in_prog, ep2, scrubbed): (i64, i64, i64) = conn
            .query_row(
                "SELECT in_progress, epoch, scrubbed FROM import_state WHERE ws_id = ?1",
                rusqlite::params![ws1_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(in_prog, 0);
        assert_eq!(scrubbed, 1);
        assert!(
            ep2 > bumped_epoch,
            "new import epoch ({ep2}) must advance monotonically from import_state.epoch ({bumped_epoch})"
        );
        let b_epoch: i64 = conn
            .query_row(
                "SELECT i.import_epoch FROM dentries d JOIN inodes i ON i.ws_id = d.ws_id AND i.inode_id = d.child_id
                 WHERE d.ws_id = ?1 AND display_name(d.folded_name,d.case_mask) = X'622E62696E'",
                rusqlite::params![ws1_id as i64],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(b_epoch, ep2);
    }
}

/// T1: Before marking checked unsealed packs `sealed = 1` and setting `import_state.scrubbed = 1`,
/// scrub MUST durably `sync_data()` each unsealed pack file. If opening/syncing a pack fails
/// (simulated via read-only pack file, where read-only chunk verification passes but write-open for
/// `sync_data` fails), scrub must abort without sealing the pack or setting `scrubbed = 1`, then
/// succeed and seal cleanly once writable again.
#[test]
fn t1_scrub_syncs_unsealed_packs_before_sealing_and_aborts_on_sync_error() {
    let tmp = TempDir::new("t1_scrub_sync");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let payload = b"T1-SCRUB-SYNC-BEFORE-SEAL-0123456789".repeat(1024);
    std::fs::write(src.join("file.bin"), &payload).unwrap();

    let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
    let s1 = store.import_dir(&src, "ws1", 2, None).unwrap();
    let ws1_id = s1.ws_id;

    let pack_id: u64 = {
        let conn = store.open_conn().unwrap();
        let pid: i64 = conn
            .query_row("SELECT pack_id FROM chunks LIMIT 1", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO import_state (ws_id, in_progress, epoch, scrubbed) VALUES (?1, 1, 1, 0)",
            rusqlite::params![ws1_id as i64],
        )
        .unwrap();
        pid as u64
    };
    drop(store);

    // Make pack 1 read-only so chunk reads/BLAKE3 verification succeed, while write-open for
    // `sync_data()` fails with PermissionDenied.
    let pack_file = fs_dedup::pack::pack_path(&store_dir.join("packs"), pack_id);
    let mut ro_perms = std::fs::metadata(&pack_file).unwrap().permissions();
    ro_perms.set_readonly(true);
    std::fs::set_permissions(&pack_file, ro_perms).unwrap();

    // Ensure cleanup resets read-only even on panic.
    struct RestoreWritable(PathBuf);
    impl Drop for RestoreWritable {
        #[allow(clippy::permissions_set_readonly_false)]
        fn drop(&mut self) {
            if let Ok(m) = std::fs::metadata(&self.0) {
                let mut p = m.permissions();
                p.set_readonly(false);
                let _ = std::fs::set_permissions(&self.0, p);
            }
        }
    }
    let _restore = RestoreWritable(pack_file.clone());

    let opened_ro = DedupStore::open(&store_dir).expect("open must defer scrub on sync error");
    {
        let conn = opened_ro.open_conn().unwrap();
        let sealed: i64 = conn
            .query_row(
                "SELECT sealed FROM packs WHERE pack_id = ?1",
                rusqlite::params![pack_id as i64],
                |r| r.get(0),
            )
            .unwrap();
        let scrubbed: i64 = conn
            .query_row(
                "SELECT scrubbed FROM import_state WHERE ws_id = ?1",
                rusqlite::params![ws1_id as i64],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sealed, 0, "pack must NOT be sealed if sync_data failed");
        assert_eq!(scrubbed, 0, "scrubbed must remain 0 if sync_data failed");
    }
    drop(opened_ro);

    // Restore writable permissions -> reopen syncs pack 1, seals it, and sets scrubbed = 1!
    drop(_restore);
    let opened_rw = DedupStore::open(&store_dir).unwrap();
    {
        let conn = opened_rw.open_conn().unwrap();
        let sealed: i64 = conn
            .query_row(
                "SELECT sealed FROM packs WHERE pack_id = ?1",
                rusqlite::params![pack_id as i64],
                |r| r.get(0),
            )
            .unwrap();
        let scrubbed: i64 = conn
            .query_row(
                "SELECT scrubbed FROM import_state WHERE ws_id = ?1",
                rusqlite::params![ws1_id as i64],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sealed, 1, "pack must be sealed after sync_data succeeds");
        assert_eq!(scrubbed, 1, "scrubbed must be 1 after sync_data succeeds");
    }
}

/// T2: `gc()` must skip a pack whose `.pack` file is missing (`NotFound`) just like a corrupt
/// pack, and continue compacting remaining healthy packs instead of aborting the whole GC run.
#[test]
fn t2_gc_skips_missing_pack_file_and_compacts_remaining_healthy_packs() {
    let tmp = TempDir::new("t2_gc_missing_pack");
    let store_dir = tmp.0.join("store");
    let src = tmp.0.join("src");
    std::fs::create_dir_all(&src).unwrap();

    let p1_keep = b"T2-PACK1-KEEP-0123456789ABCDEF01234".repeat(1024);
    let p1_drop = b"T2-PACK1-DROP-FEDCBA987654321098765".repeat(1024);
    std::fs::write(src.join("p1_keep.bin"), &p1_keep).unwrap();
    std::fs::write(src.join("p1_drop.bin"), &p1_drop).unwrap();

    let cfg = StoreConfig {
        codec: Codec::None,
        pack_target_bytes: 60 * 1024,
        ..StoreConfig::default()
    };
    let store = DedupStore::init(&store_dir, cfg).unwrap();
    store.import_dir(&src, "ws1", 2, None).unwrap();
    store.gc(99).unwrap(); // seal pack 1 cleanly

    let p2_keep = b"T2-PACK2-KEEP-0123456789ABCDEF01234".repeat(1024);
    let p2_drop = b"T2-PACK2-DROP-FEDCBA987654321098765".repeat(1024);
    std::fs::write(src.join("p2_keep.bin"), &p2_keep).unwrap();
    std::fs::write(src.join("p2_drop.bin"), &p2_drop).unwrap();
    store.import_dir_update(&src, "ws1", 2, None).unwrap();

    // Remove one file from each pack so both packs become GC compaction candidates.
    {
        let b = DedupWorkspaceBackend::open(store.clone(), "ws1").unwrap();
        let f1 = b
            .create_or_open(&OpsPath::new(b"/p1_drop.bin"), Disposition::Open)
            .unwrap();
        b.remove_at(0, b"p1_drop.bin", f1.file_id).unwrap();
        let f2 = b
            .create_or_open(&OpsPath::new(b"/p2_drop.bin"), Disposition::Open)
            .unwrap();
        b.remove_at(0, b"p2_drop.bin", f2.file_id).unwrap();
    }

    // Delete pack 1's `.pack` file on disk (`NotFound`).
    let missing_pid: u64 = {
        let conn = store.open_conn().unwrap();
        let manifest: Vec<u8> = conn
            .query_row(
                "SELECT i.manifest FROM dentries d JOIN inode_payloads i ON i.ws_id = d.ws_id AND i.inode_id = d.child_id
                 WHERE display_name(d.folded_name,d.case_mask) = X'70315F6B6565702E62696E'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.query_row(
            "SELECT pack_id FROM chunks WHERE chunk_id = ?1",
            rusqlite::params![fs_dedup::meta::decode_manifest(&manifest).unwrap()[0].id],
            |r| Ok(r.get::<_, i64>(0)? as u64),
        )
        .unwrap()
    };
    std::fs::remove_file(fs_dedup::pack::pack_path(&store_dir.join("packs"), missing_pid)).unwrap();

    let gc_sum = store.gc(0).unwrap();
    assert_eq!(gc_sum.skipped_corrupt_packs, 1);
    assert!(
        gc_sum.compacted_packs >= 1,
        "gc must continue compacting remaining healthy packs after skipping a missing pack"
    );

    let b = DedupWorkspaceBackend::open(store.clone(), "ws1").unwrap();
    let f2 = b
        .create_or_open(&OpsPath::new(b"/p2_keep.bin"), Disposition::Open)
        .unwrap();
    assert_eq!(b.read(f2.file_id, 0, p2_keep.len()).unwrap(), p2_keep);
}
