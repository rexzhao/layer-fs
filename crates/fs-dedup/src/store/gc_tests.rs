use super::*;

fn with_mixed_pack(test: impl FnOnce(Arc<DedupStore>, PathBuf)) {
    let root = std::env::temp_dir().join(format!("gc-{}-{}", std::process::id(), now_ns()));
    fs::create_dir(&root).unwrap();
    let src = root.join("input");
    fs::create_dir(&src).unwrap();
    let store = DedupStore::init(
        root.join("store"),
        StoreConfig {
            codec: Codec::None,
            ..Default::default()
        },
    )
    .unwrap();
    fs::write(src.join("a"), vec![1; 12288]).unwrap();
    fs::write(src.join("b"), vec![2; 60000]).unwrap();
    store.import_dir(&src, "main", 1, None).unwrap();
    fs::write(src.join("b"), vec![3; 5000]).unwrap();
    store.import_dir_update(&src, "main", 1, None).unwrap();
    let original = store.root.join("packs/00000001.pack");
    test(store, original);
    fs::remove_dir_all(root).unwrap();
}

fn verify(store: &DedupStore) {
    let report = store.fsck_with_options(false, true).unwrap();
    assert_eq!(report.verified_chunks, 2);
    assert_eq!(
        report.missing_chunks
            + report.corrupt_chunks
            + report.mismatched_refcounts
            + report.orphan_chunks
            + report.pack_accounting_diffs,
        0
    );
}

#[test]
fn codec_mismatch_prevents_relocation_of_entire_pack() {
    with_mixed_pack(|store, original| {
        let db = store.open_conn().unwrap();
        let before = fs::read(&original).unwrap();
        for codec in [2, 99, 256, -256] {
            assert_eq!(
                db.execute("UPDATE chunks SET codec=? WHERE raw_len=12288", [codec])
                    .unwrap(),
                1
            );
            assert_eq!(
                store.fsck_with_options(false, true).unwrap().corrupt_chunks,
                1
            );
            let result = store.gc(1).unwrap();
            assert_eq!((result.skipped_corrupt_packs, result.moved_chunks), (1, 0));
            assert_eq!(fs::read(&original).unwrap(), before);
        }
        db.execute("UPDATE chunks SET codec=0", []).unwrap();
        assert_eq!(store.gc(1).unwrap().moved_chunks, 2);
        verify(&store);
    });
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Fault {
    Append,
    Sync,
}

thread_local! {
    static ARMED: std::cell::Cell<Option<Fault>> = const { std::cell::Cell::new(None) };
}

pub(super) fn fail_if_armed(point: Fault) -> Result<()> {
    if ARMED.get() == Some(point) {
        ARMED.set(None);
        return Err(Error::Io(std::io::Error::other(format!(
            "injected {point:?}"
        ))));
    }
    Ok(())
}

fn reopen_and_retry(store: Arc<DedupStore>, original: PathBuf) {
    let path = store.root.clone();
    drop(store);
    let store = DedupStore::open(path).unwrap();
    verify(&store);
    store.gc(1).unwrap();
    verify(&store);
    assert!(!original.exists());
    assert_eq!(fs::read_dir(original.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn failed_write_or_sync_preserves_original() {
    for fault in [Fault::Append, Fault::Sync] {
        with_mixed_pack(|store, original| {
            let before = fs::read(&original).unwrap();
            ARMED.set(Some(fault));
            assert!(store.gc(1).unwrap_err().to_string().contains("injected"));
            assert_eq!(fs::read(&original).unwrap(), before);
            verify(&store);
            reopen_and_retry(store, original);
        });
    }
}

#[test]
fn failed_transaction_rolls_back_relocation() {
    with_mixed_pack(|store, original| {
        let db = store.open_conn().unwrap();
        db.execute_batch("CREATE TRIGGER reject_gc BEFORE DELETE ON packs BEGIN SELECT RAISE(ABORT,'reject gc'); END;").unwrap();
        assert!(store.gc(1).unwrap_err().to_string().contains("reject gc"));
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM chunks WHERE pack_id=1", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        db.execute_batch("DROP TRIGGER reject_gc").unwrap();
        drop(db);
        reopen_and_retry(store, original);
    });
}

#[cfg(windows)]
#[test]
fn sharing_violation_after_commit_leaves_only_an_orphan() {
    use std::os::windows::fs::OpenOptionsExt;
    with_mixed_pack(|store, original| {
        // Permit seal/resume and reads but deny FILE_SHARE_DELETE.
        let held = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&original)
            .unwrap();
        assert!(matches!(store.gc(1), Err(Error::Io(_))));
        assert!(original.exists());
        assert_eq!(
            store
                .open_conn()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM chunks WHERE pack_id=1", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(held);
        verify(&store);
        reopen_and_retry(store, original);
    });
}
