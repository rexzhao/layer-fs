//! Namespace, attributes and sparse 4 KiB overlay blocks have independent key ranges.
//! Directory scope in the high half is never recycled, even when a branch name is reused.
use crate::pages::{directory, Page, Tree};

use fs_winfsp::ops::{Attributes, Kind, NodeInfo, OpsError, OpsResult, Times, WorkspaceOps};
use std::time::{SystemTime, UNIX_EPOCH};
const BLOCK: u64 = 4096;
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}
pub fn branch(id: u64) -> u32 {
    (id >> 32) as u32
}
pub fn identity(b: u32, ino: u32) -> u64 {
    ((b as u64) << 32) | ino as u64
}
fn number(b: &[u8]) -> u32 {
    u32::from_be_bytes(b.try_into().unwrap())
}
fn prefix(kind: u8, id: u64) -> [u8; 5] {
    let mut k = [kind; 5];
    k[1..].copy_from_slice(&(id as u32).to_be_bytes());
    k
}
fn name_key(p: u64, name: &[u8]) -> smallvec::SmallVec<[u8; 64]> {
    let mut k = smallvec::SmallVec::from_slice(&prefix(1, p));
    k.extend(name.iter().map(u8::to_ascii_uppercase));
    k
}
pub fn data_key(id: u64, index: u64) -> [u8; 13] {
    let mut k = [0; 13];
    k[..5].copy_from_slice(&prefix(2, id));
    k[5..].copy_from_slice(&index.to_be_bytes());
    k
}
fn fresh(file_id: u64, kind: Kind) -> NodeInfo {
    let t = now();
    NodeInfo {
        file_id,
        kind,
        size: 0,
        attributes: Attributes(fs_semantics::attributes::report(kind == Kind::Directory, 0)),
        times: Times {
            created: t,
            accessed: t,
            written: t,
            changed: t,
        },
    }
}
impl Tree {
    // Exhaustive offline cross-check of namespace, block bounds and branch-local identity.
    pub fn check_files(&self) {
        for (&b, head) in &self.heads {
            assert_eq!(self.named(&head.name), Some(b));
            let mut queue = vec![identity(b, 0)];
            while let Some(p) = queue.pop() {
                let b = self.owner(p);
                let mut seen = std::collections::HashSet::new();
                for (name, n) in self.list(p).unwrap() {
                    assert!(seen.insert(n.file_id));
                    assert_eq!(self.child(p, &name).unwrap().0, n.file_id);
                    if n.kind == Kind::Directory {
                        queue.push(n.file_id);
                    }
                }
                let mut nodes = 0;
                self.scan(b, &[], |k, v| {
                    let id = identity(b, number(&k[1..5]));
                    match k[0] {
                        0 => {
                            assert_eq!(v.len(), 45);
                            nodes += 1;
                            assert!(seen.contains(&id));
                        }
                        1 => {
                            assert_eq!(id as u32, 0);
                            assert_eq!(k, &*name_key(id, &v[4..]));
                        }
                        2 | 3 => {
                            let n = self.info(id).unwrap();
                            assert_eq!(n.kind, Kind::File);
                            if k[0] == 2 {
                                let v = self.block(v).unwrap();
                                assert!(v.len() <= BLOCK as usize);
                                assert!(
                                    crate::pages::number(&k[5..]) * BLOCK + v.len() as u64
                                        <= n.size
                                );
                            } else {
                                assert!(matches!(v.len(), 16 | 17));
                                assert!(crate::pages::number(&v[8..16]) <= n.size);
                            }
                        }
                        4 => assert_eq!(self.info(id).unwrap().kind, Kind::Directory),
                        _ => panic!("unknown record type"),
                    }
                });
                assert_eq!(nodes, seen.len());
            }
        }
    }
    pub fn info(&self, id: u64) -> OpsResult<NodeInfo> {
        let b = branch(id);
        if id as u32 == 0 {
            if id != 0 && !self.heads.contains_key(&b) {
                return Err(OpsError::NotFound);
            }
            let mut root = fresh(id, Kind::Directory);
            root.times = Times::default();
            return Ok(root);
        }
        let v = self.get(b, &prefix(0, id)).ok_or(OpsError::NotFound)?;
        let time = |i: usize| i64::from_le_bytes(v[i..i + 8].try_into().unwrap());
        Ok(NodeInfo {
            file_id: id,
            kind: if v[0] == 1 {
                Kind::File
            } else {
                Kind::Directory
            },
            size: u64::from_le_bytes(v[1..9].try_into().unwrap()),
            attributes: Attributes(fs_semantics::attributes::report(
                v[0] == 2,
                number(&v[9..13]),
            )),
            times: Times {
                created: time(13),
                accessed: time(21),
                written: time(29),
                changed: time(37),
            },
        })
    }
    pub fn save_info(&mut self, n: &NodeInfo) {
        let id = n.file_id;
        assert_ne!(id as u32, 0);
        let mut v = Vec::with_capacity(45);
        v.push(if n.kind == Kind::File { 1 } else { 2 });
        v.extend(n.size.to_le_bytes());
        v.extend((n.attributes.0 & fs_semantics::attributes::WRITABLE).to_be_bytes());
        for t in [
            n.times.created,
            n.times.accessed,
            n.times.written,
            n.times.changed,
        ] {
            v.extend(t.to_le_bytes());
        }
        let key = prefix(0, id);
        if !self.overwrite(branch(id), &key, &v) {
            self.put(branch(id), key.to_vec(), Some(v));
        }
    }
    pub fn child(&self, p: u64, name: &[u8]) -> OpsResult<(u64, Vec<u8>)> {
        if p == 0 {
            let b = self.named(name).ok_or(OpsError::NotFound)?;
            return Ok((identity(b, 0), self.heads[&b].name.clone()));
        }
        let b = self.owner(p);
        let v = self.get(b, &name_key(0, name)).ok_or(OpsError::NotFound)?;
        Ok((identity(b, number(&v[..4])), v[4..].to_vec()))
    }
    pub fn list(&self, p: u64) -> OpsResult<Vec<(Vec<u8>, NodeInfo)>> {
        if self.info(p)?.kind != Kind::Directory {
            return Err(OpsError::NotADirectory);
        }
        let mut out = vec![];
        if p == 0 {
            for (&id, h) in &self.heads {
                out.push((h.name.clone(), self.info(identity(id, 0))?));
            }
        } else {
            let b = self.owner(p);
            self.scan(b, &prefix(1, 0), |_, v| {
                let id = identity(b, number(&v[..4]));
                out.push((v[4..].to_vec(), self.info(id).expect("dangling entry")));
            });
        }
        Ok(out)
    }
    pub fn create(&mut self, p: u64, name: &[u8], kind: Kind) -> OpsResult<NodeInfo> {
        self.insert(p, name, kind, None)
    }
    pub fn clone_dir(&mut self, src: u64, p: u64, name: &[u8]) -> OpsResult<u64> {
        let n = self.info(src)?;
        if src as u32 == 0 || n.kind != Kind::Directory {
            return Err(OpsError::NotADirectory);
        }
        let mut ancestor = Some(p);
        while let Some(id) = ancestor {
            if id == src {
                return Err(OpsError::InvalidParameter);
            }
            ancestor = self.parent_of(branch(id));
        }
        let root = self.root(self.owner(src)).unwrap();
        Ok(self
            .insert(p, name, Kind::Directory, Some((n, root)))?
            .file_id)
    }
    fn insert(
        &mut self,
        p: u64,
        name: &[u8],
        kind: Kind,
        copy: Option<(NodeInfo, u64)>,
    ) -> OpsResult<NodeInfo> {
        if p == 0 {
            return Err(OpsError::AccessDenied);
        }
        if self.info(p)?.kind != Kind::Directory {
            return Err(OpsError::NotADirectory);
        }
        if self.child(p, name).is_ok() {
            return Err(OpsError::NameCollision);
        }
        self.last_inode = self.last_inode.checked_add(1).ok_or(OpsError::OutOfRange)?;
        let b = self.owner(p);
        let id = identity(b, self.last_inode);
        let mut n = fresh(id, kind);
        if kind == Kind::Directory {
            let root = if let Some((old, root)) = copy {
                n = NodeInfo { file_id: id, ..old };
                self.inc(root);
                root
            } else {
                self.alloc(Page::new(0, vec![], 1))
            };
            self.put(b, directory(id).to_vec(), Some(root.to_be_bytes().to_vec()));
        }
        self.save_info(&n);
        self.link(p, name, n.file_id);
        Ok(n)
    }
    pub fn link(&mut self, p: u64, name: &[u8], id: u64) {
        assert_eq!(self.owner(p), branch(id));
        let mut v = (id as u32).to_be_bytes().to_vec();
        v.extend(name);
        self.put(self.owner(p), name_key(0, name).into_vec(), Some(v));
    }
    pub fn unbind(&mut self, p: u64, name: &[u8]) {
        self.put(self.owner(p), name_key(0, name).into_vec(), None);
    }
    pub fn remove_file(&mut self, p: u64, name: &[u8], id: u64) -> OpsResult<()> {
        self.remove(p, name, id, false)
    }
    pub fn remove(&mut self, p: u64, name: &[u8], id: u64, recursive: bool) -> OpsResult<()> {
        if p == 0 {
            return Err(OpsError::AccessDenied);
        }
        if self.child(p, name)?.0 != id {
            return Err(OpsError::NotFound);
        }
        let n = self.info(id)?;
        if n.kind == Kind::Directory {
            if !recursive && !self.list(id)?.is_empty() {
                return Err(OpsError::NotEmpty);
            }
            let root = crate::pages::number(self.get(branch(id), &directory(id)).unwrap());
            self.put(branch(id), directory(id).to_vec(), None);
            self.dec(root);
        } else {
            if recursive {
                return Err(OpsError::NotADirectory);
            }
            self.resize(id, 0)?;
        }
        self.unbind(p, name);
        self.put(branch(id), prefix(0, id).to_vec(), None);
        Ok(())
    }
    // A disposable v2 fixture is pinned for the life of this experiment. Store only
    // the external inode and the surviving length. Never extend this limit on regrowth.
    pub fn bind_pack(&mut self, source: u64, size: u64) -> OpsResult<u64> {
        let mut n = self.create(identity(1, 0), b"packed.asset", Kind::File)?;
        n.size = size;
        self.save_info(&n);
        let mut v = source.to_be_bytes().to_vec();
        v.extend(size.to_be_bytes());
        self.put(1, prefix(3, n.file_id).to_vec(), Some(v));
        Ok(n.file_id)
    }
    // Snapshot the unchanged range and retain the independent Pack backend across unlock.
    pub fn pack_range(
        &self,
        id: u64,
        off: u64,
        len: usize,
    ) -> Option<(std::sync::Arc<fs_dedup::DedupWorkspaceBackend>, u64)> {
        let source = self.base.as_ref()?;
        let descriptor = self.get(branch(id), &prefix(3, id))?;
        if descriptor.len() != 16
            || off.checked_add(len as u64)? > crate::pages::number(&descriptor[8..16])
        {
            return None;
        }
        Some((source.clone(), crate::pages::number(&descriptor[..8])))
    }
    fn read_base(&self, id: u64, pos: u64, dst: &mut [u8]) -> OpsResult<()> {
        let mut copied = 0;
        if let Some(v) = self.get(branch(id), &prefix(3, id)) {
            let size = crate::pages::number(&v[8..16]);
            let n = dst.len().min(size.saturating_sub(pos) as usize);
            if n != 0 {
                let base = self
                    .base
                    .as_ref()
                    .ok_or_else(|| OpsError::InvalidRecord("missing pack fixture".into()))?;
                if base.read_file(crate::pages::number(&v[..8]), pos, &mut dst[..n])? != n {
                    return Err(OpsError::InvalidRecord("short pack".into()));
                }
            }
            copied = n;
        }
        dst[copied..].fill(0);
        Ok(())
    }
    pub fn read_at(&self, id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        let n = self.info(id)?;
        if n.kind != Kind::File {
            return Err(OpsError::IsADirectory);
        }
        let len = dst.len().min(n.size.saturating_sub(offset) as usize);
        let mut done = 0;
        // A 16-byte backing descriptor is pristine. First private block adds a marker.
        if self.base.is_some()
            && self
                .get(branch(id), &prefix(3, id))
                .is_some_and(|v| v.len() == 16)
        {
            self.read_base(id, offset, &mut dst[..len])?;
            return Ok(len);
        }
        let mut filled = 0;
        while done < len {
            let pos = offset + done as u64;
            let start = (pos % BLOCK) as usize;
            let take = (len - done).min(BLOCK as usize - start);
            if let Some(block) = self.get(branch(id), &data_key(id, pos / BLOCK)) {
                // One contiguous Pack read for an unmodified run, including unaligned reads.
                if filled < done {
                    self.read_base(id, offset + filled as u64, &mut dst[filled..done])?;
                }
                let block = self.block(block)?;
                let used = take.min(block.len().saturating_sub(start));
                if used != 0 {
                    dst[done..done + used].copy_from_slice(&block[start..start + used]);
                }
                dst[done + used..done + take].fill(0);
                filled = done + take;
            }
            done += take;
        }
        if filled < len {
            self.read_base(id, offset + filled as u64, &mut dst[filled..len])?;
        }
        Ok(len)
    }
    pub fn write_at(&mut self, id: u64, offset: u64, src: &[u8]) -> OpsResult<usize> {
        let mut n = self.info(id)?;
        if n.kind != Kind::File {
            return Err(OpsError::IsADirectory);
        }
        // Keep the dirty watermark overrun bounded to one dispatcher request.
        if src.len() > 1 << 20 {
            return Err(OpsError::OutOfRange);
        }
        if src.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(src.len() as u64)
            .ok_or(OpsError::OutOfRange)?;
        let mut blocks = Vec::new();
        let mut done = 0;
        while done < src.len() {
            let pos = offset + done as u64;
            let start = (pos % BLOCK) as usize;
            let take = (src.len() - done).min(BLOCK as usize - start);
            let key = data_key(id, pos / BLOCK);
            let data = &src[done..done + take];
            let block = if take == BLOCK as usize {
                data.to_vec()
            } else {
                let visible = (n.size.max(end) - (pos - start as u64)).min(BLOCK) as usize;
                let mut block = vec![0; visible];
                if let Some(v) = self.get(branch(id), &key) {
                    let v = self.block(v)?;
                    block[..v.len()].copy_from_slice(&v);
                } else {
                    self.read_base(id, pos - start as u64, &mut block)?;
                }
                block[start..start + take].copy_from_slice(data);
                block
            };
            blocks.push((key.to_vec(), block));
            done += take;
        }
        let descriptor = prefix(3, id);
        if let Some(v) = self.get(branch(id), &descriptor).filter(|v| v.len() == 16) {
            let mut changed = v.to_vec();
            changed.push(1);
            self.put(branch(id), descriptor.to_vec(), Some(changed));
        }
        for (key, block) in blocks {
            self.put_block(branch(id), key, Some(block));
        }
        n.size = n.size.max(end);
        n.times.written = now();
        n.times.changed = n.times.written;
        self.save_info(&n);
        Ok(done)
    }
    pub fn resize(&mut self, id: u64, len: u64) -> OpsResult<()> {
        let mut n = self.info(id)?;
        if n.kind != Kind::File {
            return Err(OpsError::IsADirectory);
        }
        let b = branch(id);
        if len < n.size {
            // Resolve the only fallible data read before changing the descriptor.
            let mut tail = None;
            if len % BLOCK != 0 {
                let k = data_key(id, len / BLOCK);
                if let Some(edge) = self.get(b, &k) {
                    let mut v = self.block(edge)?.to_vec();
                    v.truncate((len % BLOCK) as usize);
                    tail = Some((k.to_vec(), v));
                }
            }
            let key = prefix(3, id);
            if let Some(v) = self.get(b, &key) {
                let mut value = v.to_vec();
                let bound = len.min(crate::pages::number(&v[8..16]));
                value[8..16].copy_from_slice(&bound.to_be_bytes());
                self.put(b, key.to_vec(), (bound > 0).then_some(value));
            }
            let mut keys = vec![];
            self.scan(b, &prefix(2, id), |k, _| {
                if u64::from_be_bytes(k[5..].try_into().unwrap()) >= len.div_ceil(BLOCK) {
                    keys.push(k.to_vec());
                }
            });
            for k in keys {
                self.put_block(b, k, None);
            }
            if let Some((k, v)) = tail {
                self.put_block(b, k, Some(v));
            }
        }
        n.size = len;
        n.times.written = now();
        n.times.changed = n.times.written;
        self.save_info(&n);
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sparse_and_truncate() {
        for page in [4096, 8192] {
            let mut t = Tree::new(page);
            let root = identity(1, 0);
            let id = t.create(root, b"Hello", Kind::File).unwrap().file_id;
            t.write_at(id, 4094, &[5; 12000]).unwrap();
            let b = t.fork(1, b"copy");
            let other = t.child(identity(b, 0), b"HELLO").unwrap().0;
            assert_ne!(id, other);
            t.resize(id, 4097).unwrap();
            t.resize(id, 16094).unwrap();
            t.write_at(other, 4095, &[9; 3]).unwrap();
            let mut buf = vec![1; 16094];
            assert_eq!(t.read_at(id, 0, &mut buf).unwrap(), buf.len());
            assert!(buf[..4094].iter().all(|&b| b == 0));
            assert_eq!(&buf[4094..4097], &[5; 3]);
            assert!(buf[4097..].iter().all(|&b| b == 0));
            t.read_at(other, 0, &mut buf).unwrap();
            assert_eq!(&buf[4094..4100], &[5, 9, 9, 9, 5, 5]);
            t.remove_file(root, b"HELLO", id).unwrap();
            assert!(t.info(id).is_err());
            assert_ne!(t.create(root, b"hello", Kind::File).unwrap().file_id, id);
            t.collect(usize::MAX);
            t.check();
            assert_eq!(t.read_at(other, 0, &mut buf).unwrap(), 16094);
        }
    }
    #[test]
    fn simultaneous_writes_and_forks() {
        use std::sync::{Arc, Barrier, RwLock};
        let mut t = Tree::new(8192);
        let id = t
            .create(identity(1, 0), b"open", Kind::File)
            .unwrap()
            .file_id;
        t.write_at(id, 0, &[0; 16384]).unwrap();
        let t = Arc::new(RwLock::new(t));
        let barrier = Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 1..=100 {
                    barrier.wait();
                    t.write().unwrap().write_at(id, 0, &[i; 16384]).unwrap();
                }
            });
            for i in 1..=100 {
                barrier.wait();
                let b = t.write().unwrap().fork(1, format!("b{i}").as_bytes());
                let mut v = [0; 16384];
                t.read()
                    .unwrap()
                    .read_at(identity(b, id as u32), 0, &mut v)
                    .unwrap();
                assert!(v[0] == i || v[0] == i - 1);
                assert!(v.iter().all(|&x| x == v[0]));
            }
        });
        t.read().unwrap().check();
    }
}
