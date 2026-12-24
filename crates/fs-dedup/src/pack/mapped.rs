//! Bounded read-only mappings for sealed v2 packs on Windows/MSVC.
use super::{
    pack_path, validate_record_header, ChunkLoc, Codec, Error, File, Hash32, OpenOptions, Path,
    Result, PACK_MAGIC, RECORD_HEADER_BYTES,
};
use std::collections::HashMap;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::sync::RwLock;

extern "C" {
    fn dedupfs_view_open(file: std::os::windows::io::RawHandle, len: usize) -> *const u8;
    fn dedupfs_view_copy(base: *const u8, offset: usize, out: *mut u8, size: usize) -> i32;
    fn dedupfs_view_close(base: *const u8);
}

struct View {
    base: *const u8,
    len: usize,
    _file: File,
    id: u64,
}

// SAFETY: read-only mapping, open file denies writes/deletes. Readers hold
// the slot lock until copy returns. No slice escapes across unmap.
unsafe impl Send for View {}
unsafe impl Sync for View {}

impl Drop for View {
    fn drop(&mut self) {
        unsafe { dedupfs_view_close(self.base) }
    }
}

fn corrupt() -> Error {
    Error::Corrupt("invalid mapped pack or mapped IO failure".into())
}

impl View {
    fn open(root: &Path, id: u64, len: usize) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(pack_path(root, id))?;
        if len < 16 || file.metadata()?.len() != len as u64 {
            return Err(corrupt());
        }
        let base = unsafe { dedupfs_view_open(file.as_raw_handle(), len) };
        if base.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let view = Self {
            base,
            len,
            _file: file,
            id,
        };
        let mut header = [0; 16];
        view.copy(0, &mut header)?;
        if &header[..8] != PACK_MAGIC || header[8..] != id.to_le_bytes() {
            return Err(corrupt());
        }
        Ok(view)
    }

    fn copy(&self, offset: usize, dst: &mut [u8]) -> Result<()> {
        if offset > self.len || dst.len() > self.len - offset {
            return Err(corrupt());
        }
        // SAFETY: range checked, destination uniquely borrowed, source alive.
        if unsafe { dedupfs_view_copy(self.base, offset, dst.as_mut_ptr(), dst.len()) } == 0 {
            return Err(corrupt());
        }
        Ok(())
    }

    fn read(&self, hash: &Hash32, loc: ChunkLoc, start: usize, dst: &mut [u8]) -> Result<()> {
        let mut h = [0; RECORD_HEADER_BYTES];
        let at = usize::try_from(loc.offset).map_err(|_| corrupt())?;
        self.copy(at, &mut h)?;
        let payload = at + h.len();
        if validate_record_header(&h, hash, loc)? != Codec::None
            || loc.stored_len != loc.raw_len
            || (loc.stored_len as usize) > self.len - payload
            || start > loc.raw_len as usize
            || dst.len() > loc.raw_len as usize - start
        {
            return Err(corrupt());
        }
        self.copy(payload + start, dst)
    }
}

// Direct-mapped slots bound both handles and address space, even during
// replacement. Only the slot for this pack is locked while it faults pages.
const BUDGET: usize = 512 << 20;
const SMALL_SLOTS: usize = 8;
#[derive(Default)]
struct Slot {
    eligible: HashMap<u64, usize>,
    view: Option<View>,
}

pub(super) struct Pool {
    slots: Vec<RwLock<Slot>>,
    ends: std::sync::Mutex<[(u64, u64); super::CACHE_SHARDS]>,
}

impl Pool {
    pub(super) fn load(db: &rusqlite::Connection, target: u64) -> rusqlite::Result<Self> {
        // A mounted resident store has the exclusive writer lease. Never admit
        // new packs from this session, even if the writer rolls them later.
        // Five 32 MiB packs would otherwise evict each other on each pass.
        // Split the same address budget into more slots for small-pack stores.
        let count = if target <= (BUDGET / SMALL_SLOTS) as u64 {
            SMALL_SLOTS
        } else {
            4
        };
        let mut pool = Self {
            slots: (0..count).map(|_| RwLock::default()).collect(),
            ends: Default::default(),
        };
        let mut stmt = db.prepare(
            "SELECT pack_id,size_bytes FROM packs
             WHERE sealed=1 AND pack_id>0 AND size_bytes BETWEEN 16 AND ?1",
        )?;
        let mut rows = stmt.query([(BUDGET / count) as i64])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)? as u64;
            pool.slots[id as usize % count]
                .get_mut()
                .unwrap()
                .eligible
                .insert(id, row.get::<_, i64>(1)? as usize);
        }
        Ok(pool)
    }

    pub(super) fn adjacent(&self, id: u64, offset: u64, len: usize) -> bool {
        let mut ends = self.ends.lock().unwrap();
        let slot = &mut ends[id as usize % super::CACHE_SHARDS];
        let adjacent = offset != 0 && *slot == (id, offset);
        *slot = (id, offset.saturating_add(len as u64));
        adjacent
    }

    pub(super) fn count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.read().unwrap().view.is_some())
            .count()
    }

    pub(super) fn evict(&self, id: u64) {
        let mut slot = self.slots[id as usize % self.slots.len()].write().unwrap();
        slot.eligible.remove(&id);
        if slot.view.as_ref().is_some_and(|v| v.id == id) {
            slot.view = None;
        }
    }

    pub(super) fn clear(&self) {
        for slot in &self.slots {
            slot.write().unwrap().view = None;
        }
    }

    pub(super) fn read(
        &self,
        root: &Path,
        hash: &Hash32,
        loc: ChunkLoc,
        start: usize,
        dst: &mut [u8],
    ) -> Result<bool> {
        let id = loc.pack_id;
        let lock = &self.slots[id as usize % self.slots.len()];
        {
            let slot = lock.read().unwrap();
            if let Some(v) = slot.view.as_ref().filter(|v| v.id == id) {
                v.read(hash, loc, start, dst)?;
                return Ok(true);
            }
            if !slot.eligible.contains_key(&id) {
                return Ok(false);
            }
        }
        let mut slot = lock.write().unwrap();
        // Recheck after upgrading: GC may already have retired this ID.
        let Some(&len) = slot.eligible.get(&id) else {
            return Ok(false);
        };
        if slot.view.as_ref().is_none_or(|v| v.id != id) {
            slot.view = None;
            match View::open(root, id, len) {
                Ok(v) => slot.view = Some(v),
                // A sharing violation or lack of address space should only
                // disable this optimization, not make a pack unreadable.
                Err(Error::Io(_)) => {
                    slot.eligible.remove(&id);
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
        }
        slot.view.as_ref().unwrap().read(hash, loc, start, dst)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{PackStore, ReadMode};
    use super::*;
    use crate::chunker::blake3_hash;

    fn fixture(name: &str) -> (PackStore, rusqlite::Connection, Hash32, ChunkLoc) {
        let dir = std::env::temp_dir().join(format!(
            "stream-{name}-{}-{}",
            std::process::id(),
            crate::meta::now_ns()
        ));
        std::fs::create_dir(&dir).unwrap();
        let store = PackStore::open(dir, 1 << 20, 1, 64 << 20).with_verify_reads(false);
        let src = [42; 4096];
        let hash = blake3_hash(&src);
        let mut writer = store.writer();
        let loc = writer.append(&hash, Codec::None, 4096, &src).unwrap();
        writer.seal_active().unwrap();
        drop(writer);
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE packs(pack_id,size_bytes,sealed);
                         INSERT INTO packs VALUES(1,4160,1);",
        )
        .unwrap();
        (store, db, hash, loc)
    }

    #[test]
    fn consecutive_large_requests_only() {
        let (store, db, hash, loc) = fixture("hint");
        let store = store.with_sealed_reads(&db);
        let large = 1 << 20;
        let mut spans = crate::resident::ChunkSpans::new();
        spans.push((hash, loc, 0, 4096));
        for off in [0, 1 << 20] {
            assert_eq!(
                store.plan_mode(1, (32 << 20) - 1, off, large, &spans),
                ReadMode::Normal
            );
        }
        let mode = |off| store.plan_mode(1, 32 << 20, off, large, &spans);
        assert_eq!(mode(0), ReadMode::Normal);
        let mut mixed = spans.clone();
        mixed.push((
            hash,
            ChunkLoc {
                codec: Codec::Zstd1,
                ..loc
            },
            0,
            4096,
        ));
        assert_eq!(
            store.plan_mode(1, 32 << 20, 1 << 20, large, &mixed),
            ReadMode::Normal
        );
        assert_eq!(mode(2 << 20), ReadMode::Normal);
        assert_eq!(mode(0), ReadMode::Normal);
        assert_eq!(mode(1 << 20), ReadMode::Stream { scan: false });
        assert_eq!(mode(5 << 20), ReadMode::Normal);
        assert_eq!(
            store.plan_mode(1, 32 << 20, 6 << 20, 65536, &spans),
            ReadMode::Normal
        );
        assert_eq!(
            store.plan_mode(1, 32 << 20, 65536 + (6 << 20), 65536, &spans),
            ReadMode::Normal
        );
        store.adjust_cache(Some(1 << 20));
        assert_eq!(mode(0), ReadMode::Normal);
        assert_eq!(mode(1 << 20), ReadMode::Stream { scan: true });
        let store = store.with_verify_reads(true);
        assert_eq!(
            store.plan_mode(1, 32 << 20, 2 << 20, large, &spans),
            ReadMode::Scan
        );
        let path = pack_path(&store.packs_dir, 1);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[64] ^= 1;
        std::fs::write(path, bytes).unwrap();
        assert!(store
            .read_slice(
                &hash,
                loc,
                0,
                &mut [0; 4096],
                ReadMode::Stream { scan: true }
            )
            .is_err());
        store.unlink_pack(1).unwrap();
        std::fs::remove_dir(&store.packs_dir).unwrap();
    }

    #[test]
    fn collisions_replace_only_one_view_and_clear_releases_handles() {
        let (store, db, hash, loc) = fixture("slots");
        let dir = &store.packs_dir;
        let mut bytes = std::fs::read(pack_path(dir, 1)).unwrap();
        for id in 2..=SMALL_SLOTS as u64 + 1 {
            bytes[8..16].copy_from_slice(&id.to_le_bytes());
            std::fs::write(pack_path(dir, id), &bytes).unwrap();
            db.execute("INSERT INTO packs VALUES(?1,4160,1)", [id as i64])
                .unwrap();
        }
        let store = store.with_sealed_reads(&db);
        assert_eq!(Pool::load(&db, 128 << 20).unwrap().slots.len(), 4);
        for id in 1..=SMALL_SLOTS as u64 + 1 {
            let mut out = [0; 8];
            store
                .read_slice(
                    &hash,
                    ChunkLoc { pack_id: id, ..loc },
                    16,
                    &mut out,
                    ReadMode::Stream { scan: false },
                )
                .unwrap();
            assert_eq!(out, [42; 8]);
            assert_eq!(store.reader_count(), SMALL_SLOTS.min(id as usize));
        }
        store.adjust_cache(None);
        assert_eq!(store.reader_count(), 0);
        for id in 1..=SMALL_SLOTS as u64 + 1 {
            store.unlink_pack(id).unwrap();
        }
        std::fs::remove_dir(&store.packs_dir).unwrap();
    }

    #[test]
    fn sealed_only_and_sharing_violation_falls_back() {
        let (store, db, hash, loc) = fixture("share");
        db.execute_batch("UPDATE packs SET sealed=0").unwrap();
        let store = store.with_sealed_reads(&db);
        db.execute_batch("UPDATE packs SET sealed=1").unwrap();
        let dir = &store.packs_dir;
        let mut buf = [0; 20];
        assert!(!store
            .mapped
            .as_ref()
            .unwrap()
            .read(dir, &hash, loc, 0, &mut buf)
            .unwrap());
        let writable = OpenOptions::new()
            .write(true)
            .open(pack_path(dir, 1))
            .unwrap();
        let store = store.with_sealed_reads(&db);
        store
            .read_slice(&hash, loc, 0, &mut buf, ReadMode::Stream { scan: false })
            .unwrap();
        assert_eq!(buf, [42; 20]);
        drop(writable);
        assert!(!store
            .mapped
            .as_ref()
            .unwrap()
            .read(&store.packs_dir, &hash, loc, 0, &mut buf)
            .unwrap());
        store.unlink_pack(1).unwrap();
        std::fs::remove_dir(&store.packs_dir).unwrap();
    }

    #[test]
    fn validates_bounds_and_retires_mapping_before_unlink() {
        let (store, db, hash, loc) = fixture("gc");
        let store = store.with_sealed_reads(&db);
        let map = store.mapped.as_ref().unwrap();
        let dir = &store.packs_dir;
        let mut buf = [0; 20];
        assert!(map.read(dir, &hash, loc, 4077, &mut buf).is_err());
        assert!(map
            .read(dir, &blake3_hash(b"wrong"), loc, 0, &mut buf)
            .is_err());
        assert!(map
            .read(
                dir,
                &hash,
                ChunkLoc {
                    offset: u64::MAX,
                    ..loc
                },
                0,
                &mut buf
            )
            .is_err());
        assert!(map.read(dir, &hash, loc, 4076, &mut buf).unwrap());
        assert_eq!(buf, [42; 20]);
        store.trim_idle_readers();
        assert_eq!(store.reader_count(), 0);
        assert!(map.read(dir, &hash, loc, 0, &mut buf).unwrap());
        std::thread::scope(|s| {
            let held = map.slots[1].read().unwrap();
            let gc = s.spawn(|| store.unlink_pack(1));
            held.view
                .as_ref()
                .unwrap()
                .read(&hash, loc, 0, &mut buf)
                .unwrap();
            drop(held);
            gc.join().unwrap().unwrap();
        });
        assert!(!map.read(dir, &hash, loc, 0, &mut buf).unwrap());
        std::fs::remove_dir(dir).unwrap();
    }
}
