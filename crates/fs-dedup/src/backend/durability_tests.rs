//! Exercise real SQLite errors and filesystem failures on disposable v2 stores.
use super::*;
use std::fs;

fn fixture(test: impl FnOnce(DedupWorkspaceBackend)) {
    let dir = std::env::temp_dir().join(format!("p12-{}-{}", std::process::id(), now_ns()));
    fs::create_dir(&dir).unwrap();
    let store = DedupStore::init(dir.join("store"), Default::default()).unwrap();
    store.create_workspace("main").unwrap();
    test(DedupWorkspaceBackend::open(store, "main").unwrap());
    fs::remove_dir_all(dir).unwrap();
}

fn create(b: &DedupWorkspaceBackend, name: &[u8]) -> u64 {
    b.create_or_open(&Path::new(name), Disposition::Create)
        .unwrap()
        .file_id
}

#[test]
fn evicted_loose_files_survive_writeback_and_failed_barriers() {
    fixture(|b| {
        let overlay = b.store.overlay();
        let id = create(&b, b"large");
        b.write(id, 300_000, b"tail").unwrap();
        b.flush_all_dirty().unwrap();
        assert!(!b.is_file_dirty(id));
        assert_eq!(overlay.pending_loose(b.ws_id), [id]);
        let path = overlay.file_path(b.ws_id, id);
        let hidden = path.with_extension("hidden");
        overlay.evict_handle(b.ws_id, id);
        fs::rename(&path, &hidden).unwrap();
        assert!(b.flush_file(id).is_err());
        assert!(b.flush().is_err());
        assert_eq!(overlay.pending_loose(b.ws_id), [id]);
        fs::rename(&hidden, &path).unwrap();
        b.flush().unwrap();
        assert!(overlay.pending_loose(b.ws_id).is_empty());
        b.set_size(id, 400_000).unwrap();
        assert_eq!(overlay.pending_loose(b.ws_id), [id]);
        b.flush_file(id).unwrap();
        assert!(overlay.pending_loose(b.ws_id).is_empty());
        assert_eq!(b.read(id, 300_000, 4).unwrap(), b"tail");
    });
}

#[test]
fn failed_shutdown_stays_dirty_and_recovery_rebuilds_pending_set() {
    fixture(|mut b| {
        let id = create(&b, b"large");
        b.set_size(id, 500_000).unwrap();
        b.flush_file(id).unwrap();
        b.write(id, 8, b"same length").unwrap();
        b.flush_all_dirty().unwrap();
        let store = b.store.clone();
        let overlay = store.overlay();
        let marker = overlay.clean_marker_path(b.ws_id);
        let path = overlay.file_path(b.ws_id, id);
        let hidden = path.with_extension("hidden");
        overlay.evict_handle(b.ws_id, id);
        fs::rename(&path, &hidden).unwrap();
        assert!(b.finish().is_err());
        fs::rename(&hidden, &path).unwrap();
        drop(b);
        assert_eq!(fs::read(&marker).unwrap(), b"dirty");
        let root = store.root().to_owned();
        drop(store);
        let fresh = DedupStore::open(root).unwrap();
        fs::rename(&path, &hidden).unwrap();
        assert!(DedupWorkspaceBackend::open(fresh.clone(), "main").is_err());
        assert_eq!(fs::read(&marker).unwrap(), b"dirty");
        fs::rename(&hidden, &path).unwrap();
        let reopened = DedupWorkspaceBackend::open(fresh.clone(), "main").unwrap();
        assert_eq!(fresh.overlay().pending_loose(reopened.ws_id), [id]);
        assert_eq!(reopened.read(id, 8, 11).unwrap(), b"same length");
        drop(reopened);
        assert_eq!(fs::read(marker).unwrap(), b"clean");
    });
}

#[test]
fn parallel_sync_preserves_failed_files_for_retry() {
    fixture(|b| {
        let overlay = b.store.overlay();
        let mut ids = Vec::new();
        for i in 0..40 {
            let id = create(&b, format!("large{i}").as_bytes());
            b.write(id, 300_000, b"tail").unwrap();
            ids.push(id);
        }
        let id = ids[19];
        overlay.evict_handle(b.ws_id, id);
        let path = overlay.file_path(b.ws_id, id);
        let hidden = path.with_extension("hidden");
        fs::rename(&path, &hidden).unwrap();
        assert!(b.flush().is_err());
        assert!(overlay.pending_loose(b.ws_id).contains(&id));
        fs::rename(&hidden, &path).unwrap();
        b.flush().unwrap();
        assert!(overlay.pending_loose(b.ws_id).is_empty());
        for id in ids {
            assert_eq!(b.read(id, 300_000, 4).unwrap(), b"tail");
        }
    });
}

#[test]
fn dedup_aborts_before_deleting_the_only_overlay() {
    fixture(|b| {
        let id = create(&b, b"original");
        let data = vec![42; 320 * 1024];
        b.write(id, 0, &data).unwrap();
        b.flush().unwrap();
        let path = b.store.overlay().file_path(b.ws_id, id);
        let dedup = || b.store.dedup_mounted("main", 0, |_, _| false);
        b.store.lock_meta().execute_batch("BEGIN").unwrap();
        let error = dedup().unwrap_err().to_string();
        b.store.lock_meta().execute_batch("ROLLBACK").unwrap();
        assert!(error.contains("Safety level"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), data);
        b.store
            .lock_meta()
            .execute_batch(
                "CREATE TEMP TRIGGER abort_flip BEFORE UPDATE OF storage_mode ON inodes
             BEGIN SELECT RAISE(ABORT, 'injected flip failure'); END;",
            )
            .unwrap();
        assert!(dedup()
            .unwrap_err()
            .to_string()
            .contains("injected flip failure"));
        b.store
            .lock_meta()
            .execute_batch("DROP TRIGGER abort_flip")
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), data);
        assert_eq!(dedup().unwrap().deduped_files, 1);
        assert!(!path.exists());
        assert_eq!(b.read(id, 0, data.len()).unwrap(), data);
    });
}

#[cfg(windows)]
#[test]
fn wal_sync_failure_is_reported_even_after_metadata_writeback() {
    fixture(|mut b| {
        let id = create(&b, b"small");
        b.write(id, 0, b"contents").unwrap();
        b.flush_all_dirty().unwrap();
        // A read-only handle cannot FlushFileBuffers on Windows.
        let readonly = fs::File::open(b.store.meta_path()).unwrap();
        b.wal_sync.set(readonly).unwrap();
        assert!(b.flush_file(id).is_err());
        assert!(b.flush().is_err());
        b.wal_sync.take();
        b.flush_file(id).unwrap();
        b.flush().unwrap();
    });
}
