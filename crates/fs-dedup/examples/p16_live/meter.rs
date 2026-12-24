//! Operation timers report summed worker time. Nested spans are not additive.
use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    time::Instant,
};
static ENABLED: AtomicBool = AtomicBool::new(false);
pub fn enable(on: bool) {
    ENABLED.store(on, Relaxed);
}
pub struct Counter(AtomicU64, AtomicU64);
impl Counter {
    pub fn add(&self, n: u64) {
        if ENABLED.load(Relaxed) {
            self.0.fetch_add(n, Relaxed);
        }
    }
    #[allow(dead_code)] // Used by disk.rs in the instrumented mirror only.
    pub fn record(&self, start: Instant) {
        if ENABLED.load(Relaxed) {
            self.0.fetch_add(1, Relaxed);
            self.1.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
        }
    }
    pub fn measure<R>(&self, f: impl FnOnce() -> R) -> R {
        if !ENABLED.load(Relaxed) {
            return f();
        }
        let start = Instant::now();
        let result = f();
        self.0.fetch_add(1, Relaxed);
        self.1.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
        result
    }
}
macro_rules! counters {
    ($($name:ident),*)=>{
        $(pub static $name:Counter=Counter(AtomicU64::new(0),AtomicU64::new(0));)*
        pub fn report()->serde_json::Value{
            let mut out=serde_json::Map::new();
            $(let n=$name.0.load(Relaxed);if n>0{
                let ns=$name.1.load(Relaxed);
                out.insert(stringify!($name).to_lowercase(),if ns==0{n.into()}else{serde_json::json!({"calls":n,"ms":ns as f64/1e6})});
            })*
            out.into()
        }
    }
}
counters!(
    READ,
    WRITE,
    FLUSH,
    TREE_READ_WAIT,
    TREE_WRITE_WAIT,
    TREE_HOLD,
    OBJECT_WAIT,
    DETACH,
    BATCH_WAIT,
    FLUSH_WAIT,
    CACHE_WAIT,
    HASH_BLOCK,
    HASH_PAGE,
    DATA_WRITE,
    DATA_SYNC,
    META_WAIT,
    META_UPDATE,
    COMMIT,
    WAL_SYNC,
    DIRTY_PAGES,
    FRAMES,
    SPAWNS,
    MISSES,
    DATA_BYTES,
    INDEX_BYTES
);
// Called only while holding the connection's writer lock.
pub fn frames(db: &rusqlite::Connection) -> u64 {
    use rusqlite::ffi;
    let (mut now, mut peak) = (0, 0);
    // SAFETY: live connection, valid output pointers, read-only counter query.
    unsafe {
        assert_eq!(
            ffi::sqlite3_db_status(
                db.handle(),
                ffi::SQLITE_DBSTATUS_CACHE_WRITE,
                &mut now,
                &mut peak,
                0
            ),
            ffi::SQLITE_OK
        );
    }
    now as u64
}
