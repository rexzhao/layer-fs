//! High-level `DedupStore`: init, open, parallel import, instant CoW clone, background
//! cold-file deduplication, pack GC, and store statistics.

use crate::chunker::{
    blake3_hash, chunk_bytes, chunk_reader, compress_chunk, Codec, Hash32, Hash32BuildHasher,
};
use crate::error::{Error, Result};
use crate::filter::CompiledFilter;
use crate::meta::{
    begin_write_tx, cancel_pending_chunk_release, chunk_hash, create_empty_workspace,
    decode_manifest, encode_manifest, enqueue_pending_chunk_release, find_workspace_id,
    get_healthy_chunk_loc, is_hot_db_name, load_inode, next_pack_id, now_ns, open_meta_connection,
    open_readonly_meta_connection, release_manifest_chunks, replay_pending_chunk_releases,
    store_manifest, upsert_chunk_ref, upsert_pack_updates, ChunkRef, InodeRow, ManifestEntry,
    StoreConfig, StoreStats, WorkspaceInfo, KIND_DIR, KIND_FILE, ROOT_INODE, STORAGE_CHUNKS,
    STORAGE_OVERLAY,
};
use crate::overlay::OverlayStore;
use crate::pack::{ChunkLoc, PackStore, DEFAULT_CACHE_BYTES, RECORD_HEADER_BYTES};
use fs_semantics::name::fold_bytes;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub(crate) mod auto_gc;
#[cfg(test)]
mod gc_tests;

const INODE_LOCK_STRIPES: usize = 1024;
const KNOWN_SHARDS: usize = 64;
const META_CACHE_SHARDS: usize = 16;
const CHUNK_LOC_CACHE_PER_SHARD: usize = 32_768; // 524k total (~32 MiB)
const INODE_CACHE_PER_SHARD: usize = 65_536; // 1,048k total (~100 MiB, fits entire Unity Assets/)
const IN_MEMORY_IMPORT_LIMIT: u64 = 256 * 1024;
const IMPORT_COMMIT_BATCH: usize = 2048;
const IMPORT_COMMIT_MAX_BYTES: u64 = 4 * 1024 * 1024;
const IMPORT_INFLIGHT_BYTE_BUDGET: usize = 4 * 1024 * 1024;
const DEDUP_MAX_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Cached inode metadata + pre-decoded chunk manifest + chunk start offsets held in RAM for
/// sub-microsecond `get_info` and O(log N) `read` dispatch without hitting SQLite.
#[derive(Clone, Debug)]
pub struct CachedInode {
    pub inode_id: u64,
    pub kind: u8,
    pub size: u64,
    pub attributes: u32,
    pub created_ns: i64,
    pub accessed_ns: i64,
    pub written_ns: i64,
    pub changed_ns: i64,
    pub storage_mode: u8,
    pub inline_chunk_id: i64,
    /// Decoded chunk manifest (`None` for metadata-only opens, Stat and directory prefetch).
    pub entries: Option<Arc<[ChunkRef]>>,
    /// Prefix-sum byte start offsets for each entry in `entries` (enables O(log N) binary search).
    pub chunk_offsets: Option<Arc<[u64]>>,
    /// `true` when this inode has buffered `(size, written_ns)` writes not yet committed to SQLite.
    /// Dirty entries are never evicted by CLOCK and never overwritten by stale `read_dir` snapshots.
    pub dirty: bool,
}

impl CachedInode {
    pub fn build_offsets(entries: &[ChunkRef]) -> Arc<[u64]> {
        let mut offsets = Vec::with_capacity(entries.len());
        let mut cur = 0u64;
        for e in entries {
            offsets.push(cur);
            cur += u64::from(e.raw_len);
        }
        Arc::from(offsets.into_boxed_slice())
    }

    pub fn from_row(row: &InodeRow) -> Result<Self> {
        let (inline_chunk_id, entries, chunk_offsets) =
            if row.manifest.len() == crate::meta::MANIFEST_ENTRY_BYTES {
                let chunk = ChunkRef::decode(&row.manifest)?;
                if u64::from(chunk.raw_len) != row.size {
                    return Err(Error::Corrupt("inline chunk size mismatch".into()));
                }
                (chunk.id, None, None)
            } else if row.manifest.is_empty() {
                (0, None, None)
            } else {
                let decoded = decode_manifest(&row.manifest)?;
                let offsets = Self::build_offsets(&decoded);
                (0, Some(Arc::from(decoded)), Some(offsets))
            };
        Ok(Self {
            inode_id: row.inode_id,
            kind: row.kind,
            size: row.size,
            attributes: row.attributes,
            created_ns: row.created_ns,
            accessed_ns: row.accessed_ns,
            written_ns: row.written_ns,
            changed_ns: row.changed_ns,
            storage_mode: row.storage_mode,
            inline_chunk_id,
            entries,
            chunk_offsets,
            dirty: false,
        })
    }
}

/// Live progress snapshot reported during `import_dir` / `import_dir_update`.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct ImportProgress {
    pub pipeline: crate::Pipeline,
    pub files: u64,
    pub unchanged_files: u64,
    pub updated_files: u64,
    pub removed_entries: u64,
    pub excluded_entries: u64,
    pub dirs: u64,
    pub logical_bytes: u64,
    pub new_unique_bytes: u64,
    pub stored_bytes: u64,
    pub overlay_pinned_files: u64,
    pub errors: u64,
}

/// Summary returned by `import_dir` / `import_dir_update`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ImportSummary {
    pub workspace: String,
    pub ws_id: u64,
    pub files: u64,
    pub unchanged_files: u64,
    pub updated_files: u64,
    pub removed_entries: u64,
    pub excluded_entries: u64,
    pub dirs: u64,
    pub logical_bytes: u64,
    pub new_unique_chunks: u64,
    pub new_unique_bytes: u64,
    pub stored_bytes: u64,
    pub overlay_pinned_files: u64,
    pub errors: u64,
    pub elapsed_secs: f64,
}

/// Summary returned by `dedup_workspace`.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DedupSummary {
    pub scanned: u64,
    pub candidate_scan_us: u64,
    pub commit_wait_us: u64,
    pub deduped_files: u64,
    pub skipped_busy: u64,
    pub skipped_changed: u64,
    pub skipped_filtered: u64,
    pub raw_bytes: u64,
    pub new_unique_bytes: u64,
    pub stored_bytes: u64,
    pub reclaimed_overlay_bytes: u64,
}

/// Summary returned by `gc`.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct GcSummary {
    pub deleted_empty_packs: u64,
    pub compacted_packs: u64,
    pub moved_chunks: u64,
    pub reclaimed_disk_bytes: u64,
    pub skipped_corrupt_packs: u64,
}

/// Validate both names before joining an untrusted GUI request to a mounted path.
pub fn rename_destination(source: &str, name: &str) -> Result<String> {
    // IPC accepts a store-relative listing key and exactly one new component.
    let valid = |part: &str| {
        !matches!(part, "" | "." | "..")
            && !part.contains(['/', '\\'])
            && fs_windows::path::normalize(&format!(r"\{part}")).is_ok()
            && !matches!(
                part.split('.')
                    .next()
                    .unwrap()
                    .trim_end()
                    .to_ascii_uppercase()
                    .as_str(),
                "CONIN$" | "CONOUT$" | "COM¹" | "COM²" | "COM³" | "LPT¹" | "LPT²" | "LPT³"
            )
    };
    if !valid(name) || !source.split('/').all(valid) {
        return Err(Error::InvalidInput("名称无效，请检查 Windows 保留名、特殊字符、长度和末尾空格或句点".into()));
    }
    Ok(match source.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{name}"),
        None => name.to_owned(),
    })
}

/// One directory entry returned by read-only store browsing.
#[derive(Clone, Debug, serde::Serialize)]
pub struct StoreDirEntry {
    // String avoids losing precision in the WebView for 64-bit file IDs.
    pub inode: String,
    pub vcs_candidate: bool,
    pub name: String,
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub storage_mode: u8,
    pub modified_ns: i64,
}

/// Aggregate file/directory/byte summary for one subtree inside a workspace.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct SubtreeSummary {
    /// The directory count below excludes the selected root.
    pub root_is_dir: bool,
    pub files: u64,
    pub dirs: u64,
    pub logical_bytes: u64,
    pub overlay_files: u64,
    pub overlay_bytes: u64,
}

/// Summary returned by `fsck` / `fsck_with_options`.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct FsckSummary {
    pub files_scanned: u64,
    pub chunk_refs_counted: u64,
    pub total_chunks: u64,
    pub missing_chunks: u64,
    pub mismatched_refcounts: u64,
    pub orphan_chunks: u64,
    pub pack_accounting_diffs: u64,
    pub pack_accounting_fixed: u64,
    pub verified_chunks: u64,
    pub corrupt_chunks: u64,
    pub fixed: bool,
}

/// Sharded in-memory set of **already committed** 32-byte chunk hashes for lock-free fast-path
/// dedup during parallel `import_dir`.
///
/// Only the single-threaded committer inserts into `KnownChunks` AFTER a SQLite batch commits,
/// guaranteeing workers never skip a chunk whose writer batch hasn't committed yet (or failed).
struct KnownChunks {
    shards: Vec<RwLock<HashSet<Hash32, Hash32BuildHasher>>>,
}

impl KnownChunks {
    fn load(conn: &Connection) -> Result<Self> {
        let mut shards: Vec<RwLock<HashSet<Hash32, Hash32BuildHasher>>> = (0..KNOWN_SHARDS)
            .map(|_| RwLock::new(HashSet::with_hasher(Hash32BuildHasher::default())))
            .collect();
        let mut stmt = conn.prepare("SELECT hash FROM chunks WHERE corrupt = 0")?;
        let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
        for row in rows {
            let bytes = row?;
            if bytes.len() == 32 {
                let h: Hash32 = bytes.try_into().unwrap();
                let idx = (h[0] as usize) & (KNOWN_SHARDS - 1);
                shards[idx].get_mut().unwrap().insert(h);
            }
        }
        Ok(Self { shards })
    }

    #[inline]
    fn contains(&self, hash: &Hash32) -> bool {
        let idx = (hash[0] as usize) & (KNOWN_SHARDS - 1);
        self.shards[idx].read().unwrap().contains(hash)
    }

    #[inline]
    fn insert_one(&self, hash: Hash32) {
        let idx = (hash[0] as usize) & (KNOWN_SHARDS - 1);
        self.shards[idx].write().unwrap().insert(hash);
    }
}

/// O(evicted) CLOCK shard backed by a dense `entries` array + `index` HashMap + rotating `cursor` (Q4).
/// Direct array indexing + `swap_remove` eliminates `HashMap::iter().skip(start)` O(N) stalls.
struct ClockShard<K, V, S = std::collections::hash_map::RandomState> {
    entries: Vec<(K, V, AtomicBool)>,
    index: HashMap<K, usize, S>,
    cursor: usize,
}

impl<K: Eq + std::hash::Hash + Copy, V, S: std::hash::BuildHasher> ClockShard<K, V, S> {
    #[inline]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    fn get(&self, key: &K) -> Option<(&V, &AtomicBool)> {
        let &slot = self.index.get(key)?;
        let (_, val, ref_bit) = &self.entries[slot];
        Some((val, ref_bit))
    }

    #[inline]
    fn get_mut_val(&mut self, key: &K) -> Option<&mut V> {
        let &slot = self.index.get(key)?;
        Some(&mut self.entries[slot].1)
    }

    #[cfg(test)]
    #[inline]
    fn contains_key(&self, key: &K) -> bool {
        self.index.contains_key(key)
    }

    fn insert(&mut self, key: K, val: V) {
        self.insert_with_priority(key, val, true);
    }

    // Directory prefetch is probationary: a scan is not evidence of point-lookup demand.
    fn insert_with_priority(&mut self, key: K, val: V, referenced: bool) {
        if let Some(&slot) = self.index.get(&key) {
            self.entries[slot].1 = val;
            if referenced {
                self.entries[slot].2.store(true, Ordering::Relaxed);
            }
            return;
        }
        let slot = self.entries.len();
        self.entries.push((key, val, AtomicBool::new(referenced)));
        self.index.insert(key, slot);
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        let slot = self.index.remove(key)?;
        let (_, removed_val, _) = self.entries.swap_remove(slot);
        if slot < self.entries.len() {
            let moved_key = self.entries[slot].0;
            self.index.insert(moved_key, slot);
        }
        Some(removed_val)
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
        self.cursor = 0;
    }

    fn evict_slot(&mut self, idx: usize) {
        let evicted_key = self.entries[idx].0;
        self.index.remove(&evicted_key);
        self.entries.swap_remove(idx);
        if idx < self.entries.len() {
            let moved_key = self.entries[idx].0;
            self.index.insert(moved_key, idx);
            self.cursor = idx;
        } else {
            self.cursor = 0;
        }
    }
}

impl<K: Eq + std::hash::Hash + Copy, V> ClockShard<K, V> {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            cursor: 0,
        }
    }
}

type InodeCacheShard = RwLock<ClockShard<(u64, u64), Arc<CachedInode>>>;
type ChunkLocCacheShard = RwLock<ClockShard<i64, (Hash32, ChunkLoc)>>;

/// O(evicted) CLOCK partial eviction: scans directly from `shard.cursor` in the dense `entries`
/// array, clearing ref bits on hot entries and swap-removing ~25% cold entries in O(1) each.
fn clock_evict_quarter<K: Eq + std::hash::Hash + Copy, V, S: std::hash::BuildHasher>(
    shard: &mut ClockShard<K, V, S>,
    limit: usize,
) {
    let target_remove = (limit / 4).max(1);
    let mut removed = 0usize;
    let max_steps = shard.entries.len().saturating_mul(2).max(1);
    let mut steps = 0usize;
    while removed < target_remove && !shard.entries.is_empty() && steps < max_steps {
        steps += 1;
        let len = shard.entries.len();
        let idx = shard.cursor % len;
        if shard.entries[idx].2.swap(false, Ordering::Relaxed) {
            shard.cursor = (idx + 1) % len;
        } else {
            shard.evict_slot(idx);
            removed += 1;
        }
    }
}

/// O(evicted) CLOCK partial eviction for `inode_cache`: removes ~25% of clean entries,
/// never evicting `dirty == true` entries that carry authoritative unflushed metadata.
fn clock_evict_quarter_inodes(
    shard: &mut ClockShard<(u64, u64), Arc<CachedInode>>,
    limit: usize,
) {
    let target_remove = (limit / 4).max(1);
    let mut removed = 0usize;
    let max_steps = shard.entries.len().saturating_mul(2).max(1);
    let mut steps = 0usize;
    while removed < target_remove && !shard.entries.is_empty() && steps < max_steps {
        steps += 1;
        let len = shard.entries.len();
        let idx = shard.cursor % len;
        if shard.entries[idx].1.dirty || shard.entries[idx].2.swap(false, Ordering::Relaxed) {
            shard.cursor = (idx + 1) % len;
        } else {
            shard.evict_slot(idx);
            removed += 1;
        }
    }
}

struct ByteBudgetState {
    used: usize,
    cancelled: bool,
}

/// Byte-level backpressure semaphore bounding total in-flight chunk payload memory between
/// parallel import workers and the sequential pack committer, with RAII permits and cancellation.
struct ByteBudget {
    max: usize,
    state: Mutex<ByteBudgetState>,
    cvar: Condvar,
}

/// RAII permit returning reserved bytes to [`ByteBudget`] automatically on drop (including early
/// `?` returns, channel teardown, or panics).
struct BudgetPermit {
    budget: Arc<ByteBudget>,
    bytes: usize,
}

impl Drop for BudgetPermit {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let mut st = self.budget.state.lock().unwrap();
            st.used = st.used.saturating_sub(self.bytes);
            self.budget.cvar.notify_all();
        }
    }
}

/// RAII guard that cancels a [`ByteBudget`] when the owning stage exits abnormally (on error or
/// panic). Call [`Self::disarm`] right before a normal `Ok(())` exit so downstream stages finish
/// draining queued batches without being cancelled!
struct CancelOnExit {
    budget: Arc<ByteBudget>,
    armed: bool,
}

impl CancelOnExit {
    fn new(budget: Arc<ByteBudget>) -> Self {
        Self {
            budget,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnExit {
    fn drop(&mut self) {
        if self.armed {
            self.budget.cancel();
        }
    }
}

impl ByteBudget {
    fn new(max: usize) -> Self {
        Self {
            max: max.max(1),
            state: Mutex::new(ByteBudgetState {
                used: 0,
                cancelled: false,
            }),
            cvar: Condvar::new(),
        }
    }

    /// Acquires an RAII permit for `bytes`, returning `None` immediately if the pipeline was cancelled.
    fn acquire(self: &Arc<Self>, bytes: usize) -> Option<BudgetPermit> {
        let mut st = self.state.lock().unwrap();
        // Allow progress when `used == 0` even if a single chunk exceeds `max`.
        while !st.cancelled && st.used > 0 && st.used.saturating_add(bytes) > self.max {
            st = self.cvar.wait(st).unwrap();
        }
        if st.cancelled {
            return None;
        }
        st.used = st.used.saturating_add(bytes);
        Some(BudgetPermit {
            budget: Arc::clone(self),
            bytes,
        })
    }

    fn cancel(&self) {
        let mut st = self.state.lock().unwrap();
        st.cancelled = true;
        self.cvar.notify_all();
    }

    fn is_cancelled(&self) -> bool {
        self.state.lock().unwrap().cancelled
    }
}

/// Exclusive cross-process & intra-process guard serializing pack allocation, appends, GC, and
/// `fsck --fix` across independent `DedupStore` handles on the same store directory.
pub(crate) struct PackWriteGuard<'a> {
    store: &'a DedupStore,
    _lock_file: File,
}

impl Drop for PackWriteGuard<'_> {
    fn drop(&mut self) {
        // Flush and close any open active pack handle BEFORE releasing the OS file lock so
        // the next serialized writer can safely sync from SQLite and resume/roll packs.
        let _ = self.store.packs.writer().close_active();
    }
}

/// Holds the per-mount OS liveness lock file `<store>/mounts/mount-<pid>-<key>.lock` open for
/// the entire lifetime of a live `dedupfs mount` process.
///
/// On Windows, the lock file is opened with `FILE_SHARE_READ` only (no write/delete sharing), so
/// `fs::remove_file` from any other process fails immediately with `ERROR_SHARING_VIOLATION` while
/// the mount process is alive — even during the startup window before the named pipe is listening —
/// and automatically succeeds (cleaning up the stale file) as soon as the process exits or crashes.
pub(crate) struct MountLivenessGuard {
    file: Option<File>,
    path: PathBuf,
}

impl Drop for MountLivenessGuard {
    fn drop(&mut self) {
        // Close the OS handle FIRST so removing the lock file succeeds on Windows.
        self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}

/// Shared deduplicating store handle (metadata SQLite + external pack pool + local sparse overlay).
pub struct DedupStore {
    root: PathBuf,
    config: StoreConfig,
    no_dedup_filter: CompiledFilter,
    meta_path: PathBuf,
    meta: Mutex<Connection>,
    packs: PackStore,
    overlay: OverlayStore,
    inode_locks: Vec<RwLock<()>>,
    chunk_loc_cache: Vec<ChunkLocCacheShard>,
    inode_cache: Vec<InodeCacheShard>,
    pub(crate) resident: bool,
    pub(crate) link_format: bool,
    pub(crate) gc_readers: Option<auto_gc::Readers>,
    _writer_guard: std::fs::File,
}

impl DedupStore {
    /// Initializes a brand-new dedup store directory.
    pub fn init(dir: impl AsRef<Path>, config: StoreConfig) -> Result<Arc<Self>> {
        let root = dir.as_ref().to_path_buf();
        let config_path = root.join("store.json");
        let meta_path = root.join(crate::meta::META_FILE);
        if config_path.exists()
            || meta_path.exists()
            || root.join("meta.sqlite").exists()
            || root.join(crate::migrate::BACKUP).try_exists()?
        {
            return Err(Error::AlreadyExists(format!(
                "dedup store already exists at {}",
                root.display()
            )));
        }
        fs::create_dir_all(root.join("packs"))?;
        fs::create_dir_all(root.join("overlay"))?;
        fs::create_dir_all(root.join("mounts"))?;

        let json = crate::meta::config_json(&config)?;
        crate::meta::init_meta(&meta_path)?;
        fs::write(&config_path, json)?;
        Self::open_with_cache(root, DEFAULT_CACHE_BYTES)
    }

    /// Opens an existing dedup store with the default decoded chunk cache (256 MiB).
    pub fn open(dir: impl AsRef<Path>) -> Result<Arc<Self>> {
        Self::open_with_cache(dir, DEFAULT_CACHE_BYTES)
    }

    /// Opens an existing dedup store with a custom decoded chunk cache size.
    pub fn open_with_cache(dir: impl AsRef<Path>, cache_bytes: usize) -> Result<Arc<Self>> {
        Self::open_inner(dir, cache_bytes, false, false, false)
    }

    pub(crate) fn open_for_mount(
        dir: impl AsRef<Path>,
        cache_bytes: usize,
        resident: bool,
        auto_gc: bool,
    ) -> Result<Arc<Self>> {
        Self::open_inner(dir, cache_bytes, resident, true, auto_gc)
    }

    fn open_inner(
        dir: impl AsRef<Path>,
        cache_bytes: usize,
        resident: bool,
        mounting: bool,
        auto_gc: bool,
    ) -> Result<Arc<Self>> {
        let root = crate::meta::normalize_local_path(
            &fs::canonicalize(dir.as_ref()).unwrap_or_else(|_| dir.as_ref().to_path_buf()),
        );
        let config = Self::read_config(&root)?;
        let meta_path = root.join(crate::meta::META_FILE);
        let exclusive = resident || auto_gc;
        let mut guard = crate::meta::writer_guard(&root, exclusive)?;
        let mut conn = crate::meta::open_guarded_connection(&meta_path)?;
        let link_format = crate::links::enabled(&conn)?;
        // A second mount would have an independent kernel lock & name cache.
        // Upgrade under an exclusive lease, rechecking the DB across the gap.
        if mounting && link_format && !exclusive {
            drop(conn);
            drop(guard);
            guard = crate::meta::writer_guard(&root, true)?;
            conn = crate::meta::open_guarded_connection(&meta_path)?;
            if !crate::links::enabled(&conn)? {
                return Err(Error::InvalidInput("store changed during mount".into()));
            }
        }
        let next_id = next_pack_id(&conn)?;
        let packs = PackStore::open(
            root.join("packs"),
            config.pack_target_bytes,
            next_id,
            cache_bytes,
        )
        .with_verify_reads(config.verify_reads);
        #[cfg(pack_mmap)]
        let packs = if mounting && resident {
            packs.with_sealed_reads(&conn)
        } else {
            packs
        };
        let overlay = OverlayStore::new(root.join("overlay"));
        let inode_locks = (0..INODE_LOCK_STRIPES).map(|_| RwLock::new(())).collect();
        let chunk_loc_cache = (0..META_CACHE_SHARDS)
            .map(|_| RwLock::new(ClockShard::new()))
            .collect();
        let inode_cache = (0..META_CACHE_SHARDS)
            .map(|_| RwLock::new(ClockShard::new()))
            .collect();
        let no_dedup_filter = CompiledFilter::compile(&config.no_dedup);
        let store = Arc::new(Self {
            root,
            config,
            no_dedup_filter,
            meta_path,
            meta: Mutex::new(conn),
            packs,
            overlay,
            inode_locks,
            chunk_loc_cache,
            inode_cache,
            resident,
            link_format,
            gc_readers: auto_gc.then(auto_gc::Readers::default),
            _writer_guard: guard,
        });
        if link_format {
            crate::links::recover(&store)?;
        }
        // Recover any durable `pending_chunk_releases` / interrupted-import unsealed pack scrub
        // when idle. Log & defer transient I/O errors (e.g. another process holding a pack file
        // open exclusively) rather than failing `DedupStore::open()` (S1b).
        if let Err(err) = store.recover_pending_releases_if_idle() {
            eprintln!("[dedupfs] warning: startup recovery deferred: {err}");
        }
        Ok(store)
    }

    /// Updates `<store>/store.json` atomically via `mutate` and returns the saved config.
    pub fn update_config(
        dir: impl AsRef<Path>,
        mutate: impl FnOnce(&mut StoreConfig),
    ) -> Result<StoreConfig> {
        let root = crate::meta::normalize_local_path(
            &fs::canonicalize(dir.as_ref()).unwrap_or_else(|_| dir.as_ref().to_path_buf()),
        );
        let config_path = root.join("store.json");
        let mut config = Self::read_config(&root)?;
        let _guard = crate::meta::writer_guard(&root, false)?;
        open_readonly_meta_connection(&root.join(crate::meta::META_FILE))?;
        crate::migrate::before_write(&root)?;
        mutate(&mut config);
        let json = crate::meta::config_json(&config)?;
        let tmp_path = root.join("store.json.tmp");
        fs::write(&tmp_path, json)?;
        fs::rename(&tmp_path, &config_path)?;
        Ok(config)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config(&self) -> &StoreConfig {
        &self.config
    }

    pub fn meta_path(&self) -> &Path {
        &self.meta_path
    }

    pub fn packs(&self) -> &PackStore {
        &self.packs
    }

    pub fn overlay(&self) -> &OverlayStore {
        &self.overlay
    }

    /// Acquires an exclusive per-inode stripe lock (mutations, CoW, background dedup).
    pub fn lock_inode(&self, ws_id: u64, inode_id: u64) -> std::sync::RwLockWriteGuard<'_, ()> {
        let idx = ((ws_id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ inode_id) as usize)
            & (INODE_LOCK_STRIPES - 1);
        self.inode_locks[idx].write().unwrap()
    }

    /// Acquires a shared per-inode stripe lock allowing concurrent reads of the same hot file
    /// (e.g. parallel WinFsp page-fault reads on Unity's `ArtifactDB` / `SourceAssetDB`).
    pub fn lock_inode_read(&self, ws_id: u64, inode_id: u64) -> std::sync::RwLockReadGuard<'_, ()> {
        let idx = ((ws_id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ inode_id) as usize)
            & (INODE_LOCK_STRIPES - 1);
        self.inode_locks[idx].read().unwrap()
    }

    /// Opens an additional WAL SQLite connection for concurrent workspace reads/writes.
    pub fn open_conn(&self) -> Result<Connection> {
        open_meta_connection(&self.meta_path)
    }

    // Point lookup in the existing per-workspace summary. Skip a busy writer.
    pub(crate) fn overlay_counts(&self, ws_id: u64) -> Option<(u64, u64)> {
        let conn = self.meta.try_lock().ok()?;
        conn.query_row(
            "SELECT overlay_files, overlay_bytes FROM workspace_stats WHERE ws_id = ?1",
            [ws_id as i64],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        ).ok()
    }

    /// Acquires the single shared SQLite write connection for this store so foreground workspace
    /// mutations and background `dedup`/`gc`/maintenance never contend on SQLite file write locks.
    ///
    /// Global lock order: `_pack_guard` -> `lock_inode` -> `lock_meta`.
    pub(crate) fn lock_meta(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.meta.lock().unwrap()
    }

    /// Opens a fast read-only WAL SQLite connection (`PRAGMA query_only = ON`, 4 GiB mmap).
    pub fn open_readonly_conn(&self) -> Result<Connection> {
        open_readonly_meta_connection(&self.meta_path)
    }

    /// Checks the sharded CLOCK RAM cache for a chunk's pack location without requiring a SQLite connection.
    #[inline]
    pub fn get_cached_chunk_loc(&self, id: i64) -> Option<(Hash32, ChunkLoc)> {
        let guard = self.chunk_loc_cache[id as usize & (META_CACHE_SHARDS - 1)]
            .read()
            .unwrap();
        let (loc, ref_bit) = guard.get(&id)?;
        if !ref_bit.load(Ordering::Relaxed) {
            ref_bit.store(true, Ordering::Relaxed);
        }
        Some(*loc)
    }

    pub fn resolve_chunk_loc(
        &self,
        conn: &Connection,
        id: i64,
    ) -> Result<Option<(Hash32, ChunkLoc)>> {
        if let Some(hit) = self.get_cached_chunk_loc(id) {
            return Ok(Some(hit));
        }
        let mut stmt = conn.prepare_cached(
            "SELECT hash, pack_id, offset, raw_len, stored_len, codec, corrupt
             FROM chunks WHERE chunk_id = ?1",
        )?;
        let row = stmt.query_row([id], |r| {
            Ok((
                r.get::<_, Hash32>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get::<_, bool>(6)?,
            ))
        }).optional()?;
        let Some((hash, pack_id, offset, raw_len, stored_len, codec, corrupt)) = row else {
            return Ok(None);
        };
        if corrupt {
            return Err(Error::Corrupt(format!("chunk {id} marked corrupt")));
        }
        let found = (
            hash,
            ChunkLoc {
                pack_id,
                offset,
                raw_len,
                stored_len,
                codec: Codec::from_u8(codec)?,
            },
        );
        let mut guard = self.chunk_loc_cache[id as usize & (META_CACHE_SHARDS - 1)]
            .write()
            .unwrap();
        if guard.len() >= CHUNK_LOC_CACHE_PER_SHARD {
            clock_evict_quarter(&mut guard, CHUNK_LOC_CACHE_PER_SHARD);
        }
        guard.insert(id, found);
        Ok(Some(found))
    }

    /// Reads a cached inode snapshot if present (shared read lock + lock-free CLOCK ref bit).
    pub fn get_cached_inode(&self, ws_id: u64, inode_id: u64) -> Option<Arc<CachedInode>> {
        let shard = ((ws_id ^ inode_id) as usize) & (META_CACHE_SHARDS - 1);
        let guard = self.inode_cache[shard].read().unwrap();
        let (inode, ref_bit) = guard.get(&(ws_id, inode_id))?;
        if !ref_bit.load(Ordering::Relaxed) {
            ref_bit.store(true, Ordering::Relaxed);
        }
        Some(Arc::clone(inode))
    }

    /// Copy just the listing fields. A sequential scan must not promote every prefetched
    /// file, nor bounce the reference count on each cached manifest.
    pub(crate) fn listed_inode<T>(
        &self,
        ws_id: u64,
        inode_id: u64,
        project: impl FnOnce(&CachedInode) -> T,
    ) -> Option<T> {
        let shard = ((ws_id ^ inode_id) as usize) & (META_CACHE_SHARDS - 1);
        let guard = self.inode_cache[shard].read().unwrap();
        let (inode, _) = guard.get(&(ws_id, inode_id))?;
        Some(project(inode))
    }

    /// A SQLite miss must not replace a concurrent write or manifest upgrade.
    pub(crate) fn cache_inode_if_absent(
        &self,
        ws_id: u64,
        inode: CachedInode,
    ) -> Arc<CachedInode> {
        let key = (ws_id, inode.inode_id);
        let shard = ((ws_id ^ inode.inode_id) as usize) & (META_CACHE_SHARDS - 1);
        let mut guard = self.inode_cache[shard].write().unwrap();
        if let Some((current, _)) = guard.get(&key) {
            return Arc::clone(current);
        }
        if guard.len() >= INODE_CACHE_PER_SHARD {
            clock_evict_quarter_inodes(&mut guard, INODE_CACHE_PER_SHARD);
        }
        let inode = Arc::new(inode);
        guard.insert(key, Arc::clone(&inode));
        inode
    }

    /// Stores an inode snapshot in the sharded CLOCK RAM cache.
    pub fn put_cached_inode(&self, ws_id: u64, inode: Arc<CachedInode>) {
        let shard = ((ws_id ^ inode.inode_id) as usize) & (META_CACHE_SHARDS - 1);
        let mut guard = self.inode_cache[shard].write().unwrap();
        let key = (ws_id, inode.inode_id);
        if guard.len() >= INODE_CACHE_PER_SHARD && guard.get(&key).is_none() {
            clock_evict_quarter_inodes(&mut guard, INODE_CACHE_PER_SHARD);
        }
        guard.insert(key, inode);
    }

    /// Marks a cached inode clean (`dirty = false`) once its buffered metadata has been committed
    /// to SQLite, leaving it dirty if a newer concurrent mutation updated any flushed field.
    pub fn clear_inode_dirty(
        &self,
        ws_id: u64,
        inode_id: u64,
        flushed_size: Option<u64>,
        flushed_attrs: Option<u32>,
        flushed_written: Option<i64>,
        flushed_changed: Option<i64>,
    ) {
        let shard = ((ws_id ^ inode_id) as usize) & (META_CACHE_SHARDS - 1);
        let mut guard = self.inode_cache[shard].write().unwrap();
        if let Some(prev) = guard.get_mut_val(&(ws_id, inode_id)) {
            if prev.dirty
                && flushed_size.is_none_or(|s| prev.size == s)
                && flushed_attrs.is_none_or(|a| prev.attributes == a)
                && flushed_written.is_none_or(|w| prev.written_ns == w)
                && flushed_changed.is_none_or(|c| prev.changed_ns == c)
            {
                let mut clean = (**prev).clone();
                clean.dirty = false;
                *prev = Arc::new(clean);
            }
        }
    }

    /// Updates `written_ns` and `changed_ns` of a cached inode in place (if present in RAM).
    /// Used when directory-entry mutations (`create`, `mkdir`, `remove`, `rename`, `copy`)
    /// advance a parent directory's mtime/ctime so readers (including Git's `core.untrackedCache`)
    /// observe the new timestamp immediately.
    pub fn update_cached_inode_mtime(&self, ws_id: u64, inode_id: u64, ts: i64) {
        let shard = ((ws_id ^ inode_id) as usize) & (META_CACHE_SHARDS - 1);
        let mut guard = self.inode_cache[shard].write().unwrap();
        if let Some(prev) = guard.get_mut_val(&(ws_id, inode_id)) {
            let updated = Arc::make_mut(prev);
            updated.written_ns = ts;
            updated.changed_ns = ts;
        }
    }

    /// Batch-populates inode metadata prefetched by `read_dir`, preserving any already-decoded
    /// chunk manifests & offsets in cache and NEVER overwriting `dirty == true` entries.
    pub fn put_cached_inodes_preserve_manifest(&self, ws_id: u64, batch: Vec<CachedInode>) {
        if batch.is_empty() {
            return;
        }
        let mut by_shard: [Vec<CachedInode>; META_CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for item in batch {
            let shard = ((ws_id ^ item.inode_id) as usize) & (META_CACHE_SHARDS - 1);
            by_shard[shard].push(item);
        }
        for (shard_idx, items) in by_shard.into_iter().enumerate() {
            if items.is_empty() {
                continue;
            }
            let mut guard = self.inode_cache[shard_idx].write().unwrap();
            // Charge only genuinely new keys, even when reloading a directory larger than
            // a shard. Replacing existing metadata should never evict a quarter of the cache.
            for mut item in items {
                if let Some((prev, _)) = guard.get(&(ws_id, item.inode_id)) {
                    // Authoritative dirty write metadata must never be clobbered by a `read_dir` snapshot.
                    if prev.dirty {
                        continue;
                    }
                    if item.entries.is_none()
                        && item.inline_chunk_id == 0
                        && prev.inline_chunk_id == 0
                        && prev.storage_mode == item.storage_mode
                        && prev.size == item.size
                        && prev.written_ns == item.written_ns
                    {
                        item.entries = prev.entries.clone();
                        item.chunk_offsets = prev.chunk_offsets.clone();
                    }
                } else if guard.len() >= INODE_CACHE_PER_SHARD {
                    clock_evict_quarter_inodes(&mut guard, INODE_CACHE_PER_SHARD);
                }
                guard.insert_with_priority((ws_id, item.inode_id), Arc::new(item), false);
            }
        }
    }

    /// Evicts one inode from the sharded RAM cache (called on deletes and dedup swaps).
    pub fn invalidate_inode(&self, ws_id: u64, inode_id: u64) {
        let shard = ((ws_id ^ inode_id) as usize) & (META_CACHE_SHARDS - 1);
        self.inode_cache[shard]
            .write()
            .unwrap()
            .remove(&(ws_id, inode_id));
    }

    /// Evicts all cached `CachedInode` entries belonging to `ws_id` (used after offline
    /// `import_dir` / `--update` or `remove_workspace` on a reused `Arc<DedupStore>`).
    pub fn invalidate_workspace_inodes(&self, ws_id: u64) {
        for shard in &self.inode_cache {
            let mut guard = shard.write().unwrap();
            let keys: Vec<(u64, u64)> = guard
                .entries
                .iter()
                .filter_map(|(k, _, _)| (k.0 == ws_id).then_some(*k))
                .collect();
            for key in keys {
                guard.remove(&key);
            }
        }
    }

    /// Non-blocking attempt to acquire `pack.lock` WITHOUT opening any pack file for writing
    /// (used for read-only recovery/scrub during `DedupStore::open()` so an externally locked
    /// pack file never causes `resume_pack` to fail before error classification!).
    fn try_acquire_pack_lock_only(&self) -> Option<PackWriteGuard<'_>> {
        let lock_path = self.root.join("pack.lock");
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
        }
        let lock_file = opts.open(&lock_path).ok()?;
        Some(PackWriteGuard {
            store: self,
            _lock_file: lock_file,
        })
    }

    /// Acquires `pack.lock` with a bounded retry timeout WITHOUT opening any pack file for writing.
    fn acquire_pack_lock_only_with_timeout(&self, timeout: Duration) -> Result<PackWriteGuard<'_>> {
        let lock_path = self.root.join("pack.lock");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(guard) = self.try_acquire_pack_lock_only() {
                return Ok(guard);
            }
            if Instant::now() >= deadline {
                return Err(Error::Other(format!(
                    "another writer holds store pack lock ({}) after {}s",
                    lock_path.display(),
                    timeout.as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn sync_pack_writer_from_db(&self) -> Result<()> {
        let (db_next, unsealed) = {
            let conn = self.meta.lock().unwrap();
            let next_id = next_pack_id(&conn)?;
            let unsealed: Option<(u64, u64)> = conn
                .query_row(
                    "SELECT pack_id, size_bytes FROM packs WHERE sealed = 0 ORDER BY pack_id DESC LIMIT 1",
                    [],
                    |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
                )
                .optional()?;
            (next_id, unsealed)
        };
        self.packs.writer().sync_from_db(db_next, unsealed)
    }

    /// Problem 2 / R2: Waits (bounded 10s) to acquire `pack.lock` so a brief startup scrub or
    /// short concurrent operation never spuriously fails `mount`, then WHILE holding `pack.lock`
    /// opens and holds the OS liveness lock `<store>/mounts/mount-<pid>-<key>.lock` (with
    /// `FILE_SHARE_READ` only on Windows) and writes the global mount JSON record `rec_path`.
    ///
    /// Paired with `import` / `gc` / `fsck --fix` acquiring `pack.lock` BEFORE checking
    /// `active_mount_for_store`, this eliminates the mount-vs-import startup race window completely.
    pub(crate) fn register_mount_under_pack_lock(
        &self,
        mount_key: &str,
        rec_path: &Path,
        record_json: &str,
    ) -> Result<MountLivenessGuard> {
        let _pack_guard = self.acquire_pack_lock_only_with_timeout(Duration::from_secs(10))?;
        if (self.resident || self.gc_readers.is_some()) && crate::mount::has_active_mount_lock(&self.root).is_some() {
            return Err(Error::Other("another mount is active".into()));
        }
        let mounts_dir = self.root.join("mounts");
        fs::create_dir_all(&mounts_dir)?;
        let lock_path = mounts_dir.join(format!("mount-{}-{mount_key}.lock", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 0x0000_0001;
            // Allow readers (to inspect mount metadata) while forbidding write and delete so
            // `fs::remove_file` from other processes reliably detects process liveness.
            opts.share_mode(FILE_SHARE_READ);
        }
        let mut lock_file = opts.open(&lock_path)?;
        {
            use std::io::Write;
            lock_file.write_all(record_json.as_bytes())?;
            lock_file.flush()?;
        }
        let guard = MountLivenessGuard {
            file: Some(lock_file),
            path: lock_path,
        };
        if let Some(parent) = rec_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(rec_path, record_json)?;
        Ok(guard)
    }

    /// Replays any durably queued `pending_chunk_releases` AND scrubs unsealed packs once if ANY
    /// workspace has an unscrubbed interrupted `import_state` row when no writer holds `pack.lock`.
    fn recover_pending_releases_if_idle(&self) -> Result<()> {
        let (has_pending, needs_scrub): (bool, bool) = {
            let conn = self.meta.lock().unwrap();
            let pending = conn
                .query_row("SELECT 1 FROM pending_chunk_releases LIMIT 1", [], |r| {
                    r.get::<_, i64>(0)
                })
                .optional()?
                .is_some();
            let unscrubbed = conn
                .query_row(
                    "SELECT 1 FROM import_state WHERE in_progress != 0 AND scrubbed = 0 LIMIT 1",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .is_some();
            (pending, unscrubbed)
        };
        if !has_pending && !needs_scrub {
            return Ok(());
        }
        let Some(_guard) = self.try_acquire_pack_lock_only() else {
            return Ok(());
        };
        if has_pending {
            self.replay_pending_releases_locked()?;
        }
        if needs_scrub {
            self.scrub_unsealed_packs_if_interrupted_locked()?;
        }
        Ok(())
    }

    /// R1 / Problem 1, S1b & Problem 3: Store-wide interrupted-import scrub (caller MUST hold `pack.lock`).
    ///
    /// Whenever ANY workspace has `import_state.in_progress != 0 AND scrubbed = 0`, verifies every
    /// healthy chunk in unsealed packs (`packs.sealed = 0` — sealed packs were already `sync_data()`'d
    /// in `seal_active()`):
    /// - Confirmed corruption (`Error::Corrupt` or pack file `NotFound`): marks `chunks.corrupt = 1`
    ///   in-place WITHOUT deleting the row or losing its `refcount`, moves its bytes from
    ///   `packs.live_bytes` to `packs.dead_bytes`, and evicts it from `chunk_loc_cache`.
    /// - Any other I/O error (e.g. sharing violation from another process): aborts immediately
    ///   without marking any chunk corrupt, sealing any pack, or setting `scrubbed = 1`, so
    ///   recovery retries safely later.
    /// - On clean completion: seals all checked unsealed packs (`packs.sealed = 1`), marks
    ///   `import_state.scrubbed = 1`, and syncs `PackWriter` so subsequent opens/commands never
    ///   re-scan already-scrubbed packs while preserving `in_progress = 1` & `epoch` for R3 `--update`.
    pub(crate) fn scrub_unsealed_packs_if_interrupted_locked(&self) -> Result<()> {
        let needs_scrub: bool = {
            let conn = self.meta.lock().unwrap();
            conn.query_row(
                "SELECT 1 FROM import_state WHERE in_progress != 0 AND scrubbed = 0 LIMIT 1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .is_some()
        };
        if !needs_scrub {
            return Ok(());
        }

        let (unsealed_pack_ids, unsealed_chunks): (Vec<u64>, Vec<(Hash32, ChunkLoc)>) = {
            let conn = self.meta.lock().unwrap();
            let mut pack_stmt = conn.prepare("SELECT pack_id FROM packs WHERE sealed = 0")?;
            let pack_rows = pack_stmt.query_map([], |r| Ok(r.get::<_, i64>(0)? as u64))?;
            let mut pack_ids = Vec::new();
            for row in pack_rows {
                pack_ids.push(row?);
            }

            let mut stmt = conn.prepare(
                "SELECT c.hash, c.pack_id, c.offset, c.raw_len, c.stored_len, c.codec
                 FROM chunks c
                 JOIN packs p ON p.pack_id = c.pack_id
                 WHERE p.sealed = 0 AND c.corrupt = 0",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)? as u64,
                    r.get::<_, i64>(3)? as u32,
                    r.get::<_, i64>(4)? as u32,
                    r.get::<_, i64>(5)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (hb, pack_id, offset, raw_len, stored_len, codec_id) = row?;
                if hb.len() == 32 {
                    let codec = Codec::from_db(codec_id)?;
                    out.push((
                        hb.try_into().unwrap(),
                        ChunkLoc {
                            pack_id,
                            offset,
                            raw_len,
                            stored_len,
                            codec,
                        },
                    ));
                }
            }
            (pack_ids, out)
        };

        let mut corrupt_chunks: Vec<(Hash32, ChunkLoc)> = Vec::new();
        for (hash, loc) in unsealed_chunks {
            match self.packs.verify_chunk(&hash, loc) {
                Ok(()) => {}
                Err(Error::Corrupt(_)) => corrupt_chunks.push((hash, loc)),
                Err(Error::Io(ref io_err)) if io_err.kind() == std::io::ErrorKind::NotFound => {
                    corrupt_chunks.push((hash, loc));
                }
                Err(other_err) => {
                    // S1b: Transient I/O error (e.g. Windows sharing violation on pack file):
                    // abort without marking any chunk corrupt or setting scrubbed = 1 so we
                    // retry safely later!
                    return Err(other_err);
                }
            }
        }

        // T1: Durably sync every checked unsealed pack BEFORE marking it `sealed = 1` and
        // setting `import_state.scrubbed = 1`. Otherwise, bytes verified only from the OS page
        // cache after a process crash could be lost on a subsequent power failure and skipped
        // forever because `sealed = 1`. Any I/O error aborts before touching SQLite.
        if !unsealed_pack_ids.is_empty() {
            self.packs.writer().close_active()?;
            let packs_dir = self.root.join("packs");
            for &pid in &unsealed_pack_ids {
                let path = crate::pack::pack_path(&packs_dir, pid);
                match OpenOptions::new().write(true).open(&path) {
                    Ok(f) => f.sync_data()?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // Missing pack file: any chunks referencing it were already marked
                        // `corrupt = 1` above, so sealing the pack row is safe.
                    }
                    Err(e) => return Err(Error::from(e)),
                }
            }
        }

        let mut dead_by_pack: HashMap<u64, u64> = HashMap::new();
        {
            let mut conn = self.meta.lock().unwrap();
            crate::meta::with_full_sync(&mut conn, |conn| {
                let tx = begin_write_tx(conn)?;
                {
                    if !corrupt_chunks.is_empty() {
                        let mut mark_corrupt = tx.prepare_cached(
                            "UPDATE chunks SET corrupt = 1 WHERE hash = ?1 AND corrupt = 0",
                        )?;
                        for &(hash, loc) in &corrupt_chunks {
                            if mark_corrupt.execute(params![hash.as_slice()])? > 0 {
                                let rec = RECORD_HEADER_BYTES as u64 + u64::from(loc.stored_len);
                                *dead_by_pack.entry(loc.pack_id).or_insert(0) += rec;
                            }
                        }
                        let mut upd_pack = tx.prepare_cached(
                            "UPDATE packs
                             SET live_bytes = MAX(0, live_bytes - ?1),
                                 dead_bytes = dead_bytes + ?1
                             WHERE pack_id = ?2",
                        )?;
                        for (pid, dead) in dead_by_pack {
                            upd_pack.execute(params![dead as i64, pid as i64])?;
                        }
                    }
                    if !unsealed_pack_ids.is_empty() {
                        let mut seal_pack =
                            tx.prepare_cached("UPDATE packs SET sealed = 1 WHERE pack_id = ?1")?;
                        for pid in &unsealed_pack_ids {
                            seal_pack.execute(params![*pid as i64])?;
                        }
                    }
                    tx.execute(
                        "UPDATE import_state SET scrubbed = 1 WHERE in_progress != 0",
                        [],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })?;
        }
        if !corrupt_chunks.is_empty() {
            self.clear_chunk_loc_cache();
        }
        if !unsealed_pack_ids.is_empty() {
            // Ensure PackWriter never resumes a pack that was just sealed by scrub.
            self.sync_pack_writer_from_db()?;
        }
        Ok(())
    }

    /// Applies and clears all rows in `pending_chunk_releases` (caller MUST hold `pack.lock`).
    fn replay_pending_releases_locked(&self) -> Result<()> {
        let deleted = {
            let mut conn = self.meta.lock().unwrap();
            let tx = begin_write_tx(&mut conn)?;
            let deleted = replay_pending_chunk_releases(&tx)?;
            tx.commit()?;
            deleted
        };
        self.invalidate_chunk_locs(&deleted);
        Ok(())
    }

    /// Acquires the exclusive `<store>/pack.lock` file and synchronizes `PackWriter`'s
    /// `next_pack_id` and active unsealed pack directly from `meta.v2.sqlite`.
    /// Prevents independent `DedupStore` handles / processes from colliding on pack IDs.
    pub(crate) fn acquire_pack_write_lock(&self) -> Result<PackWriteGuard<'_>> {
        let lock_path = self.root.join("pack.lock");
        let deadline = Instant::now() + Duration::from_secs(5);
        let lock_file = loop {
            let mut opts = OpenOptions::new();
            opts.create(true).read(true).write(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // Exclusive OS file lock (`share_mode(0)`) enforced both cross-process and intra-process.
                opts.share_mode(0);
            }
            match opts.open(&lock_path) {
                Ok(f) => break f,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    return Err(Error::Other(format!(
                        "another writer holds store pack lock ({}): {e}",
                        lock_path.display()
                    )));
                }
            }
        };

        self.sync_pack_writer_from_db()?;
        Ok(PackWriteGuard {
            store: self,
            _lock_file: lock_file,
        })
    }

    pub fn invalidate_chunk_locs(&self, ids: &[i64]) {
        for &id in ids {
            self.chunk_loc_cache[id as usize & (META_CACHE_SHARDS - 1)]
                .write()
                .unwrap()
                .remove(&id);
        }
    }

    fn clear_chunk_loc_cache(&self) {
        for shard in &self.chunk_loc_cache {
            shard.write().unwrap().clear();
        }
    }

    /// Creates a brand-new empty workspace.
    pub fn create_workspace(&self, name: &str) -> Result<u64> {
        let mut conn = self.meta.lock().unwrap();
        let tx = begin_write_tx(&mut conn)?;
        let ws_id = create_empty_workspace(&tx, name)?;
        tx.commit()?;
        Ok(ws_id)
    }

    /// Instantly clones an existing workspace's directory tree & manifests into `new_name`
    /// without copying any chunk payload bytes.
    pub fn clone_workspace(&self, src_name: &str, new_name: &str) -> Result<u64> {
        if new_name.is_empty() || new_name.contains('/') || new_name.contains('\\') {
            return Err(Error::InvalidInput(format!(
                "invalid workspace name {new_name:?}"
            )));
        }
        let mut conn = self.meta.lock().unwrap();
        let src_ws_id = find_workspace_id(&conn, src_name)?;
        let tx = begin_write_tx(&mut conn)?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT ws_id FROM workspaces WHERE name = ?1",
                params![new_name],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Err(Error::AlreadyExists(format!(
                "workspace {new_name:?} already exists"
            )));
        }
        let next_inode: i64 = tx.query_row(
            "SELECT next_inode FROM workspaces WHERE ws_id = ?1",
            params![src_ws_id as i64],
            |r| r.get(0),
        )?;
        let ts = now_ns();
        tx.execute(
            "INSERT INTO workspaces (name, root_inode, next_inode, created_ns) VALUES (?1, ?2, ?3, ?4)",
            params![new_name, ROOT_INODE as i64, next_inode, ts],
        )?;
        let dst_ws_id = tx.last_insert_rowid() as u64;

        // Bulk copy inodes and dentries inside SQLite.
        tx.execute(
            "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, inline_chunk_id, chunk_count, dirty_since_ns, pinned_overlay)
             SELECT ?1, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, inline_chunk_id, chunk_count, dirty_since_ns, pinned_overlay
             FROM inodes WHERE ws_id = ?2",
            params![dst_ws_id as i64, src_ws_id as i64],
        )?;
        tx.execute(
            "INSERT INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
             SELECT ?1, parent_id, folded_name, case_mask, child_id, kind
             FROM dentries WHERE ws_id = ?2",
            params![dst_ws_id as i64, src_ws_id as i64],
        )?;

        tx.execute(
            "INSERT INTO inode_manifests SELECT ?1,inode_id,entries FROM inode_manifests WHERE ws_id=?2",
            params![dst_ws_id as i64, src_ws_id as i64],
        )?;
        tx.execute(
            "INSERT INTO inode_reparse SELECT ?1,inode_id,data FROM inode_reparse WHERE ws_id=?2",
            params![dst_ws_id as i64, src_ws_id as i64],
        )?;
        // Copy any overlay loose files from src_ws_id to dst_ws_id, and increment refcounts for all Chunks manifests.
        let mut overlay_inodes = Vec::new();
        let mut chunk_ref_adds: HashMap<i64, u64> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT inode_id, storage_mode, manifest FROM inode_payloads WHERE ws_id = ?1 AND kind = ?2",
            )?;
            let rows = stmt.query_map(params![dst_ws_id as i64, i64::from(KIND_FILE)], |r| {
                Ok((
                    r.get::<_, i64>(0)? as u64,
                    r.get::<_, i64>(1)? as u8,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?;
            for row in rows {
                let (inode_id, mode, manifest) = row?;
                if mode == STORAGE_OVERLAY {
                    overlay_inodes.push(inode_id);
                } else if !manifest.is_empty() {
                    for entry in decode_manifest(&manifest)? {
                        *chunk_ref_adds.entry(entry.id).or_insert(0) += 1;
                    }
                }
            }
        }
        {
            let mut inc = tx
                .prepare_cached("UPDATE chunks SET refcount = refcount + ?1 WHERE chunk_id = ?2")?;
            for (id, add) in chunk_ref_adds {
                inc.execute(params![add as i64, id])?;
            }
        }
        for inode_id in overlay_inodes {
            let _ = self
                .overlay
                .copy_file(src_ws_id, inode_id, dst_ws_id, inode_id)?;
        }

        tx.commit()?;
        Ok(dst_ws_id)
    }

    /// Deletes a workspace, decrementing chunk refcounts and removing its local overlay files.
    pub fn remove_workspace(&self, name: &str) -> Result<()> {
        let mut conn = self.meta.lock().unwrap();
        let ws_id = find_workspace_id(&conn, name)?;
        let tx = begin_write_tx(&mut conn)?;

        let mut manifests = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT manifest FROM inode_payloads WHERE ws_id = ?1 AND kind = ?2 AND storage_mode = ?3",
            )?;
            let rows = stmt.query_map(
                params![ws_id as i64, i64::from(KIND_FILE), i64::from(STORAGE_CHUNKS)],
                |r| r.get::<_, Vec<u8>>(0),
            )?;
            for row in rows {
                let m = row?;
                if !m.is_empty() {
                    manifests.push(m);
                }
            }
        }
        let mut deleted_chunks = Vec::new();
        for m in manifests {
            deleted_chunks.extend(release_manifest_chunks(&tx, &m)?);
        }
        tx.execute("DELETE FROM dentries WHERE ws_id = ?1", params![ws_id as i64])?;
        tx.execute("DELETE FROM inodes WHERE ws_id = ?1", params![ws_id as i64])?;
        tx.execute(
            "DELETE FROM import_state WHERE ws_id = ?1",
            params![ws_id as i64],
        )?;
        tx.execute(
            "DELETE FROM workspaces WHERE ws_id = ?1",
            params![ws_id as i64],
        )?;
        tx.commit()?;
        drop(conn);
        self.invalidate_chunk_locs(&deleted_chunks);
        self.invalidate_workspace_inodes(ws_id);
        self.overlay.remove_workspace(ws_id)?;
        Ok(())
    }

    /// Resolves the implicit default workspace when the user omits a workspace name:
    /// 1. Returns `"main"` if it exists.
    /// 2. Otherwise, if the store contains exactly one workspace (e.g. legacy single-workspace
    ///    stores), returns that workspace's name.
    /// 3. Otherwise returns `NotFound` (empty store) or `InvalidInput` (ambiguous multiple workspaces).
    pub fn resolve_default_workspace(&self) -> Result<String> {
        let names: Vec<String> = {
            let conn = self.meta.lock().unwrap();
            let mut stmt = conn.prepare("SELECT name FROM workspaces ORDER BY ws_id ASC")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        if names.iter().any(|n| n == crate::meta::DEFAULT_WORKSPACE) {
            return Ok(crate::meta::DEFAULT_WORKSPACE.to_owned());
        }
        if names.len() == 1 {
            return Ok(names.into_iter().next().unwrap());
        }
        if names.is_empty() {
            return Err(Error::NotFound(format!(
                "no workspaces exist in store; run `dedupfs create {}` or `dedupfs import <dir>`",
                crate::meta::DEFAULT_WORKSPACE
            )));
        }
        Err(Error::InvalidInput(format!(
            "multiple workspaces exist ({}) and no `{}` workspace; specify a workspace explicitly",
            names.join(", "),
            crate::meta::DEFAULT_WORKSPACE
        )))
    }

    /// Like [`Self::resolve_default_workspace`], but if the store has zero workspaces yet,
    /// automatically creates the default `"main"` workspace and returns its name.
    pub fn ensure_default_workspace(&self) -> Result<String> {
        match self.resolve_default_workspace() {
            Ok(name) => Ok(name),
            Err(Error::NotFound(_)) => {
                self.create_workspace(crate::meta::DEFAULT_WORKSPACE)?;
                Ok(crate::meta::DEFAULT_WORKSPACE.to_owned())
            }
            Err(err) => Err(err),
        }
    }

    /// Lists all workspaces with file/directory counts and logical/overlay byte totals.
    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        Self::workspace_rows(&self.meta.lock().unwrap())
    }

    fn workspace_rows(conn: &Connection) -> Result<Vec<WorkspaceInfo>> {
        let mut stmt = conn.prepare(
            "SELECT w.ws_id, w.name, w.root_inode, w.created_ns,
                    s.files, s.dirs, s.logical_bytes, s.overlay_files, s.overlay_bytes
             FROM workspaces w JOIN workspace_stats s ON s.ws_id = w.ws_id
             ORDER BY w.ws_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(WorkspaceInfo {
                ws_id: r.get::<_, i64>(0)? as u64,
                name: r.get(1)?,
                root_inode: r.get::<_, i64>(2)? as u64,
                created_ns: r.get(3)?,
                files: r.get::<_, i64>(4)? as u64,
                dirs: r.get::<_, i64>(5)? as u64,
                logical_bytes: r.get::<_, i64>(6)? as u64,
                overlay_files: r.get::<_, i64>(7)? as u64,
                overlay_bytes: r.get::<_, i64>(8)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Computes aggregate store & deduplication statistics.
    pub fn stats(&self) -> Result<StoreStats> {
        Self::query_stats(&self.meta.lock().unwrap(), &self.meta_path, None)
    }

    pub fn verify_stats_readonly(dir: impl AsRef<Path>) -> Result<()> {
        let (_, conn) = Self::open_readonly_meta_for_dir(dir)?;
        crate::meta::verify_stats(&conn)
    }

    pub fn rebuild_stats(&self) -> Result<()> {
        let mut conn = self.meta.lock().unwrap();
        let tx = begin_write_tx(&mut conn)?;
        tx.execute_batch(
            "DELETE FROM workspace_stats;
             INSERT INTO workspace_stats SELECT * FROM counted_workspaces;
             DELETE FROM store_stats;
             INSERT INTO store_stats SELECT * FROM counted_store;",
        )?;
        crate::meta::verify_stats(&tx)?;
        tx.commit()?;
        Ok(())
    }

    fn query_stats(
        conn: &Connection,
        meta_path: &Path,
        rows: Option<&[WorkspaceInfo]>,
    ) -> Result<StoreStats> {
        let (workspaces, total_files, total_logical, overlay_files, overlay_bytes) =
            if let Some(rows) = rows {
                (
                    rows.len() as u64,
                    rows.iter().map(|w| w.files).sum(),
                    rows.iter().map(|w| w.logical_bytes).sum(),
                    rows.iter().map(|w| w.overlay_files).sum(),
                    rows.iter().map(|w| w.overlay_bytes).sum(),
                )
            } else {
                conn.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(files),0), COALESCE(SUM(logical_bytes),0),
                            COALESCE(SUM(overlay_files),0), COALESCE(SUM(overlay_bytes),0)
                     FROM workspace_stats",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)? as u64,
                            r.get::<_, i64>(1)? as u64,
                            r.get::<_, i64>(2)? as u64,
                            r.get::<_, i64>(3)? as u64,
                            r.get::<_, i64>(4)? as u64,
                        ))
                    },
                )?
            };
        let (unique_chunks, unique_raw, stored_chunk): (i64, i64, i64) = conn.query_row(
            "SELECT unique_chunks, raw_bytes, stored_bytes FROM store_stats WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let (pack_count, pack_disk, pack_dead): (i64, i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0), COALESCE(SUM(dead_bytes), 0) FROM packs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let meta_db_bytes = fs::metadata(meta_path).map_or(0, |m| m.len());
        let (empty_packs, empty_pack_bytes) = auto_gc::estimate(conn)?;
        Ok(StoreStats {
            empty_packs,
            empty_pack_bytes,
            fragmentation: auto_gc::fragmentation(conn)?,
            workspaces,
            total_files,
            total_logical_bytes: total_logical,
            overlay_files,
            overlay_bytes,
            unique_chunks: unique_chunks as u64,
            unique_raw_bytes: unique_raw as u64,
            stored_chunk_bytes: stored_chunk as u64,
            pack_count: pack_count as u64,
            pack_disk_bytes: pack_disk as u64,
            pack_dead_bytes: pack_dead as u64,
            meta_db_bytes,
        })
    }

    /// Reads `<store>/store.json` without opening `meta.v2.sqlite` or touching any locks.
    pub fn read_config(dir: impl AsRef<Path>) -> Result<StoreConfig> {
        let root = crate::meta::normalize_local_path(
            &fs::canonicalize(dir.as_ref()).unwrap_or_else(|_| dir.as_ref().to_path_buf()),
        );
        let config_path = root.join("store.json");
        if !config_path.exists() {
            return Err(Error::NotFound(format!(
                "no dedup store found at {}",
                root.display()
            )));
        }
        crate::migrate::check_readable(&root)?;
        let raw_cfg = fs::read_to_string(&config_path)?;
        crate::meta::parse_config(&raw_cfg)
    }

    /// Opens a fast read-only SQLite connection directly against `<store>/meta.v2.sqlite` without
    /// acquiring write locks or running startup recovery (safe while a mount is live).
    pub(crate) fn open_readonly_meta_for_dir(dir: impl AsRef<Path>) -> Result<(PathBuf, Connection)> {
        let root = crate::meta::normalize_local_path(
            &fs::canonicalize(dir.as_ref()).unwrap_or_else(|_| dir.as_ref().to_path_buf()),
        );
        let meta_path = root.join(crate::meta::META_FILE);
        Self::read_config(&root)?;
        let conn = open_readonly_meta_connection(&meta_path)?;
        Ok((meta_path, conn))
    }

    /// Lists workspace names only using a lock-free read-only SQLite connection (O(workspaces),
    /// without scanning `inodes`).
    pub fn list_workspace_names_readonly(dir: impl AsRef<Path>) -> Result<Vec<String>> {
        let (_meta_path, conn) = Self::open_readonly_meta_for_dir(dir)?;
        let mut stmt = conn.prepare("SELECT name FROM workspaces ORDER BY ws_id ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Lists workspaces using a lock-free read-only SQLite connection.
    pub fn list_workspaces_readonly(dir: impl AsRef<Path>) -> Result<Vec<WorkspaceInfo>> {
        let (_, conn) = Self::open_readonly_meta_for_dir(dir)?;
        Self::workspace_rows(&conn)
    }

    /// Computes aggregate store statistics using a lock-free read-only SQLite connection.
    pub fn read_stats_readonly(dir: impl AsRef<Path>) -> Result<StoreStats> {
        let (meta_path, mut conn) = Self::open_readonly_meta_for_dir(dir)?;
        let tx = conn.transaction()?;
        Self::query_stats(&tx, &meta_path, None)
    }

    /// GUI overview: one WAL snapshot, one scan of inodes, no startup recovery or writer lock.
    pub fn read_overview_readonly(
        dir: impl AsRef<Path>,
    ) -> Result<(StoreStats, Vec<WorkspaceInfo>)> {
        let (meta_path, mut conn) = Self::open_readonly_meta_for_dir(dir)?;
        let tx = conn.transaction()?;
        let workspaces = Self::workspace_rows(&tx)?;
        let stats = Self::query_stats(&tx, &meta_path, Some(&workspaces))?;
        tx.commit()?;
        Ok((stats, workspaces))
    }

    fn resolve_rel_inode_readonly(
        conn: &Connection,
        ws_id: u64,
        rel_path: &str,
    ) -> Result<Option<(u64, u8)>> {
        let mut cur_id = ROOT_INODE;
        let mut cur_kind = KIND_DIR;
        for seg in rel_path.split(['/', '\\']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                return Err(Error::InvalidInput(
                    "`..` is not allowed in store paths".to_owned(),
                ));
            }
            if cur_kind != KIND_DIR {
                return Ok(None);
            }
            let folded = fold_bytes(seg.as_bytes());
            let found: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT child_id, kind FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
                    params![ws_id as i64, cur_id as i64, folded.as_slice()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match found {
                Some((cid, k)) => {
                    cur_id = cid as u64;
                    cur_kind = k as u8;
                }
                None => return Ok(None),
            }
        }
        Ok(Some((cur_id, cur_kind)))
    }

    /// Checks whether `rel_path` exists in `ws_name` (`None` = missing, `Some(true)` = dir, `Some(false)` = file).
    pub fn path_exists_readonly(
        dir: impl AsRef<Path>,
        ws_name: &str,
        rel_path: &str,
    ) -> Result<Option<bool>> {
        let (_meta_path, conn) = Self::open_readonly_meta_for_dir(dir)?;
        let ws_id = find_workspace_id(&conn, ws_name)?;
        Ok(Self::resolve_rel_inode_readonly(&conn, ws_id, rel_path)?
            .map(|(_, kind)| kind == KIND_DIR))
    }

    /// Same-parent rename only. Hold the exclusive writer lease even for SQLite-mode
    /// mounts: no live kernel name cache may outlast this transaction.
    pub fn rename_offline(
        dir: impl AsRef<Path>,
        workspace: &str,
        source: &str,
        inode: u64,
        name: &str,
    ) -> Result<()> {
        let dest = rename_destination(source, name)?;
        let (parent, old) = source.rsplit_once('/').unwrap_or(("", source));
        let root = crate::meta::normalize_local_path(&fs::canonicalize(dir)?);
        Self::read_config(&root)?;
        let _guard = crate::meta::writer_guard(&root, true)?;
        let mut db = crate::meta::open_guarded_connection(&root.join(crate::meta::META_FILE))?;
        crate::meta::require_full_sync(&db)?;
        let tx = begin_write_tx(&mut db)?;
        let ws = find_workspace_id(&tx, workspace)?;
        let Some((parent_id, KIND_DIR)) = Self::resolve_rel_inode_readonly(&tx, ws, parent)? else {
            return Err(Error::NotFound(parent.to_owned()));
        };
        let from = fold_bytes(old.as_bytes());
        let to = fold_bytes(name.as_bytes());
        if from != to && Self::resolve_rel_inode_readonly(&tx, ws, &dest)?.is_some() {
            return Err(Error::AlreadyExists(dest));
        }
        let (ws, parent_id, inode) = (ws as i64, parent_id as i64, inode as i64);
        let changed = tx.execute(
            "UPDATE dentries SET folded_name=?1, case_mask=case_mask(?2)
             WHERE ws_id=?3 AND parent_id=?4 AND folded_name=?5 AND child_id=?6
             AND display_name(folded_name,case_mask)=?7",
            params![to, name.as_bytes(), ws, parent_id, from, inode, old.as_bytes()],
        )?;
        if changed != 1 {
            return Err(Error::NotFound("原条目已变化，请刷新目录".into()));
        }
        let ts = now_ns();
        tx.execute(
            "UPDATE inodes SET written_ns=?1, changed_ns=?1 WHERE ws_id=?2 AND inode_id=?3",
            params![ts, ws, parent_id],
        )?;
        // Match the hot database pinning rule used by the mounted rename path.
        if tx.execute(
            "UPDATE inodes SET changed_ns=?1,
             pinned_overlay=CASE WHEN kind=?2 THEN ?3 ELSE pinned_overlay END
             WHERE ws_id=?4 AND inode_id=?5",
            params![ts, KIND_FILE, is_hot_db_name(name), ws, inode],
        )? != 1 {
            return Err(Error::Corrupt("missing rename source inode".into()));
        }
        tx.commit()?;
        Ok(())
    }

    /// Lists direct children of `rel_path` (empty string for workspace root) using a read-only connection.
    pub fn list_dir_readonly(
        dir: impl AsRef<Path>,
        ws_name: &str,
        rel_path: &str,
    ) -> Result<Vec<StoreDirEntry>> {
        let (_meta_path, conn) = Self::open_readonly_meta_for_dir(dir)?;
        let ws_id = find_workspace_id(&conn, ws_name)?;
        let Some((dir_inode, kind)) = Self::resolve_rel_inode_readonly(&conn, ws_id, rel_path)? else {
            return Err(Error::NotFound(format!("path `{rel_path}` not found in `{ws_name}`")));
        };
        if kind != KIND_DIR {
            return Err(Error::InvalidInput(format!("`{rel_path}` is not a directory")));
        }
        let prefix = rel_path.trim_matches(['/', '\\']).replace('\\', "/");
        let mut stmt = conn.prepare(
            "SELECT display_name(d.folded_name,d.case_mask), d.kind, COALESCE(i.size, 0), COALESCE(i.storage_mode, 0), COALESCE(i.written_ns, 0),
                    CASE WHEN d.kind = ?3 THEN EXISTS (
                        SELECT 1 FROM dentries v WHERE v.ws_id = d.ws_id AND v.parent_id = d.child_id
                        AND v.folded_name IN (CAST('.GIT' AS BLOB), CAST('.SVN' AS BLOB))
                    ) ELSE 0 END, d.child_id
             FROM dentries d
             LEFT JOIN inodes i ON i.ws_id = d.ws_id AND i.inode_id = d.child_id
             WHERE d.ws_id = ?1 AND d.parent_id = ?2",
        )?;
        let rows = stmt.query_map(params![ws_id as i64, dir_inode as i64, KIND_DIR], |r| {
            let raw_name: Vec<u8> = r.get(0)?;
            let name = String::from_utf8_lossy(&raw_name).into_owned();
            let k: i64 = r.get(1)?;
            let size: i64 = r.get(2)?;
            let storage_mode: i64 = r.get(3)?;
            let modified_ns: i64 = r.get(4)?;
            let entry_rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            Ok(StoreDirEntry {
                inode: r.get::<_, i64>(6)?.to_string(),
                vcs_candidate: r.get(5)?,
                name,
                rel_path: entry_rel,
                is_dir: k as u8 == KIND_DIR,
                size: size.max(0) as u64,
                storage_mode: storage_mode.max(0) as u8,
                modified_ns,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out.sort_by_cached_key(|item| (!item.is_dir, item.name.to_ascii_lowercase()));
        Ok(out)
    }

    /// Computes aggregate file/dir/logical/overlay totals under `rel_path` using a read-only SQLite CTE.
    pub fn subtree_summary_readonly(
        dir: impl AsRef<Path>,
        ws_name: &str,
        rel_path: &str,
    ) -> Result<SubtreeSummary> {
        let (_meta_path, conn) = Self::open_readonly_meta_for_dir(dir)?;
        let ws_id = find_workspace_id(&conn, ws_name)?;
        let Some((target_inode, kind)) = Self::resolve_rel_inode_readonly(&conn, ws_id, rel_path)? else {
            return Err(Error::NotFound(format!("path `{rel_path}` not found in `{ws_name}`")));
        };
        if kind != KIND_DIR {
            let (size, storage_mode): (i64, i64) = conn.query_row(
                "SELECT size, storage_mode FROM inodes WHERE ws_id = ?1 AND inode_id = ?2",
                params![ws_id as i64, target_inode as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let sz = size.max(0) as u64;
            let is_ov = storage_mode as u8 == STORAGE_OVERLAY;
            return Ok(SubtreeSummary {
                root_is_dir: false,
                files: 1,
                dirs: 0,
                logical_bytes: sz,
                overlay_files: u64::from(is_ov),
                overlay_bytes: if is_ov { sz } else { 0 },
            });
        }
        let (files, dirs, logical, ov_files, ov_bytes): (i64, i64, i64, i64, i64) = conn.query_row(
            "WITH RECURSIVE tree(inode_id, kind) AS (
                 SELECT child_id, kind FROM dentries WHERE ws_id = ?1 AND parent_id = ?2
                 UNION ALL
                 SELECT d.child_id, d.kind
                 FROM dentries d
                 JOIN tree t ON d.parent_id = t.inode_id
                 WHERE d.ws_id = ?1 AND t.kind = 2
             )
             SELECT COALESCE(SUM(CASE WHEN t.kind = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN t.kind = 2 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN t.kind = 1 THEN i.size ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN t.kind = 1 AND i.storage_mode = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN t.kind = 1 AND i.storage_mode = 1 THEN i.size ELSE 0 END), 0)
             FROM tree t
             LEFT JOIN inodes i ON i.ws_id = ?1 AND i.inode_id = t.inode_id",
            params![ws_id as i64, target_inode as i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        Ok(SubtreeSummary {
            root_is_dir: true,
            files: files.max(0) as u64,
            dirs: dirs.max(0) as u64,
            logical_bytes: logical.max(0) as u64,
            overlay_files: ov_files.max(0) as u64,
            overlay_bytes: ov_bytes.max(0) as u64,
        })
    }

    /// Reads `[offset, offset + len)` from a `Chunks`-backed inode row.
    pub fn read_chunks_inode(
        &self,
        conn: &Connection,
        inode: &InodeRow,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>> {
        if len == 0 || offset >= inode.size || inode.manifest.is_empty() {
            return Ok(Vec::new());
        }
        let _pin = self.gc_readers.as_ref().map(|r| r.pin());
        let entries = decode_manifest(&inode.manifest)?;
        let to_read = (inode.size - offset).min(len as u64) as usize;
        let mut out = Vec::with_capacity(to_read);
        let mut cursor = 0u64;
        let end = offset + to_read as u64;

        for entry in entries {
            let chunk_len = u64::from(entry.raw_len);
            let chunk_end = cursor + chunk_len;
            if chunk_end <= offset {
                cursor = chunk_end;
                continue;
            }
            if cursor >= end {
                break;
            }
            let (hash, loc) = self.resolve_chunk_loc(conn, entry.id)?.ok_or_else(|| {
                Error::Corrupt(format!(
                    "missing chunk in index for inode {}",
                    inode.inode_id
                ))
            })?;
            if entry.raw_len != loc.raw_len {
                return Err(Error::Corrupt("manifest chunk length mismatch".into()));
            }
            let raw = self.packs.read_chunk(&hash, loc)?;
            let slice_start = offset.saturating_sub(cursor) as usize;
            let slice_end = (end.min(chunk_end) - cursor) as usize;
            out.extend_from_slice(&raw[slice_start..slice_end]);
            cursor = chunk_end;
        }
        Ok(out)
    }

    /// Parallel multi-threaded host directory import into a new workspace.
    ///
    /// Uses Windows verbatim `\\?\...` paths (safe for reserved device names like `nul` and
    /// paths exceeding 260 characters), parallel FastCDC-256K + BLAKE3 + Zstd-1/LZ4 compression
    /// across all CPU cores, sequential 128 MiB `.pack` appends, and batched SQLite metadata commits.
    pub fn import_dir(
        self: &Arc<Self>,
        source: impl AsRef<Path>,
        ws_name: &str,
        threads: usize,
        progress_cb: Option<Box<dyn Fn(ImportProgress) + Send + Sync>>,
    ) -> Result<ImportSummary> {
        self.import_dir_with_options(source, ws_name, threads, &[], false, progress_cb)
    }

    /// Incrementally updates an existing workspace from `source` (or creates it if absent).
    ///
    /// Files whose `(size, mtime, attributes)` match the workspace's recorded metadata are
    /// skipped without opening or hashing; added/modified files are chunked and deduplicated
    /// in parallel; files/directories removed from `source` are removed from the workspace and
    /// their chunk refcounts are decremented.
    pub fn import_dir_update(
        self: &Arc<Self>,
        source: impl AsRef<Path>,
        ws_name: &str,
        threads: usize,
        progress_cb: Option<Box<dyn Fn(ImportProgress) + Send + Sync>>,
    ) -> Result<ImportSummary> {
        self.import_dir_with_options(source, ws_name, threads, &[], true, progress_cb)
    }

    /// Full-featured import/update entry point supporting additional one-shot `--exclude` patterns
    /// merged with `store.json`'s `import_exclude` rules.
    pub fn import_dir_with_options(
        self: &Arc<Self>,
        source: impl AsRef<Path>,
        ws_name: &str,
        threads: usize,
        extra_excludes: &[String],
        update: bool,
        progress_cb: Option<Box<dyn Fn(ImportProgress) + Send + Sync>>,
    ) -> Result<ImportSummary> {
        self.import_dir_to_path(
            source,
            ws_name,
            None,
            threads,
            extra_excludes,
            update,
            progress_cb,
        )
    }

    /// Imports `source` directly into an optional workspace-relative `target_path` (e.g.
    /// `"evol_release_261204/Library"`).
    ///
    /// - When `target_path` is `None` (or empty), imports into the workspace root `/` (requiring a
    ///   new or empty workspace unless `update` is `true`).
    /// - When `target_path` is `Some(subpath)`, reuses an existing workspace (or creates it if
    ///   absent), auto-creates missing parent directories along `subpath`, and **requires the
    ///   final target path not to exist** unless `update` is `true`. Uses the full 3-stage
    ///   streaming `import` pipeline at native speed.
    #[allow(clippy::too_many_arguments)]
    pub fn import_dir_to_path(
        self: &Arc<Self>,
        source: impl AsRef<Path>,
        ws_name: &str,
        target_path: Option<&str>,
        threads: usize,
        extra_excludes: &[String],
        update: bool,
        progress_cb: Option<Box<dyn Fn(ImportProgress) + Send + Sync>>,
    ) -> Result<ImportSummary> {
        self.import_controlled(source, ws_name, target_path, threads, extra_excludes, update,
            crate::ImportControl::default(), progress_cb)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn import_controlled(
        self: &Arc<Self>,
        source: impl AsRef<Path>,
        ws_name: &str,
        target_path: Option<&str>,
        threads: usize,
        extra_excludes: &[String],
        update: bool,
        control: crate::ImportControl,
        progress_cb: Option<Box<dyn Fn(ImportProgress) + Send + Sync>>,
    ) -> Result<ImportSummary> {
        if control.cancelled() {
            return Err(Error::ImportCancelled);
        }
        let mut excludes = self.config.import_exclude.clone();
        for pat in extra_excludes {
            if !excludes.iter().any(|e| e.eq_ignore_ascii_case(pat)) {
                excludes.push(pat.clone());
            }
        }
        let start = Instant::now();
        let canon_src = self.validate_import_source(source.as_ref())?;
        let target_segments = match target_path {
            Some(raw) => parse_import_target_segments(raw)?,
            None => Vec::new(),
        };

        // Subpath import (`target_segments` non-empty): can target an existing non-empty workspace
        // (or create a new one if absent); never removes the workspace on error.
        if !target_segments.is_empty() {
            let existing: Option<(u64, u64)> = {
                let conn = self.meta.lock().unwrap();
                conn.query_row(
                    "SELECT ws_id, next_inode FROM workspaces WHERE name = ?1",
                    params![ws_name],
                    |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
                )
                .optional()?
            };
            let (ws_id, initial_next_inode) = match existing {
                Some((id, next_id)) => (id, next_id.max(ROOT_INODE + 1)),
                None => (self.create_workspace(ws_name)?, ROOT_INODE + 1),
            };
            let mut summary = self.import_dir_inner(
                ws_id,
                initial_next_inode,
                &target_segments,
                update,
                &canon_src,
                &excludes,
                threads.max(1),
                control,
                progress_cb,
            )?;
            summary.workspace = ws_name.to_owned();
            summary.ws_id = ws_id;
            summary.elapsed_secs = start.elapsed().as_secs_f64();
            return Ok(summary);
        }

        if update {
            let existing = {
                let conn = self.meta.lock().unwrap();
                conn.query_row(
                    "SELECT ws_id, next_inode FROM workspaces WHERE name = ?1",
                    params![ws_name],
                    |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
                )
                .optional()?
            };
            if let Some((ws_id, initial_next_inode)) = existing {
                let mut summary = self.import_dir_inner(
                    ws_id,
                    initial_next_inode.max(ROOT_INODE + 1),
                    &[],
                    true,
                    &canon_src,
                    &excludes,
                    threads.max(1),
                    control,
                    progress_cb,
                )?;
                summary.workspace = ws_name.to_owned();
                summary.ws_id = ws_id;
                summary.elapsed_secs = start.elapsed().as_secs_f64();
                return Ok(summary);
            }
        }

        // If `ws_name` already exists (for example the default empty `main` workspace created by
        // `dedupfs init`) and has zero dentries, reuse it for a fresh import instead of failing
        // with `AlreadyExists`. A non-empty workspace still requires `--update` or `--name`.
        let existing_for_fresh: Option<(u64, u64, bool)> = {
            let conn = self.meta.lock().unwrap();
            let ws_row: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT ws_id, next_inode FROM workspaces WHERE name = ?1",
                    params![ws_name],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((id, next_id)) = ws_row {
                let has_any: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM dentries WHERE ws_id = ?1 LIMIT 1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()?;
                Some((id as u64, (next_id as u64).max(ROOT_INODE + 1), has_any.is_some()))
            } else {
                None
            }
        };

        let (ws_id, initial_next_inode, reused_empty) = match existing_for_fresh {
            Some((_, _, true)) => {
                return Err(Error::AlreadyExists(format!(
                    "workspace {ws_name:?} already exists and is not empty; pass a target subpath, --update, or --name <ws>"
                )));
            }
            Some((id, next_id, false)) => (id, next_id, true),
            None => (self.create_workspace(ws_name)?, ROOT_INODE + 1, false),
        };
        let result = self.import_dir_inner(
            ws_id,
            initial_next_inode,
            &[],
            false,
            &canon_src,
            &excludes,
            threads.max(1),
            control,
            progress_cb,
        );
        match result {
            Ok(mut summary) => {
                summary.workspace = ws_name.to_owned();
                summary.ws_id = ws_id;
                summary.elapsed_secs = start.elapsed().as_secs_f64();
                Ok(summary)
            }
            Err(err) => {
                let _ = self.remove_workspace(ws_name);
                if reused_empty {
                    let _ = self.create_workspace(ws_name);
                }
                Err(err)
            }
        }
    }

    fn validate_import_source(&self, source: &Path) -> Result<PathBuf> {
        #[cfg(windows)]
        let normalized_buf: Option<PathBuf> = {
            let s = source.to_string_lossy();
            if s.starts_with("//") {
                Some(PathBuf::from(s.replace('/', "\\")))
            } else {
                None
            }
        };
        #[cfg(not(windows))]
        let normalized_buf: Option<PathBuf> = None;
        let effective = normalized_buf.as_deref().unwrap_or(source);

        let canon_src = fs::canonicalize(effective)
            .map_err(|e| Error::InvalidInput(format!("cannot access source {}: {e}", source.display())))?;
        if !canon_src.is_dir() {
            return Err(Error::InvalidInput(format!(
                "source is not a directory: {}",
                source.display()
            )));
        }
        if self.root.starts_with(&canon_src) {
            return Err(Error::InvalidInput(format!(
                "store {} cannot lie inside source {}",
                self.root.display(),
                source.display()
            )));
        }
        Ok(canon_src)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn delete_subtree(
        tx: &rusqlite::Transaction<'_>,
        ws_id: u64,
        parent_id: u64,
        folded_name: &[u8],
        root_child_id: u64,
        root_kind: u8,
        overlay_to_delete: &mut Vec<u64>,
    ) -> Result<u64> {
        let mut removed = 0u64;
        // Remove the entry binding in parent first.
        tx.execute(
            "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
            params![ws_id as i64, parent_id as i64, folded_name],
        )?;

        let mut stack: Vec<(u64, u8)> = vec![(root_child_id, root_kind)];
        while let Some((node_id, kind)) = stack.pop() {
            removed += 1;
            if kind == KIND_FILE && crate::links::linked(tx, ws_id, node_id)? {
                continue;
            }
            if kind == KIND_DIR {
                let mut children = Vec::new();
                {
                    let mut stmt = tx.prepare_cached(
                        "SELECT child_id, kind FROM dentries WHERE ws_id = ?1 AND parent_id = ?2",
                    )?;
                    let rows = stmt.query_map(params![ws_id as i64, node_id as i64], |r| {
                        Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u8))
                    })?;
                    for r in rows {
                        children.push(r?);
                    }
                }
                tx.execute(
                    "DELETE FROM dentries WHERE ws_id = ?1 AND parent_id = ?2",
                    params![ws_id as i64, node_id as i64],
                )?;
                stack.extend(children);
            }
            if let Some(row) = load_inode(tx, ws_id, node_id)? {
                if row.kind == KIND_FILE {
                    if row.storage_mode == STORAGE_CHUNKS && !row.manifest.is_empty() {
                        // Persist deferred chunk releases atomically inside the same transaction
                        // as the inode delete so a crash/failure never drifts refcounts.
                        for e in decode_manifest(&row.manifest)? {
                            enqueue_pending_chunk_release(tx, &chunk_hash(tx, e.id)?, 1)?;
                        }
                    } else if row.storage_mode == STORAGE_OVERLAY {
                        overlay_to_delete.push(node_id);
                    }
                }
            }
            tx.execute(
                "DELETE FROM inodes WHERE ws_id = ?1 AND inode_id = ?2",
                params![ws_id as i64, node_id as i64],
            )?;
        }
        Ok(removed)
    }

    #[allow(clippy::too_many_arguments)]
    fn import_dir_inner(
        self: &Arc<Self>,
        ws_id: u64,
        initial_next_inode: u64,
        target_segments: &[Vec<u8>],
        is_update: bool,
        canon_src: &Path,
        excludes: &[String],
        threads: usize,
        control: crate::ImportControl,
        progress_cb: Option<Box<dyn Fn(ImportProgress) + Send + Sync>>,
    ) -> Result<ImportSummary> {
        // R2: Acquire `pack.lock` FIRST, then check `active_mount_for_store`. Because `run_mount`
        // writes its active mount record while holding `pack.lock`, there is zero race window
        // between a starting mount and an `import`.
        let _pack_guard = self.acquire_pack_write_lock()?;
        if let Some(mp) = crate::mount::active_mount_for_store(&self.root) {
            return Err(Error::Other(format!(
                "refusing `import` while store is actively mounted at {mp}; unmount first"
            )));
        }
        // Complete any pending releases and scrub any unsealed packs left over from ANY workspace's
        // interrupted import BEFORE loading `KnownChunks` (R1).
        self.replay_pending_releases_locked()?;
        self.scrub_unsealed_packs_if_interrupted_locked()?;

        // Resolve/create optional target subpath inside `ws_id` AFTER acquiring `pack.lock` and
        // confirming no active mount. When `target_segments` is non-empty, parent directories are
        // auto-created and the final target component MUST NOT exist unless `is_update` is true.
        let mut initial_next_inode = initial_next_inode;
        let mut effective_is_update = is_update;
        let start_dir_inode: u64 = if target_segments.is_empty() {
            ROOT_INODE
        } else {
            let mut conn = self.meta.lock().unwrap();
            let tx = begin_write_tx(&mut conn)?;
            let ts = now_ns();
            let mut cur = ROOT_INODE;
            let parent_len = target_segments.len() - 1;
            for seg in &target_segments[..parent_len] {
                let folded = fold_bytes(seg);
                let existing: Option<(i64, i64)> = tx
                    .query_row(
                        "SELECT child_id, kind FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
                        params![ws_id as i64, cur as i64, folded.as_slice()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                match existing {
                    Some((cid, kind)) if kind as u8 == KIND_DIR => cur = cid as u64,
                    Some(_) => {
                        return Err(Error::InvalidInput(format!(
                            "target parent component {:?} is a file, not a directory",
                            String::from_utf8_lossy(seg)
                        )));
                    }
                    None => {
                        let new_id = initial_next_inode;
                        initial_next_inode += 1;
                        tx.execute(
                            "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, dirty_since_ns, pinned_overlay)
                             VALUES (?1, ?2, ?3, 0, 0, ?4, ?4, ?4, ?4, ?5, 0, 0)",
                            params![ws_id as i64, new_id as i64, i64::from(KIND_DIR), ts, i64::from(STORAGE_CHUNKS)],
                        )?;
                        tx.execute(
                            "INSERT INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
                             VALUES (?1, ?2, ?3, case_mask(?4), ?5, ?6)",
                            params![ws_id as i64, cur as i64, folded.as_slice(), seg.as_slice(), new_id as i64, i64::from(KIND_DIR)],
                        )?;
                        cur = new_id;
                    }
                }
            }
            let last_disp = target_segments.last().unwrap();
            let last_folded = fold_bytes(last_disp);
            let existing_leaf: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT child_id, kind FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
                    params![ws_id as i64, cur as i64, last_folded.as_slice()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let leaf_id = match existing_leaf {
                Some((cid, kind)) if kind as u8 == KIND_DIR && is_update => cid as u64,
                Some(_) => {
                    let pretty: Vec<String> = target_segments
                        .iter()
                        .map(|s| String::from_utf8_lossy(s).into_owned())
                        .collect();
                    return Err(Error::AlreadyExists(format!(
                        "target path {:?} already exists in workspace; choose a non-existent path or pass --update",
                        pretty.join("/")
                    )));
                }
                None => {
                    let new_id = initial_next_inode;
                    initial_next_inode += 1;
                    tx.execute(
                        "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, dirty_since_ns, pinned_overlay)
                         VALUES (?1, ?2, ?3, 0, 0, ?4, ?4, ?4, ?4, ?5, 0, 0)",
                        params![ws_id as i64, new_id as i64, i64::from(KIND_DIR), ts, i64::from(STORAGE_CHUNKS)],
                    )?;
                    tx.execute(
                        "INSERT INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
                         VALUES (?1, ?2, ?3, case_mask(?4), ?5, ?6)",
                        params![ws_id as i64, cur as i64, last_folded.as_slice(), last_disp.as_slice(), new_id as i64, i64::from(KIND_DIR)],
                    )?;
                    // Target directory is brand new and empty -> use the fastest fresh-import path!
                    effective_is_update = false;
                    new_id
                }
            };
            tx.execute(
                "UPDATE workspaces SET next_inode = MAX(next_inode, ?1) WHERE ws_id = ?2",
                params![initial_next_inode as i64, ws_id as i64],
            )?;
            tx.commit()?;
            leaf_id
        };
        let is_update = effective_is_update;

        // Q3 / R3 / Problem 5: Look up `import_state` in O(1) by `ws_id` PK (no full `inodes` scan!)
        // to determine both whether a prior import into THIS `ws_id` was interrupted (`in_progress != 0`)
        // and the monotonic `epoch` watermark:
        // - `None`: prior import finished cleanly -> normal `(size, mtime, attrs)` fast-skip.
        // - `Some(0)`: legacy/unknown interrupted epoch -> conservatively re-verify all files.
        // - `Some(floor > 0)`: re-verify ONLY files with `import_epoch >= floor` (R3)!
        // If recovering from a crash, preserve `floor` in `import_state.epoch` until this import
        // finishes cleanly so back-to-back crashes never lose track of earlier unverified epochs!
        let (interrupted_epoch_floor, current_epoch): (Option<i64>, i64) = {
            let mut conn = self.meta.lock().unwrap();
            let prev_state: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT in_progress, epoch FROM import_state WHERE ws_id = ?1",
                    params![ws_id as i64],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()?;
            let (prev_floor, prev_epoch) = match prev_state {
                Some((in_prog, ep)) if in_prog != 0 => (Some(ep), ep),
                Some((_, ep)) => (None, ep),
                None => (None, 0),
            };
            let cur_ep = now_ns().max(1).max(prev_epoch.saturating_add(1));
            let persisted_floor = prev_floor.unwrap_or(cur_ep);
            crate::meta::with_full_sync(&mut conn, |conn| {
                let tx = begin_write_tx(conn)?;
                tx.execute(
                    "INSERT OR REPLACE INTO import_state (ws_id, in_progress, epoch, scrubbed) VALUES (?1, 1, ?2, 0)",
                    params![ws_id as i64, persisted_floor],
                )?;
                tx.commit()?;
                Ok(())
            })?;
            (prev_floor, cur_ep)
        };

        struct ExistingChild {
            display_name: Vec<u8>,
            inode_id: u64,
            kind: u8,
            size: u64,
            written_ns: i64,
            attributes: u32,
            storage_mode: u8,
            import_epoch: i64,
        }

        struct ImportFileJob {
            parent_id: u64,
            inode_id: u64,
            display_name: Vec<u8>,
            folded_name: Vec<u8>,
            path: PathBuf,
            size: u64,
            attributes: u32,
            created_ns: i64,
            written_ns: i64,
            pinned_overlay: bool,
            /// `Some(old_storage_mode)` when replacing an existing file inode in place.
            replacing_mode: Option<u8>,
            split_from: Option<u64>,
        }

        struct NewChunkBlob {
            hash: Hash32,
            codec: Codec,
            raw_len: u32,
            stored: Vec<u8>,
            _permit: BudgetPermit,
        }

        struct PreparedFile {
            parent_id: u64,
            inode_id: u64,
            display_name: Vec<u8>,
            folded_name: Vec<u8>,
            size: u64,
            attributes: u32,
            created_ns: i64,
            written_ns: i64,
            storage_mode: u8,
            pinned_overlay: bool,
            replacing_mode: Option<u8>,
            split_from: Option<u64>,
            entries: Vec<ManifestEntry>,
        }

        enum ImportMsg {
            Chunk(NewChunkBlob),
            File(PreparedFile),
        }

        // Lazy-load `KnownChunks` on first file that actually needs chunking so a 0-change
        // `import --update` finishes without even scanning the `chunks` table!
        let lazy_known: Arc<Mutex<Option<Arc<KnownChunks>>>> = Arc::new(Mutex::new(None));
        if !is_update {
            let conn = self.meta.lock().unwrap();
            *lazy_known.lock().unwrap() = Some(Arc::new(KnownChunks::load(&conn)?));
        }

        let files_done = Arc::new(AtomicU64::new(0));
        let unchanged_done = Arc::new(AtomicU64::new(0));
        let updated_done = Arc::new(AtomicU64::new(0));
        let removed_done = Arc::new(AtomicU64::new(0));
        let excluded_done = Arc::new(AtomicU64::new(0));
        let dirs_done = Arc::new(AtomicU64::new(1)); // root dir
        let logical_done = Arc::new(AtomicU64::new(0));
        let unique_done = Arc::new(AtomicU64::new(0));
        let unique_chunks_done = Arc::new(AtomicU64::new(0));
        let stored_done = Arc::new(AtomicU64::new(0));
        let pinned_done = Arc::new(AtomicU64::new(0));
        let errors_done = Arc::new(AtomicU64::new(0));

        let next_inode = Arc::new(AtomicU64::new(initial_next_inode));

        // Channel: walker -> workers
        let (job_tx, job_rx) = mpsc::sync_channel::<ImportFileJob>(256);
        let job_rx = Arc::new(Mutex::new(job_rx));

        // Streaming chunk/file channel: workers -> committer, strictly byte-bounded by `budget`.
        let (prep_tx, prep_rx) = mpsc::sync_channel::<ImportMsg>(512);
        // Scale in-flight chunk byte budget with worker parallelism (4 MiB for 2 threads so small
        // imports stay tightly memory-bounded, up to 32 MiB for 16-core saturation).
        let budget_bytes = (threads.saturating_mul(2 * 1024 * 1024))
            .clamp(IMPORT_INFLIGHT_BYTE_BUDGET, 32 * 1024 * 1024);
        let budget = Arc::new(ByteBudget::new(budget_bytes));

        let monitor = Arc::new(crate::import_monitor::Monitor::new(threads));
        let _reporter = progress_cb.map(|cb| {
            let f = Arc::clone(&files_done);
            let unc = Arc::clone(&unchanged_done);
            let upd = Arc::clone(&updated_done);
            let rem = Arc::clone(&removed_done);
            let exc = Arc::clone(&excluded_done);
            let d = Arc::clone(&dirs_done);
            let l = Arc::clone(&logical_done);
            let u = Arc::clone(&unique_done);
            let s = Arc::clone(&stored_done);
            let p = Arc::clone(&pinned_done);
            let e = Arc::clone(&errors_done);
            crate::import_monitor::Reporter::start(monitor.clone(), cb, move || ImportProgress {
                        pipeline: Default::default(),
                        files: f.load(Ordering::Relaxed),
                        unchanged_files: unc.load(Ordering::Relaxed),
                        updated_files: upd.load(Ordering::Relaxed),
                        removed_entries: rem.load(Ordering::Relaxed),
                        excluded_entries: exc.load(Ordering::Relaxed),
                        dirs: d.load(Ordering::Relaxed),
                        logical_bytes: l.load(Ordering::Relaxed),
                        new_unique_bytes: u.load(Ordering::Relaxed),
                        stored_bytes: s.load(Ordering::Relaxed),
                        overlay_pinned_files: p.load(Ordering::Relaxed),
                        errors: e.load(Ordering::Relaxed),
            })
        });
        *monitor.stage.lock().unwrap() = "scan";

        // Opening this connection can fail. Do so before spawning the pipeline.
        let walker_ro_conn = if is_update { Some(self.open_readonly_conn()?) } else { None };

        // Spawn chunking + compression workers.
        let codec = self.config.codec;
        // M8: Collect copied pinned overlay file paths during worker phase and `sync_data()` them
        // in parallel at the end of `import_dir_inner` right before the final `synchronous = FULL`
        // commit instead of paying a blocking `FlushFileBuffers` syscall per file mid-import.
        let pinned_sync_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let mut workers = Vec::with_capacity(threads);
        for worker in 0..threads {
            let meter = monitor.clone();
            let control = control.clone();
            let rx = Arc::clone(&job_rx);
            let tx = prep_tx.clone();
            let lazy_known = Arc::clone(&lazy_known);
            let store = Arc::clone(self);
            let errs = Arc::clone(&errors_done);
            let budget_w = Arc::clone(&budget);
            let pinned_sync_w = Arc::clone(&pinned_sync_paths);
            workers.push(std::thread::spawn(move || {
                let mut file_buf = Vec::new();
                let mut cached_known: Option<Arc<KnownChunks>> = None;
                loop {
                    if budget_w.is_cancelled() || control.cancelled() {
                        break;
                    }
                    *meter.workers[worker].lock().unwrap() = None;
                    let job = { rx.lock().unwrap().recv() };
                    let Ok(job) = job else {
                        break;
                    };
                    if budget_w.is_cancelled() || control.cancelled() {
                        break;
                    }
                    *meter.workers[worker].lock().unwrap() = Some((Instant::now(), job.inode_id, job.pinned_overlay));
                    if job.pinned_overlay {
                        // Copy hot DB file directly into the workspace's local sparse overlay.
                        let copy_res = (|| -> Result<u64> {
                            let dst = store.overlay.file_path(ws_id, job.inode_id);
                            if let Some(p) = dst.parent() {
                                fs::create_dir_all(p)?;
                            }
                            let copied = if control.stream {
                                let src = File::open(&job.path)?;
                                let out = File::create_new(&dst)?;
                                match meter.copy_stream(&control, src, out, &mut file_buf) {
                                    Ok(len) if len == job.size => len,
                                    result => {
                                        let _ = fs::remove_file(&dst);
                                        result?;
                                        return Err(Error::Other("pinned source size changed".into()));
                                    }
                                }
                            } else {
                                let n = fs::copy(&job.path, &dst)?;
                                meter.copied_bytes.fetch_add(n, Ordering::Relaxed);
                                n
                            };
                            if let Ok(f) = fs::OpenOptions::new().write(true).open(&dst) {
                                let _ = layerfs_win32_host::set_sparse_file(&f);
                            }
                            pinned_sync_w.lock().unwrap().push(dst);
                            Ok(copied)
                        })();
                        match copy_res {
                            Ok(actual_len) => {
                                let _ = tx.send(ImportMsg::File(PreparedFile {
                                    parent_id: job.parent_id,
                                    inode_id: job.inode_id,
                                    display_name: job.display_name,
                                    folded_name: job.folded_name,
                                    size: actual_len,
                                    attributes: job.attributes,
                                    created_ns: job.created_ns,
                                    written_ns: job.written_ns,
                                    storage_mode: STORAGE_OVERLAY,
                                    pinned_overlay: true,
                                    replacing_mode: job.replacing_mode,
                                    split_from: job.split_from,
                                    entries: Vec::new(),
                                }));
                            }
                            Err(_) if control.cancelled() => break,
                            Err(err) => {
                                let n = errs.fetch_add(1, Ordering::Relaxed);
                                if n < 50 {
                                    eprintln!(
                                        "  [import error] copy pinned {}: {err}",
                                        job.path.display()
                                    );
                                }
                            }
                        }
                        continue;
                    }

                    // Ensure `KnownChunks` is loaded on first chunked file.
                    let known = match &cached_known {
                        Some(k) => Arc::clone(k),
                        None => {
                            let mut guard = lazy_known.lock().unwrap();
                            if guard.is_none() {
                                let conn = store.meta.lock().unwrap();
                                match KnownChunks::load(&conn) {
                                    Ok(loaded) => *guard = Some(Arc::new(loaded)),
                                    Err(err) => {
                                        let n = errs.fetch_add(1, Ordering::Relaxed);
                                        if n < 50 {
                                            eprintln!("  [import error] load chunk index: {err}");
                                        }
                                        continue;
                                    }
                                }
                            }
                            let k = Arc::clone(guard.as_ref().unwrap());
                            cached_known = Some(Arc::clone(&k));
                            k
                        }
                    };

                    let prep_res = (|| -> Result<(u64, Vec<ManifestEntry>)> {
                        let mut file = File::open(&job.path)?;
                        let mut entries = Vec::new();
                        let mut file_seen: HashSet<Hash32> = HashSet::new();

                        // Stream each newly compressed chunk immediately to the committer under
                        // RAII `ByteBudget` backpressure so peak RAM stays O(1) and failures wake
                        // all waiters immediately without deadlocking!
                        let mut handle_chunk = |chunk: &[u8]| -> Result<()> {
                            if budget_w.is_cancelled() || control.cancelled() {
                                return Err(Error::Other("import cancelled".into()));
                            }
                            meter.chunk_bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                            let hash = blake3_hash(chunk);
                            let raw_len = chunk.len() as u32;
                            entries.push(ManifestEntry { hash, raw_len });
                            if !known.contains(&hash) && file_seen.insert(hash) {
                                let (actual_codec, stored) = compress_chunk(codec, chunk)?;
                                let charge = stored.len().max(1);
                                let Some(permit) = budget_w.acquire(charge) else {
                                    return Err(Error::Other("import cancelled".into()));
                                };
                                if tx
                                    .send(ImportMsg::Chunk(NewChunkBlob {
                                        hash,
                                        codec: actual_codec,
                                        raw_len,
                                        stored,
                                        _permit: permit,
                                    }))
                                    .is_err()
                                {
                                    return Err(Error::Other("import committer disconnected".into()));
                                }
                            }
                            Ok(())
                        };

                        let actual_len = if job.size <= IN_MEMORY_IMPORT_LIMIT {
                            file_buf.clear();
                            file.read_to_end(&mut file_buf)?;
                            let len = file_buf.len() as u64;
                            if len > 0 {
                                let mut chunk_err: Option<Error> = None;
                                chunk_bytes(&file_buf, |c| {
                                    if chunk_err.is_none() {
                                        if let Err(e) = handle_chunk(c) {
                                            chunk_err = Some(e);
                                        }
                                    }
                                });
                                if let Some(e) = chunk_err {
                                    return Err(e);
                                }
                            }
                            if file_buf.capacity() > IN_MEMORY_IMPORT_LIMIT as usize {
                                file_buf.shrink_to(IN_MEMORY_IMPORT_LIMIT as usize);
                            }
                            len
                        } else {
                            chunk_reader(&mut file, handle_chunk)?
                        };
                        Ok((actual_len, entries))
                    })();

                    match prep_res {
                        Ok((actual_len, entries)) => {
                            let _ = tx.send(ImportMsg::File(PreparedFile {
                                parent_id: job.parent_id,
                                inode_id: job.inode_id,
                                display_name: job.display_name,
                                folded_name: job.folded_name,
                                size: actual_len,
                                attributes: job.attributes,
                                created_ns: job.created_ns,
                                written_ns: job.written_ns,
                                storage_mode: STORAGE_CHUNKS,
                                pinned_overlay: false,
                                replacing_mode: job.replacing_mode,
                                split_from: job.split_from,
                                entries,
                            }));
                        }
                        Err(err) => {
                            if budget_w.is_cancelled() || control.cancelled() {
                                break;
                            }
                            let n = errs.fetch_add(1, Ordering::Relaxed);
                            if n < 50 {
                                eprintln!("  [import error] read {}: {err}", job.path.display());
                            }
                        }
                    }
                }
            }));
        }
        // Release parent thread's receiver handle so that if all workers exit on cancellation,
        // `job_rx` drops immediately and unblocks any walker waiting on a full `job_tx.send()`.
        drop(job_rx);
        drop(prep_tx);

        // Split import commit into two pipelined stages so pack appends & worker permits keep
        // flowing while SQLite commits the previous batch:
        //   Stage 2 (`pack_writer`): appends new unique chunks to `.pack`, flushes, and hands off
        //                            a `CommitBatch` over `commit_tx`.
        //   Stage 3 (`sql_committer`): commits `CommitBatch`es in SQLite, publishes `KnownChunks`,
        //                              cleans replaced overlays, and replays `pending_chunk_releases`.
        struct CommitBatch {
            files: Vec<PreparedFile>,
            written_locs: HashMap<Hash32, ChunkLoc>,
            pack_updates: Vec<(u64, u64, bool)>,
        }

        let (commit_tx, commit_rx) = mpsc::sync_channel::<CommitBatch>(4);

        // Stage 2: sequential pack writer thread.
        // R2-7: Publishes each newly appended `chunk.hash` into `KnownChunks` IMMEDIATELY after
        // `pw.append()` succeeds! Because `prep_rx -> pack_writer -> commit_tx -> sql_committer`
        // is strictly FIFO and `sql_committer` carries `unclaimed_locs` across batches, any
        // subsequent worker that sees `known.contains(&hash)` skips redundant compression &
        // transport while its `ImportMsg::File` is guaranteed to arrive AFTER `hash`'s `ChunkLoc`
        // is already in `unclaimed_locs` or SQLite `chunks`.
        let store_pw = Arc::clone(self);
        let known_pw = Arc::clone(&lazy_known);
        let budget_pw = Arc::clone(&budget);
        let u_pw = Arc::clone(&unique_done);
        let uc_pw = Arc::clone(&unique_chunks_done);
        let s_pw = Arc::clone(&stored_done);
        let pack_meter = monitor.clone();
        let pack_writer = std::thread::spawn(move || -> Result<()> {
            let mut cancel_on_exit = CancelOnExit::new(Arc::clone(&budget_pw));
            let mut batch: Vec<PreparedFile> = Vec::with_capacity(256);
            let mut pending_written_locs: HashMap<Hash32, ChunkLoc> = HashMap::new();
            let mut batch_pack_bytes: u64 = 0;
            let mut cached_known: Option<Arc<KnownChunks>> = None;

            let send_batch = |batch: &mut Vec<PreparedFile>,
                              pending_written_locs: &mut HashMap<Hash32, ChunkLoc>,
                              batch_pack_bytes: &mut u64|
             -> Result<()> {
                if batch.is_empty() && pending_written_locs.is_empty() {
                    return Ok(());
                }
                let pack_updates = {
                    let mut pw = store_pw.packs.writer();
                    pw.flush()?;
                    pw.take_pack_updates()
                };
                let written_locs = std::mem::take(pending_written_locs);
                let files = std::mem::replace(batch, Vec::with_capacity(256));
                *batch_pack_bytes = 0;
                commit_tx
                    .send(CommitBatch {
                        files,
                        written_locs,
                        pack_updates,
                    })
                    .map_err(|_| Error::Other("import SQLite committer disconnected".into()))
            };

            while let Ok(msg) = prep_rx.recv() {
                if budget_pw.is_cancelled() {
                    break;
                }
                match msg {
                    ImportMsg::Chunk(chunk) => {
                        if cached_known.is_none() {
                            cached_known = known_pw.lock().unwrap().clone();
                        }
                        let already_present = pending_written_locs.contains_key(&chunk.hash)
                            || cached_known
                                .as_ref()
                                .is_some_and(|k| k.contains(&chunk.hash));
                        if !already_present {
                            let loc = store_pw.packs.writer().append(
                                &chunk.hash,
                                chunk.codec,
                                chunk.raw_len,
                                &chunk.stored,
                            )?;
                            pack_meter.packed_bytes.fetch_add(chunk.stored.len() as u64, Ordering::Relaxed);
                            pending_written_locs.insert(chunk.hash, loc);
                            if let Some(ref k) = cached_known {
                                k.insert_one(chunk.hash);
                            }
                            uc_pw.fetch_add(1, Ordering::Relaxed);
                            u_pw.fetch_add(u64::from(chunk.raw_len), Ordering::Relaxed);
                            s_pw.fetch_add(chunk.stored.len() as u64, Ordering::Relaxed);
                            batch_pack_bytes =
                                batch_pack_bytes.saturating_add(chunk.stored.len() as u64);
                        }
                        // Dropping `chunk` immediately releases its RAII `BudgetPermit` before SQLite commits!
                        drop(chunk);
                    }
                    ImportMsg::File(item) => {
                        batch.push(item);
                        if batch.len() >= IMPORT_COMMIT_BATCH
                            || batch_pack_bytes >= IMPORT_COMMIT_MAX_BYTES
                        {
                            send_batch(
                                &mut batch,
                                &mut pending_written_locs,
                                &mut batch_pack_bytes,
                            )?;
                        }
                    }
                }
            }
            if budget_pw.is_cancelled() {
                return Ok(());
            }
            send_batch(&mut batch, &mut pending_written_locs, &mut batch_pack_bytes)?;
            drop(commit_tx);
            cancel_on_exit.disarm();
            Ok(())
        });

        // Stage 3: sequential SQLite metadata committer thread.
        let store_c = Arc::clone(self);
        let budget_c = Arc::clone(&budget);
        let f_c = Arc::clone(&files_done);
        let upd_c = Arc::clone(&updated_done);
        let l_c = Arc::clone(&logical_done);
        let p_c = Arc::clone(&pinned_done);
        let sql_meter = monitor.clone();
        let committer = std::thread::spawn(move || -> Result<()> {
            // Ensure ANY abnormal exit from committer (including `?` SQL errors or panics)
            // immediately cancels `ByteBudget` and wakes all blocked workers/pack_writer!
            let mut cancel_on_exit = CancelOnExit::new(Arc::clone(&budget_c));
            // Chunks written to `.pack` by `pack_writer` whose owning worker file hasn't arrived
            // in a batch yet stay here across batches until their `PreparedFile` commits.
            let mut unclaimed_locs: HashMap<Hash32, ChunkLoc> = HashMap::new();

            while let Ok(cb) = commit_rx.recv() {
                if budget_c.is_cancelled() {
                    break;
                }
                unclaimed_locs.extend(cb.written_locs);
                let mut overlays_to_remove: Vec<u64> = Vec::new();
                {
                    let mut conn = store_c.meta.lock().unwrap();
                    let tx = begin_write_tx(&mut conn)?;
                    upsert_pack_updates(&tx, &cb.pack_updates)?;

                    // Collect old chunk refs from modified files being replaced in place.
                    // Corrupt chunks remain in `chunks` with `corrupt = 1` and their exact
                    // `refcount`, so old refs always cancel against new refs cleanly and any
                    // freshly written `unclaimed_locs` entry repairs the row in-place!
                    let mut old_refs: HashMap<Hash32, u64> = HashMap::new();
                    for item in &cb.files {
                        if let Some(old_mode) = item.replacing_mode {
                            if old_mode == STORAGE_CHUNKS {
                                if let Some(old_row) = load_inode(&tx, ws_id, item.inode_id)? {
                                    if !old_row.manifest.is_empty() {
                                        for e in decode_manifest(&old_row.manifest)? {
                                            *old_refs.entry(chunk_hash(&tx, e.id)?).or_insert(0) +=
                                                1;
                                        }
                                    }
                                }
                            } else if old_mode == STORAGE_OVERLAY
                                && item.storage_mode == STORAGE_CHUNKS
                            {
                                overlays_to_remove.push(item.inode_id);
                            }
                        }
                    }

                    // Aggregate new refcount additions directly from `item.entries`.
                    let mut new_refs: HashMap<Hash32, u64> = HashMap::new();
                    for item in &cb.files {
                        if item.storage_mode == STORAGE_CHUNKS {
                            for e in &item.entries {
                                *new_refs.entry(e.hash).or_insert(0) += 1;
                            }
                        }
                    }

                    // Compute NET refcount deltas: reused chunks cancel out before touching SQLite,
                    // and any net decrements are recorded DURABLY in `pending_chunk_releases` inside
                    // this same transaction so crash/failure recovery is always exact!
                    // Even when `add == 0`, if `unclaimed_locs` has a freshly written copy of `hash`
                    // (e.g. repairing a `corrupt = 1` row in-place), pass `loc` to `upsert_chunk_ref`!
                    for (hash, mut add) in new_refs {
                        if let Some(old_cnt) = old_refs.get_mut(&hash) {
                            let cancel = add.min(*old_cnt);
                            add -= cancel;
                            *old_cnt -= cancel;
                        }
                        if add > 0 {
                            let cancelled = cancel_pending_chunk_release(&tx, &hash, add)?;
                            add -= cancelled;
                        }
                        let loc = unclaimed_locs.remove(&hash);
                        if add > 0 || loc.is_some() {
                            upsert_chunk_ref(&tx, &hash, loc, add)?;
                        }
                    }
                    for (hash, dec) in old_refs {
                        if dec > 0 {
                            enqueue_pending_chunk_release(&tx, &hash, dec)?;
                        }
                    }

                    {
                        let mut ins_inode = tx.prepare_cached(
                            "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, inline_chunk_id, chunk_count, dirty_since_ns, pinned_overlay, import_epoch)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?15, ?12, ?13, ?14)
                             ON CONFLICT(ws_id,inode_id) DO UPDATE SET
                               size=excluded.size, attributes=excluded.attributes, created_ns=excluded.created_ns,
                               accessed_ns=excluded.accessed_ns, written_ns=excluded.written_ns, changed_ns=excluded.changed_ns,
                               storage_mode=excluded.storage_mode, inline_chunk_id=excluded.inline_chunk_id,
                               chunk_count=excluded.chunk_count, dirty_since_ns=excluded.dirty_since_ns,
                               pinned_overlay=excluded.pinned_overlay, import_epoch=excluded.import_epoch",
                        )?;
                        let mut ins_dentry = tx.prepare_cached(
                            "INSERT OR REPLACE INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
                             VALUES (?1, ?2, ?3, case_mask(?4), ?5, ?6)",
                        )?;
                        for item in &cb.files {
                            let dirty_since = if item.storage_mode == STORAGE_OVERLAY {
                                item.written_ns
                            } else {
                                0
                            };
                            let blob = encode_manifest(&tx, &item.entries)?;
                            let (inline, count) = store_manifest(&tx, ws_id, item.inode_id, &blob)?;
                            ins_inode.execute(params![
                                ws_id as i64,
                                item.inode_id as i64,
                                i64::from(KIND_FILE),
                                item.size as i64,
                                i64::from(item.attributes),
                                item.created_ns,
                                item.written_ns,
                                item.written_ns,
                                item.written_ns,
                                i64::from(item.storage_mode),
                                inline,
                                dirty_since,
                                i64::from(item.pinned_overlay),
                                current_epoch,
                                count,
                            ])?;
                            if let Some(old) = item.split_from {
                                Self::delete_subtree(
                                    &tx,
                                    ws_id,
                                    item.parent_id,
                                    &item.folded_name,
                                    old,
                                    KIND_FILE,
                                    &mut overlays_to_remove,
                                )?;
                            }
                            ins_dentry.execute(params![
                                ws_id as i64,
                                item.parent_id as i64,
                                item.folded_name.as_slice(),
                                item.display_name.as_slice(),
                                item.inode_id as i64,
                                i64::from(KIND_FILE),
                            ])?;
                            f_c.fetch_add(1, Ordering::Relaxed);
                            if item.replacing_mode.is_some() || item.split_from.is_some() {
                                upd_c.fetch_add(1, Ordering::Relaxed);
                            }
                            l_c.fetch_add(item.size, Ordering::Relaxed);
                            if item.pinned_overlay {
                                p_c.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    tx.commit()?;
                    sql_meter.committed.fetch_add(cb.files.len() as u64, Ordering::Relaxed);
                }
                for old_id in overlays_to_remove {
                    let _ = store_c.overlay.remove_file(ws_id, old_id);
                }
            }
            if budget_c.is_cancelled() {
                return Ok(());
            }

            // Account any orphaned chunks left in `unclaimed_locs` (e.g. a worker hit a read error
            // mid-file after sending an earlier chunk) as `packs.dead_bytes` so `gc()` reclaims them.
            if !unclaimed_locs.is_empty() {
                let mut dead_by_pack: HashMap<u64, u64> = HashMap::new();
                for loc in unclaimed_locs.values() {
                    let rec = RECORD_HEADER_BYTES as u64 + u64::from(loc.stored_len);
                    *dead_by_pack.entry(loc.pack_id).or_insert(0) += rec;
                }
                let mut conn = store_c.meta.lock().unwrap();
                let tx = begin_write_tx(&mut conn)?;
                {
                    let mut add_dead = tx.prepare_cached(
                        "UPDATE packs SET dead_bytes = dead_bytes + ?1 WHERE pack_id = ?2",
                    )?;
                    for (pid, dead) in dead_by_pack {
                        add_dead.execute(params![dead as i64, pid as i64])?;
                    }
                }
                tx.commit()?;
            }

            // All workers & pack_writer have exited: apply and clear all durably queued `pending_chunk_releases`.
            store_c.replay_pending_releases_locked()?;
            cancel_on_exit.disarm();
            Ok(())
        });

        type PendingDir = (u64, u64, Vec<u8>, Vec<u8>, i64, i64);
        // Walk source directory tree, batch-inserting directories and feeding file jobs to workers.
        let mut dir_stack: Vec<(PathBuf, u64, String)> =
            vec![(canon_src.to_path_buf(), start_dir_inode, String::new())];
        let mut pending_dirs: Vec<PendingDir> = Vec::with_capacity(1024);

        let flush_dirs = |pending: &mut Vec<PendingDir>| -> Result<()> {
            if pending.is_empty() {
                return Ok(());
            }
            let mut conn = self.meta.lock().unwrap();
            let tx = begin_write_tx(&mut conn)?;
            {
                let mut ins_inode = tx.prepare_cached(
                    "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, dirty_since_ns, pinned_overlay)
                     VALUES (?1, ?2, ?3, 0, 0, ?4, ?5, ?5, ?5, ?6, 0, 0)",
                )?;
                let mut ins_dentry = tx.prepare_cached(
                    "INSERT OR REPLACE INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
                     VALUES (?1, ?2, ?3, case_mask(?4), ?5, ?6)",
                )?;
                for &(parent_id, inode_id, ref disp, ref folded, c_ns, w_ns) in pending.iter() {
                    ins_inode.execute(params![
                        ws_id as i64,
                        inode_id as i64,
                        i64::from(KIND_DIR),
                        c_ns,
                        w_ns,
                        i64::from(STORAGE_CHUNKS),
                    ])?;
                    ins_dentry.execute(params![
                        ws_id as i64,
                        parent_id as i64,
                        folded.as_slice(),
                        disp.as_slice(),
                        inode_id as i64,
                        i64::from(KIND_DIR),
                    ])?;
                }
            }
            tx.commit()?;
            pending.clear();
            Ok(())
        };

        // Wrap the ENTIRE walker in a closure so EVERY early `?` error exit cancels the pipeline,
        // closes channels, and joins all workers + committer + progress BEFORE releasing `pack.lock`!
        let exclude_filter = CompiledFilter::compile(excludes);
        let walk_res: Result<()> = (|| {
            while let Some((dir_path, parent_id, rel_dir)) = dir_stack.pop() {
                if budget.is_cancelled() || control.cancelled() {
                    break;
                }
                // In `--update` mode, load existing children via a dedicated read-only WAL
                // connection so directory enumeration never contends with `committer` on `self.meta`.
                let mut existing_children: HashMap<Vec<u8>, ExistingChild> = if is_update {
                    flush_dirs(&mut pending_dirs)?;
                    let ro = walker_ro_conn.as_ref().unwrap();
                    let mut stmt = ro.prepare_cached(
                        "SELECT d.folded_name, display_name(d.folded_name,d.case_mask), d.child_id, d.kind, i.size, i.written_ns, i.attributes, i.storage_mode, i.import_epoch
                         FROM dentries d
                         JOIN inodes i ON i.ws_id = d.ws_id AND i.inode_id = d.child_id
                         WHERE d.ws_id = ?1 AND d.parent_id = ?2",
                    )?;
                    let rows = stmt.query_map(params![ws_id as i64, parent_id as i64], |r| {
                        Ok((
                            r.get::<_, Vec<u8>>(0)?,
                            ExistingChild {
                                display_name: r.get(1)?,
                                inode_id: r.get::<_, i64>(2)? as u64,
                                kind: r.get::<_, i64>(3)? as u8,
                                size: r.get::<_, i64>(4)? as u64,
                                written_ns: r.get(5)?,
                                attributes: r.get::<_, i64>(6)? as u32,
                                storage_mode: r.get::<_, i64>(7)? as u8,
                                import_epoch: r.get(8)?,
                            },
                        ))
                    })?;
                    let mut map = HashMap::new();
                    for r in rows {
                        let (k, v) = r?;
                        map.insert(k, v);
                    }
                    map
                } else {
                    HashMap::new()
                };

                let entries = match fs::read_dir(&dir_path) {
                    Ok(rd) => rd,
                    Err(err) => {
                        let n = errors_done.fetch_add(1, Ordering::Relaxed);
                        if n < 50 {
                            eprintln!("  [import error] read_dir {}: {err}", dir_path.display());
                        }
                        continue;
                    }
                };
                for entry in entries {
                    monitor.scanned.fetch_add(1, Ordering::Relaxed);
                    if budget.is_cancelled() || control.cancelled() {
                        break;
                    }
                    let entry = match entry {
                        Ok(e) => e,
                        Err(err) => {
                            let n = errors_done.fetch_add(1, Ordering::Relaxed);
                            if n < 50 {
                                eprintln!(
                                    "  [import error] read_dir entry in {}: {err}",
                                    dir_path.display()
                                );
                            }
                            continue;
                        }
                    };
                    let child_path = entry.path();
                    // On Windows, `entry.file_type()` and `entry.metadata()` reuse `WIN32_FIND_DATAW`
                    // from `FindNextFileW` with zero extra `CreateFileW` syscalls!
                    let ft = match entry.file_type() {
                        Ok(ft) => ft,
                        Err(err) => {
                            let n = errors_done.fetch_add(1, Ordering::Relaxed);
                            if n < 50 {
                                eprintln!(
                                    "  [import error] file_type {}: {err}",
                                    child_path.display()
                                );
                            }
                            continue;
                        }
                    };
                    #[cfg(not(windows))]
                    if ft.is_symlink() {
                        continue;
                    }
                    let meta = match entry.metadata() {
                        Ok(m) => m,
                        Err(err) => {
                            let n = errors_done.fetch_add(1, Ordering::Relaxed);
                            if n < 50 {
                                eprintln!(
                                    "  [import error] metadata {}: {err}",
                                    child_path.display()
                                );
                            }
                            continue;
                        }
                    };
                    let name_os = entry.file_name();
                    let Some(name_str) = name_os.to_str() else {
                        let n = errors_done.fetch_add(1, Ordering::Relaxed);
                        if n < 50 {
                            eprintln!(
                                "  [import error] non-UTF-8 filename: {}",
                                child_path.display()
                            );
                        }
                        continue;
                    };
                    let rel_path = if rel_dir.is_empty() {
                        name_str.to_owned()
                    } else {
                        format!("{rel_dir}/{name_str}")
                    };
                    if exclude_filter.matches(&rel_path) {
                        excluded_done.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let display_name = name_str.as_bytes().to_vec();
                    let folded_name = fold_bytes(&display_name);
                    let created_ns = meta
                        .created()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or_else(now_ns, |d| d.as_nanos().min(i64::MAX as u128) as i64);
                    let written_ns = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or_else(now_ns, |d| d.as_nanos().min(i64::MAX as u128) as i64);

                    let prev = if is_update {
                        existing_children.remove(&folded_name)
                    } else {
                        None
                    };

                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        if meta.file_attributes() & fs_winfsp::file_info::REPARSE != 0 {
                            let raw = crate::reparse::read_host(&child_path)?;
                            let dir = meta.file_attributes() & 0x10 != 0;
                            let kind = if dir { KIND_DIR } else { KIND_FILE };
                            let tag = crate::reparse::validate(&raw, dir).ok_or_else(|| {
                                Error::InvalidInput(format!("unsupported reparse point: {}", child_path.display()))
                            })?;
                            let attrs = crate::reparse::bits(tag)
                                | (meta.file_attributes() & fs_semantics::attributes::WRITABLE);
                            let count = if dir { &dirs_done } else { &files_done };
                            count.fetch_add(1, Ordering::Relaxed);
                            flush_dirs(&mut pending_dirs)?;
                            let mut ov = Vec::new();
                            let mut conn = self.meta.lock().unwrap();
                            let tx = begin_write_tx(&mut conn)?;
                            if let Some(p) = prev {
                                // Targets can change without changing size or last-write time.
                                if p.kind == kind && p.attributes == attrs && p.written_ns == written_ns
                                    && p.display_name == display_name
                                    && crate::reparse::load(&tx, ws_id, p.inode_id)?.as_ref() == Some(&raw)
                                {
                                    if !dir {
                                        unchanged_done.fetch_add(1, Ordering::Relaxed);
                                    }
                                    tx.commit()?;
                                    continue;
                                }
                                let n = Self::delete_subtree(&tx, ws_id, parent_id, &folded_name,
                                    p.inode_id, p.kind, &mut ov)?;
                                removed_done.fetch_add(n, Ordering::Relaxed);
                            }
                            let id = next_inode.fetch_add(1, Ordering::Relaxed);
                            tx.execute(
                                "INSERT INTO inodes (ws_id,inode_id,kind,size,attributes,created_ns,accessed_ns,
                                    written_ns,changed_ns,storage_mode,dirty_since_ns,pinned_overlay)
                                 VALUES (?1,?2,?3,0,?4,?5,?6,?6,?6,0,0,0)",
                                params![ws_id as i64, id as i64, kind, attrs, created_ns, written_ns],
                            )?;
                            tx.execute("INSERT INTO dentries VALUES(?1,?2,?3,case_mask(?4),?5,?6)",
                                params![ws_id as i64, parent_id as i64, folded_name, display_name, id as i64, kind])?;
                            crate::reparse::put(&tx, ws_id, id, &raw)?;
                            tx.commit()?;
                            drop(conn);
                            for old_id in ov {
                                let _ = self.overlay.remove_file(ws_id, old_id);
                            }
                            continue;
                        }
                    }

                    if ft.is_dir() {
                        dirs_done.fetch_add(1, Ordering::Relaxed);
                        if let Some(p) = prev {
                            if p.kind == KIND_DIR && p.attributes & fs_winfsp::file_info::REPARSE == 0 {
                                if p.display_name != display_name {
                                    let conn = self.meta.lock().unwrap();
                                    conn.execute(
                                        "UPDATE dentries SET case_mask = case_mask(?1) WHERE ws_id = ?2 AND parent_id = ?3 AND folded_name = ?4",
                                        params![display_name.as_slice(), ws_id as i64, parent_id as i64, folded_name.as_slice()],
                                    )?;
                                }
                                dir_stack.push((child_path, p.inode_id, rel_path));
                                continue;
                            }
                            // Replace a file or directory link with a real directory.
                            let mut ov = Vec::new();
                            {
                                let mut conn = self.meta.lock().unwrap();
                                let tx = begin_write_tx(&mut conn)?;
                                let n = Self::delete_subtree(
                                    &tx,
                                    ws_id,
                                    parent_id,
                                    &folded_name,
                                    p.inode_id,
                                    p.kind,
                                    &mut ov,
                                )?;
                                removed_done.fetch_add(n, Ordering::Relaxed);
                                tx.commit()?;
                            }
                            for id in ov {
                                let _ = self.overlay.remove_file(ws_id, id);
                            }
                        }

                        let inode_id = next_inode.fetch_add(1, Ordering::Relaxed);
                        pending_dirs.push((
                            parent_id,
                            inode_id,
                            display_name,
                            folded_name,
                            created_ns,
                            written_ns,
                        ));
                        if pending_dirs.len() >= 1024 {
                            flush_dirs(&mut pending_dirs)?;
                        }
                        dir_stack.push((child_path, inode_id, rel_path));
                    } else if ft.is_file() {
                        let attrs = if meta.permissions().readonly() {
                            0x01u32
                        } else {
                            0u32
                        };
                        let pinned =
                            is_hot_db_name(name_str) || self.no_dedup_filter.matches(&rel_path);
                        let mut replacing_mode = None;
                        let mut split_from = None;
                        let inode_id = if let Some(p) = prev {
                            if p.kind == KIND_FILE && p.attributes & fs_winfsp::file_info::REPARSE == 0 {
                                // R3: On recovery from an interrupted import, only re-verify files
                                // written during or after the interrupted epoch (`import_epoch >= floor`,
                                // or all files if legacy `floor == 0`). Unchanged files from earlier
                                // already-synced epochs keep their O(1) size/mtime fast-skip!
                                let file_suspect = match interrupted_epoch_floor {
                                    None => false,
                                    Some(0) => true,
                                    Some(floor) => p.import_epoch >= floor,
                                };
                                if !file_suspect
                                    && p.size == meta.len()
                                    && p.written_ns == written_ns
                                    && p.attributes == attrs
                                {
                                    // Unchanged file: skip open/read/hash completely!
                                    if p.display_name != display_name {
                                        let conn = self.meta.lock().unwrap();
                                        conn.execute(
                                            "UPDATE dentries SET case_mask = case_mask(?1) WHERE ws_id = ?2 AND parent_id = ?3 AND folded_name = ?4",
                                            params![display_name.as_slice(), ws_id as i64, parent_id as i64, folded_name.as_slice()],
                                        )?;
                                    }
                                    files_done.fetch_add(1, Ordering::Relaxed);
                                    unchanged_done.fetch_add(1, Ordering::Relaxed);
                                    logical_done.fetch_add(p.size, Ordering::Relaxed);
                                    continue;
                                }
                                // Import is a path replacement. Build changed shared files
                                // under a fresh ID before dropping just this name at commit.
                                if (pinned && control.stream) || self.link_format && crate::links::multiple(
                                    &self.lock_meta(), ws_id, p.inode_id,
                                )? {
                                    split_from = Some(p.inode_id);
                                    next_inode.fetch_add(1, Ordering::Relaxed)
                                } else {
                                    replacing_mode = Some(p.storage_mode);
                                    p.inode_id
                                }
                            } else {
                                // Replace a directory or a link without following the old target.
                                let mut ov = Vec::new();
                                {
                                    let mut conn = self.meta.lock().unwrap();
                                    let tx = begin_write_tx(&mut conn)?;
                                    let n = Self::delete_subtree(
                                        &tx,
                                        ws_id,
                                        parent_id,
                                        &folded_name,
                                        p.inode_id,
                                        p.kind,
                                        &mut ov,
                                    )?;
                                    removed_done.fetch_add(n, Ordering::Relaxed);
                                    tx.commit()?;
                                }
                                for id in ov {
                                    let _ = self.overlay.remove_file(ws_id, id);
                                }
                                next_inode.fetch_add(1, Ordering::Relaxed)
                            }
                        } else {
                            next_inode.fetch_add(1, Ordering::Relaxed)
                        };

                        if budget.is_cancelled() || control.cancelled() {
                            break;
                        }
                        if job_tx
                            .send(ImportFileJob {
                                parent_id,
                                inode_id,
                                display_name,
                                folded_name,
                                path: child_path,
                                size: meta.len(),
                                attributes: attrs,
                                created_ns,
                                written_ns,
                                pinned_overlay: pinned,
                                replacing_mode,
                                split_from,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }

                // In `--update` mode, remove any children that no longer exist on the host.
                if is_update && !control.cancelled() && !budget.is_cancelled() && !existing_children.is_empty() {
                    let mut ov = Vec::new();
                    {
                        let mut conn = self.meta.lock().unwrap();
                        let tx = begin_write_tx(&mut conn)?;
                        for (folded, child) in existing_children {
                            if control.cancelled() {
                                break;
                            }
                            let n = Self::delete_subtree(
                                &tx,
                                ws_id,
                                parent_id,
                                &folded,
                                child.inode_id,
                                child.kind,
                                &mut ov,
                            )?;
                            removed_done.fetch_add(n, Ordering::Relaxed);
                        }
                        tx.commit()?;
                    }
                    for id in ov {
                        let _ = self.overlay.remove_file(ws_id, id);
                    }
                }
            }
            if !budget.is_cancelled() {
                flush_dirs(&mut pending_dirs)?;
            }
            Ok(())
        })();

        // Unified shutdown: on walker error, cancel pipeline FIRST so workers & committer stop
        // immediately without committing further batches, and ALWAYS join every background thread
        // before returning or releasing `_pack_guard` (`pack.lock`)!
        if walk_res.is_err() {
            budget.cancel();
        }
        *monitor.stage.lock().unwrap() = "drain";
        drop(job_tx);

        let mut worker_panicked = false;
        for w in workers {
            if w.join().is_err() {
                worker_panicked = true;
            }
        }
        let pack_join = pack_writer.join();
        let commit_join = committer.join();
        walk_res?;
        if worker_panicked {
            return Err(Error::Other("import worker panicked".into()));
        }
        let commit_res = commit_join.map_err(|_| Error::Other("import committer panicked".into()))?;
        let pack_res = pack_join.map_err(|_| Error::Other("import pack writer panicked".into()))?;
        // Report SQLite commit error ahead of downstream `commit_tx` disconnect error.
        commit_res?;
        pack_res?;

        // Power-loss durability (N12 / M8): durably sync the active pack file (all previously
        // rolled packs were already synced in `seal_active()`) AND sync all copied pinned-overlay
        // files in parallel across worker threads BEFORE the final `PRAGMA synchronous = FULL`
        // SQLite commit!
        *monitor.stage.lock().unwrap() = "sync_pack";
        self.packs.writer().sync_data()?;
        *monitor.stage.lock().unwrap() = "sync_overlay";
        let to_sync = std::mem::take(&mut *pinned_sync_paths.lock().unwrap());
        if !to_sync.is_empty() {
            let sync_workers = threads.min(to_sync.len()).max(1);
            let cursor = std::sync::atomic::AtomicUsize::new(0);
            let first_err: Mutex<Option<Error>> = Mutex::new(None);
            std::thread::scope(|scope| {
                for _ in 0..sync_workers {
                    let paths = &to_sync;
                    let cur = &cursor;
                    let synced = &monitor.synced;
                    let ferr = &first_err;
                    scope.spawn(move || loop {
                        if ferr.lock().unwrap().is_some() {
                            break;
                        }
                        let idx = cur.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = paths.get(idx) else {
                            break;
                        };
                        let res = fs::OpenOptions::new()
                            .write(true)
                            .open(path)
                            .and_then(|f| f.sync_data());
                        if let Err(e) = res {
                            let mut slot = ferr.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(Error::from(e));
                            }
                            break;
                        }
                        synced.fetch_add(1, Ordering::Relaxed);
                    });
                }
            });
            if let Some(err) = first_err.into_inner().unwrap() {
                return Err(err);
            }
        }

        // Update workspace's `next_inode` counter AND clear `import_state.in_progress` under
        // `synchronous = FULL` AFTER all pack & pinned-overlay `sync_data()` calls complete, so
        // both payload bytes and SQLite metadata are durable before marking the import clean (Q3).
        *monitor.stage.lock().unwrap() = "finalize";
        // A cancelled update may have committed batches. Persist their allocation watermark,
        // but retain the interrupted epoch so retry rechecks every possibly affected file.
        let finished = control.finalize();
        let final_next = next_inode.load(Ordering::Relaxed);
        {
            let mut conn = self.meta.lock().unwrap();
            crate::meta::with_full_sync(&mut conn, |conn| {
                let tx = begin_write_tx(conn)?;
                tx.execute(
                    "UPDATE workspaces SET next_inode = MAX(next_inode, ?1) WHERE ws_id = ?2",
                    params![final_next as i64, ws_id as i64],
                )?;
                if finished {
                    tx.execute(
                        "INSERT OR REPLACE INTO import_state (ws_id, in_progress, epoch, scrubbed) VALUES (?1, 0, ?2, 1)",
                        params![ws_id as i64, current_epoch],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })?;
        }
        self.invalidate_workspace_inodes(ws_id);
        if !finished {
            return Err(Error::ImportCancelled);
        }

        Ok(ImportSummary {
            workspace: String::new(),
            ws_id,
            files: files_done.load(Ordering::Relaxed),
            unchanged_files: unchanged_done.load(Ordering::Relaxed),
            updated_files: updated_done.load(Ordering::Relaxed),
            removed_entries: removed_done.load(Ordering::Relaxed),
            excluded_entries: excluded_done.load(Ordering::Relaxed),
            dirs: dirs_done.load(Ordering::Relaxed),
            logical_bytes: logical_done.load(Ordering::Relaxed),
            new_unique_chunks: unique_chunks_done.load(Ordering::Relaxed),
            new_unique_bytes: unique_done.load(Ordering::Relaxed),
            stored_bytes: stored_done.load(Ordering::Relaxed),
            overlay_pinned_files: pinned_done.load(Ordering::Relaxed),
            errors: errors_done.load(Ordering::Relaxed),
            elapsed_secs: 0.0,
        })
    }

    /// Deduplicates idle, unpinned overlay files in `ws_name` (or all workspaces if `None`)
    /// into the shared `.pack` CAS pool, deleting the local loose overlay files to reclaim space.
    ///
    /// `is_busy(ws_id, inode_id)` should return `true` when any live WinFsp handle is currently
    /// open on that inode.
    pub fn dedup_workspace<F>(
        &self,
        ws_name: Option<&str>,
        idle_secs: u64,
        is_busy: F,
    ) -> Result<DedupSummary>
    where
        F: Fn(u64, u64) -> bool,
    {
        // Serialize even the empty-candidate compaction path with mount registration.
        let guard = self.acquire_pack_lock_only_with_timeout(Duration::from_secs(5))?;
        if let Some(mp) = crate::mount::active_mount_for_store(&self.root) {
            return Err(Error::Other(format!("refusing offline dedup while mounted at {mp}")));
        }
        self.sync_pack_writer_from_db()?;
        self.dedup_inner(ws_name, idle_secs, is_busy, Some(guard))
    }

    pub(crate) fn dedup_mounted(
        &self,
        workspace: &str,
        idle_secs: u64,
        is_busy: impl Fn(u64, u64) -> bool,
    ) -> Result<DedupSummary> {
        self.dedup_inner(Some(workspace), idle_secs, is_busy, None)
    }

    fn dedup_inner(
        &self,
        ws_name: Option<&str>,
        idle_secs: u64,
        is_busy: impl Fn(u64, u64) -> bool,
        offline_guard: Option<PackWriteGuard<'_>>,
    ) -> Result<DedupSummary> {
        let cutoff_ns = now_ns().saturating_sub((idle_secs as i64).saturating_mul(1_000_000_000));
        let ro_conn = self.open_readonly_conn()?;
        let ws_filter = ws_name.map(|name| find_workspace_id(&ro_conn, name)).transpose()?;
        let mut workspaces = match ws_filter {
            Some(id) => vec![id],
            None => {
                let mut stmt = ro_conn.prepare("SELECT ws_id FROM workspaces ORDER BY ws_id")?;
                let ids = stmt.query_map([], |r| Ok(r.get::<_, i64>(0)? as u64))?;
                ids.collect::<rusqlite::Result<Vec<_>>>()?
            }
        }.into_iter();

        // Resume in idx_inodes_overlay order. OFFSET would skip rows removed by our own
        // commits. Never retain a read transaction across hashing, callbacks or WAL writes.
        const PAGE_SIZE: usize = 1024;
        let mut workspace = workspaces.next();
        let mut cursor = (i64::MIN, -1i64);
        let mut next_page = |summary: &mut DedupSummary| -> Result<_> {
            let start = Instant::now();
            let mut page = Vec::new();
            while let Some(ws_id) = workspace {
                let mut stmt = ro_conn.prepare_cached(
                    "SELECT inode_id, size, written_ns, dirty_since_ns FROM inodes
                     WHERE ws_id=?1 AND storage_mode=1 AND pinned_overlay=0 AND kind=?2
                       AND dirty_since_ns<=?3 AND (dirty_since_ns,inode_id)>(?4,?5)
                     ORDER BY dirty_since_ns,inode_id LIMIT ?6",
                )?;
                let mut rows = stmt.query(params![
                    ws_id as i64, KIND_FILE, cutoff_ns, cursor.0, cursor.1, PAGE_SIZE as i64
                ])?;
                while let Some(row) = rows.next()? {
                    let inode = row.get::<_, i64>(0)?;
                    cursor = (row.get(3)?, inode);
                    page.push((ws_id, inode as u64, row.get::<_, i64>(1)? as u64, row.get::<_, i64>(2)?, cursor.0));
                }
                if page.len() < PAGE_SIZE {
                    workspace = workspaces.next();
                    cursor = (i64::MIN, -1);
                }
                if !page.is_empty() {
                    break;
                }
            }
            summary.candidate_scan_us += start.elapsed().as_micros() as u64;
            summary.scanned += page.len() as u64;
            Ok(page.into_iter())
        };

        let mut summary = DedupSummary::default();
        let mut candidates = next_page(&mut summary)?;
        if candidates.len() == 0 {
            match ws_filter {
                Some(ws_id) => {
                    let _ = self.overlay.compact_if_needed(ws_id);
                }
                None => {
                    let _ = self.overlay.compact_all_if_needed();
                }
            }
            return Ok(summary);
        }

        let _pack_guard = match offline_guard {
            Some(guard) => guard,
            None => self.acquire_pack_write_lock()?,
        };
        // R1: Before reusing any existing chunks during dedup, scrub unsealed packs if ANY
        // workspace has an interrupted import so dedup never references torn/corrupt chunks!
        self.scrub_unsealed_packs_if_interrupted_locked()?;

        // Reconstruct relative path for each candidate when `no_dedup` directory rules are configured.
        // Force `INDEXED BY idx_dentries_child` because `dentries` is `WITHOUT ROWID` and without
        // `ANALYZE` SQLite's planner otherwise falls back to a full `PRIMARY KEY (ws_id=?)` scan
        // (turning 300k candidates into O(N^2) multi-hour CPU stalls!). Also memoize ancestor
        // directory paths in `dir_path_cache` so each candidate only needs 1 indexed lookup.
        let mut dir_path_cache: HashMap<(u64, u64), String> = HashMap::new();
        let mut resolve_rel_path = |ws_id: u64, inode_id: u64| -> Option<String> {
            let mut stmt = ro_conn
                .prepare_cached(
                    "SELECT parent_id, display_name(folded_name,case_mask) FROM dentries INDEXED BY idx_dentries_child
                     WHERE ws_id = ?1 AND child_id = ?2 LIMIT 1",
                )
                .ok()?;
            let (parent_id, file_name_bytes): (i64, Vec<u8>) = stmt
                .query_row(params![ws_id as i64, inode_id as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()
                .ok()
                .flatten()?;
            let file_name = String::from_utf8_lossy(&file_name_bytes);
            let parent_id = parent_id as u64;
            if parent_id == ROOT_INODE {
                return Some(file_name.into_owned());
            }
            if let Some(dir_rel) = dir_path_cache.get(&(ws_id, parent_id)) {
                return Some(format!("{dir_rel}/{file_name}"));
            }
            let mut chain: Vec<(u64, String)> = Vec::new();
            let mut cur = parent_id;
            let mut base: Option<String> = None;
            let mut depth = 0usize;
            while cur != ROOT_INODE && depth < 512 {
                if let Some(hit) = dir_path_cache.get(&(ws_id, cur)) {
                    base = Some(hit.clone());
                    break;
                }
                let (p_id, name_bytes): (i64, Vec<u8>) = stmt
                    .query_row(params![ws_id as i64, cur as i64], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .optional()
                    .ok()
                    .flatten()?;
                chain.push((cur, String::from_utf8_lossy(&name_bytes).into_owned()));
                cur = p_id as u64;
                depth += 1;
            }
            let mut acc = base.unwrap_or_default();
            for (dir_id, seg) in chain.into_iter().rev() {
                if acc.is_empty() {
                    acc = seg;
                } else {
                    acc.push('/');
                    acc.push_str(&seg);
                }
                if dir_path_cache.len() < 65_536 {
                    dir_path_cache.insert((ws_id, dir_id), acc.clone());
                }
            }
            if acc.is_empty() {
                Some(file_name.into_owned())
            } else {
                Some(format!("{acc}/{file_name}"))
            }
        };

        // Persists any speculative pack spills from a skipped/aborted dedup candidate into
        // `packs` with their exact `dead_bytes` so `gc()` can always reclaim them cleanly.
        let record_aborted_spills = |written_locs: &[ChunkLoc],
                                     pack_updates: &mut Vec<(u64, u64, bool)>|
         -> Result<()> {
            if written_locs.is_empty() && pack_updates.is_empty() {
                return Ok(());
            }
            {
                let mut pw = self.packs.writer();
                pw.flush()?;
                pack_updates.extend(pw.take_pack_updates());
            }
            let mut dead_by_pack: HashMap<u64, u64> = HashMap::new();
            for loc in written_locs {
                let rec = RECORD_HEADER_BYTES as u64 + u64::from(loc.stored_len);
                *dead_by_pack.entry(loc.pack_id).or_insert(0) += rec;
            }
            let mut conn = self.meta.lock().unwrap();
            let tx = begin_write_tx(&mut conn)?;
            upsert_pack_updates(&tx, pack_updates)?;
            {
                let mut add_dead = tx.prepare_cached(
                    "UPDATE packs SET dead_bytes = dead_bytes + ?1 WHERE pack_id = ?2",
                )?;
                for (pid, dead) in dead_by_pack {
                    add_dead.execute(params![dead as i64, pid as i64])?;
                }
            }
            tx.commit()?;
            pack_updates.clear();
            Ok(())
        };

        // M1 / N2: Batch up to 16 candidates / 16 MiB so `pw.sync_data()` and `synchronous = FULL`
        // SQLite commits are amortized, while doing ALL pack writes, `sync_data()`, and manifest
        // encoding OUTSIDE inode stripe write locks! Stripe locks are held ONLY for the final
        // re-check + SQLite commit + overlay unlink window (~1.5% of stripes max).
        const DEDUP_BATCH_MAX_FILES: usize = 16;
        const DEDUP_BATCH_MAX_BYTES: u64 = 16 * 1024 * 1024;

        struct PreparedDedup {
            ws_id: u64,
            inode_id: u64,
            expected_size: u64,
            expected_written_ns: i64,
            expected_dirty_ns: i64,
            actual_len: u64,
            entries: Vec<ManifestEntry>,
            entry_first_span: HashMap<Hash32, (u64, u32)>,
            new_blobs: Vec<(Hash32, Codec, u32, Vec<u8>)>,
            written_locs: HashMap<Hash32, ChunkLoc>,
            pack_updates: Vec<(u64, u64, bool)>,
            added_unique: u64,
            added_stored: u64,
        }

        let flush_dedup_batch = |batch: &mut Vec<PreparedDedup>,
                                 summary: &mut DedupSummary|
         -> Result<()> {
            if batch.is_empty() {
                return Ok(());
            }

            // Phase A (OUTSIDE all inode stripe locks & `self.meta`):
            // Pre-filter already-busy or changed candidates before writing pack payloads.
            let mut survivors: Vec<PreparedDedup> = Vec::with_capacity(batch.len());
            let mut aborted_locs: Vec<ChunkLoc> = Vec::new();
            let mut aborted_pack_updates: Vec<(u64, u64, bool)> = Vec::new();
            for item in batch.drain(..) {
                if is_busy(item.ws_id, item.inode_id) {
                    aborted_locs.extend(item.written_locs.into_values());
                    aborted_pack_updates.extend(item.pack_updates);
                    summary.skipped_busy += 1;
                    continue;
                }
                let current = load_inode(&ro_conn, item.ws_id, item.inode_id)?;
                let valid = current.as_ref().is_some_and(|cur| {
                    cur.storage_mode == STORAGE_OVERLAY
                        && !cur.pinned_overlay
                        && cur.size == item.expected_size
                        && cur.written_ns == item.expected_written_ns
                        && cur.dirty_since_ns == item.expected_dirty_ns
                        && cur.size == item.actual_len
                });
                if !valid {
                    aborted_locs.extend(item.written_locs.into_values());
                    aborted_pack_updates.extend(item.pack_updates);
                    summary.skipped_changed += 1;
                    continue;
                }
                survivors.push(item);
            }

            if !aborted_locs.is_empty() || !aborted_pack_updates.is_empty() {
                record_aborted_spills(&aborted_locs, &mut aborted_pack_updates)?;
            }
            if survivors.is_empty() {
                return Ok(());
            }

            // Consolidate written chunk locations and pack updates across the whole batch.
            // M6: If two files in the same batch both speculatively spilled the same chunk (>4 MiB),
            // preserve the discarded duplicate `ChunkLoc` in `duplicate_dead_locs` so `packs.dead_bytes`
            // accounts for every byte written to `.pack`.
            let mut batch_written_locs: HashMap<Hash32, ChunkLoc> = HashMap::new();
            let mut duplicate_dead_locs: Vec<ChunkLoc> = Vec::new();
            let mut batch_pack_updates: Vec<(u64, u64, bool)> = Vec::new();
            let mut any_new_blobs = false;
            for item in &mut survivors {
                for (h, loc) in item.written_locs.drain() {
                    if let std::collections::hash_map::Entry::Vacant(e) =
                        batch_written_locs.entry(h)
                    {
                        e.insert(loc);
                    } else {
                        duplicate_dead_locs.push(loc);
                    }
                }
                batch_pack_updates.append(&mut item.pack_updates);
                if !item.new_blobs.is_empty() {
                    any_new_blobs = true;
                }
            }

            // Append all remaining buffered chunks for the batch & `sync_data()` ONCE — completely
            // OUTSIDE inode stripe locks and `self.meta.lock()` so foreground I/O never stalls.
            if any_new_blobs || !batch_written_locs.is_empty() || !duplicate_dead_locs.is_empty() {
                let mut pw = self.packs.writer();
                for item in &mut survivors {
                    for (hash, codec, raw_len, stored) in item.new_blobs.drain(..) {
                        if batch_written_locs.contains_key(&hash) {
                            continue;
                        }
                        let loc = pw.append(&hash, codec, raw_len, &stored)?;
                        batch_written_locs.insert(hash, loc);
                        item.added_unique += u64::from(raw_len);
                        item.added_stored += stored.len() as u64;
                    }
                }
                pw.sync_data()?;
                batch_pack_updates.extend(pw.take_pack_updates());
            }

            // Pre-compute ascending stripe lock indices for the survivor set (deadlock-free
            // against single-stripe foreground threads).
            let mut stripe_indices: Vec<usize> = survivors
                .iter()
                .map(|c| {
                    ((c.ws_id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ c.inode_id) as usize)
                        & (INODE_LOCK_STRIPES - 1)
                })
                .collect();
            stripe_indices.sort_unstable();
            stripe_indices.dedup();

            // Phase B (Minimal critical section):
            // Acquire stripe locks ONLY for: busy/metadata re-check + ONE `synchronous = FULL`
            // SQLite commit + committed overlay unlink. On the rare `missing_to_recover` retry
            // path, drop BOTH `meta` and stripe locks before re-reading/compressing/appending/syncing.
            let mut dropped_on_retry = vec![false; survivors.len()];
            loop {
                let stripe_guards: Vec<std::sync::RwLockWriteGuard<'_, ()>> = stripe_indices
                    .iter()
                    .map(|&idx| self.inode_locks[idx].write().unwrap())
                    .collect();

                let mut skipped_busy_pass = 0u64;
                let mut skipped_changed_pass = 0u64;
                let mut missing_to_recover: Vec<(Hash32, usize, u64, u32)> = Vec::new();
                let mut committed_out: Vec<usize> = Vec::new();
                let mut retry_needed = false;

                // Re-check busy status under stripe locks (foreground may have opened/written
                // during Phase A pack writes).
                let mut non_busy_idx: Vec<usize> = Vec::with_capacity(survivors.len());
                for (i, item) in survivors.iter().enumerate() {
                    if dropped_on_retry[i] {
                        skipped_changed_pass += 1;
                    } else if is_busy(item.ws_id, item.inode_id) {
                        skipped_busy_pass += 1;
                    } else {
                        non_busy_idx.push(i);
                    }
                }

                {
                    let wait = Instant::now();
                    let mut conn = self.meta.lock().unwrap();
                    summary.commit_wait_us += wait.elapsed().as_micros() as u64;
                    crate::meta::with_full_sync(&mut conn, |conn| {
                        let tx = begin_write_tx(conn)?;

                        // Authoritative re-check of each non-busy survivor inside the write tx.
                        let mut valid_idx: Vec<usize> = Vec::with_capacity(non_busy_idx.len());
                        for &i in &non_busy_idx {
                            let item = &survivors[i];
                            let cur = load_inode(&tx, item.ws_id, item.inode_id)?;
                            let ok = cur.as_ref().is_some_and(|c| {
                                c.storage_mode == STORAGE_OVERLAY
                                    && !c.pinned_overlay
                                    && c.size == item.expected_size
                                    && c.written_ns == item.expected_written_ns
                                    && c.dirty_since_ns == item.expected_dirty_ns
                                    && c.size == item.actual_len
                            });
                            if ok {
                                valid_idx.push(i);
                            } else {
                                skipped_changed_pass += 1;
                            }
                        }

                        let mut ref_adds: HashMap<Hash32, u64> = HashMap::new();
                        for &i in &valid_idx {
                            for e in &survivors[i].entries {
                                *ref_adds.entry(e.hash).or_insert(0) += 1;
                            }
                        }

                        // Detect any missing or corrupt chunk that must be freshly written.
                        for &hash in ref_adds.keys() {
                            if !batch_written_locs.contains_key(&hash)
                                && get_healthy_chunk_loc(&tx, &hash)?.is_none()
                            {
                                if let Some((idx, (off, rlen))) = valid_idx.iter().find_map(|&i| {
                                    survivors[i]
                                        .entry_first_span
                                        .get(&hash)
                                        .map(|&span| (i, span))
                                }) {
                                    missing_to_recover.push((hash, idx, off, rlen));
                                }
                            }
                        }

                        if !missing_to_recover.is_empty() {
                            retry_needed = true;
                            return Ok(());
                        }

                        upsert_pack_updates(&tx, &batch_pack_updates)?;
                        for (hash, add) in ref_adds {
                            let loc = batch_written_locs.remove(&hash);
                            upsert_chunk_ref(&tx, &hash, loc, add)?;
                        }

                        // Account ALL unused pre-written pack bytes (both dropped survivors' chunks
                        // and duplicate speculative spills) in `packs.dead_bytes`.
                        if !batch_written_locs.is_empty() || !duplicate_dead_locs.is_empty() {
                            let mut dead_by_pack: HashMap<u64, u64> = HashMap::new();
                            for loc in batch_written_locs
                                .drain()
                                .map(|(_, loc)| loc)
                                .chain(duplicate_dead_locs.iter().copied())
                            {
                                let rec = RECORD_HEADER_BYTES as u64 + u64::from(loc.stored_len);
                                *dead_by_pack.entry(loc.pack_id).or_insert(0) += rec;
                            }
                            let mut add_dead = tx.prepare_cached(
                                "UPDATE packs SET dead_bytes = dead_bytes + ?1 WHERE pack_id = ?2",
                            )?;
                            for (pid, dead) in dead_by_pack {
                                add_dead.execute(params![dead as i64, pid as i64])?;
                            }
                        }

                        {
                            let mut upd = tx.prepare_cached(
                                "UPDATE inodes SET storage_mode = ?1, inline_chunk_id = ?2, chunk_count = ?5, dirty_since_ns = 0
                                 WHERE ws_id = ?3 AND inode_id = ?4",
                            )?;
                            for &i in &valid_idx {
                                let item = &survivors[i];
                                let blob = encode_manifest(&tx, &item.entries)?;
                                let (inline, count) =
                                    store_manifest(&tx, item.ws_id, item.inode_id, &blob)?;
                                upd.execute(params![
                                    i64::from(STORAGE_CHUNKS),
                                    inline,
                                    item.ws_id as i64,
                                    item.inode_id as i64,
                                    count,
                                ])?;
                            }
                        }

                        tx.commit()?;
                        committed_out = valid_idx;
                        Ok(())
                    })?;
                }

                if retry_needed {
                    // Drop stripe locks BEFORE disk I/O + compression + pack append + `sync_data()`.
                    drop(stripe_guards);
                    let mut pw = self.packs.writer();
                    let mut wrote_any = false;
                    for (hash, idx, off, rlen) in missing_to_recover {
                        if batch_written_locs.contains_key(&hash) {
                            continue;
                        }
                        let mut raw = vec![0u8; rlen as usize];
                        let read_ok = self
                            .overlay
                            .read_exact_at(
                                survivors[idx].ws_id,
                                survivors[idx].inode_id,
                                off,
                                &mut raw,
                            )
                            .unwrap_or(false)
                            && blake3_hash(&raw) == hash;
                        if !read_ok {
                            // Overlay file was concurrently modified or removed while unlocked;
                            // drop this survivor on the retry pass cleanly.
                            dropped_on_retry[idx] = true;
                            continue;
                        }
                        let (codec, stored) = compress_chunk(self.config.codec, &raw)?;
                        let loc = pw.append(&hash, codec, rlen, &stored)?;
                        batch_written_locs.insert(hash, loc);
                        survivors[idx].added_unique += u64::from(rlen);
                        survivors[idx].added_stored += stored.len() as u64;
                        wrote_any = true;
                    }
                    if wrote_any {
                        pw.sync_data()?;
                        batch_pack_updates.extend(pw.take_pack_updates());
                    }
                    continue;
                }

                // M6: Apply per-pass skip counts ONLY ONCE after `tx.commit()` succeeds!
                summary.skipped_busy += skipped_busy_pass;
                summary.skipped_changed += skipped_changed_pass;

                // Delete loose overlay files & invalidate cached inodes while STILL holding
                // `stripe_guards` so a concurrent foreground CoW cannot race with our unlink.
                for idx in committed_out {
                    let item = &survivors[idx];
                    let _ = self.overlay.remove_file(item.ws_id, item.inode_id);
                    self.invalidate_inode(item.ws_id, item.inode_id);
                    summary.deduped_files += 1;
                    summary.raw_bytes += item.actual_len;
                    summary.new_unique_bytes += item.added_unique;
                    summary.stored_bytes += item.added_stored;
                    summary.reclaimed_overlay_bytes += item.actual_len;
                }
                drop(stripe_guards);
                break;
            }
            Ok(())
        };

        let mut pending_batch: Vec<PreparedDedup> = Vec::with_capacity(DEDUP_BATCH_MAX_FILES);
        let mut pending_batch_bytes: u64 = 0;
        let mut touched_workspaces: HashSet<u64> = HashSet::new();

        loop {
            let Some((ws_id, inode_id, expected_size, expected_written_ns, expected_dirty_ns)) =
                candidates.next()
            else {
                // Finish pending spills before issuing another fallible query.
                flush_dedup_batch(&mut pending_batch, &mut summary)?;
                pending_batch_bytes = 0;
                candidates = next_page(&mut summary)?;
                if candidates.len() == 0 {
                    break;
                }
                continue;
            };
            if is_busy(ws_id, inode_id) {
                summary.skipped_busy += 1;
                continue;
            }
            if !self.no_dedup_filter.is_empty() {
                if let Some(rel) = resolve_rel_path(ws_id, inode_id) {
                    if self.no_dedup_filter.matches(&rel) {
                        summary.skipped_filtered += 1;
                        continue;
                    }
                }
            }
            let mut entries = Vec::new();
            let mut entry_first_span: HashMap<Hash32, (u64, u32)> = HashMap::new();
            let mut new_blobs: Vec<(Hash32, Codec, u32, Vec<u8>)> = Vec::new();
            let mut new_blobs_bytes: usize = 0;
            let mut written_locs: HashMap<Hash32, ChunkLoc> = HashMap::new();
            let mut pack_updates: Vec<(u64, u64, bool)> = Vec::new();
            let mut added_unique = 0u64;
            let mut added_stored = 0u64;
            let actual_len: u64;

            if expected_size == 0 {
                actual_len = 0;
            } else {
                // Chunk & hash outside both inode and meta write locks so foreground ops never stall.
                // Check authoritative SQLite `get_chunk_loc` (NEVER `chunk_loc_cache`) and spill
                // buffered compressed chunks to `PackWriter` at `DEDUP_MAX_BUFFER_BYTES` (4 MiB)
                // so deduping multi-GiB files stays strictly memory-bounded.
                let mut chunk_hashes_seen: HashSet<Hash32, Hash32BuildHasher> =
                    HashSet::with_hasher(Hash32BuildHasher::default());
                let mut file_cursor = 0u64;
                let read_res = self.overlay.chunk_file(ws_id, inode_id, |chunk| {
                    let hash = blake3_hash(chunk);
                    let raw_len = chunk.len() as u32;
                    entries.push(ManifestEntry { hash, raw_len });
                    entry_first_span
                        .entry(hash)
                        .or_insert((file_cursor, raw_len));
                    file_cursor += u64::from(raw_len);
                    if chunk_hashes_seen.insert(hash)
                        && get_healthy_chunk_loc(&ro_conn, &hash)?.is_none()
                    {
                        let (c, stored) = compress_chunk(self.config.codec, chunk)?;
                        new_blobs_bytes = new_blobs_bytes.saturating_add(stored.len());
                        new_blobs.push((hash, c, raw_len, stored));
                        if new_blobs_bytes >= DEDUP_MAX_BUFFER_BYTES {
                            let mut pw = self.packs.writer();
                            for (h, codec, rlen, bytes) in new_blobs.drain(..) {
                                let loc = pw.append(&h, codec, rlen, &bytes)?;
                                written_locs.insert(h, loc);
                                added_unique += u64::from(rlen);
                                added_stored += bytes.len() as u64;
                            }
                            pw.flush()?;
                            pack_updates.extend(pw.take_pack_updates());
                            new_blobs_bytes = 0;
                        }
                    }
                    Ok(())
                });
                match read_res {
                    Ok(Some(len)) => actual_len = len,
                    Ok(None) => actual_len = 0,
                    Err(_) => {
                        let locs: Vec<ChunkLoc> = written_locs.into_values().collect();
                        record_aborted_spills(&locs, &mut pack_updates)?;
                        summary.skipped_changed += 1;
                        continue;
                    }
                }
            }

            touched_workspaces.insert(ws_id);
            pending_batch_bytes = pending_batch_bytes.saturating_add(actual_len);
            pending_batch.push(PreparedDedup {
                ws_id,
                inode_id,
                expected_size,
                expected_written_ns,
                expected_dirty_ns,
                actual_len,
                entries,
                entry_first_span,
                new_blobs,
                written_locs,
                pack_updates,
                added_unique,
                added_stored,
            });

            if pending_batch.len() >= DEDUP_BATCH_MAX_FILES
                || pending_batch_bytes >= DEDUP_BATCH_MAX_BYTES
            {
                flush_dedup_batch(&mut pending_batch, &mut summary)?;
                pending_batch_bytes = 0;
            }
        }

        for ws_id in touched_workspaces {
            let _ = self.overlay.compact_if_needed(ws_id);
        }

        Ok(summary)
    }

    /// Reclaims dead space in `.pack` files:
    /// - Packs with 0 live bytes are deleted immediately with zero rewrite.
    /// - Sealed packs whose `dead_bytes / size_bytes >= dead_threshold_pct%` are compacted into
    ///   new pack(s) without re-compressing, then the old pack file is deleted.
    pub fn gc(&self, dead_threshold_pct: u8) -> Result<GcSummary> {
        let _pack_guard = self.acquire_pack_write_lock()?;
        if let Some(mp) = crate::mount::active_mount_for_store(&self.root) {
            return Err(Error::Other(format!(
                "refusing `gc` while store is actively mounted at {mp}; unmount first"
            )));
        }
        // R1: Before reusing any existing chunks during dedup, scrub unsealed packs if ANY
        // workspace has an interrupted import so dedup never references torn/corrupt chunks!
        self.scrub_unsealed_packs_if_interrupted_locked()?;
        // Apply any pending deferred releases before scanning live/dead pack accounting.
        self.replay_pending_releases_locked()?;
        // A private connection keeps FULL in effect for every destructive transaction,
        // without changing the foreground writer's durability on success or failure.
        let mut conn = crate::meta::open_guarded_connection(&self.meta_path)?;
        crate::meta::require_full_sync(&conn)?;
        // Seal any active writer pack first so pack boundaries stay clean.
        {
            let mut pw = self.packs.writer();
            pw.seal_active()?;
            let updates = pw.take_pack_updates();
            if !updates.is_empty() {
                let tx = begin_write_tx(&mut conn)?;
                upsert_pack_updates(&tx, &updates)?;
                tx.commit()?;
            }
        }

        let pack_rows: Vec<(u64, u64, u64, u64)> = {
            let mut stmt = conn.prepare(
                "SELECT pack_id, size_bytes, live_bytes, dead_bytes FROM packs ORDER BY pack_id ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)? as u64,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)? as u64,
                    r.get::<_, i64>(3)? as u64,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let mut summary = GcSummary::default();
        'packs: for (pack_id, size_bytes, live_bytes, dead_bytes) in pack_rows {
            if live_bytes == 0 {
                // Entire pack is dead — delete immediately (corrupt rows do not keep packs alive).
                let live_count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM chunks WHERE pack_id = ?1 AND corrupt = 0",
                    params![pack_id as i64],
                    |r| r.get(0),
                )?;
                if live_count == 0 {
                    conn.execute("DELETE FROM packs WHERE pack_id = ?1", params![pack_id as i64])?;
                    self.packs.delete_pack_file(pack_id)?;
                    summary.deleted_empty_packs += 1;
                    summary.reclaimed_disk_bytes += size_bytes;
                    continue;
                }
            }

            if dead_bytes == 0 || size_bytes == 0 {
                continue;
            }
            let dead_pct = (dead_bytes.saturating_mul(100)) / size_bytes;
            if dead_pct < u64::from(dead_threshold_pct) {
                continue;
            }

            // Compact live healthy chunks out of `pack_id` into fresh pack(s) without re-compressing.
            let live_chunks: Vec<(Hash32, ChunkLoc)> = {
                let mut stmt = conn.prepare(
                    "SELECT hash, offset, raw_len, stored_len, codec FROM chunks WHERE pack_id = ?1 AND corrupt = 0 ORDER BY offset ASC",
                )?;
                let mut rows = stmt.query(params![pack_id as i64])?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    let hash: Hash32 = r.get(0)?;
                    let codec = match Codec::from_db(r.get(4)?) {
                        Ok(codec) => codec,
                        Err(err) => {
                            eprintln!("[gc] skipping corrupt pack {pack_id}: {err}");
                            summary.skipped_corrupt_packs += 1;
                            continue 'packs;
                        }
                    };
                    out.push((
                        hash,
                        ChunkLoc {
                            pack_id,
                            offset: r.get::<_, i64>(1)? as u64,
                            raw_len: r.get(2)?,
                            stored_len: r.get(3)?,
                            codec,
                        },
                    ));
                }
                out
            };

            // Problem 4a / R4 / T2: Single-pass read + BLAKE3 verify per live chunk in `pack_id`,
            // staging verified stored payloads in RAM (bounded by one pack's live bytes, at most
            // `pack_target_bytes`, default 128 MiB) so each chunk is read, decompressed, and hashed
            // ONCE without leaving partial writes if a later chunk fails. If any chunk in this pack
            // is corrupt or the pack file is missing (`NotFound`), drop the staged payloads, skip
            // ONLY this pack, and keep compacting remaining healthy packs!
            let mut verified_chunks: Vec<(Hash32, ChunkLoc, Vec<u8>)> =
                Vec::with_capacity(live_chunks.len());
            let mut corrupt_msg: Option<String> = None;
            for &(hash, old_loc) in &live_chunks {
                match self.packs.read_stored_payload(&hash, old_loc) {
                    Ok(payload) => verified_chunks.push((hash, old_loc, payload)),
                    Err(Error::Corrupt(msg)) => {
                        corrupt_msg = Some(msg);
                        break;
                    }
                    Err(Error::Io(ref io_err)) if io_err.kind() == std::io::ErrorKind::NotFound => {
                        corrupt_msg = Some(format!("pack file missing: {io_err}"));
                        break;
                    }
                    Err(other) => return Err(other),
                }
            }
            if let Some(msg) = corrupt_msg {
                eprintln!(
                    "[gc] skipping corrupt pack {pack_id}: {msg}; run `dedupfs fsck --verify-packs` to inspect"
                );
                summary.skipped_corrupt_packs += 1;
                continue;
            }

            let mut moved = Vec::with_capacity(verified_chunks.len());
            let mut pack_updates = Vec::new();
            {
                let mut pw = self.packs.writer();
                for (hash, old_loc, payload) in verified_chunks {
                    #[cfg(test)]
                    gc_tests::fail_if_armed(gc_tests::Fault::Append)?;
                    let new_loc = pw.append(&hash, old_loc.codec, old_loc.raw_len, &payload)?;
                    moved.push((hash, new_loc));
                }
                // Durably sync compacted pack bytes BEFORE updating SQLite and deleting old pack!
                #[cfg(test)]
                gc_tests::fail_if_armed(gc_tests::Fault::Sync)?;
                pw.sync_data()?;
                pack_updates.extend(pw.take_pack_updates());
            }

            {
                let tx = begin_write_tx(&mut conn)?;
                upsert_pack_updates(&tx, &pack_updates)?;
                {
                    let mut upd = tx.prepare_cached(
                        "UPDATE chunks SET pack_id = ?1, offset = ?2 WHERE hash = ?3",
                    )?;
                    let mut add_live = tx.prepare_cached(
                        "UPDATE packs SET live_bytes = live_bytes + ?1 WHERE pack_id = ?2",
                    )?;
                    for (hash, new_loc) in &moved {
                        upd.execute(params![
                            new_loc.pack_id as i64,
                            new_loc.offset as i64,
                            hash.as_slice()
                        ])?;
                        let rec_bytes =
                            RECORD_HEADER_BYTES as i64 + i64::from(new_loc.stored_len);
                        add_live.execute(params![rec_bytes, new_loc.pack_id as i64])?;
                    }
                }
                tx.execute("DELETE FROM packs WHERE pack_id = ?1", params![pack_id as i64])?;
                tx.commit()?;
            }

            self.clear_chunk_loc_cache();
            self.packs.delete_pack_file(pack_id)?;
            summary.compacted_packs += 1;
            summary.moved_chunks += moved.len() as u64;
            summary.reclaimed_disk_bytes += dead_bytes;
        }

        // Sweep any untracked orphan `.pack` files on disk (e.g. from a hard crash mid-write
        // before SQLite commit) while holding the exclusive `pack.lock`.
        {
            let tracked_ids: HashSet<u64> = {
                let conn = self.meta.lock().unwrap();
                let mut stmt = conn.prepare("SELECT pack_id FROM packs")?;
                let rows = stmt.query_map([], |r| Ok(r.get::<_, i64>(0)? as u64))?;
                let mut set = HashSet::new();
                for r in rows {
                    set.insert(r?);
                }
                set
            };
            if let Ok(rd) = fs::read_dir(self.root.join("packs")) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|s| s.to_str()) != Some("pack") {
                        continue;
                    }
                    if let Some(pid) = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        if !tracked_ids.contains(&pid) {
                            let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
                            if self.packs.delete_pack_file(pid).is_ok() {
                                summary.deleted_empty_packs += 1;
                                summary.reclaimed_disk_bytes += sz;
                            }
                        }
                    }
                }
            }
        }

        // Flush WAL checkpoint so meta.v2.sqlite stays tidy after GC.
        {
            let conn = self.meta.lock().unwrap();
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }

        Ok(summary)
    }

    /// Audits chunk reference counts and pack live/dead byte accounting across all workspaces
    /// inside a single consistent SQLite transaction.
    /// When `fix == true`, refuses to run if a live mount is active on this store, acquires an
    /// `IMMEDIATE` write transaction across scan + repair so no concurrent writer can interleave,
    /// repairs mismatched `chunks.refcount`, deletes orphan chunks (0 live refs), and recomputes
    /// exact `packs.live_bytes` / `packs.dead_bytes`.
    pub fn fsck(&self, fix: bool) -> Result<FsckSummary> {
        self.fsck_with_options(fix, false)
    }

    /// Audits chunk reference counts, pack accounting, and (when `verify_packs == true`) verifies
    /// every stored chunk in `.pack` files end-to-end (header + decompression + BLAKE3-256) in
    /// parallel across CPU cores (Q5).
    pub fn fsck_with_options(&self, fix: bool, verify_packs: bool) -> Result<FsckSummary> {
        // Problem 4b: Only hold `pack.lock` up front when `fix == true`. Read-only
        // `fsck --verify-packs` scans packs lock-free without stalling concurrent writers, and
        // acquires `pack.lock` ONLY if a chunk fails verification so it can re-query SQLite and
        // re-verify once to eliminate false positives from concurrent GC/dedup pack moves!
        let _pack_guard = if fix {
            let guard = self.acquire_pack_write_lock()?;
            if let Some(mp) = crate::mount::active_mount_for_store(&self.root) {
                return Err(Error::Other(format!(
                    "refusing `fsck --fix` while store is actively mounted at {mp}; unmount first"
                )));
            }
            self.replay_pending_releases_locked()?;
            Some(guard)
        } else {
            None
        };
        let mut conn = self.meta.lock().unwrap();
        let behavior = if fix {
            rusqlite::TransactionBehavior::Immediate
        } else {
            rusqlite::TransactionBehavior::Deferred
        };
        let tx = conn.transaction_with_behavior(behavior)?;
        crate::reparse::verify(&tx)?;
        if self.link_format {
            crate::links::verify(&tx)?;
        }
        let mut summary = FsckSummary::default();

        // 1. Scan all chunk-backed file manifests within one consistent transaction snapshot.
        let invalid: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM inode_manifests m LEFT JOIN inodes i USING(ws_id,inode_id)
                WHERE i.chunk_count IS NULL OR i.chunk_count<=1 OR length(m.entries)<>12*i.chunk_count)",
            [], |r| r.get(0),
        )?;
        if invalid {
            return Err(Error::Corrupt(
                "orphan or invalid multi-chunk manifest".into(),
            ));
        }
        let mut actual_refs: HashMap<i64, (u64, u32)> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT manifest, size FROM inode_payloads WHERE kind = ?1 AND storage_mode = ?2 AND (chunk_count > 0 OR size > 0)",
            )?;
            let rows = stmt.query_map(
                params![i64::from(KIND_FILE), i64::from(STORAGE_CHUNKS)],
                |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)),
            )?;
            for row in rows {
                let (blob, size) = row?;
                summary.files_scanned += 1;
                let mut total = 0i64;
                for entry in decode_manifest(&blob)? {
                    let (refs, len) = actual_refs.entry(entry.id).or_insert((0, entry.raw_len));
                    if *len != entry.raw_len {
                        return Err(Error::Corrupt(format!(
                            "conflicting lengths for chunk {}",
                            entry.id
                        )));
                    }
                    *refs += 1;
                    total += i64::from(entry.raw_len);
                    summary.chunk_refs_counted += 1;
                }
                if total != size {
                    return Err(Error::Corrupt("manifest size mismatch".into()));
                }
            }
        }

        // 2. Compare `chunks` table rows against `actual_refs` and recompute per-pack live bytes.
        let mut ref_fixes: Vec<(Hash32, u64)> = Vec::new();
        let mut orphans_to_delete: Vec<Hash32> = Vec::new();
        let mut pack_live: HashMap<u64, u64> = HashMap::new();
        let mut present_ids: HashSet<i64> = HashSet::new();
        {
            let mut stmt = tx
                .prepare("SELECT hash, pack_id, stored_len, refcount, corrupt, chunk_id, raw_len FROM chunks")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)? as u64,
                    r.get::<_, i64>(3)? as u64,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, u32>(6)?,
                ))
            })?;
            for row in rows {
                let (h_bytes, pack_id, stored_len, db_refs, corrupt, id, raw_len) = row?;
                if h_bytes.len() != 32 {
                    continue;
                }
                let hash: Hash32 = h_bytes.try_into().unwrap();
                summary.total_chunks += 1;
                present_ids.insert(id);
                let (real_refs, len) = actual_refs.get(&id).copied().unwrap_or((0, raw_len));
                if raw_len != len {
                    return Err(Error::Corrupt(format!("length mismatch for chunk {id}")));
                }
                if real_refs == 0 {
                    summary.orphan_chunks += 1;
                    orphans_to_delete.push(hash);
                } else {
                    if corrupt != 0 {
                        summary.corrupt_chunks += 1;
                    } else {
                        let rec_bytes = RECORD_HEADER_BYTES as u64 + stored_len;
                        *pack_live.entry(pack_id).or_insert(0) += rec_bytes;
                    }
                    if real_refs != db_refs {
                        summary.mismatched_refcounts += 1;
                        ref_fixes.push((hash, real_refs));
                    }
                }
            }
        }

        for id in actual_refs.keys() {
            if !present_ids.contains(id) {
                summary.missing_chunks += 1;
            }
        }

        // 3. Compare `packs` live/dead accounting against recomputed `pack_live`.
        let mut pack_fixes: Vec<(u64, u64, u64)> = Vec::new();
        {
            let mut stmt =
                tx.prepare("SELECT pack_id, size_bytes, live_bytes, dead_bytes FROM packs")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)? as u64,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)? as u64,
                    r.get::<_, i64>(3)? as u64,
                ))
            })?;
            for row in rows {
                let (pack_id, size_bytes, db_live, db_dead) = row?;
                let real_live = pack_live.get(&pack_id).copied().unwrap_or(0);
                let data_bytes = size_bytes.saturating_sub(crate::pack::PACK_HEADER_BYTES);
                let real_dead = data_bytes.saturating_sub(real_live);
                if real_live != db_live || real_dead != db_dead {
                    summary.pack_accounting_diffs += 1;
                    pack_fixes.push((pack_id, real_live, real_dead));
                }
            }
        }

        let mutated = fix
            && (!ref_fixes.is_empty() || !orphans_to_delete.is_empty() || !pack_fixes.is_empty());
        if mutated {
            {
                let mut upd =
                    tx.prepare_cached("UPDATE chunks SET refcount = ?1 WHERE hash = ?2")?;
                for (hash, refs) in &ref_fixes {
                    upd.execute(params![*refs as i64, hash.as_slice()])?;
                }
                let mut del = tx.prepare_cached("DELETE FROM chunks WHERE hash = ?1")?;
                for hash in &orphans_to_delete {
                    del.execute(params![hash.as_slice()])?;
                }
                let mut upd_pack = tx.prepare_cached(
                    "UPDATE packs SET live_bytes = ?1, dead_bytes = ?2 WHERE pack_id = ?3",
                )?;
                for &(pack_id, live, dead) in &pack_fixes {
                    upd_pack.execute(params![live as i64, dead as i64, pack_id as i64])?;
                }
            }
            tx.commit()?;
            summary.fixed = true;
            summary.pack_accounting_fixed = pack_fixes.len() as u64;
            self.clear_chunk_loc_cache();
        } else {
            tx.finish()?;
        }

        // Q5: Optional full pack integrity scrub (`fsck --verify-packs`) run outside `self.meta`
        // lock across worker threads so multi-GiB stores verify at full NVMe + AVX2 speed.
        if verify_packs {
            let chunks_to_verify: Vec<(Hash32, ChunkLoc)> = {
                let mut stmt = conn.prepare(
                    "SELECT hash, pack_id, offset, raw_len, stored_len, codec FROM chunks WHERE corrupt = 0 ORDER BY pack_id ASC, offset ASC",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, i64>(2)? as u64,
                        r.get::<_, i64>(3)? as u32,
                        r.get::<_, i64>(4)? as u32,
                        r.get::<_, i64>(5)?,
                    ))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let (hb, pack_id, offset, raw_len, stored_len, codec_id) = row?;
                    if hb.len() == 32 {
                        let h: Hash32 = hb.try_into().unwrap();
                        if let Ok(codec) = Codec::from_db(codec_id) {
                            out.push((
                                h,
                                ChunkLoc {
                                    pack_id,
                                    offset,
                                    raw_len,
                                    stored_len,
                                    codec,
                                },
                            ));
                        } else {
                            summary.corrupt_chunks += 1;
                        }
                    }
                }
                out
            };
            drop(conn);
            if !chunks_to_verify.is_empty() {
                let workers = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
                    .min(chunks_to_verify.len())
                    .max(1);
                let cursor = std::sync::atomic::AtomicUsize::new(0);
                let verified = AtomicU64::new(0);
                let suspects: Mutex<Vec<Hash32>> = Mutex::new(Vec::new());
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        let list = &chunks_to_verify;
                        let cur = &cursor;
                        let ver = &verified;
                        let sus = &suspects;
                        let packs = &self.packs;
                        scope.spawn(move || loop {
                            let idx = cur.fetch_add(1, Ordering::Relaxed);
                            let Some((hash, loc)) = list.get(idx) else {
                                break;
                            };
                            if packs.verify_chunk(hash, *loc).is_ok() {
                                ver.fetch_add(1, Ordering::Relaxed);
                            } else {
                                sus.lock().unwrap().push(*hash);
                            }
                        });
                    }
                });
                summary.verified_chunks += verified.load(Ordering::Relaxed);

                let suspect_hashes = suspects.into_inner().unwrap();
                if !suspect_hashes.is_empty() {
                    // Problem 4b: Acquire `pack.lock` only on suspects (if not already held by
                    // `fix == true`), re-query SQLite for the chunk's latest location, and
                    // re-verify once so concurrent pack moves/deletes never cause false positives.
                    let _recheck_guard = if _pack_guard.is_none() {
                        Some(self.acquire_pack_lock_only_with_timeout(Duration::from_secs(30))?)
                    } else {
                        None
                    };
                    let refreshed: Vec<(Hash32, Option<(ChunkLoc, bool)>)> = {
                        let conn = self.meta.lock().unwrap();
                        let mut stmt = conn.prepare_cached(
                            "SELECT pack_id, offset, raw_len, stored_len, codec, corrupt
                             FROM chunks WHERE hash = ?1",
                        )?;
                        let mut out = Vec::with_capacity(suspect_hashes.len());
                        for hash in suspect_hashes {
                            let row: Option<(u64, u64, u32, u32, i64, i64)> = stmt
                                .query_row(params![hash.as_slice()], |r| {
                                    Ok((
                                        r.get::<_, i64>(0)? as u64,
                                        r.get::<_, i64>(1)? as u64,
                                        r.get::<_, i64>(2)? as u32,
                                        r.get::<_, i64>(3)? as u32,
                                        r.get::<_, i64>(4)?,
                                        r.get::<_, i64>(5)?,
                                    ))
                                })
                                .optional()?;
                            match row {
                                None => out.push((hash, None)),
                                Some((pid, off, rlen, slen, codec_id, corrupt)) => {
                                    if corrupt != 0 {
                                        out.push((
                                            hash,
                                            Some((
                                                ChunkLoc {
                                                    pack_id: pid,
                                                    offset: off,
                                                    raw_len: rlen,
                                                    stored_len: slen,
                                                    codec: Codec::None,
                                                },
                                                true,
                                            )),
                                        ));
                                    } else if let Ok(codec) = Codec::from_db(codec_id) {
                                        out.push((
                                            hash,
                                            Some((
                                                ChunkLoc {
                                                    pack_id: pid,
                                                    offset: off,
                                                    raw_len: rlen,
                                                    stored_len: slen,
                                                    codec,
                                                },
                                                false,
                                            )),
                                        ));
                                    } else {
                                        summary.corrupt_chunks += 1;
                                    }
                                }
                            }
                        }
                        out
                    };
                    for (hash, state) in refreshed {
                        match state {
                            None => {
                                // Chunk was deleted concurrently while scan ran — not corrupt.
                            }
                            Some((_, true)) => {
                                summary.corrupt_chunks += 1;
                            }
                            Some((fresh_loc, false)) => {
                                if self.packs.verify_chunk(&hash, fresh_loc).is_ok() {
                                    summary.verified_chunks += 1;
                                } else {
                                    summary.corrupt_chunks += 1;
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(summary)
    }
}

/// Parses an optional workspace-relative target subpath for `import_dir_to_path`.
/// Rejects host drive paths (`C:\...`), UNC paths (`\\...` / `//...`), and `..` segments.
fn parse_import_target_segments(raw: &str) -> Result<Vec<Vec<u8>>> {
    let bytes = raw.as_bytes();
    if raw.starts_with("\\\\")
        || raw.starts_with("//")
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return Err(Error::InvalidInput(format!(
            "import target path {raw:?} must be workspace-relative (e.g. `evol_release_261204/Library`), not an OS/UNC path"
        )));
    }
    let mut segs = Vec::new();
    for seg in raw.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(Error::InvalidInput(format!(
                "`..` is not allowed in import target path {raw:?}"
            )));
        }
        segs.push(seg.as_bytes().to_vec());
    }
    Ok(segs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_evict_quarter_rotates_cursor_and_preserves_hot_entries() {
        let mut shard: ClockShard<u64, u64> = ClockShard::new();
        for i in 0..100u64 {
            shard.insert(i, i);
            if i >= 50 {
                // Mark upper 50 entries cold (`referenced == false`), keep lower 50 hot.
                shard.entries[i as usize].2.store(false, Ordering::Relaxed);
            }
        }
        assert_eq!(shard.cursor, 0);
        clock_evict_quarter(&mut shard, 100);
        assert_eq!(shard.len(), 75);
        assert!(shard.cursor > 0, "CLOCK eviction hand must advance past 0");
        // All 50 hot entries should survive the first eviction pass.
        for i in 0..50u64 {
            assert!(shard.contains_key(&i), "hot entry {i} must survive pass 1");
        }
        let prev_cursor = shard.cursor;
        clock_evict_quarter(&mut shard, 100);
        assert_eq!(shard.len(), 50);
        assert_ne!(shard.cursor, prev_cursor);
    }
}
