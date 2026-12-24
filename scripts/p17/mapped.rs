//! Imported only in the disposable P17 build.
use super::{
    pack_path, validate_record_header, ChunkLoc, Codec, Error, File, Hash32, OpenOptions, Path,
    Result, PACK_MAGIC, RECORD_HEADER_BYTES,
};
use std::collections::HashMap;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::sync::{
    atomic::{AtomicU64, Ordering::Relaxed},
    RwLock,
};

extern "C" {
    fn p17_open(file: std::os::windows::io::RawHandle, len: usize) -> *const u8;
    fn p17_copy(base: *const u8, offset: usize, out: *mut u8, size: usize) -> i32;
    fn p17_close(base: *const u8);
}

struct View {
    base: *const u8,
    len: usize,
    _file: File,
}

// SAFETY: read-only mapping, open file denies writes/deletes. Readers hold
// the table read lock until copy returns. No slice escapes across unmap.
unsafe impl Send for View {}
unsafe impl Sync for View {}

impl Drop for View {
    fn drop(&mut self) {
        unsafe { p17_close(self.base) }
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
        let base = unsafe { p17_open(file.as_raw_handle(), len) };
        if base.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let view = Self {
            base,
            len,
            _file: file,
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
        if unsafe { p17_copy(self.base, offset, dst.as_mut_ptr(), dst.len()) } == 0 {
            return Err(corrupt());
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Mapped {
    views: RwLock<HashMap<u64, View>>,
    reads: AtomicU64,
    bytes: AtomicU64,
}

impl Mapped {
    pub(crate) fn attach(&self, root: &Path, db: &rusqlite::Connection) -> Result<()> {
        let mut views = self.views.write().unwrap();
        let mut stmt = db.prepare("SELECT pack_id, size_bytes FROM packs WHERE sealed=1")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)? as u64;
            let len = row.get::<_, i64>(1)? as usize;
            views.insert(id, View::open(root, id, len)?);
        }
        eprintln!("P17 mapped {}", views.len());
        Ok(())
    }

    pub(super) fn evict(&self, id: u64) {
        let old = self.views.write().unwrap().remove(&id);
        drop(old);
    }

    pub(super) fn read(
        &self,
        hash: &Hash32,
        loc: ChunkLoc,
        start: usize,
        dst: &mut [u8],
    ) -> Result<bool> {
        let views = self.views.read().unwrap();
        let Some(v) = views.get(&loc.pack_id) else {
            return Ok(false);
        };
        let mut h = [0; RECORD_HEADER_BYTES];
        let at = usize::try_from(loc.offset).map_err(|_| corrupt())?;
        v.copy(at, &mut h)?;
        let payload = at + h.len();
        if validate_record_header(&h, hash, loc)? != Codec::None
            || loc.stored_len != loc.raw_len
            || (loc.stored_len as usize) > v.len - payload
            || start > loc.raw_len as usize
            || dst.len() > loc.raw_len as usize - start
        {
            return Err(corrupt());
        }
        v.copy(payload + start, dst)?;
        self.reads.fetch_add(1, Relaxed);
        self.bytes.fetch_add(dst.len() as u64, Relaxed);
        Ok(true)
    }
}
impl Drop for Mapped {
    fn drop(&mut self) {
        if self.reads.load(Relaxed) > 0 {
            eprintln!(
                "P17 reads {} bytes {}",
                self.reads.load(Relaxed),
                self.bytes.load(Relaxed)
            );
        }
    }
}
#[cfg(test)]
mod tests {
    use super::super::{PackStore, ReadMode};
    use super::*;
    use crate::chunker::blake3_hash;

    #[test]
    fn sealed_mapping_checks_and_unlink() {
        let dir = std::env::temp_dir().join(format!("p17-pack-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let store = PackStore::open(dir.clone(), 1 << 20, 1, 0).with_verify_reads(false);
        let src = [42; 4096];
        let hash = blake3_hash(&src);
        let mut writer = store.writer();
        let loc = writer.append(&hash, Codec::None, 4096, &src).unwrap();
        writer.seal_active().unwrap();
        drop(writer);
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE packs(pack_id,size_bytes,sealed);
                         INSERT INTO packs VALUES(1,4160,0);",
        )
        .unwrap();
        let map = &store.mapped;
        map.attach(&dir, &db).unwrap();
        let mut buf = [0; 20];
        assert!(!map.read(&hash, loc, 0, &mut buf).unwrap());
        db.execute_batch("UPDATE packs SET sealed=1,size_bytes=4159")
            .unwrap();
        assert!(map.attach(&dir, &db).is_err());
        db.execute_batch("UPDATE packs SET size_bytes=4160")
            .unwrap();
        map.attach(&dir, &db).unwrap();
        assert!(map.read(&hash, loc, 4077, &mut buf).is_err());
        assert!(map.read(&blake3_hash(b"wrong"), loc, 0, &mut buf).is_err());
        assert!(map
            .read(
                &hash,
                ChunkLoc {
                    offset: u64::MAX,
                    ..loc
                },
                0,
                &mut buf
            )
            .is_err());
        store
            .read_slice(&hash, loc, 4076, &mut buf, ReadMode::Scan)
            .unwrap();
        assert_eq!(buf, [42; 20]);
        assert_eq!(map.reads.load(Relaxed), 1);
        std::thread::scope(|s| {
            let start = std::sync::Arc::new(std::sync::Barrier::new(2));
            let ready = start.clone();
            s.spawn(move || {
                ready.wait();
                for _ in 0..1000 {
                    let mut out = [0; 20];
                    if !map.read(&hash, loc, 0, &mut out).unwrap() {
                        break;
                    }
                    assert_eq!(out, [42; 20]);
                }
            });
            start.wait();
            store.unlink_pack(1).unwrap();
        });
        assert!(!map.read(&hash, loc, 0, &mut buf).unwrap());
        std::fs::remove_dir(dir).unwrap();
    }
}
