//! Lightweight SQLite metadata database (`meta.v2.sqlite`) and `store.json` config.
//!
//! Stores ONLY directory trees, inode metadata, inline compact chunk manifests
//! (`[chunk_id_i64 | raw_len_u32] * N`), chunk index (`hash -> pack_id, offset, refcount`),
//! and pack accounting (`live_bytes`, `dead_bytes`). File payloads NEVER live in SQLite.

use crate::chunker::{Codec, Hash32};
use crate::error::{Error, Result};
use crate::pack::{ChunkLoc, DEFAULT_PACK_TARGET_BYTES};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Strips the Windows verbatim `\\?\` prefix from standard local drive paths (`\\?\X:\...`)
/// when the resulting path stays comfortably under Windows `MAX_PATH` (leaving headroom for
/// SQLite's `-wal` / `-shm` / `-journal` suffixes).
///
/// `std::fs::canonicalize()` on Windows returns `\\?\X:\...`, which begins with `\\`. SQLite
/// 3.53's `winIsUNCPath()` treats any path starting with `\\` as a UNC network share and enables
/// `winShmNode.bUseSharedLockHandle = 1`. That code path has a race in `winShmLock()` where
/// concurrent readers unlocking the same shared WAL read-mark both skip `UnlockFileEx`, leaking
/// the OS byte lock on `hSharedShm` permanently and freezing all WAL checkpoints.
pub(crate) fn normalize_local_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                let bytes = rest.as_bytes();
                let is_drive_path = bytes.len() >= 3
                    && bytes[0].is_ascii_alphabetic()
                    && bytes[1] == b':'
                    && (bytes[2] == b'\\' || bytes[2] == b'/');
                if is_drive_path && rest.len() < 240 {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path.to_path_buf()
}

pub const STORE_FORMAT_VERSION: u32 = 2;
pub const META_FILE: &str = "meta.v2.sqlite";

pub(crate) fn config_json(cfg: &StoreConfig) -> Result<String> {
    if cfg.version != STORE_FORMAT_VERSION {
        return Err(Error::InvalidInput("unsupported store version".into()));
    }
    let mut options = serde_json::to_value(cfg).map_err(|e| Error::Other(e.to_string()))?;
    options.as_object_mut().unwrap().remove("version");
    Ok(serde_json::json!({
        "format": "dedupfs", "version": STORE_FORMAT_VERSION,
        "metadata": {"database": META_FILE}, "options": options,
    })
    .to_string())
}

pub(crate) fn parse_config(raw: &str) -> Result<StoreConfig> {
    let mut doc: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| Error::Corrupt(format!("invalid store.json: {e}")))?;
    if doc["version"] == 1 {
        return Err(Error::InvalidInput(
            "v1 store: run dedupfs migrate <store> --dry-run".into(),
        ));
    }
    if doc["format"] != "dedupfs"
        || doc["version"] != STORE_FORMAT_VERSION
        || doc["metadata"]["database"] != META_FILE
        || !doc["options"].is_object()
    {
        return Err(Error::InvalidInput(
            "invalid or unsupported store format".into(),
        ));
    }
    let mut options = doc["options"].take();
    options["version"] = STORE_FORMAT_VERSION.into();
    serde_json::from_value(options).map_err(|e| Error::Corrupt(format!("invalid store.json: {e}")))
}

pub const DEFAULT_WORKSPACE: &str = "main";
pub const ROOT_INODE: u64 = 0;

pub const KIND_FILE: u8 = 1;
pub const KIND_DIR: u8 = 2;

pub const STORAGE_CHUNKS: u8 = 0;
pub const STORAGE_OVERLAY: u8 = 1;

fn default_verify_reads() -> bool {
    false
}

/// Persistent store configuration written to `<store>/store.json`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct StoreConfig {
    pub version: u32,
    pub codec: Codec,
    pub pack_target_bytes: u64,
    pub volume_size_bytes: u64,
    /// Directory/file patterns skipped during `import` and `import --update`
    /// (e.g. `"Temp"`, `"Logs"`, `"Library/ShaderCache"`).
    #[serde(default)]
    pub import_exclude: Vec<String>,
    /// Directory/file patterns kept in local NTFS sparse overlay (never moved to pack CAS
    /// by background `dedup`), so Unity/IDE ephemeral folders stay native-speed without
    /// creating dead pack churn.
    #[serde(default)]
    pub no_dedup: Vec<String>,
    /// Q5: Verify BLAKE3-256 content digest on every uncached `.pack` chunk read (default: `false`).
    /// Record headers, `corrupt=1` flags, `gc`, and `fsck --verify-packs` are always verified;
    /// enable `true` for paranoid per-read bit-rot checking at the cost of extra CPU on cold reads.
    #[serde(default = "default_verify_reads")]
    pub verify_reads: bool,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            version: STORE_FORMAT_VERSION,
            codec: Codec::Zstd1,
            pack_target_bytes: DEFAULT_PACK_TARGET_BYTES,
            volume_size_bytes: 2 * 1024 * 1024 * 1024 * 1024, // 2 TiB reported virtual volume
            import_exclude: Vec::new(),
            no_dedup: Vec::new(),
            verify_reads: false,
        }
    }
}

/// One workspace record.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WorkspaceInfo {
    pub ws_id: u64,
    pub name: String,
    pub root_inode: u64,
    pub created_ns: i64,
    pub files: u64,
    pub dirs: u64,
    pub logical_bytes: u64,
    pub overlay_files: u64,
    pub overlay_bytes: u64,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct PackGroup {
    pub packs: u64,
    pub live_bytes: u64,
    pub dead_bytes: u64,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Fragmentation {
    /// Lower bounds in percent: 0, 30, 50, 75, 90. Excludes fully dead packs.
    pub buckets: [PackGroup; 5],
    pub candidates: PackGroup,
    pub best: PackGroup,
}

/// Overall store storage & deduplication statistics.
#[derive(Clone, Debug, serde::Serialize)]
pub struct StoreStats {
    pub workspaces: u64,
    pub total_files: u64,
    pub total_logical_bytes: u64,
    pub overlay_files: u64,
    pub overlay_bytes: u64,
    pub unique_chunks: u64,
    pub unique_raw_bytes: u64,
    pub stored_chunk_bytes: u64,
    pub pack_count: u64,
    pub pack_disk_bytes: u64,
    pub pack_dead_bytes: u64,
    pub empty_packs: u64,
    pub empty_pack_bytes: u64,
    pub fragmentation: Fragmentation,
    pub meta_db_bytes: u64,
}

/// One inode row loaded from `meta.v2.sqlite`.
#[derive(Clone, Debug)]
pub struct InodeRow {
    pub inode_id: u64,
    pub kind: u8,
    pub size: u64,
    pub attributes: u32,
    pub created_ns: i64,
    pub accessed_ns: i64,
    pub written_ns: i64,
    pub changed_ns: i64,
    pub storage_mode: u8,
    pub manifest: Vec<u8>,
    pub dirty_since_ns: i64,
    pub pinned_overlay: bool,
}

/// Entry inside a decoded chunk manifest: `(chunk_hash, raw_len)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManifestEntry {
    pub hash: Hash32,
    pub raw_len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkRef {
    pub id: i64,
    pub raw_len: u32,
}

pub const MANIFEST_ENTRY_BYTES: usize = 12;

impl ChunkRef {
    pub(crate) fn decode(rec: &[u8]) -> Result<Self> {
        let id = i64::from_le_bytes(rec[..8].try_into().unwrap());
        let raw_len = u32::from_le_bytes(rec[8..].try_into().unwrap());
        if id <= 0 || raw_len == 0 {
            return Err(Error::Corrupt("invalid chunk reference".into()));
        }
        Ok(Self { id, raw_len })
    }

    pub(crate) fn append(self, blob: &mut Vec<u8>) {
        blob.extend_from_slice(&self.id.to_le_bytes());
        blob.extend_from_slice(&self.raw_len.to_le_bytes());
    }
}

pub fn decode_manifest(blob: &[u8]) -> Result<Vec<ChunkRef>> {
    if blob.len() % MANIFEST_ENTRY_BYTES != 0 {
        return Err(Error::Corrupt("invalid manifest length".into()));
    }
    blob.chunks_exact(MANIFEST_ENTRY_BYTES)
        .map(ChunkRef::decode)
        .collect()
}

pub(crate) fn encode_manifest(conn: &Connection, entries: &[ManifestEntry]) -> Result<Vec<u8>> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare_cached("SELECT chunk_id FROM chunks WHERE hash=?1 AND raw_len=?2 AND corrupt=0")?;
    let mut blob = Vec::with_capacity(entries.len() * MANIFEST_ENTRY_BYTES);
    for e in entries {
        let id = stmt.query_row(params![e.hash, e.raw_len], |r| r.get(0))?;
        ChunkRef {
            id,
            raw_len: e.raw_len,
        }
        .append(&mut blob);
    }
    Ok(blob)
}

pub(crate) fn chunk_hash(conn: &Connection, id: i64) -> Result<Hash32> {
    Ok(conn
        .prepare_cached("SELECT hash FROM chunks WHERE chunk_id=?1")?
        .query_row([id], |r| r.get(0))?)
}

/// Called in the same transaction as the owning inode insert/update.
pub(crate) fn store_manifest(
    conn: &Connection,
    ws: u64,
    inode: u64,
    blob: &[u8],
) -> Result<(i64, i64)> {
    let n = blob.len() / MANIFEST_ENTRY_BYTES;
    let inline = if n == 1 {
        i64::from_le_bytes(blob[..8].try_into().unwrap())
    } else {
        0
    };
    if n > 1 {
        conn.prepare_cached("INSERT OR REPLACE INTO inode_manifests VALUES (?1, ?2, ?3)")?
            .execute(params![ws as i64, inode as i64, blob])?;
    }
    Ok((inline, n as i64))
}

pub(crate) fn case_mask(name: &[u8]) -> Vec<u8> {
    let mut mask = Vec::new();
    for (index, byte) in name.iter().enumerate() {
        if byte.is_ascii_lowercase() {
            mask.resize(index / 8 + 1, 0);
            mask[index / 8] |= 1 << (index % 8);
        }
    }
    mask
}

pub(crate) fn display_name(folded: &[u8], mask: &[u8]) -> Result<Vec<u8>> {
    let mut name = folded.to_vec();
    apply_case_mask(&mut name, mask)?;
    Ok(name)
}

pub(crate) fn apply_case_mask(name: &mut [u8], mask: &[u8]) -> Result<()> {
    for (index, &byte) in mask.iter().enumerate() {
        let mut bits = byte;
        while bits != 0 {
            let offset = index * 8 + bits.trailing_zeros() as usize;
            let c = name
                .get_mut(offset)
                .filter(|c| c.is_ascii_uppercase())
                .ok_or_else(|| Error::Corrupt("invalid case mask".into()))?;
            c.make_ascii_lowercase();
            bits &= bits - 1;
        }
    }
    Ok(())
}

pub(crate) fn register_functions(conn: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    conn.create_scalar_function("case_mask", 1, flags, |ctx| {
        Ok(case_mask(ctx.get_raw(0).as_blob()?))
    })?;
    conn.create_scalar_function("display_name", 2, flags, |ctx| {
        display_name(ctx.get_raw(0).as_blob()?, ctx.get_raw(1).as_blob()?)
            .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))
    })?;
    conn.create_scalar_function("inline_ref", 2, flags, |ctx| {
        let mut bytes = Vec::with_capacity(MANIFEST_ENTRY_BYTES);
        ChunkRef {
            id: ctx.get(0)?,
            raw_len: ctx.get(1)?,
        }
        .append(&mut bytes);
        Ok(bytes)
    })?;
    Ok(())
}

/// Returns `true` for hot Unity / SVN / Git database or lock files that should stay pinned in
/// the local NTFS sparse overlay so LMDB `mmap` and SQLite locking never contend with background dedup.
pub fn is_hot_db_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "artifactdb"
            | "sourceassetdb"
            | "artifactdb-lock"
            | "sourceassetdb-lock"
            | "wc.db"
            | "wc.db-journal"
            | "wc.db-wal"
            | "wc.db-shm"
            | "index.lock"
    ) || lower.ends_with(".db")
        || lower.ends_with(".db-wal")
        || lower.ends_with(".db-shm")
        || lower.ends_with(".db-journal")
        || lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite-wal")
        || lower.ends_with(".sqlite-shm")
        || lower.ends_with(".mdb")
        || lower.ends_with(".lmdb")
        || lower.ends_with(".lock")
}

/// Current Unix timestamp in nanoseconds.
pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(i64::MAX as u128) as i64
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS packs (
    pack_id     INTEGER PRIMARY KEY,
    size_bytes  INTEGER NOT NULL,
    live_bytes  INTEGER NOT NULL,
    dead_bytes  INTEGER NOT NULL,
    sealed      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS chunks (
    chunk_id    INTEGER PRIMARY KEY AUTOINCREMENT,
    hash        BLOB NOT NULL UNIQUE CHECK(length(hash)=32),
    pack_id     INTEGER NOT NULL,
    offset      INTEGER NOT NULL,
    raw_len     INTEGER NOT NULL,
    stored_len  INTEGER NOT NULL,
    codec       INTEGER NOT NULL,
    refcount    INTEGER NOT NULL,
    corrupt     INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_chunks_pack ON chunks(pack_id);

CREATE TABLE IF NOT EXISTS workspaces (
    ws_id       INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL UNIQUE,
    root_inode  INTEGER NOT NULL,
    next_inode  INTEGER NOT NULL,
    created_ns  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS inodes (
    ws_id          INTEGER NOT NULL,
    inode_id       INTEGER NOT NULL,
    kind           INTEGER NOT NULL,
    size           INTEGER NOT NULL,
    attributes     INTEGER NOT NULL,
    created_ns     INTEGER NOT NULL,
    accessed_ns    INTEGER NOT NULL,
    written_ns     INTEGER NOT NULL,
    changed_ns     INTEGER NOT NULL,
    storage_mode   INTEGER NOT NULL,
    inline_chunk_id INTEGER NOT NULL DEFAULT 0,
    chunk_count     INTEGER NOT NULL DEFAULT 0,
    dirty_since_ns INTEGER NOT NULL,
    pinned_overlay INTEGER NOT NULL,
    import_epoch   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (ws_id, inode_id),
    CHECK (chunk_count >= 0 AND ((chunk_count = 1 AND inline_chunk_id > 0)
        OR (chunk_count <> 1 AND inline_chunk_id = 0))),
    CHECK (chunk_count = 0 OR (kind = 1 AND storage_mode = 0 AND size > 0))
) WITHOUT ROWID;

CREATE TABLE inode_manifests (
    ws_id INTEGER NOT NULL, inode_id INTEGER NOT NULL,
    entries BLOB NOT NULL CHECK(length(entries) >= 24 AND length(entries) % 12 = 0),
    PRIMARY KEY (ws_id, inode_id)
) WITHOUT ROWID;

CREATE TRIGGER drop_manifest AFTER DELETE ON inodes WHEN OLD.chunk_count > 1 BEGIN
    DELETE FROM inode_manifests WHERE ws_id=OLD.ws_id AND inode_id=OLD.inode_id;
END;
CREATE TRIGGER clear_manifest AFTER UPDATE OF chunk_count ON inodes
WHEN OLD.chunk_count > 1 AND NEW.chunk_count <= 1 BEGIN
    DELETE FROM inode_manifests WHERE ws_id=OLD.ws_id AND inode_id=OLD.inode_id;
END;

CREATE VIEW inode_payloads AS
SELECT i.*, CASE i.chunk_count WHEN 0 THEN X'' WHEN 1 THEN inline_ref(i.inline_chunk_id,i.size)
    ELSE (SELECT entries FROM inode_manifests m WHERE m.ws_id=i.ws_id AND m.inode_id=i.inode_id
          AND length(entries)=12*i.chunk_count) END AS manifest
FROM inodes i;

CREATE INDEX IF NOT EXISTS idx_inodes_overlay
    ON inodes(ws_id, storage_mode, pinned_overlay, dirty_since_ns)
    WHERE storage_mode = 1;

CREATE TABLE IF NOT EXISTS dentries (
    ws_id        INTEGER NOT NULL,
    parent_id    INTEGER NOT NULL,
    folded_name  BLOB NOT NULL,
    case_mask    BLOB NOT NULL,
    child_id     INTEGER NOT NULL,
    kind         INTEGER NOT NULL,
    PRIMARY KEY (ws_id, parent_id, folded_name)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_dentries_child
    ON dentries(ws_id, child_id);

CREATE TABLE IF NOT EXISTS pending_chunk_releases (
    hash        BLOB PRIMARY KEY,
    count       INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS import_state (
    ws_id       INTEGER PRIMARY KEY,
    in_progress INTEGER NOT NULL,
    epoch       INTEGER NOT NULL DEFAULT 0,
    scrubbed    INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
"#;

/// Starts a `BEGIN IMMEDIATE` write transaction so SQLite acquires `WAL_WRITE_LOCK` up front
/// and honors `busy_timeout` (30s) instead of immediately failing with `SQLITE_BUSY` on a
/// deferred `SELECT` -> `UPDATE` upgrade while a concurrent `wal_checkpoint(TRUNCATE)` briefly
/// holds the write lock.
#[inline]
pub(crate) fn begin_write_tx(conn: &mut Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
}

pub(crate) fn require_full_sync(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA synchronous = FULL;")?;
    if conn.pragma_query_value(None, "synchronous", |row| row.get::<_, i32>(0))? != 2 {
        return Err(Error::Other("durable transaction requires synchronous=FULL".into()));
    }
    Ok(())
}

/// The shared writer normally uses NORMAL. Never report a committed transaction
/// as rolled back if restoring NORMAL fails: staying at FULL is safe.
pub(crate) fn with_full_sync(
    conn: &mut Connection,
    operation: impl FnOnce(&mut Connection) -> Result<()>,
) -> Result<()> {
    require_full_sync(conn)?;
    let result = operation(conn);
    if let Err(err) = conn.execute_batch("PRAGMA synchronous = NORMAL;") {
        eprintln!("[dedupfs] failed to restore synchronous=NORMAL: {err}");
    }
    result
}

#[test]
fn full_sync_gates_writes_and_restores_normal() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    db.execute_batch("PRAGMA synchronous=NORMAL; BEGIN;")?;
    // SQLite rejects a safety-level change in a transaction.
    assert!(with_full_sync(&mut db, |_| panic!("operation must not run")).is_err());
    db.execute_batch("ROLLBACK;")?;
    let level = |db: &Connection| db.pragma_query_value(None, "synchronous", |r| r.get::<_, i32>(0));
    for fail in [true, false] {
        let result = with_full_sync(&mut db, |db| {
            assert_eq!(level(db)?, 2);
            let tx = begin_write_tx(db)?;
            if fail {
                return Err(Error::Other("abort".into()));
            }
            tx.commit()?;
            Ok(())
        });
        assert_eq!(result.is_err(), fail);
        assert_eq!(level(&db)?, 1);
    }
    Ok(())
}

pub(crate) fn init_meta(path: &Path) -> Result<()> {
    let conn = Connection::open(normalize_local_path(path))?;
    create_schema(&conn)
}

pub(crate) fn create_schema(conn: &Connection) -> Result<()> {
    register_functions(conn)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute_batch(crate::reparse::SCHEMA)?;
    conn.execute_batch(include_str!("stats.sql"))?;
    conn.pragma_update(None, "user_version", STORE_FORMAT_VERSION)?;
    conn.execute_batch("COMMIT;")?;
    Ok(())
}

pub(crate) fn verify_stats(conn: &Connection) -> Result<()> {
    let drift: bool = conn.query_row(
        "SELECT EXISTS(SELECT * FROM counted_workspaces EXCEPT SELECT * FROM workspace_stats)
             OR EXISTS(SELECT * FROM workspace_stats EXCEPT SELECT * FROM counted_workspaces)
             OR EXISTS(SELECT * FROM counted_store EXCEPT SELECT * FROM store_stats)
             OR EXISTS(SELECT * FROM store_stats EXCEPT SELECT * FROM counted_store)",
        [],
        |r| r.get(0),
    )?;
    if drift {
        return Err(Error::Corrupt(
            "statistics mismatch, run dedupfs stats --rebuild".into(),
        ));
    }
    Ok(())
}

fn check_format(conn: &Connection) -> Result<()> {
    let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != STORE_FORMAT_VERSION && version != crate::links::REVISION {
        return Err(Error::InvalidInput(format!(
            "unsupported SQLite format {version}"
        )));
    }
    Ok(())
}

/// All cooperating writers take a shared Windows handle. A resident mount
/// needs exclusive access from before recovery until its last writer closes.
pub(crate) fn writer_guard(root: &Path, resident: bool) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(if resident { 0 } else { 3 });
    }
    #[cfg(not(windows))]
    if resident {
        return Err(Error::InvalidInput("resident mounts require Windows".into()));
    }
    let guard = options.open(root.join("writers.guard")).map_err(|e| {
        Error::Other(format!("cannot acquire store writer guard ({e}), resident mode, auto GC and hard links require exclusive access"))
    })?;
    if resident {
        if let Some(mp) = crate::mount::has_active_mount_lock(root) {
            return Err(Error::Other(format!("unmount {mp} before exclusive access")));
        }
    }
    Ok(guard)
}

/// Opens and configures `meta.v2.sqlite` with fast WAL settings tuned for metadata-only workloads.
pub fn open_meta_connection(path: &Path) -> Result<Connection> {
    let guard = writer_guard(path.parent().unwrap_or(Path::new(".")), false)?;
    let conn = open_guarded_connection(path)?;
    // Raw connections can outlive DedupStore. Bind the lease to SQLite's
    // connection lifetime, just like the other connection-local functions.
    conn.create_scalar_function(
        "dedupfs_writer",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
        move |_| {
            let _keep_alive = &guard;
            Ok(true)
        },
    )?;
    Ok(conn)
}

pub(crate) fn open_guarded_connection(path: &Path) -> Result<Connection> {
    let path = normalize_local_path(path);
    let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    check_format(&conn)?;
    if let Some(root) = path.parent() {
        crate::migrate::before_write(root)?;
    }
    register_functions(&conn)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;\
         PRAGMA synchronous = NORMAL;\
         PRAGMA page_size = 4096;\
         PRAGMA cache_size = -262144;\
         PRAGMA mmap_size = 4294967296;\
         PRAGMA wal_autocheckpoint = 16384;\
         PRAGMA journal_size_limit = 67108864;\
         PRAGMA temp_store = MEMORY;\
         PRAGMA foreign_keys = OFF;",
    )?;
    // Existing v2 stores acquire the additive schema on their first writable open.
    if !conn.table_exists(None, "inode_reparse")? {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        conn.execute_batch(crate::reparse::SCHEMA)?;
        conn.execute_batch("COMMIT")?;
    }
    conn.set_prepared_statement_cache_capacity(64);
    Ok(conn)
}

/// Opens a fast read-only WAL connection for concurrent metadata queries (`read`, `get_info`,
/// `read_dir`, `open_dir`) without contending with other readers or writer locks.
pub fn open_readonly_meta_connection(path: &Path) -> Result<Connection> {
    let path = normalize_local_path(path);
    let conn = Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    check_format(&conn)?;
    register_functions(&conn)?;
    // 4 GiB OS mmap already caches hot SQLite pages in shared OS memory; keep per-conn
    // private page cache at 16 MiB so 16 RO connections use ~256 MiB max instead of 2+ GiB.
    conn.execute_batch(
        "PRAGMA query_only = ON;\
         PRAGMA cache_size = -16384;\
         PRAGMA mmap_size = 4294967296;\
         PRAGMA temp_store = MEMORY;",
    )?;
    conn.set_prepared_statement_cache_capacity(64);
    Ok(conn)
}

/// Queries the next unused `pack_id` (and optionally the latest unsealed pack).
pub fn next_pack_id(conn: &Connection) -> Result<u64> {
    let max_id: Option<i64> = conn
        .query_row("SELECT MAX(pack_id) FROM packs", [], |r| r.get(0))
        .optional()?
        .flatten();
    Ok(max_id.map_or(1, |v| (v as u64) + 1))
}

/// Looks up one chunk's pack location by BLAKE3-256 hash for READ paths.
/// Returns `Err(Error::Corrupt)` immediately if the chunk is marked `corrupt != 0` so readers
/// never attempt to serve bytes from a known-corrupt pack record.
pub fn get_chunk_loc(conn: &Connection, hash: &Hash32) -> Result<Option<ChunkLoc>> {
    let mut stmt = conn.prepare_cached(
        "SELECT pack_id, offset, raw_len, stored_len, codec, corrupt FROM chunks WHERE hash = ?1",
    )?;
    let row: Option<(i64, i64, i64, i64, i64, i64)> = stmt
        .query_row(params![hash.as_slice()], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .optional()?;
    match row {
        Some((pack_id, offset, _raw_len, _stored_len, _codec, corrupt)) if corrupt != 0 => {
            Err(Error::Corrupt(format!(
                "chunk {:02x?} is marked corrupt (pack {} at offset {})",
                &hash[..4],
                pack_id,
                offset
            )))
        }
        Some((pack_id, offset, raw_len, stored_len, codec, _)) => Ok(Some(ChunkLoc {
            pack_id: pack_id as u64,
            offset: offset as u64,
            raw_len: raw_len as u32,
            stored_len: stored_len as u32,
            codec: Codec::from_db(codec)?,
        })),
        None => Ok(None),
    }
}

/// Looks up one chunk's pack location ONLY if it is healthy (`corrupt = 0`), returning `Ok(None)`
/// for both missing and corrupt rows so deduplication/reuse paths re-write corrupt chunks cleanly.
pub fn get_healthy_chunk_loc(conn: &Connection, hash: &Hash32) -> Result<Option<ChunkLoc>> {
    let mut stmt = conn.prepare_cached(
        "SELECT pack_id, offset, raw_len, stored_len, codec FROM chunks WHERE hash = ?1 AND corrupt = 0",
    )?;
    let row: Option<(i64, i64, i64, i64, i64)> = stmt
        .query_row(params![hash.as_slice()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    match row {
        Some((pack_id, offset, raw_len, stored_len, codec)) => Ok(Some(ChunkLoc {
            pack_id: pack_id as u64,
            offset: offset as u64,
            raw_len: raw_len as u32,
            stored_len: stored_len as u32,
            codec: Codec::from_db(codec)?,
        })),
        None => Ok(None),
    }
}

/// Records deferred chunk refcount decrements durably inside the same SQLite transaction
/// as manifest updates/deletes so a crash or mid-import failure never loses refcount releases.
pub fn enqueue_pending_chunk_release(
    tx: &rusqlite::Transaction<'_>,
    hash: &Hash32,
    count: u64,
) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO pending_chunk_releases (hash, count) VALUES (?1, ?2)
         ON CONFLICT(hash) DO UPDATE SET count = count + excluded.count",
    )?;
    stmt.execute(params![hash.as_slice(), count as i64])?;
    Ok(())
}

/// Cancels up to `add_refs` against any durably queued release for `hash` inside `tx`,
/// returning the number of refs cancelled (which therefore need neither decrement nor increment).
pub fn cancel_pending_chunk_release(
    tx: &rusqlite::Transaction<'_>,
    hash: &Hash32,
    add_refs: u64,
) -> Result<u64> {
    if add_refs == 0 {
        return Ok(0);
    }
    let mut sel =
        tx.prepare_cached("SELECT count FROM pending_chunk_releases WHERE hash = ?1")?;
    let existing: Option<i64> = sel
        .query_row(params![hash.as_slice()], |r| r.get(0))
        .optional()?;
    let Some(cur) = existing else {
        return Ok(0);
    };
    let cur_u64 = cur.max(0) as u64;
    let cancel = add_refs.min(cur_u64);
    let rem = cur_u64 - cancel;
    if rem == 0 {
        let mut del = tx.prepare_cached("DELETE FROM pending_chunk_releases WHERE hash = ?1")?;
        del.execute(params![hash.as_slice()])?;
    } else {
        let mut upd = tx.prepare_cached(
            "UPDATE pending_chunk_releases SET count = ?1 WHERE hash = ?2",
        )?;
        upd.execute(params![rem as i64, hash.as_slice()])?;
    }
    Ok(cancel)
}

/// Applies and clears all durably queued `pending_chunk_releases` inside `tx`, returning the
/// list of chunk IDs whose refcount dropped to 0 and were removed from `chunks`.
pub fn replay_pending_chunk_releases(tx: &rusqlite::Transaction<'_>) -> Result<Vec<i64>> {
    let mut rows_to_apply: Vec<(Hash32, u64)> = Vec::new();
    {
        let mut stmt = tx.prepare("SELECT hash, count FROM pending_chunk_releases")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (h_bytes, count) = row?;
            if h_bytes.len() == 32 && count > 0 {
                let hash: Hash32 = h_bytes.try_into().unwrap();
                rows_to_apply.push((hash, count as u64));
            }
        }
    }
    if rows_to_apply.is_empty() {
        return Ok(Vec::new());
    }
    let mut deleted = Vec::new();
    for (hash, count) in rows_to_apply {
        if let Some(id) = decrement_chunk_refs(tx, &hash, count)? {
            deleted.push(id);
        }
    }
    tx.execute("DELETE FROM pending_chunk_releases", [])?;
    Ok(deleted)
}

/// Decrements a chunk's refcount by `dec_refs`; if refcount reaches `<= 0`, deletes the row
/// from `chunks`, updates `packs.live_bytes` / `dead_bytes` (only when `corrupt == 0`, since
/// corrupt rows already accounted their bytes as dead when flagged), and returns the deleted ID.
pub fn decrement_chunk_refs(
    tx: &rusqlite::Transaction<'_>,
    hash: &Hash32,
    dec_refs: u64,
) -> Result<Option<i64>> {
    if dec_refs == 0 {
        return Ok(None);
    }
    let mut dec_stmt = tx.prepare_cached(
        "UPDATE chunks SET refcount = refcount - ?1 WHERE hash = ?2 RETURNING refcount, pack_id, stored_len, corrupt, chunk_id",
    )?;
    let info: Option<(i64, i64, i64, i64, i64)> = dec_stmt
        .query_row(params![dec_refs as i64, hash.as_slice()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    if let Some((refcount, pack_id, stored_len, corrupt, id)) = info {
        if refcount <= 0 {
            let mut del_stmt = tx.prepare_cached("DELETE FROM chunks WHERE hash = ?1")?;
            del_stmt.execute(params![hash.as_slice()])?;
            if corrupt == 0 {
                let record_bytes = crate::pack::RECORD_HEADER_BYTES as i64 + stored_len;
                let mut pack_dead_stmt = tx.prepare_cached(
                    "UPDATE packs SET live_bytes = MAX(0, live_bytes - ?1), dead_bytes = dead_bytes + ?1 WHERE pack_id = ?2",
                )?;
                pack_dead_stmt.execute(params![record_bytes, pack_id])?;
            }
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Decrements chunk refcounts for every chunk in `manifest_blob`; chunks whose refcount hits 0
/// are removed from `chunks` and accounted as `dead_bytes` in `packs`.
/// Returns the list of chunk IDs deleted from `chunks` so callers can evict `chunk_loc_cache`.
pub fn release_manifest_chunks(
    tx: &rusqlite::Transaction<'_>,
    manifest_blob: &[u8],
) -> Result<Vec<i64>> {
    if manifest_blob.is_empty() {
        return Ok(Vec::new());
    }
    let entries = decode_manifest(manifest_blob)?;
    let mut deleted = Vec::new();
    for entry in entries {
        if let Some(id) = decrement_chunk_refs(tx, &chunk_hash(tx, entry.id)?, 1)? {
            deleted.push(id);
        }
    }
    Ok(deleted)
}

/// Persists pack header/size/sealed updates into `packs`.
pub fn upsert_pack_updates(
    tx: &rusqlite::Transaction<'_>,
    updates: &[(u64, u64, bool)],
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO packs (pack_id, size_bytes, live_bytes, dead_bytes, sealed)
         VALUES (?1, ?2, 0, 0, ?3)
         ON CONFLICT(pack_id) DO UPDATE SET
           size_bytes = excluded.size_bytes,
           sealed = MAX(packs.sealed, excluded.sealed)",
    )?;
    for &(pack_id, size_bytes, sealed) in updates {
        stmt.execute(params![pack_id as i64, size_bytes as i64, i64::from(sealed)])?;
    }
    Ok(())
}

/// Inserts a newly written chunk (`refcount = add_refs`), repairs an existing `corrupt != 0` row
/// in-place while preserving its accumulated refcount (even when `add_refs == 0` during in-place
/// `--update` repair), or increments a healthy row's refcount.
/// Returns `Error::Corrupt` if `loc` is `None` and no healthy chunk row exists.
pub fn upsert_chunk_ref(
    tx: &rusqlite::Transaction<'_>,
    hash: &Hash32,
    loc: Option<ChunkLoc>,
    add_refs: u64,
) -> Result<()> {
    if let Some(loc) = loc {
        let record_bytes = crate::pack::RECORD_HEADER_BYTES as i64 + i64::from(loc.stored_len);
        if add_refs > 0 {
            let mut ins = tx.prepare_cached(
                "INSERT OR IGNORE INTO chunks (hash, pack_id, offset, raw_len, stored_len, codec, refcount, corrupt)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            )?;
            let inserted = ins.execute(params![
                hash.as_slice(),
                loc.pack_id as i64,
                loc.offset as i64,
                i64::from(loc.raw_len),
                i64::from(loc.stored_len),
                i64::from(loc.codec as u8),
                add_refs as i64,
            ])?;
            if inserted > 0 {
                let mut add_live = tx.prepare_cached(
                    "UPDATE packs SET live_bytes = live_bytes + ?1 WHERE pack_id = ?2",
                )?;
                add_live.execute(params![record_bytes, loc.pack_id as i64])?;
                return Ok(());
            }
        }
        // Row already exists: if it was marked `corrupt != 0`, repair it in-place with the new
        // pack location and preserve its existing refcount (+ `add_refs`).
        let mut repair = tx.prepare_cached(
            "UPDATE chunks
             SET pack_id = ?1, offset = ?2, raw_len = ?3, stored_len = ?4, codec = ?5,
                 refcount = refcount + ?6, corrupt = 0
             WHERE hash = ?7 AND corrupt != 0",
        )?;
        let repaired = repair.execute(params![
            loc.pack_id as i64,
            loc.offset as i64,
            i64::from(loc.raw_len),
            i64::from(loc.stored_len),
            i64::from(loc.codec as u8),
            add_refs as i64,
            hash.as_slice(),
        ])?;
        if repaired > 0 {
            let mut add_live = tx.prepare_cached(
                "UPDATE packs SET live_bytes = live_bytes + ?1 WHERE pack_id = ?2",
            )?;
            add_live.execute(params![record_bytes, loc.pack_id as i64])?;
            return Ok(());
        }
        // Existing row is already healthy: the newly appended duplicate record becomes dead_bytes.
        let mut add_dead = tx.prepare_cached(
            "UPDATE packs SET dead_bytes = dead_bytes + ?1 WHERE pack_id = ?2",
        )?;
        add_dead.execute(params![record_bytes, loc.pack_id as i64])?;
        if add_refs == 0 {
            return Ok(());
        }
    }
    if add_refs == 0 {
        return Ok(());
    }
    let mut upd = tx.prepare_cached(
        "UPDATE chunks SET refcount = refcount + ?1 WHERE hash = ?2 AND corrupt = 0",
    )?;
    let updated = upd.execute(params![add_refs as i64, hash.as_slice()])?;
    if updated == 0 {
        return Err(Error::Corrupt(format!(
            "upsert_chunk_ref: missing or corrupt chunk row for hash {:02x?}",
            &hash[..4]
        )));
    }
    Ok(())
}

/// Creates a brand-new empty workspace with root inode 1 and returns its `ws_id`.
pub fn create_empty_workspace(tx: &rusqlite::Transaction<'_>, name: &str) -> Result<u64> {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err(Error::InvalidInput(format!("invalid workspace name {name:?}")));
    }
    let exists: Option<i64> = tx
        .query_row(
            "SELECT ws_id FROM workspaces WHERE name = ?1",
            params![name],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Err(Error::AlreadyExists(format!("workspace {name:?} already exists")));
    }
    let ts = now_ns();
    tx.execute(
        "INSERT INTO workspaces (name, root_inode, next_inode, created_ns) VALUES (?1, ?2, ?3, ?4)",
        params![name, ROOT_INODE as i64, (ROOT_INODE + 1) as i64, ts],
    )?;
    let ws_id = tx.last_insert_rowid() as u64;
    tx.execute(
        "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, dirty_since_ns, pinned_overlay)
         VALUES (?1, ?2, ?3, 0, 0, ?4, ?4, ?4, ?4, ?5, 0, 0)",
        params![ws_id as i64, ROOT_INODE as i64, i64::from(KIND_DIR), ts, i64::from(STORAGE_CHUNKS)],
    )?;
    Ok(ws_id)
}

/// Resolves workspace name to `ws_id`.
pub fn find_workspace_id(conn: &Connection, name: &str) -> Result<u64> {
    conn.query_row(
        "SELECT ws_id FROM workspaces WHERE name = ?1",
        params![name],
        |r| r.get::<_, i64>(0),
    )
    .optional()?
    .map(|v| v as u64)
    .ok_or_else(|| Error::NotFound(format!("workspace {name:?}")))
}

/// Reads an inode row by `(ws_id, inode_id)`.
pub fn load_inode(conn: &Connection, ws_id: u64, inode_id: u64) -> Result<Option<InodeRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, manifest, dirty_since_ns, pinned_overlay
         FROM inode_payloads WHERE ws_id = ?1 AND inode_id = ?2",
    )?;
    stmt.query_row(params![ws_id as i64, inode_id as i64], |r| {
        Ok(InodeRow {
            inode_id: r.get::<_, i64>(0)? as u64,
            kind: r.get::<_, i64>(1)? as u8,
            size: r.get::<_, i64>(2)? as u64,
            attributes: r.get::<_, i64>(3)? as u32,
            created_ns: r.get(4)?,
            accessed_ns: r.get(5)?,
            written_ns: r.get(6)?,
            changed_ns: r.get(7)?,
            storage_mode: r.get::<_, i64>(8)? as u8,
            manifest: r.get(9)?,
            dirty_since_ns: r.get(10)?,
            pinned_overlay: r.get::<_, i64>(11)? != 0,
        })
    })
    .optional()
    .map_err(Error::from)
}
