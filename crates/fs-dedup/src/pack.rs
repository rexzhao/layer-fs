//! Immutable append-only external `.pack` files with O(1) positional reads and a
//! sharded in-memory LRU decoded chunk cache.

use crate::io_profile as io;
use crate::chunker::{decompress_chunk_arc, decompress_chunk_into, Codec, Hash32};
use crate::error::{Error, Result};
use crate::parallel_io::ParallelFile;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};

#[cfg(pack_mmap)]
mod mapped;

pub const PACK_MAGIC: &[u8; 8] = b"DDFSPCK1";
pub const PACK_HEADER_BYTES: u64 = 16;
pub const RECORD_MAGIC: u32 = 0x4348_4E4B; // "CHNK"
pub const RECORD_HEADER_BYTES: usize = 48;

pub const DEFAULT_PACK_TARGET_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB
pub const DEFAULT_CACHE_BYTES: usize = 256 * 1024 * 1024; // 256 MiB
const MAX_OPEN_PACK_READERS: usize = 1024;
const CACHE_SHARDS: usize = 16;

/// Location of a stored chunk inside a `.pack` file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkLoc {
    pub pack_id: u64,
    pub offset: u64,
    pub raw_len: u32,
    pub stored_len: u32,
    pub codec: Codec,
}

/// Read-at helper using positional OS I/O (lock-free concurrent reads on Windows & Unix).
pub fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;

    while !buf.is_empty() {
        #[cfg(windows)]
        let n = file.seek_read(buf, offset)?;
        #[cfg(unix)]
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(Error::Corrupt(format!(
                "unexpected EOF reading pack at offset {offset}"
            )));
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// Returns the filename path of pack `pack_id` inside `packs_dir`.
pub fn pack_path(packs_dir: &Path, pack_id: u64) -> PathBuf {
    packs_dir.join(format!("{pack_id:08}.pack"))
}

struct ActiveWriter {
    pack_id: u64,
    writer: BufWriter<File>,
    offset: u64,
}

/// Append-only pack writer serialized by an internal mutex; automatically rolls to a new
/// pack file when `pack_target_bytes` is reached.
pub struct PackWriter {
    packs_dir: PathBuf,
    pack_target_bytes: u64,
    next_pack_id: u64,
    active: Option<ActiveWriter>,
    /// Newly created or grown packs since the last `take_pack_updates()` call: `(pack_id, size_bytes, sealed)`.
    pending_packs: HashMap<u64, (u64, bool)>,
}

impl PackWriter {
    pub fn new(packs_dir: PathBuf, pack_target_bytes: u64, next_pack_id: u64) -> Self {
        Self {
            packs_dir,
            pack_target_bytes: pack_target_bytes.max(1024 * 1024),
            next_pack_id: next_pack_id.max(1),
            active: None,
            pending_packs: HashMap::new(),
        }
    }

    fn ensure_open(&mut self) -> Result<&mut ActiveWriter> {
        if self.active.is_none() {
            fs::create_dir_all(&self.packs_dir)?;
            // Never truncate an existing pack file: allocate a fresh `pack_id` using `create_new`
            // (O_EXCL / CREATE_NEW) so committed packs can never be overwritten.
            let (pack_id, mut file) = loop {
                let candidate = self.next_pack_id;
                self.next_pack_id += 1;
                let path = pack_path(&self.packs_dir, candidate);
                match OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&path)
                {
                    Ok(f) => break (candidate, f),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e.into()),
                }
            };
            let mut hdr = [0u8; 16];
            hdr[..8].copy_from_slice(PACK_MAGIC);
            hdr[8..16].copy_from_slice(&pack_id.to_le_bytes());
            file.write_all(&hdr)?;
            self.pending_packs.insert(pack_id, (PACK_HEADER_BYTES, false));
            self.active = Some(ActiveWriter {
                pack_id,
                writer: BufWriter::with_capacity(256 * 1024, file),
                offset: PACK_HEADER_BYTES,
            });
        }
        Ok(self.active.as_mut().unwrap())
    }

    /// Appends one chunk record and returns its `ChunkLoc`.
    pub fn append(
        &mut self,
        hash: &Hash32,
        codec: Codec,
        raw_len: u32,
        stored: &[u8],
    ) -> Result<ChunkLoc> {
        let stored_len = u32::try_from(stored.len())
            .map_err(|_| Error::InvalidInput("chunk payload exceeds u32".into()))?;
        let record_bytes = RECORD_HEADER_BYTES as u64 + u64::from(stored_len);

        // Roll pack if current active pack is non-empty and adding this record exceeds target.
        if let Some(active) = &self.active {
            if active.offset > PACK_HEADER_BYTES
                && active.offset.saturating_add(record_bytes) > self.pack_target_bytes
            {
                self.seal_active()?;
            }
        }

        let active = self.ensure_open()?;
        let offset = active.offset;
        let pack_id = active.pack_id;

        let mut header = [0u8; RECORD_HEADER_BYTES];
        header[0..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
        header[4] = codec as u8;
        header[5] = 0; // flags
        header[6..8].copy_from_slice(&0u16.to_le_bytes());
        header[8..12].copy_from_slice(&raw_len.to_le_bytes());
        header[12..16].copy_from_slice(&stored_len.to_le_bytes());
        header[16..48].copy_from_slice(hash);

        active.writer.write_all(&header)?;
        active.writer.write_all(stored)?;
        active.offset += record_bytes;
        let new_offset = active.offset;
        self.pending_packs.insert(pack_id, (new_offset, false));

        Ok(ChunkLoc {
            pack_id,
            offset,
            raw_len,
            stored_len,
            codec,
        })
    }

    /// Flushes buffered bytes of the active pack so readers immediately observe appended records.
    pub fn flush(&mut self) -> Result<()> {
        if let Some(active) = &mut self.active {
            active.writer.flush()?;
        }
        Ok(())
    }

    /// Flushes and durably syncs (`sync_data`) the active pack to storage so newly written
    /// chunks survive power loss before any old copy (overlay file or compacted pack) is deleted.
    pub fn sync_data(&mut self) -> Result<()> {
        if let Some(active) = &mut self.active {
            active.writer.flush()?;
            active.writer.get_ref().sync_data()?;
        }
        Ok(())
    }

    /// Flushes, syncs to disk, and seals the active pack.
    pub fn seal_active(&mut self) -> Result<()> {
        if let Some(mut active) = self.active.take() {
            active.writer.flush()?;
            active.writer.get_ref().sync_data()?;
            self.pending_packs.insert(active.pack_id, (active.offset, true));
        }
        Ok(())
    }

    /// Drains pack size/seal updates to persist in `meta.sqlite`.
    pub fn take_pack_updates(&mut self) -> Vec<(u64, u64, bool)> {
        self.pending_packs
            .drain()
            .map(|(id, (size, sealed))| (id, size, sealed))
            .collect()
    }

    /// Flushes and closes the active pack handle without marking it sealed, so another
    /// serialized writer can safely resume or allocate the next pack after `pack.lock` releases.
    pub fn close_active(&mut self) -> Result<()> {
        if let Some(mut active) = self.active.take() {
            active.writer.flush()?;
        }
        Ok(())
    }

    /// Synchronizes `next_pack_id` and optionally resumes the latest committed unsealed pack
    /// from SQLite while holding the exclusive cross-process store pack lock.
    pub fn sync_from_db(
        &mut self,
        db_next_pack_id: u64,
        unsealed: Option<(u64, u64)>,
    ) -> Result<()> {
        self.close_active()?;
        self.pending_packs.clear();
        self.next_pack_id = db_next_pack_id.max(1);
        if let Some((pid, sz)) = unsealed {
            if sz < self.pack_target_bytes {
                self.resume_pack(pid, sz)?;
            }
        }
        Ok(())
    }

    /// Resumes writing into an existing unsealed pack if one exists (optional optimization).
    pub fn resume_pack(&mut self, pack_id: u64, size_bytes: u64) -> Result<()> {
        let path = pack_path(&self.packs_dir, pack_id);
        if !path.exists() {
            return Ok(());
        }
        let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
        file.set_len(size_bytes)?;
        file.seek(SeekFrom::End(0))?;
        self.active = Some(ActiveWriter {
            pack_id,
            writer: BufWriter::with_capacity(256 * 1024, file),
            offset: size_bytes,
        });
        if self.next_pack_id <= pack_id {
            self.next_pack_id = pack_id + 1;
        }
        Ok(())
    }
}

type SingleFlightOutcome = std::result::Result<Arc<[u8]>, String>;
type SingleFlightSlot = Arc<(Mutex<Option<SingleFlightOutcome>>, Condvar)>;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct CacheStats {
    pub bytes: usize,
    pub limit: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_readers: Option<usize>,
}

// A raw page never satisfies a whole-chunk lookup or a different page's flight.
const PAGE_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ReadMode {
    Normal,
    Small,
    Scan,
    #[cfg(pack_mmap)]
    Stream { scan: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CacheKey {
    Whole(Hash32),
    Page(Hash32, u32),
}

struct CacheShard {
    hits: u64,
    misses: u64,
    evictions: u64,
    map: HashMap<CacheKey, (Arc<[u8]>, bool)>,
    generation: u64,
    in_flight: HashMap<CacheKey, SingleFlightSlot>,
    order: VecDeque<CacheKey>,
    // One replaceable scan block per shard under pressure, within the byte budget.
    scan: Option<(Hash32, Arc<[u8]>)>,
    bytes: usize,
    limit: usize,
}

impl CacheShard {
    fn new(limit: usize) -> Self {
        Self {
            map: HashMap::new(),
            generation: 0,
            in_flight: HashMap::new(),
            order: VecDeque::new(),
            scan: None,
            hits: 0,
            misses: 0,
            evictions: 0,
            bytes: 0,
            limit,
        }
    }

    /// CLOCK-LRU lookup: marks the hit entry referenced so hot chunks get second chances.
    fn get(&mut self, key: CacheKey) -> Option<Arc<[u8]>> {
        let hit = self.lookup(key);
        if hit.is_none() {
            self.misses += 1;
        }
        hit
    }

    fn lookup(&mut self, key: CacheKey) -> Option<Arc<[u8]>> {
        if let Some((data, referenced)) = self.map.get_mut(&key) {
            *referenced = true;
            self.hits += 1;
            return Some(Arc::clone(data));
        }
        if let Some((hash, data)) = &self.scan {
            if key == CacheKey::Whole(*hash) {
                self.hits += 1;
                return Some(Arc::clone(data));
            }
        }
        None
    }

    fn evict_to(&mut self, budget: usize, transient: bool) {
        if transient || self.bytes > budget {
            if let Some((_, old)) = self.scan.take() {
                self.bytes -= old.len();
                self.evictions += 1;
            }
        }
        while self.bytes > budget {
            let Some(cand) = self.order.pop_front() else {
                break;
            };
            if let Some((_, referenced)) = self.map.get_mut(&cand) {
                if *referenced {
                    // Second chance: clear reference bit and re-queue at tail.
                    *referenced = false;
                    self.order.push_back(cand);
                    continue;
                }
            }
            if let Some((old, _)) = self.map.remove(&cand) {
                self.evictions += 1;
                self.bytes = self.bytes.saturating_sub(old.len());
            }
        }
    }

    fn insert(&mut self, key: CacheKey, data: Arc<[u8]>, scan: bool) {
        if self.limit == 0 || data.len() > self.limit {
            return;
        }
        if let Some((_, referenced)) = self.map.get_mut(&key) {
            *referenced = true;
            return;
        }
        // Split/decoded blocks already cost an allocation. Reuse spare room for
        // them on a second pass, reserving space for one maximum-size boundary.
        let transient = scan
            && self.bytes.saturating_add(data.len())
                > self.limit.saturating_sub(crate::chunker::MAX_CHUNK_BYTES);
        self.evict_to(self.limit - data.len(), transient);
        self.bytes += data.len();
        if let (true, CacheKey::Whole(hash)) = (transient, key) {
            self.scan = Some((hash, data));
            return;
        }
        if scan {
            self.order.push_front(key);
        } else {
            self.order.push_back(key);
        }
        self.map.insert(key, (data, !scan));
    }
}

struct ReaderPool {
    handles: HashMap<u64, Arc<ParallelFile>>,
    order: VecDeque<u64>,
}

impl ReaderPool {
    fn new() -> Self {
        Self {
            handles: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get_cached(&self, pack_id: u64) -> Option<Arc<ParallelFile>> {
        self.handles.get(&pack_id).cloned()
    }

    fn insert_opened(&mut self, pack_id: u64, file: Arc<ParallelFile>) -> Arc<ParallelFile> {
        if let Some(existing) = self.handles.get(&pack_id) {
            return Arc::clone(existing);
        }
        while self.handles.len() >= MAX_OPEN_PACK_READERS {
            if let Some(old) = self.order.pop_front() {
                self.handles.remove(&old);
            } else {
                break;
            }
        }
        self.handles.insert(pack_id, Arc::clone(&file));
        self.order.push_back(pack_id);
        file
    }

    fn evict(&mut self, pack_id: u64) -> Option<Arc<ParallelFile>> {
        self.order.retain(|&id| id != pack_id);
        self.handles.remove(&pack_id)
    }
}

const MAX_SCRATCH_RETAIN: usize = 2 * 1024 * 1024;

thread_local! {
    /// Per-thread reusable buffer for `.pack` record reads, eliminating per-chunk heap allocation
    /// and zero-fill (`vec![0u8; total_len]`) on every uncached chunk read across dispatcher threads.
    static PACK_READ_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn with_pack_scratch<T>(len: usize, f: impl FnOnce(&mut [u8]) -> Result<T>) -> Result<T> {
    if len > MAX_SCRATCH_RETAIN {
        let mut owned = vec![0u8; len];
        return f(&mut owned);
    }
    PACK_READ_SCRATCH.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < len {
            buf.resize(len, 0);
        }
        f(&mut buf[..len])
    })
}

fn validate_record_header(record: &[u8], hash: &Hash32, loc: ChunkLoc) -> Result<Codec> {
    let magic = u32::from_le_bytes(record[0..4].try_into().unwrap());
    if magic != RECORD_MAGIC {
        return Err(Error::Corrupt(format!(
            "bad chunk record magic in pack {} at offset {}",
            loc.pack_id, loc.offset
        )));
    }
    let codec = Codec::from_u8(record[4])?;
    let raw_len = u32::from_le_bytes(record[8..12].try_into().unwrap());
    let stored_len = u32::from_le_bytes(record[12..16].try_into().unwrap());
    if codec != loc.codec
        || raw_len != loc.raw_len
        || stored_len != loc.stored_len
        || &record[16..48] != hash
    {
        return Err(Error::Corrupt(format!(
            "chunk header mismatch in pack {} at offset {}",
            loc.pack_id, loc.offset
        )));
    }
    Ok(codec)
}

/// Thread-safe pack store supporting genuinely parallel `FILE_FLAG_OVERLAPPED` chunk reads,
/// single-flight decompression, zero-copy `Arc<[u8]>` cache insertion, and serialized appends.
pub struct PackStore {
    packs_dir: PathBuf,
    writer: Mutex<PackWriter>,
    readers: RwLock<ReaderPool>,
    cache: Vec<Mutex<CacheShard>>,
    cache_limit: AtomicUsize,
    // A collision only loses a sequential hint. Data is always keyed by content.
    read_ends: Mutex<[(u64, u64, bool); CACHE_SHARDS]>,
    #[cfg(pack_mmap)]
    mapped: Option<mapped::Pool>,
    verify_reads: bool,
}

impl PackStore {
    pub fn open(
        packs_dir: PathBuf,
        pack_target_bytes: u64,
        next_pack_id: u64,
        cache_bytes: usize,
    ) -> Self {
        let per_shard = cache_bytes / CACHE_SHARDS;
        let mut cache = Vec::with_capacity(CACHE_SHARDS);
        for _ in 0..CACHE_SHARDS {
            cache.push(Mutex::new(CacheShard::new(per_shard)));
        }
        Self {
            packs_dir: packs_dir.clone(),
            writer: Mutex::new(PackWriter::new(packs_dir, pack_target_bytes, next_pack_id)),
            readers: RwLock::new(ReaderPool::new()),
            cache,
            cache_limit: AtomicUsize::new(per_shard * CACHE_SHARDS),
            read_ends: Mutex::new([(0, 0, false); CACHE_SHARDS]),
            #[cfg(pack_mmap)]
            mapped: None,
            verify_reads: true,
        }
    }

    #[cfg(pack_mmap)]
    pub(crate) fn with_sealed_reads(mut self, db: &rusqlite::Connection) -> Self {
        if !self.verify_reads {
            let target = self.writer.get_mut().unwrap().pack_target_bytes;
            self.mapped = mapped::Pool::load(db, target).ok();
        }
        self
    }

    pub(crate) fn plan_mode(
        &self,
        id: u64,
        size: u64,
        offset: u64,
        len: usize,
        _spans: &crate::resident::ChunkSpans,
    ) -> ReadMode {
        let mode = self.read_mode(id, size, offset, len);
        // Require long all-RAW streams. Short assets did not benefit, and
        // alternating mapped faults with compressed reads regressed mixed I/O.
        #[cfg(pack_mmap)]
        if len >= 128 * 1024 && size >= 32 << 20 && !self.verify_reads {
            if let Some(pool) = &self.mapped {
                if self.cache_limit.load(Ordering::Relaxed) != 0
                    && _spans.iter().all(|s| s.1.codec == Codec::None)
                    && pool.adjacent(id, offset, len)
                {
                    return ReadMode::Stream {
                        scan: mode == ReadMode::Scan,
                    };
                }
            }
        }
        mode
    }

    pub(crate) fn read_mode(&self, id: u64, size: u64, offset: u64, len: usize) -> ReadMode {
        let small = len <= PAGE_BYTES && !self.verify_reads;
        let limit = self.cache_limit.load(Ordering::Relaxed);
        let oversized = size > limit as u64;
        if limit == 0 {
            return if small { ReadMode::Small } else { ReadMode::Normal };
        }
        if size < crate::chunker::MIN_CHUNK_BYTES as u64 || (!small && !oversized) {
            return ReadMode::Normal;
        }
        let mut ends = self
            .read_ends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = &mut ends[id as usize % CACHE_SHARDS];
        let adjacent = slot.0 == id && slot.1 == offset && offset != 0;
        // Two adjacent small reads may be a coincidence. On the third, reuse
        // whole blocks to avoid a separate header and range I/O per page.
        let streaming = adjacent && (!small || slot.2);
        *slot = (id, offset.saturating_add(len as u64), adjacent);
        if streaming && oversized {
            ReadMode::Scan
        } else if small && !streaming {
            ReadMode::Small
        } else {
            ReadMode::Normal
        }
    }

    // Only the single mount control thread changes budgets. Readers take one
    // shard at a time and use the atomic total only as a read-mode hint.
    pub(crate) fn adjust_cache(&self, limit: Option<usize>) {
        for shard in &self.cache {
            let mut s = shard.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(bytes) = limit {
                s.limit = bytes / CACHE_SHARDS;
            }
            let budget = s.limit;
            if limit.is_none() || budget == 0 {
                // Keep flight slots alive for waiters. An old leader may publish
                // its result but must not refill the cache after a clear.
                s.generation = s.generation.wrapping_add(1);
                s.evictions += s.map.len() as u64 + u64::from(s.scan.is_some());
                s.bytes = 0;
                let retired = (std::mem::take(&mut s.map), std::mem::take(&mut s.order), s.scan.take());
                drop(s);
                drop(retired);
            } else {
                s.evict_to(budget, false);
            }
        }
        if let Some(bytes) = limit {
            self.cache_limit.store(bytes / CACHE_SHARDS * CACHE_SHARDS, Ordering::Relaxed);
        }
        #[cfg(pack_mmap)]
        if limit.unwrap_or(0) < CACHE_SHARDS {
            if let Some(pool) = &self.mapped {
                pool.clear();
            }
        }
    }

    pub(crate) fn trim_idle_readers(&self) {
        #[cfg(pack_mmap)]
        if let Some(pool) = &self.mapped {
            pool.clear();
        }
        let mut readers = self.readers.write().unwrap();
        let ReaderPool { handles, order } = &mut *readers;
        let mut retired = Vec::new();
        order.retain(|id| {
            if handles.get(id).is_some_and(|file| Arc::strong_count(file) == 1) {
                retired.push(handles.remove(id).unwrap());
                false
            } else {
                true
            }
        });
        drop(readers);
        drop(retired);
    }

    // Counters use the existing shard locks. Never hold two shards at once.
    pub(crate) fn cache_stats(&self) -> CacheStats {
        let mut stats = CacheStats {
            pack_readers: Some(self.reader_count()),
            ..Default::default()
        };
        for shard in &self.cache {
            let s = shard.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            stats.bytes += s.bytes;
            stats.limit += s.limit;
            stats.hits += s.hits;
            stats.misses += s.misses;
            stats.evictions += s.evictions;
        }
        stats
    }

    /// Configures whether uncached `read_chunk()` calls verify BLAKE3-256 checksums (Q5).
    #[must_use]
    pub fn with_verify_reads(mut self, verify_reads: bool) -> Self {
        self.verify_reads = verify_reads;
        self
    }

    pub(crate) fn reader_count(&self) -> usize {
        let handles = self.readers.read().unwrap().handles.len();
        #[cfg(pack_mmap)]
        if let Some(pool) = &self.mapped {
            return handles + pool.count();
        }
        handles
    }

    fn open_reader(&self, pack_id: u64) -> Result<Arc<ParallelFile>> {
        if let Some(f) = self.readers.read().unwrap().get_cached(pack_id) {
            return Ok(f);
        }
        // Open overlapped pack handle OUTSIDE the pool write lock so concurrent threads never
        // serialize on `CreateFileW` or on synchronous Windows `FILE_OBJECT` I/O locks!
        let opened = Arc::new(ParallelFile::open_read(&pack_path(&self.packs_dir, pack_id))?);
        Ok(self.readers.write().unwrap().insert_opened(pack_id, opened))
    }

    pub fn packs_dir(&self) -> &Path {
        &self.packs_dir
    }

    pub fn writer(&self) -> std::sync::MutexGuard<'_, PackWriter> {
        self.writer.lock().unwrap()
    }

    /// Reads a slice `[slice_start..slice_start + dst.len()]` of `hash` directly into `dst`.
    ///
    /// When the RAM chunk cache is disabled (`--cache 0`, e.g. relying on Windows NTOS Cache
    /// Manager under `--fast-read`), bypasses the cache shard mutex, single-flight slot, and
    /// `Arc<[u8]>` allocation completely — copying directly out of the thread-local read buffer.
    pub fn read_chunk_into(
        &self,
        hash: &Hash32,
        loc: ChunkLoc,
        slice_start: usize,
        dst: &mut [u8],
    ) -> Result<()> {
        let mode = if dst.len() <= PAGE_BYTES {
            ReadMode::Small
        } else {
            ReadMode::Normal
        };
        self.read_slice(hash, loc, slice_start, dst, mode)
    }

    pub(crate) fn read_slice(
        &self,
        hash: &Hash32,
        loc: ChunkLoc,
        slice_start: usize,
        dst: &mut [u8],
        mode: ReadMode,
    ) -> Result<()> {
        if dst.is_empty() {
            return Ok(());
        }
        io::REQUESTED_BYTES.add(dst.len());
        let slice_end = slice_start
            .checked_add(dst.len())
            .ok_or_else(|| Error::Corrupt("chunk slice range overflow".into()))?;
        if slice_end > loc.raw_len as usize {
            return Err(Error::Corrupt("chunk slice exceeds raw length".into()));
        }
        #[cfg(pack_mmap)]
        if matches!(mode, ReadMode::Stream { .. }) && !self.verify_reads && loc.codec == Codec::None
        {
            if let Some(pool) = &self.mapped {
                if pool.read(&self.packs_dir, hash, loc, slice_start, dst)? {
                    io::MAPPED_BYTES.add(dst.len());
                    return Ok(());
                }
            }
        }
        let scan = match mode {
            #[cfg(pack_mmap)]
            ReadMode::Stream { scan } => scan,
            _ => mode == ReadMode::Scan,
        };
        let partial = mode == ReadMode::Small
            && !self.verify_reads
            && loc.codec == Codec::None
            && loc.raw_len as usize >= crate::chunker::MIN_CHUNK_BYTES;
        if self.cache_limit.load(Ordering::Relaxed) == 0 {
            if partial {
                return self.read_raw_range(hash, loc, slice_start, dst);
            }
            return self.read_chunk_into_uncached(hash, loc, slice_start, dst, self.verify_reads);
        }
        // Consult the full cache before bypassing admission or reading a page.
        let bypass = scan && loc.codec == Codec::None && dst.len() == loc.raw_len as usize;
        let raw = if bypass || partial {
            let hit = {
                let mut shard = self.cache[hash[0] as usize % CACHE_SHARDS]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if partial {
                    shard.lookup(CacheKey::Whole(*hash))
                } else {
                    shard.get(CacheKey::Whole(*hash))
                }
            };
            match hit {
                Some(data) => data,
                None if partial => {
                    let mut at = slice_start;
                    while at < slice_end {
                        let base = at / PAGE_BYTES * PAGE_BYTES;
                        let page = self.read_cached(CacheKey::Page(*hash, base as u32), loc, false)?;
                        let end = slice_end.min(base + page.len());
                        if end <= at {
                            return Err(Error::Corrupt("short cached page".into()));
                        }
                        io::COPY.measure(|| {
                            dst[at - slice_start..end - slice_start]
                                .copy_from_slice(&page[at - base..end - base])
                        });
                        at = end;
                    }
                    return Ok(());
                }
                None => {
                    return self.read_chunk_into_uncached(
                        hash, loc, slice_start, dst, self.verify_reads,
                    )
                }
            }
        } else {
            self.read_cached(CacheKey::Whole(*hash), loc, scan)?
        };
        let slice = raw.get(slice_start..slice_end).ok_or_else(|| {
            Error::Corrupt(format!(
                "chunk slice [{slice_start}..{slice_end}] out of bounds for raw_len={} (pack {}, offset {})",
                raw.len(),
                loc.pack_id,
                loc.offset
            ))
        })?;
        io::COPY.measure(|| dst.copy_from_slice(slice));
        Ok(())
    }

    /// Reads raw uncompressed bytes of `hash` at `loc`, using the sharded CLOCK-LRU cache,
    /// `FILE_FLAG_OVERLAPPED` parallel kernel I/O, single-flight decompression coalescing, and
    /// single-allocation decompression directly into `Arc<[u8]>`.
    pub fn read_chunk(&self, hash: &Hash32, loc: ChunkLoc) -> Result<Arc<[u8]>> {
        if self.cache_limit.load(Ordering::Relaxed) == 0 {
            return self.read_chunk_uncached(hash, loc, self.verify_reads);
        }
        self.read_cached(CacheKey::Whole(*hash), loc, false)
    }

    fn read_cached(&self, key: CacheKey, loc: ChunkLoc, scan: bool) -> Result<Arc<[u8]>> {
        let (CacheKey::Whole(hash) | CacheKey::Page(hash, _)) = &key;
        let shard_idx = (hash[0] as usize) & (CACHE_SHARDS - 1);
        let (leader_slot, generation) = {
            let wait = io::CACHE_WAIT.start();
            let mut shard = self.cache[shard_idx]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(wait);
            if let Some(hit) = shard.get(key) {
                return Ok(hit);
            }
            if let Some(existing) = shard.in_flight.get(&key) {
                let wait_slot = Arc::clone(existing);
                drop(shard);
                let _wait = io::CACHE_WAIT.start();
                let (lock, cvar) = &*wait_slot;
                let mut res = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while res.is_none() {
                    res = cvar
                        .wait(res)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                return match res.as_ref().unwrap() {
                    Ok(arc) => Ok(Arc::clone(arc)),
                    Err(msg) => Err(Error::Other(msg.clone())),
                };
            }
            let slot: SingleFlightSlot = Arc::new((Mutex::new(None), Condvar::new()));
            shard.in_flight.insert(key, Arc::clone(&slot));
            (slot, shard.generation)
        };

        // RAII guard (N6): guarantees `in_flight` removal and waiter wakeup even if the leader
        // panics mid-read/decompress so waiting threads can never hang indefinitely.
        struct InFlightGuard<'a> {
            shard: &'a Mutex<CacheShard>,
            key: CacheKey,
            slot: SingleFlightSlot,
            completed: bool,
            generation: u64,
        }
        impl InFlightGuard<'_> {
            fn complete(mut self, outcome: &Result<Arc<[u8]>>, scan: bool) {
                self.completed = true;
                let pub_outcome: SingleFlightOutcome = match outcome {
                    Ok(arc) => Ok(Arc::clone(arc)),
                    Err(err) => Err(err.to_string()),
                };
                {
                    let mut shard = self
                        .shard
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Ok(arc) = outcome {
                        if shard.generation == self.generation {
                            shard.insert(self.key, Arc::clone(arc), scan);
                        }
                    }
                    shard.in_flight.remove(&self.key);
                }
                let (lock, cvar) = &*self.slot;
                *lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pub_outcome);
                cvar.notify_all();
            }
        }
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                if !self.completed {
                    {
                        let mut shard = self
                            .shard
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        shard.in_flight.remove(&self.key);
                    }
                    let (lock, cvar) = &*self.slot;
                    *lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(Err("single-flight chunk reader panicked".to_owned()));
                    cvar.notify_all();
                }
            }
        }

        let guard = InFlightGuard {
            shard: &self.cache[shard_idx],
            key,
            slot: leader_slot,
            generation,
            completed: false,
        };

        let outcome = match key {
            CacheKey::Whole(_) => self.read_chunk_uncached(hash, loc, self.verify_reads),
            CacheKey::Page(_, base) => {
                let base = base as usize;
                let len = PAGE_BYTES.min(loc.raw_len as usize - base);
                let mut page: Arc<[u8]> = std::iter::repeat_n(0, len).collect();
                self.read_raw_range(hash, loc, base, Arc::get_mut(&mut page).unwrap())
                    .map(|()| page)
            }
        };
        guard.complete(&outcome, scan);
        outcome
    }

    // Only for raw data with full verification disabled. Check the original
    // record header and extent even when the requested slice ends before EOF.
    fn read_raw_range(
        &self,
        hash: &Hash32,
        loc: ChunkLoc,
        start: usize,
        dst: &mut [u8],
    ) -> Result<()> {
        debug_assert!(!self.verify_reads && loc.codec == Codec::None);
        let file = self.open_reader(loc.pack_id)?;
        let mut header = [0; RECORD_HEADER_BYTES];
        let _timer = io::PACK_READ.start();
        file.read_exact_at(loc.offset, &mut header)?;
        io::PACK_BYTES.add(header.len());
        if validate_record_header(&header, hash, loc)? != Codec::None
            || loc.raw_len != loc.stored_len
        {
            return Err(Error::Corrupt("invalid raw chunk header".into()));
        }
        let payload = loc
            .offset
            .checked_add(RECORD_HEADER_BYTES as u64)
            .ok_or_else(|| Error::Corrupt("pack offset overflow".into()))?;
        if file.len()?.saturating_sub(payload) < u64::from(loc.stored_len) {
            return Err(Error::Corrupt("truncated raw chunk".into()));
        }
        file.read_exact_at(payload + start as u64, dst)?;
        io::PACK_BYTES.add(dst.len());
        Ok(())
    }

    pub(crate) fn verify_pack_header(&self, pack_id: u64) -> Result<()> {
        let mut header = [0; PACK_HEADER_BYTES as usize];
        self.open_reader(pack_id)?.read_exact_at(0, &mut header)?;
        if &header[..8] != PACK_MAGIC || header[8..] != pack_id.to_le_bytes() {
            return Err(Error::Corrupt(format!("invalid header for pack {pack_id}")));
        }
        Ok(())
    }

    /// Reads and verifies one chunk directly from its `.pack` file (header + decompress + BLAKE3-256),
    /// bypassing the RAM chunk cache. Used by interrupted-import recovery (Q3) and `fsck --verify-packs` (Q5).
    pub fn verify_chunk(&self, hash: &Hash32, loc: ChunkLoc) -> Result<()> {
        let _ = self.read_chunk_uncached(hash, loc, true)?;
        Ok(())
    }

    fn read_chunk_uncached(
        &self,
        hash: &Hash32,
        loc: ChunkLoc,
        verify_checksum: bool,
    ) -> Result<Arc<[u8]>> {
        let file = self.open_reader(loc.pack_id)?;
        let total_len = RECORD_HEADER_BYTES + loc.stored_len as usize;
        with_pack_scratch(total_len, |record| {
            io::PACK_READ.measure(|| file.read_exact_at(loc.offset, record))?;
            io::PACK_BYTES.add(total_len);
            let codec = validate_record_header(record, hash, loc)?;
            let raw = io::DECODE.measure(|| {
                decompress_chunk_arc(codec, &record[RECORD_HEADER_BYTES..], loc.raw_len as usize)
            })?;
            io::DECODED_BYTES.add(loc.raw_len as usize);
            // R2-8 / Q5: Verify BLAKE3-256 content digest on uncached pack reads when enabled.
            if verify_checksum && io::VERIFY.measure(|| crate::chunker::blake3_hash(&raw)) != *hash {
                return Err(Error::Corrupt(format!(
                    "chunk payload checksum mismatch in pack {} at offset {}",
                    loc.pack_id, loc.offset
                )));
            }
            Ok(raw)
        })
    }

    fn read_chunk_into_uncached(
        &self,
        hash: &Hash32,
        loc: ChunkLoc,
        slice_start: usize,
        dst: &mut [u8],
        verify_checksum: bool,
    ) -> Result<()> {
        let file = self.open_reader(loc.pack_id)?;
        let total_len = RECORD_HEADER_BYTES + loc.stored_len as usize;
        with_pack_scratch(total_len, |record| {
            io::PACK_READ.measure(|| file.read_exact_at(loc.offset, record))?;
            io::PACK_BYTES.add(total_len);
            let codec = validate_record_header(record, hash, loc)?;
            let stored = &record[RECORD_HEADER_BYTES..];
            let slice_end = slice_start
                .checked_add(dst.len())
                .ok_or_else(|| Error::Corrupt("chunk slice range overflow".into()))?;
            if codec == Codec::None {
                if stored.len() != loc.raw_len as usize {
                    return Err(Error::Corrupt(format!(
                        "raw chunk length mismatch in pack {} at offset {}",
                        loc.pack_id, loc.offset
                    )));
                }
                if verify_checksum && io::VERIFY.measure(|| crate::chunker::blake3_hash(stored)) != *hash {
                    return Err(Error::Corrupt(format!(
                        "chunk payload checksum mismatch in pack {} at offset {}",
                        loc.pack_id, loc.offset
                    )));
                }
                let slice = stored.get(slice_start..slice_end).ok_or_else(|| {
                    Error::Corrupt(format!(
                        "raw chunk slice [{slice_start}..{slice_end}] out of bounds for len={} (pack {}, offset {})",
                        stored.len(),
                        loc.pack_id,
                        loc.offset
                    ))
                })?;
                io::COPY.measure(|| dst.copy_from_slice(slice));
                return Ok(());
            }
            if slice_start == 0 && dst.len() == loc.raw_len as usize {
                io::DECODE.measure(|| decompress_chunk_into(codec, stored, dst))?;
                io::DECODED_BYTES.add(loc.raw_len as usize);
                if verify_checksum && io::VERIFY.measure(|| crate::chunker::blake3_hash(dst)) != *hash {
                    return Err(Error::Corrupt(format!(
                        "chunk payload checksum mismatch in pack {} at offset {}",
                        loc.pack_id, loc.offset
                    )));
                }
                return Ok(());
            }
            let raw = io::DECODE.measure(|| decompress_chunk_arc(codec, stored, loc.raw_len as usize))?;
            io::DECODED_BYTES.add(loc.raw_len as usize);
            if verify_checksum && io::VERIFY.measure(|| crate::chunker::blake3_hash(&raw)) != *hash {
                return Err(Error::Corrupt(format!(
                    "chunk payload checksum mismatch in pack {} at offset {}",
                    loc.pack_id, loc.offset
                )));
            }
            let slice = raw.get(slice_start..slice_end).ok_or_else(|| {
                Error::Corrupt(format!(
                    "decoded chunk slice [{slice_start}..{slice_end}] out of bounds for len={} (pack {}, offset {})",
                    raw.len(),
                    loc.pack_id,
                    loc.offset
                ))
            })?;
            io::COPY.measure(|| dst.copy_from_slice(slice));
            Ok(())
        })
    }

    /// Reads raw on-disk stored bytes (still compressed) for pack GC compaction without re-compressing,
    /// verifying decompression + BLAKE3-256 digest first so GC never silently copies corrupt data (Q5).
    pub fn read_stored_payload(&self, hash: &Hash32, loc: ChunkLoc) -> Result<Vec<u8>> {
        let file = self.open_reader(loc.pack_id)?;
        let total_len = RECORD_HEADER_BYTES + loc.stored_len as usize;
        let mut record = vec![0u8; total_len];
        file.read_exact_at(loc.offset, &mut record)?;
        let codec = validate_record_header(&record, hash, loc)?;
        let stored = &record[RECORD_HEADER_BYTES..];
        let raw = decompress_chunk_arc(codec, stored, loc.raw_len as usize)?;
        if crate::chunker::blake3_hash(&raw) != *hash {
            return Err(Error::Corrupt(format!(
                "chunk payload checksum mismatch during GC in pack {} at offset {}",
                loc.pack_id, loc.offset
            )));
        }
        Ok(stored.to_vec())
    }

    /// Evicts any cached open reader handle and deletes pack `pack_id` from disk.
    pub fn delete_pack_file(&self, pack_id: u64) -> Result<()> {
        match self.unlink_pack(pack_id) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result.map_err(Error::Io),
        }
    }

    pub(crate) fn unlink_pack(&self, pack_id: u64) -> std::io::Result<()> {
        #[cfg(pack_mmap)]
        if let Some(pool) = &self.mapped {
            pool.evict(pack_id);
        }
        let removed = self.readers.write().unwrap().evict(pack_id);
        drop(removed);
        fs::remove_file(pack_path(&self.packs_dir, pack_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn n6_single_flight_waiters_never_hang_when_leader_fails() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dedupfs_n6_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(PackStore::open(dir.clone(), 16 * 1024 * 1024, 1, 1024 * 1024));
        let hash = [0x5Au8; 32];
        let bad_loc = ChunkLoc {
            pack_id: 9999, // missing pack file triggers error on leader
            offset: 16,
            raw_len: 128,
            stored_len: 128,
            codec: Codec::None,
        };

        let barrier = Arc::new(std::sync::Barrier::new(8));
        std::thread::scope(|s| {
            for _ in 0..8 {
                let st = Arc::clone(&store);
                let bar = Arc::clone(&barrier);
                s.spawn(move || {
                    bar.wait();
                    let err = st.read_chunk(&hash, bad_loc);
                    assert!(err.is_err(), "missing pack must return Err to leader & all waiters");
                });
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r2_8_read_chunk_detects_corrupted_payload_bytes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dedupfs_r2_8_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = PackStore::open(dir.clone(), 16 * 1024 * 1024, 1, 1024 * 1024);

        let payload = b"integrity-verified-pack-chunk-payload-0123456789ABCDEF".repeat(32);
        let hash = crate::chunker::blake3_hash(&payload);
        let loc = {
            let mut pw = store.writer();
            let loc = pw
                .append(&hash, Codec::None, payload.len() as u32, &payload)
                .unwrap();
            pw.flush().unwrap();
            loc
        };

        // Flip 1 byte in the stored payload inside pack 1 (leaving record header intact!).
        let pack_file = pack_path(&dir, loc.pack_id);
        let mut bytes = std::fs::read(&pack_file).unwrap();
        let flip_idx = loc.offset as usize + RECORD_HEADER_BYTES + 17;
        bytes[flip_idx] ^= 0xFF;
        std::fs::write(&pack_file, &bytes).unwrap();

        let err = store.read_chunk(&hash, loc).unwrap_err();
        assert!(
            matches!(err, Error::Corrupt(ref msg) if msg.contains("checksum mismatch")),
            "expected Corrupt checksum mismatch, got {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resizing_and_clearing_preserve_flights_and_outstanding_buffers() {
        let store = PackStore::open(PathBuf::new(), 0, 1, CACHE_SHARDS * 8);
        let key = CacheKey::Whole([0; 32]);
        let data: Arc<[u8]> = Arc::from([7; 4]);
        let flight = Arc::new((Mutex::new(None), Condvar::new()));
        {
            let mut shard = store.cache[0].lock().unwrap();
            shard.insert(key, Arc::clone(&data), false);
            shard.insert(CacheKey::Whole([1; 32]), Arc::from([0; 4]), true);
            shard.in_flight.insert(CacheKey::Page([0; 32], 0), Arc::clone(&flight));
        }
        store.adjust_cache(Some(CACHE_SHARDS * 4));
        assert_eq!(store.cache_stats().bytes, 4);
        assert!(store.cache[0].lock().unwrap().scan.is_none());
        store.adjust_cache(None);
        let stats = store.cache_stats();
        assert_eq!((stats.bytes, stats.limit), (0, CACHE_SHARDS * 4));
        assert_eq!(data.as_ref(), &[7; 4]);
        let mut shard = store.cache[0].lock().unwrap();
        assert_eq!(shard.generation, 1);
        assert!(Arc::ptr_eq(shard.in_flight.values().next().unwrap(), &flight));
        assert!(shard.get(key).is_none());
        drop(shard);
        store.adjust_cache(Some(0));
        store.cache[0].lock().unwrap().insert(key, Arc::clone(&data), false);
        assert_eq!(store.cache_stats().bytes, 0);
        store.adjust_cache(Some(CACHE_SHARDS * 8));
        store.cache[0].lock().unwrap().insert(key, data, false);
        assert_eq!(store.cache_stats().bytes, 4);
    }

    #[test]
    fn trim_skips_busy_reader_and_releases_it_when_idle() {
        let dir = std::env::temp_dir().join(format!("trim-{}-{}", std::process::id(), crate::meta::now_ns()));
        fs::create_dir(&dir).unwrap();
        let store = PackStore::open(dir.clone(), 1024, 1, 0);
        fs::write(pack_path(&dir, 1), [1; 16]).unwrap();
        let reader = store.open_reader(1).unwrap();
        store.trim_idle_readers();
        assert_eq!(store.reader_count(), 1);
        drop(reader);
        store.trim_idle_readers();
        assert_eq!(store.reader_count(), 0);
        assert!(store.readers.read().unwrap().order.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_requires_contiguous_reads_beyond_capacity() {
        use ReadMode::*;
        let n = 64 * 1024;
        let store = PackStore::open(PathBuf::new(), 0, 1, n).with_verify_reads(false);
        let large = 16 * n as u64;
        assert_eq!(store.read_mode(1, large, 0, n), Normal);
        assert_eq!(store.read_mode(2, large, n as u64, n), Normal);
        assert_eq!(store.read_mode(1, large, n as u64, n), Scan);
        assert_eq!(store.read_mode(1, large, 4 * n as u64, n), Normal);
        for size in [n as u64, large] {
            assert_eq!(store.read_mode(1, size, 0, 4096), Small);
            assert_eq!(store.read_mode(1, size, 4096, 4096), Small);
            let mode = if size == large { Scan } else { Normal };
            assert_eq!(store.read_mode(1, size, 8192, 4096), mode);
            assert_eq!(store.read_mode(1, size, 49152, 4096), Small);
        }
    }

    #[test]
    fn scan_slot_respects_budget_and_yields_to_demand() {
        let mut shard = CacheShard::new(8);
        shard.insert(CacheKey::Whole([0; 32]), Arc::from([0; 4]), false);
        for i in 1..100 {
            shard.insert(CacheKey::Whole([i; 32]), Arc::from([i; 4]), true);
            assert_eq!(shard.bytes, 8);
            assert_eq!(shard.get(CacheKey::Whole([i; 32])).unwrap().as_ref(), &[i; 4]);
        }
        assert!(shard.get(CacheKey::Whole([0; 32])).is_some());
        shard.insert(CacheKey::Whole([100; 32]), Arc::from([0; 4]), false);
        assert!(shard.scan.is_none());
        assert_eq!(shard.bytes, 8);
        assert_eq!(shard.map.len(), 2);
    }

    #[test]
    fn scan_reuses_spare_capacity_without_displacing_demand() {
        let mut shard = CacheShard::new(crate::chunker::MAX_CHUNK_BYTES + 8);
        shard.insert(CacheKey::Whole([0; 32]), Arc::from([0; 4]), false);
        for i in 1..10 {
            shard.insert(CacheKey::Whole([i; 32]), Arc::from([i; 4]), true);
        }
        assert!(shard.get(CacheKey::Whole([0; 32])).is_some());
        assert!(shard.get(CacheKey::Whole([1; 32])).is_some());
        assert!(shard.get(CacheKey::Whole([9; 32])).is_some());
        assert_eq!(shard.bytes, 12);
    }

    #[test]
    fn raw_page_crossings_and_full_reads_share_the_cache_safely() {
        let dir = std::env::temp_dir().join(format!("p8-pages-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let data: Vec<_> = (0..5 * PAGE_BYTES + 19).map(|i| (i % 251) as u8).collect();
        let hash = crate::chunker::blake3_hash(&data);
        let open = |cache, verify| {
            PackStore::open(dir.clone(), DEFAULT_PACK_TARGET_BYTES, 1, cache)
                .with_verify_reads(verify)
        };
        let store = open(DEFAULT_CACHE_BYTES, false);
        let loc = {
            let mut writer = store.writer();
            let loc = writer.append(&hash, Codec::None, data.len() as u32, &data).unwrap();
            writer.flush().unwrap();
            loc
        };
        std::thread::scope(|scope| {
            for start in [0, PAGE_BYTES - 1, 2 * PAGE_BYTES, data.len() - 4096, 0] {
                let (store, data) = (&store, &data);
                scope.spawn(move || {
                    let mut buf = [0; 4096];
                    store.read_chunk_into(&hash, loc, start, &mut buf).unwrap();
                    assert_eq!(buf, data[start..start + buf.len()]);
                });
            }
        });
        assert_eq!(store.cache_stats().bytes, 4 * PAGE_BYTES + 19);
        assert_eq!(&*store.read_chunk(&hash, loc).unwrap(), data.as_slice());
        let mut buf = [0; 32];
        let before = store.cache_stats();
        store.read_chunk_into(&hash, loc, 3 * PAGE_BYTES, &mut buf).unwrap();
        assert_eq!(store.cache_stats().bytes, before.bytes);
        assert!(store.read_chunk_into(&hash, loc, data.len(), &mut buf).is_err());
        drop(store);

        // With verification enabled a bad byte outside the requested page must fail.
        let path = pack_path(&dir, loc.pack_id);
        let mut record = fs::read(&path).unwrap();
        let last = loc.offset as usize + RECORD_HEADER_BYTES + data.len() - 1;
        record[last] ^= 1;
        fs::write(&path, &record).unwrap();
        for limit in [0, DEFAULT_CACHE_BYTES] {
            let checked = open(limit, true);
            assert!(checked.read_chunk_into(&hash, loc, 0, &mut buf).is_err());
            assert_eq!(checked.cache_stats().bytes, 0);
        }
        // Even without verification, reject a short record or a bad header.
        fs::write(&path, &record[..last]).unwrap();
        for limit in [0, DEFAULT_CACHE_BYTES] {
            assert!(open(limit, false).read_chunk_into(&hash, loc, 0, &mut buf).is_err());
        }
        record[loc.offset as usize] ^= 1;
        fs::write(&path, record).unwrap();
        assert!(open(0, false).read_chunk_into(&hash, loc, 0, &mut buf).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cache_shard_counts_probes_and_evictions() {
        let mut shard = CacheShard::new(2);
        assert!(shard.get(CacheKey::Whole([0; 32])).is_none());
        shard.insert(CacheKey::Whole([0; 32]), Arc::from([1u8, 2]), false);
        assert!(shard.get(CacheKey::Whole([0; 32])).is_some());
        shard.insert(CacheKey::Whole([1; 32]), Arc::from([3u8, 4]), false);
        assert_eq!((shard.hits, shard.misses, shard.evictions, shard.bytes), (1, 1, 1, 2));
    }

    #[test]
    fn read_chunk_into_uncached_none_and_compressed_slices() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dedupfs_uncached_into_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // `cache_bytes = 0` exercises the direct uncached `read_chunk_into_uncached` fast path.
        let store = PackStore::open(dir.clone(), 16 * 1024 * 1024, 1, 0);

        let raw_payload: Vec<u8> = (0..40_000usize).map(|i| ((i * 31) % 251) as u8).collect();
        let raw_hash = crate::chunker::blake3_hash(&raw_payload);
        let zstd_payload = b"compressible-pack-payload-0123456789-".repeat(1024);
        let zstd_hash = crate::chunker::blake3_hash(&zstd_payload);
        let (zstd_codec, zstd_stored) =
            crate::chunker::compress_chunk(Codec::Zstd1, &zstd_payload).unwrap();

        let (loc_raw, loc_zstd) = {
            let mut pw = store.writer();
            let l1 = pw
                .append(&raw_hash, Codec::None, raw_payload.len() as u32, &raw_payload)
                .unwrap();
            let l2 = pw
                .append(
                    &zstd_hash,
                    zstd_codec,
                    zstd_payload.len() as u32,
                    &zstd_stored,
                )
                .unwrap();
            pw.flush().unwrap();
            (l1, l2)
        };

        // Full and sliced reads for Codec::None
        let mut full_raw = vec![0u8; raw_payload.len()];
        store
            .read_chunk_into(&raw_hash, loc_raw, 0, &mut full_raw)
            .unwrap();
        assert_eq!(full_raw, raw_payload);

        let mut slice_raw = vec![0u8; 4096];
        store
            .read_chunk_into(&raw_hash, loc_raw, 1234, &mut slice_raw)
            .unwrap();
        assert_eq!(slice_raw, raw_payload[1234..1234 + 4096]);

        // Full and sliced reads for Codec::Zstd1
        let mut full_zstd = vec![0u8; zstd_payload.len()];
        store
            .read_chunk_into(&zstd_hash, loc_zstd, 0, &mut full_zstd)
            .unwrap();
        assert_eq!(full_zstd, zstd_payload);

        let mut slice_zstd = vec![0u8; 2048];
        store
            .read_chunk_into(&zstd_hash, loc_zstd, 512, &mut slice_zstd)
            .unwrap();
        assert_eq!(slice_zstd, zstd_payload[512..512 + 2048]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
