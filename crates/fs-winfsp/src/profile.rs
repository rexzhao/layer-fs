//! Optional process-wide timings for WinFsp callbacks. No paths or per-request logging.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable before starting dispatch. Counters are cumulative for the process.
pub fn enable() {
    ENABLED.store(true, Relaxed);
}

pub(crate) struct Counter {
    calls: AtomicU64,
    nanos: AtomicU64,
    max_ns: AtomicU64,
}

impl Counter {
    const fn new() -> Self {
        Self {
            calls: AtomicU64::new(0),
            nanos: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
        }
    }

    #[inline]
    pub(crate) fn start(&self) -> Option<Timer<'_>> {
        ENABLED.load(Relaxed).then(|| Timer(self, Instant::now()))
    }

    fn values(&self) -> [u64; 3] {
        [
            self.calls.load(Relaxed),
            self.nanos.load(Relaxed),
            self.max_ns.load(Relaxed),
        ]
    }
}

pub(crate) struct Timer<'a>(&'a Counter, Instant);

impl Drop for Timer<'_> {
    fn drop(&mut self) {
        let ns = self.1.elapsed().as_nanos() as u64;
        self.0.calls.fetch_add(1, Relaxed);
        self.0.nanos.fetch_add(ns, Relaxed);
        self.0.max_ns.fetch_max(ns, Relaxed);
    }
}

pub(crate) static OPEN: Counter = Counter::new();
pub(crate) static CREATE: Counter = Counter::new();
pub(crate) static CLOSE: Counter = Counter::new();
pub(crate) static CLEANUP: Counter = Counter::new();
pub(crate) static READ: Counter = Counter::new();
pub(crate) static READ_DIRECTORY: Counter = Counter::new();
pub(crate) static GET_DIR_INFO_BY_NAME: Counter = Counter::new();
pub(crate) static FILE_INFO: Counter = Counter::new();
pub(crate) static RENAME: Counter = Counter::new();
pub(crate) static SECURITY_BY_NAME: Counter = Counter::new();
pub(crate) static FLUSH: Counter = Counter::new();
pub(crate) static SET_BASIC_INFO: Counter = Counter::new();

/// Each entry contains completed calls, cumulative nanoseconds and longest call in nanoseconds.
/// Concurrent updates can straddle samples.
pub fn snapshot() -> Option<std::collections::BTreeMap<String, [u64; 3]>> {
    ENABLED.load(Relaxed).then(|| {
        [
            ("open".to_owned(), OPEN.values()),
            ("create".to_owned(), CREATE.values()),
            ("close".to_owned(), CLOSE.values()),
            ("cleanup".to_owned(), CLEANUP.values()),
            ("read".to_owned(), READ.values()),
            ("read_directory".to_owned(), READ_DIRECTORY.values()),
            (
                "get_dir_info_by_name".to_owned(),
                GET_DIR_INFO_BY_NAME.values(),
            ),
            ("file_info".to_owned(), FILE_INFO.values()),
            ("rename".to_owned(), RENAME.values()),
            ("security_by_name".to_owned(), SECURITY_BY_NAME.values()),
            ("flush".to_owned(), FLUSH.values()),
            ("set_basic_info".to_owned(), SET_BASIC_INFO.values()),
        ]
        .into()
    })
}

#[test]
fn aggregate_multiple_calls() {
    let c = Counter::new();
    drop(Timer(&c, Instant::now()));
    drop(Timer(&c, Instant::now()));
    let [count, sum, max] = c.values();
    assert_eq!(count, 2);
    assert!(sum >= max);
}
