use crate::{files::branch, pages::Tree};
use fs_semantics::disposition::{Action, Disposition};
use fs_winfsp::ops::*;
use std::sync::RwLock;

pub struct Live {
    pub tree: RwLock<Tree>,
    listing: std::sync::Mutex<Option<(u64, DirListingUtf16)>>,
    pub db: std::sync::Mutex<rusqlite::Connection>,
}
fn resolve(t: &Tree, path: &Path<'_>) -> OpsResult<(u64, Vec<u8>, u64)> {
    let (mut parent, mut name, mut id) = (0, vec![], 0);
    for part in path
        .display()
        .split(|c| matches!(c, b'/' | b'\\'))
        .filter(|s| !s.is_empty())
    {
        parent = id;
        (id, name) = t.child(id, part)?;
    }
    Ok((parent, name, id))
}
fn parent<'a>(t: &Tree, path: &'a Path<'_>) -> OpsResult<(u64, &'a [u8])> {
    let name = path
        .display()
        .rsplit(|c| matches!(c, b'/' | b'\\'))
        .next()
        .filter(|s| !s.is_empty())
        .ok_or(OpsError::InvalidParameter)?;
    let raw = path.display();
    let dir = &raw[..(raw.len() - name.len()).saturating_sub(1)];
    let id = resolve(t, &Path::new(dir))?.2;
    if t.info(id)?.kind != Kind::Directory {
        return Err(OpsError::NotADirectory);
    }
    Ok((id, name))
}
fn outcome(n: NodeInfo, binding: (u64, Vec<u8>), action: Action) -> OpenOutcome {
    OpenOutcome {
        file_id: n.file_id,
        kind: n.kind,
        size: n.size,
        times: n.times,
        attributes: n.attributes,
        binding,
        action,
        replaced: None,
    }
}
impl Live {
    pub fn new(path: &std::path::Path, target: usize) -> crate::Result<Self> {
        let (db, tree) = crate::disk::new(path, target)?;
        Ok(Self {
            tree: RwLock::new(tree),
            listing: Default::default(),
            db: std::sync::Mutex::new(db),
        })
    }
    pub fn persist(&self, t: &mut Tree) -> OpsResult<()> {
        crate::disk::save(&mut self.db.lock().unwrap(), t)
            .map_err(|e| OpsError::Other(e.to_string()))
    }
    pub fn fork(&self, src: u32, name: &[u8]) -> OpsResult<u32> {
        let mut t = self.tree.write().unwrap();
        if t.named(name).is_some() {
            return Err(OpsError::NameCollision);
        }
        if !t.heads.contains_key(&src) {
            return Err(OpsError::NotFound);
        }
        self.listing.lock().unwrap().take();
        let b = t.fork(src, name);
        if let Err(e) = self.persist(&mut t) {
            t.unlink(b);
            return Err(e);
        }
        Ok(b)
    }
    // Only for quiescent, single-client experiments, never invoked by normal file operations.
    pub fn retire_copy(&self) -> OpsResult<()> {
        let mut t = self.tree.write().unwrap();
        let b = t.named(b"copy").ok_or(OpsError::NotFound)?;
        self.listing.lock().unwrap().take();
        t.unlink(b);
        self.persist(&mut t)
    }
    pub fn gc_batch(&self) -> OpsResult<usize> {
        let mut t = self.tree.write().unwrap();
        let n = t.collect(256);
        self.persist(&mut t)?;
        Ok(n)
    }
    fn update<R>(&self, op: impl FnOnce(&mut Tree) -> OpsResult<R>) -> OpsResult<R> {
        let mut t = self.tree.write().unwrap();
        self.listing.lock().unwrap().take();
        let result = op(&mut t)?;
        t.collect(8);
        if t.dirty.len() + t.counts.len() >= 2048 {
            self.persist(&mut t)?;
        }
        Ok(result)
    }
}
impl WorkspaceOps for Live {
    fn create_or_open(&self, path: &Path<'_>, d: Disposition) -> OpsResult<OpenOutcome> {
        self.open_entry(path, d, OpenTarget::FileOnly)
    }
    fn open_entry(
        &self,
        path: &Path<'_>,
        d: Disposition,
        target: OpenTarget,
    ) -> OpsResult<OpenOutcome> {
        let check = |n: &NodeInfo| match (n.kind, target) {
            (Kind::File, OpenTarget::DirOnly) => Err(OpsError::NotADirectory),
            (Kind::Directory, OpenTarget::FileOnly) => Err(OpsError::IsADirectory),
            _ => Ok(()),
        };
        if d == Disposition::Open {
            let t = self.tree.read().unwrap();
            let (p, name, id) = resolve(&t, path)?;
            let n = t.info(id)?;
            check(&n)?;
            return Ok(outcome(n, (p, name), Action::Open));
        }
        self.update(|t| {
            let (p, name) = parent(t, path)?;
            if let Ok((id, stored)) = t.child(p, name) {
                if d == Disposition::Create {
                    return Err(OpsError::NameCollision);
                }
                let n = t.info(id)?;
                check(&n)?;
                if d == Disposition::OpenIf {
                    return Ok(outcome(n, (p, stored), Action::Open));
                }
                t.resize(id, 0)?;
                return Ok(outcome(t.info(id)?, (p, stored), Action::TruncateExisting));
            }
            if d == Disposition::Overwrite {
                return Err(OpsError::NotFound);
            }
            let n = t.create(
                p,
                name,
                if target == OpenTarget::DirOnly {
                    Kind::Directory
                } else {
                    Kind::File
                },
            )?;
            Ok(outcome(n, (p, name.to_vec()), Action::CreateNew))
        })
    }
    fn lookup_info(&self, path: &Path<'_>) -> OpsResult<NodeInfo> {
        let t = self.tree.read().unwrap();
        t.info(resolve(&t, path)?.2)
    }
    fn lookup_child_info(&self, p: u64, name: &[u8]) -> OpsResult<(Vec<u8>, NodeInfo)> {
        let t = self.tree.read().unwrap();
        let (id, stored) = t.child(p, name)?;
        Ok((stored, t.info(id)?))
    }
    fn mkdir(&self, path: &Path<'_>) -> OpsResult<u64> {
        Ok(self
            .open_entry(path, Disposition::Create, OpenTarget::DirOnly)?
            .file_id)
    }
    fn open_dir(&self, path: &Path<'_>) -> OpsResult<u64> {
        Ok(self
            .open_entry(path, Disposition::Open, OpenTarget::DirOnly)?
            .file_id)
    }
    fn dir_binding(&self, path: &Path<'_>) -> Option<DirOutcome> {
        let (p, name, id) = resolve(&self.tree.read().unwrap(), path).ok()?;
        (id != 0).then_some(DirOutcome {
            id,
            binding: (p, name),
        })
    }
    fn get_info(&self, id: u64) -> OpsResult<NodeInfo> {
        self.tree.read().unwrap().info(id)
    }
    fn read(&self, id: u64, offset: u64, len: usize) -> OpsResult<Vec<u8>> {
        let mut buf = vec![0; len];
        let n = self.read_into(id, offset, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }
    fn read_into(&self, id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        let t = self.tree.read().unwrap();
        if let Some((source, file)) = t.pack_range(id, offset, dst.len()) {
            drop(t);
            let n = source.read_file(file, offset, dst)?;
            if n != dst.len() {
                return Err(OpsError::InvalidRecord("short pack".into()));
            }
            return Ok(n);
        }
        t.read_at(id, offset, dst)
    }
    fn read_file(&self, id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        self.read_into(id, offset, dst)
    }
    fn write(&self, id: u64, offset: u64, data: &[u8]) -> OpsResult<usize> {
        self.update(|t| t.write_at(id, offset, data))
    }
    fn write_append(&self, id: u64, data: &[u8]) -> OpsResult<(u64, usize)> {
        self.update(|t| {
            let offset = t.info(id)?.size;
            Ok((offset, t.write_at(id, offset, data)?))
        })
    }
    fn set_size(&self, id: u64, len: u64) -> OpsResult<()> {
        self.update(|t| t.resize(id, len))
    }
    fn read_dir(&self, id: u64) -> OpsResult<Vec<DirEntry>> {
        Ok(self
            .read_dir_with_info(id)?
            .into_iter()
            .map(|(name, n)| DirEntry {
                name,
                file_id: n.file_id,
                kind: n.kind,
            })
            .collect())
    }
    fn read_dir_with_info(&self, id: u64) -> OpsResult<Vec<(Vec<u8>, NodeInfo)>> {
        self.tree.read().unwrap().list(id)
    }
    fn read_dir_utf16_cached(&self, id: u64) -> OpsResult<DirListingUtf16> {
        let tree = self.tree.read().unwrap();
        let mut slot = self.listing.lock().unwrap();
        if let Some((cached, v)) = &*slot {
            if *cached == id {
                return Ok(v.clone());
            }
        }
        let mut entries = Vec::new();
        if id != 0 {
            let n = tree.info(id)?;
            entries.push((std::sync::Arc::<[u16]>::from([46]), n.clone()));
            entries.push((std::sync::Arc::<[u16]>::from([46, 46]), n));
        }
        let first = entries.len();
        for (name, n) in tree.list(id)? {
            let utf16: Vec<u16> = String::from_utf8_lossy(&name).encode_utf16().collect();
            entries.push((utf16.into(), n));
        }
        entries[first..].sort_by(|a, b| a.0.cmp(&b.0));
        let v = std::sync::Arc::new(entries);
        if v.len() <= 16384 {
            *slot = Some((id, v.clone()));
        }
        Ok(v)
    }
    fn set_attributes(&self, id: u64, attrs: Attributes) -> OpsResult<()> {
        self.update(|t| {
            if id as u32 == 0 {
                return Err(OpsError::AccessDenied);
            }
            let mut n = t.info(id)?;
            n.attributes = attrs;
            t.save_info(&n);
            Ok(())
        })
    }
    fn set_times(
        &self,
        id: u64,
        a: Option<i64>,
        w: Option<i64>,
        c: Option<i64>,
        birth: Option<i64>,
    ) -> OpsResult<()> {
        self.update(|t| {
            if id as u32 == 0 {
                return Err(OpsError::AccessDenied);
            }
            let mut n = t.info(id)?;
            let m = &mut n.times;
            m.accessed = a.unwrap_or(m.accessed);
            m.written = w.unwrap_or(m.written);
            m.changed = c.unwrap_or(m.changed);
            m.created = birth.unwrap_or(m.created);
            t.save_info(&n);
            Ok(())
        })
    }
    fn rename(&self, from: &Path<'_>, to: &Path<'_>, replace: bool) -> OpsResult<RenameOutcome> {
        self.update(|t| {
            let (p, old, id) = resolve(t, from)?;
            let (dest, name) = parent(t, to)?;
            if p == 0
                || dest == 0
                || branch(p) != branch(dest)
                || t.info(id)?.kind == Kind::Directory && p != dest
            {
                return Err(OpsError::AccessDenied);
            }
            let mut replaced = None;
            if let Ok((victim, _)) = t.child(dest, name) {
                if victim != id {
                    if !replace {
                        return Err(OpsError::NameCollision);
                    }
                    if t.info(id)?.kind != Kind::File || t.info(victim)?.kind != Kind::File {
                        return Err(OpsError::AccessDenied);
                    }
                    t.remove_file(dest, name, victim)?;
                    replaced = Some(victim);
                }
            }
            t.unbind(p, &old);
            t.link(dest, name, id);
            Ok(RenameOutcome {
                file_id: id,
                binding: (dest, name.to_vec()),
                replaced,
            })
        })
    }
    fn remove_at(&self, parent: u64, name: &[u8], id: u64) -> OpsResult<()> {
        self.update(|t| t.remove_file(parent, name, id))
    }
    fn flush(&self) -> OpsResult<()> {
        self.persist(&mut self.tree.write().unwrap())
    }
    fn flush_file(&self, _id: u64) -> OpsResult<()> {
        self.flush()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_ids_and_directory_snapshot() {
        let path = std::env::temp_dir().join(format!("p15-live-{}.db", std::process::id()));
        let fs = Live::new(&path, 8192).unwrap();
        let p = Path::new(b"/main/Assets");
        let dir = fs.mkdir(&p).unwrap();
        let old = Path::new(b"/main/Assets/hello.txt");
        let h = fs
            .create_or_open(&old, Disposition::Create)
            .unwrap()
            .file_id;
        fs.write(h, 0, b"snapshot").unwrap();
        let listing = fs.read_dir_utf16_cached(dir).unwrap();
        fs.fork(1, b"copy").unwrap();
        let other = fs
            .lookup_info(&Path::new(b"/copy/assets/HELLO.txt"))
            .unwrap()
            .file_id;
        assert_ne!(h, other);
        fs.write(h, 0, b"one").unwrap();
        fs.write(other, 4, b"two").unwrap();
        let new = Path::new(b"/main/Assets/new.txt");
        fs.rename(&old, &new, false).unwrap();
        assert_eq!(fs.lookup_info(&new).unwrap().file_id, h);
        assert_eq!(fs.read(h, 0, 8).unwrap(), b"onepshot");
        assert_eq!(fs.read(other, 0, 8).unwrap(), b"snaptwot");
        assert_eq!(listing.last().unwrap().1.file_id, h);
        assert_eq!(
            String::from_utf16_lossy(&listing.last().unwrap().0),
            "hello.txt"
        );
        assert_eq!(fs.read_dir(dir).unwrap()[0].name, b"new.txt");
        fs.flush().unwrap();
        drop(fs);
        let (c, t) = crate::disk::recover(&path).unwrap();
        assert_eq!(t.child(dir, b"new.txt").unwrap().0, h);
        drop(c);
        std::fs::remove_file(path).unwrap();
    }
}
