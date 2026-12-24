//! Private file payloads are keyed by logical file ID in a separate index.
//! No block maps in directory pages. Only the namespace is shared by clones.
use crate::{files::now, live::Live, meter};
use fs_dedup::overlay::OverlayStore;
use fs_semantics::disposition::{Action, Disposition};
use fs_winfsp::ops::*;
use rusqlite::{params, Connection};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex, RwLock,
    },
};

pub(super) fn err(e: impl ToString) -> OpsError {
    OpsError::Other(e.to_string())
}
#[derive(Clone, Copy)]
pub(super) struct File {
    pub object: u64,
    pub size: u64,
    pub written: i64,
    pub dirty: bool,
}
type Entry = Arc<Mutex<File>>;
pub struct Engine {
    pub meta: Live,
    pub(super) data: OverlayStore,
    pub(super) next: AtomicU64,
    pub(super) files: RwLock<HashMap<u64, Entry>>,
    // Writes on different files share this gate. Copy excludes mutations
    // but permits reads until the short publication step.
    pub(super) writers: RwLock<()>,
    pub(super) namespace: RwLock<()>,
    pub(super) listing: Mutex<Option<(u64, DirListingUtf16)>>,
}
const UPSERT:&str="INSERT INTO overlays VALUES(?,?,?,?) ON CONFLICT(id) DO UPDATE SET size=excluded.size,written=excluded.written";
fn store(c: &Connection, id: u64, f: File) -> OpsResult<()> {
    meter::META_UPDATE.measure(|| {
        let start = meter::frames(c);
        c.prepare_cached(UPSERT)
            .and_then(|mut s| {
                s.execute(params![
                    id as i64,
                    f.object as i64,
                    f.size as i64,
                    f.written
                ])
            })
            .map_err(err)?;
        meter::FRAMES.add(meter::frames(c) - start);
        Ok(())
    })
}
impl Engine {
    pub fn new(dir: &std::path::Path) -> crate::Result<Self> {
        let meta = Live::new(&dir.join("p16.db"), 8192)?;
        meta.db.lock().unwrap().execute_batch("
        CREATE TABLE overlays(id INTEGER PRIMARY KEY,object INTEGER NOT NULL UNIQUE,size INTEGER,written INTEGER);
        CREATE TEMP TABLE staged AS SELECT * FROM overlays WHERE 0;
        CREATE TEMP TRIGGER publish AFTER UPDATE ON state WHEN EXISTS(SELECT 1 FROM staged)
        BEGIN INSERT INTO overlays SELECT * FROM staged;DELETE FROM staged;END;")?;
        let data = OverlayStore::new(dir.join("private"));
        data.precreate_shards(1);
        Ok(Self {
            meta,
            data,
            next: AtomicU64::new(1),
            files: Default::default(),
            writers: Default::default(),
            namespace: Default::default(),
            listing: Default::default(),
        })
    }
    fn find(&self, id: u64) -> Option<Entry> {
        self.files.read().unwrap().get(&id).cloned()
    }
    fn patch(&self, mut n: NodeInfo) -> NodeInfo {
        if let Some(f) = self.find(n.file_id) {
            let f = f.lock().unwrap();
            n.size = f.size;
            n.times.written = f.written;
        }
        n
    }
    pub(super) fn invalidate(&self) {
        self.listing.lock().unwrap().take();
    }
    // Only first writes to immutable Pack files need materialization.
    fn private(&self, id: u64, truncate: bool) -> OpsResult<Entry> {
        let n = self.meta.get_info(id)?;
        if n.kind != Kind::File {
            return Err(OpsError::IsADirectory);
        }
        if let Some(f) = self.find(id) {
            return Ok(f);
        }
        let mut files = self.files.write().unwrap();
        if let Some(f) = files.get(&id) {
            return Ok(f.clone());
        }
        let object = self.next.fetch_add(1, Relaxed);
        let size = if truncate { 0 } else { n.size };
        self.data.create_empty_new(1, object).map_err(err)?;
        let result = (|| {
            let mut buf = vec![0; size.min(1 << 20) as usize];
            let mut off = 0;
            while off < size {
                let take = buf.len().min((size - off) as usize);
                if self.meta.read_file(id, off, &mut buf[..take])? != take {
                    return Err(err("short Pack read"));
                }
                self.data
                    .write_at_fast(1, object, off, &buf[..take])
                    .map_err(err)?;
                off += take as u64;
            }
            Ok(())
        })();
        if let Err(e) = result {
            self.data.remove_file(1, object).map_err(err)?;
            return Err(e);
        }
        let entry = Arc::new(Mutex::new(File {
            object,
            size,
            written: n.times.written,
            dirty: true,
        }));
        files.insert(id, entry.clone());
        Ok(entry)
    }
    fn write_inner(&self, id: u64, offset: Option<u64>, src: &[u8]) -> OpsResult<(u64, usize)> {
        let _write = self.writers.read().unwrap();
        if src.is_empty() {
            return Ok((offset.unwrap_or(self.get_info(id)?.size), 0));
        }
        let entry = self.private(id, false)?;
        let mut f = meter::OBJECT_WAIT.measure(|| entry.lock().unwrap());
        let off = offset.unwrap_or(f.size);
        let end = off
            .checked_add(src.len() as u64)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or(OpsError::OutOfRange)?;
        meter::DATA_WRITE
            .measure(|| self.data.write_at_fast(1, f.object, off, src))
            .map_err(err)?;
        f.size = f.size.max(end);
        f.written = now();
        f.dirty = true;
        drop(f);
        self.invalidate();
        Ok((off, src.len()))
    }
    fn resize(&self, id: u64, len: u64) -> OpsResult<()> {
        let entry = self.private(id, len == 0)?;
        let mut f = entry.lock().unwrap();
        self.data.set_len(1, f.object, len).map_err(err)?;
        f.size = len;
        f.dirty = true;
        f.written = now();
        drop(f);
        self.invalidate();
        Ok(())
    }
    // Callers hold the exclusive writer gate. Sync the shared slab once.
    pub(super) fn sync_many(&self, objects: impl Iterator<Item = u64>) -> OpsResult<()> {
        let slab = self.data.slab(1).map_err(err)?;
        let mut small = false;
        for object in objects {
            if slab.contains(object) {
                small = true;
            } else {
                self.data.sync_data(1, object).map_err(err)?;
            }
        }
        if small {
            self.data.sync_slab(1).map_err(err)?;
        }
        Ok(())
    }
    pub(super) fn sync_all(&self) -> OpsResult<()> {
        let files = self.files.read().unwrap();
        let dirty: Vec<_> = files
            .iter()
            .filter_map(|(&id, e)| {
                let f = *e.lock().unwrap();
                f.dirty.then_some((id, f))
            })
            .collect();
        if !dirty.is_empty() {
            self.sync_many(dirty.iter().map(|(_, f)| f.object))?;
            let mut db = self.meta.db.lock().unwrap();
            let tx = db.transaction().map_err(err)?;
            for &(id, f) in &dirty {
                store(&tx, id, f)?;
            }
            tx.commit().map_err(err)?;
            for (id, _) in dirty {
                files[&id].lock().unwrap().dirty = false;
            }
        }
        self.meta.flush()
    }
}
impl WorkspaceOps for Engine {
    fn create_or_open(&self, p: &Path<'_>, d: Disposition) -> OpsResult<OpenOutcome> {
        self.open_entry(p, d, OpenTarget::FileOnly)
    }
    fn open_entry(
        &self,
        p: &Path<'_>,
        d: Disposition,
        target: OpenTarget,
    ) -> OpsResult<OpenOutcome> {
        let _write = (d != Disposition::Open).then(|| self.writers.write().unwrap());
        let _view = self.namespace.read().unwrap();
        let mut out = self.meta.open_entry(p, d, target)?;
        if out.action == Action::TruncateExisting {
            self.resize(out.file_id, 0)?;
        }
        if out.action != Action::Open {
            self.invalidate();
        }
        if let Some(e) = self.find(out.file_id) {
            let f = e.lock().unwrap();
            out.size = f.size;
            out.times.written = f.written;
        }
        Ok(out)
    }
    fn mkdir(&self, p: &Path<'_>) -> OpsResult<u64> {
        Ok(self
            .open_entry(p, Disposition::Create, OpenTarget::DirOnly)?
            .file_id)
    }
    fn open_dir(&self, p: &Path<'_>) -> OpsResult<u64> {
        self.meta.open_dir(p)
    }
    fn dir_binding(&self, p: &Path<'_>) -> Option<DirOutcome> {
        self.meta.dir_binding(p)
    }
    fn lookup_info(&self, p: &Path<'_>) -> OpsResult<NodeInfo> {
        let _view = self.namespace.read().unwrap();
        self.meta.lookup_info(p).map(|n| self.patch(n))
    }
    fn lookup_child_info(&self, p: u64, name: &[u8]) -> OpsResult<(Vec<u8>, NodeInfo)> {
        let _view = self.namespace.read().unwrap();
        self.meta
            .lookup_child_info(p, name)
            .map(|(key, n)| (key, self.patch(n)))
    }
    fn get_info(&self, id: u64) -> OpsResult<NodeInfo> {
        let _view = self.namespace.read().unwrap();
        self.meta.get_info(id).map(|n| self.patch(n))
    }
    fn read_into(&self, id: u64, off: u64, dst: &mut [u8]) -> OpsResult<usize> {
        let _view = self.namespace.read().unwrap();
        if let Some(entry) = self.find(id) {
            self.meta.get_info(id)?;
            let f = entry.lock().unwrap();
            let n = dst.len().min(f.size.saturating_sub(off) as usize);
            if n == 0 {
                return Ok(0);
            }
            let got = self
                .data
                .read_into_known_len(1, f.object, Some(f.size), off, &mut dst[..n])
                .map_err(err)?;
            if got != n {
                return Err(err("short private read"));
            }
            Ok(got)
        } else {
            self.meta.read_into(id, off, dst)
        }
    }
    fn read_file(&self, id: u64, off: u64, dst: &mut [u8]) -> OpsResult<usize> {
        self.read_into(id, off, dst)
    }
    fn read(&self, id: u64, off: u64, len: usize) -> OpsResult<Vec<u8>> {
        let mut data = vec![0; len];
        let n = self.read_into(id, off, &mut data)?;
        data.truncate(n);
        Ok(data)
    }
    fn write(&self, id: u64, off: u64, b: &[u8]) -> OpsResult<usize> {
        self.write_inner(id, Some(off), b).map(|x| x.1)
    }
    fn write_append(&self, id: u64, b: &[u8]) -> OpsResult<(u64, usize)> {
        self.write_inner(id, None, b)
    }
    fn set_size(&self, id: u64, len: u64) -> OpsResult<()> {
        let _write = self.writers.read().unwrap();
        self.resize(id, len)
    }
    fn set_times(
        &self,
        id: u64,
        a: Option<i64>,
        w: Option<i64>,
        c: Option<i64>,
        birth: Option<i64>,
    ) -> OpsResult<()> {
        let _write = self.writers.write().unwrap();
        self.meta.set_times(id, a, w, c, birth)?;
        if let (Some(e), Some(w)) = (self.find(id), w) {
            let mut f = e.lock().unwrap();
            f.written = w;
            f.dirty = true;
        }
        self.invalidate();
        Ok(())
    }
    fn set_attributes(&self, id: u64, a: Attributes) -> OpsResult<()> {
        let _write = self.writers.write().unwrap();
        self.meta.set_attributes(id, a)?;
        self.invalidate();
        Ok(())
    }
    fn rename(&self, p: &Path<'_>, to: &Path<'_>, replace: bool) -> OpsResult<RenameOutcome> {
        let _write = self.writers.write().unwrap();
        let result = self.meta.rename(p, to, replace)?;
        self.invalidate();
        Ok(result)
    }
    fn remove_at(&self, p: u64, name: &[u8], id: u64) -> OpsResult<()> {
        let _write = self.writers.write().unwrap();
        self.meta.remove_at(p, name, id)?;
        self.invalidate();
        Ok(())
    }
    fn read_dir(&self, id: u64) -> OpsResult<Vec<DirEntry>> {
        self.meta.read_dir(id)
    }
    fn read_dir_with_info(&self, id: u64) -> OpsResult<Vec<(Vec<u8>, NodeInfo)>> {
        let _view = self.namespace.read().unwrap();
        self.entries(id)
    }
    fn read_dir_utf16_cached(&self, id: u64) -> OpsResult<DirListingUtf16> {
        let _view = self.namespace.read().unwrap();
        let mut cache = self.listing.lock().unwrap();
        if let Some((i, v)) = &*cache {
            if *i == id {
                return Ok(v.clone());
            }
        }
        let mut rows = vec![];
        if id != 0 {
            let n = self.meta.get_info(id)?;
            rows.push((Arc::<[u16]>::from([46]), n.clone()));
            rows.push((Arc::<[u16]>::from([46, 46]), n));
        }
        let first = rows.len();
        for (k, n) in self.entries(id)? {
            rows.push((String::from_utf8_lossy(&k).encode_utf16().collect(), n));
        }
        rows[first..].sort_by(|a, b| a.0.cmp(&b.0));
        let result = Arc::new(rows);
        if result.len() <= 16384 {
            *cache = Some((id, result.clone()));
        }
        Ok(result)
    }
    fn flush_file(&self, id: u64) -> OpsResult<()> {
        let _write = self.writers.read().unwrap();
        if let Some(entry) = self.find(id) {
            let mut f = meter::OBJECT_WAIT.measure(|| entry.lock().unwrap());
            if f.dirty {
                meter::DATA_SYNC
                    .measure(|| self.data.sync_data(1, f.object))
                    .map_err(err)?;
                let db = meter::META_WAIT.measure(|| self.meta.db.lock().unwrap());
                store(&db, id, *f)?;
                f.dirty = false;
            }
        }
        // New names must be durable before acknowledging the file flush.
        let dirty = {
            let t = self.meta.tree.read().unwrap();
            !t.dirty.is_empty() || !t.changed.is_empty()
        };
        if dirty {
            self.meta.flush()?;
        }
        Ok(())
    }
    fn flush(&self) -> OpsResult<()> {
        let _write = self.writers.write().unwrap();
        self.sync_all()
    }
}
impl Engine {
    fn entries(&self, id: u64) -> OpsResult<Vec<(Vec<u8>, NodeInfo)>> {
        Ok(self
            .meta
            .read_dir_with_info(id)?
            .into_iter()
            .map(|(k, n)| (k, self.patch(n)))
            .collect())
    }
}
