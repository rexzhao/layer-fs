//! Per-workspace local NTFS overlay storage combining:
//! 1. A per-workspace durable single-file staging slab (`overlay/<ws_id>/staging-<gen>.slab`,
//!    1 pre-opened `ParallelFile` handle per workspace) for small files (`<= 256 KiB`).
//!    Eliminates per-file host NTFS `CreateFileW`/`CloseHandle`/`DeleteFileW` syscalls and
//!    endpoint-security / DLP file-hook overhead on small & ephemeral files.
//! 2. Sharded loose NTFS sparse files (`overlay/<ws_id>/<shard>/i<inode_id>.dat`) pooled in a
//!    CLOCK-LRU cache of `ParallelFile` (`FILE_FLAG_OVERLAPPED`) handles for files exceeding
//!    256 KiB (or heavily fragmented random-write databases like LMDB / SQLite).

use crate::error::Result;
use crate::io_profile as io;
use crate::parallel_io::ParallelFile;
use crate::slab::{SlabSetLenOutcome, SlabWriteOutcome, WorkspaceSlab, SLAB_MAX_FILE_BYTES};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

const MAX_OPEN_OVERLAY_HANDLES: usize = 256;
const OVERLAY_COPY_BLOCK: usize = 256 * 1024;

// Experimental CLI only. Never wait for a release slot while holding the pool lock.
#[cfg(feature = "bench-close")]
pub(crate) mod bench_close {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    use std::sync::{Condvar, Mutex, OnceLock};

    static LIMIT: OnceLock<usize> = OnceLock::new();
    static ACTIVE: Mutex<usize> = Mutex::new(0);
    static READY: Condvar = Condvar::new();
    pub(crate) static PEAK: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static WAIT: fs_winfsp::profile::Counter = fs_winfsp::profile::Counter::new();

    pub(super) struct Slot;

    pub(super) fn acquire() -> Slot {
        let limit = *LIMIT.get_or_init(|| match std::env::var("DEDUPFS_BENCH_CLOSE").as_deref() {
            Ok("1") => 1,
            Ok("2") => 2,
            _ => usize::MAX,
        });
        let _wait = WAIT.start();
        let mut active = READY
            .wait_while(ACTIVE.lock().unwrap(), |n| *n >= limit)
            .unwrap();
        *active += 1;
        PEAK.fetch_max(*active, Relaxed);
        Slot
    }

    impl Drop for Slot {
        fn drop(&mut self) {
            *ACTIVE.lock().unwrap() -= 1;
            READY.notify_one();
        }
    }
}

struct OverlayHandlePool {
    handles: HashMap<(u64, u64), (Arc<ParallelFile>, bool)>,
    order: VecDeque<(u64, u64)>,
}

impl OverlayHandlePool {
    fn new() -> Self {
        Self {
            handles: HashMap::with_capacity(MAX_OPEN_OVERLAY_HANDLES),
            order: VecDeque::with_capacity(MAX_OPEN_OVERLAY_HANDLES),
        }
    }

    fn get(&mut self, key: (u64, u64)) -> Option<Arc<ParallelFile>> {
        let (file, ref_bit) = self.handles.get_mut(&key)?;
        *ref_bit = true;
        Some(Arc::clone(file))
    }

    // Return the displaced reference so the caller can release it after unlocking.
    fn insert(&mut self, key: (u64, u64), file: Arc<ParallelFile>) -> Option<Arc<ParallelFile>> {
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.handles.entry(key) {
            return Some(e.insert((file, true)).0);
        }
        // CLOCK second-chance eviction: hot handles get a second chance before eviction.
        let mut displaced = None;
        let mut scanned = 0usize;
        let max_scan = self.order.len().saturating_mul(2).max(1);
        while self.handles.len() >= MAX_OPEN_OVERLAY_HANDLES {
            let Some(cand) = self.order.pop_front() else {
                break;
            };
            scanned += 1;
            if let Some((_, ref_bit)) = self.handles.get_mut(&cand) {
                if *ref_bit && scanned <= max_scan {
                    *ref_bit = false;
                    self.order.push_back(cand);
                    continue;
                }
                let _eviction = io::LOOSE_CLOCK_EVICT.start();
                displaced = self.handles.remove(&cand).map(|entry| entry.0);
                break;
            }
        }
        self.handles.insert(key, (file, true));
        self.order.push_back(key);
        displaced
    }

    fn evict(&mut self, key: (u64, u64)) -> Option<Arc<ParallelFile>> {
        let (file, _) = self.handles.remove(&key)?;
        self.order.retain(|&k| k != key);
        Some(file)
    }

    fn evict_workspace(&mut self, ws_id: u64) -> Vec<Arc<ParallelFile>> {
        let mut removed = Vec::new();
        self.order.retain(|key| {
            if key.0 != ws_id {
                return true;
            }
            if let Some((file, _)) = self.handles.remove(key) {
                removed.push(file);
            }
            false
        });
        removed
    }
}

#[test]
fn explicit_evictions_return_handles_without_disturbing_other_workspaces() {
    let mut pool = OverlayHandlePool::new();
    let file = Arc::new(ParallelFile::open_read(&std::env::current_exe().unwrap()).unwrap());
    for key in [(1, 1), (2, 1), (1, 2), (1, 3)] {
        assert!(pool.insert(key, file.clone()).is_none());
    }
    let single = pool.evict((1, 1)).unwrap();
    assert!(pool.evict((1, 1)).is_none());
    let rest = pool.evict_workspace(1);
    assert_eq!(rest.len(), 2);
    assert_eq!(Arc::strong_count(&file), 5);
    assert_eq!(pool.order, [(2, 1)]);
    assert_eq!(pool.handles.len(), 1);
    drop((single, rest));
    assert_eq!(Arc::strong_count(&file), 2);
}

#[test]
fn clock_returns_displaced_handles_and_preserves_second_chances() {
    let mut pool = OverlayHandlePool::new();
    let path = std::env::current_exe().unwrap();
    let first = Arc::new(ParallelFile::open_read(&path).unwrap());
    let other = Arc::new(ParallelFile::open_read(&path).unwrap());
    let n = MAX_OPEN_OVERLAY_HANDLES as u64;
    assert!(pool.insert((1, 0), first.clone()).is_none());
    for id in 1..n {
        assert!(pool.insert((1, id), other.clone()).is_none());
    }
    let old = pool.insert((1, n), other.clone()).unwrap();
    assert!(Arc::ptr_eq(&old, &first));
    assert!(pool.get((1, 0)).is_none());
    let held = pool.get((1, 1)).unwrap();
    assert!(pool.insert((1, n + 1), other.clone()).is_some());
    assert!(pool.get((1, 2)).is_none());
    let replaced = pool.insert((1, 1), first).unwrap();
    assert!(Arc::ptr_eq(&held, &replaced));
    assert_eq!(pool.handles.len(), MAX_OPEN_OVERLAY_HANDLES);
    assert_eq!(pool.order.len(), MAX_OPEN_OVERLAY_HANDLES);
}

/// Manages per-workspace staging slabs (`staging-<gen>.slab`) and loose NTFS sparse overlay files
/// (`<store>/overlay/<ws_id>/<shard>/i<inode_id>.dat`).
#[derive(Clone)]
pub struct OverlayStore {
    root: PathBuf,
    pool: Arc<Mutex<OverlayHandlePool>>,
    // Outlives metadata writeback and handle eviction. Keep IDs, never pin handles.
    pending_loose: Arc<Mutex<HashSet<(u64, u64)>>>,
    slabs: Arc<RwLock<HashMap<u64, Arc<WorkspaceSlab>>>>,
}

impl OverlayStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            pool: Arc::new(Mutex::new(OverlayHandlePool::new())),
            pending_loose: Arc::default(),
            slabs: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn workspace_dir(&self, ws_id: u64) -> PathBuf {
        self.root.join(ws_id.to_string())
    }

    /// Path of the clean-shutdown marker written on graceful backend drop and removed on open.
    pub fn clean_marker_path(&self, ws_id: u64) -> PathBuf {
        self.workspace_dir(ws_id).join(".clean")
    }

    /// Pre-creates all 256 hex shard subdirectories (`00`..`ff`) for `ws_id` so subsequent loose
    /// file promotions never pay per-file `create_dir_all` syscalls, and eagerly opens the
    /// workspace's staging slab so any prior crash recovery happens up front.
    pub fn precreate_shards(&self, ws_id: u64) {
        let ws_dir = self.workspace_dir(ws_id);
        let _ = fs::create_dir_all(&ws_dir);
        for shard in 0u8..=255 {
            let dir = ws_dir.join(format!("{shard:02x}"));
            let _ = fs::create_dir(&dir);
        }
        let _ = self.slab(ws_id);
    }

    /// Returns the path of the loose NTFS overlay file for `(ws_id, inode_id)` (used once a file
    /// exceeds `SLAB_MAX_FILE_BYTES` or is imported directly as a loose file).
    pub fn file_path(&self, ws_id: u64, inode_id: u64) -> PathBuf {
        let shard = format!("{:02x}", (inode_id & 0xff) as u8);
        self.workspace_dir(ws_id)
            .join(shard)
            .join(format!("i{inode_id}.dat"))
    }

    /// Opens (or retrieves from cache) the staging slab for `ws_id`.
    pub fn slab(&self, ws_id: u64) -> Result<Arc<WorkspaceSlab>> {
        if let Some(hit) = self.slabs.read().unwrap().get(&ws_id) {
            return Ok(Arc::clone(hit));
        }
        let mut map = self.slabs.write().unwrap();
        if let Some(hit) = map.get(&ws_id) {
            return Ok(Arc::clone(hit));
        }
        let slab = WorkspaceSlab::open(self.workspace_dir(ws_id))?;
        // If a prior crash occurred mid-promotion (after creating the loose file but before
        // appending `REC_DEL` to the slab), drop the stale slab entry so the newer loose file wins.
        let _ = slab.drop_if_promoted(|inode_id| self.file_path(ws_id, inode_id).exists());
        let arc = Arc::new(slab);
        map.insert(ws_id, Arc::clone(&arc));
        Ok(arc)
    }

    /// Evicts any cached open loose file handle for `(ws_id, inode_id)`.
    pub fn evict_handle(&self, ws_id: u64, inode_id: u64) {
        let removed = io::LOOSE_EVICT_WAIT
            .measure(|| self.pool.lock().unwrap())
            .evict((ws_id, inode_id));
        drop(removed);
    }

    /// Registers a brand-new empty inode in the workspace staging slab with ZERO host NTFS
    /// syscalls (`CreateFileW` / `GetFileAttributesW` are completely bypassed).
    pub fn create_empty_new(&self, ws_id: u64, inode_id: u64) -> Result<()> {
        let slab = self.slab(ws_id)?;
        slab.register_empty(inode_id)
    }

    /// Creates or truncates an overlay file for `(ws_id, inode_id)`, placing it in the workspace
    /// staging slab. If a loose NTFS file previously existed for this inode, deletes it FIRST so
    /// slab and loose storage never shadow each other.
    pub fn create_empty(&self, ws_id: u64, inode_id: u64) -> Result<()> {
        let slab = self.slab(ws_id)?;
        if slab.contains(inode_id) {
            return slab.register_empty(inode_id);
        }
        self.evict_handle(ws_id, inode_id);
        let path = self.file_path(ws_id, inode_id);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.pending_loose.lock().unwrap().remove(&(ws_id, inode_id));
        slab.register_empty(inode_id)
    }

    /// Creates a loose NTFS sparse file initialized with `initial` bytes and caches its handle.
    fn create_loose_with_bytes(
        &self,
        ws_id: u64,
        inode_id: u64,
        initial: &[u8],
    ) -> Result<Arc<ParallelFile>> {
        self.evict_handle(ws_id, inode_id);
        let path = io::LOOSE_PATH.measure(|| self.file_path(ws_id, inode_id));
        let file = match io::LOOSE_CREATE.measure(|| ParallelFile::create_loose(&path)) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent() {
                    io::LOOSE_MKDIR.measure(|| fs::create_dir_all(parent))?;
                }
                io::LOOSE_CREATE.measure(|| ParallelFile::create_loose(&path))?
            }
            Err(e) => return Err(e.into()),
        };
        if !initial.is_empty() {
            io::LOOSE_MIGRATE.measure(|| file.write_all_at(0, initial))?;
        }
        let _cache = io::LOOSE_CACHE.start();
        Ok(self.cache_handle((ws_id, inode_id), file))
    }

    fn cache_handle(&self, key: (u64, u64), file: ParallelFile) -> Arc<ParallelFile> {
        let file = Arc::new(file);
        let displaced = {
            let mut pool = io::LOOSE_INSERT_WAIT.measure(|| self.pool.lock().unwrap());
            pool.insert(key, Arc::clone(&file))
        };
        // Dropping the last reference can synchronously close a Windows file handle.
        if let Some(old) = displaced {
            #[cfg(feature = "bench-close")]
            let _slot = bench_close::acquire();
            io::LOOSE_RELEASE.measure(|| drop(old));
        }
        file
    }

    /// Opens an existing loose overlay file for parallel read/write (creating if absent).
    /// Fast path tries opening directly in 1 syscall without `create_dir_all` / `exists`.
    fn open_rw(&self, ws_id: u64, inode_id: u64) -> Result<ParallelFile> {
        let path = self.file_path(ws_id, inode_id);
        match ParallelFile::open_existing_rw(&path) {
            Ok(file) => return Ok(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(ParallelFile::open_or_create_rw(&path)?)
    }

    /// Returns `true` if `(ws_id, inode_id)` exists in either the staging slab or as a loose file.
    pub fn exists(&self, ws_id: u64, inode_id: u64) -> bool {
        if self.slab(ws_id).is_ok_and(|s| s.contains(inode_id)) {
            return true;
        }
        self.file_path(ws_id, inode_id).exists()
    }

    /// Returns the on-disk byte length of `(ws_id, inode_id)`'s overlay payload if present in
    /// either the staging slab or as a loose NTFS file.
    pub fn file_len_if_exists(&self, ws_id: u64, inode_id: u64) -> Option<u64> {
        if let Ok(slab) = self.slab(ws_id) {
            if let Some(len) = slab.file_len(inode_id) {
                return Some(len);
            }
        }
        fs::metadata(self.file_path(ws_id, inode_id))
            .ok()
            .map(|m| m.len())
    }

    /// Gets a pooled parallel RW handle for an existing loose overlay file (or `None` if absent).
    fn get_cached_existing(&self, ws_id: u64, inode_id: u64) -> Result<Option<Arc<ParallelFile>>> {
        let key = (ws_id, inode_id);
        if let Some(hit) = self.pool.lock().unwrap().get(key) {
            return Ok(Some(hit));
        }
        let path = self.file_path(ws_id, inode_id);
        let file = match ParallelFile::open_existing_rw(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                // Fallback to read-only open if file has read-only OS attributes (do not
                // place an RO-only handle into the shared RW pool).
                return match ParallelFile::open_read(&path) {
                    Ok(f) => Ok(Some(Arc::new(f))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e.into()),
                };
            }
        };
        Ok(Some(self.cache_handle(key, file)))
    }

    /// Gets a pooled parallel RW handle for a loose overlay file, creating it if absent.
    fn get_cached_rw(&self, ws_id: u64, inode_id: u64) -> Result<Arc<ParallelFile>> {
        let key = (ws_id, inode_id);
        if let Some(hit) = self.pool.lock().unwrap().get(key) {
            return Ok(hit);
        }
        let file = self.open_rw(ws_id, inode_id)?;
        Ok(self.cache_handle(key, file))
    }

    /// Positional read from an overlay file (returns short slice at EOF).
    pub fn read_at(&self, ws_id: u64, inode_id: u64, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.read_at_known_len(ws_id, inode_id, None, offset, len)
    }

    /// Positional read using either the staging slab or a pooled loose handle. When `known_len` is
    /// provided from `CachedInode`, avoids per-call `metadata()` syscalls.
    pub fn read_at_known_len(
        &self,
        ws_id: u64,
        inode_id: u64,
        known_len: Option<u64>,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; len];
        let n = self.read_into_known_len(ws_id, inode_id, known_len, offset, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Positional read directly into caller's `dst` buffer (zero intermediate allocation).
    pub fn read_into_known_len(
        &self,
        ws_id: u64,
        inode_id: u64,
        known_len: Option<u64>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        if let Some(n) = self
            .slab(ws_id)?
            .read_into(inode_id, known_len, offset, dst)?
        {
            return Ok(n);
        }
        let Some(file) = self.get_cached_existing(ws_id, inode_id)? else {
            return Ok(0);
        };
        let file_len = match known_len {
            Some(l) => l,
            None => file.len()?,
        };
        if offset >= file_len {
            return Ok(0);
        }
        let to_read = (file_len - offset).min(dst.len() as u64) as usize;
        let mut done = 0usize;
        while done < to_read {
            let n = file.read_at(offset + done as u64, &mut dst[done..to_read])?;
            if n == 0 {
                break;
            }
            done += n;
        }
        if known_len.is_some() && done < to_read {
            // Sparse tail past physical EOF reads as zeros up to `to_read`.
            dst[done..to_read].fill(0);
            return Ok(to_read);
        }
        Ok(done)
    }

    /// Exact positional read from either the staging slab or loose file (used by dedup chunk
    /// recovery). Returns `Ok(true)` iff all `dst.len()` bytes were read.
    pub fn read_exact_at(
        &self,
        ws_id: u64,
        inode_id: u64,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<bool> {
        if dst.is_empty() {
            return Ok(true);
        }
        if let Some(n) = self.slab(ws_id)?.read_into(inode_id, None, offset, dst)? {
            return Ok(n == dst.len());
        }
        let Some(file) = self.get_cached_existing(ws_id, inode_id)? else {
            return Ok(false);
        };
        let mut done = 0usize;
        while done < dst.len() {
            let n = file.read_at(offset + done as u64, &mut dst[done..])?;
            if n == 0 {
                return Ok(false);
            }
            done += n;
        }
        Ok(true)
    }

    /// Streams an overlay file (whether in the staging slab or a loose NTFS file) through FastCDC,
    /// returning `Ok(Some(total_bytes))` or `Ok(None)` if no overlay payload exists.
    pub fn chunk_file<F>(&self, ws_id: u64, inode_id: u64, mut on_chunk: F) -> Result<Option<u64>>
    where
        F: FnMut(&[u8]) -> Result<()>,
    {
        if let Some(bytes) = self.slab(ws_id)?.read_all(inode_id)? {
            let mut off = 0usize;
            while off < bytes.len() {
                let cut = crate::chunker::next_cut(&bytes[off..]);
                on_chunk(&bytes[off..off + cut])?;
                off += cut;
            }
            return Ok(Some(bytes.len() as u64));
        }
        let path = self.file_path(ws_id, inode_id);
        let mut file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let len = crate::chunker::chunk_reader(&mut file, on_chunk)?;
        Ok(Some(len))
    }

    /// Copies the overlay payload of `(src_ws, src_inode)` into `(dst_ws, dst_inode)`.
    /// Small payloads land directly in the destination workspace's staging slab; large payloads
    /// stream directly to a loose NTFS file. Returns `Ok(None)` if the source payload is absent.
    pub fn copy_file(
        &self,
        src_ws: u64,
        src_inode: u64,
        dst_ws: u64,
        dst_inode: u64,
    ) -> Result<Option<u64>> {
        self.copy_file_reporting(src_ws, src_inode, dst_ws, dst_inode, |_| {})
    }

    pub(crate) fn copy_file_reporting(
        &self,
        src_ws: u64,
        src_inode: u64,
        dst_ws: u64,
        dst_inode: u64,
        mut written: impl FnMut(u64),
    ) -> Result<Option<u64>> {
        if let Some(bytes) = self.slab(src_ws)?.read_all(src_inode)? {
            self.create_empty(dst_ws, dst_inode)?;
            if !bytes.is_empty() {
                self.write_at_fast(dst_ws, dst_inode, 0, &bytes)?;
                written(bytes.len() as u64);
            }
            return Ok(Some(bytes.len() as u64));
        }
        let src_path = self.file_path(src_ws, src_inode);
        let mut input = match File::open(&src_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let src_len = input.metadata()?.len();
        if src_len <= SLAB_MAX_FILE_BYTES as u64 {
            let mut buf = Vec::with_capacity(src_len as usize);
            input.read_to_end(&mut buf)?;
            self.create_empty(dst_ws, dst_inode)?;
            if !buf.is_empty() {
                self.write_at_fast(dst_ws, dst_inode, 0, &buf)?;
                written(buf.len() as u64);
            }
            return Ok(Some(buf.len() as u64));
        }

        let dst_slab = self.slab(dst_ws)?;
        let dst_file = self.create_loose_with_bytes(dst_ws, dst_inode, &[])?;
        let mut buf = vec![0u8; OVERLAY_COPY_BLOCK];
        let mut offset = 0u64;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dst_file.write_all_at(offset, &buf[..n])?;
            written(n as u64);
            offset += n as u64;
        }
        self.pending_loose.lock().unwrap().insert((dst_ws, dst_inode));
        dst_slab.remove(dst_inode)?;
        Ok(Some(offset))
    }

    /// Positional write to an overlay file, returning `offset + data.len()` without an extra
    /// `metadata()` syscall. Transparently promotes slab files exceeding `SLAB_MAX_FILE_BYTES` (or
    /// `SLAB_MAX_EXTENTS`) to loose NTFS sparse files.
    pub fn write_at_fast(
        &self,
        ws_id: u64,
        inode_id: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<u64> {
        let slab = self.slab(ws_id)?;
        match slab.try_write(inode_id, offset, data)? {
            SlabWriteOutcome::Written(end_pos) => return Ok(end_pos),
            SlabWriteOutcome::NeedsPromote(existing) => {
                // Write loose file FIRST, then remove slab entry so crash recovery always sees
                // complete data in the loose file.
                let file = self.create_loose_with_bytes(ws_id, inode_id, &existing)?;
                if !data.is_empty() {
                    io::LOOSE_WRITE.measure(|| file.write_all_at(offset, data))?;
                }
                self.pending_loose.lock().unwrap().insert((ws_id, inode_id));
                io::SLAB_REMOVE.measure(|| slab.remove(inode_id))?;
                return Ok(offset.saturating_add(data.len() as u64));
            }
            SlabWriteOutcome::NotInSlab => {}
        }

        // Not currently tracked in slab: if no loose handle is cached AND no loose file exists on
        // disk (e.g. a reopened 0-byte `STORAGE_OVERLAY` inode) AND the write fits in the slab,
        // stage it in the slab instead of creating a loose NTFS file.
        let end_pos = offset.saturating_add(data.len() as u64);
        if end_pos <= SLAB_MAX_FILE_BYTES as u64 {
            let has_cached_loose = self.pool.lock().unwrap().get((ws_id, inode_id)).is_some();
            if !has_cached_loose && !self.file_path(ws_id, inode_id).exists() {
                slab.register_empty(inode_id)?;
                if let SlabWriteOutcome::Written(ep) = slab.try_write(inode_id, offset, data)? {
                    return Ok(ep);
                }
            }
        }

        let file = io::LOOSE_HANDLE.measure(|| self.get_cached_rw(ws_id, inode_id))?;
        io::LOOSE_WRITE.measure(|| file.write_all_at(offset, data))?;
        self.pending_loose.lock().unwrap().insert((ws_id, inode_id));
        Ok(end_pos)
    }

    // A process crash loses the pending set, even for unchanged file lengths.
    // Rebuild it in the existing dirty-recovery scan only.
    pub(crate) fn recover_len(&self, ws_id: u64, inode_id: u64) -> Result<Option<u64>> {
        if let Some(len) = self.slab(ws_id)?.file_len(inode_id) {
            return Ok(Some(len));
        }
        match fs::metadata(self.file_path(ws_id, inode_id)) {
            Ok(meta) => {
                self.pending_loose.lock().unwrap().insert((ws_id, inode_id));
                Ok(Some(meta.len()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn pending_loose(&self, ws_id: u64) -> Vec<u64> {
        self.pending_loose.lock().unwrap().iter()
            .filter_map(|&(ws, id)| (ws == ws_id).then_some(id))
            .collect()
    }

    /// Caller holds the inode lock. Recheck after the volume snapshot because
    /// the inode may already have been synced, removed or deduplicated.
    pub(crate) fn sync_pending_loose(&self, ws_id: u64, inode_id: u64) -> Result<()> {
        let key = (ws_id, inode_id);
        if !self.pending_loose.lock().unwrap().contains(&key) {
            return Ok(());
        }
        // A one-shot sync of an evicted file must not displace another dirty handle.
        let cached = self.pool.lock().unwrap().get(key);
        if let Some(file) = cached {
            file.sync_data()?;
        } else {
            fs::OpenOptions::new().write(true)
                .open(self.file_path(ws_id, inode_id))?.sync_data()?;
        }
        self.pending_loose.lock().unwrap().remove(&key);
        Ok(())
    }

    /// Flushes OS buffers for an overlay file to durable storage (`FlushFileBuffers` / `fdatasync`).
    pub fn sync_data(&self, ws_id: u64, inode_id: u64) -> Result<()> {
        let slab = self.slab(ws_id)?;
        if slab.contains(inode_id) {
            return slab.sync_data();
        }
        if let Some(file) = self.get_cached_existing(ws_id, inode_id)? {
            file.sync_data()?;
            self.pending_loose.lock().unwrap().remove(&(ws_id, inode_id));
        } else if self.pending_loose.lock().unwrap().contains(&(ws_id, inode_id)) {
            return Err(crate::Error::Corrupt(format!("missing dirty overlay {ws_id}/{inode_id}")));
        }
        Ok(())
    }

    /// Flushes the workspace's active staging slab (if open) to durable storage.
    pub fn sync_slab(&self, ws_id: u64) -> Result<()> {
        let slab = self.slabs.read().unwrap().get(&ws_id).cloned();
        if let Some(slab) = slab {
            slab.sync_data()?;
        }
        Ok(())
    }

    /// Compacts or resets `ws_id`'s staging slab if dead space exceeds threshold.
    pub fn compact_if_needed(&self, ws_id: u64) -> Result<()> {
        let slab = self.slabs.read().unwrap().get(&ws_id).cloned();
        if let Some(slab) = slab {
            slab.compact_if_needed()?;
        }
        Ok(())
    }

    /// Compacts or resets all currently open workspace staging slabs if dead space exceeds threshold.
    pub fn compact_all_if_needed(&self) -> Result<()> {
        let slabs: Vec<Arc<WorkspaceSlab>> = self.slabs.read().unwrap().values().cloned().collect();
        for slab in slabs {
            slab.compact_if_needed()?;
        }
        Ok(())
    }

    /// Positional write to an overlay file, returning the new file length.
    pub fn write_at(
        &self,
        ws_id: u64,
        inode_id: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<u64> {
        let end_pos = self.write_at_fast(ws_id, inode_id, offset, data)?;
        Ok(self.file_len_if_exists(ws_id, inode_id).unwrap_or(end_pos))
    }

    /// Resizes an overlay file (truncating or sparse zero-extending).
    /// Promotes slab files exceeding `SLAB_MAX_FILE_BYTES` transparently to loose NTFS sparse files.
    pub fn set_len(&self, ws_id: u64, inode_id: u64, new_len: u64) -> Result<()> {
        let slab = self.slab(ws_id)?;
        match slab.try_set_len(inode_id, new_len)? {
            SlabSetLenOutcome::Updated => return Ok(()),
            SlabSetLenOutcome::NeedsPromote(existing) => {
                let file = self.create_loose_with_bytes(ws_id, inode_id, &existing)?;
                if new_len >= 64 * 1024 {
                    file.set_sparse();
                }
                file.set_len(new_len)?;
                self.pending_loose.lock().unwrap().insert((ws_id, inode_id));
                slab.remove(inode_id)?;
                return Ok(());
            }
            SlabSetLenOutcome::NotInSlab => {}
        }

        if new_len <= SLAB_MAX_FILE_BYTES as u64 {
            let has_cached_loose = self.pool.lock().unwrap().get((ws_id, inode_id)).is_some();
            if !has_cached_loose && !self.file_path(ws_id, inode_id).exists() {
                slab.register_empty(inode_id)?;
                if matches!(slab.try_set_len(inode_id, new_len)?, SlabSetLenOutcome::Updated) {
                    return Ok(());
                }
            }
        }

        let file = self.get_cached_rw(ws_id, inode_id)?;
        if new_len >= 64 * 1024 {
            file.set_sparse();
        }
        file.set_len(new_len)?;
        self.pending_loose.lock().unwrap().insert((ws_id, inode_id));
        Ok(())
    }

    /// Deletes the overlay payload for `(ws_id, inode_id)` (from staging slab with 0 NTFS syscalls,
    /// or loose file if promoted).
    pub fn remove_file(&self, ws_id: u64, inode_id: u64) -> Result<()> {
        if self.slab(ws_id)?.remove(inode_id)? {
            return Ok(());
        }
        self.evict_handle(ws_id, inode_id);
        let path = self.file_path(ws_id, inode_id);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.pending_loose.lock().unwrap().remove(&(ws_id, inode_id));
        Ok(())
    }

    /// Deletes all overlay files (including the staging slab) for a removed workspace.
    pub fn remove_workspace(&self, ws_id: u64) -> Result<()> {
        self.pending_loose.lock().unwrap().retain(|&(ws, _)| ws != ws_id);
        let removed = self.pool.lock().unwrap().evict_workspace(ws_id);
        drop(removed);
        // Drop the workspace's open staging slab handle BEFORE removing its directory on Windows!
        self.slabs.write().unwrap().remove(&ws_id);
        let dir = self.workspace_dir(ws_id);
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}
