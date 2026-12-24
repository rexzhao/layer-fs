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
fn long_names_survive_arena_growth_and_utf16_sorting() {
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    let suffix = "MixedCase".repeat(20);
    // Supplementary characters precede U+E000 in UTF-16, but follow it in UTF-8.
    let names = [format!("𐀀{suffix}"), format!("\u{e000}{suffix}")];
    for (i, name) in names.iter().enumerate() {
        add(&db, i as i64 + 1, 0, KIND_FILE, name.as_bytes());
    }
    let index = ResidentIndex::load(&root.0, "main").unwrap();
    let mut entries = index.list(0).unwrap();
    for (i, name) in names.iter().enumerate() {
        let expected = Some((i as u64 + 1, name.as_bytes()));
        assert_eq!(entries.next(), expected);
        let folded = fs_semantics::name::fold_bytes(name.as_bytes());
        assert_eq!(index.lookup(0, &folded), expected);
    }
    assert!(entries.next().is_none());
}

#[test]
fn browse_orders_children_and_only_flags_direct_vcs_markers() {
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    add(&db, 1, 0, KIND_DIR, b"z");
    add(&db, 2, 0, KIND_FILE, b"alpha");
    add(&db, 3, 0, KIND_DIR, b"Beta");
    add(&db, 4, 0, KIND_DIR, b"plain");
    add(&db, 5, 1, KIND_FILE, b".git");
    add(&db, 6, 3, KIND_DIR, b".svn");
    add(&db, 7, 4, KIND_FILE, b".gitignore");
    let entries = DedupStore::list_dir_readonly(&root.0, "main", "").unwrap();
    assert_eq!(
        entries.iter().map(|e| (e.name.as_str(), e.vcs_candidate)).collect::<Vec<_>>(),
        [("Beta", true), ("plain", false), ("z", true), ("alpha", false)]
    );
    let items = DedupStore::list_dir_readonly(&root.0, "main", "z").unwrap();
    assert_eq!(items[0].rel_path, "z/.git");
    assert!(!items[0].vcs_candidate);
}

fn add_empty_overlays(db: &Connection, count: i64) {
    db.execute_batch("BEGIN").unwrap();
    db.execute(
        "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<?1)
         INSERT INTO inodes SELECT 1,x,1,0,0,1,1,1,1,1,0,0,x,0,0 FROM n",
        [count],
    ).unwrap();
    db.execute_batch(
        "INSERT INTO dentries
           SELECT 1,0,CAST(printf('ITEM%06d',inode_id) AS BLOB),
                  case_mask(CAST(printf('Item%06d',inode_id) AS BLOB)),inode_id,1
           FROM inodes WHERE ws_id=1 AND inode_id>0;
         UPDATE workspaces SET next_inode=(SELECT max(inode_id)+1 FROM inodes WHERE ws_id=1) WHERE ws_id=1;
         COMMIT;"
    ).unwrap();
}

#[test]
fn dedup_pages_keep_ties_and_recheck_dirty_files_without_pinning_wal() {
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    add_empty_overlays(&db, 2051);
    db.execute_batch(
        "UPDATE inodes SET dirty_since_ns=1 WHERE storage_mode=1;
         UPDATE inodes SET pinned_overlay=1 WHERE inode_id=2051;"
    ).unwrap();
    store.create_workspace("second").unwrap();
    db.execute_batch(
        "INSERT INTO inodes VALUES(2,1,1,0,0,1,1,1,1,1,0,0,1,0,0);
         INSERT INTO dentries VALUES(2,0,X'41',case_mask(X'41'),1,1);
         UPDATE workspaces SET next_inode=2 WHERE ws_id=2;"
    ).unwrap();
    db.busy_timeout(std::time::Duration::from_millis(50)).unwrap();
    let sum = store.dedup_workspace(None, 0, |ws, id| {
        if ws == 1 && id == 1 {
            // Preserve size and mtime, but change the dirty generation after discovery.
            db.execute("UPDATE inodes SET dirty_since_ns=? WHERE ws_id=1 AND inode_id=2", [i64::MAX]).unwrap();
            let busy: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0)).unwrap();
            assert_eq!(busy, 0);
            return true;
        }
        false
    }).unwrap();
    assert_eq!((sum.scanned, sum.deduped_files, sum.skipped_busy, sum.skipped_changed), (2051, 2049, 1, 1));
    let remaining: String = db.query_row(
        "SELECT group_concat(inode_id) FROM (SELECT inode_id FROM inodes WHERE storage_mode=1 ORDER BY inode_id)",
        [], |r| r.get(0)
    ).unwrap();
    assert_eq!(remaining, "1,2,2051");
    verify_clean(&root);
}

// Keep all candidates busy to isolate discovery from hashing, fsync and mutations.
#[test]
#[ignore = "P7 large directory and foreground lock contention probe"]
fn p7_directory_and_candidate_scan() {
    use std::time::{Duration, Instant};
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    add_empty_overlays(&db, 100_000);
    for _ in 0..3 {
        let t = Instant::now();
        let entries = DedupStore::list_dir_readonly(&root.0, "main", "").unwrap();
        assert_eq!(entries.len(), 100_000);
        assert_eq!(entries[99999].name, "Item100000");
        eprintln!("listing_ms={}", t.elapsed().as_millis());
    }
    let worker = store.clone();
    let task = std::thread::spawn(move || {
        let mut timings = Vec::new();
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(10));
            let t = Instant::now();
            let sum = worker.dedup_workspace(Some("main"), 0, |_, _| true).unwrap();
            assert_eq!((sum.scanned, sum.skipped_busy), (100_000, 100_000));
            timings.push(t.elapsed().as_micros());
        }
        timings
    });
    let mut latencies = Vec::new();
    while !task.is_finished() {
        let t = Instant::now();
        store.list_workspaces().unwrap();
        latencies.push(t.elapsed().as_micros());
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut scans = task.join().unwrap();
    scans.sort_unstable();
    latencies.sort_unstable();
    let n = latencies.len();
    eprintln!("sweep_us={scans:?} n={n} foreground_us p95={} p99={} max={} over5ms={}",
        latencies[n * 95 / 100], latencies[n * 99 / 100], latencies[n - 1],
        latencies.iter().filter(|&&us| us > 5000).count());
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

#[test]
fn live_static_queries_match_sqlite() {
    use fs_dedup::DedupWorkspaceBackend as Backend;
    let (root, store) = setup();
    let src = root.0.join("input");
    fs::create_dir(&src).unwrap();
    let data = vec![0x31; 3 * 1024 * 1024 + 29];
    for name in ["Upper", "lower", "wc.db", "Empty"] {
        fs::write(
            src.join(name),
            if name == "Empty" { &[][..] } else { &data },
        )
        .unwrap();
    }
    store.import_dir(&src, "mixed", 1, None).unwrap();
    let query = |b: Backend| {
        let p = Path::new(b"uPPER");
        let file = b.lookup_info(&p).unwrap();
        assert_eq!(
            b.lookup_child_info(0, b"upper").unwrap(),
            (b"Upper".to_vec(), file.clone())
        );
        assert!(!b.is_dir_empty(0).unwrap());
        for name in [b"upper".as_slice(), b"wc.db"] {
            let id = b.lookup_child_info(0, name).unwrap().1.file_id;
            let mut got = vec![0; data.len()];
            let n = b.read_into(id, 12345, &mut got).unwrap();
            assert_eq!(n, data.len() - 12345);
            assert!(got[..n] == data[12345..]);
        }
        let (_, canonical) = b
            .open_entry_normalized(&p, Disposition::Open, OpenTarget::FileOnly)
            .unwrap();
        (
            file,
            canonical,
            b.read_dir_with_info(0).unwrap(),
            b.read_dir_utf16_cached(0).unwrap(),
        )
    };
    let expected = query(Backend::open(store, "mixed").unwrap());
    assert_eq!(
        expected,
        query(Backend::open_resident(&root.0, "mixed", 0).unwrap())
    );
}

#[test]
fn live_invalidation_is_local_and_resets_on_reopen() {
    use fs_dedup::DedupWorkspaceBackend as Backend;
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    add(&db, 6, 0, KIND_DIR, b"Sub");
    add(&db, 7, 6, KIND_FILE, b"File");
    add(&db, 900000000, 6, KIND_FILE, b"Other");
    drop(db);
    drop(store);
    let b = Backend::open_resident(&root.0, "main", 0).unwrap();
    b.set_times(7, None, Some(250), None, None).unwrap();
    assert_eq!(b.get_info(7).unwrap().times.written, 250);
    assert_eq!(b.get_info(900000000).unwrap().size, 0);
    let stats = b.resident_stats().unwrap();
    assert_eq!((stats.invalid_inodes, stats.invalid_dirs), (1, 0));
    assert!(stats.index_bytes < 1024 * 1024 && stats.hits > 0 && stats.fallbacks > 0);
    b.remove_at(6, b"File", 7).unwrap();
    assert_eq!(b.lookup_child_info(6, b"file"), Err(OpsError::NotFound));
    assert_eq!(b.resident_stats().unwrap().invalid_dirs, 1);
    let fresh = b
        .create_or_open(&Path::new(b"Sub/File"), Disposition::Create)
        .unwrap();
    assert_ne!(fresh.file_id, 7);
    assert_eq!(
        b.lookup_child_info(6, b"FILE").unwrap().1.file_id,
        fresh.file_id
    );
    drop(b);
    let b = Backend::open_resident(&root.0, "main", 0).unwrap();
    let stats = b.resident_stats().unwrap();
    assert_eq!((stats.invalid_dirs, stats.invalid_inodes), (0, 0));
    assert_eq!(
        b.lookup_child_info(6, b"file").unwrap().1.file_id,
        fresh.file_id
    );
}

fn verify_clean(root: &Fixture) {
    let s = DedupStore::open(&root.0)
        .unwrap()
        .fsck_with_options(false, true)
        .unwrap();
    assert_eq!(
        (s.missing_chunks, s.mismatched_refcounts, s.corrupt_chunks),
        (0, 0, 0)
    );
}

#[test]
fn live_cow_random_writes_and_concurrent_append() {
    use fs_dedup::DedupWorkspaceBackend as Backend;
    let (root, store) = setup();
    let src = root.0.join("src");
    fs::create_dir(&src).unwrap();
    let mut expected = vec![42; 4096];
    fs::write(src.join("one"), &expected).unwrap();
    fs::write(src.join("two"), &expected).unwrap();
    store.import_dir(&src, "files", 1, None).unwrap();
    drop(store);
    let b = Backend::open_resident(&root.0, "files", 0).unwrap();
    let id = b.lookup_child_info(0, b"one").unwrap().1.file_id;
    let other = b.lookup_child_info(0, b"two").unwrap().1.file_id;
    let mut seed = 7u32;
    for _ in 0..100_000 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let n = (seed >> 10) as usize % 4096;
        if seed & 7 == 0 {
            expected[n] = seed as u8;
            b.write(id, n as u64, &[seed as u8]).unwrap();
        } else {
            assert_eq!(b.read(id, n as u64, 1).unwrap(), [expected[n]]);
        }
    }
    assert_eq!(b.read(other, 0, 4096).unwrap(), vec![42; 4096]);
    assert_eq!(b.read(id, 0, 4096).unwrap(), expected);
    b.set_size(id, 2).unwrap();
    b.set_size(id, 8).unwrap();
    assert_eq!(b.read(id, 2, 6).unwrap(), vec![0; 6]);
    std::thread::scope(|s| {
        for t in 0..8u8 {
            let backend = &b;
            s.spawn(move || {
                for _ in 0..128 {
                    backend.write_append(id, &[t; 8]).unwrap();
                }
            });
        }
    });
    assert_eq!(b.get_info(id).unwrap().size, 8200);
    b.flush_file(id).unwrap();
    drop(b);
    let b = Backend::open_resident(&root.0, "files", 0).unwrap();
    assert_eq!(b.lookup_child_info(0, b"one").unwrap().1.size, 8200);
    let mut counts = [0; 8];
    for rec in b.read(id, 8, 8192).unwrap().chunks_exact(8) {
        assert!(rec.iter().all(|x| *x == rec[0]));
        counts[rec[0] as usize] += 1;
    }
    assert_eq!(counts, [128; 8]);
    drop(b);
    verify_clean(&root);
}

#[test]
fn live_transaction_abort_does_not_publish_changes() {
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    add(&db, 9, 0, KIND_FILE, b"keep");
    db.execute_batch("CREATE TRIGGER fail_delete AFTER DELETE ON dentries BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
    drop(db);
    drop(store);
    let b = fs_dedup::DedupWorkspaceBackend::open_resident(&root.0, "main", 0).unwrap();
    assert!(b.remove_at(0, b"keep", 9).is_err());
    assert_eq!(b.resident_stats().unwrap().invalid_dirs, 1);
    assert_eq!(b.lookup_child_info(0, b"keep").unwrap().1.file_id, 9);
    drop(b);
    verify_clean(&root);
}

#[test]
fn live_rename_replacement_and_directory_snapshots() {
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    add(&db, 2, 0, KIND_DIR, b"A");
    add(&db, 3, 0, KIND_DIR, b"B");
    add(&db, 4, 2, KIND_FILE, b"First");
    add(&db, 5, 3, KIND_FILE, b"Target");
    drop(db);
    drop(store);
    let b = fs_dedup::DedupWorkspaceBackend::open_resident(&root.0, "main", 0).unwrap();
    let before = b.read_dir_utf16_cached(2).unwrap();
    assert_eq!(b.read_dir_utf16_cached(3).unwrap().len(), 3);
    b.rename(&Path::new(b"a/first"), &Path::new(b"A/FIRST"), false)
        .unwrap();
    assert_eq!(b.lookup_child_info(2, b"first").unwrap().0, b"FIRST");
    assert_eq!(String::from_utf16_lossy(&before[2].0), "First");
    b.write(4, 0, b"payload").unwrap();
    let target = Path::new(b"B/Target");
    let first = Path::new(b"A/first");
    assert!(matches!(
        b.rename(&first, &target, false),
        Err(OpsError::NameCollision)
    ));
    assert_eq!(b.rename(&first, &target, true).unwrap().replaced, Some(5));
    assert_eq!(b.get_info(5), Err(OpsError::NotFound));
    assert_eq!(b.read(4, 0, 7).unwrap(), b"payload");
    assert!(b.is_dir_empty(2).unwrap());
    assert_eq!(b.read_dir_utf16_cached(2).unwrap().len(), 2);
    assert_eq!(b.read_dir_utf16_cached(3).unwrap()[2].1.size, 7);
    assert_eq!(b.resident_stats().unwrap().invalid_dirs, 2);
    b.rename(&Path::new(b"B"), &Path::new(b"A/Sub"), false)
        .unwrap();
    assert_eq!(
        b.lookup_info(&Path::new(b"a/sub/target")).unwrap().file_id,
        4
    );
    assert!(b
        .rename(&Path::new(b"A"), &Path::new(b"A/Sub/q"), false)
        .is_err());
    b.remove_at(2, b"Sub", 3).unwrap_err();
    b.remove_at(3, b"Target", 4).unwrap();
    b.remove_at(2, b"Sub", 3).unwrap();
    assert!(b.is_dir_empty(2).unwrap());
    drop(b);
    verify_clean(&root);
}

#[test]
#[ignore = "P3 mixed-load comparison, one million operations per mode"]
fn live_million() {
    use fs_dedup::DedupWorkspaceBackend as Backend;
    for resident in [false, true] {
        for threads in [1, 4, 8, 16] {
            let (root, store) = setup();
            let db = store.open_conn().unwrap();
            db.execute_batch("BEGIN").unwrap();
            for t in 0..threads {
                add(&db, 2 + t, 0, KIND_DIR, format!("d{t}").as_bytes());
                for i in 0..100 {
                    add(
                        &db,
                        100 + t * 100 + i,
                        2 + t,
                        KIND_FILE,
                        format!("f{i}").as_bytes(),
                    );
                }
            }
            db.execute_batch("COMMIT").unwrap();
            drop(db);
            drop(store);
            let b = if resident {
                Backend::open_resident(&root.0, "main", 0).unwrap()
            } else {
                Backend::open(DedupStore::open_with_cache(&root.0, 0).unwrap(), "main").unwrap()
            };
            let start = std::time::Instant::now();
            std::thread::scope(|s| {
                for t in 0..threads {
                    let b = &b;
                    s.spawn(move || {
                        let t = t as u64;
                        let id = 100 + t * 100;
                        let mut value = None;
                        let mut renamed = false;
                        let left = format!("d{t}/f99");
                        let right = format!("d{t}/Other");
                        let (a, z) = (Path::new(left.as_bytes()), Path::new(right.as_bytes()));
                        for n in 0..250000 / threads as u64 {
                            match n % 1000 {
                                0 => {
                                    let (from, to) = if renamed { (&z, &a) } else { (&a, &z) };
                                    b.rename(from, to, false).unwrap();
                                    renamed = !renamed;
                                    assert_eq!(b.lookup_info(to).unwrap().file_id, id + 99);
                                }
                                1..=10 => {
                                    assert_eq!(b.read_dir_utf16_cached(2 + t).unwrap().len(), 102)
                                }
                                11..=60 => {
                                    b.write(id, 0, &n.to_le_bytes()).unwrap();
                                    value = Some(n);
                                }
                                61..=160 => assert_eq!(
                                    b.read(id, 0, 8).unwrap(),
                                    value.unwrap().to_le_bytes()
                                ),
                                _ => {
                                    let i = n % 99;
                                    assert_eq!(
                                        b.lookup_child_info(2 + t, format!("F{i}").as_bytes())
                                            .unwrap()
                                            .1
                                            .file_id,
                                        id + i
                                    );
                                }
                            }
                        }
                    });
                }
            });
            b.flush().unwrap();
            eprintln!(
                "resident={resident} threads={threads} elapsed={:?} stats={:?}",
                start.elapsed(),
                b.resident_stats()
            );
            drop(b);
            verify_clean(&root);
        }
    }
}

#[test]
fn live_writer_exclusion_and_online_maintenance() {
    use fs_dedup::DedupWorkspaceBackend as Backend;
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    assert!(DedupStore::open(&root.0).is_ok());
    let open = || Backend::open_resident(&root.0, "main", 0);
    assert!(open().is_err());
    let b = Backend::open(store, "main").unwrap();
    let id = b
        .create_or_open(&Path::new(b"Seed"), Disposition::Create)
        .unwrap()
        .file_id;
    b.write(id, 0, &[23; 4096]).unwrap();
    b.mkdir(&Path::new(b"dst")).unwrap();
    b.flush().unwrap();
    drop(b);
    assert!(open().is_err());
    drop(db);
    let b = open().unwrap();
    assert!(open().is_err());
    assert!(DedupStore::open(&root.0).is_err());
    assert!(b.store().open_conn().is_err());
    assert!(DedupStore::update_config(&root.0, |_| {}).is_err());
    assert!(DedupStore::read_stats_readonly(&root.0).is_ok());
    b.checkpoint_wal().unwrap();
    assert_eq!(b.read(id, 0, 4096).unwrap(), vec![23; 4096]);
    let sum = b
        .store()
        .dedup_workspace(Some("main"), 0, |_, _| false)
        .unwrap();
    assert_eq!(sum.deduped_files, 1);
    assert_eq!(b.resident_stats().unwrap().invalid_inodes, 1);
    assert_eq!(b.read(id, 0, 4096).unwrap(), vec![23; 4096]);
    drop(b);
    let b = open().unwrap();
    let dst = b.open_dir(&Path::new(b"dst")).unwrap();
    assert!(b.is_dir_empty(dst).unwrap());
    b.copy_bytes(b"Seed", b"dst/copied", Default::default())
        .unwrap();
    let copy = b.lookup_child_info(dst, b"copied").unwrap().1.file_id;
    assert_eq!(b.read_dir_utf16_cached(dst).unwrap().len(), 3);
    assert_eq!(b.read(copy, 0, 4096).unwrap(), vec![23; 4096]);
    assert_eq!(b.resident_stats().unwrap().invalid_chunks, 0);
    b.write(copy, 0, b"new").unwrap();
    assert_eq!(b.read(id, 0, 3).unwrap(), [23; 3]);
    use fs_dedup::backend::RemovePhase;
    let mut progress = Vec::new();
    assert!(b.remove_tree_with_progress("dst", |n| n == copy, |p| progress.push(p)).is_err());
    assert!(progress.iter().all(|p| p.phase == RemovePhase::Scan));
    assert_eq!(b.read(copy, 0, 3).unwrap(), b"new");
    progress.clear();
    let summary = b.remove_tree_with_progress("dst", |_| false, |p| progress.push(p)).unwrap();
    assert_eq!((summary.files, summary.dirs), (1, 1));
    assert!(progress.iter().any(|p| p.phase == RemovePhase::Inodes && (p.done, p.total) == (2, 2)));
    let last = progress.last().unwrap();
    assert_eq!(last.phase, RemovePhase::Cleanup);
    assert_eq!(last.done, last.total);
    assert_eq!(b.lookup_child_info(0, b"dst"), Err(OpsError::NotFound));
    assert_eq!(b.get_info(copy), Err(OpsError::NotFound));
    drop(b);
    verify_clean(&root);
}

#[test]
fn live_recovery_precedes_snapshot_after_process_exit() {
    use fs_dedup::DedupWorkspaceBackend as Backend;
    const KEY: &str = "P3_CRASH_CHILD_ROOT";
    if let Some(path) = std::env::var_os(KEY) {
        let b = Backend::open_resident(&PathBuf::from(path), "main", 0).unwrap();
        let id = b
            .create_or_open(&Path::new(b"file"), Disposition::Create)
            .unwrap()
            .file_id;
        b.write(id, 0, b"saved").unwrap();
        b.flush_file(id).unwrap();
        let large = b
            .create_or_open(&Path::new(b"large"), Disposition::Create)
            .unwrap()
            .file_id;
        b.write(large, 300_000, b"flushed").unwrap();
        b.flush().unwrap();
        b.write(id, 1024 * 1024, b"tail").unwrap();
        std::process::exit(23);
    }
    let (root, store) = setup();
    let marker = store.overlay().clean_marker_path(1);
    drop(store);
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "live_recovery_precedes_snapshot_after_process_exit",
        ])
        .env(KEY, &root.0)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(23));
    assert_eq!(fs::read(&marker).unwrap(), b"dirty");
    let b = Backend::open_resident(&root.0, "main", 0).unwrap();
    let node = b.lookup_child_info(0, b"file").unwrap().1;
    assert_eq!(node.size, 1024 * 1024 + 4);
    assert_eq!(b.read(node.file_id, 0, 5).unwrap(), b"saved");
    assert_eq!(b.read(node.file_id, 1024 * 1024, 4).unwrap(), b"tail");
    let large = b.lookup_child_info(0, b"large").unwrap().1;
    assert_eq!(large.size, 300_007);
    assert_eq!(b.read(large.file_id, 300_000, 7).unwrap(), b"flushed");
    drop(b);
    assert_eq!(fs::read(&marker).unwrap(), b"clean");
    verify_clean(&root);
}

#[test]
fn live_wide_listing_keeps_old_snapshot_only_for_its_reader() {
    let (root, store) = setup();
    let db = store.open_conn().unwrap();
    db.execute_batch("BEGIN").unwrap();
    for i in 1..=1200 {
        add(&db, i, 0, KIND_FILE, format!("Item{i:04}").as_bytes());
    }
    db.execute_batch("COMMIT").unwrap();
    drop(db);
    drop(store);
    let b = fs_dedup::DedupWorkspaceBackend::open_resident(&root.0, "main", 0).unwrap();
    let initial = b.read_dir_utf16_cached(0).unwrap();
    let stats = b.resident_stats().unwrap();
    assert!(stats.name_bytes > 0 && stats.name_bytes <= 128 * 1024 * 1024);
    b.set_size(1, 9).unwrap();
    assert_eq!(b.read_dir_utf16_cached(0).unwrap()[0].1.size, 9);
    assert_eq!(initial[0].1.size, 0);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        s.spawn(|| {
            barrier.wait();
            for _ in 0..50 {
                let snapshot = b.read_dir_utf16_cached(0).unwrap();
                assert_eq!(snapshot.len(), 1200);
                assert_eq!(
                    snapshot
                        .iter()
                        .filter(|(_, info)| info.file_id == 1)
                        .count(),
                    1
                );
            }
        });
        barrier.wait();
        let mut a = Path::new(b"Item0001");
        let mut z = Path::new(b"zzz");
        for _ in 0..51 {
            b.rename(&a, &z, false).unwrap();
            std::mem::swap(&mut a, &mut z);
        }
    });
    assert_eq!(String::from_utf16_lossy(&initial[0].0), "Item0001");
    let latest = b.read_dir_utf16_cached(0).unwrap();
    assert_eq!(String::from_utf16_lossy(&latest.last().unwrap().0), "zzz");
    let after = b.resident_stats().unwrap();
    assert_eq!((after.invalid_dirs, after.invalid_inodes), (1, 2));
    assert_eq!(
        (stats.index_bytes, stats.name_bytes),
        (after.index_bytes, after.name_bytes)
    );
}

#[test]
#[ignore = "P7-D hot read_into, one million reads per size and backend"]
fn live_hot_reads() {
    use fs_dedup::DedupWorkspaceBackend as Backend;
    let (root, store) = setup();
    let src = root.0.join("input");
    fs::create_dir(&src).unwrap();
    for kib in [1, 4, 16] {
        fs::write(src.join(kib.to_string()), vec![kib as u8; kib * 1024]).unwrap();
    }
    store.import_dir(&src, "mixed", 1, None).unwrap();
    drop(store);
    for resident in [false, true] {
        let b = if resident {
            Backend::open_resident(&root.0, "mixed", 64 << 20).unwrap()
        } else {
            Backend::open(DedupStore::open_with_cache(&root.0, 64 << 20).unwrap(), "mixed").unwrap()
        };
        for kib in [1, 4, 16] {
            let id = b.lookup_info(&Path::new(kib.to_string().as_bytes())).unwrap().file_id;
            let mut buf = vec![0; kib * 1024];
            b.read_into(id, 0, &mut buf).unwrap();
            let mut ns = [0; 5];
            for sample in &mut ns {
                let start = std::time::Instant::now();
                for _ in 0..200_000 {
                    assert_eq!(b.read_into(id, 0, &mut buf).unwrap(), buf.len());
                    std::hint::black_box(&buf);
                }
                *sample = start.elapsed().as_nanos() / 200_000;
            }
            assert!(buf.iter().all(|v| *v == kib as u8));
            ns.sort_unstable();
            eprintln!("resident={resident} {kib} KiB ns/read {ns:?}");
        }
    }
}
