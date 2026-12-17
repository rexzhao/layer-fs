//! Standalone v1 fixture, including real pack records and a staging slab.
use fs_dedup::{
    meta::{self, META_FILE},
    migrate::{self, Mode},
    pack::{pack_path, PackWriter},
    slab::WorkspaceSlab,
    Codec, DedupStore, StoreConfig,
};
use rusqlite::{params, Connection};
use std::{fs, path::PathBuf};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> Fixture {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "dedup-v1 #%{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir(&root).unwrap();
    for name in ["mounts", "overlay", "overlay/7", "packs"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("pack.lock"), []).unwrap();
    let cfg = StoreConfig {
        version: 1,
        verify_reads: true,
        import_exclude: vec!["Temp".into()],
        ..StoreConfig::default()
    };
    fs::write(root.join("store.json"), serde_json::to_vec(&cfg).unwrap()).unwrap();
    let slab = WorkspaceSlab::open(root.join("overlay/7")).unwrap();
    slab.register_empty(4).unwrap();
    slab.try_write(4, 0, b"slab").unwrap();
    slab.sync_data().unwrap();
    let hash = *blake3::hash(b"abc").as_bytes();
    let mut writer = PackWriter::new(root.join("packs"), 1 << 20, 1);
    let loc = writer.append(&hash, Codec::None, 3, b"abc").unwrap();
    writer.sync_data().unwrap();
    let conn = Connection::open(root.join("meta.sqlite")).unwrap();
    conn.execute_batch("
    CREATE TABLE workspaces(ws_id INTEGER PRIMARY KEY AUTOINCREMENT,name,root_inode,next_inode,created_ns);
    INSERT INTO workspaces VALUES(7,'main',0,100,123);
    UPDATE sqlite_sequence SET seq=42 WHERE name='workspaces';
    CREATE TABLE inodes(ws_id,inode_id,kind,size,attributes,created_ns,accessed_ns,written_ns,changed_ns,
        storage_mode,manifest,dirty_since_ns,pinned_overlay,import_epoch);
    INSERT INTO inodes VALUES(7,0,2,0,0,1,2,3,4,0,X'',0,0,0),(7,4,1,4,6,2,3,4,5,1,X'',13,1,9);
    CREATE TABLE dentries(ws_id,parent_id,folded_name,display_name,child_id,kind);
    CREATE TABLE chunks(hash,pack_id,offset,raw_len,stored_len,codec,refcount,corrupt);
    CREATE TABLE packs(pack_id,size_bytes,live_bytes,dead_bytes,sealed);
    CREATE TABLE import_state(ws_id,in_progress,epoch,scrubbed);
    INSERT INTO import_state VALUES(7,0,9,1);
    CREATE TABLE pending_chunk_releases(hash,count);").unwrap();
    conn.execute(
        "INSERT INTO chunks VALUES(?,1,?,3,3,0,3,0)",
        params![hash, loc.offset as i64],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO packs VALUES(1,?,51,0,0)",
        [loc.offset as i64 + 3 + 48],
    )
    .unwrap();
    let one = [hash.as_slice(), &3u32.to_le_bytes()].concat();
    for (id, name) in [
        (1, b"aBc\xff".as_slice()),
        (2, b"LongMixedCase.BIN"),
        (3, b"empty"),
        (4, b"wc.db"),
    ] {
        let folded = fs_semantics::name::fold_bytes(name);
        conn.execute(
            "INSERT INTO dentries VALUES(7,0,?,?,?,1)",
            params![folded, name, id],
        )
        .unwrap();
        if id < 4 {
            let n = id % 3;
            conn.execute(
                "INSERT INTO inodes VALUES(7,?,1,?,17,11,22,33,44,0,?,0,0,9)",
                params![id, n * 3, one.repeat(n as usize)],
            )
            .unwrap();
        }
    }
    Fixture(root)
}

#[test]
fn dry_run_and_copy_preserve_v1_and_round_trip_metadata_and_bytes() {
    let source = fixture();
    let root = &source.0;
    let old = fs::read(root.join("meta.sqlite")).unwrap();
    assert!(DedupStore::open(root).is_err());
    migrate::upgrade(root, Mode::DryRun).unwrap();
    assert!(!root.join(".dedupfs-upgrade").exists());
    assert!(!root.join("meta.sqlite-wal").exists());
    assert!(migrate::upgrade(root, Mode::Copy(&root.join("nested"))).is_err());
    let copy = Fixture(root.with_extension("copy"));
    migrate::upgrade(root, Mode::Copy(&copy.0)).unwrap();
    assert_eq!(old, fs::read(root.join("meta.sqlite")).unwrap());
    assert_eq!(migrate::status(root).unwrap(), "v1");
    let s = DedupStore::open(&copy.0).unwrap();
    assert!(s.config().verify_reads);
    assert_eq!(s.config().import_exclude, ["Temp"]);
    let c = s.open_readonly_conn().unwrap();
    let name: Vec<u8> = c
        .query_row(
            "SELECT display_name(folded_name,case_mask) FROM dentries WHERE child_id=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(name, b"aBc\xff");
    assert!(c
        .query_row("SELECT display_name(X'41',X'02')", [], |r| r
            .get::<_, Vec<u8>>(0))
        .is_err());
    assert_eq!(
        c.query_row("SELECT length(entries) FROM inode_manifests", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        24
    );
    for (id, bytes) in [(1, b"abc".as_slice()), (2, b"abcabc"), (3, b"")] {
        let inode = meta::load_inode(&c, 7, id).unwrap().unwrap();
        assert_eq!(
            (
                inode.attributes,
                inode.created_ns,
                inode.accessed_ns,
                inode.written_ns,
                inode.changed_ns
            ),
            (17, 11, 22, 33, 44)
        );
        assert_eq!(s.read_chunks_inode(&c, &inode, 0, 999).unwrap(), bytes);
    }
    assert_eq!(
        s.overlay().slab(7).unwrap().read_all(4).unwrap().unwrap(),
        b"slab"
    );
    assert_eq!(s.create_workspace("new").unwrap(), 43);
    assert_eq!(s.stats().unwrap().total_logical_bytes, 13);
    DedupStore::verify_stats_readonly(&copy.0).unwrap();
}

#[test]
fn rollback_before_writes_restores_original_files_and_is_sealed_on_open() {
    let f = fixture();
    let root = &f.0;
    let original = || ["store.json", "meta.sqlite"].map(|name| fs::read(root.join(name)).unwrap());
    let saved = original();
    migrate::upgrade(root, Mode::InPlace).unwrap();
    DedupStore::read_overview_readonly(root).unwrap();
    DedupStore::verify_stats_readonly(root).unwrap();
    assert!(!root.join("meta.sqlite").exists());
    migrate::rollback(root).unwrap();
    assert_eq!(original(), saved);
    migrate::upgrade(root, Mode::InPlace).unwrap();
    let s = DedupStore::open(root).unwrap();
    s.create_workspace("added").unwrap();
    drop(s);
    assert!(migrate::rollback(root).is_err());
    assert_eq!(DedupStore::list_workspaces_readonly(root).unwrap().len(), 2);
}

#[test]
fn interrupted_cutover_recovers_and_tampered_backup_is_rejected() {
    let f = fixture();
    let root = &f.0;
    let dir = root.join(".dedupfs-upgrade");
    migrate::upgrade(root, Mode::InPlace).unwrap();
    fs::rename(dir.join("ready"), dir.join("prepared")).unwrap();
    fs::rename(root.join("store.json"), dir.join("config.next")).unwrap();
    assert!(DedupStore::open(root).is_err());
    assert!(DedupStore::init(root, StoreConfig::default()).is_err());
    migrate::rollback(root).unwrap();
    assert_eq!(migrate::status(root).unwrap(), "v1");
    migrate::upgrade(root, Mode::InPlace).unwrap();
    fs::write(dir.join("config.v1"), b"bad").unwrap();
    assert!(migrate::rollback(root).is_err());
    assert!(root.join(META_FILE).exists());
}

#[test]
fn migration_rejects_busy_dirty_or_inconsistent_sources() {
    let f = fixture();
    let root = &f.0;
    for name in ["mounts/test.lock", "overlay/7/.clean", "meta.sqlite-wal"] {
        fs::write(root.join(name), b"dirty").unwrap();
        assert!(migrate::upgrade(root, Mode::DryRun).is_err());
        fs::remove_file(root.join(name)).unwrap();
    }
    for sql in [
        "UPDATE chunks SET refcount=2",
        "UPDATE import_state SET in_progress=1",
        "INSERT INTO pending_chunk_releases SELECT hash,1 FROM chunks",
        "UPDATE inodes SET size=4 WHERE inode_id=1",
        "UPDATE dentries SET folded_name=X'41' WHERE child_id=2",
        "UPDATE inodes SET manifest=X'00' WHERE inode_id=2",
    ] {
        let f = fixture();
        Connection::open(f.0.join("meta.sqlite"))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        assert!(migrate::upgrade(&f.0, Mode::DryRun).is_err(), "{sql}");
    }
    let path = pack_path(&root.join("packs"), 1);
    let mut data = fs::read(&path).unwrap();
    *data.last_mut().unwrap() ^= 1;
    fs::write(&path, data).unwrap();
    assert!(migrate::upgrade(root, Mode::InPlace).is_err());
    assert!(!root.join(META_FILE).exists());
    migrate::rollback(root).unwrap();
    assert_eq!(migrate::status(root).unwrap(), "v1");
}

#[test]
fn stats_track_changes_rollback_and_rebuild() {
    let f = fixture();
    let root = &f.0;
    migrate::upgrade(root, Mode::InPlace).unwrap();
    let s = DedupStore::open(root).unwrap();
    let c = s.open_conn().unwrap();
    c.execute_batch(
        "BEGIN; UPDATE inodes SET size=100 WHERE inode_id=4; DELETE FROM chunks; ROLLBACK;",
    )
    .unwrap();
    DedupStore::verify_stats_readonly(root).unwrap();
    s.clone_workspace("main", "copy").unwrap();
    assert_eq!(s.stats().unwrap().total_logical_bytes, 26);
    DedupStore::verify_stats_readonly(root).unwrap();
    s.remove_workspace("copy").unwrap();
    DedupStore::verify_stats_readonly(root).unwrap();
    c.execute_batch("UPDATE store_stats SET unique_chunks=99; DELETE FROM workspace_stats;")
        .unwrap();
    assert!(DedupStore::verify_stats_readonly(root).is_err());
    s.rebuild_stats().unwrap();
    DedupStore::verify_stats_readonly(root).unwrap();
    let stats = s.stats().unwrap();
    assert_eq!(
        (stats.total_files, stats.overlay_bytes, stats.unique_chunks),
        (4, 4, 1)
    );
}

#[test]
fn fsck_rejects_invalid_v2_references_and_deleted_ids_are_not_reused() {
    let f = fixture();
    migrate::upgrade(&f.0, Mode::InPlace).unwrap();
    let s = DedupStore::open(&f.0).unwrap();
    let c = s.open_conn().unwrap();
    c.execute_batch("UPDATE inodes SET size=4 WHERE inode_id=1")
        .unwrap();
    assert!(s.fsck(false).is_err());
    c.execute_batch(
        "UPDATE inodes SET size=3 WHERE inode_id=1;
        UPDATE inode_manifests SET entries=zeroblob(24)",
    )
    .unwrap();
    assert!(s.fsck(true).is_err());
    c.execute_batch("DELETE FROM inodes WHERE inode_id=2;")
        .unwrap();
    let count: i64 = c
        .query_row("SELECT count(*) FROM inode_manifests", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
    let old: i64 = c
        .query_row("SELECT chunk_id FROM chunks", [], |r| r.get(0))
        .unwrap();
    c.execute_batch("DELETE FROM chunks;
        INSERT INTO chunks(hash,pack_id,offset,raw_len,stored_len,codec,refcount) VALUES(zeroblob(32),1,16,3,3,0,1)").unwrap();
    let next: i64 = c
        .query_row("SELECT chunk_id FROM chunks", [], |r| r.get(0))
        .unwrap();
    assert!(next > old);
    assert_eq!(s.fsck(false).unwrap().missing_chunks, 1);
}
