//! P3 snapshot contract. All stores are created under a fresh test directory.
use fs_dedup::{
    meta::{KIND_DIR, KIND_FILE, STORAGE_OVERLAY},
    resident::ResidentIndex,
    DedupStore, StoreConfig,
};
use rusqlite::{params, Connection};
use std::{
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn setup() -> (Fixture, Arc<DedupStore>) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "p3-snapshot-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&path).unwrap();
    let store = DedupStore::init(&path, StoreConfig::default()).unwrap();
    store.create_workspace("main").unwrap();
    (Fixture(path), store)
}

fn add(db: &Connection, id: i64, parent: i64, kind: u8, name: &[u8]) {
    db.execute(
        "INSERT INTO inodes VALUES(1,?1,?2,0,0,11,12,13,14,0,0,0,0,0,?1)",
        params![id, kind],
    )
    .unwrap();
    db.execute(
        "INSERT INTO dentries VALUES(1,?,?,case_mask(?),?,?)",
        params![parent, fs_semantics::name::fold_bytes(name), name, id, kind],
    )
    .unwrap();
    db.execute(
        "UPDATE workspaces SET next_inode=max(next_inode,?+1) WHERE ws_id=1",
        [id],
    )
    .unwrap();
}

#[test]
fn mixed_workspaces_preserve_real_pack_locations_and_overlay() {
    let (root, store) = setup();
    let src = root.0.join("input");
    fs::create_dir(&src).unwrap();
    let data = vec![0x29; 3 * 1024 * 1024 + 1];
    for (name, bytes) in [
        ("Empty", b"".as_slice()),
        ("Short", b"abc"),
        ("Large", &data),
        ("wc.db", b"hot"),
    ] {
        fs::write(src.join(name), bytes).unwrap();
    }
    store.import_dir(&src, "mixed", 1, None).unwrap();
    assert!(ResidentIndex::load(&root.0, "missing").is_err());
    let empty = ResidentIndex::load(&root.0, "main").unwrap();
    assert_eq!(empty.list(0).unwrap().len(), 0);
    let index = ResidentIndex::load(&root.0, "mixed").unwrap();
    assert_ne!(empty.workspace, index.workspace);
    assert_eq!(empty.metrics().chunks, index.metrics().chunks);
    let id = |name: &[u8]| index.lookup(0, name).unwrap().0;
    assert_eq!(index.manifest(id(b"empty")).unwrap().len(), 0);
    assert_eq!(index.manifest(id(b"short")).unwrap().len(), 1);
    let hot = index.inode(id(b"WC.DB")).unwrap();
    assert!(hot.pinned_overlay);
    assert_eq!((hot.storage_mode, hot.size), (STORAGE_OVERLAY, 3));
    let refs = index.manifest(id(b"Large")).unwrap();
    assert!(refs.len() > 1);
    let mut actual = Vec::new();
    for e in refs {
        let chunk = index.chunk(e.id).unwrap();
        let bytes = store
            .packs()
            .read_chunk(&chunk.hash, chunk.location)
            .unwrap();
        assert_eq!(bytes.len(), e.raw_len as usize);
        actual.extend_from_slice(&bytes);
    }
    assert_eq!(actual, data);
    assert!(index.list(id(b"short")).is_none());
    assert!(index.chunk(-1).is_none());
    assert!(index.manifest(999999).is_none());
}

#[test]
fn sparse_ids_and_immutable_snapshot_survive_later_writes() {
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    let far = i64::MAX - 1;
    add(&db, far, 0, KIND_FILE, b"old");
    db.execute(
        "INSERT INTO chunks VALUES(?,zeroblob(32),?,4294967297,3,3,0,1,1)",
        params![far, far],
    )
    .unwrap();
    db.execute(
        "UPDATE inodes SET inline_chunk_id=?1,size=3,chunk_count=1 WHERE inode_id=?1",
        [far],
    )
    .unwrap();
    let snapshot = ResidentIndex::load(&root.0, "main").unwrap();
    assert!(snapshot.metrics().inode_bytes < 65536);
    assert_eq!(snapshot.lookup(0, b"Old").unwrap().0, far as u64);
    assert_eq!(snapshot.extra(far as u64).unwrap().import_epoch, far);
    assert_eq!(
        snapshot.manifest(far as u64).unwrap().next().unwrap().id,
        far
    );
    assert!(snapshot.chunk(far).unwrap().corrupt);
    assert_eq!(snapshot.chunk(far).unwrap().location.offset, 4294967297);
    db.execute("UPDATE dentries SET folded_name=X'4E4557'", [])
        .unwrap();
    let current = ResidentIndex::load(&root.0, "main").unwrap();
    assert!(current.lookup(0, b"old").is_none());
    assert!(current.lookup(0, b"new").is_some());
    drop(current);
    drop(db);
    drop(store);
    assert!(snapshot.lookup(0, b"new").is_none());
    assert_eq!(snapshot.lookup(0, b"OLD").unwrap().1, b"old");
}

#[test]
fn utf16_order_raw_bytes_case_and_wide_hash_collisions() {
    let (root, store) = setup();
    let mut db = store.open_conn().unwrap();
    let tx = db.transaction().unwrap();
    let mut names: Vec<Vec<u8>> = (0..1050).map(|n| format!("f{n:04}").into_bytes()).collect();
    // The last two names have the same folded FNV-1a hash.
    for name in ["Ä", "ä", "😀", "\u{e000}", "aDc450CC", "AA30F2FF"] {
        names.push(name.as_bytes().to_vec());
    }
    names.push(b"\xffRaw".to_vec());
    for (i, name) in names.iter().enumerate() {
        add(&tx, i as i64 + 1, 0, KIND_FILE, name);
    }
    tx.commit().unwrap();
    let index = ResidentIndex::load(&root.0, "main").unwrap();
    for (i, name) in names.iter().enumerate() {
        assert_eq!(
            index.lookup(0, &name.to_ascii_lowercase()),
            Some((i as u64 + 1, name.as_slice()))
        );
    }
    names.sort_by_key(|n| {
        String::from_utf8_lossy(n)
            .encode_utf16()
            .collect::<Vec<_>>()
    });
    assert!(index
        .list(0)
        .unwrap()
        .map(|(_, name)| name)
        .eq(names.iter().map(Vec::as_slice)));
    assert!(index.lookup(0, b"absent").is_none());
}

#[test]
fn reject_invalid_links_and_manifests() {
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    add(&db, 1, 0, KIND_DIR, b"dir");
    add(&db, 2, 1, KIND_FILE, b"file");
    for sql in [
        "UPDATE dentries SET parent_id=1 WHERE child_id=1",
        "UPDATE dentries SET parent_id=2 WHERE child_id=1",
        "UPDATE dentries SET child_id=1,kind=2 WHERE child_id=2",
        "UPDATE dentries SET kind=2 WHERE child_id=2",
        "DELETE FROM dentries WHERE child_id=2",
        "UPDATE dentries SET case_mask=X'FF'",
        "UPDATE inodes SET size=3,chunk_count=1,inline_chunk_id=9 WHERE inode_id=2",
        "UPDATE inodes SET size=3,chunk_count=2 WHERE inode_id=2",
        "INSERT INTO inode_manifests VALUES(1,2,zeroblob(24))",
    ] {
        db.execute_batch(sql).unwrap();
        assert!(ResidentIndex::load(&root.0, "main").is_err(), "{sql}");
        db.execute_batch("DELETE FROM dentries; DELETE FROM inode_manifests; DELETE FROM inodes WHERE inode_id>0").unwrap();
        add(&db, 1, 0, KIND_DIR, b"dir");
        add(&db, 2, 1, KIND_FILE, b"file");
    }
}
