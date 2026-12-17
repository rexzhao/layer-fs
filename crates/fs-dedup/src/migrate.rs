//! Offline v1 -> v2 upgrade. No startup recovery or writable SQLite handle on v1.
use crate::{
    chunker::{Hash32, MAX_CHUNK_BYTES},
    meta::{self, ChunkRef, META_FILE},
    overlay::OverlayStore,
    pack::{pack_path, ChunkLoc, PackStore, PACK_HEADER_BYTES, RECORD_HEADER_BYTES},
    slab::WorkspaceSlab,
    Codec, Error, Result, StoreConfig,
};
use rusqlite::{params, Connection};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

pub(crate) const BACKUP: &str = ".dedupfs-upgrade";
const OLD: &str = "meta.sqlite";
const CONFIG: &str = "store.json";

fn require(ok: bool, reason: &str) -> Result<()> {
    if !ok {
        return Err(Error::InvalidInput(reason.into()));
    }
    Ok(())
}

fn locked(path: &Path, exclusive: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(if exclusive { 0 } else { 1 });
    }
    options.open(path).map_err(|e| {
        Error::Other(format!(
            "cannot lock {} ({e}), close all store clients",
            path.display()
        ))
    })
}

fn offline(root: &Path) -> Result<File> {
    let lock = locked(&root.join("pack.lock"), true)?;
    for item in fs::read_dir(root.join("mounts"))? {
        require(
            item?
                .path()
                .extension()
                .is_none_or(|s| !s.eq_ignore_ascii_case("lock")),
            "mount lock present, unmount cleanly with v1 first",
        )?;
    }
    Ok(lock)
}

pub(crate) fn check_readable(root: &Path) -> Result<()> {
    let dir = root.join(BACKUP);
    require(
        !dir.try_exists()?
            || dir.join("writable").try_exists()?
            || dir.join("ready").try_exists()?,
        "incomplete upgrade, run dedupfs migrate <store> --status / --rollback",
    )
}

// Hold the same lock as rollback. Rename the marker BEFORE any recovery/config writes.
pub(crate) fn before_write(root: &Path) -> Result<()> {
    let dir = root.join(BACKUP);
    if !dir.try_exists()? || dir.join("writable").try_exists()? {
        return Ok(());
    }
    let _guard = locked(&root.join("pack.lock"), true)?;
    require(
        dir.join("ready").try_exists()?,
        "upgrade not ready for writes",
    )?;
    fs::rename(dir.join("ready"), dir.join("writable"))?;
    Ok(())
}

pub fn status(root: &Path) -> Result<&'static str> {
    let dir = root.join(BACKUP);
    if dir.try_exists()? {
        if dir.join("writable").try_exists()? {
            return Ok("v2 (rollback disabled)");
        }
        if dir.join("ready").try_exists()? {
            return Ok("v2 (rollback available)");
        }
        return Ok("incomplete upgrade, run --rollback");
    }
    if root.join(OLD).is_file() && root.join(CONFIG).is_file() {
        return Ok("v1");
    }
    crate::DedupStore::read_config(root)?;
    Ok("v2")
}

fn digest(path: &Path) -> Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    std::io::copy(&mut File::open(path)?, &mut hasher)?;
    Ok(hasher.finalize())
}

fn fingerprint(config: &Path, db: &Path) -> Result<String> {
    Ok(format!("{} {}", digest(config)?, digest(db)?))
}

fn save(path: &Path, text: &str) -> Result<()> {
    let mut f = File::create_new(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    Ok(())
}

fn no_journal(root: &Path, name: &str) -> Result<()> {
    for suffix in ["-wal", "-journal", "-shm"] {
        let path = root.join(format!("{name}{suffix}"));
        require(
            !path.try_exists()?,
            &format!(
                "{} present, close and checkpoint the database with its original version first",
                path.display()
            ),
        )?;
    }
    Ok(())
}

// Each rename is reversible, including a crash between the two v1 moves. Keep the
// retired candidate for inspection. Never delete files found in the user's store.
pub fn rollback(root: &Path) -> Result<()> {
    let _lock = offline(root)?;
    let dir = root.join(BACKUP);
    require(
        dir.is_dir() && !dir.join("writable").try_exists()?,
        "rollback unavailable after writable open or without an upgrade",
    )?;
    let cfg = root.join(CONFIG);
    let db = root.join(OLD);
    let original = dir.join("config.v1");
    let backup = dir.join("database.v1");
    let ready = dir.join("ready");
    let marker = if ready.try_exists()? {
        ready.clone()
    } else {
        dir.join("prepared")
    };
    if original.try_exists()? || backup.try_exists()? {
        no_journal(root, META_FILE)?;
        no_journal(root, OLD)?;
        require(
            original.is_file() && !(backup.try_exists()? && db.try_exists()?),
            "conflicting v1 files",
        )?;
        let source = if backup.is_file() { &backup } else { &db };
        require(
            fingerprint(&original, source)? == fs::read_to_string(&marker)?,
            "v1 backup checksum mismatch",
        )?;
        if cfg.try_exists()? {
            meta::parse_config(&fs::read_to_string(&cfg)?)?;
        }
        if marker == ready {
            fs::rename(ready, dir.join("prepared"))?;
        }
        if cfg.try_exists()? {
            fs::rename(&cfg, dir.join("retired.json"))?;
        }
        if root.join(META_FILE).try_exists()? {
            fs::rename(root.join(META_FILE), dir.join("retired.sqlite"))?;
        }
        if backup.try_exists()? {
            fs::rename(backup, db)?;
        }
        fs::rename(original, cfg)?;
    } else {
        require(
            db.is_file() && cfg.is_file() && !root.join(META_FILE).try_exists()?,
            "incomplete backup",
        )?;
    }
    fs::rename(
        dir,
        root.join(format!(".dedupfs-retired-{}", meta::now_ns())),
    )?;
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let typ = src.symlink_metadata()?.file_type();
    if typ.is_dir() {
        fs::create_dir(dst)?;
        for item in fs::read_dir(src)? {
            let item = item?;
            copy_tree(&item.path(), &dst.join(item.file_name()))?;
        }
    } else {
        require(typ.is_file(), "unsupported link or special file in store")?;
        let mut out = File::create_new(dst)?;
        std::io::copy(&mut File::open(src)?, &mut out)?;
        out.sync_all()?;
        drop(out);
        require(digest(src)? == digest(dst)?, "copy checksum mismatch")?;
    }
    Ok(())
}

pub enum Mode<'a> {
    DryRun,
    InPlace,
    Copy(&'a Path),
}

pub fn upgrade(root: &Path, mode: Mode<'_>) -> Result<String> {
    let root = meta::normalize_local_path(&fs::canonicalize(root)?);
    let _lock = offline(&root)?;
    require(
        status(&root)? == "v1" && !root.join(META_FILE).try_exists()?,
        "expected a v1 store without an upgrade in progress",
    )?;
    let cfg = root.join(CONFIG);
    let old = root.join(OLD);
    let cfg_guard = locked(&cfg, false)?;
    let db_guard = locked(&old, false)?;
    no_journal(&root, OLD)?;
    no_journal(&root, META_FILE)?;
    let raw = fs::read_to_string(&cfg)?;
    let original: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| Error::InvalidInput(format!("v1 config: {e}")))?;
    require(original["version"] == 1, "unsupported version")?;
    let mut config: StoreConfig = serde_json::from_value(original.clone())
        .map_err(|e| Error::InvalidInput(format!("v1 config: {e}")))?;
    let fields = serde_json::to_value(&config).map_err(|e| Error::Other(e.to_string()))?;
    require(
        original
            .as_object()
            .is_some_and(|o| o.keys().all(|key| fields.get(key).is_some())),
        "unknown v1 configuration fields",
    )?;
    config.version = meta::STORE_FORMAT_VERSION;
    let json = meta::config_json(&config)?;
    let dry = matches!(mode, Mode::DryRun);
    let dir = match mode {
        Mode::DryRun => PathBuf::new(),
        Mode::InPlace => root.join(BACKUP),
        Mode::Copy(dst) => {
            let parent = dst
                .parent()
                .filter(|x| !x.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let parent = meta::normalize_local_path(&fs::canonicalize(parent)?);
            require(
                !parent
                    .ancestors()
                    .any(|a| a == root || a.join(OLD).is_file() || a.join(META_FILE).is_file()),
                "destination must be outside existing stores",
            )?;
            parent.join(
                dst.file_name()
                    .ok_or_else(|| Error::InvalidInput("invalid destination".into()))?,
            )
        }
    };
    if !dry {
        fs::create_dir(&dir)?;
    }
    // Empty filename uses a private temporary SQLite file, removed by SQLite on close.
    let path = if dry {
        PathBuf::new()
    } else {
        dir.join(META_FILE)
    };
    let mut conn = Connection::open(&path)?;
    meta::create_schema(&conn)?;
    let uri = old
        .to_str()
        .ok_or_else(|| Error::InvalidInput("invalid path".into()))?
        .replace('\\', "/")
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    conn.execute(
        "ATTACH DATABASE ?1 AS v1",
        [format!("file:{uri}?mode=ro&immutable=1")],
    )?;
    let report = convert(&mut conn, &root, !dry)?;
    conn.close().map_err(|(_, e)| e)?;
    if dry {
        return Ok(report);
    }
    save(&dir.join("config.next"), &json)?;
    if matches!(mode, Mode::Copy(_)) {
        for name in ["packs", "overlay"] {
            copy_tree(&root.join(name), &dir.join(name))?;
        }
        fs::create_dir(dir.join("mounts"))?;
        File::create_new(dir.join("pack.lock"))?;
        fs::rename(dir.join("config.next"), dir.join(CONFIG))?;
    } else {
        save(&dir.join("prepared"), &fingerprint(&cfg, &old)?)?;
        drop(cfg_guard);
        fs::rename(&cfg, dir.join("config.v1"))?;
        drop(db_guard);
        fs::rename(&old, dir.join("database.v1"))?;
        fs::rename(path, root.join(META_FILE))?;
        fs::rename(dir.join("config.next"), cfg)?;
        fs::rename(dir.join("prepared"), dir.join("ready"))?;
    }
    Ok(report)
}

fn convert(conn: &mut Connection, root: &Path, verify: bool) -> Result<String> {
    let check: String = conn.query_row("PRAGMA v1.integrity_check", [], |r| r.get(0))?;
    require(check == "ok", &check)?;
    let version: i64 = conn.query_row("PRAGMA v1.user_version", [], |r| r.get(0))?;
    require(version == 0, "unknown legacy database version")?;
    let pending: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM v1.import_state WHERE in_progress<>0)
        OR EXISTS(SELECT 1 FROM v1.pending_chunk_releases)
        OR EXISTS(SELECT 1 FROM v1.chunks WHERE corrupt<>0 OR refcount<=0)",
        [],
        |r| r.get(0),
    )?;
    require(
        !pending,
        "unfinished import, pending releases or corrupt chunks, recover with v1 first",
    )?;
    let tx = conn.transaction()?;
    tx.execute_batch("
        INSERT INTO workspaces SELECT ws_id,name,root_inode,next_inode,created_ns FROM v1.workspaces;
        DELETE FROM main.sqlite_sequence WHERE name='workspaces';
        INSERT INTO main.sqlite_sequence SELECT name,seq FROM v1.sqlite_sequence WHERE name='workspaces';
        INSERT INTO import_state SELECT ws_id,in_progress,epoch,scrubbed FROM v1.import_state;
        INSERT INTO packs SELECT pack_id,size_bytes,live_bytes,dead_bytes,sealed FROM v1.packs;
        INSERT INTO chunks(hash,pack_id,offset,raw_len,stored_len,codec,refcount,corrupt)
            SELECT hash,pack_id,offset,raw_len,stored_len,codec,refcount,corrupt FROM v1.chunks ORDER BY hash;
        INSERT INTO dentries SELECT ws_id,parent_id,folded_name,case_mask(display_name),child_id,kind FROM v1.dentries;
    ")?;
    tx.create_scalar_function(
        "fold_name",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(fs_semantics::name::fold_bytes(ctx.get_raw(0).as_blob()?)),
    )?;
    let invalid: bool = tx.query_row(
        "SELECT EXISTS(
        SELECT 1 FROM dentries d JOIN v1.dentries v USING(ws_id,parent_id,folded_name)
        WHERE display_name(d.folded_name,d.case_mask)<>v.display_name
           OR d.folded_name<>fold_name(v.display_name))",
        [],
        |r| r.get(0),
    )?;
    require(!invalid, "v1 name cannot round-trip")?;
    let overlay = OverlayStore::new(root.join("overlay"));
    let mut slabs = HashMap::new();
    let mut workspaces = tx.prepare("SELECT ws_id FROM workspaces")?;
    for id in workspaces.query_map([], |r| r.get::<_, i64>(0))? {
        let id = id? as u64;
        let marker = overlay.clean_marker_path(id);
        require(
            !marker.try_exists()? || fs::read(marker)? == b"clean",
            "dirty overlay, recover and unmount with v1",
        )?;
        slabs.insert(id, WorkspaceSlab::inspect(overlay.workspace_dir(id))?);
    }
    drop(workspaces);
    let packs_dir = root.join("packs");
    let bad_accounting: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM packs p LEFT JOIN
          (SELECT pack_id, sum(stored_len+?1) AS live FROM chunks GROUP BY pack_id) c USING(pack_id)
          WHERE p.live_bytes<>coalesce(c.live,0) OR p.dead_bytes<0
             OR p.size_bytes<>?2+p.live_bytes+p.dead_bytes)",
        params![RECORD_HEADER_BYTES as i64, PACK_HEADER_BYTES as i64],
        |r| r.get(0),
    )?;
    require(
        !bad_accounting,
        "pack accounting mismatch, check with v1 fsck",
    )?;
    let mut packs = tx.prepare("SELECT pack_id,size_bytes FROM packs")?;
    for row in packs.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (id, size) = row?;
        let (id, size) = (id as u64, size as u64);
        let path = pack_path(&packs_dir, id);
        let mut header = [0; PACK_HEADER_BYTES as usize];
        crate::pack::read_exact_at(&File::open(&path)?, 0, &mut header)?;
        require(
            &header[..8] == crate::pack::PACK_MAGIC && header[8..] == id.to_le_bytes(),
            &format!("pack {id} header mismatch"),
        )?;
        require(
            size >= PACK_HEADER_BYTES && path.metadata()?.len() == size,
            &format!("pack {id} length mismatch"),
        )?;
    }
    drop(packs);
    let reader = PackStore::open(packs_dir, 0, 0, 0);
    let mut chunks = HashMap::new();
    let mut stmt = tx.prepare(
        "SELECT hash,chunk_id,pack_id,offset,raw_len,stored_len,codec,refcount,size_bytes
        FROM chunks LEFT JOIN packs USING(pack_id) ORDER BY pack_id,offset",
    )?;
    let mut rows = stmt.query([])?;
    let mut previous = None;
    while let Some(row) = rows.next()? {
        let hash: Hash32 = row.get(0)?;
        let id: i64 = row.get(1)?;
        let loc = ChunkLoc {
            pack_id: row.get::<_, i64>(2)? as u64,
            offset: row.get::<_, i64>(3)? as u64,
            raw_len: row.get(4)?,
            stored_len: row.get(5)?,
            codec: Codec::from_u8(row.get(6)?)?,
        };
        require(loc.offset <= i64::MAX as u64, "negative offset")?;
        let end = loc.offset + RECORD_HEADER_BYTES as u64 + loc.stored_len as u64;
        require(
            loc.offset >= PACK_HEADER_BYTES
                && end <= row.get::<_, i64>(8)? as u64
                && previous.is_none_or(|(pid, last)| pid != loc.pack_id || loc.offset >= last)
                && loc.raw_len > 0
                && loc.raw_len as usize <= MAX_CHUNK_BYTES
                && loc.stored_len as usize <= 2 * MAX_CHUNK_BYTES,
            "invalid chunk bounds",
        )?;
        previous = Some((loc.pack_id, end));
        if verify {
            reader.verify_chunk(&hash, loc)?;
        }
        chunks.insert(
            hash,
            (
                ChunkRef {
                    id,
                    raw_len: loc.raw_len,
                },
                row.get::<_, i64>(7)?,
            ),
        );
    }
    drop(rows);
    drop(stmt);
    let mut count = 0u64;
    {
        let mut old=tx.prepare("SELECT ws_id,inode_id,kind,size,attributes,created_ns,accessed_ns,written_ns,changed_ns,
            storage_mode,manifest,dirty_since_ns,pinned_overlay,import_epoch FROM v1.inodes")?;
        let mut insert = tx.prepare("INSERT INTO inodes VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
        let mut rows = old.query([])?;
        while let Some(row) = rows.next()? {
            let ws: u64 = row.get::<_, i64>(0)? as u64;
            let ino: u64 = row.get::<_, i64>(1)? as u64;
            let kind: u8 = row.get(2)?;
            let size: u64 = row.get::<_, i64>(3)? as u64;
            let mode: u8 = row.get(9)?;
            let old: Vec<u8> = row.get(10)?;
            require(
                ws <= i64::MAX as u64
                    && ino <= i64::MAX as u64
                    && old.len() % 36 == 0
                    && matches!((kind, mode), (1, 0 | 1) | (2, 0)),
                "invalid v1 inode",
            )?;
            let mut blob = Vec::with_capacity(old.len() / 3);
            let mut total = 0u64;
            for entry in old.chunks_exact(36) {
                let (reference, refs) = chunks
                    .get_mut(&entry[..32])
                    .ok_or_else(|| Error::Corrupt(format!("missing chunk at {ws}/{ino}")))?;
                require(
                    entry[32..] == reference.raw_len.to_le_bytes() && *refs > 0,
                    "chunk length or refcount mismatch",
                )?;
                *refs -= 1;
                total += reference.raw_len as u64;
                reference.append(&mut blob);
            }
            if mode == 1 {
                let path = overlay.file_path(ws, ino);
                let len = if path.try_exists()? {
                    Some(path.metadata()?.len())
                } else {
                    slabs.get(&ws).and_then(|s| s.file_len(ino))
                };
                require(
                    // Newly created empty slab entries need no physical record.
                    old.is_empty() && len.unwrap_or(0) == size,
                    &format!("overlay missing or length mismatch at {ws}/{ino}"),
                )?;
            } else {
                require(
                    total == size && (kind == 1 || size == 0),
                    &format!("inode size mismatch at {ws}/{ino}"),
                )?;
            }
            let (inline, n) = meta::store_manifest(&tx, ws, ino, &blob)?;
            let int = |i: usize| row.get::<_, i64>(i);
            insert.execute(params![
                ws as i64,
                ino as i64,
                kind,
                size as i64,
                int(4)?,
                int(5)?,
                int(6)?,
                int(7)?,
                int(8)?,
                mode,
                inline,
                n,
                int(11)?,
                int(12)?,
                int(13)?
            ])?;
            count += 1;
        }
    }
    require(
        chunks.values().all(|(_, left)| *left == 0),
        "unreferenced chunk counts remain",
    )?;
    let bad:bool=tx.query_row("WITH RECURSIVE reachable(ws_id,inode_id) AS (
        SELECT ws_id, root_inode FROM workspaces UNION
        SELECT d.ws_id,d.child_id FROM reachable r JOIN dentries d ON d.ws_id=r.ws_id AND d.parent_id=r.inode_id
    )
    SELECT EXISTS(SELECT 1 FROM workspaces w LEFT JOIN inodes i ON i.ws_id=w.ws_id AND i.inode_id=w.root_inode
        WHERE i.kind IS NOT 2 OR w.root_inode<>0 OR w.next_inode<=(SELECT max(inode_id) FROM inodes WHERE ws_id=w.ws_id))
    OR EXISTS(SELECT 1 FROM dentries d
        LEFT JOIN inodes p ON p.ws_id=d.ws_id AND p.inode_id=d.parent_id
        LEFT JOIN inodes c ON c.ws_id=d.ws_id AND c.inode_id=d.child_id
        WHERE p.kind IS NOT 2 OR c.kind IS NOT d.kind OR d.child_id=0)
    OR EXISTS(SELECT 1 FROM dentries GROUP BY ws_id,child_id HAVING count(*)<>1)
    OR (SELECT count(*) FROM reachable)<>(SELECT count(*) FROM inodes)",[],|r|r.get(0))?;
    require(!bad, "invalid workspace tree or next inode")?;
    meta::verify_stats(&tx)?;
    tx.commit()?;
    let check: String = conn.query_row("PRAGMA main.integrity_check", [], |r| r.get(0))?;
    require(check == "ok", &check)?;
    let bytes: i64 = conn.query_row(
        "SELECT page_count*page_size FROM pragma_page_count,pragma_page_size",
        [],
        |r| r.get(0),
    )?;
    Ok(format!("{} workspaces, {count} inodes, {} chunks, v2 metadata {bytes} bytes, pack contents verified={verify}",slabs.len(),chunks.len()))
}
