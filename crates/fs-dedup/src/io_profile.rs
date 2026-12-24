//! Optional process-wide backend diagnostics. No path names or per-inode storage.
use fs_winfsp::profile::{Counter, Total};

pub(crate) static PARENT_WALK: Counter = Counter::new();
pub(crate) static INODE_LOOKUP: Counter = Counter::new();
pub(crate) static META_LOCK_WAIT: Counter = Counter::new();
pub(crate) static CREATE_LOOKUP: Counter = Counter::new();
pub(crate) static INODE_ALLOC: Counter = Counter::new();
pub(crate) static INSERT_INODE: Counter = Counter::new();
pub(crate) static INSERT_DENTRY: Counter = Counter::new();
pub(crate) static PARENT_TOUCH: Counter = Counter::new();
pub(crate) static CREATE_COMMIT: Counter = Counter::new();
pub(crate) static SLAB_REGISTER: Counter = Counter::new();
pub(crate) static CREATE_CACHE: Counter = Counter::new();
pub(crate) static OVERLAY_WRITE: Counter = Counter::new();
pub(crate) static SLAB_LOOKUP: Counter = Counter::new();
pub(crate) static SLAB_RECORD: Counter = Counter::new();
pub(crate) static SLAB_APPEND: Counter = Counter::new();
pub(crate) static SLAB_SNAPSHOT: Counter = Counter::new();
pub(crate) static SLAB_REMOVE: Counter = Counter::new();
pub(crate) static LOOSE_PATH: Counter = Counter::new();
pub(crate) static LOOSE_CREATE: Counter = Counter::new();
pub(crate) static LOOSE_MKDIR: Counter = Counter::new();
pub(crate) static LOOSE_MIGRATE: Counter = Counter::new();
pub(crate) static LOOSE_WRITE: Counter = Counter::new();
pub(crate) static LOOSE_CACHE: Counter = Counter::new();
pub(crate) static LOOSE_INSERT_WAIT: Counter = Counter::new();
pub(crate) static LOOSE_EVICT_WAIT: Counter = Counter::new();
pub(crate) static LOOSE_CLOCK_EVICT: Counter = Counter::new();
pub(crate) static LOOSE_RELEASE: Counter = Counter::new();
pub(crate) static LOOSE_HANDLE: Counter = Counter::new();
pub(crate) static DIRTY_FLUSH: Counter = Counter::new();
pub(crate) static READ_PLAN: Counter = Counter::new();
pub(crate) static CHUNK_LOOKUP: Counter = Counter::new();
pub(crate) static PACK_READ: Counter = Counter::new();
pub(crate) static DECODE: Counter = Counter::new();
pub(crate) static VERIFY: Counter = Counter::new();
pub(crate) static CACHE_WAIT: Counter = Counter::new();
pub(crate) static COPY: Counter = Counter::new();

pub(crate) fn stages() -> std::collections::BTreeMap<String, [u64; 6]> {
    [
        ("parent_walk".to_owned(), PARENT_WALK.summary()),
        ("inode_lookup".to_owned(), INODE_LOOKUP.summary()),
        ("meta_lock_wait".to_owned(), META_LOCK_WAIT.summary()),
        ("create_lookup".to_owned(), CREATE_LOOKUP.summary()),
        ("inode_alloc".to_owned(), INODE_ALLOC.summary()),
        ("insert_inode".to_owned(), INSERT_INODE.summary()),
        ("insert_dentry".to_owned(), INSERT_DENTRY.summary()),
        ("parent_touch".to_owned(), PARENT_TOUCH.summary()),
        ("create_commit".to_owned(), CREATE_COMMIT.summary()),
        ("slab_register".to_owned(), SLAB_REGISTER.summary()),
        ("create_cache".to_owned(), CREATE_CACHE.summary()),
        ("overlay_write".to_owned(), OVERLAY_WRITE.summary()),
        ("slab_lookup".to_owned(), SLAB_LOOKUP.summary()),
        ("slab_record".to_owned(), SLAB_RECORD.summary()),
        ("slab_append".to_owned(), SLAB_APPEND.summary()),
        ("slab_snapshot".to_owned(), SLAB_SNAPSHOT.summary()),
        ("slab_remove".to_owned(), SLAB_REMOVE.summary()),
        ("loose_path".to_owned(), LOOSE_PATH.summary()),
        ("loose_create".to_owned(), LOOSE_CREATE.summary()),
        ("loose_mkdir".to_owned(), LOOSE_MKDIR.summary()),
        ("loose_migrate".to_owned(), LOOSE_MIGRATE.summary()),
        ("loose_write".to_owned(), LOOSE_WRITE.summary()),
        ("loose_cache".to_owned(), LOOSE_CACHE.summary()),
        ("loose_insert_wait".to_owned(), LOOSE_INSERT_WAIT.summary()),
        ("loose_evict_wait".to_owned(), LOOSE_EVICT_WAIT.summary()),
        ("loose_clock_evict".to_owned(), LOOSE_CLOCK_EVICT.summary()),
        #[cfg(feature = "bench-close")]
        (
            "loose_release_wait".to_owned(),
            crate::overlay::bench_close::WAIT.summary(),
        ),
        ("loose_release".to_owned(), LOOSE_RELEASE.summary()),
        ("loose_handle".to_owned(), LOOSE_HANDLE.summary()),
        ("dirty_flush".to_owned(), DIRTY_FLUSH.summary()),
        ("read_plan".to_owned(), READ_PLAN.summary()),
        ("chunk_lookup".to_owned(), CHUNK_LOOKUP.summary()),
        ("pack_read".to_owned(), PACK_READ.summary()),
        ("decode".to_owned(), DECODE.summary()),
        ("verify".to_owned(), VERIFY.summary()),
        ("cache_wait".to_owned(), CACHE_WAIT.summary()),
        ("copy".to_owned(), COPY.summary()),
    ]
    .into()
}
pub(crate) static REQUESTED_BYTES: Total = Total::new();
pub(crate) static PACK_BYTES: Total = Total::new();
pub(crate) static MAPPED_BYTES: Total = Total::new();
pub(crate) static DECODED_BYTES: Total = Total::new();
pub(crate) static DIR_CACHE_HITS: Total = Total::new();
pub(crate) static DIR_FALLBACK: Total = Total::new();
pub(crate) static DIR_TOO_WIDE: Total = Total::new();
pub(crate) static DIR_NAME_OVERFLOW: Total = Total::new();

pub(crate) fn counts() -> std::collections::BTreeMap<String, u64> {
    [
        #[cfg(feature = "bench-close")]
        (
            "loose_release_peak".to_owned(),
            crate::overlay::bench_close::PEAK.load(std::sync::atomic::Ordering::Relaxed) as u64,
        ),
        ("requested_bytes".to_owned(), REQUESTED_BYTES.get()),
        ("pack_bytes".to_owned(), PACK_BYTES.get()),
        ("mapped_bytes".to_owned(), MAPPED_BYTES.get()),
        ("decoded_bytes".to_owned(), DECODED_BYTES.get()),
        ("dir_cache_hits".to_owned(), DIR_CACHE_HITS.get()),
        ("dir_fallback".to_owned(), DIR_FALLBACK.get()),
        ("dir_too_wide".to_owned(), DIR_TOO_WIDE.get()),
        ("dir_name_overflow".to_owned(), DIR_NAME_OVERFLOW.get()),
    ]
    .into()
}
