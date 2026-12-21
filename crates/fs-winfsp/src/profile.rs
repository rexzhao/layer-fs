//! Optional process-wide timings for WinFsp callbacks. No paths or per-request logging.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable before starting dispatch. Counters are cumulative for the process.
pub fn enable() {
    ENABLED.store(true, Relaxed);
}

/// Optional timer with fixed memory usage and logarithmic nanosecond buckets.
#[derive(Default)]
pub struct Counter {
    buckets: [AtomicU64; 32],
    calls: AtomicU64,
    nanos: AtomicU64,
    max_ns: AtomicU64,
}

impl Counter {
    /// A zeroed counter for static instrumentation.
    pub const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; 32],
            calls: AtomicU64::new(0),
            nanos: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
        }
    }

    #[inline]
    /// No clock sample when profiling is disabled.
    pub fn start(&self) -> Option<Timer<'_>> {
        ENABLED.load(Relaxed).then(|| Timer(self, Instant::now()))
    }

    /// Measure one expression, including failed calls.
    #[inline]
    pub fn measure<T>(&self, f: impl FnOnce() -> T) -> T {
        let _timer = self.start();
        f()
    }

    fn record(&self, ns: u64) {
        let bucket = ns.max(1).ilog2().min(31) as usize;
        self.buckets[bucket].fetch_add(1, Relaxed);
        self.calls.fetch_add(1, Relaxed);
        self.nanos.fetch_add(ns, Relaxed);
        self.max_ns.fetch_max(ns, Relaxed);
    }

    /// Count, total, maximum, and approximate P50/P95/P99 upper bounds in ns.
    /// Take deltas of counts and totals only. Quantiles cover the entire process.
    pub fn summary(&self) -> [u64; 6] {
        let [calls, sum, max] = self.values();
        let buckets = self.buckets.each_ref().map(|n| n.load(Relaxed));
        let percentile = |pct: u64| {
            let rank = (calls * pct).div_ceil(100);
            let mut seen = 0;
            for (i, count) in buckets.iter().enumerate().take(31) {
                seen += count;
                if seen >= rank {
                    return max.min((2_u64 << i) - 1);
                }
            }
            max
        };
        [
            calls,
            sum,
            max,
            percentile(50),
            percentile(95),
            percentile(99),
        ]
    }

    fn values(&self) -> [u64; 3] {
        [
            self.calls.load(Relaxed),
            self.nanos.load(Relaxed),
            self.max_ns.load(Relaxed),
        ]
    }
}

/// Records elapsed time on drop.
pub struct Timer<'a>(&'a Counter, Instant);

impl Drop for Timer<'_> {
    fn drop(&mut self) {
        let ns = self.1.elapsed().as_nanos() as u64;
        self.0.record(ns);
    }
}

/// A cumulative quantity, independent of the latency histograms.
#[derive(Default)]
pub struct Total(AtomicU64);

impl Total {
    /// Empty total for static instrumentation.
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Ignored unless profiling is enabled.
    #[inline]
    pub fn add(&self, n: usize) {
        if ENABLED.load(Relaxed) {
            self.0.fetch_add(n as u64, Relaxed);
        }
    }

    /// Current total.
    pub fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
}

macro_rules! callbacks {
    ($($key:ident),+ $(,)?) => {
        $(pub(crate) static $key: Counter = Counter::new();)+

        /// Preserve the original three-field wire format for callback consumers.
        pub fn snapshot() -> Option<std::collections::BTreeMap<String, [u64; 3]>> {
            ENABLED.load(Relaxed).then(|| {
                [$( (stringify!($key).to_ascii_lowercase(), $key.values()) ),+].into()
            })
        }

        /// Callback and nested stage times. Nested times must not be added to parent times.
        pub fn timings() -> std::collections::BTreeMap<String, [u64; 6]> {
            let mut result: std::collections::BTreeMap<_, _> =
                [$( (stringify!($key).to_ascii_lowercase(), $key.summary()) ),+].into();
            result.extend(stages());
            result
        }
    }
}
callbacks!(
    OPEN,
    CREATE,
    CLOSE,
    CLEANUP,
    READ,
    READ_DIRECTORY,
    GET_DIR_INFO_BY_NAME,
    FILE_INFO,
    RENAME,
    SECURITY_BY_NAME,
    FLUSH,
    SET_BASIC_INFO,
    SET_FILE_SIZE,
    WRITE,
    OVERWRITE,
);
#[test]
fn aggregate_multiple_calls() {
    let c = Counter::new();
    drop(Timer(&c, Instant::now()));
    drop(Timer(&c, Instant::now()));
    let [count, sum, max] = c.values();
    assert_eq!(count, 2);
    assert!(sum >= max);
}
pub(crate) static PATH_DECODE: Counter = Counter::new();
pub(crate) static PATH_FOLD: Counter = Counter::new();
pub(crate) static NORMALIZED_NAME: Counter = Counter::new();
pub(crate) static HANDLE_REGISTER: Counter = Counter::new();
pub(crate) static HANDLE_LOCK_WAIT: Counter = Counter::new();
pub(crate) static CLEANUP_BACKEND: Counter = Counter::new();
pub(crate) static CLOSE_BACKEND: Counter = Counter::new();
fn stages() -> std::collections::BTreeMap<String, [u64; 6]> {
    [
        ("path_decode".to_owned(), PATH_DECODE.summary()),
        ("path_fold".to_owned(), PATH_FOLD.summary()),
        ("normalized_name".to_owned(), NORMALIZED_NAME.summary()),
        ("handle_register".to_owned(), HANDLE_REGISTER.summary()),
        ("handle_lock_wait".to_owned(), HANDLE_LOCK_WAIT.summary()),
        ("cleanup_backend".to_owned(), CLEANUP_BACKEND.summary()),
        ("close_backend".to_owned(), CLOSE_BACKEND.summary()),
    ]
    .into()
}
pub(crate) static DIR_REQUEST_BYTES: Total = Total::new();
pub(crate) static DIR_SINGLE: Total = Total::new();
pub(crate) static DIR_SNAPSHOT: Total = Total::new();
pub(crate) static DIR_RESUME: Total = Total::new();
pub(crate) static DIR_RECORDS: Total = Total::new();
pub(crate) static DIR_RESTART: Total = Total::new();
pub(crate) static DIR_REJECTED: Total = Total::new();

/// Directory traffic and page outcomes since profiling started.
pub fn counts() -> std::collections::BTreeMap<String, u64> {
    [
        ("dir_request_bytes".to_owned(), DIR_REQUEST_BYTES.get()),
        ("dir_single".to_owned(), DIR_SINGLE.get()),
        ("dir_snapshot".to_owned(), DIR_SNAPSHOT.get()),
        ("dir_resume".to_owned(), DIR_RESUME.get()),
        ("dir_records".to_owned(), DIR_RECORDS.get()),
        ("dir_restart".to_owned(), DIR_RESTART.get()),
        ("dir_rejected".to_owned(), DIR_REJECTED.get()),
    ]
    .into()
}

#[test]
fn bounded_histogram() {
    let c = Counter::new();
    assert_eq!(c.summary(), [0; 6]);
    for i in 1..=100 {
        c.record(i);
    }
    assert_eq!(c.summary(), [100, 5050, 100, 63, 100, 100]);
    c.record(1 << 40);
    assert_eq!(c.summary()[2], 1 << 40);
}
