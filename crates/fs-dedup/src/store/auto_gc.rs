//! Online collection never moves data. Even a corrupt chunk row pins its pack.
use super::DedupStore;
use crate::pack::PACK_HEADER_BYTES;
use crate::{Error, Result};
use rusqlite::Connection;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

const MAX_BYTES: u64 = 512 << 20;

// Keep the high-water mark: next_pack_id is derived from MAX(pack_id).
const ELIGIBLE: &str = "sealed=1 AND live_bytes=0 AND dead_bytes>0
    AND size_bytes=dead_bytes+?1 AND size_bytes<=?2
    AND pack_id>0 AND pack_id<(SELECT MAX(pack_id) FROM packs)
    AND NOT EXISTS(SELECT 1 FROM chunks c WHERE c.pack_id=packs.pack_id)";

pub(super) fn estimate(conn: &Connection) -> rusqlite::Result<(u64, u64)> {
    conn.query_row(
        &format!("SELECT COUNT(*), COALESCE(SUM(size_bytes),0) FROM packs WHERE {ELIGIBLE}"),
        [PACK_HEADER_BYTES as i64, MAX_BYTES as i64],
        |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
    )
}

// Estimates only: no chunk traversal, payload reads, or changes to online GC eligibility.
pub(super) fn fragmentation(conn: &Connection) -> rusqlite::Result<crate::meta::Fragmentation> {
    let mut result = crate::meta::Fragmentation::default();
    let mut stmt = conn.prepare(
        "SELECT size_bytes,live_bytes,dead_bytes FROM packs
         WHERE sealed=1 AND pack_id>0 AND live_bytes>0 AND dead_bytes>0
         AND size_bytes=live_bytes+dead_bytes+?1",
    )?;
    let mut rows = stmt.query([PACK_HEADER_BYTES as i64])?;
    while let Some(row) = rows.next()? {
        let size = row.get::<_, i64>(0)? as u64;
        let live = row.get::<_, i64>(1)? as u64;
        let dead = row.get::<_, i64>(2)? as u64;
        let pct = u128::from(dead) * 100 / u128::from(size);
        let index = [30, 50, 75, 90].partition_point(|&min| pct >= min);
        let add = |group: &mut crate::meta::PackGroup| {
            group.packs += 1;
            group.live_bytes += live;
            group.dead_bytes += dead;
        };
        add(&mut result.buckets[index]);
        if pct >= 90 && live <= 16 << 20 {
            add(&mut result.candidates);
            if dead > result.best.dead_bytes {
                result.best = crate::meta::PackGroup::default();
                add(&mut result.best);
            }
        }
    }
    Ok(result)
}

#[test]
fn fragmentation_boundaries_and_budget() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE packs(pack_id INTEGER PRIMARY KEY, size_bytes,live_bytes,dead_bytes,sealed);
        INSERT INTO packs VALUES(NULL,1000,0,984,1),(NULL,1000,84,900,0),
        (NULL,1000,83,900,1),(NULL,1000,984,0,1);").unwrap();
    for dead in [299, 300, 500, 750, 899, 900, 910] {
        db.execute("INSERT INTO packs VALUES(NULL,1000,984-?1,?1,1)", [dead]).unwrap();
    }
    for live in [16 << 20, (16 << 20) + 1] {
        db.execute("INSERT INTO packs VALUES(NULL,200000000,?1,199999984-?1,1)", [live]).unwrap();
    }
    let stats = fragmentation(&db).unwrap();
    assert_eq!(stats.buckets.map(|b| b.packs), [1,1,1,2,4]);
    assert_eq!(stats.candidates.packs, 3);
    assert_eq!(stats.best.live_bytes, 16 << 20);
    assert_eq!(stats.candidates.dead_bytes, stats.best.dead_bytes + 1810);
}

// Readers join before resolving locations, including cache hits. Only the single
// collector rotates slots, and only after the preceding slot has drained.
#[derive(Default)]
pub(crate) struct Readers {
    current: AtomicUsize,
    counts: [AtomicUsize; 2],
}

pub(crate) struct ReadPin<'a>(&'a AtomicUsize);

impl Drop for ReadPin<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

impl Readers {
    pub(crate) fn pin(&self) -> ReadPin<'_> {
        loop {
            let slot = self.current.load(SeqCst);
            let count = &self.counts[slot];
            count.fetch_add(1, SeqCst);
            let pin = ReadPin(count);
            if self.current.load(SeqCst) == slot {
                return pin;
            }
        }
    }

    fn drained(&self) -> bool {
        self.counts[1 - self.current.load(SeqCst)].load(SeqCst) == 0
    }

    fn rotate(&self) {
        self.current.fetch_xor(1, SeqCst);
    }
}

#[test]
fn earlier_read_plans_delay_collection_but_new_reads_do_not() {
    let readers = Readers::default();
    let old = readers.pin();
    readers.rotate();
    let new = readers.pin();
    assert!(!readers.drained());
    drop(old);
    assert!(readers.drained());
    readers.rotate();
    assert!(!readers.drained());
    drop(new);
    assert!(readers.drained());
}

#[derive(Clone, Default, Debug, serde::Serialize, serde::Deserialize)]
pub struct AutoGcStats {
    pub last_check: Option<i64>,
    pub pending_packs: u64,
    pub pending_bytes: u64,
    pub deleted_packs: u64,
    pub reclaimed_bytes: u64,
    pub deferred: bool,
}

#[derive(Default)]
pub(crate) struct Collector {
    previous: Vec<(i64, i64)>,
    pub stats: AutoGcStats,
}

impl Collector {
    pub(crate) fn tick(&mut self, store: &DedupStore, stop: &AtomicBool) -> Result<()> {
        self.stats.deferred = true;
        let Some(readers) = &store.gc_readers else {
            return Ok(());
        };
        if stop.load(SeqCst) || !readers.drained() {
            return Ok(());
        }
        let Some(_packs) = store.try_acquire_pack_lock_only() else {
            return Ok(());
        };
        // A separate short-lived connection avoids changing the foreground
        // writer's durability or busy handler. Only unreferenced pack rows
        // can be modified here. No resident inode/chunk index entries move.
        let mut db = Connection::open_with_flags(
            store.meta_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        crate::meta::require_full_sync(&db)?;
        db.execute_batch("PRAGMA wal_autocheckpoint=0;")?;
        let ready = |conn: &Connection| -> rusqlite::Result<bool> {
            conn.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM pending_chunk_releases)
                AND NOT EXISTS(SELECT 1 FROM import_state WHERE in_progress!=0)",
                [],
                |r| r.get(0),
            )
        };
        if !ready(&db)? {
            return Ok(());
        }
        let current = {
            let mut query = db.prepare(&format!(
                "SELECT pack_id,size_bytes FROM packs WHERE {ELIGIBLE} ORDER BY pack_id"
            ))?;
            let rows = query.query_map([PACK_HEADER_BYTES as i64, MAX_BYTES as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        self.stats.last_check = Some(crate::meta::now_ns() / 1_000_000_000);
        self.stats.pending_packs = current.len() as u64;
        self.stats.pending_bytes = current.iter().map(|(_, n)| *n as u64).sum();
        let previous = std::mem::replace(&mut self.previous, current);
        // The next round must drain every read that could have resolved a
        // location before this snapshot. Later reads cannot find those rows.
        readers.rotate();
        let mut batch = Vec::new();
        let mut bytes = 0;
        for &(id, size) in &self.previous {
            if previous.binary_search(&(id, size)).is_err() {
                continue;
            }
            if batch.len() == 4 || bytes + size > MAX_BYTES as i64 {
                break;
            }
            if stop.load(SeqCst) {
                return Ok(());
            }
            let path = crate::pack::pack_path(store.packs.packs_dir(), id as u64);
            let metadata = std::fs::symlink_metadata(&path)?;
            let mut header = [0; PACK_HEADER_BYTES as usize];
            if !metadata.is_file()
                || metadata.len() != size as u64
                || std::fs::File::open(&path)?.read_exact(&mut header).is_err()
                || &header[..8] != crate::pack::PACK_MAGIC
                || header[8..] != id.to_le_bytes()
            {
                return Err(Error::Corrupt(format!("invalid empty pack {id}, run fsck")));
            }
            batch.push((id, size));
            bytes += size;
        }
        if !batch.is_empty() {
            // Serialize just the commit with the mount's writer. Never hold
            // the metadata mutex during file checks or physical removal.
            {
                let Ok(_writer) = store.meta.try_lock() else {
                    return Ok(());
                };
                let tx = crate::meta::begin_write_tx(&mut db)?;
                if !ready(&tx)? {
                    return Ok(());
                }
                for &(id, size) in &batch {
                    if tx.execute(
                        &format!(
                            "DELETE FROM packs WHERE pack_id=?3 AND size_bytes=?4 AND {ELIGIBLE}"
                        ),
                        [PACK_HEADER_BYTES as i64, MAX_BYTES as i64, id, size],
                    )? != 1
                    {
                        return Ok(());
                    }
                }
                if stop.load(SeqCst) {
                    return Ok(());
                }
                tx.commit()?;
            }
            // A crash or unlink failure leaves an untracked file for offline
            // GC. Never sweep orphans online, and count only successful unlinks.
            self.stats.pending_packs -= batch.len() as u64;
            self.stats.pending_bytes -= bytes as u64;
            let mut failure = None;
            for (id, size) in batch {
                match store.packs.unlink_pack(id as u64) {
                    Ok(()) => {
                        self.stats.deleted_packs += 1;
                        self.stats.reclaimed_bytes += size as u64;
                    }
                    Err(e) => {
                        failure = Some(Error::Other(format!("pack {id}: {e}, run offline GC")))
                    }
                }
            }
            if let Some(err) = failure {
                return Err(err);
            }
        }
        self.stats.deferred = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn with_packs(count: u64, test: impl FnOnce(&DedupStore, &mut Collector, &AtomicBool)) {
        let root = std::env::temp_dir().join(format!(
            "p9-{}-{}",
            std::process::id(),
            crate::meta::now_ns()
        ));
        std::fs::create_dir(&root).unwrap();
        drop(DedupStore::init(&root, Default::default()).unwrap());
        {
            let store = DedupStore::open_for_mount(&root, 0, true, true).unwrap();
            for id in 1..=count {
                let mut data = crate::pack::PACK_MAGIC.to_vec();
                data.extend_from_slice(&id.to_le_bytes());
                data.resize(116, 0);
                std::fs::write(crate::pack::pack_path(store.packs.packs_dir(), id), data).unwrap();
                store
                    .lock_meta()
                    .execute("INSERT INTO packs VALUES(?1,116,0,100,1)", [id as i64])
                    .unwrap();
            }
            test(&store, &mut Collector::default(), &AtomicBool::new(false));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn two_observations_drain_old_plans_and_bound_each_batch() {
        with_packs(7, |store, gc, stop| {
            let readers = store.gc_readers.as_ref().unwrap();
            let held = readers.pin();
            gc.tick(store, stop).unwrap();
            assert_eq!(gc.stats.pending_packs, 6);
            assert_eq!(gc.stats.deleted_packs, 0);
            gc.tick(store, stop).unwrap();
            assert!(gc.stats.deferred);
            drop(held);
            let guard = store.try_acquire_pack_lock_only().unwrap();
            gc.tick(store, stop).unwrap();
            assert!(gc.stats.deferred);
            drop(guard);
            let writer = store.lock_meta();
            gc.tick(store, stop).unwrap();
            assert!(gc.stats.deferred);
            drop(writer);
            assert_eq!(gc.stats.deleted_packs, 0);
            let new_plan = readers.pin();
            gc.tick(store, stop).unwrap();
            assert_eq!(gc.stats.deleted_packs, 4);
            assert_eq!(gc.stats.reclaimed_bytes, 464);
            drop(new_plan);
            stop.store(true, SeqCst);
            gc.tick(store, stop).unwrap();
            assert_eq!(gc.stats.deleted_packs, 4);
            stop.store(false, SeqCst);
            gc.tick(store, stop).unwrap();
            assert_eq!(gc.stats.deleted_packs, 6);
            assert_eq!(store.stats().unwrap().pack_count, 1);
            assert!(crate::pack::pack_path(store.packs.packs_dir(), 7).exists());
        });
    }

    #[cfg(pack_mmap)]
    #[test]
    fn collector_releases_an_existing_mapping_before_unlink() {
        use crate::chunker::{blake3_hash, Codec};
        use crate::pack::{pack_path, ReadMode};

        let root = std::env::temp_dir().join(format!("mapped-gc-{}", crate::meta::now_ns()));
        let payload = [53; 4096];
        let hash = blake3_hash(&payload);
        let loc = {
            let store = DedupStore::init(&root, crate::meta::StoreConfig {
                codec: Codec::None,
                ..Default::default()
            }).unwrap();
            let mut writer = store.packs.writer();
            let loc = writer.append(&hash, Codec::None, 4096, &payload).unwrap();
            writer.seal_active().unwrap();
            // Fully released data and a newer high-water pack.
            store.lock_meta().execute_batch(
                "INSERT INTO packs VALUES(1,4160,0,4144,1);
                 INSERT INTO packs VALUES(2,16,0,0,1);"
            ).unwrap();
            loc
        };
        {
            let store = DedupStore::open_for_mount(&root, 16 << 20, true, true).unwrap();
            let path = pack_path(store.packs.packs_dir(), loc.pack_id);
            let mut gc = Collector::default();
            let stop = AtomicBool::new(false);
            let held = store.gc_readers.as_ref().unwrap().pin();
            let mut out = [0; 4096];
            store.packs.read_slice(&hash, loc, 0, &mut out, ReadMode::Stream { scan: false }).unwrap();
            assert_eq!(out, payload);
            assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
            gc.tick(&store, &stop).unwrap();
            gc.tick(&store, &stop).unwrap();
            assert!(gc.stats.deferred && path.exists());
            drop(held);
            gc.tick(&store, &stop).unwrap();
            assert_eq!(gc.stats.deleted_packs, 1);
            assert!(!path.exists());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn byte_budget_stops_before_opening_the_next_pack() {
        with_packs(4, |store, gc, stop| {
            // Only the first file fits. The second has deliberately mismatched
            // disk length so attempting to validate it this round would fail.
            store
                .lock_meta()
                .execute(
                    "UPDATE packs SET size_bytes=?1+pack_id-2, dead_bytes=?1+pack_id-2-?2
                 WHERE pack_id IN (2,3)",
                    [MAX_BYTES as i64, PACK_HEADER_BYTES as i64],
                )
                .unwrap();
            gc.tick(store, stop).unwrap();
            assert_eq!(gc.stats.pending_packs, 2);
            gc.tick(store, stop).unwrap();
            assert_eq!(gc.stats.deleted_packs, 1);
            assert_eq!(gc.stats.pending_bytes, MAX_BYTES);
            assert_eq!(gc.stats.reclaimed_bytes, 116);
        });
    }

    #[cfg(windows)]
    #[test]
    fn changed_accounting_and_wrong_file_are_never_collected() {
        with_packs(3, |store, gc, stop| {
            gc.tick(store, stop).unwrap();
            store
                .lock_meta()
                .execute("UPDATE packs SET sealed=0 WHERE pack_id=1", [])
                .unwrap();
            let path = crate::pack::pack_path(store.packs.packs_dir(), 2);
            std::fs::write(&path, [0u8; 116]).unwrap();
            assert!(gc.tick(store, stop).is_err());
            assert!(path.exists());
            assert_eq!(store.stats().unwrap().pack_count, 3);
            assert_eq!(gc.stats.deleted_packs, 0);
        });
    }

    #[cfg(windows)]
    #[test]
    fn interrupted_unlink_is_recoverable_by_offline_gc() {
        use std::os::windows::fs::OpenOptionsExt;
        with_packs(2, |store, gc, stop| {
            let path = crate::pack::pack_path(store.packs.packs_dir(), 1);
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&path)
                .unwrap();
            gc.tick(store, stop).unwrap();
            assert!(gc.tick(store, stop).is_err());
            assert_eq!(gc.stats.reclaimed_bytes, 0);
            assert_eq!(store.stats().unwrap().pack_count, 1);
            drop(held);
            gc.tick(store, stop).unwrap();
            assert!(path.exists());
            store.gc(30).unwrap();
            assert!(!path.exists());
        });
    }

    #[test]
    fn only_sealed_fully_accounted_unreferenced_packs_below_max() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE packs(pack_id INTEGER PRIMARY KEY, size_bytes, live_bytes, dead_bytes, sealed);
             CREATE TABLE chunks(pack_id, corrupt);
             INSERT INTO packs VALUES
              (1,116,0,100,1),(2,116,0,100,0),(3,116,1,99,1),(4,116,0,99,1),
              (5,116,0,100,1),(6,116,0,100,1),(7,116,0,100,1);
             INSERT INTO chunks VALUES(5,1),(6,0);",
        ).unwrap();
        assert_eq!(estimate(&db).unwrap(), (1, 116));
    }
}
