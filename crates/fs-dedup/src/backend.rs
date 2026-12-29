//! `fs_winfsp::WorkspaceOps` backend over `DedupStore`.
//!
//! Performance architecture (tuned for 4M+ file Unity repositories):
//! - Concurrent read-only WAL SQLite connection pool (`RoConnPool`, 4 GiB OS mmap) so
//!   `Open`, `GetFileInfo`, `ReadDirectory`, and `Read` run in parallel across all WinFsp
//!   dispatcher threads without serializing behind a single writer mutex.
//! - Single-query `read_dir` JOIN prefetching child `NodeInfo` without chunk manifests
//!   (`DedupStore` sharded `InodeCache` + `DentryCache`), eliminating N+1 cold B-tree seeks
//!   when VS Code / Explorer / Unity lists large directories.
//! - Completely lock-free `.pack` disk I/O + Zstd/LZ4 decompression during `read()` (zero
//!   SQLite lock held across pack reads).
//! - Native-speed writes directly to NTFS sparse overlay files (`STORAGE_OVERLAY`), with
//!   automatic Copy-on-Write materialization and per-inode stripe locking shared with
//!   background cold-file deduplication.

use crate::copy::{CopyCounters, CopyProgress, Paths};
use crate::error::Error;
use crate::io_profile as io;
use crate::meta::{
    begin_write_tx, decode_manifest, decrement_chunk_refs, find_workspace_id, is_hot_db_name,
    load_inode, now_ns, release_manifest_chunks, InodeRow, KIND_DIR, KIND_FILE, ROOT_INODE,
    STORAGE_CHUNKS, STORAGE_OVERLAY,
};
use crate::store::{CachedInode, DedupStore};
use fs_semantics::attributes::{report as report_attributes, validate as validate_attributes};
use fs_semantics::disposition::{decide, Action, Disposition, Exists, Failure, Outcome};
use fs_semantics::name::fold_bytes;
use fs_winfsp::file_info::{JUNCTION, REPARSE};
use fs_winfsp::ops::{
    Attributes, BasicInfoUpdate, CopyOutcome, CopyPolicy, DirEntry, DirOutcome, Kind, NodeInfo, OpenOutcome,
    OpenTarget, OpsError, OpsResult, Path, RenameOutcome, Times, WorkspaceOps,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

#[cfg(test)]
mod durability_tests;
#[cfg(all(windows, feature = "bench-unity-db"))]
mod unity;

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
    #[cfg(all(windows, feature = "bench-unity-db"))]
    unity: Option<unity::Projection>,
    resident: Option<Arc<crate::resident::LiveIndex>>,
    store: Arc<DedupStore>,
    ws_id: u64,
    ws_name: String,
    /// Concurrent read-only WAL SQLite connection pool (used for all read/stat/list/open paths).
    ro_pool: RoConnPool,
    /// Dedicated background WAL checkpoint connection (N1): never acquires `store.lock_meta()` so
    /// periodic `wal_checkpoint(PASSIVE)` / idle `TRUNCATE` fsyncs never stall foreground writes.
    checkpoint_conn: Mutex<Option<Connection>>,
    wal_sync: std::sync::OnceLock<std::fs::File>,
    /// Counter of periodic `checkpoint_wal()` calls for scheduling occasional idle `TRUNCATE`.
    checkpoint_ticks: AtomicU64,
    finalized: bool,
    pub(crate) maintenance: Mutex<crate::mount::Maintenance>,
    pub(crate) checkpoint_pending: AtomicBool,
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
        if !self.finalized {
            if let Err(e) = self.finish() {
                eprintln!("[dedupfs] final flush failed: {e}");
            }
        }
    }
}

/// Startup-only diagnostics. No extra fields in live mounts or the on-disk format.
#[derive(Default, serde::Serialize)]
pub(crate) struct BackendStartup {
    reconciled: bool,
    recovery_ms: f64,
    chunk_ms: f64,
    inode_ms: f64,
    directory_ms: f64,
    directory_rows_ms: f64,
    directory_order_ms: f64,
}

impl DedupWorkspaceBackend {
    fn sync_payloads(&self) -> crate::Result<()> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        self.sync_unity(true)?;
        let overlay = self.store.overlay();
        let ids = overlay.pending_loose(self.ws_id);
        let sync = |batch: &[u64]| -> crate::Result<()> {
            for &id in batch {
                #[cfg(all(windows, feature = "bench-unity-db"))]
                if self.projected(id).is_some() {
                    continue; // sync_unity already flushed the recovered loose file.
                }
                let _stripe = self.store.lock_inode(self.ws_id, id);
                overlay.sync_pending_loose(self.ws_id, id)?;
            }
            Ok(())
        };
        if ids.len() < 32 {
            sync(&ids)?;
        } else {
            // Bound parallelism and never hold a metadata or pool lock across I/O.
            std::thread::scope(|scope| -> crate::Result<()> {
                let mut workers = Vec::new();
                for batch in ids.chunks(ids.len().div_ceil(8)) {
                    workers.push(std::thread::Builder::new().spawn_scoped(scope, || sync(batch))?);
                }
                for worker in workers {
                    worker.join().map_err(|_| Error::Other("overlay sync worker failed".into()))??;
                }
                Ok(())
            })?;
        }
        overlay.sync_slab(self.ws_id)
    }

    // NORMAL commits (including earlier metadata writeback) can still be in
    // the OS cache. Flush the existing WAL without changing it or forcing a
    // checkpoint past pinned readers. The store keeps its WAL connection open.
    fn sync_wal(&self) -> OpsResult<()> {
        let failure = |e| OpsError::Other(format!("WAL sync failed: {e}"));
        if self.wal_sync.get().is_none() {
            let mut path = self.store.meta_path().as_os_str().to_owned();
            path.push("-wal");
            let file = std::fs::OpenOptions::new().write(true).open(path).map_err(failure)?;
            self.wal_sync.get_or_init(|| file);
        }
        self.wal_sync.get().unwrap().sync_data().map_err(failure)
    }

    /// Called once the dispatcher and workers are stopped. Never overwrite
    /// a failed explicit shutdown's dirty marker from Drop.
    pub(crate) fn finish(&mut self) -> crate::Result<()> {
        self.finalized = true;
        self.wal_sync.take();
        self.sync_payloads()?;
        // M3 / N11: Flush dirty overlay sizes AND verify a complete `wal_checkpoint(TRUNCATE)`
        // (`busy == 0 && log == checkpointed`) BEFORE writing and `sync_all()`-ing `"clean"`, so a
        // blocked checkpoint or power loss can never leave a clean marker while WAL frames remain.
        self.flush_all_dirty()
            .map_err(|e| crate::Error::Other(format!("final metadata flush failed: {e:?}")))?;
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
        if checkpoint_ok {
            let marker = self.store.overlay().clean_marker_path(self.ws_id);
            if let Some(parent) = marker.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Never publish "clean" before the marker itself has been synced.
            use std::io::Write as _;
            let tmp = marker.with_file_name(format!(".clean-{}-{}.tmp", std::process::id(), now_ns()));
            let mut file = std::fs::File::create_new(&tmp)?;
            let result = file.write_all(b"clean").and_then(|()| file.sync_all());
            drop(file);
            if let Err(err) = result.and_then(|()| std::fs::rename(&tmp, marker)) {
                let _ = std::fs::remove_file(tmp);
                return Err(err.into());
            }
        } else {
            return Err(Error::Other("WAL checkpoint incomplete; leaving workspace dirty for recovery".into()));
        }
        Ok(())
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
            if let Some(disk_len) = store.overlay().recover_len(ws_id, inode_id)? {
                if disk_len != db_size {
                    mismatched.push((inode_id, disk_len));
                }
            } else if db_size != 0 {
                // Empty files need no slab record. Missing nonempty data must
                // not turn into a clean shutdown on the next mount.
                return Err(Error::Corrupt(format!("missing nonempty overlay {ws_id}/{inode_id}")));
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
    fn unlink_name(&self, parent: u64, name: &[u8], expected_id: u64, open: bool) -> OpsResult<()> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.unity_protected(expected_id) || self.unity_name(parent, &fold_bytes(name)) {
            return Err(OpsError::AccessDenied);
        }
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
        let ts = now_ns();
        let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
        execute_cached(
            &tx,
            "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
            params![self.ws_id as i64, parent as i64, folded.as_slice()],
        )
        .map_err(map_sql)?;
        if self.store.link_format && kind == KIND_FILE {
            let named = crate::links::linked(&tx, self.ws_id, child_id).map_err(map_sql)?;
            if named || open {
                if !named {
                    tx.execute(
                        "INSERT INTO pending_unlinks VALUES (?,?)",
                        [self.ws_id as i64, child_id as i64],
                    )
                    .map_err(map_sql)?;
                }
                self.touch_dir_tx(&tx, parent, ts)?;
                tx.commit().map_err(map_sql)?;
                self.touch_dir_cache(parent, ts);
                self.invalidate_dentry(parent, &folded);
                return Ok(());
            }
        }
        let old_row = load_inode(&tx, self.ws_id, child_id)
            .map_err(map_err)?
            .ok_or(OpsError::NotFound)?;

        let deleted_chunks =
            if old_row.storage_mode == STORAGE_CHUNKS && !old_row.manifest.is_empty() {
                release_manifest_chunks(&tx, &old_row.manifest).map_err(map_err)?
            } else {
                Vec::new()
            };
        execute_cached(
            &tx,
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

    /// Opens `ws_name` in `store` for live WinFsp serving, reconciling any un-flushed overlay
    /// file sizes left over from a prior unclean shutdown and pre-creating the 256 overlay shards.
    pub fn open(store: Arc<DedupStore>, ws_name: &str) -> crate::Result<Self> {
        if store.resident {
            return Err(Error::InvalidInput("resident store already in use".into()));
        }
        Self::open_mounted(store, ws_name, &mut Default::default())
    }

    pub(crate) fn open_mounted(
        store: Arc<DedupStore>,
        ws_name: &str,
        startup: &mut BackendStartup,
    ) -> crate::Result<Self> {
        let start = std::time::Instant::now();
        let mut backend = Self::recover(store, ws_name, startup)?;
        startup.recovery_ms = start.elapsed().as_secs_f64() * 1000.0;
        if backend.store.resident {
            let index = crate::resident::ResidentIndex::load(backend.store.root(), ws_name)?;
            let metrics = index.metrics();
            startup.chunk_ms = metrics.chunk_ms;
            startup.inode_ms = metrics.inode_ms;
            startup.directory_ms = metrics.directory_ms;
            startup.directory_rows_ms = metrics.directory_rows_ms;
            startup.directory_order_ms = metrics.directory_order_ms;
            let live = Arc::new(crate::resident::LiveIndex::new(index));
            live.attach(&backend.store.lock_meta())?;
            backend.resident = Some(live);
        }
        Ok(backend)
    }

    fn recover(
        store: Arc<DedupStore>,
        ws_name: &str,
        startup: &mut BackendStartup,
    ) -> crate::Result<Self> {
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
                std::fs::create_dir_all(parent)?;
            }
            {
                use std::io::Write as _;
                let mut file = std::fs::File::create(&marker)?;
                file.write_all(b"dirty")?;
                file.sync_all()?;
            }
            startup.reconciled = !was_clean;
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
            #[cfg(all(windows, feature = "bench-unity-db"))]
            unity: None,
            store,
            ws_id,
            ws_name: ws_name.to_owned(),
            resident: None,
            ro_pool,
            checkpoint_conn: Mutex::new(None),
            wal_sync: std::sync::OnceLock::new(),
            checkpoint_ticks: AtomicU64::new(0),
            finalized: false,
            maintenance: Mutex::default(),
            checkpoint_pending: AtomicBool::new(false),
            last_write_secs: AtomicU64::new(0),
            dentry_cache,
            dirty_inodes: Mutex::new(HashMap::new()),
            dirty_count: AtomicUsize::new(0),
            next_inode: AtomicU64::new(start_inode),
            reserved_inode_end: AtomicU64::new(start_inode),
        })
    }

    /// Open an exclusively owned store and load this workspace after crash recovery.
    pub fn open_resident(root: &std::path::Path, ws: &str, cache: usize) -> crate::Result<Self> {
        Self::open_mounted(
            DedupStore::open_for_mount(root, cache, true, false)?,
            ws,
            &mut Default::default(),
        )
    }

    // Only sizes buffered in metadata, not outstanding physical device writes.
    pub(crate) fn dirty_stats(&self) -> (usize, Option<u64>) {
        let count = self.dirty_count.load(Ordering::Acquire);
        let Ok(entries) = self.dirty_inodes.try_lock() else { return (count, None) };
        let bytes = (entries.len() <= 4096 && entries.capacity() <= 16384).then(|| {
            entries.values().filter_map(|entry| entry.overlay_size.map(|(size, _)| size)).sum()
        });
        (entries.len(), bytes)
    }

    pub fn resident_stats(&self) -> Option<crate::resident::ResidentStats> {
        self.resident.as_ref().map(|r| r.stats())
    }

    fn resident_dir(&self, id: u64) -> Option<&crate::resident::LiveIndex> {
        self.resident.as_deref().filter(|r| r.directory(id))
    }

    fn read_info(&self, db: &mut DbConn<'_>, id: u64, manifest: bool) -> OpsResult<NodeInfo> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if let Some(target) = self.projected(id) {
            let row = self.load_inode_cached(db, id, false)?.ok_or(OpsError::NotFound)?;
            let mut info = cached_to_node_info(&row);
            target.present(&mut info)?;
            return Ok(info);
        }
        let _timer = io::INODE_LOOKUP.start();
        if let Some(info) = self.resident.as_ref().and_then(|r| r.info(id)) {
            return Ok(info);
        }
        let row = self
            .load_inode_cached(db, id, manifest)?
            .ok_or(OpsError::NotFound)?;
        Ok(cached_to_node_info(&row))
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
        self.lookup_child_map(db, parent_id, folded, |id, kind, name| (id, kind, name.to_vec()))
    }

    // Project under the read lock; directory walks and Stat need no owned display name.
    fn lookup_child_map<T>(
        &self,
        db: &mut DbConn<'_>,
        parent_id: u64,
        folded: &[u8],
        project: impl FnOnce(u64, u8, &[u8]) -> T,
    ) -> OpsResult<Option<T>> {
        if matches!(db, DbConn::Lazy { .. }) {
            if let Some(r) = self.resident_dir(parent_id) {
                return Ok(r
                    .lookup(parent_id, folded)
                    .map(|(id, kind, name)| project(id, kind, name)));
            }
        }
        let (start_dir_gen, start_shard_gen) = {
            let guard = self.dentry_shard(parent_id).read().unwrap();
            if let Some(dir) = guard.get(parent_id) {
                if !dir.referenced.load(Ordering::Relaxed) {
                    dir.referenced.store(true, Ordering::Relaxed);
                }
                if let Some(hit) = dir.entries.get(folded) {
                    return Ok(Some(project(hit.0, hit.1, &hit.2)));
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
        let Some(val) = self.lookup_child_db(conn, parent_id, folded)? else {
            return Ok(None);
        };
        let result = project(val.0, val.1, &val.2);
        self.cache_dentry_if_unchanged(parent_id, folded.to_vec(), val, start_dir_gen, start_shard_gen);
        Ok(Some(result))
    }

    fn lookup_child_db(
        &self,
        conn: &Connection,
        parent_id: u64,
        folded: &[u8],
    ) -> OpsResult<Option<DentryVal>> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT child_id, kind, display_name(folded_name,case_mask) FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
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

    fn set_dirty_basic(&self, inode_id: u64, update: BasicInfoUpdate) -> usize {
        self.note_write_activity(now_ns());
        let mut guard = self.dirty_inodes.lock().unwrap();
        let entry = guard.entry(inode_id).or_default();
        entry.attributes = update.attributes.map(|a| a.0).or(entry.attributes);
        entry.created_ns = update.created.or(entry.created_ns);
        entry.accessed_ns = update.accessed.or(entry.accessed_ns);
        entry.written_ns = update.written.or(entry.written_ns);
        entry.changed_ns = update.changed.or(entry.changed_ns);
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
    pub(crate) fn flush_all_dirty(&self) -> OpsResult<()> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        self.sync_unity(false).map_err(map_err)?;
        let _timer = io::DIRTY_FLUSH.start();
        if self.dirty_count.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        // Serialize the snapshot with overlay flips so a queued flush cannot replay
        // old timestamps after the flip has committed and cleared its dirty entry.
        let mut conn = self.store.lock_meta();
        let snapshot: Vec<(u64, DirtyInode)> = {
            let guard = self.dirty_inodes.lock().unwrap();
            if guard.is_empty() {
                return Ok(());
            }
            guard.iter().map(|(&id, &v)| (id, v)).collect()
        };
        {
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
        drop(conn);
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
    fn load_inode_cached(
        &self,
        db: &mut DbConn<'_>,
        inode_id: u64,
        with_manifest: bool,
    ) -> OpsResult<Option<Arc<CachedInode>>> {
        if let Some(hit) = self.store.get_cached_inode(self.ws_id, inode_id) {
            return Ok(Some(hit));
        }
        let conn = db.get()?;
        // Fetch the manifest with a cold file open to avoid another SELECT on first read.
        // A Stat or directory cache hit above stays metadata-only until bytes are requested.
        let row = if with_manifest {
            load_inode(conn, self.ws_id, inode_id)
                .and_then(|row| row.as_ref().map(CachedInode::from_row).transpose())
                .map_err(map_err)?
        } else {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns,
                            changed_ns, storage_mode, inline_chunk_id FROM inodes WHERE ws_id = ?1 AND inode_id = ?2",
                )
                .map_err(map_sql)?;
            stmt.query_row(params![self.ws_id as i64, inode_id as i64], metadata_row)
                .optional()
                .map_err(map_sql)?
        };
        Ok(row.map(|mut cached| {
            if let Some(d) = self.get_dirty(inode_id) {
                d.apply_to_cached(&mut cached);
            }
            self.store.cache_inode_if_absent(self.ws_id, cached)
        }))
    }

    /// Mutations own their binding; read-only lookups borrow the leaf directly from Path.
    #[allow(clippy::type_complexity)]
    fn resolve_parent(
        &self,
        db: &mut DbConn<'_>,
        path: &Path<'_>,
    ) -> OpsResult<Option<(u64, Vec<u8>, Vec<u8>)>> {
        Ok(self.walk_parent(db, path, None)?.map(|(id, display, key)| {
            (id, display.to_vec(), key.to_vec())
        }))
    }

    /// ASCII folding is byte-length preserving. Validate once before touching the database
    /// (even when the first component is missing), then walk without allocating components.
    #[allow(clippy::type_complexity)]
    fn walk_parent<'a>(
        &self,
        db: &mut DbConn<'_>,
        path: &'a Path<'_>,
        mut canonical: Option<&mut String>,
    ) -> OpsResult<Option<(u64, &'a [u8], &'a [u8])>> {
        let _timer = io::PARENT_WALK.start();
        let key = path.key();
        let sep = |b: &u8| matches!(b, b'/' | b'\\');
        let start = usize::from(key.first().is_some_and(sep));
        let end = key.len() - usize::from(key[start..].last().is_some_and(sep));
        if start == end {
            return Ok(None);
        }
        let mut parts = key[start..end].split(sep);
        // Split the leaf once. Validate all components before querying the
        // parent so malformed suffixes keep precedence over lookup errors.
        let leaf = parts.next_back().ok_or(OpsError::InvalidParameter)?;
        let invalid = |s: &[u8]| s.is_empty() || s == b"." || s == b"..";
        if invalid(leaf) || parts.clone().any(invalid) {
            return Err(OpsError::InvalidParameter);
        }
        let mut cur = ROOT_INODE;
        for part in parts {
            let (id, kind) = self
                .lookup_child_map(db, cur, part, |id, kind, stored| {
                    if let Some(prefix) = &mut canonical {
                        prefix.push('\\');
                        prefix.push_str(&String::from_utf8_lossy(stored));
                    }
                    (id, kind)
                })?
                .ok_or(OpsError::NotFound)?;
            if kind != KIND_DIR {
                return Err(OpsError::NotADirectory);
            }
            cur = id;
        }
        Ok(Some((cur, &path.display()[end - leaf.len()..end], leaf)))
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
            let _pin = self.store.gc_readers.as_ref().map(|r| r.pin());
            let ro_conn = self.ro_pool.get()?;
            let entries = crate::meta::decode_manifest(&inode.manifest).map_err(map_err)?;
            let mut copied = 0u64;
            for entry in entries {
                if copied >= limit {
                    break;
                }
                let (hash, loc) = self
                    .store
                    .resolve_chunk_loc(&ro_conn, entry.id)
                    .map_err(map_err)?
                    .ok_or_else(|| OpsError::Other("missing chunk during CoW".into()))?;
                if loc.raw_len != entry.raw_len {
                    return Err(OpsError::Other("chunk length mismatch during CoW".into()));
                }
                let raw = self.store.packs().read_chunk(&hash, loc).map_err(map_err)?;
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
            execute_cached(
                &tx,
                "UPDATE inodes SET size = ?1, written_ns = ?2, changed_ns = ?2,
                                   storage_mode = ?3, inline_chunk_id = 0, chunk_count = 0, dirty_since_ns = ?2,
                                   attributes = ?6, created_ns = ?7, accessed_ns = ?8
                 WHERE ws_id = ?4 AND inode_id = ?5",
                params![
                    new_size as i64,
                    ts,
                    i64::from(STORAGE_OVERLAY),
                    self.ws_id as i64,
                    inode.inode_id as i64,
                    i64::from(inode.attributes),
                    inode.created_ns,
                    inode.accessed_ns,
                ],
            )
            .map_err(map_sql)?;
            tx.commit().map_err(map_sql)?;
            self.clear_dirty(inode.inode_id);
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

    /// A few evictions must not force a fresh JOIN, UTF-16 encoding and sort of a large
    /// directory. Do the bounded repair outside cache locks, then verify the name snapshot
    /// is still current before publishing. Use the ordinary JOIN for large holes.
    fn repair_listing(
        &self,
        dir_id: u64,
        names: &CachedSortedNames,
        first: usize,
    ) -> OpsResult<bool> {
        const MAX_REPAIR: usize = 32;
        let mut missing = Vec::new();
        for (_, id) in &names[first..] {
            if self.store.listed_inode(self.ws_id, *id, |_| ()).is_none() {
                if missing.len() == MAX_REPAIR {
                    return Ok(false);
                }
                missing.push(*id as i64);
            }
        }
        if missing.is_empty() {
            return Ok(true);
        }
        let rows = {
            let conn = self.ro_pool.get()?;
            let sql = format!(
                "SELECT inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns,
                        changed_ns, storage_mode, inline_chunk_id FROM inodes WHERE ws_id = ? AND inode_id IN ({})",
                std::iter::repeat_n("?", missing.len()).collect::<Vec<_>>().join(",")
            );
            let mut stmt = conn.prepare_cached(&sql).map_err(map_sql)?;
            let ids = std::iter::once(self.ws_id as i64).chain(missing.iter().copied());
            let rows = stmt.query_map(rusqlite::params_from_iter(ids), metadata_row).map_err(map_sql)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(map_sql)?
        };
        if rows.len() != missing.len() {
            return Ok(false);
        }
        let guard = self.dentry_shard(dir_id).read().unwrap();
        let current = guard.get(dir_id).and_then(|dir| dir.sorted_names.as_ref());
        if !current.is_some_and(|current| Arc::ptr_eq(current, names)) {
            return Ok(false);
        }
        for mut row in rows {
            if let Some(dirty) = self.get_dirty(row.inode_id) {
                dirty.apply_to_cached(&mut row);
            }
            self.store.cache_inode_if_absent(self.ws_id, row);
        }
        Ok(true)
    }

    // The WinFsp path needs UTF-16 order, not an intermediate folded-byte sort. Project
    // the caller's name representation directly instead of cloning a temporary UTF-8 Vec.
    fn read_dir_inner<T>(
        &self,
        dir_id: u64,
        folded_order: bool,
        project: impl Fn(&[u8]) -> T,
    ) -> OpsResult<Vec<(T, u8, NodeInfo)>> {
        if let Some(r) = self.resident_dir(dir_id) {
            // A rename can invalidate the parent while we fetch changed children.
            // Discard the whole listing in that case, including any transient error.
            let items = r.children(dir_id).map(|(id, name)| {
                let info = self.get_info(id)?;
                let kind = if info.kind == Kind::Directory { KIND_DIR } else { KIND_FILE };
                Ok((project(name), kind, info))
            }).collect();
            if r.directory(dir_id) {
                return items;
            }
        }
        // Fast zero-SQLite path: if `dir_id` is already marked `complete = true` in `dentry_cache`
        // AND every child hits `inode_cache`, serve the entire directory listing directly from RAM
        // without touching SQLite or acquiring any write locks!
        {
            let guard = self.dentry_shard(dir_id).read().unwrap();
            if let Some(dir) = guard.get(dir_id) {
                if dir.complete {
                    let mut keyed = Vec::with_capacity(dir.entries.len());
                    let mut all_hit = true;
                    for (folded, (child_id, kind_u8, display_name)) in &dir.entries {
                        if let Some(info) = self.store.listed_inode(self.ws_id, *child_id, cached_to_node_info) {
                            keyed.push((folded.as_ref(), project(display_name), *kind_u8, info));
                        } else {
                            all_hit = false;
                            break;
                        }
                    }
                    if all_hit {
                        if folded_order {
                            keyed.sort_unstable_by(|a, b| a.0.cmp(b.0));
                        }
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
            .load_inode_cached(&mut DbConn::Borrowed(&conn), dir_id, false)?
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
                "SELECT d.folded_name, display_name(d.folded_name,d.case_mask), d.kind, d.child_id,
                        i.size, i.attributes, i.created_ns, i.accessed_ns, i.written_ns, i.changed_ns,
                        i.storage_mode, i.inline_chunk_id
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
                    r.get::<_, i64>(11)?,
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
        let mut new_dentries = HashMap::with_capacity(raw_rows.len());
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
            inline_chunk_id,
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
                inline_chunk_id,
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
            out.push((project(&name), kind_u8, info));
            new_dentries.insert(folded.into_boxed_slice(), (child_id, kind_u8, name));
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
                let prev_len = guard.get(dir_id).map_or(0, |d| d.entries.len());
                let new_len = new_dentries.len();
                let growth = new_len.saturating_sub(prev_len);
                if growth > 0 && guard.total.saturating_add(growth) > MAX_DENTRY_PER_SHARD {
                    guard.evict_quarter(dir_id);
                }
                let hot = guard.get(dir_id)
                    .is_some_and(|d| d.referenced.load(Ordering::Relaxed));
                guard.insert(
                    dir_id,
                    CachedDir {
                        entries: new_dentries,
                        complete: true,
                        generation: start_dir_gen.unwrap_or(start_shard_gen),
                        sorted_names: None,
                        // A scan alone shouldn't compete with repeated point lookups.
                        referenced: AtomicBool::new(hot),
                    },
                );
                guard.total = guard.total.saturating_sub(prev_len) + new_len;
            }
        }
        Ok(out)
    }

    /// Positional write or atomic append. Compute returned metadata from the exact snapshot
    /// being published, before another writer can acquire this inode's stripe.
    fn write_inner(
        &self,
        file_id: u64,
        offset_opt: Option<u64>,
        bytes: &[u8],
    ) -> OpsResult<(u64, usize, NodeInfo)> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.projected(file_id).is_some() {
            return Err(OpsError::AccessDenied);
        }
        let _lock = self.store.lock_inode(self.ws_id, file_id);
        if let Some(r) = &self.resident {
            r.invalidate(file_id);
        }
        let mut copy_on_write = None;
        let mut updated = match self.store.get_cached_inode(self.ws_id, file_id) {
            Some(hit) if hit.attributes & REPARSE != 0 => return Err(OpsError::AccessDenied),
            Some(hit) if hit.storage_mode == STORAGE_OVERLAY => (*hit).clone(),
            _ => {
                // CoW needs the manifest, unlike a metadata-only open. Release the read
                // connection before materializing data or taking the SQLite writer lock.
                let mut row = {
                    let conn = self.ro_pool.get()?;
                    load_inode(&conn, self.ws_id, file_id)
                        .map_err(map_err)?
                        .ok_or(OpsError::NotFound)?
                };
                if row.kind == KIND_DIR {
                    return Err(OpsError::IsADirectory);
                }
                if row.attributes & REPARSE != 0 {
                    return Err(OpsError::AccessDenied);
                }
                if let Some(d) = self.get_dirty(file_id) {
                    d.apply_to_row(&mut row);
                }
                let next = CachedInode {
                    inode_id: file_id,
                    kind: row.kind,
                    size: row.size,
                    attributes: row.attributes,
                    created_ns: row.created_ns,
                    accessed_ns: row.accessed_ns,
                    written_ns: row.written_ns,
                    changed_ns: row.changed_ns,
                    storage_mode: STORAGE_OVERLAY,
                    inline_chunk_id: 0,
                    entries: None,
                    chunk_offsets: None,
                    dirty: false,
                };
                if row.storage_mode == STORAGE_CHUNKS {
                    self.materialize_overlay_unlocked(&row, None)?;
                    copy_on_write = Some(row);
                }
                next
            }
        };
        if updated.kind == KIND_DIR {
            return Err(OpsError::IsADirectory);
        }
        let offset = offset_opt.unwrap_or(updated.size);
        let end = io::OVERLAY_WRITE
            .measure(|| self.store.overlay().write_at_fast(self.ws_id, file_id, offset, bytes))
            .map_err(map_err)?;
        let ts = now_ns();
        updated.size = updated.size.max(end);
        updated.written_ns = ts;
        updated.changed_ns = ts;
        updated.dirty = copy_on_write.is_none();
        if let Some(mut row) = copy_on_write {
            self.commit_overlay_flip(&mut row, updated.size, ts)?;
        }
        let info = cached_to_node_info(&updated);
        let dirty = updated.dirty;
        self.store.put_cached_inode(self.ws_id, Arc::new(updated));
        if dirty && self.set_dirty(file_id, info.size, ts) >= DIRTY_FLUSH_THRESHOLD {
            let _ = self.flush_all_dirty();
        }
        Ok((offset, bytes.len(), info))
    }
}

/// Shared metadata-only projection for Stat and sparse directory repairs.
fn metadata_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CachedInode> {
    Ok(CachedInode {
        inode_id: r.get::<_, i64>(0)? as u64,
        kind: r.get(1)?,
        size: r.get::<_, i64>(2)? as u64,
        attributes: r.get::<_, i64>(3)? as u32,
        created_ns: r.get(4)?,
        accessed_ns: r.get(5)?,
        written_ns: r.get(6)?,
        changed_ns: r.get(7)?,
        storage_mode: r.get(8)?,
        inline_chunk_id: r.get(9)?,
        entries: None,
        chunk_offsets: None,
        dirty: false,
    })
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

// Reuse statements on the long-lived writer connection, including across transactions.
fn execute_cached(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<usize> {
    conn.prepare_cached(sql)?.execute(params)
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
    fn supports_reparse(&self) -> bool {
        true
    }

    fn get_reparse(&self, id: u64) -> OpsResult<Option<Vec<u8>>> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if let Some(target) = self.projected(id) {
            return Ok(Some(target.link.clone()));
        }
        let conn = self.ro_pool.get()?;
        let data = crate::reparse::load(&conn, self.ws_id, id).map_err(map_sql)?;
        if let Some(raw) = &data {
            let node = self.get_info(id)?;
            let tag = crate::reparse::validate(raw, node.kind == Kind::Directory)
                .ok_or_else(|| OpsError::InvalidRecord("invalid reparse buffer".into()))?;
            if node.attributes.0 & (REPARSE | JUNCTION) != crate::reparse::bits(tag) {
                return Err(OpsError::InvalidRecord("mismatched reparse tag".into()));
            }
        }
        Ok(data)
    }

    fn change_reparse(&self, id: u64, data: &[u8], delete: bool) -> OpsResult<()> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        self.check_unity_mutation(id)?;
        if id == ROOT_INODE || data.len() < 8 {
            return Err(OpsError::InvalidParameter);
        }
        let _lock = self.store.lock_inode(self.ws_id, id);
        self.flush_dirty_inode(id)?;
        let mut db = self.store.lock_meta();
        let tx = begin_write_tx(&mut db).map_err(map_sql)?;
        let row = load_inode(&tx, self.ws_id, id)
            .map_err(map_err)?
            .ok_or(OpsError::NotFound)?;
        let key = params![self.ws_id as i64, id as i64];
        let old = crate::reparse::load(&tx, self.ws_id, id).map_err(map_sql)?;
        if old.as_ref().is_some_and(|v| v.get(..4) != Some(&data[..4])) {
            return Err(OpsError::InvalidParameter);
        }
        let mut attrs = row.attributes & !(REPARSE | JUNCTION);
        if delete {
            if old.is_none() || data.len() != 8 || data[4..6] != [0, 0] {
                return Err(OpsError::InvalidParameter);
            }
            tx.execute(
                "DELETE FROM inode_reparse WHERE ws_id=?1 AND inode_id=?2",
                key,
            )
            .map_err(map_sql)?;
        } else {
            let tag = crate::reparse::validate(data, row.kind == KIND_DIR)
                .ok_or(OpsError::InvalidParameter)?;
            if row.size != 0 || crate::links::multiple(&tx, self.ws_id, id).map_err(map_sql)? {
                return Err(OpsError::AccessDenied);
            }
            if row.kind == KIND_DIR
                && tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM dentries WHERE ws_id=?1 AND parent_id=?2)",
                        key,
                        |r| r.get::<_, bool>(0),
                    )
                    .map_err(map_sql)?
            {
                return Err(OpsError::NotEmpty);
            }
            attrs |= crate::reparse::bits(tag);
            crate::reparse::put(&tx, self.ws_id, id, data).map_err(map_sql)?;
        }
        tx.execute(
            "UPDATE inodes SET attributes=?3,changed_ns=?4 WHERE ws_id=?1 AND inode_id=?2",
            params![self.ws_id as i64, id as i64, attrs, now_ns()],
        )
        .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;
        self.store.invalidate_inode(self.ws_id, id);
        Ok(())
    }

    fn create_or_open(&self, path: &Path<'_>, disposition: Disposition) -> OpsResult<OpenOutcome> {
        // Fast concurrent read-only path for `Disposition::Open` (99% of VS Code / Unity opens!).
        if disposition == Disposition::Open {
            let mut db = DbConn::lazy(&self.ro_pool);
            let Some((parent_id, _, leaf_fold)) = self.walk_parent(&mut db, path, None)? else {
                return Err(OpsError::NotADirectory);
            };
            let Some((child_id, kind, stored_name)) =
                self.lookup_child_cached(&mut db, parent_id, leaf_fold)?
            else {
                return Err(OpsError::NotFound);
            };
            if kind == KIND_DIR {
                return Err(OpsError::NotADirectory);
            }
            let info = self.read_info(&mut db, child_id, true)?;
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
            match self.walk_parent(&mut db, path, None) {
                Ok(Some((parent_id, _, leaf_fold))) => self
                    .lookup_child_cached(&mut db, parent_id, leaf_fold)?
                    .and_then(|(cid, kind, _)| (kind == KIND_FILE).then_some(cid)),
                _ => None,
            }
        } else {
            None
        };

        loop {
            let _inode_lock = pre_lock_id.map(|id| self.store.lock_inode(self.ws_id, id));
            let mut conn = io::META_LOCK_WAIT.measure(|| self.store.lock_meta());
            let Some((parent_id, leaf_disp, leaf_fold)) =
                self.resolve_parent(&mut DbConn::Borrowed(&conn), path)?
            else {
                return match decide(disposition, Exists::Directory) {
                    Outcome::Failed(fail) => Err(map_failure(fail)),
                    Outcome::Opened(_) => Err(OpsError::NotADirectory),
                };
            };
            let existing = io::CREATE_LOOKUP.measure(|| self.lookup_child_db(&conn, parent_id, &leaf_fold))?;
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
                    let inode_id = io::INODE_ALLOC.measure(|| self.alloc_inode(&tx))?;
                    let timer = io::INSERT_INODE.start();
                    execute_cached(
                        &tx,
                        "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, dirty_since_ns, pinned_overlay)
                         VALUES (?1, ?2, ?3, 0, 0, ?4, ?4, ?4, ?4, ?5, ?4, ?6)",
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
                    drop(timer);
                    let timer = io::INSERT_DENTRY.start();
                    execute_cached(
                        &tx,
                        "INSERT INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
                         VALUES (?1, ?2, ?3, case_mask(?4), ?5, ?6)",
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
                    drop(timer);
                    io::PARENT_TOUCH.measure(|| self.touch_dir_tx(&tx, parent_id, ts))?;
                    // The creating handle already belongs to WinFsp. Keep all handles on
                    // that path until the next mount rather than mixing two cache domains.
                    #[cfg(all(windows, feature = "bench-unity-db"))]
                    let loose = if self.unity_name(parent_id, &leaf_fold) {
                        let path = self.store.overlay().file_path(self.ws_id, inode_id);
                        std::fs::File::create_new(&path).map_err(|e| map_err(e.into()))?;
                        true
                    } else {
                        false
                    };
                    #[cfg(not(all(windows, feature = "bench-unity-db")))]
                    let loose = false;
                    io::CREATE_COMMIT.measure(|| tx.commit()).map_err(map_sql)?;
                    self.touch_dir_cache(parent_id, ts);
                    if !loose {
                        io::SLAB_REGISTER
                            .measure(|| self.store.overlay().create_empty_new(self.ws_id, inode_id))
                            .map_err(map_err)?;
                    }

                    let _timer = io::CREATE_CACHE.start();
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
                            inline_chunk_id: 0,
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
                        .load_inode_cached(&mut DbConn::Borrowed(&conn), child_id, false)?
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
                    let mut row = load_inode(&conn, self.ws_id, child_id)
                        .map_err(map_err)?
                        .ok_or(OpsError::NotFound)?;
                    #[cfg(all(windows, feature = "bench-unity-db"))]
                    if self.projected(child_id).is_some() {
                        return Err(OpsError::AccessDenied);
                    }
                    if row.attributes & REPARSE != 0 {
                        return Err(OpsError::AccessDenied);
                    }
                    if let Some(d) = self.get_dirty(child_id) {
                        d.apply_to_row(&mut row);
                    }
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
                    execute_cached(
                        &tx,
                        "UPDATE inodes SET size = 0, attributes = ?1, written_ns = ?2, changed_ns = ?2,
                                           storage_mode = ?3, inline_chunk_id = 0, chunk_count = 0, dirty_since_ns = ?2,
                                           created_ns = ?6, accessed_ns = ?7
                         WHERE ws_id = ?4 AND inode_id = ?5",
                        params![
                            i64::from(new_attrs),
                            ts,
                            i64::from(STORAGE_OVERLAY),
                            self.ws_id as i64,
                            child_id as i64,
                            row.created_ns,
                            row.accessed_ns,
                        ],
                    )
                    .map_err(map_sql)?;
                    tx.commit().map_err(map_sql)?;
                    self.store.invalidate_chunk_locs(&deleted_chunks);
                    let reset = || self.store.overlay().create_empty(self.ws_id, child_id);
                    #[cfg(all(windows, feature = "bench-unity-db"))]
                    let reset = || {
                        if self.unity_name(parent_id, &leaf_fold) && row.storage_mode == STORAGE_OVERLAY {
                            self.store.overlay().set_len(self.ws_id, child_id, 0)
                        } else {
                            reset()
                        }
                    };
                    reset().map_err(map_err)?;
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
                            inline_chunk_id: 0,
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
        let Some((parent_id, _, leaf_fold)) = self.walk_parent(&mut db, path, None)? else {
            return Ok(ROOT_INODE);
        };
        let Some((child_id, kind)) =
            self.lookup_child_map(&mut db, parent_id, leaf_fold, |id, kind, _| (id, kind))?
        else {
            return Err(OpsError::NotFound);
        };
        if kind != KIND_DIR {
            return Err(OpsError::NotADirectory);
        }
        Ok(child_id)
    }

    fn dir_binding(&self, path: &Path<'_>) -> Option<DirOutcome> {
        let mut db = DbConn::lazy(&self.ro_pool);
        let (parent_id, _, leaf_fold) = self.walk_parent(&mut db, path, None).ok()??;
        let (child_id, kind, stored_name) =
            self.lookup_child_cached(&mut db, parent_id, leaf_fold).ok()??;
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

    fn read_file(&self, file_id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        // Unlike read(), this backend's read_into never pads past EOF.
        self.read_into(file_id, offset, dst)
    }

    fn read_into(&self, file_id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.projected(file_id).is_some() {
            return Err(OpsError::AccessDenied);
        }
        if dst.is_empty() {
            return Ok(0);
        }

        let _pin = self.store.gc_readers.as_ref().map(|r| r.pin());
        // Phase 1: Resolve inode metadata and (if chunk-backed) overlapping chunk locations
        // using the concurrent RO SQLite pool + RAM caches + O(log N) binary search.
        // Release ALL DB & inode locks BEFORE any `.pack` disk read or Zstd/LZ4 decompression!
        let plan = 'plan: {
            let plan_timer = io::READ_PLAN.start();
            let _lock = self.store.lock_inode_read(self.ws_id, file_id);
            if let Some(r) = &self.resident {
                if let Some(node) = r.inode(file_id) {
                    if node.kind == KIND_DIR {
                        return Err(OpsError::IsADirectory);
                    }
                    let n = node.size.saturating_sub(offset).min(dst.len() as u64) as usize;
                    if n == 0 {
                        return Ok(0);
                    }
                    if node.storage_mode == STORAGE_OVERLAY {
                        drop(plan_timer);
                        return self.store.overlay()
                            .read_into_known_len(self.ws_id, file_id, Some(node.size), offset, dst)
                            .map_err(map_err);
                    }
                    if let Some(spans) = io::CHUNK_LOOKUP.measure(|| r.spans(file_id, node, offset, n)) {
                        break 'plan (n, spans, node.size);
                    }
                }
            }
            let mut ro_conn: Option<RoConnGuard<'_>> = None;
            let cached = match self.store.get_cached_inode(self.ws_id, file_id) {
                Some(hit) if hit.kind == KIND_DIR => return Err(OpsError::IsADirectory),
                Some(hit) if offset >= hit.size => return Ok(0),
                Some(hit)
                    if hit.storage_mode == STORAGE_OVERLAY
                        || hit.inline_chunk_id != 0
                        || hit.entries.is_some() =>
                {
                    hit
                }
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
                drop(plan_timer);
                return self
                    .store
                    .overlay()
                    .read_into_known_len(self.ws_id, file_id, Some(cached.size), offset, dst)
                    .map_err(map_err);
            }

            let to_read = (cached.size - offset).min(dst.len() as u64) as usize;
            let end = offset + to_read as u64;
            let _lookup = io::CHUNK_LOOKUP.start();
            let single;
            let entries = if cached.inline_chunk_id != 0 {
                single = [crate::meta::ChunkRef {
                    id: cached.inline_chunk_id,
                    raw_len: cached.size as u32,
                }];
                &single[..]
            } else {
                cached.entries.as_deref().unwrap_or(&[])
            };
            let offsets = cached.chunk_offsets.as_deref().unwrap_or(&[]);

            // O(log N) binary search for the first chunk containing `offset`.
            let start_idx = if offsets.len() == entries.len() && !offsets.is_empty() {
                offsets.partition_point(|&start| start <= offset).saturating_sub(1)
            } else {
                0
            };
            let mut cursor = offsets.get(start_idx).copied().unwrap_or(0);
            let mut spans = crate::resident::ChunkSpans::new();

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
                let (hash, loc) = match self.store.get_cached_chunk_loc(entry.id) {
                    Some(hit) => hit,
                    None => {
                        let conn_ref = match &ro_conn {
                            Some(c) => c,
                            None => ro_conn.insert(self.ro_pool.get()?),
                        };
                        self.store
                            .resolve_chunk_loc(conn_ref, entry.id)
                            .map_err(map_err)?
                            .ok_or_else(|| {
                                OpsError::Other(format!(
                                    "missing chunk in index for inode {file_id}"
                                ))
                            })?
                    }
                };
                if loc.raw_len != entry.raw_len {
                    return Err(OpsError::Other("chunk length mismatch".into()));
                }
                let slice_start = offset.saturating_sub(cursor) as usize;
                let slice_end = (end.min(chunk_end) - cursor) as usize;
                spans.push((hash, loc, slice_start, slice_end));
                cursor = chunk_end;
            }
            (to_read, spans, cached.size)
        };

        // Phase 2: parallel pack reads and decompression directly into `dst`.
        let (to_read, spans, file_size) = plan;
        let packs = self.store.packs();
        let mode = packs.plan_mode(file_id, file_size, offset, to_read, &spans);
        let mut written = 0usize;
        for &(hash, loc, slice_start, slice_end) in &spans {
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
            packs
                .read_slice(&hash, loc, slice_start, out_slice, mode)
                .map_err(map_err)?;
            written = end_pos;
        }
        debug_assert!(written <= to_read);
        Ok(written)
    }

    fn write(&self, file_id: u64, offset: u64, bytes: &[u8]) -> OpsResult<usize> {
        self.write_inner(file_id, Some(offset), bytes).map(|(_, n, _)| n)
    }

    fn write_append(&self, file_id: u64, bytes: &[u8]) -> OpsResult<(u64, usize)> {
        self.write_inner(file_id, None, bytes).map(|(at, n, _)| (at, n))
    }

    fn write_with_info(
        &self,
        file_id: u64,
        offset: Option<u64>,
        bytes: &[u8],
    ) -> OpsResult<(u64, usize, NodeInfo)> {
        self.write_inner(file_id, offset, bytes)
    }

    fn set_size(&self, file_id: u64, len: u64) -> OpsResult<()> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.projected(file_id).is_some() {
            return Err(OpsError::AccessDenied);
        }
        let _lock = self.store.lock_inode(self.ws_id, file_id);
        if let Some(r) = &self.resident {
            r.invalidate(file_id);
        }

        // Fast path: already-cached `STORAGE_OVERLAY` file -> resize local sparse overlay and
        // buffer `(size, ts)` in `dirty_inodes` with ZERO SQLite queries or write transactions
        // (avoids 2x SQLite round-trips on every SQLite `TRUNCATE` journal reset like SVN `wc.db-journal`).
        if let Some(hit) = self.store.get_cached_inode(self.ws_id, file_id) {
            if hit.kind == KIND_DIR {
                return Err(OpsError::IsADirectory);
            }
            if hit.attributes & REPARSE != 0 {
                return Err(OpsError::AccessDenied);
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
                        inline_chunk_id: 0,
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
        if row.attributes & REPARSE != 0 {
            return Err(OpsError::AccessDenied);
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
                    inline_chunk_id: 0,
                    entries: Some(Arc::from(Vec::new().into_boxed_slice())),
                    chunk_offsets: Some(Arc::from(Vec::new().into_boxed_slice())),
                    dirty: false,
                }),
            );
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
                    inline_chunk_id: 0,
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
        let items = self.read_dir_inner(dir_id, true, <[u8]>::to_vec)?;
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
        let items = self.read_dir_inner(dir_id, true, <[u8]>::to_vec)?;
        let entries: Vec<_> = items
            .into_iter()
            .map(|(name, _, info)| (name, info))
            .collect();
        #[cfg(all(windows, feature = "bench-unity-db"))]
        let entries = {
            let mut entries = entries;
            self.present_listing(dir_id, &mut entries)?;
            entries
        };
        Ok(entries)
    }

    fn is_dir_empty(&self, dir_id: u64) -> OpsResult<bool> {
        if let Some(r) = self.resident_dir(dir_id) {
            return Ok(r.children(dir_id).len() == 0);
        }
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
        self.read_info(&mut db, file_id, false)
    }

    fn set_times(
        &self,
        file_id: u64,
        accessed: Option<i64>,
        written: Option<i64>,
        changed: Option<i64>,
        created: Option<i64>,
    ) -> OpsResult<()> {
        let update = BasicInfoUpdate { accessed, written, changed, created, ..Default::default() };
        self.set_basic_info(file_id, update).map(|_| ())
    }

    fn set_attributes(&self, file_id: u64, attributes: Attributes) -> OpsResult<()> {
        let update = BasicInfoUpdate { attributes: Some(attributes), ..Default::default() };
        self.set_basic_info(file_id, update).map(|_| ())
    }

    fn set_basic_info(&self, file_id: u64, mut update: BasicInfoUpdate) -> OpsResult<NodeInfo> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.projected(file_id).is_some() {
            return Err(OpsError::AccessDenied);
        }
        if let Some(attrs) = update.attributes {
            validate_attributes(attrs.0).map_err(|_| OpsError::InvalidParameter)?;
        }
        let _lock = self.store.lock_inode(self.ws_id, file_id);
        if let Some(r) = &self.resident {
            r.invalidate(file_id);
        }
        let mut db = DbConn::lazy(&self.ro_pool);
        let prev = self
            .load_inode_cached(&mut db, file_id, false)?
            .ok_or(OpsError::NotFound)?;
        if let Some(attrs) = &mut update.attributes {
            attrs.0 |= prev.attributes & (REPARSE | JUNCTION);
        }
        let attrs_changed = update.attributes.is_some_and(|a| a.0 != prev.attributes);
        if !attrs_changed
            && update.created.is_none_or(|t| t == prev.created_ns)
            && update.accessed.is_none_or(|t| t == prev.accessed_ns)
            && update.written.is_none_or(|t| t == prev.written_ns)
            && update.changed.is_none_or(|t| t == prev.changed_ns)
        {
            return Ok(cached_to_node_info(&prev));
        }
        if attrs_changed && update.changed.is_none() {
            update.changed = Some(now_ns());
        }
        let mut next = (*prev).clone();
        next.attributes = update.attributes.map_or(prev.attributes, |a| a.0);
        next.created_ns = update.created.unwrap_or(prev.created_ns);
        next.accessed_ns = update.accessed.unwrap_or(prev.accessed_ns);
        next.written_ns = update.written.unwrap_or(prev.written_ns);
        next.changed_ns = update.changed.unwrap_or(prev.changed_ns);
        next.dirty = true;
        let info = cached_to_node_info(&next);
        self.store.put_cached_inode(self.ws_id, Arc::new(next));
        if self.set_dirty_basic(file_id, update) >= DIRTY_FLUSH_THRESHOLD {
            let _ = self.flush_all_dirty();
        }
        Ok(info)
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
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.unity_protected(src_id) || self.unity_name(src_parent, &src_fold)
            || self.unity_name(dst_parent, &dst_fold)
        {
            return Err(OpsError::AccessDenied);
        }
        if src_parent == dst_parent && src_fold == dst_fold {
            if src_disp != dst_disp {
                let ts = now_ns();
                let tx = begin_write_tx(&mut conn).map_err(map_sql)?;
                execute_cached(
                    &tx,
                    "UPDATE dentries SET case_mask = case_mask(?1) WHERE ws_id = ?2 AND parent_id = ?3 AND folded_name = ?4",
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
                // A successful rename would rebind the open source to another link.
                return Err(OpsError::NameCollision);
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
            execute_cached(
                &tx,
                "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
                params![self.ws_id as i64, dst_parent as i64, dst_fold.as_slice()],
            )
            .map_err(map_sql)?;
            if self.store.link_format && crate::links::linked(&tx, self.ws_id, dst_id).map_err(map_sql)? {
                replaced_id = None; // preserve the other names and dirty metadata
            } else {
                if let Some(old_row) = load_inode(&tx, self.ws_id, dst_id).map_err(map_err)? {
                    if old_row.storage_mode == STORAGE_CHUNKS && !old_row.manifest.is_empty() {
                        deleted_chunks = release_manifest_chunks(&tx, &old_row.manifest).map_err(map_err)?;
                    } else if old_row.storage_mode == STORAGE_OVERLAY {
                        replaced_overlay_file = Some(dst_id);
                    }
                }
                execute_cached(
                    &tx,
                    "DELETE FROM inodes WHERE ws_id = ?1 AND inode_id = ?2",
                    params![self.ws_id as i64, dst_id as i64],
                )
                .map_err(map_sql)?;
            }
        }

        execute_cached(
            &tx,
            "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
            params![self.ws_id as i64, src_parent as i64, src_fold.as_slice()],
        )
        .map_err(map_sql)?;
        execute_cached(
            &tx,
            "INSERT INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
             VALUES (?1, ?2, ?3, case_mask(?4), ?5, ?6)",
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
                execute_cached(
                    &tx,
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
                execute_cached(
                    &tx,
                    "UPDATE inodes SET changed_ns = ?1, pinned_overlay = ?2 WHERE ws_id = ?3 AND inode_id = ?4",
                    params![ts, i64::from(pinned), self.ws_id as i64, src_id as i64],
                )
                .map_err(map_sql)?;
            }
        } else if let Some(d) = src_dirty {
            execute_cached(
                &tx,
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

    fn managed_links(&self) -> bool {
        self.store.link_format
    }

    #[cfg(all(windows, feature = "bench-unity-db"))]
    fn check_delete(&self, id: u64) -> OpsResult<()> {
        self.check_unity_mutation(id)
    }

    fn remove_at(&self, parent: u64, name: &[u8], expected_id: u64) -> OpsResult<()> {
        self.unlink_name(parent, name, expected_id, false)
    }

    fn unlink_open(&self, parent: u64, name: &[u8], id: u64) -> OpsResult<()> {
        self.unlink_name(parent, name, id, true)
    }

    fn finish_unlink(&self, id: u64) -> OpsResult<()> {
        let _lock = self.store.lock_inode(self.ws_id, id);
        if crate::links::reap(&self.store, self.ws_id, id).map_err(map_err)? {
            self.clear_dirty(id);
        }
        Ok(())
    }

    fn flush(&self) -> OpsResult<()> {
        self.sync_payloads().map_err(map_err)?;
        self.flush_all_dirty()?;
        self.sync_wal()
    }

    fn flush_file(&self, file_id: u64) -> OpsResult<()> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.projected(file_id).is_some() {
            self.sync_unity(true).map_err(map_err)?;
            return self.sync_wal();
        }
        let _lock = self.store.lock_inode(self.ws_id, file_id);
        self.store.overlay().sync_data(self.ws_id, file_id).map_err(map_err)?;
        self.flush_dirty_inode(file_id)?;
        self.sync_wal()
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
            let conn = crate::meta::open_guarded_connection(
                &self.store.root().join(crate::meta::META_FILE),
            ).map_err(map_err)?;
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
        let mut pending = false;
        if !(try_idle_truncate && wal_checkpoint_truncate_complete(conn)) {
            let (busy, log, checkpointed) = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
            }).map_err(|e| map_err(e.into()))?;
            pending = busy != 0 || log != checkpointed;
            if log >= WAL_TRUNCATE_THRESHOLD_FRAMES {
                // Stage 2: Briefly wait for in-flight readers/writers so SQLite resets the WAL
                // back to frame 1 and truncates it, preventing unbounded SHM hash-table growth.
                let _ = conn.busy_timeout(std::time::Duration::from_millis(200));
                let truncated = wal_checkpoint_truncate_complete(conn);
                let _ = conn.busy_timeout(std::time::Duration::from_millis(20));
                pending = !truncated;
                if !truncated && log >= 32_768 && (tick == 1 || tick % 10 == 0) {
                    eprintln!(
                        "[dedupfs] warning: WAL checkpoint falling behind (busy={busy}, log={log} frames, checkpointed={checkpointed} frames)"
                    );
                }
            }
        }
        self.checkpoint_pending.store(pending, Ordering::Relaxed);
        Ok(())
    }

    fn lookup_info(&self, path: &Path<'_>) -> OpsResult<NodeInfo> {
        let mut db = DbConn::lazy(&self.ro_pool);
        let child_id = match self.walk_parent(&mut db, path, None)? {
            None => ROOT_INODE,
            Some((parent_id, _, leaf_fold)) => {
                let Some(cid) = self.lookup_child_map(&mut db, parent_id, leaf_fold, |id, _, _| id)?
                else {
                    return Err(OpsError::NotFound);
                };
                cid
            }
        };
        self.read_info(&mut db, child_id, false)
    }

    fn lookup_child_info(&self, parent_id: u64, name: &[u8]) -> OpsResult<(Vec<u8>, NodeInfo)> {
        let mut db = DbConn::lazy(&self.ro_pool);
        let folded = fold_bytes(name);
        let Some((child_id, _, stored_name)) =
            self.lookup_child_cached(&mut db, parent_id, &folded)?
        else {
            return Err(OpsError::NotFound);
        };
        Ok((stored_name, self.read_info(&mut db, child_id, false)?))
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
            let resolved = match self.walk_parent(&mut db, path, None) {
                Ok(None) => Some((ROOT_INODE, KIND_DIR, ROOT_INODE, Vec::new())),
                Ok(Some((parent_id, _, leaf_fold))) => self
                    .lookup_child_cached(&mut db, parent_id, leaf_fold)?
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
                let info = self.read_info(&mut db, child_id, kind == KIND_FILE)?;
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
            let mut prefix = String::with_capacity(path.display().len());
            let resolved = match self.walk_parent(&mut db, path, Some(&mut prefix)) {
                Ok(None) => {
                    prefix.push('\\');
                    Some((ROOT_INODE, KIND_DIR, ROOT_INODE, Vec::new(), prefix))
                }
                Ok(Some((parent_id, _, leaf_fold))) => self
                    .lookup_child_cached(&mut db, parent_id, leaf_fold)?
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
                let info = self.read_info(&mut db, child_id, kind == KIND_FILE)?;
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
            let mut prefix = String::with_capacity(path.display().len());
            match self.walk_parent(&mut db, path, Some(&mut prefix)) {
                Ok(Some(_)) => {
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
        if let Some(r) = self.resident_dir(dir_id) {
            let result = r.listing(dir_id, |id| self.get_info(id));
            if r.directory(dir_id) {
                return result;
            }
        }
        if self.resident.is_some() {
            io::DIR_FALLBACK.add(1);
        }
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
            let mut repaired = false;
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
            for (index, (u16_name, child_id)) in names.iter().enumerate() {
                let get = || self.store.listed_inode(self.ws_id, *child_id, cached_to_node_info);
                let info = if let Some(info) = get() {
                    info
                } else {
                    if repaired || !self.repair_listing(dir_id, &names, index)? {
                        break;
                    }
                    repaired = true;
                    let Some(info) = get() else { break };
                    info
                };
                out.push((Arc::clone(u16_name), info));
            }
            if out.len() == names.len() + usize::from(dir_id != ROOT_INODE) * 2 {
                #[cfg(all(windows, feature = "bench-unity-db"))]
                self.present_listing(dir_id, &mut out)?;
                return Ok(Arc::new(out));
            }
        }

        let items = self.read_dir_inner(dir_id, false, |name| {
            let wide: Vec<u16> = String::from_utf8_lossy(name).encode_utf16().collect();
            Arc::<[u16]>::from(wide)
        })?;
        let mut children: Vec<_> = items.into_iter().map(|(name, _, info)| (name, info)).collect();
        #[cfg(all(windows, feature = "bench-unity-db"))]
        self.present_listing(dir_id, &mut children)?;
        children.sort_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));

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
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.unity.as_ref().is_some_and(|p| p.library == dir_id) {
            return Ok(None);
        }
        if let Some(r) = self.resident_dir(dir_id) {
            let result = r.first_page(dir_id, out, |id| self.get_info(id));
            if r.directory(dir_id) {
                return result;
            }
            out.reset();
        }
        const DOT: [u16; 1] = [b'.' as u16];
        const DOTDOT: [u16; 2] = [b'.' as u16, b'.' as u16];

        let cached_names = {
            let guard = self.dentry_shard(dir_id).read().unwrap();
            guard.get(dir_id).and_then(|dir| dir.sorted_names.clone())
        };
        let Some(names) = cached_names else {
            return Ok(None);
        };
        // A guaranteed multi-page query needs a stable snapshot from page one.
        if !out.can_fit_records(names.len()) {
            return Ok(None);
        }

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
            let Some(info) = self.store.listed_inode(self.ws_id, *child_id, cached_to_node_info) else {
                out.reset();
                return Ok(None);
            };
            if let Ok(record) = fs_winfsp::file_info::file_info(&info) {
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
                    .load_inode_cached(&mut DbConn::Borrowed(&conn), ROOT_INODE, false)?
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
                    .load_inode_cached(&mut DbConn::Borrowed(&conn), child_id, false)?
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
        execute_cached(
            &tx,
            "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, dirty_since_ns, pinned_overlay)
             VALUES (?1, ?2, ?3, 0, 0, ?4, ?4, ?4, ?4, ?5, 0, 0)",
            params![
                self.ws_id as i64,
                inode_id as i64,
                i64::from(KIND_DIR),
                ts,
                i64::from(STORAGE_CHUNKS),
            ],
        )
        .map_err(map_sql)?;
        execute_cached(
            &tx,
            "INSERT INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
             VALUES (?1, ?2, ?3, case_mask(?4), ?5, ?6)",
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
                inline_chunk_id: 0,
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
    /// Inode ids come from the same counter as `alloc_inode`, so the reserved window stays
    /// authoritative and ids are never double-allocated against a live mount.
    pub fn copy_tree(
        &self,
        src: &str,
        dst: &str,
        opts: crate::copy::CopyOptions,
    ) -> crate::Result<crate::copy::CopySummary> {
        let paths = Paths::Text { src, dst, default_ws: Some(&self.ws_name) };
        self.copy_dispatch(paths, opts, None)
    }

    pub fn copy_tree_with_progress(
        &self,
        src: &str,
        dst: &str,
        opts: crate::copy::CopyOptions,
        report: impl FnMut(CopyProgress) + Send,
    ) -> crate::Result<crate::copy::CopySummary> {
        let paths = Paths::Text { src, dst, default_ws: Some(&self.ws_name) };
        CopyCounters::run(|c| self.copy_dispatch(paths, opts, Some(c)), report)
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
        self.copy_dispatch(Paths::Bytes { src, dst, ws_id: self.ws_id }, opts, None)
    }

    pub(crate) fn copy_bytes_with_progress(
        &self,
        src: &[u8],
        dst: &[u8],
        opts: crate::copy::CopyOptions,
        report: impl FnMut(CopyProgress) + Send,
    ) -> OpsResult<CopyOutcome> {
        let paths = Paths::Bytes { src, dst, ws_id: self.ws_id };
        CopyCounters::run(|c| self.copy_dispatch(paths, opts, Some(c)), report)
            .map(CopyOutcome::from)
            .map_err(map_err)
    }

    fn copy_dispatch(
        &self,
        paths: Paths<'_>,
        opts: crate::copy::CopyOptions,
        counters: Option<&CopyCounters>,
    ) -> crate::Result<crate::copy::CopySummary> {
        #[cfg(all(windows, feature = "bench-unity-db"))]
        let _unity_files = self.unity_copy_guard(opts)?;
        // Buffered overlay sizes live only in RAM while this backend serves writes, so a source read
        // through `load_inode` would report a stale `size`. Flush first: `flush_all_dirty` takes
        // `lock_inode` -> `lock_meta` itself, so it must run before we take the write connection.
        self.flush_all_dirty()
            .map_err(|e| crate::Error::Other(format!("{e:?}")))?;
        let mut conn = self.store.lock_meta();
        let tx = begin_write_tx(&mut conn)?;
        let mut alloc = |tx: &rusqlite::Connection, ws_id: u64| {
            if ws_id == self.ws_id {
                // The writer lock covers the entire tree. Persist its high-water mark
                // once, without publishing an uncommitted reservation to later writers.
                Ok(self.next_inode.fetch_add(1, Ordering::Relaxed))
            } else {
                crate::copy::sql_alloc(tx, ws_id)
            }
        };
        let (summary, inv) =
            crate::copy::copy_reporting(&self.store, &tx, paths, opts, &mut alloc, counters)?;
        if inv.dst_ws_id == self.ws_id {
            let next = self.next_inode.load(Ordering::Relaxed);
            if next > self.reserved_inode_end.load(Ordering::Relaxed) {
                tx.execute(
                    "UPDATE workspaces SET next_inode = MAX(next_inode, ?1) WHERE ws_id = ?2",
                    params![next as i64, self.ws_id as i64],
                )?;
            }
        }
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.unity.is_some() {
            self.finish_unity_copy(&tx, &inv)?;
        }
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
        self.remove_tree_inner(rel_path, is_open, |_, _, _| {})
    }

    pub fn remove_tree_with_progress(
        &self,
        rel_path: &str,
        is_open: impl Fn(u64) -> bool,
        mut report: impl FnMut(RemoveProgress) + Send,
    ) -> crate::Result<RemoveSummary> {
        // Never perform pipe or GUI I/O on the thread holding the SQLite writer lock.
        std::thread::scope(|scope| {
            let (send, recv) = std::sync::mpsc::channel();
            scope.spawn(move || {
                for sample in recv {
                    report(sample);
                }
            });
            let mut last = std::time::Instant::now();
            self.remove_tree_inner(rel_path, is_open, move |phase, done, total| {
                if done == 0 || done == total || (done % 256 == 0 && last.elapsed().as_millis() >= 100) {
                    let _ = send.send(RemoveProgress { phase, done, total });
                    last = std::time::Instant::now();
                }
            })
        })
    }

    fn remove_tree_inner(
        &self,
        rel_path: &str,
        is_open: impl Fn(u64) -> bool,
        mut progress: impl FnMut(RemovePhase, usize, usize),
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
        #[cfg(all(windows, feature = "bench-unity-db"))]
        if self.unity_protected(target_id) || self.unity_name(parent_id, &target_folded) {
            return Err(Error::InvalidInput("cannot remove a projected Unity DB or its ancestors".into()));
        }

        struct NodeToDelete {
            inode_id: u64,
            kind: u8,
            size: u64,
            storage_mode: u8,
            manifest: Vec<u8>,
        }

        progress(RemovePhase::Scan, 0, 0);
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
                 LEFT JOIN inode_payloads i ON i.ws_id = ?1 AND i.inode_id = t.inode_id",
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
                progress(RemovePhase::Scan, nodes.len(), 0);
            }
        } else {
            let (size, storage_mode, manifest): (i64, i64, Vec<u8>) = tx.query_row(
                "SELECT size, storage_mode, manifest FROM inode_payloads WHERE ws_id = ?1 AND inode_id = ?2",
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

        progress(RemovePhase::Scan, nodes.len(), nodes.len());
        let open_count = nodes.iter().filter(|n| is_open(n.inode_id)).count();
        if open_count > 0 {
            return Err(Error::Other(format!(
                "目标内有 {open_count} 个文件或目录正被其他程序打开占用，请先关闭占用程序后再删除"
            )));
        }

        let dir_inodes: Vec<_> = nodes.iter().filter(|n| n.kind == KIND_DIR)
            .map(|n| n.inode_id).collect();
        progress(RemovePhase::Directories, 0, dir_inodes.len() + 1);
        tx.execute(
            "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
            params![self.ws_id as i64, parent_id as i64, target_folded.as_slice()],
        )?;
        progress(RemovePhase::Directories, 1, dir_inodes.len() + 1);

        {
            let mut del_dentry_stmt =
                tx.prepare_cached("DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2")?;
            for (index, &dir_id) in dir_inodes.iter().enumerate() {
                del_dentry_stmt.execute(params![self.ws_id as i64, dir_id as i64])?;
                progress(RemovePhase::Directories, index + 2, dir_inodes.len() + 1);
            }
        }

        let mut summary = RemoveSummary::default();
        let mut chunk_decs = std::collections::BTreeMap::<i64, u64>::new();
        let mut seen = std::collections::HashSet::new();
        let mut overlay_inodes: Vec<u64> = Vec::new();
        let mut all_inodes: Vec<u64> = Vec::with_capacity(nodes.len());

        progress(RemovePhase::References, 0, nodes.len());
        for (index, n) in nodes.iter().enumerate() {
            if n.kind == KIND_DIR {
                summary.dirs += 1;
                all_inodes.push(n.inode_id);
            } else {
                summary.files += 1;
                summary.bytes = summary.bytes.saturating_add(n.size);
                if self.store.link_format && (!seen.insert(n.inode_id)
                    || crate::links::linked(&tx, self.ws_id, n.inode_id)?) {
                    progress(RemovePhase::References, index + 1, nodes.len());
                    continue;
                }
                all_inodes.push(n.inode_id);
                if n.storage_mode == STORAGE_OVERLAY {
                    summary.overlay_files += 1;
                    summary.overlay_bytes = summary.overlay_bytes.saturating_add(n.size);
                    overlay_inodes.push(n.inode_id);
                } else if !n.manifest.is_empty() {
                    let entries = decode_manifest(&n.manifest)?;
                    for entry in entries {
                        *chunk_decs.entry(entry.id).or_default() += 1;
                    }
                }
            }
            progress(RemovePhase::References, index + 1, nodes.len());
        }

        let mut deleted_chunks: Vec<i64> = Vec::new();
        let chunk_total = chunk_decs.len();
        progress(RemovePhase::Chunks, 0, chunk_total);
        {
            // A surviving shared chunk needs no hash lookup or Pack accounting.
            let mut shared = tx.prepare_cached(
                "UPDATE chunks SET refcount = refcount - ?1 WHERE chunk_id = ?2 AND refcount > ?1",
            )?;
            for (index, (id, dec)) in chunk_decs.into_iter().enumerate() {
                if shared.execute(params![dec as i64, id])? == 0 {
                    let hash = crate::meta::chunk_hash(&tx, id)?;
                    if let Some(deleted) = decrement_chunk_refs(&tx, &hash, dec)? {
                        deleted_chunks.push(deleted);
                    }
                }
                progress(RemovePhase::Chunks, index + 1, chunk_total);
            }
        }
        summary.released_chunks = deleted_chunks.len() as u64;

        {
            // Copies tend to allocate consecutive IDs. Only coalesce exact runs
            // after excluding surviving aliases, never bridge a gap in the set.
            all_inodes.sort_unstable();
            let mut single =
                tx.prepare_cached("DELETE FROM inodes WHERE ws_id = ?1 AND inode_id = ?2")?;
            let mut range = tx.prepare_cached(
                "DELETE FROM inodes WHERE ws_id = ?1 AND inode_id BETWEEN ?2 AND ?3",
            )?;
            progress(RemovePhase::Inodes, 0, all_inodes.len());
            let mut start = 0;
            while start < all_inodes.len() {
                let first = all_inodes[start] as i64;
                let mut end = start + 1;
                while end < all_inodes.len()
                    && end - start < 1024
                    && (all_inodes[end - 1] as i64).checked_add(1) == Some(all_inodes[end] as i64)
                {
                    end += 1;
                }
                if end == start + 1 {
                    single.execute(params![self.ws_id as i64, first])?;
                } else {
                    range.execute(params![self.ws_id as i64, first, all_inodes[end - 1] as i64])?;
                }
                progress(RemovePhase::Inodes, end, all_inodes.len());
                start = end;
            }
        }

        let ts = now_ns();
        tx.execute(
            "UPDATE inodes SET written_ns = ?1, changed_ns = ?1 WHERE ws_id = ?2 AND inode_id = ?3",
            params![ts, self.ws_id as i64, parent_id as i64],
        )?;

        progress(RemovePhase::Commit, 0, 0);
        tx.commit()?;
        drop(conn);

        let cleanup = dir_inodes.len() + all_inodes.len() + overlay_inodes.len();
        progress(RemovePhase::Cleanup, 0, cleanup);
        self.touch_dir_cache(parent_id, ts);
        self.store.invalidate_chunk_locs(&deleted_chunks);
        self.invalidate_dentry(parent_id, &target_folded);
        for (index, &dir_id) in dir_inodes.iter().enumerate() {
            self.evict_dir_cache(dir_id);
            progress(RemovePhase::Cleanup, index + 1, cleanup);
        }
        for (index, &inode_id) in all_inodes.iter().enumerate() {
            self.clear_dirty(inode_id);
            self.store.invalidate_inode(self.ws_id, inode_id);
            progress(RemovePhase::Cleanup, dir_inodes.len() + index + 1, cleanup);
        }
        for (index, inode_id) in overlay_inodes.into_iter().enumerate() {
            let _ = self.store.overlay().remove_file(self.ws_id, inode_id);
            progress(RemovePhase::Cleanup, dir_inodes.len() + all_inodes.len() + index + 1, cleanup);
        }

        Ok(summary)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovePhase {
    Scan, Directories, References, Chunks, Inodes, Commit, Cleanup, Legacy,
}

/// Each phase counts its own work. Zero total means no denominator is available.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct RemoveProgress {
    pub phase: RemovePhase,
    pub done: usize,
    pub total: usize,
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
