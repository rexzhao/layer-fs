//! P3 snapshot contract. All stores are created under a fresh test directory.
use fs_dedup::{
    meta::{KIND_DIR, KIND_FILE, STORAGE_OVERLAY},
    resident::{MetaMode, ReadOnlyBackend, ResidentIndex},
    DedupStore, StoreConfig,
};
use fs_semantics::disposition::Disposition;
use fs_winfsp::ops::{OpenTarget, OpsError, Path, WorkspaceOps};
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

#[test]
fn read_only_paths_match_p2_and_cannot_mutate() {
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    add(&db, 9, 0, KIND_DIR, b"PaRent");
    let high = i64::MAX - 2;
    add(&db, high, 9, KIND_FILE, "名.TxT".as_bytes());
    drop(db);
    drop(store);
    let mem = ReadOnlyBackend::open(&root.0, "main", MetaMode::Resident, 0).unwrap();
    let sql = ReadOnlyBackend::open(&root.0, "main", MetaMode::Sqlite, 0).unwrap();
    for s in [
        "",
        "/",
        "parent",
        "/parent/",
        "parent/名.txt",
        r"\PARENT\名.TXT",
        "missing",
        "parent//a",
        "parent/..",
        "parent/名.txt/a",
    ] {
        let p = Path::new(s.as_bytes());
        assert_eq!(mem.lookup_info(&p), sql.lookup_info(&p), "{s}");
        for t in [OpenTarget::Any, OpenTarget::DirOnly, OpenTarget::FileOnly] {
            assert_eq!(
                mem.open_entry_normalized(&p, Disposition::Open, t),
                sql.open_entry_normalized(&p, Disposition::Open, t),
                "{s}"
            );
        }
    }
    assert_eq!(
        mem.lookup_child_info(9, "名.txt".as_bytes()),
        sql.lookup_child_info(9, "名.txt".as_bytes())
    );
    for b in [&mem, &sql] {
        assert_eq!(b.mkdir(&Path::new(b"x")), Err(OpsError::ReadOnly));
        assert!(b
            .create_or_open(&Path::new(b"x"), Disposition::OpenIf)
            .is_err());
        assert_eq!(b.lookup_info(&Path::new(b"x")), Err(OpsError::NotFound));
        assert_eq!(b.remove_at(0, b"PaRent", 9), Err(OpsError::ReadOnly));
        assert_eq!(b.write(high as u64, 0, b"x"), Err(OpsError::ReadOnly));
        assert!(b.lookups() > 0);
    }
}

#[test]
fn wide_names_survive_eviction_and_are_scoped_to_one_snapshot() {
    let (root, store) = setup();
    let mut db = store.open_conn().unwrap();
    let tx = db.transaction().unwrap();
    for dir in 1..=3 {
        add(&tx, dir, 0, KIND_DIR, format!("d{dir}").as_bytes());
        for n in 0..1024 {
            add(
                &tx,
                dir * 10000 + n,
                dir,
                KIND_FILE,
                format!("名{n:04}").as_bytes(),
            );
        }
    }
    tx.commit().unwrap();
    drop(db);
    drop(store);
    let reader = ReadOnlyBackend::open(&root.0, "main", MetaMode::Resident, 0)
        .unwrap()
        .with_name_budget(70000);
    let a = reader.read_dir_utf16_cached(1).unwrap();
    assert_eq!(a.len(), 1026);
    let b = reader.read_dir_utf16_cached(1).unwrap();
    assert!(Arc::ptr_eq(&a[2].0, &b[2].0));
    assert_eq!(reader.name_cache_stats().1, 1);
    reader.read_dir_utf16_cached(2).unwrap();
    let c = reader.read_dir_utf16_cached(1).unwrap();
    assert!(!Arc::ptr_eq(&a[2].0, &c[2].0));
    assert_eq!(a, c);
    assert!(reader.name_cache_stats().0 <= 70000);
    drop(reader);
    let p2 = ReadOnlyBackend::open(&root.0, "main", MetaMode::Sqlite, 0).unwrap();
    assert_eq!(a, p2.read_dir_utf16_cached(1).unwrap());
    drop(p2);
    let reader = ReadOnlyBackend::open(&root.0, "main", MetaMode::Resident, 0)
        .unwrap()
        .with_name_budget(32);
    assert_eq!(a, reader.read_dir_utf16_cached(1).unwrap());
    assert_eq!(reader.name_cache_stats(), (0, 0));
}

#[test]
fn single_page_matches_p2_and_retries_on_full_buffer() {
    use fs_winfsp::dir_buffer::DirBuffer;
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    add(&db, 1, 0, KIND_DIR, b"Folder");
    for (i, n) in ["𐀀", "中", "A", "\u{e000}"].iter().enumerate() {
        add(&db, 2 + i as i64, 1, KIND_FILE, n.as_bytes());
    }
    drop(db);
    drop(store);
    let mut results = Vec::new();
    for mode in [MetaMode::Resident, MetaMode::Sqlite] {
        let r = ReadOnlyBackend::open(&root.0, "main", mode, 0).unwrap();
        let names = r.read_dir_utf16_cached(1).unwrap();
        let mut data = [0u8; 4096];
        let mut out = DirBuffer::new(&mut data);
        assert_eq!(r.try_fill_dir_first_page(1, &mut out).unwrap(), Some(true));
        let n = out.written();
        results.push((names, data[..n].to_vec()));
        let mut out = DirBuffer::new(&mut data[..96]);
        assert_ne!(r.try_fill_dir_first_page(1, &mut out).unwrap(), Some(true));
    }
    assert_eq!(results[0], results[1]);
}

#[test]
fn positional_reads_match_source_across_sparse_seek_boundaries() {
    let (root, store) = setup();
    let input = root.0.join("input");
    fs::create_dir(&input).unwrap();
    let mut bytes = vec![0u8; 40 * 1024 * 1024 + 421];
    let mut seed = 159u32;
    for v in bytes.chunks_mut(4) {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        v.copy_from_slice(&seed.to_le_bytes()[..v.len()]);
    }
    fs::write(input.join("Large"), &bytes).unwrap();
    fs::write(input.join("wc.db"), b"pinned").unwrap();
    store.import_dir(&input, "io", 2, None).unwrap();
    drop(store);
    let snapshot = ResidentIndex::load(&root.0, "io").unwrap();
    let id = snapshot.lookup(0, b"Large").unwrap().0;
    let entries = snapshot.manifest(id).unwrap();
    assert!(entries.len() > 64);
    let boundary = entries.take(64).map(|e| u64::from(e.raw_len)).sum::<u64>();
    for cache in [0, 8 * 1024 * 1024] {
        let backend = ReadOnlyBackend::open(&root.0, "io", MetaMode::Resident, cache).unwrap();
        for offset in [
            0,
            boundary - 1,
            boundary,
            boundary + 1,
            bytes.len() as u64 - 17,
            u64::MAX,
        ] {
            let start = bytes.len().min(offset as usize);
            let expected = &bytes[start..bytes.len().min(start + 777777)];
            assert_eq!(backend.read(id, offset, 777777).unwrap(), expected);
        }
        let hot = snapshot.lookup(0, b"wc.db").unwrap().0;
        assert_eq!(backend.read(hot, 1, 9).unwrap(), b"inned");
    }
}

#[test]
fn read_only_overlay_covers_sparse_slab_loose_and_dirty_marker() {
    let (root, store) = setup();
    let writer = fs_dedup::DedupWorkspaceBackend::open(store, "main").unwrap();
    let mut ids = Vec::new();
    for (name, len) in [("small", 37), ("loose", 512 * 1024)] {
        let id = writer
            .create_or_open(&Path::new(name.as_bytes()), Disposition::Create)
            .unwrap()
            .file_id;
        writer.write(id, 65536, &vec![74; len]).unwrap();
        ids.push(id);
    }
    writer.flush().unwrap();
    drop(writer);
    let marker = root.0.join("overlay/1/.clean");
    assert_eq!(fs::read(&marker).unwrap(), b"clean");
    let r = ReadOnlyBackend::open(&root.0, "main", MetaMode::Resident, 0).unwrap();
    for id in ids {
        assert_eq!(r.read(id, 65534, 5).unwrap(), [0, 0, 74, 74, 74]);
    }
    drop(r);
    fs::write(&marker, b"dirty").unwrap();
    assert!(ReadOnlyBackend::open(&root.0, "main", MetaMode::Resident, 0).is_err());
    assert_eq!(fs::read(&marker).unwrap(), b"dirty");
}

#[test]
fn read_only_flag_survives_mount_type_erasure() {
    let (root, store) = setup();
    drop(store);
    let ops: fs_winfsp::ops::DynOps = Box::new(Arc::new(
        ReadOnlyBackend::open(&root.0, "main", MetaMode::Resident, 0).unwrap(),
    ));
    assert!(ops.read_only_volume());
    assert!(!fs_winfsp::MockBackend::new().read_only_volume());
}
