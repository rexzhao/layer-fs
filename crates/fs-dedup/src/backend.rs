//! `fs_winfsp::WorkspaceOps` backend over `DedupStore`.
//!
//! Performance architecture (tuned for 4M+ file Unity repositories):
//! - Concurrent read-only WAL SQLite connection pool (`RoConnPool`, 4 GiB OS mmap) so
//!   `Open`, `GetFileInfo`, `ReadDirectory`, and `Read` run in parallel across all WinFsp
//!   dispatcher threads without serializing behind a single writer mutex.
//! - Single-query `read_dir` JOIN prefetching child `NodeInfo` + chunk manifests into RAM
//!   (`DedupStore` sharded `InodeCache` + `DentryCache`), eliminating N+1 cold B-tree seeks
//!   when VS Code / Explorer / Unity lists large directories.
//! - Completely lock-free `.pack` disk I/O + Zstd/LZ4 decompression during `read()` (zero
//!   SQLite lock held across pack reads).
//! - Native-speed writes directly to NTFS sparse overlay files (`STORAGE_OVERLAY`), with
//!   automatic Copy-on-Write materialization and per-inode stripe locking shared with
//!   background cold-file deduplication.

use crate::chunker::Hash32;
use crate::error::Error;
use crate::meta::{
    begin_write_tx, decode_manifest, decrement_chunk_refs, find_workspace_id, is_hot_db_name,
    load_inode, now_ns, release_manifest_chunks, InodeRow, KIND_DIR, KIND_FILE, ROOT_INODE,
    STORAGE_CHUNKS, STORAGE_OVERLAY,
};
use crate::store::{CachedInode, DedupStore};
use fs_semantics::attributes::{report as report_attributes, validate as validate_attributes};
use fs_semantics::disposition::{decide, Action, Disposition, Exists, Failure, Outcome};
use fs_semantics::name::fold_bytes;
use fs_winfsp::ops::{
    Attributes, CopyOutcome, CopyPolicy, DirEntry, DirOutcome, Kind, NodeInfo, OpenOutcome,
    OpenTarget, OpsError, OpsResult, Path, RenameOutcome, Times, WorkspaceOps,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const MAX_RO_CONNS: usize = 16;
const DENTRY_SHARDS: usize = 16;
const MAX_DENTRY_PER_SHARD: usize = 65_536; // 1,048k total across 16 shards (fits Unity Assets/)

/// Pool of read-only WAL SQLite connections returned automatically on drop.
struct RoConnPool {
    store: Arc<DedupStore>,
    idle: Mutex<Vec<Connection>>,
}

struct RoConnGuard<'a> {
    pool: &'a RoConnPool,
    conn: Option<Connection>,
}

impl std::ops::Deref for RoConnGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().unwrap()
    }
}

impl Drop for RoConnGuard<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut idle = self.pool.idle.lock().unwrap();
            if idle.len() < MAX_RO_CONNS {
                idle.push(conn);
            }
        }
    }
}

impl RoConnPool {
    fn new(store: Arc<DedupStore>) -> Self {
        Self {
            store,
            idle: Mutex::new(Vec::with_capacity(MAX_RO_CONNS)),
        }
    }

    fn get(&self) -> OpsResult<RoConnGuard<'_>> {
        if let Some(conn) = self.idle.lock().unwrap().pop() {
            return Ok(RoConnGuard {
                pool: self,
                conn: Some(conn),
            });
        }
        let conn = self.store.open_readonly_conn().map_err(map_err)?;
        Ok(RoConnGuard {
            pool: self,
            conn: Some(conn),
        })
    }
}

/// Either an already-held SQLite connection or a lazily-acquired read-only pool connection.
/// Hot read paths (`lookup_info`, `open_entry_normalized`, `open_entry`, `read_into`) pass
/// `DbConn::lazy(&self.ro_pool)` so warm RAM cache hits never touch `RoConnPool::idle`'s mutex.
enum DbConn<'a> {
    Borrowed(&'a Connection),
    Lazy {
        pool: &'a RoConnPool,
        guard: Option<RoConnGuard<'a>>,
    },
}

impl<'a> DbConn<'a> {
    #[inline]
    fn lazy(pool: &'a RoConnPool) -> Self {
        Self::Lazy { pool, guard: None }
    }

    #[inline]
    fn get(&mut self) -> OpsResult<&Connection> {
        match self {
            Self::Borrowed(conn) => Ok(conn),
            Self::Lazy { pool, guard } => {
                if guard.is_none() {
                    *guard = Some(pool.get()?);
                }
                Ok(guard.as_ref().unwrap())
            }
        }
    }
}

type DentryVal = (u64, u8, Vec<u8>);

type CachedSortedNames = Arc<Vec<(Arc<[u16]>, u64)>>;

#[derive(Default)]
struct CachedDir {
    entries: HashMap<Box<[u8]>, DentryVal>,
    /// `true` when `read_dir` has loaded the complete directory listing into `entries`,
    /// enabling O(1) negative lookups without hitting SQLite.
    complete: bool,
    /// Monotonic generation bumped on every mutation to this directory so concurrent `read_dir`
    /// never overwrites newer mutations or sets `complete = true` from a stale snapshot.
    generation: u64,
    /// Cached sorted `(utf16_name, child_id)` list for this directory (M2 / N7 / Q6).
    /// Uses `Arc<[u16]>` per filename so cached listings share encoded names with zero per-entry
    /// heap cloning; invalidated ONLY on dentry mutations in THIS directory.
    sorted_names: Option<CachedSortedNames>,
    /// CLOCK reference bit so hot directories (`/`, `Assets/`) survive partial shard eviction.
    referenced: AtomicBool,
}

/// O(evicted) CLOCK dentry shard backed by a dense `entries` array + `index` HashMap + rotating
/// `evict_cursor` (Q4), eliminating `HashMap::iter().skip(start)` O(D) eviction pauses.
#[derive(Default)]
struct DentryShardMap {
    entries: Vec<(u64, CachedDir)>,
    index: HashMap<u64, usize>,
    total: usize,
    /// Shard-wide mutation counter bumped on every create/mkdir/remove/rename in this shard so
    /// `read_dir` detects concurrent mutations even for directories not yet in `entries`.
    mut_gen: u64,
    evict_cursor: usize,
}

impl DentryShardMap {
    #[inline]
    fn get(&self, dir_id: u64) -> Option<&CachedDir> {
        let &slot = self.index.get(&dir_id)?;
        Some(&self.entries[slot].1)
    }

    #[inline]
    fn get_mut(&mut self, dir_id: u64) -> Option<&mut CachedDir> {
        let &slot = self.index.get(&dir_id)?;
        Some(&mut self.entries[slot].1)
    }

    fn get_or_insert_with(&mut self, dir_id: u64, f: impl FnOnce() -> CachedDir) -> &mut CachedDir {
        if let Some(&slot) = self.index.get(&dir_id) {
            return &mut self.entries[slot].1;
        }
        let slot = self.entries.len();
        self.entries.push((dir_id, f()));
        self.index.insert(dir_id, slot);
        &mut self.entries[slot].1
    }

    fn insert(&mut self, dir_id: u64, dir: CachedDir) -> Option<CachedDir> {
        if let Some(&slot) = self.index.get(&dir_id) {
            return Some(std::mem::replace(&mut self.entries[slot].1, dir));
        }
        let slot = self.entries.len();
        self.entries.push((dir_id, dir));
        self.index.insert(dir_id, slot);
        None
    }

    /// O(evicted) CLOCK eviction by whole directory: scans directly from `evict_cursor` in the
    /// dense `entries` array, clearing ref bits on hot dirs and swap-removing cold dirs until
    /// ~25% of cached dentries are freed (preserving `protect_dir` and `complete` invariants).
    fn evict_quarter(&mut self, protect_dir: u64) {
        if self.entries.is_empty() {
            return;
        }
        let target = (self.total / 4).max(1);
        let mut freed = 0usize;
        let max_steps = self.entries.len().saturating_mul(2).max(1);
        let mut steps = 0usize;
        while freed < target && !self.entries.is_empty() && steps < max_steps {
            steps += 1;
            let len = self.entries.len();
            let idx = self.evict_cursor % len;
            let dir_id = self.entries[idx].0;
            if dir_id == protect_dir
                || self.entries[idx].1.referenced.swap(false, Ordering::Relaxed)
            {
                self.evict_cursor = (idx + 1) % len;
            } else {
                self.index.remove(&dir_id);
                let (_, removed) = self.entries.swap_remove(idx);
                self.total = self.total.saturating_sub(removed.entries.len());
                freed += removed.entries.len().max(1);
                if idx < self.entries.len() {
                    let moved_id = self.entries[idx].0;
                    self.index.insert(moved_id, idx);
                    self.evict_cursor = idx;
                } else {
                    self.evict_cursor = 0;
                }
            }
        }
    }

    fn remove_dir(&mut self, dir_id: u64) {
        let Some(idx) = self.index.remove(&dir_id) else {
            return;
        };
        let (_, removed) = self.entries.swap_remove(idx);
        self.total = self.total.saturating_sub(removed.entries.len());
        if idx < self.entries.len() {
            let moved_id = self.entries[idx].0;
            self.index.insert(moved_id, idx);
        }
        if self.entries.is_empty() || self.evict_cursor >= self.entries.len() {
            self.evict_cursor = 0;
        }
    }
}

type DentryShard = RwLock<DentryShardMap>;

const DIRTY_FLUSH_THRESHOLD: usize = 256;
const INODE_ALLOC_BATCH: u64 = 256;

/// Buffered per-inode metadata mutations (`write`, `set_size`, `set_times`, `set_attributes`)
/// batched in RAM and flushed together in one SQLite write transaction every 2s (or at
/// `DIRTY_FLUSH_THRESHOLD` / `flush` / `rename` / unmount).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
struct DirtyInode {
    /// Buffered `(size, dirty_since_ns)` for `STORAGE_OVERLAY` files.
    overlay_size: Option<(u64, i64)>,
    attributes: Option<u32>,
    created_ns: Option<i64>,
    accessed_ns: Option<i64>,
    written_ns: Option<i64>,
    changed_ns: Option<i64>,
}

impl DirtyInode {
    fn apply_to_cached(&self, c: &mut CachedInode) {
        if let Some((sz, dts)) = self.overlay_size {
            c.size = sz;
            c.written_ns = dts;
            c.changed_ns = dts;
            c.storage_mode = STORAGE_OVERLAY;
        }
        if let Some(a) = self.attributes {
            c.attributes = a;
        }
        if let Some(t) = self.created_ns {
            c.created_ns = t;
        }
        if let Some(t) = self.accessed_ns {
            c.accessed_ns = t;
        }
        if let Some(t) = self.written_ns {
            c.written_ns = t;
        }
        if let Some(t) = self.changed_ns {
            c.changed_ns = t;
        }
        c.dirty = true;
    }

    fn apply_to_row(&self, r: &mut InodeRow) {
        if let Some((sz, dts)) = self.overlay_size {
            r.size = sz;
            r.written_ns = dts;
            r.changed_ns = dts;
            r.storage_mode = STORAGE_OVERLAY;
        }
        if let Some(a) = self.attributes {
            r.attributes = a;
        }
        if let Some(t) = self.created_ns {
            r.created_ns = t;
        }
        if let Some(t) = self.accessed_ns {
            r.accessed_ns = t;
        }
        if let Some(t) = self.written_ns {
            r.written_ns = t;
        }
        if let Some(t) = self.changed_ns {
            r.changed_ns = t;
        }
    }
}

/// WinFsp `WorkspaceOps` backend serving one workspace of a `DedupStore`.
///
/// All metadata writes share `DedupStore`'s single SQLite write connection (`store.lock_meta()`)
/// so foreground WinFsp mutations never contend on SQLite file write locks with background
/// `dedup_workspace` or `checkpoint_wal`.
pub struct DedupWorkspaceBackend {
    store: Arc<DedupStore>,
    ws_id: u64,
    ws_name: String,
    /// Concurrent read-only WAL SQLite connection pool (used for all read/stat/list/open paths).
    ro_pool: RoConnPool,
    /// Dedicated background WAL checkpoint connection (N1): never acquires `store.lock_meta()` so
    /// periodic `wal_checkpoint(PASSIVE)` / idle `TRUNCATE` fsyncs never stall foreground writes.
    checkpoint_conn: Mutex<Option<Connection>>,
    /// Counter of periodic `checkpoint_wal()` calls for scheduling occasional idle `TRUNCATE`.
    checkpoint_ticks: AtomicU64,
    /// Coarse Unix epoch second of the most recent foreground write/mutation (updated at most once
    /// per second so concurrent writers never bounce cache lines), used by M4 to avoid running
    /// `wal_checkpoint(TRUNCATE)` while writes are active.
    last_write_secs: AtomicU64,
    /// Sharded positive & negative `(parent_id -> {folded_name -> DentryVal, complete, generation})` cache.
    dentry_cache: Vec<DentryShard>,
    /// Authoritative buffered metadata (`size`, `attributes`, timestamps) not yet persisted to SQLite.
    dirty_inodes: Mutex<HashMap<u64, DirtyInode>>,
    /// Lock-free count of entries in `dirty_inodes` so clean read paths avoid locking the mutex.
    dirty_count: AtomicUsize,
    next_inode: AtomicU64,
    /// High-water mark already persisted to `workspaces.next_inode` so `alloc_inode` batches
    /// SQLite updates to 1 per `INODE_ALLOC_BATCH` creations.
    reserved_inode_end: AtomicU64,
}

/// Runs `PRAGMA wal_checkpoint(TRUNCATE)` and returns `true` ONLY when SQLite reports
/// `busy == 0` AND every WAL frame was checkpointed (`log >= 0 && log == checkpointed`).
/// Note: `execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")` returns `Ok` even when `busy == 1`!
fn wal_checkpoint_truncate_complete(conn: &Connection) -> bool {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })
    .is_ok_and(|(busy, log, checkpointed)| busy == 0 && log >= 0 && log == checkpointed)
}

impl Drop for DedupWorkspaceBackend {
    fn drop(&mut self) {
        // M3 / N11: Flush dirty overlay sizes AND verify a complete `wal_checkpoint(TRUNCATE)`
        // (`busy == 0 && log == checkpointed`) BEFORE writing and `sync_all()`-ing `"clean"`, so a
        // blocked checkpoint or power loss can never leave a clean marker while WAL frames remain.
        if self.flush_all_dirty().is_err() {
            return;
        }
        *self.checkpoint_conn.lock().unwrap() = None;
        let checkpoint_ok = {
            let conn = self.store.lock_meta();
            // Cap checkpoint wait to 500ms so an external reader holding a WAL snapshot cannot
            // stall unmount for the full 30s SQLite `busy_timeout`; on busy, leave marker `"dirty"`.
            let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
            let ok = wal_checkpoint_truncate_complete(&conn);
            let _ = conn.busy_timeout(std::time::Duration::from_secs(30));
            ok
        };
        if !checkpoint_ok {
            return;
        }
        if self.store.overlay().sync_slab(self.ws_id).is_err() {
            return;
        }
        let marker = self.store.overlay().clean_marker_path(self.ws_id);
        if let Some(parent) = marker.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::File::create(&marker) {
            use std::io::Write as _;
            if file.write_all(b"clean").is_ok() {
                let _ = file.sync_all();
            }
        }
    }
}

/// Reconciles on-disk sparse overlay file sizes against SQLite on workspace open so that after
/// a crash/power-loss, any buffered overlay writes whose `size` hadn't reached SQLite are
/// automatically recovered instead of appearing truncated.
fn reconcile_overlay_sizes(conn: &mut Connection, store: &DedupStore, ws_id: u64) -> crate::Result<()> {
    let mut mismatched: Vec<(u64, u64)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT inode_id, size FROM inodes WHERE ws_id = ?1 AND kind = ?2 AND storage_mode = ?3",
        )?;
        let rows = stmt.query_map(
            params![ws_id as i64, i64::from(KIND_FILE), i64::from(STORAGE_OVERLAY)],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )?;
        for row in rows {
            let (inode_id, db_size) = row?;
            if let Some(disk_len) = store.overlay().file_len_if_exists(ws_id, inode_id) {
                if disk_len != db_size {
                    mismatched.push((inode_id, disk_len));
                }
            }
        }
    }
    if !mismatched.is_empty() {
        let tx = begin_write_tx(conn)?;
        {
            let mut upd = tx.prepare_cached(
                "UPDATE inodes SET size = ?1 WHERE ws_id = ?2 AND inode_id = ?3 AND storage_mode = ?4",
            )?;
            for (inode_id, disk_len) in mismatched {
                upd.execute(params![
                    disk_len as i64,
                    ws_id as i64,
                    inode_id as i64,
                    i64::from(STORAGE_OVERLAY)
                ])?;
            }
        }
        tx.commit()?;
    }
    Ok(())
}

impl DedupWorkspaceBackend {
    /// Opens `ws_name` in `store` for live WinFsp serving, reconciling any un-flushed overlay
    /// file sizes left over from a prior unclean shutdown and pre-creating the 256 overlay shards.
    pub fn open(store: Arc<DedupStore>, ws_name: &str) -> crate::Result<Self> {
        let (ws_id, start_inode) = {
            let mut conn = store.lock_meta();
            // Disable foreground WAL auto-checkpoint on the shared write connection so dispatcher
            // threads never stall on a multi-hundred-millisecond checkpoint fsync; the background
            // maintenance thread runs `checkpoint_wal()` periodically instead.
            let _ = conn.execute_batch("PRAGMA wal_autocheckpoint = 0;");
            let ws_id = find_workspace_id(&conn, ws_name)?;

            // M3: Check clean-shutdown marker content (`"clean"`), then durably overwrite it with
            // `"dirty"` + `sync_all()` instead of `remove_file()` (whose directory entry update is
            // not fsynced on Windows and could resurrect `"clean"` after a crash).
            let marker = store.overlay().clean_marker_path(ws_id);
            let was_clean = std::fs::read(&marker).is_ok_and(|b| b == b"clean");
            if let Some(parent) = marker.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(mut file) = std::fs::File::create(&marker) {
                use std::io::Write as _;
                if file.write_all(b"dirty").is_ok() {
                    let _ = file.sync_all();
                }
            }
            if !was_clean {
                reconcile_overlay_sizes(&mut conn, &store, ws_id)?;
            }

            let next_inode: i64 = conn.query_row(
                "SELECT next_inode FROM workspaces WHERE ws_id = ?1",
                params![ws_id as i64],
                |r| r.get(0),
            )?;
            let start_inode = next_inode.max((ROOT_INODE + 1) as i64) as u64;
            (ws_id, start_inode)
        };
        // Pre-create all 256 hex shard directories once so file creations avoid per-file `create_dir_all`.
        store.overlay().precreate_shards(ws_id);

        let ro_pool = RoConnPool::new(Arc::clone(&store));
        let dentry_cache = (0..DENTRY_SHARDS)
            .map(|_| RwLock::new(DentryShardMap::default()))
            .collect();
        Ok(Self {
            store,
            ws_id,
            ws_name: ws_name.to_owned(),
            ro_pool,
            checkpoint_conn: Mutex::new(None),
            checkpoint_ticks: AtomicU64::new(0),
            last_write_secs: AtomicU64::new(0),
            dentry_cache,
            dirty_inodes: Mutex::new(HashMap::new()),
            dirty_count: AtomicUsize::new(0),
            next_inode: AtomicU64::new(start_inode),
            reserved_inode_end: AtomicU64::new(start_inode),
        })
    }

    pub fn ws_id(&self) -> u64 {
        self.ws_id
    }

    pub fn ws_name(&self) -> &str {
        &self.ws_name
    }

    pub fn store(&self) -> &Arc<DedupStore> {
        &self.store
    }

    /// Allocates an inode ID, batch-reserving `INODE_ALLOC_BATCH` IDs in SQLite so normal
    /// file/dir creations only execute `UPDATE workspaces` once per 256 allocations.
    fn alloc_inode(&self, tx: &Connection) -> OpsResult<u64> {
        let id = self.next_inode.fetch_add(1, Ordering::Relaxed);
        if id >= self.reserved_inode_end.load(Ordering::Relaxed) {
            let new_end = id.saturating_add(INODE_ALLOC_BATCH);
            let mut stmt = tx
                .prepare_cached(
                    "UPDATE workspaces SET next_inode = MAX(next_inode, ?1) WHERE ws_id = ?2",
                )
                .map_err(map_sql)?;
            stmt.execute(params![new_end as i64, self.ws_id as i64])
                .map_err(map_sql)?;
            self.reserved_inode_end.store(new_end, Ordering::Relaxed);
        }
        Ok(id)
    }

    /// Diagnostic helper returning the pointer address of `dir_id`'s cached sorted UTF-16 name
    /// table (`None` when uncached), used by tests to verify per-directory invalidation (M2).
    #[doc(hidden)]
    pub fn cached_sorted_names_ptr(&self, dir_id: u64) -> Option<usize> {
        let guard = self.dentry_shard(dir_id).read().unwrap();
        guard
            .get(dir_id)
            .and_then(|d| d.sorted_names.as_ref().map(|a| Arc::as_ptr(a) as usize))
    }

    #[inline]
    fn dentry_shard(&self, parent_id: u64) -> &DentryShard {
        &self.dentry_cache[(parent_id as usize) & (DENTRY_SHARDS - 1)]
    }

    /// Inserts/updates a dentry caused by a namespace mutation (`create`, `mkdir`, `rename`)
    /// and bumps both the shard and directory generation counters so any in-flight `read_dir`
    /// cannot clobber this mutation or mark a stale snapshot `complete = true`.
    fn cache_dentry_mutation(&self, parent_id: u64, folded: Vec<u8>, val: DentryVal) {
        self.note_write_activity(now_ns());
        let mut guard = self.dentry_shard(parent_id).write().unwrap();
        if guard.total >= MAX_DENTRY_PER_SHARD {
            guard.evict_quarter(parent_id);
        }
        guard.mut_gen = guard.mut_gen.wrapping_add(1);
        let new_gen = guard.mut_gen;
        let added = {
            let dir = guard.get_or_insert_with(parent_id, CachedDir::default);
            dir.generation = new_gen;
            dir.sorted_names = None;
            dir.referenced.store(true, Ordering::Relaxed);
            dir.entries.insert(folded.into_boxed_slice(), val).is_none()
        };
        if added {
            guard.total += 1;
        }
    }

    /// Inserts a dentry discovered by a read-only SQLite lookup, ONLY if no concurrent mutation
    /// occurred in this directory/shard since the lookup started.
    fn cache_dentry_if_unchanged(
        &self,
        parent_id: u64,
        folded: Vec<u8>,
        val: DentryVal,
        start_dir_gen: Option<u64>,
        start_shard_gen: u64,
    ) {
        let mut guard = self.dentry_shard(parent_id).write().unwrap();
        let mutated = match start_dir_gen {
            Some(g) => guard.get(parent_id).map(|d| d.generation) != Some(g),
            None => guard.mut_gen != start_shard_gen,
        };
        if mutated {
            return;
        }
        if guard.total >= MAX_DENTRY_PER_SHARD {
            guard.evict_quarter(parent_id);
        }
        let gen = start_dir_gen.unwrap_or(start_shard_gen);
        let added = {
            let dir = guard.get_or_insert_with(parent_id, || CachedDir {
                entries: HashMap::new(),
                complete: false,
                generation: gen,
                sorted_names: None,
                referenced: AtomicBool::new(true),
            });
            dir.referenced.store(true, Ordering::Relaxed);
            dir.entries.insert(folded.into_boxed_slice(), val).is_none()
        };
        if added {
            guard.total += 1;
        }
    }

    fn evict_dir_cache(&self, dir_id: u64) {
        let mut guard = self.dentry_shard(dir_id).write().unwrap();
        guard.mut_gen = guard.mut_gen.wrapping_add(1);
        guard.remove_dir(dir_id);
    }

    /// Drops a cached dentry so the next lookup re-reads it from SQLite.
    ///
    /// This also drops the directory's `complete` flag: a `complete` directory answers lookups for
    /// *absent* names out of RAM, so leaving it set after a namespace mutation would hide every
    /// entry that mutation created until the whole directory was evicted. Dropping the flag costs
    /// one SQLite lookup and keeps the negative cache truthful.
    fn invalidate_dentry(&self, parent_id: u64, folded: &[u8]) {
        self.note_write_activity(now_ns());
        let mut guard = self.dentry_shard(parent_id).write().unwrap();
        guard.mut_gen = guard.mut_gen.wrapping_add(1);
        let new_gen = guard.mut_gen;
        let removed = if let Some(dir) = guard.get_mut(parent_id) {
            dir.generation = new_gen;
            dir.sorted_names = None;
            dir.complete = false;
            dir.entries.remove(folded).is_some()
        } else {
            false
        };
        if removed {
            guard.total = guard.total.saturating_sub(1);
        }
    }

    /// Looks up a child in `DentryCache` first (zero allocation, with negative-cache hit when
    /// `dir.complete == true`), falling back to SQLite via `db` only on a cache miss.
    fn lookup_child_cached(
        &self,
        db: &mut DbConn<'_>,
        parent_id: u64,
        folded: &[u8],
    ) -> OpsResult<Option<DentryVal>> {
        let (start_dir_gen, start_shard_gen) = {
            let guard = self.dentry_shard(parent_id).read().unwrap();
            if let Some(dir) = guard.get(parent_id) {
                dir.referenced.store(true, Ordering::Relaxed);
                if let Some(hit) = dir.entries.get(folded) {
                    return Ok(Some(hit.clone()));
                }
                if dir.complete {
                    return Ok(None);
                }
                (Some(dir.generation), guard.mut_gen)
            } else {
                (None, guard.mut_gen)
            }
        };
        let conn = db.get()?;
        let found = self.lookup_child_db(conn, parent_id, folded)?;
        if let Some(val) = &found {
            self.cache_dentry_if_unchanged(
                parent_id,
                folded.to_vec(),
                val.clone(),
                start_dir_gen,
                start_shard_gen,
            );
        }
        Ok(found)
    }

    fn lookup_child_db(
        &self,
        conn: &Connection,
        parent_id: u64,
        folded: &[u8],
    ) -> OpsResult<Option<DentryVal>> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT child_id, kind, display_name FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
            )
            .map_err(map_sql)?;
        stmt.query_row(params![self.ws_id as i64, parent_id as i64, folded], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64,
                r.get::<_, i64>(1)? as u8,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })
        .optional()
        .map_err(map_sql)
    }

    /// Records the coarse Unix second of the latest foreground write/mutation, avoiding atomic
    /// stores when the second has not advanced so multi-threaded writers never bounce cache lines.
    #[inline]
    fn note_write_activity(&self, ts_ns: i64) {
        let secs = (ts_ns.max(0) as u64) / 1_000_000_000;
        if self.last_write_secs.load(Ordering::Relaxed) != secs {
            self.last_write_secs.store(secs, Ordering::Relaxed);
        }
    }

    #[inline]
    fn set_dirty(&self, inode_id: u64, size: u64, ts: i64) -> usize {
        self.note_write_activity(ts);
        let mut guard = self.dirty_inodes.lock().unwrap();
        let entry = guard.entry(inode_id).or_default();
        entry.overlay_size = Some((size, ts));
        entry.written_ns = Some(ts);
        entry.changed_ns = Some(ts);
        let len = guard.len();
        self.dirty_count.store(len, Ordering::Release);
        len
    }

    #[inline]
    fn set_dirty_times(
        &self,
        inode_id: u64,
        created: Option<i64>,
        accessed: Option<i64>,
        written: Option<i64>,
        changed: Option<i64>,
    ) -> usize {
        self.note_write_activity(now_ns());
        let mut guard = self.dirty_inodes.lock().unwrap();
        let entry = guard.entry(inode_id).or_default();
        if let Some(t) = created {
            entry.created_ns = Some(t);
        }
        if let Some(t) = accessed {
            entry.accessed_ns = Some(t);
        }
        if let Some(t) = written {
            entry.written_ns = Some(t);
        }
        if let Some(t) = changed {
            entry.changed_ns = Some(t);
        }
        let len = guard.len();
        self.dirty_count.store(len, Ordering::Release);
        len
    }

    #[inline]
    fn set_dirty_attributes(&self, inode_id: u64, attributes: u32, ts: i64) -> usize {
        self.note_write_activity(ts);
        let mut guard = self.dirty_inodes.lock().unwrap();
        let entry = guard.entry(inode_id).or_default();
        entry.attributes = Some(attributes);
        entry.changed_ns = Some(ts);
        let len = guard.len();
        self.dirty_count.store(len, Ordering::Release);
        len
    }

    #[inline]
    fn clear_dirty(&self, inode_id: u64) {
        if self.dirty_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut guard = self.dirty_inodes.lock().unwrap();
        if guard.remove(&inode_id).is_some() {
            self.dirty_count.store(guard.len(), Ordering::Release);
        }
    }

    #[inline]
    fn get_dirty(&self, inode_id: u64) -> Option<DirtyInode> {
        if self.dirty_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        self.dirty_inodes.lock().unwrap().get(&inode_id).copied()
    }

    /// Returns `true` when `inode_id` has unflushed buffered metadata in memory.
    pub fn is_dirty(&self, inode_id: u64) -> bool {
        self.get_dirty(inode_id).is_some()
    }

    /// Updates a parent directory's `written_ns` and `changed_ns` inside the active SQLite write
    /// transaction so directory-entry mutations (`create`, `mkdir`, `remove`, `rename`) advance
    /// the directory's mtime/ctime atomically (required by Windows tools and Git's
    /// `core.untrackedCache`).
    fn touch_dir_tx(&self, tx: &Connection, dir_id: u64, ts: i64) -> OpsResult<()> {
        let mut stmt = tx
            .prepare_cached(
                "UPDATE inodes SET written_ns = ?1, changed_ns = ?1 WHERE ws_id = ?2 AND inode_id = ?3",
            )
            .map_err(map_sql)?;
        stmt.execute(params![ts, self.ws_id as i64, dir_id as i64])
            .map_err(map_sql)?;
        Ok(())
    }

    /// Mirrors a committed parent-directory timestamp bump into `dirty_inodes` (if the directory
    /// has pending buffered metadata) and `inode_cache` so subsequent `get_info`, `read_dir`, or
    /// `flush_all_dirty` calls never observe or overwrite the directory with a stale mtime.
    fn touch_dir_cache(&self, dir_id: u64, ts: i64) {
        if self.dirty_count.load(Ordering::Acquire) > 0 {
            let mut guard = self.dirty_inodes.lock().unwrap();
            if let Some(entry) = guard.get_mut(&dir_id) {
                entry.written_ns = Some(ts);
                entry.changed_ns = Some(ts);
            }
        }
        self.store.update_cached_inode_mtime(self.ws_id, dir_id, ts);
    }

    /// Flushes a single inode's buffered dirty metadata to SQLite if pending.
    /// Keeps the entry visible in `dirty_inodes` until AFTER SQLite commits so concurrent
    /// readers never observe stale DB values during the flush window.
    fn flush_dirty_inode(&self, inode_id: u64) -> OpsResult<()> {
        let Some(d) = self.get_dirty(inode_id) else {
            return Ok(());
        };
        let (ov_size, ov_dirty_ts) = match d.overlay_size {
            Some((sz, ts)) => (Some(sz as i64), Some(ts)),
            None => (None, None),
        };
        {
            let conn = self.store.lock_meta();
            let mut stmt = conn
                .prepare_cached(
                    "UPDATE inodes
                     SET size           = COALESCE(CASE WHEN storage_mode = ?9 THEN ?1 END, size),
                         dirty_since_ns = COALESCE(CASE WHEN storage_mode = ?9 THEN ?2 END, dirty_since_ns),
                         attributes     = COALESCE(?3, attributes),
                         created_ns     = COALESCE(?4, created_ns),
                         accessed_ns    = COALESCE(?5, accessed_ns),
                         written_ns     = COALESCE(?6, written_ns),
                         changed_ns     = COALESCE(?7, changed_ns)
                     WHERE ws_id = ?8 AND inode_id = ?10",
                )
                .map_err(map_sql)?;
            stmt.execute(params![
                ov_size,
                ov_dirty_ts,
                d.attributes.map(i64::from),
                d.created_ns,
                d.accessed_ns,
                d.written_ns,
                d.changed_ns,
                self.ws_id as i64,
                i64::from(STORAGE_OVERLAY),
                inode_id as i64,
            ])
            .map_err(map_sql)?;
        }
        let cleaned = {
            let mut guard = self.dirty_inodes.lock().unwrap();
            if guard.get(&inode_id) == Some(&d) {
                guard.remove(&inode_id);
                self.dirty_count.store(guard.len(), Ordering::Release);
                true
            } else {
                false
            }
        };
        if cleaned {
            self.store.clear_inode_dirty(
                self.ws_id,
                inode_id,
                d.overlay_size.map(|(s, _)| s),
                d.attributes,
                d.written_ns,
                d.changed_ns,
            );
        }
        Ok(())
    }

    /// Flushes all buffered dirty metadata updates in one batched SQLite transaction.
    /// Entries remain in `dirty_inodes` until AFTER commit; any inode mutated concurrently during
    /// commit retains its newer dirty entry and stays marked dirty.
    fn flush_all_dirty(&self) -> OpsResult<()> {
        if self.dirty_count.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let snapshot: Vec<(u64, DirtyInode)> = {
            let guard = self.dirty_inodes.lock().unwrap();
            if guard.is_empty() {
                return Ok(());
            }
            guard.iter().map(|(&id, &v)| (id, v)).collect()
        };
        {
            let mut conn = self.store.lock_meta();
            let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
            {
                let mut stmt = tx
                    .prepare_cached(
                        "UPDATE inodes
                         SET size           = COALESCE(CASE WHEN storage_mode = ?9 THEN ?1 END, size),
                             dirty_since_ns = COALESCE(CASE WHEN storage_mode = ?9 THEN ?2 END, dirty_since_ns),
                             attributes     = COALESCE(?3, attributes),
                             created_ns     = COALESCE(?4, created_ns),
                             accessed_ns    = COALESCE(?5, accessed_ns),
                             written_ns     = COALESCE(?6, written_ns),
                             changed_ns     = COALESCE(?7, changed_ns)
                         WHERE ws_id = ?8 AND inode_id = ?10",
                    )
                    .map_err(map_sql)?;
                for &(inode_id, d) in &snapshot {
                    let (ov_size, ov_dirty_ts) = match d.overlay_size {
                        Some((sz, ts)) => (Some(sz as i64), Some(ts)),
                        None => (None, None),
                    };
                    stmt.execute(params![
                        ov_size,
                        ov_dirty_ts,
                        d.attributes.map(i64::from),
                        d.created_ns,
                        d.accessed_ns,
                        d.written_ns,
                        d.changed_ns,
                        self.ws_id as i64,
                        i64::from(STORAGE_OVERLAY),
                        inode_id as i64,
                    ])
                    .map_err(map_sql)?;
                }
            }
            tx.commit().map_err(map_sql)?;
        }
        let mut cleaned = Vec::new();
        {
            let mut guard = self.dirty_inodes.lock().unwrap();
            for &(inode_id, d) in &snapshot {
                if guard.get(&inode_id) == Some(&d) {
                    guard.remove(&inode_id);
                    cleaned.push((inode_id, d));
                }
            }
            self.dirty_count.store(guard.len(), Ordering::Release);
        }
        for (inode_id, d) in cleaned {
            self.store.clear_inode_dirty(
                self.ws_id,
                inode_id,
                d.overlay_size.map(|(s, _)| s),
                d.attributes,
                d.written_ns,
                d.changed_ns,
            );
        }
        Ok(())
    }

    fn dirty_snapshot(&self) -> Option<HashMap<u64, DirtyInode>> {
        if self.dirty_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let guard = self.dirty_inodes.lock().unwrap();
        if guard.is_empty() {
            None
        } else {
            Some(guard.clone())
        }
    }

    /// Loads an inode via `DedupStore`'s sharded RAM cache, falling back to `db` only on miss and
    /// overlaying any authoritative buffered `dirty_inodes` state.
    fn load_inode_cached(&self, db: &mut DbConn<'_>, inode_id: u64) -> OpsResult<Option<Arc<CachedInode>>> {
        if let Some(hit) = self.store.get_cached_inode(self.ws_id, inode_id) {
            return Ok(Some(hit));
        }
        let conn = db.get()?;
        let Some(row) = load_inode(conn, self.ws_id, inode_id).map_err(map_err)? else {
            return Ok(None);
        };
        let mut cached = CachedInode::from_row(&row).map_err(map_err)?;
        if let Some(d) = self.get_dirty(inode_id) {
            d.apply_to_cached(&mut cached);
        }
        let arc = Arc::new(cached);
        self.store.put_cached_inode(self.ws_id, Arc::clone(&arc));
        Ok(Some(arc))
    }

    /// Splits a normalized WinFsp `Path` into `(parent_dir_id, leaf_display, leaf_folded)`.
    /// Returns `Ok(None)` when `path` is the root `/`.
    #[allow(clippy::type_complexity)]
    fn resolve_parent(
        &self,
        db: &mut DbConn<'_>,
        path: &Path<'_>,
    ) -> OpsResult<Option<(u64, Vec<u8>, Vec<u8>)>> {
        let display_parts = split_components(path.display())?;
        let folded_parts = split_components(path.key())?;
        if display_parts.is_empty() {
            return Ok(None);
        }
        if display_parts.len() != folded_parts.len() {
            return Err(OpsError::InvalidParameter);
        }
        let mut cur = ROOT_INODE;
        for part in folded_parts.iter().take(display_parts.len() - 1) {
            let Some((child_id, kind, _)) = self.lookup_child_cached(db, cur, part)? else {
                return Err(OpsError::NotFound);
            };
            if kind != KIND_DIR {
                return Err(OpsError::NotADirectory);
            }
            cur = child_id;
        }
        let last_disp = display_parts[display_parts.len() - 1].to_vec();
        let last_fold = folded_parts[folded_parts.len() - 1].to_vec();
        Ok(Some((cur, last_disp, last_fold)))
    }

    /// Like [`resolve_parent`], also assembling the canonical Windows backslash prefix for all
    /// ancestor directories (`""` when parent is root, or `\DirA\DirB` in exact stored case).
    #[allow(clippy::type_complexity)]
    fn resolve_parent_with_canonical(
        &self,
        db: &mut DbConn<'_>,
        path: &Path<'_>,
    ) -> OpsResult<Option<(u64, Vec<u8>, Vec<u8>, String)>> {
        let display_parts = split_components(path.display())?;
        let folded_parts = split_components(path.key())?;
        if display_parts.is_empty() {
            return Ok(None);
        }
        if display_parts.len() != folded_parts.len() {
            return Err(OpsError::InvalidParameter);
        }
        let mut cur = ROOT_INODE;
        let mut prefix = String::new();
        for part in folded_parts.iter().take(display_parts.len() - 1) {
            let Some((child_id, kind, stored_dir)) = self.lookup_child_cached(db, cur, part)?
            else {
                return Err(OpsError::NotFound);
            };
            if kind != KIND_DIR {
                return Err(OpsError::NotADirectory);
            }
            prefix.push('\\');
            prefix.push_str(&String::from_utf8_lossy(&stored_dir));
            cur = child_id;
        }
        let last_disp = display_parts[display_parts.len() - 1].to_vec();
        let last_fold = folded_parts[folded_parts.len() - 1].to_vec();
        Ok(Some((cur, last_disp, last_fold, prefix)))
    }

    /// Materializes a `STORAGE_CHUNKS` file (or its first `max_bytes` prefix on truncating `set_size`)
    /// into its local overlay file WITHOUT holding `write_conn`!
    /// Caller MUST hold `self.store.lock_inode(self.ws_id, inode.inode_id)` exclusively.
    fn materialize_overlay_unlocked(
        &self,
        inode: &InodeRow,
        max_bytes: Option<u64>,
    ) -> OpsResult<()> {
        self.store
            .overlay()
            .create_empty(self.ws_id, inode.inode_id)
            .map_err(map_err)?;
        let limit = max_bytes.unwrap_or(inode.size).min(inode.size);
        if limit > 0 && !inode.manifest.is_empty() {
            let ro_conn = self.ro_pool.get()?;
            let entries = crate::meta::decode_manifest(&inode.manifest).map_err(map_err)?;
            let mut copied = 0u64;
            for entry in entries {
                if copied >= limit {
                    break;
                }
                let loc = self
                    .store
                    .resolve_chunk_loc(&ro_conn, &entry.hash)
                    .map_err(map_err)?
                    .ok_or_else(|| OpsError::Other("missing chunk during CoW".into()))?;
                let raw = self
                    .store
                    .packs()
                    .read_chunk(&entry.hash, loc)
                    .map_err(map_err)?;
                let take = ((limit - copied) as usize).min(raw.len());
                self.store
                    .overlay()
                    .write_at_fast(self.ws_id, inode.inode_id, copied, &raw[..take])
                    .map_err(map_err)?;
                copied += take as u64;
            }
        }
        Ok(())
    }

    /// Commits the `STORAGE_CHUNKS -> STORAGE_OVERLAY` metadata flip inside a brief `lock_meta` txn.
    ///
    /// Power-loss safety (N3): durably `sync_data`s the materialized overlay file BEFORE acquiring
    /// `lock_meta()` and releasing the old chunk references in SQLite, so a crash or subsequent GC
    /// can never lose the sole copy of the file's data.
    fn commit_overlay_flip(&self, inode: &mut InodeRow, new_size: u64, ts: i64) -> OpsResult<()> {
        if new_size > 0 {
            self.store
                .overlay()
                .sync_data(self.ws_id, inode.inode_id)
                .map_err(map_err)?;
        }
        let deleted_chunks = {
            let mut conn = self.store.lock_meta();
            let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
            let deleted = release_manifest_chunks(&tx, &inode.manifest).map_err(map_err)?;
            tx.execute(
                "UPDATE inodes SET size = ?1, written_ns = ?2, changed_ns = ?2,
                                   storage_mode = ?3, manifest = X'', dirty_since_ns = ?2
                 WHERE ws_id = ?4 AND inode_id = ?5",
                params![
                    new_size as i64,
                    ts,
                    i64::from(STORAGE_OVERLAY),
                    self.ws_id as i64,
                    inode.inode_id as i64
                ],
            )
            .map_err(map_sql)?;
            tx.commit().map_err(map_sql)?;
            deleted
        };
        self.store.invalidate_chunk_locs(&deleted_chunks);
        self.note_write_activity(ts);
        inode.size = new_size;
        inode.storage_mode = STORAGE_OVERLAY;
        inode.manifest.clear();
        inode.written_ns = ts;
        inode.changed_ns = ts;
        inode.dirty_since_ns = ts;
        Ok(())
    }

    fn is_descendant(&self, conn: &Connection, ancestor_id: u64, mut node_id: u64) -> OpsResult<bool> {
        if ancestor_id == node_id {
            return Ok(true);
        }
        let mut stmt = conn
            .prepare_cached(
                "SELECT parent_id FROM dentries WHERE ws_id = ?1 AND child_id = ?2 LIMIT 1",
            )
            .map_err(map_sql)?;
        let mut depth = 0usize;
        while node_id != ROOT_INODE && depth < 1024 {
            let parent: Option<i64> = stmt
                .query_row(params![self.ws_id as i64, node_id as i64], |r| r.get(0))
                .optional()
                .map_err(map_sql)?;
            let Some(p) = parent else {
                break;
            };
            let p = p as u64;
            if p == ancestor_id {
                return Ok(true);
            }
            node_id = p;
            depth += 1;
        }
        Ok(false)
    }

    fn read_dir_inner(&self, dir_id: u64) -> OpsResult<Vec<(Vec<u8>, u8, NodeInfo)>> {
        // Fast zero-SQLite path: if `dir_id` is already marked `complete = true` in `dentry_cache`
        // AND every child hits `inode_cache`, serve the entire directory listing directly from RAM
        // without touching SQLite or acquiring any write locks!
        {
            let guard = self.dentry_shard(dir_id).read().unwrap();
            if let Some(dir) = guard.get(dir_id) {
                if dir.complete {
                    dir.referenced.store(true, Ordering::Relaxed);
                    let mut keyed = Vec::with_capacity(dir.entries.len());
                    let mut all_hit = true;
                    for (folded, (child_id, kind_u8, display_name)) in &dir.entries {
                        if let Some(cached) = self.store.get_cached_inode(self.ws_id, *child_id) {
                            keyed.push((
                                folded.as_ref(),
                                display_name.clone(),
                                *kind_u8,
                                cached_to_node_info(&cached),
                            ));
                        } else {
                            all_hit = false;
                            break;
                        }
                    }
                    if all_hit {
                        keyed.sort_unstable_by(|a, b| a.0.cmp(b.0));
                        return Ok(keyed
                            .into_iter()
                            .map(|(_, name, kind, info)| (name, kind, info))
                            .collect());
                    }
                }
            }
        }

        let conn = self.ro_pool.get()?;
        let dir_row = self
            .load_inode_cached(&mut DbConn::Borrowed(&conn), dir_id)?
            .ok_or(OpsError::NotFound)?;
        if dir_row.kind != KIND_DIR {
            return Err(OpsError::NotADirectory);
        }

        // Record directory & shard mutation generations BEFORE running SQLite SELECT so any
        // concurrent create/mkdir/remove/rename invalidates negative-cache promotion.
        let (start_dir_gen, start_shard_gen) = {
            let guard = self.dentry_shard(dir_id).read().unwrap();
            let dg = guard.get(dir_id).map(|d| d.generation);
            (dg, guard.mut_gen)
        };

        let mut stmt = conn
            .prepare_cached(
                "SELECT d.folded_name, d.display_name, d.kind, d.child_id,
                        i.size, i.attributes, i.created_ns, i.accessed_ns, i.written_ns, i.changed_ns,
                        i.storage_mode
                 FROM dentries d
                 JOIN inodes i ON i.ws_id = d.ws_id AND i.inode_id = d.child_id
                 WHERE d.ws_id = ?1 AND d.parent_id = ?2",
            )
            .map_err(map_sql)?;
        let rows = stmt
            .query_map(params![self.ws_id as i64, dir_id as i64], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, i64>(2)? as u8,
                    r.get::<_, i64>(3)? as u64,
                    r.get::<_, i64>(4)? as u64,
                    r.get::<_, i64>(5)? as u32,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, i64>(10)? as u8,
                ))
            })
            .map_err(map_sql)?;

        let mut raw_rows = Vec::new();
        for row in rows {
            raw_rows.push(row.map_err(map_sql)?);
        }

        // Take dirty overlay snapshot AFTER SQLite query finishes so it is at least as fresh as DB.
        let dirty = self.dirty_snapshot();

        let mut out = Vec::with_capacity(raw_rows.len());
        let mut new_dentries = Vec::with_capacity(raw_rows.len());
        let mut new_inodes = Vec::with_capacity(raw_rows.len());
        for (
            folded,
            name,
            kind_u8,
            child_id,
            size,
            attributes,
            created_ns,
            accessed_ns,
            written_ns,
            changed_ns,
            storage_mode,
        ) in raw_rows
        {
            let mut cached_inode = CachedInode {
                inode_id: child_id,
                kind: kind_u8,
                size,
                attributes,
                created_ns,
                accessed_ns,
                written_ns,
                changed_ns,
                storage_mode,
                entries: None,
                chunk_offsets: None,
                dirty: false,
            };
            if let Some(ref dirty_map) = dirty {
                if let Some(d) = dirty_map.get(&child_id) {
                    d.apply_to_cached(&mut cached_inode);
                }
            }

            let info = cached_to_node_info(&cached_inode);
            new_inodes.push(cached_inode);
            new_dentries.push((folded, (child_id, kind_u8, name.clone())));
            out.push((name, kind_u8, info));
        }
        // Note: `put_cached_inodes_preserve_manifest` skips any `prev.dirty == true` entries,
        // so writes racing after `dirty_snapshot()` can never be overwritten with stale sizes.
        self.store
            .put_cached_inodes_preserve_manifest(self.ws_id, new_inodes);

        // Populate directory cache and mark `complete = true` ONLY if no concurrent mutation
        // occurred in this directory/shard while our SQLite snapshot was running!
        {
            let mut guard = self.dentry_shard(dir_id).write().unwrap();
            let mutated = match start_dir_gen {
                Some(g) => guard.get(dir_id).map(|d| d.generation) != Some(g),
                None => guard.mut_gen != start_shard_gen,
            };
            if !mutated {
                if guard.total.saturating_add(new_dentries.len()) >= MAX_DENTRY_PER_SHARD {
                    guard.evict_quarter(dir_id);
                }
                let prev_len = guard.get(dir_id).map_or(0, |d| d.entries.len());
                let mut map = HashMap::with_capacity(new_dentries.len());
                for (folded, val) in new_dentries {
                    map.insert(folded.into_boxed_slice(), val);
                }
                let new_len = map.len();
                guard.insert(
                    dir_id,
                    CachedDir {
                        entries: map,
                        complete: true,
                        generation: start_dir_gen.unwrap_or(start_shard_gen),
                        sorted_names: None,
                        referenced: AtomicBool::new(true),
                    },
                );
                guard.total = guard.total.saturating_sub(prev_len) + new_len;
            }
        }
        Ok(out)
    }
    /// Shared write implementation supporting both positional writes (`Some(offset)`) and
    /// atomic append writes (`None` -> appends at authoritative EOF under `lock_inode`).
    fn write_inner(&self, file_id: u64, offset_opt: Option<u64>, bytes: &[u8]) -> OpsResult<(u64, usize)> {
        let _lock = self.store.lock_inode(self.ws_id, file_id);

        // Fast path: already-cached `STORAGE_OVERLAY` file -> ZERO `write_conn` lock,
        // ZERO SQLite query/txn, ZERO `file.metadata()` syscall!
        if let Some(hit) = self.store.get_cached_inode(self.ws_id, file_id) {
            if hit.kind == KIND_DIR {
                return Err(OpsError::IsADirectory);
            }
            if hit.storage_mode == STORAGE_OVERLAY {
                let offset = offset_opt.unwrap_or(hit.size);
                let end_pos = self
                    .store
                    .overlay()
                    .write_at_fast(self.ws_id, file_id, offset, bytes)
                    .map_err(map_err)?;
                let new_len = hit.size.max(end_pos);
                let ts = now_ns();
                self.store.put_cached_inode(
                    self.ws_id,
                    Arc::new(CachedInode {
                        inode_id: file_id,
                        kind: KIND_FILE,
                        size: new_len,
                        attributes: hit.attributes,
                        created_ns: hit.created_ns,
                        accessed_ns: hit.accessed_ns,
                        written_ns: ts,
                        changed_ns: ts,
                        storage_mode: STORAGE_OVERLAY,
                        entries: hit.entries.clone(),
                        chunk_offsets: hit.chunk_offsets.clone(),
                        dirty: true,
                    }),
                );
                let dirty_len = self.set_dirty(file_id, new_len, ts);
                if dirty_len >= DIRTY_FLUSH_THRESHOLD {
                    let _ = self.flush_all_dirty();
                }
                return Ok((offset, bytes.len()));
            }
        }

        // Slow path: cold cache or `STORAGE_CHUNKS` -> load via RO pool and materialize CoW
        // WITHOUT holding `write_conn`!
        let mut row = {
            let ro_conn = self.ro_pool.get()?;
            load_inode(&ro_conn, self.ws_id, file_id)
                .map_err(map_err)?
                .ok_or(OpsError::NotFound)?
        };
        if row.kind == KIND_DIR {
            return Err(OpsError::IsADirectory);
        }
        if let Some(d) = self.get_dirty(file_id) {
            d.apply_to_row(&mut row);
        }
        let was_chunks = row.storage_mode == STORAGE_CHUNKS;
        if was_chunks {
            self.materialize_overlay_unlocked(&row, None)?;
        }
        let offset = offset_opt.unwrap_or(row.size);
        let end_pos = self
            .store
            .overlay()
            .write_at_fast(self.ws_id, file_id, offset, bytes)
            .map_err(map_err)?;
        let new_len = row.size.max(end_pos);
        let ts = now_ns();
        if was_chunks {
            self.commit_overlay_flip(&mut row, new_len, ts)?;
            self.clear_dirty(file_id);
            self.store.put_cached_inode(
                self.ws_id,
                Arc::new(CachedInode {
                    inode_id: file_id,
                    kind: KIND_FILE,
                    size: new_len,
                    attributes: row.attributes,
                    created_ns: row.created_ns,
                    accessed_ns: row.accessed_ns,
                    written_ns: ts,
                    changed_ns: ts,
                    storage_mode: STORAGE_OVERLAY,
                    entries: Some(Arc::from(Vec::new().into_boxed_slice())),
                    chunk_offsets: Some(Arc::from(Vec::new().into_boxed_slice())),
                    dirty: false,
                }),
            );
        } else {
            self.store.put_cached_inode(
                self.ws_id,
                Arc::new(CachedInode {
                    inode_id: file_id,
                    kind: KIND_FILE,
                    size: new_len,
                    attributes: row.attributes,
                    created_ns: row.created_ns,
                    accessed_ns: row.accessed_ns,
                    written_ns: ts,
                    changed_ns: ts,
                    storage_mode: STORAGE_OVERLAY,
                    entries: Some(Arc::from(Vec::new().into_boxed_slice())),
                    chunk_offsets: Some(Arc::from(Vec::new().into_boxed_slice())),
                    dirty: true,
                }),
            );
            let dirty_len = self.set_dirty(file_id, new_len, ts);
            if dirty_len >= DIRTY_FLUSH_THRESHOLD {
                let _ = self.flush_all_dirty();
            }
        }
        Ok((offset, bytes.len()))
    }
}

fn split_components(raw: &[u8]) -> OpsResult<Vec<&[u8]>> {
    let trimmed = raw
        .strip_prefix(b"/")
        .or_else(|| raw.strip_prefix(b"\\"))
        .unwrap_or(raw);
    let trimmed = trimmed
        .strip_suffix(b"/")
        .or_else(|| trimmed.strip_suffix(b"\\"))
        .unwrap_or(trimmed);
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut parts = Vec::new();
    for seg in trimmed.split(|&b| b == b'/' || b == b'\\') {
        if seg.is_empty() || seg == b"." || seg == b".." {
            return Err(OpsError::InvalidParameter);
        }
        parts.push(seg);
    }
    Ok(parts)
}

fn cached_to_node_info(row: &CachedInode) -> NodeInfo {
    let is_dir = row.kind == KIND_DIR;
    NodeInfo {
        file_id: row.inode_id,
        kind: if is_dir { Kind::Directory } else { Kind::File },
        size: if is_dir { 0 } else { row.size },
        times: Times {
            created: row.created_ns,
            accessed: row.accessed_ns,
            written: row.written_ns,
            changed: row.changed_ns,
        },
        attributes: Attributes(report_attributes(is_dir, row.attributes)),
    }
}

fn map_failure(f: Failure) -> OpsError {
    match f {
        Failure::LeafMissing | Failure::ParentMissing => OpsError::NotFound,
        Failure::NameCollision => OpsError::NameCollision,
        Failure::NotADirectory => OpsError::NotADirectory,
        Failure::IsADirectory => OpsError::IsADirectory,
        Failure::AccessDenied => OpsError::AccessDenied,
        Failure::DirectoryNotEmpty => OpsError::NotEmpty,
        Failure::DeletePending => OpsError::DeletePending,
        Failure::SharingViolation => OpsError::SharingViolation,
        Failure::InvalidName | Failure::InvalidParameter => OpsError::InvalidParameter,
        other => OpsError::Other(format!("{other:?}")),
    }
}

fn map_sql(e: rusqlite::Error) -> OpsError {
    OpsError::Other(format!("sqlite: {e}"))
}

fn map_err(e: Error) -> OpsError {
    match e {
        Error::NotFound(_) => OpsError::NotFound,
        Error::AlreadyExists(_) => OpsError::NameCollision,
        Error::InvalidInput(_) => OpsError::InvalidParameter,
        other => OpsError::Other(other.to_string()),
    }
}

impl WorkspaceOps for DedupWorkspaceBackend {
    fn create_or_open(&self, path: &Path<'_>, disposition: Disposition) -> OpsResult<OpenOutcome> {
        // Fast concurrent read-only path for `Disposition::Open` (99% of VS Code / Unity opens!).
        if disposition == Disposition::Open {
            let mut db = DbConn::lazy(&self.ro_pool);
            let Some((parent_id, _, leaf_fold)) = self.resolve_parent(&mut db, path)? else {
                return Err(OpsError::NotADirectory);
            };
            let Some((child_id, kind, stored_name)) =
                self.lookup_child_cached(&mut db, parent_id, &leaf_fold)?
            else {
                return Err(OpsError::NotFound);
            };
            if kind == KIND_DIR {
                return Err(OpsError::NotADirectory);
            }
            let row = self
                .load_inode_cached(&mut db, child_id)?
                .ok_or(OpsError::NotFound)?;
            let info = cached_to_node_info(&row);
            return Ok(OpenOutcome {
                file_id: info.file_id,
                kind: info.kind,
                action: Action::Open,
                size: info.size,
                times: info.times,
                attributes: info.attributes,
                binding: (parent_id, stored_name),
                replaced: None,
            });
        }

        // For dispositions that may truncate an existing file, probe `child_id` via `ro_pool`
        // BEFORE acquiring `write_conn` so we ALWAYS obey the global lock order:
        // `store.lock_inode(ws_id, id)` -> `write_conn`.
        let mut pre_lock_id: Option<u64> = if matches!(
            disposition,
            Disposition::Overwrite | Disposition::Supersede | Disposition::OverwriteIf
        ) {
            let mut db = DbConn::lazy(&self.ro_pool);
            match self.resolve_parent(&mut db, path) {
                Ok(Some((parent_id, _, leaf_fold))) => self
                    .lookup_child_cached(&mut db, parent_id, &leaf_fold)?
                    .and_then(|(cid, kind, _)| (kind == KIND_FILE).then_some(cid)),
                _ => None,
            }
        } else {
            None
        };

        loop {
            let _inode_lock = pre_lock_id.map(|id| self.store.lock_inode(self.ws_id, id));
            let mut conn = self.store.lock_meta();
            let Some((parent_id, leaf_disp, leaf_fold)) =
                self.resolve_parent(&mut DbConn::Borrowed(&conn), path)?
            else {
                return match decide(disposition, Exists::Directory) {
                    Outcome::Failed(fail) => Err(map_failure(fail)),
                    Outcome::Opened(_) => Err(OpsError::NotADirectory),
                };
            };
            let existing = self.lookup_child_db(&conn, parent_id, &leaf_fold)?;
            let exists = match &existing {
                None => Exists::Absent,
                Some((_, kind, _)) if *kind == KIND_DIR => Exists::Directory,
                Some(_) => Exists::File,
            };
            let action = match decide(disposition, exists) {
                Outcome::Opened(act) => act,
                Outcome::Failed(fail) => return Err(map_failure(fail)),
            };

            match action {
                Action::CreateNew => {
                    let ts = now_ns();
                    let pinned = std::str::from_utf8(&leaf_disp)
                        .map(is_hot_db_name)
                        .unwrap_or(false);
                    let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
                    let inode_id = self.alloc_inode(&tx)?;
                    tx.execute(
                        "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, manifest, dirty_since_ns, pinned_overlay)
                         VALUES (?1, ?2, ?3, 0, 0, ?4, ?4, ?4, ?4, ?5, X'', ?4, ?6)",
                        params![
                            self.ws_id as i64,
                            inode_id as i64,
                            i64::from(KIND_FILE),
                            ts,
                            i64::from(STORAGE_OVERLAY),
                            i64::from(pinned),
                        ],
                    )
                    .map_err(map_sql)?;
                    tx.execute(
                        "INSERT INTO dentries (ws_id, parent_id, folded_name, display_name, child_id, kind)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            self.ws_id as i64,
                            parent_id as i64,
                            leaf_fold.as_slice(),
                            leaf_disp.as_slice(),
                            inode_id as i64,
                            i64::from(KIND_FILE),
                        ],
                    )
                    .map_err(map_sql)?;
                    self.touch_dir_tx(&tx, parent_id, ts)?;
                    tx.commit().map_err(map_sql)?;
                    self.touch_dir_cache(parent_id, ts);
                    self.store
                        .overlay()
                        .create_empty_new(self.ws_id, inode_id)
                        .map_err(map_err)?;

                    self.cache_dentry_mutation(
                        parent_id,
                        leaf_fold,
                        (inode_id, KIND_FILE, leaf_disp.clone()),
                    );
                    self.store.put_cached_inode(
                        self.ws_id,
                        Arc::new(CachedInode {
                            inode_id,
                            kind: KIND_FILE,
                            size: 0,
                            attributes: 0,
                            created_ns: ts,
                            accessed_ns: ts,
                            written_ns: ts,
                            changed_ns: ts,
                            storage_mode: STORAGE_OVERLAY,
                            entries: Some(Arc::from(Vec::new().into_boxed_slice())),
                            chunk_offsets: Some(Arc::from(Vec::new().into_boxed_slice())),
                            dirty: false,
                        }),
                    );

                    return Ok(OpenOutcome {
                        file_id: inode_id,
                        kind: Kind::File,
                        action: Action::CreateNew,
                        size: 0,
                        times: Times {
                            created: ts,
                            accessed: ts,
                            written: ts,
                            changed: ts,
                        },
                        attributes: Attributes(report_attributes(false, 0)),
                        binding: (parent_id, leaf_disp),
                        replaced: None,
                    });
                }
                Action::Open => {
                    let (child_id, _, stored_name) = existing.unwrap();
                    let row = self
                        .load_inode_cached(&mut DbConn::Borrowed(&conn), child_id)?
                        .ok_or(OpsError::NotFound)?;
                    let info = cached_to_node_info(&row);
                    return Ok(OpenOutcome {
                        file_id: info.file_id,
                        kind: info.kind,
                        action: Action::Open,
                        size: info.size,
                        times: info.times,
                        attributes: info.attributes,
                        binding: (parent_id, stored_name),
                        replaced: None,
                    });
                }
                Action::TruncateExisting => {
                    let (child_id, _, stored_name) = existing.unwrap();
                    // If `child_id` changed (or wasn't pre-locked), drop `write_conn` FIRST and
                    // retry so `lock_inode(child_id)` is ALWAYS acquired before `write_conn`!
                    if pre_lock_id != Some(child_id) {
                        drop(conn);
                        drop(_inode_lock);
                        pre_lock_id = Some(child_id);
                        continue;
                    }
                    let row = load_inode(&conn, self.ws_id, child_id)
                        .map_err(map_err)?
                        .ok_or(OpsError::NotFound)?;
                    let ts = now_ns();
                    let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
                    let deleted_chunks = if row.storage_mode == STORAGE_CHUNKS && !row.manifest.is_empty() {
                        release_manifest_chunks(&tx, &row.manifest).map_err(map_err)?
                    } else {
                        Vec::new()
                    };
                    let new_attrs = if disposition == Disposition::Supersede {
                        0u32
                    } else {
                        row.attributes
                    };
                    tx.execute(
                        "UPDATE inodes SET size = 0, attributes = ?1, written_ns = ?2, changed_ns = ?2,
                                           storage_mode = ?3, manifest = X'', dirty_since_ns = ?2
                         WHERE ws_id = ?4 AND inode_id = ?5",
                        params![
                            i64::from(new_attrs),
                            ts,
                            i64::from(STORAGE_OVERLAY),
                            self.ws_id as i64,
                            child_id as i64,
                        ],
                    )
                    .map_err(map_sql)?;
                    tx.commit().map_err(map_sql)?;
                    self.store.invalidate_chunk_locs(&deleted_chunks);
                    self.store
                        .overlay()
                        .create_empty(self.ws_id, child_id)
                        .map_err(map_err)?;
                    self.clear_dirty(child_id);
                    self.note_write_activity(ts);
                    self.store.put_cached_inode(
                        self.ws_id,
                        Arc::new(CachedInode {
                            inode_id: child_id,
                            kind: KIND_FILE,
                            size: 0,
                            attributes: new_attrs,
                            created_ns: row.created_ns,
                            accessed_ns: row.accessed_ns,
                            written_ns: ts,
                            changed_ns: ts,
                            storage_mode: STORAGE_OVERLAY,
                            entries: Some(Arc::from(Vec::new().into_boxed_slice())),
                            chunk_offsets: Some(Arc::from(Vec::new().into_boxed_slice())),
                            dirty: false,
                        }),
                    );

                    return Ok(OpenOutcome {
                        file_id: child_id,
                        kind: Kind::File,
                        action: Action::TruncateExisting,
                        size: 0,
                        times: Times {
                            created: row.created_ns,
                            accessed: row.accessed_ns,
                            written: ts,
                            changed: ts,
                        },
                        attributes: Attributes(report_attributes(false, new_attrs)),
                        binding: (parent_id, stored_name),
                        replaced: None,
                    });
                }
            }
        }
    }

    fn mkdir(&self, path: &Path<'_>) -> OpsResult<u64> {
        Ok(self.mkdir_outcome(path, false)?.file_id)
    }

    fn open_dir(&self, path: &Path<'_>) -> OpsResult<u64> {
        let mut db = DbConn::lazy(&self.ro_pool);
        let Some((parent_id, _, leaf_fold)) = self.resolve_parent(&mut db, path)? else {
            return Ok(ROOT_INODE);
        };
        let Some((child_id, kind, _)) = self.lookup_child_cached(&mut db, parent_id, &leaf_fold)? else {
            return Err(OpsError::NotFound);
        };
        if kind != KIND_DIR {
            return Err(OpsError::NotADirectory);
        }
        Ok(child_id)
    }

    fn dir_binding(&self, path: &Path<'_>) -> Option<DirOutcome> {
        let mut db = DbConn::lazy(&self.ro_pool);
        let (parent_id, _, leaf_fold) = self.resolve_parent(&mut db, path).ok()??;
        let (child_id, kind, stored_name) =
            self.lookup_child_cached(&mut db, parent_id, &leaf_fold).ok()??;
        if kind != KIND_DIR {
            return None;
        }
        Some(DirOutcome {
            id: child_id,
            binding: (parent_id, stored_name),
        })
    }

    fn read(&self, file_id: u64, offset: u64, len: usize) -> OpsResult<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut out = vec![0u8; len];
        let _ = self.read_into(file_id, offset, &mut out)?;
        // WorkspaceOps::read contract: short reads at EOF are zero-padded to `len`.
        Ok(out)
    }

    fn read_into(&self, file_id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        if dst.is_empty() {
            return Ok(0);
        }

        // Phase 1: Resolve inode metadata and (if chunk-backed) overlapping chunk locations
        // using the concurrent RO SQLite pool + RAM caches + O(log N) binary search.
        // Release ALL DB & inode locks BEFORE any `.pack` disk read or Zstd/LZ4 decompression!
        let plan = {
            let _lock = self.store.lock_inode_read(self.ws_id, file_id);
            let mut ro_conn: Option<RoConnGuard<'_>> = None;
            let cached = match self.store.get_cached_inode(self.ws_id, file_id) {
                Some(hit) if hit.storage_mode == STORAGE_OVERLAY || hit.entries.is_some() => hit,
                _ => {
                    // Load full row including `manifest` BLOB lazily on first actual file read.
                    let conn = ro_conn.insert(self.ro_pool.get()?);
                    let Some(row) = load_inode(conn, self.ws_id, file_id).map_err(map_err)? else {
                        return Err(OpsError::NotFound);
                    };
                    let mut full_val = CachedInode::from_row(&row).map_err(map_err)?;
                    if let Some(d) = self.get_dirty(file_id) {
                        d.apply_to_cached(&mut full_val);
                    }
                    let full = Arc::new(full_val);
                    self.store.put_cached_inode(self.ws_id, Arc::clone(&full));
                    full
                }
            };
            if cached.kind == KIND_DIR {
                return Err(OpsError::IsADirectory);
            }
            if offset >= cached.size {
                return Ok(0);
            }
            if cached.storage_mode == STORAGE_OVERLAY {
                // Local sparse overlay read directly into caller's `dst` buffer (zero-copy!).
                return self
                    .store
                    .overlay()
                    .read_into_known_len(self.ws_id, file_id, Some(cached.size), offset, dst)
                    .map_err(map_err);
            }

            let to_read = (cached.size - offset).min(dst.len() as u64) as usize;
            let end = offset + to_read as u64;
            let entries = cached.entries.as_deref().unwrap_or(&[]);
            let offsets = cached.chunk_offsets.as_deref().unwrap_or(&[]);

            // O(log N) binary search for the first chunk containing `offset`.
            let start_idx = if offsets.len() == entries.len() && !offsets.is_empty() {
                offsets.partition_point(|&start| start <= offset).saturating_sub(1)
            } else {
                0
            };
            let mut cursor = offsets.get(start_idx).copied().unwrap_or(0);
            let mut spans = Vec::new();

            for entry in &entries[start_idx..] {
                let chunk_len = u64::from(entry.raw_len);
                let chunk_end = cursor + chunk_len;
                if chunk_end <= offset {
                    cursor = chunk_end;
                    continue;
                }
                if cursor >= end {
                    break;
                }
                let loc = match self.store.get_cached_chunk_loc(&entry.hash) {
                    Some(hit) => hit,
                    None => {
                        let conn_ref = match &ro_conn {
                            Some(c) => c,
                            None => ro_conn.insert(self.ro_pool.get()?),
                        };
                        self.store
                            .resolve_chunk_loc(conn_ref, &entry.hash)
                            .map_err(map_err)?
                            .ok_or_else(|| {
                                OpsError::Other(format!(
                                    "missing chunk in index for inode {file_id}"
                                ))
                            })?
                    }
                };
                let slice_start = offset.saturating_sub(cursor) as usize;
                let slice_end = (end.min(chunk_end) - cursor) as usize;
                spans.push((entry.hash, loc, slice_start, slice_end));
                cursor = chunk_end;
            }
            (to_read, spans)
        };

        // Phase 2: Lock-free parallel pack reads + decompression directly into `dst`!
        let (to_read, spans) = plan;
        let mut written = 0usize;
        for (hash, loc, slice_start, slice_end) in spans {
            let Some(chunk_len) = slice_end.checked_sub(slice_start) else {
                return Err(OpsError::InvalidRecord(format!(
                    "invalid chunk slice [{slice_start}..{slice_end}] for inode {file_id}"
                )));
            };
            let Some(end_pos) = written.checked_add(chunk_len) else {
                return Err(OpsError::InvalidRecord(format!(
                    "read buffer overflow for inode {file_id}"
                )));
            };
            let Some(out_slice) = dst.get_mut(written..end_pos) else {
                return Err(OpsError::InvalidRecord(format!(
                    "read span [{written}..{end_pos}] exceeds dst len {} for inode {file_id}",
                    dst.len()
                )));
            };
            self.store
                .packs()
                .read_chunk_into(&hash, loc, slice_start, out_slice)
                .map_err(map_err)?;
            written = end_pos;
        }
        debug_assert!(written <= to_read);
        Ok(written)
    }

    fn write(&self, file_id: u64, offset: u64, bytes: &[u8]) -> OpsResult<usize> {
        let (_, written) = self.write_inner(file_id, Some(offset), bytes)?;
        Ok(written)
    }

    fn write_append(&self, file_id: u64, bytes: &[u8]) -> OpsResult<(u64, usize)> {
        self.write_inner(file_id, None, bytes)
    }

    fn set_size(&self, file_id: u64, len: u64) -> OpsResult<()> {
        let _lock = self.store.lock_inode(self.ws_id, file_id);

        // Fast path: already-cached `STORAGE_OVERLAY` file -> resize local sparse overlay and
        // buffer `(size, ts)` in `dirty_inodes` with ZERO SQLite queries or write transactions
        // (avoids 2x SQLite round-trips on every SQLite `TRUNCATE` journal reset like SVN `wc.db-journal`).
        if let Some(hit) = self.store.get_cached_inode(self.ws_id, file_id) {
            if hit.kind == KIND_DIR {
                return Err(OpsError::IsADirectory);
            }
            if hit.storage_mode == STORAGE_OVERLAY {
                self.store
                    .overlay()
                    .set_len(self.ws_id, file_id, len)
                    .map_err(map_err)?;
                let ts = now_ns();
                self.store.put_cached_inode(
                    self.ws_id,
                    Arc::new(CachedInode {
                        inode_id: file_id,
                        kind: KIND_FILE,
                        size: len,
                        attributes: hit.attributes,
                        created_ns: hit.created_ns,
                        accessed_ns: hit.accessed_ns,
                        written_ns: ts,
                        changed_ns: ts,
                        storage_mode: STORAGE_OVERLAY,
                        entries: hit.entries.clone(),
                        chunk_offsets: hit.chunk_offsets.clone(),
                        dirty: true,
                    }),
                );
                let dirty_len = self.set_dirty(file_id, len, ts);
                if dirty_len >= DIRTY_FLUSH_THRESHOLD {
                    let _ = self.flush_all_dirty();
                }
                return Ok(());
            }
        }

        // Slow path: cold cache or `STORAGE_CHUNKS` -> load via RO pool so CoW materialization
        // runs WITHOUT holding `write_conn`.
        let mut row = {
            let ro_conn = self.ro_pool.get()?;
            load_inode(&ro_conn, self.ws_id, file_id)
                .map_err(map_err)?
                .ok_or(OpsError::NotFound)?
        };
        if row.kind == KIND_DIR {
            return Err(OpsError::IsADirectory);
        }
        if let Some(d) = self.get_dirty(file_id) {
            d.apply_to_row(&mut row);
        }
        let ts = now_ns();
        if row.storage_mode == STORAGE_CHUNKS {
            if len == 0 {
                self.store
                    .overlay()
                    .create_empty(self.ws_id, file_id)
                    .map_err(map_err)?;
                self.commit_overlay_flip(&mut row, 0, ts)?;
            } else {
                // Prefix-only CoW when truncating a chunk-backed file!
                self.materialize_overlay_unlocked(&row, Some(len))?;
                if len > row.size {
                    self.store
                        .overlay()
                        .set_len(self.ws_id, file_id, len)
                        .map_err(map_err)?;
                }
                self.commit_overlay_flip(&mut row, len, ts)?;
            }
            self.store.put_cached_inode(
                self.ws_id,
                Arc::new(CachedInode {
                    inode_id: file_id,
                    kind: KIND_FILE,
                    size: len,
                    attributes: row.attributes,
                    created_ns: row.created_ns,
                    accessed_ns: row.accessed_ns,
                    written_ns: ts,
                    changed_ns: ts,
                    storage_mode: STORAGE_OVERLAY,
                    entries: Some(Arc::from(Vec::new().into_boxed_slice())),
                    chunk_offsets: Some(Arc::from(Vec::new().into_boxed_slice())),
                    dirty: false,
                }),
            );
            self.clear_dirty(file_id);
            self.note_write_activity(ts);
        } else {
            self.store
                .overlay()
                .set_len(self.ws_id, file_id, len)
                .map_err(map_err)?;
            self.store.put_cached_inode(
                self.ws_id,
                Arc::new(CachedInode {
                    inode_id: file_id,
                    kind: KIND_FILE,
                    size: len,
                    attributes: row.attributes,
                    created_ns: row.created_ns,
                    accessed_ns: row.accessed_ns,
                    written_ns: ts,
                    changed_ns: ts,
                    storage_mode: STORAGE_OVERLAY,
                    entries: Some(Arc::from(Vec::new().into_boxed_slice())),
                    chunk_offsets: Some(Arc::from(Vec::new().into_boxed_slice())),
                    dirty: true,
                }),
            );
            let dirty_len = self.set_dirty(file_id, len, ts);
            if dirty_len >= DIRTY_FLUSH_THRESHOLD {
                let _ = self.flush_all_dirty();
            }
        }
        Ok(())
    }

    fn read_dir(&self, dir_id: u64) -> OpsResult<Vec<DirEntry>> {
        let items = self.read_dir_inner(dir_id)?;
        Ok(items
            .into_iter()
            .map(|(name, kind_u8, info)| DirEntry {
                name,
                kind: if kind_u8 == KIND_DIR {
                    Kind::Directory
                } else {
                    Kind::File
                },
                file_id: info.file_id,
            })
            .collect())
    }

    fn read_dir_with_info(&self, dir_id: u64) -> OpsResult<Vec<(Vec<u8>, NodeInfo)>> {
        let items = self.read_dir_inner(dir_id)?;
        Ok(items
            .into_iter()
            .map(|(name, _, info)| (name, info))
            .collect())
    }

    fn is_dir_empty(&self, dir_id: u64) -> OpsResult<bool> {
        {
            let guard = self.dentry_shard(dir_id).read().unwrap();
            if let Some(dir) = guard.get(dir_id) {
                if !dir.entries.is_empty() {
                    return Ok(false);
                }
                if dir.complete {
                    return Ok(true);
                }
            }
        }
        let conn = self.ro_pool.get()?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT 1 FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 LIMIT 1",
            )
            .map_err(map_sql)?;
        let has_child: Option<i64> = stmt
            .query_row(params![self.ws_id as i64, dir_id as i64], |r| r.get(0))
            .optional()
            .map_err(map_sql)?;
        Ok(has_child.is_none())
    }

    fn get_info(&self, file_id: u64) -> OpsResult<NodeInfo> {
        let mut db = DbConn::lazy(&self.ro_pool);
        let row = self
            .load_inode_cached(&mut db, file_id)?
            .ok_or(OpsError::NotFound)?;
        Ok(cached_to_node_info(&row))
    }

    fn set_times(
        &self,
        file_id: u64,
        accessed: Option<i64>,
        written: Option<i64>,
        changed: Option<i64>,
        created: Option<i64>,
    ) -> OpsResult<()> {
        let _lock = self.store.lock_inode(self.ws_id, file_id);
        let mut db = DbConn::lazy(&self.ro_pool);
        let prev = self
            .load_inode_cached(&mut db, file_id)?
            .ok_or(OpsError::NotFound)?;
        if created.is_none_or(|t| t == prev.created_ns)
            && accessed.is_none_or(|t| t == prev.accessed_ns)
            && written.is_none_or(|t| t == prev.written_ns)
            && changed.is_none_or(|t| t == prev.changed_ns)
        {
            return Ok(());
        }
        // Buffer timestamp updates in RAM (`dirty_inodes`) with ZERO synchronous SQLite write txns
        // so tools like `Robocopy`/`svn` calling `SetBasicInfo` on every file coalesce into a
        // single batched commit alongside `write()`/`set_size()`/`set_attributes()`.
        self.store.put_cached_inode(
            self.ws_id,
            Arc::new(CachedInode {
                inode_id: prev.inode_id,
                kind: prev.kind,
                size: prev.size,
                attributes: prev.attributes,
                created_ns: created.unwrap_or(prev.created_ns),
                accessed_ns: accessed.unwrap_or(prev.accessed_ns),
                written_ns: written.unwrap_or(prev.written_ns),
                changed_ns: changed.unwrap_or(prev.changed_ns),
                storage_mode: prev.storage_mode,
                entries: prev.entries.clone(),
                chunk_offsets: prev.chunk_offsets.clone(),
                dirty: true,
            }),
        );
        let dirty_len = self.set_dirty_times(file_id, created, accessed, written, changed);
        if dirty_len >= DIRTY_FLUSH_THRESHOLD {
            let _ = self.flush_all_dirty();
        }
        Ok(())
    }

    fn set_attributes(&self, file_id: u64, attributes: Attributes) -> OpsResult<()> {
        validate_attributes(attributes.0).map_err(|_| OpsError::InvalidParameter)?;
        let _lock = self.store.lock_inode(self.ws_id, file_id);
        let mut db = DbConn::lazy(&self.ro_pool);
        let prev = self
            .load_inode_cached(&mut db, file_id)?
            .ok_or(OpsError::NotFound)?;
        if prev.attributes == attributes.0 {
            return Ok(());
        }
        let ts = now_ns();
        self.store.put_cached_inode(
            self.ws_id,
            Arc::new(CachedInode {
                inode_id: prev.inode_id,
                kind: prev.kind,
                size: prev.size,
                attributes: attributes.0,
                created_ns: prev.created_ns,
                accessed_ns: prev.accessed_ns,
                written_ns: prev.written_ns,
                changed_ns: ts,
                storage_mode: prev.storage_mode,
                entries: prev.entries.clone(),
                chunk_offsets: prev.chunk_offsets.clone(),
                dirty: true,
            }),
        );
        let dirty_len = self.set_dirty_attributes(file_id, attributes.0, ts);
        if dirty_len >= DIRTY_FLUSH_THRESHOLD {
            let _ = self.flush_all_dirty();
        }
        Ok(())
    }

    fn rename(&self, from: &Path<'_>, to: &Path<'_>, replace: bool) -> OpsResult<RenameOutcome> {
        let mut conn = self.store.lock_meta();
        let Some((src_parent, _, src_fold)) =
            self.resolve_parent(&mut DbConn::Borrowed(&conn), from)?
        else {
            return Err(OpsError::InvalidParameter);
        };
        let Some((dst_parent, dst_disp, dst_fold)) =
            self.resolve_parent(&mut DbConn::Borrowed(&conn), to)?
        else {
            return Err(OpsError::InvalidParameter);
        };
        let Some((src_id, src_kind, src_disp)) =
            self.lookup_child_db(&conn, src_parent, &src_fold)?
        else {
            return Err(OpsError::NotFound);
        };

        // Case-only or identical rename within the same parent.
        if src_parent == dst_parent && src_fold == dst_fold {
            if src_disp != dst_disp {
                let ts = now_ns();
                let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
                tx.execute(
                    "UPDATE dentries SET display_name = ?1 WHERE ws_id = ?2 AND parent_id = ?3 AND folded_name = ?4",
                    params![
                        dst_disp.as_slice(),
                        self.ws_id as i64,
                        src_parent as i64,
                        src_fold.as_slice(),
                    ],
                )
                .map_err(map_sql)?;
                self.touch_dir_tx(&tx, src_parent, ts)?;
                tx.commit().map_err(map_sql)?;
                self.touch_dir_cache(src_parent, ts);
                self.cache_dentry_mutation(
                    src_parent,
                    src_fold,
                    (src_id, src_kind, dst_disp.clone()),
                );
            }
            return Ok(RenameOutcome {
                file_id: src_id,
                binding: (dst_parent, dst_disp),
                replaced: None,
            });
        }

        if src_kind == KIND_DIR && self.is_descendant(&conn, src_id, dst_parent)? {
            return Err(OpsError::InvalidParameter);
        }

        let dst_existing = self.lookup_child_db(&conn, dst_parent, &dst_fold)?;
        let mut replaced_id = None;
        let mut replaced_overlay_file = None;

        if let Some((dst_id, dst_kind, _)) = dst_existing {
            if dst_id == src_id {
                return Ok(RenameOutcome {
                    file_id: src_id,
                    binding: (dst_parent, dst_disp),
                    replaced: None,
                });
            }
            if !replace {
                return Err(OpsError::NameCollision);
            }
            if src_kind != dst_kind {
                return Err(OpsError::TypeMismatch);
            }
            if dst_kind == KIND_DIR {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT 1 FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 LIMIT 1",
                    )
                    .map_err(map_sql)?;
                let has_child: Option<i64> = stmt
                    .query_row(params![self.ws_id as i64, dst_id as i64], |r| r.get(0))
                    .optional()
                    .map_err(map_sql)?;
                if has_child.is_some() {
                    return Err(OpsError::NotEmpty);
                }
            }
            replaced_id = Some(dst_id);
        }

        let ts = now_ns();
        let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
        let mut deleted_chunks = Vec::new();
        if let Some(dst_id) = replaced_id {
            if let Some(old_row) = load_inode(&tx, self.ws_id, dst_id).map_err(map_err)? {
                if old_row.storage_mode == STORAGE_CHUNKS && !old_row.manifest.is_empty() {
                    deleted_chunks = release_manifest_chunks(&tx, &old_row.manifest).map_err(map_err)?;
                } else if old_row.storage_mode == STORAGE_OVERLAY {
                    replaced_overlay_file = Some(dst_id);
                }
            }
            tx.execute(
                "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
                params![self.ws_id as i64, dst_parent as i64, dst_fold.as_slice()],
            )
            .map_err(map_sql)?;
            tx.execute(
                "DELETE FROM inodes WHERE ws_id = ?1 AND inode_id = ?2",
                params![self.ws_id as i64, dst_id as i64],
            )
            .map_err(map_sql)?;
        }

        tx.execute(
            "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
            params![self.ws_id as i64, src_parent as i64, src_fold.as_slice()],
        )
        .map_err(map_sql)?;
        tx.execute(
            "INSERT INTO dentries (ws_id, parent_id, folded_name, display_name, child_id, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                self.ws_id as i64,
                dst_parent as i64,
                dst_fold.as_slice(),
                dst_disp.as_slice(),
                src_id as i64,
                i64::from(src_kind),
            ],
        )
        .map_err(map_sql)?;
        let src_dirty = self.get_dirty(src_id);
        if src_kind == KIND_FILE {
            let pinned = std::str::from_utf8(&dst_disp)
                .map(is_hot_db_name)
                .unwrap_or(false);
            if let Some(d) = src_dirty {
                let (ov_size, ov_dirty_ts) = match d.overlay_size {
                    Some((sz, ts)) => (Some(sz as i64), Some(ts)),
                    None => (None, None),
                };
                tx.execute(
                    "UPDATE inodes
                     SET changed_ns     = ?1,
                         pinned_overlay = ?2,
                         size           = COALESCE(CASE WHEN storage_mode = ?5 THEN ?6 END, size),
                         dirty_since_ns = COALESCE(CASE WHEN storage_mode = ?5 THEN ?7 END, dirty_since_ns),
                         attributes     = COALESCE(?8, attributes),
                         created_ns     = COALESCE(?9, created_ns),
                         accessed_ns    = COALESCE(?10, accessed_ns),
                         written_ns     = COALESCE(?11, written_ns)
                     WHERE ws_id = ?3 AND inode_id = ?4",
                    params![
                        ts,
                        i64::from(pinned),
                        self.ws_id as i64,
                        src_id as i64,
                        i64::from(STORAGE_OVERLAY),
                        ov_size,
                        ov_dirty_ts,
                        d.attributes.map(i64::from),
                        d.created_ns,
                        d.accessed_ns,
                        d.written_ns,
                    ],
                )
                .map_err(map_sql)?;
            } else {
                tx.execute(
                    "UPDATE inodes SET changed_ns = ?1, pinned_overlay = ?2 WHERE ws_id = ?3 AND inode_id = ?4",
                    params![ts, i64::from(pinned), self.ws_id as i64, src_id as i64],
                )
                .map_err(map_sql)?;
            }
        } else if let Some(d) = src_dirty {
            tx.execute(
                "UPDATE inodes
                 SET attributes  = COALESCE(?1, attributes),
                     created_ns  = COALESCE(?2, created_ns),
                     accessed_ns = COALESCE(?3, accessed_ns),
                     written_ns  = COALESCE(?4, written_ns),
                     changed_ns  = ?5
                 WHERE ws_id = ?6 AND inode_id = ?7",
                params![
                    d.attributes.map(i64::from),
                    d.created_ns,
                    d.accessed_ns,
                    d.written_ns,
                    ts,
                    self.ws_id as i64,
                    src_id as i64,
                ],
            )
            .map_err(map_sql)?;
        }
        self.touch_dir_tx(&tx, src_parent, ts)?;
        if dst_parent != src_parent {
            self.touch_dir_tx(&tx, dst_parent, ts)?;
        }
        tx.commit().map_err(map_sql)?;
        self.touch_dir_cache(src_parent, ts);
        if dst_parent != src_parent {
            self.touch_dir_cache(dst_parent, ts);
        }
        drop(conn);
        if let Some(d) = src_dirty {
            let mut guard = self.dirty_inodes.lock().unwrap();
            if guard.get(&src_id) == Some(&d) {
                guard.remove(&src_id);
                self.dirty_count.store(guard.len(), Ordering::Release);
            }
        }
        self.store.invalidate_chunk_locs(&deleted_chunks);

        self.invalidate_dentry(src_parent, &src_fold);
        self.cache_dentry_mutation(dst_parent, dst_fold, (src_id, src_kind, dst_disp.clone()));
        self.store.invalidate_inode(self.ws_id, src_id);
        if let Some(dst_id) = replaced_id {
            self.clear_dirty(dst_id);
            self.store.invalidate_inode(self.ws_id, dst_id);
        }
        if let Some(old_id) = replaced_overlay_file {
            let _ = self.store.overlay().remove_file(self.ws_id, old_id);
        }

        Ok(RenameOutcome {
            file_id: src_id,
            binding: (dst_parent, dst_disp),
            replaced: replaced_id,
        })
    }

    fn remove_at(&self, parent: u64, name: &[u8], expected_id: u64) -> OpsResult<()> {
        let _lock = self.store.lock_inode(self.ws_id, expected_id);
        let mut conn = self.store.lock_meta();
        let folded = fold_bytes(name);
        let Some((child_id, kind, _)) = self.lookup_child_db(&conn, parent, &folded)? else {
            let still_live = load_inode(&conn, self.ws_id, expected_id)
                .map_err(map_err)?
                .is_some();
            return if still_live {
                Err(OpsError::NotFound)
            } else {
                Ok(())
            };
        };
        if child_id != expected_id {
            return Err(OpsError::InvalidRecord(format!(
                "stale identity for remove_at: expected {expected_id}, found {child_id}"
            )));
        }
        if kind == KIND_DIR {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT 1 FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 LIMIT 1",
                )
                .map_err(map_sql)?;
            let has_child: Option<i64> = stmt
                .query_row(params![self.ws_id as i64, child_id as i64], |r| r.get(0))
                .optional()
                .map_err(map_sql)?;
            if has_child.is_some() {
                return Err(OpsError::NotEmpty);
            }
        }
        let old_row = load_inode(&conn, self.ws_id, child_id)
            .map_err(map_err)?
            .ok_or(OpsError::NotFound)?;

        let ts = now_ns();
        let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
        let deleted_chunks = if old_row.storage_mode == STORAGE_CHUNKS && !old_row.manifest.is_empty() {
            release_manifest_chunks(&tx, &old_row.manifest).map_err(map_err)?
        } else {
            Vec::new()
        };
        tx.execute(
            "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
            params![self.ws_id as i64, parent as i64, folded.as_slice()],
        )
        .map_err(map_sql)?;
        tx.execute(
            "DELETE FROM inodes WHERE ws_id = ?1 AND inode_id = ?2",
            params![self.ws_id as i64, child_id as i64],
        )
        .map_err(map_sql)?;
        self.touch_dir_tx(&tx, parent, ts)?;
        tx.commit().map_err(map_sql)?;
        self.touch_dir_cache(parent, ts);
        self.store.invalidate_chunk_locs(&deleted_chunks);

        self.invalidate_dentry(parent, &folded);
        self.clear_dirty(child_id);
        self.store.invalidate_inode(self.ws_id, child_id);
        if old_row.storage_mode == STORAGE_OVERLAY {
            let _ = self.store.overlay().remove_file(self.ws_id, child_id);
        }
        Ok(())
    }

    fn flush(&self) -> OpsResult<()> {
        self.flush_all_dirty()
    }

    fn flush_file(&self, file_id: u64) -> OpsResult<()> {
        let _lock = self.store.lock_inode(self.ws_id, file_id);
        self.flush_dirty_inode(file_id)?;
        let _ = self.store.overlay().sync_data(self.ws_id, file_id);
        Ok(())
    }

    fn is_file_dirty(&self, file_id: u64) -> bool {
        self.is_dirty(file_id)
    }

    fn on_cleanup(&self, _file_id: u64) -> OpsResult<()> {
        // Avoid triggering a synchronous SQLite write transaction on every handle close during
        // small-file storms: dirty overlay metadata is batched and flushed at `DIRTY_FLUSH_THRESHOLD`
        // (256 files), every 2s by the background maintenance thread, on explicit `FlushFileBuffers`
        // (`flush_file`), and on unmount (`Drop`). `is_file_dirty` keeps unflushed files protected
        // from background dedup in the meantime.
        if self.dirty_count.load(Ordering::Acquire) >= DIRTY_FLUSH_THRESHOLD {
            self.flush_all_dirty()?;
        }
        Ok(())
    }

    fn copy_in_place(
        &self,
        src: &Path<'_>,
        dst: &Path<'_>,
        policy: CopyPolicy,
    ) -> OpsResult<CopyOutcome> {
        // The mount's control channel reaches this through `dyn WorkspaceOps`, so the copy lands in
        // the one instance that owns the caches and the batch-reserved inode window.
        let opts = crate::copy::CopyOptions::from(policy);
        let summary = self
            .copy_bytes(src.display(), dst.display(), opts)
            .map_err(map_err)?;
        Ok(CopyOutcome::from(summary))
    }

    fn checkpoint_wal(&self) -> OpsResult<()> {
        // M4 / N1: Run WAL checkpoint on a dedicated connection OUTSIDE `store.lock_meta()`.
        // Stage 1 uses non-blocking `PASSIVE` so almost all WAL backfilling happens without
        // blocking foreground writers. Because continuous write workloads (`svn co` / Unity import)
        // can append new frames during `PASSIVE` and prevent SQLite from ever wrapping the WAL
        // back to frame 1, Stage 2 escalates to a brief bounded `TRUNCATE` (200ms timeout) once
        // the WAL reaches `WAL_TRUNCATE_THRESHOLD_FRAMES` (64 MiB): since Stage 1 already backfilled
        // almost everything, Stage 2 only copies the tiny tail and resets WAL/SHM back to 0/32 KiB.
        const WAL_TRUNCATE_THRESHOLD_FRAMES: i64 = 16_384; // 64 MiB of 4 KiB pages
        let mut slot = self.checkpoint_conn.lock().unwrap();
        if slot.is_none() {
            let conn = self.store.open_conn().map_err(map_err)?;
            let _ = conn.busy_timeout(std::time::Duration::from_millis(20));
            let _ = conn.execute_batch(
                "PRAGMA wal_autocheckpoint = 0;\
                 PRAGMA cache_size = -4096;\
                 PRAGMA journal_size_limit = 67108864;",
            );
            *slot = Some(conn);
        }
        let conn = slot.as_ref().unwrap();
        let tick = self.checkpoint_ticks.fetch_add(1, Ordering::Relaxed) + 1;
        let now_secs = (now_ns().max(0) as u64) / 1_000_000_000;
        let idle_secs = now_secs.saturating_sub(self.last_write_secs.load(Ordering::Relaxed));
        let try_idle_truncate =
            tick % 10 == 0 && self.dirty_count.load(Ordering::Relaxed) == 0 && idle_secs >= 60;
        let passive_res = if try_idle_truncate {
            if wal_checkpoint_truncate_complete(conn) {
                None
            } else {
                conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .ok()
            }
        } else {
            conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .ok()
        };
        if let Some((busy, log, checkpointed)) = passive_res {
            if log >= WAL_TRUNCATE_THRESHOLD_FRAMES {
                // Stage 2: Briefly wait for in-flight readers/writers so SQLite resets the WAL
                // back to frame 1 and truncates it, preventing unbounded SHM hash-table growth.
                let _ = conn.busy_timeout(std::time::Duration::from_millis(200));
                let truncated = wal_checkpoint_truncate_complete(conn);
                let _ = conn.busy_timeout(std::time::Duration::from_millis(20));
                if !truncated && log >= 32_768 && (tick == 1 || tick % 10 == 0) {
                    eprintln!(
                        "[dedupfs] warning: WAL checkpoint falling behind (busy={busy}, log={log} frames, checkpointed={checkpointed} frames)"
                    );
                }
            }
        }
        Ok(())
    }

    fn lookup_info(&self, path: &Path<'_>) -> OpsResult<NodeInfo> {
        let mut db = DbConn::lazy(&self.ro_pool);
        let child_id = match self.resolve_parent(&mut db, path)? {
            None => ROOT_INODE,
            Some((parent_id, _, leaf_fold)) => {
                let Some((cid, _, _)) = self.lookup_child_cached(&mut db, parent_id, &leaf_fold)?
                else {
                    return Err(OpsError::NotFound);
                };
                cid
            }
        };
        let row = self
            .load_inode_cached(&mut db, child_id)?
            .ok_or(OpsError::NotFound)?;
        Ok(cached_to_node_info(&row))
    }

    fn lookup_child_info(&self, parent_id: u64, name: &[u8]) -> OpsResult<(Vec<u8>, NodeInfo)> {
        let mut db = DbConn::lazy(&self.ro_pool);
        let folded = fold_bytes(name);
        let Some((child_id, _, stored_name)) =
            self.lookup_child_cached(&mut db, parent_id, &folded)?
        else {
            return Err(OpsError::NotFound);
        };
        let row = self
            .load_inode_cached(&mut db, child_id)?
            .ok_or(OpsError::NotFound)?;
        Ok((stored_name, cached_to_node_info(&row)))
    }

    fn open_entry(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<OpenOutcome> {
        // Fast concurrent RO path for `Open` and already-existing `OpenIf` (handles files, dirs,
        // and root in ONE path walk with ZERO write-lock or pool-lock contention on cache hits).
        if matches!(disposition, Disposition::Open | Disposition::OpenIf) {
            let mut db = DbConn::lazy(&self.ro_pool);
            let resolved = match self.resolve_parent(&mut db, path) {
                Ok(None) => Some((ROOT_INODE, KIND_DIR, ROOT_INODE, Vec::new())),
                Ok(Some((parent_id, _, leaf_fold))) => self
                    .lookup_child_cached(&mut db, parent_id, &leaf_fold)?
                    .map(|(cid, kind, stored)| (cid, kind, parent_id, stored)),
                Err(OpsError::NotFound) if disposition == Disposition::OpenIf => {
                    return Err(OpsError::NotFound);
                }
                Err(err) => return Err(err),
            };
            if let Some((child_id, kind, parent_id, stored_name)) = resolved {
                if target == OpenTarget::FileOnly && kind == KIND_DIR {
                    return Err(OpsError::IsADirectory);
                }
                if target == OpenTarget::DirOnly && kind != KIND_DIR {
                    return Err(OpsError::NotADirectory);
                }
                let row = self
                    .load_inode_cached(&mut db, child_id)?
                    .ok_or(OpsError::NotFound)?;
                let info = cached_to_node_info(&row);
                return Ok(OpenOutcome {
                    file_id: info.file_id,
                    kind: info.kind,
                    action: Action::Open,
                    size: info.size,
                    times: info.times,
                    attributes: info.attributes,
                    binding: (parent_id, stored_name),
                    replaced: None,
                });
            }
            if disposition == Disposition::Open {
                return Err(OpsError::NotFound);
            }
        }

        match target {
            OpenTarget::DirOnly => match disposition {
                Disposition::Create => self.mkdir_outcome(path, false),
                Disposition::OpenIf => self.mkdir_outcome(path, true),
                other => match self.create_or_open(path, other) {
                    Ok(out) if out.kind == Kind::Directory => Ok(out),
                    Ok(_) => Err(OpsError::NotADirectory),
                    Err(err) => Err(err),
                },
            },
            OpenTarget::FileOnly => match self.create_or_open(path, disposition) {
                Ok(out) if out.kind == Kind::Directory => Err(OpsError::IsADirectory),
                Ok(out) => Ok(out),
                // N10: `FileOnly` targeting an existing directory (including `Supersede` which
                // maps to `AccessDenied` in `decide`) must report `IsADirectory`.
                Err(OpsError::NotADirectory) => Err(OpsError::IsADirectory),
                Err(OpsError::AccessDenied)
                    if disposition == Disposition::Supersede
                        && self.open_dir(path).is_ok() =>
                {
                    Err(OpsError::IsADirectory)
                }
                Err(err) => Err(err),
            },
            OpenTarget::Any => match self.create_or_open(path, disposition) {
                Ok(out) => Ok(out),
                // N10: `Overwrite` / `OverwriteIf` / `Supersede` targeting a directory without an
                // explicit file/dir flag must report `IsADirectory` rather than `NotADirectory`.
                Err(OpsError::NotADirectory)
                    if matches!(
                        disposition,
                        Disposition::Overwrite | Disposition::OverwriteIf | Disposition::Supersede
                    ) =>
                {
                    Err(OpsError::IsADirectory)
                }
                Err(OpsError::AccessDenied)
                    if disposition == Disposition::Supersede
                        && self.open_dir(path).is_ok() =>
                {
                    Err(OpsError::IsADirectory)
                }
                Err(err) => Err(err),
            },
        }
    }

    fn open_entry_normalized(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<(OpenOutcome, Option<String>)> {
        // Single-walk concurrent RO fast path: resolves canonical stored case for every path
        // component directly from `DentryCache` with zero extra lookups and zero pool-lock traffic.
        if matches!(disposition, Disposition::Open | Disposition::OpenIf) {
            let mut db = DbConn::lazy(&self.ro_pool);
            let resolved = match self.resolve_parent_with_canonical(&mut db, path) {
                Ok(None) => Some((ROOT_INODE, KIND_DIR, ROOT_INODE, Vec::new(), "\\".to_owned())),
                Ok(Some((parent_id, _, leaf_fold, mut prefix))) => self
                    .lookup_child_cached(&mut db, parent_id, &leaf_fold)?
                    .map(|(cid, kind, stored)| {
                        prefix.push('\\');
                        prefix.push_str(&String::from_utf8_lossy(&stored));
                        (cid, kind, parent_id, stored, prefix)
                    }),
                Err(OpsError::NotFound) if disposition == Disposition::OpenIf => {
                    return Err(OpsError::NotFound);
                }
                Err(err) => return Err(err),
            };
            if let Some((child_id, kind, parent_id, stored_name, canonical)) = resolved {
                if target == OpenTarget::FileOnly && kind == KIND_DIR {
                    return Err(OpsError::IsADirectory);
                }
                if target == OpenTarget::DirOnly && kind != KIND_DIR {
                    return Err(OpsError::NotADirectory);
                }
                let row = self
                    .load_inode_cached(&mut db, child_id)?
                    .ok_or(OpsError::NotFound)?;
                let info = cached_to_node_info(&row);
                return Ok((
                    OpenOutcome {
                        file_id: info.file_id,
                        kind: info.kind,
                        action: Action::Open,
                        size: info.size,
                        times: info.times,
                        attributes: info.attributes,
                        binding: (parent_id, stored_name),
                        replaced: None,
                    },
                    Some(canonical),
                ));
            }
            if disposition == Disposition::Open {
                return Err(OpsError::NotFound);
            }
        }

        // Write / create path: run normal `open_entry`, then assemble canonical parent prefix +
        // stored leaf name from `DentryCache` (hot in memory).
        let outcome = self.open_entry(path, disposition, target)?;
        let canonical = if outcome.binding.1.is_empty() {
            "\\".to_owned()
        } else {
            let mut db = DbConn::lazy(&self.ro_pool);
            match self.resolve_parent_with_canonical(&mut db, path) {
                Ok(Some((_, _, _, mut prefix))) => {
                    prefix.push('\\');
                    prefix.push_str(&String::from_utf8_lossy(&outcome.binding.1));
                    prefix
                }
                _ => fs_winfsp::ops::default_normalized_windows_path(path, &outcome.binding.1),
            }
        };
        Ok((outcome, Some(canonical)))
    }

    fn read_dir_utf16_cached(&self, dir_id: u64) -> OpsResult<fs_winfsp::ops::DirListingUtf16> {
        static DOT_NAME: std::sync::OnceLock<Arc<[u16]>> = std::sync::OnceLock::new();
        static DOTDOT_NAME: std::sync::OnceLock<Arc<[u16]>> = std::sync::OnceLock::new();
        let dot = || {
            Arc::clone(DOT_NAME.get_or_init(|| Arc::from([u16::from(b'.')].as_slice())))
        };
        let dotdot = || {
            Arc::clone(
                DOTDOT_NAME
                    .get_or_init(|| Arc::from([u16::from(b'.'), u16::from(b'.')].as_slice())),
            )
        };

        // M2 / N7 / Q6: Per-directory cached sorted `(Arc<[u16]>, child_id)` table — zero global
        // `meta_version` contention, zero per-filename heap allocations on hit, and live `NodeInfo`
        // resolved per `child_id` directly from RAM `inode_cache`.
        let (cached_names, start_dir_gen, start_shard_gen) = {
            let guard = self.dentry_shard(dir_id).read().unwrap();
            if let Some(dir) = guard.get(dir_id) {
                dir.referenced.store(true, Ordering::Relaxed);
                let names = if dir.complete {
                    dir.sorted_names.clone()
                } else {
                    None
                };
                (names, Some(dir.generation), guard.mut_gen)
            } else {
                (None, None, guard.mut_gen)
            }
        };

        if let Some(names) = cached_names {
            let mut out = Vec::with_capacity(names.len() + 2);
            let mut all_hit = true;
            if dir_id != ROOT_INODE {
                let self_info = self
                    .store
                    .get_cached_inode(self.ws_id, dir_id)
                    .map(|c| cached_to_node_info(&c))
                    .or_else(|| self.get_info(dir_id).ok());
                if let Some(info) = self_info {
                    out.push((dot(), info.clone()));
                    out.push((dotdot(), info));
                }
            }
            for (u16_name, child_id) in names.iter() {
                if let Some(cached) = self.store.get_cached_inode(self.ws_id, *child_id) {
                    out.push((Arc::clone(u16_name), cached_to_node_info(&cached)));
                } else {
                    all_hit = false;
                    break;
                }
            }
            if all_hit {
                return Ok(Arc::new(out));
            }
        }

        let items = self.read_dir_inner(dir_id)?;
        let mut children: Vec<(Arc<[u16]>, NodeInfo)> = items
            .into_iter()
            .map(|(name, _, info)| {
                let wide: Vec<u16> = String::from_utf8_lossy(&name).encode_utf16().collect();
                (Arc::<[u16]>::from(wide), info)
            })
            .collect();
        children.sort_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));

        let names_arc: CachedSortedNames = Arc::new(
            children
                .iter()
                .map(|(u16_name, info)| (Arc::clone(u16_name), info.file_id))
                .collect(),
        );

        // Publish per-directory `sorted_names` only if no dentry mutation raced in `dir_id`.
        {
            let mut guard = self.dentry_shard(dir_id).write().unwrap();
            if let Some(dir) = guard.get_mut(dir_id) {
                let unchanged = match start_dir_gen {
                    Some(g) => dir.generation == g,
                    None => dir.generation == start_shard_gen,
                };
                if dir.complete && unchanged {
                    dir.sorted_names = Some(names_arc);
                }
            }
        }

        let entries = if dir_id != ROOT_INODE {
            if let Ok(self_info) = self.get_info(dir_id) {
                let mut out = Vec::with_capacity(children.len() + 2);
                out.push((dot(), self_info.clone()));
                out.push((dotdot(), self_info));
                out.extend(children);
                out
            } else {
                children
            }
        } else {
            children
        };
        Ok(Arc::new(entries))
    }

    fn try_fill_dir_first_page(
        &self,
        dir_id: u64,
        out: &mut fs_winfsp::dir_buffer::DirBuffer<'_>,
    ) -> OpsResult<Option<bool>> {
        const DOT: [u16; 1] = [b'.' as u16];
        const DOTDOT: [u16; 2] = [b'.' as u16, b'.' as u16];

        let cached_names = {
            let guard = self.dentry_shard(dir_id).read().unwrap();
            guard.get(dir_id).and_then(|dir| {
                dir.referenced.store(true, Ordering::Relaxed);
                dir.complete.then(|| dir.sorted_names.clone()).flatten()
            })
        };
        let Some(names) = cached_names else {
            return Ok(None);
        };

        if dir_id != ROOT_INODE {
            let Some(self_cached) = self.store.get_cached_inode(self.ws_id, dir_id) else {
                return Ok(None);
            };
            if let Ok(record) = fs_winfsp::file_info::file_info(&cached_to_node_info(&self_cached))
            {
                if !out.push(&DOT, &record) || !out.push(&DOTDOT, &record) {
                    return Ok(Some(false));
                }
            }
        }

        for (u16_name, child_id) in names.iter() {
            let Some(cached) = self.store.get_cached_inode(self.ws_id, *child_id) else {
                out.reset();
                return Ok(None);
            };
            if let Ok(record) = fs_winfsp::file_info::file_info(&cached_to_node_info(&cached)) {
                if !out.push(u16_name, &record) {
                    return Ok(Some(false));
                }
            }
        }

        let eof_written = if out.written() > 0 {
            out.push_eof()
        } else {
            true
        };
        Ok(Some(eof_written))
    }
}

impl DedupWorkspaceBackend {
    /// Single-transaction directory creation returning the full `OpenOutcome` (id, binding, and
    /// `NodeInfo`), avoiding follow-up `get_info` + `dir_binding` walks.
    fn mkdir_outcome(&self, path: &Path<'_>, allow_existing_dir: bool) -> OpsResult<OpenOutcome> {
        let mut conn = self.store.lock_meta();
        let Some((parent_id, leaf_disp, leaf_fold)) =
            self.resolve_parent(&mut DbConn::Borrowed(&conn), path)?
        else {
            if allow_existing_dir {
                let row = self
                    .load_inode_cached(&mut DbConn::Borrowed(&conn), ROOT_INODE)?
                    .ok_or(OpsError::NotFound)?;
                let info = cached_to_node_info(&row);
                return Ok(OpenOutcome {
                    file_id: info.file_id,
                    kind: info.kind,
                    action: Action::Open,
                    size: info.size,
                    times: info.times,
                    attributes: info.attributes,
                    binding: (ROOT_INODE, Vec::new()),
                    replaced: None,
                });
            }
            return Err(OpsError::NameCollision);
        };
        if let Some((child_id, kind, stored_name)) =
            self.lookup_child_db(&conn, parent_id, &leaf_fold)?
        {
            if allow_existing_dir {
                if kind != KIND_DIR {
                    return Err(OpsError::NotADirectory);
                }
                let row = self
                    .load_inode_cached(&mut DbConn::Borrowed(&conn), child_id)?
                    .ok_or(OpsError::NotFound)?;
                let info = cached_to_node_info(&row);
                return Ok(OpenOutcome {
                    file_id: info.file_id,
                    kind: info.kind,
                    action: Action::Open,
                    size: info.size,
                    times: info.times,
                    attributes: info.attributes,
                    binding: (parent_id, stored_name),
                    replaced: None,
                });
            }
            return Err(OpsError::NameCollision);
        }
        let ts = now_ns();
        let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
        let inode_id = self.alloc_inode(&tx)?;
        tx.execute(
            "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, manifest, dirty_since_ns, pinned_overlay)
             VALUES (?1, ?2, ?3, 0, 0, ?4, ?4, ?4, ?4, ?5, X'', 0, 0)",
            params![
                self.ws_id as i64,
                inode_id as i64,
                i64::from(KIND_DIR),
                ts,
                i64::from(STORAGE_CHUNKS),
            ],
        )
        .map_err(map_sql)?;
        tx.execute(
            "INSERT INTO dentries (ws_id, parent_id, folded_name, display_name, child_id, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                self.ws_id as i64,
                parent_id as i64,
                leaf_fold.as_slice(),
                leaf_disp.as_slice(),
                inode_id as i64,
                i64::from(KIND_DIR),
            ],
        )
        .map_err(map_sql)?;
        self.touch_dir_tx(&tx, parent_id, ts)?;
        tx.commit().map_err(map_sql)?;
        self.touch_dir_cache(parent_id, ts);
        self.cache_dentry_mutation(parent_id, leaf_fold, (inode_id, KIND_DIR, leaf_disp.clone()));
        self.store.put_cached_inode(
            self.ws_id,
            Arc::new(CachedInode {
                inode_id,
                kind: KIND_DIR,
                size: 0,
                attributes: 0,
                created_ns: ts,
                accessed_ns: ts,
                written_ns: ts,
                changed_ns: ts,
                storage_mode: STORAGE_CHUNKS,
                entries: Some(Arc::from(Vec::new().into_boxed_slice())),
                chunk_offsets: Some(Arc::from(Vec::new().into_boxed_slice())),
                dirty: false,
            }),
        );
        Ok(OpenOutcome {
            file_id: inode_id,
            kind: Kind::Directory,
            action: Action::CreateNew,
            size: 0,
            times: Times {
                created: ts,
                accessed: ts,
                written: ts,
                changed: ts,
            },
            attributes: Attributes(report_attributes(true, 0)),
            binding: (parent_id, leaf_disp),
            replaced: None,
        })
    }

    /// Copies a file or tree **inside this workspace** without moving payload bytes.
    ///
    /// `src` / `dst` are workspace-relative paths (the same syntax the WinFsp callbacks see).
    /// Chunk-backed sources share their manifest (`refcount += 1` per chunk) instead of being
    /// read, decompressed and re-compressed; overlay sources are copied as local files. The copy is
    /// one SQLite transaction, and every cache this backend owns is invalidated before returning,
    /// so an immediately following `Open`/`ReadDir` through the mount sees the result.
    ///
    /// Inode ids come from `alloc_inode`, so the batch-reserved `next_inode` window stays
    /// authoritative and ids are never double-allocated against a live mount.
    pub fn copy_tree(
        &self,
        src: &str,
        dst: &str,
        opts: crate::copy::CopyOptions,
    ) -> crate::Result<crate::copy::CopySummary> {
        self.copy_dispatch(Paths::Text { src, dst }, opts)
    }

    /// [`Self::copy_tree`] for byte paths, as the WinFsp callbacks and the mount control channel
    /// hand them over. Byte-exact, so a name that is not UTF-8 is copied under its real name
    /// instead of a lossily converted one.
    pub fn copy_bytes(
        &self,
        src: &[u8],
        dst: &[u8],
        opts: crate::copy::CopyOptions,
    ) -> crate::Result<crate::copy::CopySummary> {
        self.copy_dispatch(Paths::Bytes { src, dst }, opts)
    }

    fn copy_dispatch(
        &self,
        paths: Paths<'_>,
        opts: crate::copy::CopyOptions,
    ) -> crate::Result<crate::copy::CopySummary> {
        // Buffered overlay sizes live only in RAM while this backend serves writes, so a source read
        // through `load_inode` would report a stale `size`. Flush first: `flush_all_dirty` takes
        // `lock_inode` -> `lock_meta` itself, so it must run before we take the write connection.
        self.flush_all_dirty()
            .map_err(|e| crate::Error::Other(format!("{e:?}")))?;
        let mut conn = self.store.lock_meta();
        let tx = begin_write_tx(&mut conn)?;
        let mut alloc = |tx: &rusqlite::Connection, ws_id: u64| {
            if ws_id == self.ws_id {
                self.alloc_inode(tx)
                    .map_err(|e| crate::Error::Other(format!("{e:?}")))
            } else {
                crate::copy::sql_alloc(tx, ws_id)
            }
        };
        let (summary, inv) = match paths {
            Paths::Text { src, dst } => crate::copy::copy(
                &self.store,
                &tx,
                src,
                dst,
                Some(self.ws_name.as_str()),
                opts,
                &mut alloc,
            )?,
            Paths::Bytes { src, dst } => crate::copy::copy_relative(
                &self.store,
                &tx,
                self.ws_id,
                src,
                dst,
                opts,
                &mut alloc,
            )?,
        };
        tx.commit()?;
        if inv.dst_ws_id == self.ws_id {
            for &(dir_id, ts) in &inv.touched_dirs {
                self.touch_dir_cache(dir_id, ts);
            }
        } else {
            for &(dir_id, ts) in &inv.touched_dirs {
                self.store.update_cached_inode_mtime(inv.dst_ws_id, dir_id, ts);
            }
        }
        drop(conn);
        self.note_write_activity(now_ns());
        if inv.dst_ws_id == self.ws_id {
            for inode_id in &inv.inodes {
                self.store.invalidate_inode(self.ws_id, *inode_id);
                self.clear_dirty(*inode_id);
            }
            for (parent_id, folded) in &inv.dentries {
                self.invalidate_dentry(*parent_id, folded);
            }
        } else {
            for inode_id in &inv.inodes {
                self.store.invalidate_inode(inv.dst_ws_id, *inode_id);
            }
        }
        Ok(summary)
    }

    /// Store-internal fast recursive removal of a file or directory tree in a single SQLite
    /// transaction, decrementing chunk refcounts, invalidating live mount caches, and removing
    /// local overlay files. Refuses to delete if any inode inside the subtree has an open handle.
    pub fn remove_tree(
        &self,
        rel_path: &str,
        is_open: impl Fn(u64) -> bool,
    ) -> crate::Result<RemoveSummary> {
        let trimmed = rel_path.trim();
        let bytes = trimmed.as_bytes();
        let looks_like_os = matches!(bytes.first(), Some(b'/') | Some(b'\\'))
            || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':');
        if looks_like_os {
            return Err(Error::InvalidInput(format!(
                "remove path {rel_path:?} must be workspace-relative"
            )));
        }

        let mut parts: Vec<Vec<u8>> = Vec::new();
        for seg in trimmed.split(['/', '\\']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                return Err(Error::InvalidInput(
                    "`..` is not allowed in remove paths".to_owned(),
                ));
            }
            parts.push(fold_bytes(seg.as_bytes()));
        }
        if parts.is_empty() {
            return Err(Error::InvalidInput(
                "refusing to remove workspace root directory".to_owned(),
            ));
        }

        self.flush_all_dirty()
            .map_err(|e| Error::Other(format!("{e:?}")))?;

        let mut conn = self.store.lock_meta();
        let tx = begin_write_tx(&mut conn)?;

        let mut parent_id = ROOT_INODE;
        let mut target_id = ROOT_INODE;
        let mut target_kind = KIND_DIR;
        for (idx, folded) in parts.iter().enumerate() {
            let found: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT child_id, kind FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
                    params![self.ws_id as i64, target_id as i64, folded.as_slice()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((cid, kind)) = found else {
                return Err(Error::NotFound(format!(
                    "path `{rel_path}` not found in `{}`",
                    self.ws_name
                )));
            };
            if idx + 1 == parts.len() {
                parent_id = target_id;
                target_id = cid as u64;
                target_kind = kind as u8;
            } else {
                if kind as u8 != KIND_DIR {
                    return Err(Error::NotFound(format!(
                        "parent of `{rel_path}` is not a directory"
                    )));
                }
                target_id = cid as u64;
                target_kind = kind as u8;
            }
        }
        let target_folded = parts.last().unwrap().clone();

        struct NodeToDelete {
            inode_id: u64,
            kind: u8,
            size: u64,
            storage_mode: u8,
            manifest: Vec<u8>,
        }

        let mut nodes: Vec<NodeToDelete> = Vec::new();
        if target_kind == KIND_DIR {
            let mut stmt = tx.prepare(
                "WITH RECURSIVE tree(inode_id, kind) AS (
                     SELECT ?2, 2
                     UNION ALL
                     SELECT d.child_id, d.kind
                     FROM dentries d
                     JOIN tree t ON d.parent_id = t.inode_id
                     WHERE d.ws_id = ?1 AND t.kind = 2
                 )
                 SELECT t.inode_id, t.kind, COALESCE(i.size, 0), COALESCE(i.storage_mode, 0), COALESCE(i.manifest, x'')
                 FROM tree t
                 LEFT JOIN inodes i ON i.ws_id = ?1 AND i.inode_id = t.inode_id",
            )?;
            let rows = stmt.query_map(params![self.ws_id as i64, target_id as i64], |r| {
                Ok(NodeToDelete {
                    inode_id: r.get::<_, i64>(0)? as u64,
                    kind: r.get::<_, i64>(1)? as u8,
                    size: r.get::<_, i64>(2)?.max(0) as u64,
                    storage_mode: r.get::<_, i64>(3)?.max(0) as u8,
                    manifest: r.get::<_, Vec<u8>>(4)?,
                })
            })?;
            for row in rows {
                nodes.push(row?);
            }
        } else {
            let (size, storage_mode, manifest): (i64, i64, Vec<u8>) = tx.query_row(
                "SELECT size, storage_mode, manifest FROM inodes WHERE ws_id = ?1 AND inode_id = ?2",
                params![self.ws_id as i64, target_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            nodes.push(NodeToDelete {
                inode_id: target_id,
                kind: KIND_FILE,
                size: size.max(0) as u64,
                storage_mode: storage_mode.max(0) as u8,
                manifest,
            });
        }

        let open_count = nodes.iter().filter(|n| is_open(n.inode_id)).count();
        if open_count > 0 {
            return Err(Error::Other(format!(
                "目标内有 {open_count} 个文件或目录正被其他程序打开占用，请先关闭占用程序后再删除"
            )));
        }

        let mut summary = RemoveSummary::default();
        let mut chunk_decs: HashMap<Hash32, u64> = HashMap::new();
        let mut dir_inodes: Vec<u64> = Vec::new();
        let mut overlay_inodes: Vec<u64> = Vec::new();
        let mut all_inodes: Vec<u64> = Vec::with_capacity(nodes.len());

        for n in &nodes {
            all_inodes.push(n.inode_id);
            if n.kind == KIND_DIR {
                summary.dirs += 1;
                dir_inodes.push(n.inode_id);
            } else {
                summary.files += 1;
                summary.bytes = summary.bytes.saturating_add(n.size);
                if n.storage_mode == STORAGE_OVERLAY {
                    summary.overlay_files += 1;
                    summary.overlay_bytes = summary.overlay_bytes.saturating_add(n.size);
                    overlay_inodes.push(n.inode_id);
                } else if !n.manifest.is_empty() {
                    let entries = decode_manifest(&n.manifest)?;
                    for entry in entries {
                        *chunk_decs.entry(entry.hash).or_insert(0) += 1;
                    }
                }
            }
        }

        let mut deleted_chunks: Vec<Hash32> = Vec::new();
        for (hash, dec) in &chunk_decs {
            if decrement_chunk_refs(&tx, hash, *dec)? {
                deleted_chunks.push(*hash);
            }
        }
        summary.released_chunks = deleted_chunks.len() as u64;

        tx.execute(
            "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
            params![self.ws_id as i64, parent_id as i64, target_folded.as_slice()],
        )?;

        {
            let mut del_dentry_stmt =
                tx.prepare_cached("DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2")?;
            for &dir_id in &dir_inodes {
                del_dentry_stmt.execute(params![self.ws_id as i64, dir_id as i64])?;
            }
        }

        {
            let mut del_inode_stmt =
                tx.prepare_cached("DELETE FROM inodes WHERE ws_id = ?1 AND inode_id = ?2")?;
            for &inode_id in &all_inodes {
                del_inode_stmt.execute(params![self.ws_id as i64, inode_id as i64])?;
            }
        }

        let ts = now_ns();
        tx.execute(
            "UPDATE inodes SET written_ns = ?1, changed_ns = ?1 WHERE ws_id = ?2 AND inode_id = ?3",
            params![ts, self.ws_id as i64, parent_id as i64],
        )?;

        tx.commit()?;
        drop(conn);

        self.touch_dir_cache(parent_id, ts);
        self.store.invalidate_chunk_locs(&deleted_chunks);
        self.invalidate_dentry(parent_id, &target_folded);
        for &dir_id in &dir_inodes {
            self.evict_dir_cache(dir_id);
        }
        for &inode_id in &all_inodes {
            self.clear_dirty(inode_id);
            self.store.invalidate_inode(self.ws_id, inode_id);
        }
        for inode_id in overlay_inodes {
            let _ = self.store.overlay().remove_file(self.ws_id, inode_id);
        }

        Ok(summary)
    }
}

/// Summary of one store-internal recursive remove (`remove_tree`).
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct RemoveSummary {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub overlay_files: u64,
    pub overlay_bytes: u64,
    pub released_chunks: u64,
}

/// Which flavour of path a copy was called with.
enum Paths<'a> {
    Text { src: &'a str, dst: &'a str },
    Bytes { src: &'a [u8], dst: &'a [u8] },
}
