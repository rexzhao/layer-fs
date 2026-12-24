//! Fixed 4 KiB slots outside the WAL. Each leaf edge holds slot, length and
//! BLAKE3. Slots are immutable until the last physical edge is durably gone.
use crate::pages::{number, Page, Tree};
use fs_dedup::parallel_io::ParallelFile;
use fs_winfsp::ops::{OpsError, OpsResult};
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex},
};
const CACHE: usize = 2048;
const BLOCK: usize = 4096;
pub const WATERMARK: usize = 640;
pub type Blocks = HashMap<u64, Arc<[u8]>>;

#[derive(Default)]
struct Cache {
    bytes: Blocks,
    fifo: VecDeque<u64>,
    misses: u64,
}
impl Cache {
    fn insert(&mut self, id: u64, data: Arc<[u8]>) {
        if self.bytes.insert(id, data).is_none() {
            self.fifo.push_back(id);
            if self.fifo.len() > CACHE {
                self.bytes.remove(&self.fifo.pop_front().unwrap());
            }
        }
    }
}
#[derive(Default)]
struct Slots {
    free: Vec<u64>,
    next: u64,
}
#[derive(Default)]
pub struct Payloads {
    file: Option<ParallelFile>,
    slots: Mutex<Slots>,
    cache: Mutex<Cache>,
    pub reuse: std::sync::RwLock<()>,
}
impl Payloads {
    pub fn open(path: &Path, new: bool) -> std::io::Result<Self> {
        let path = path.with_extension("blocks");
        if new {
            std::fs::File::create_new(&path)?;
        }
        let file = ParallelFile::open_existing_rw(&path)?;
        Ok(Self {
            file: Some(file),
            ..Self::default()
        })
    }
    fn reserve(&self) -> u64 {
        let mut s = self.slots.lock().unwrap();
        if let Some(id) = s.free.pop() {
            return id;
        }
        let id = s.next;
        s.next += 1;
        id
    }
    pub fn write(&self, blocks: &Blocks) -> std::io::Result<()> {
        if blocks.is_empty() {
            return Ok(());
        }
        let file = self.file.as_ref().unwrap();
        let mut slots: Vec<_> = blocks.iter().collect();
        slots.sort_unstable_by_key(|e| *e.0);
        let mut start = 0;
        let mut buf = Vec::with_capacity(256 * 1024);
        for (&id, v) in slots {
            let pos = id * BLOCK as u64;
            if !buf.is_empty() && (start + buf.len() as u64 != pos || buf.len() == 256 * 1024) {
                file.write_all_at(start, &buf)?;
                buf.clear();
            }
            if buf.is_empty() {
                start = pos;
            }
            let end = buf.len() + BLOCK;
            buf.extend_from_slice(v);
            buf.resize(end, 0);
        }
        file.write_all_at(start, &buf)?;
        file.sync_data()
    }
    pub fn committed(&self, blocks: &Blocks, retired: &mut Vec<u64>) {
        let mut c = self.cache.lock().unwrap();
        for (&id, v) in blocks {
            c.insert(id, v.clone());
        }
        drop(c);
        if !retired.is_empty() {
            let _guard = self.reuse.write().unwrap();
            self.slots.lock().unwrap().free.append(retired);
        }
    }
    pub fn stats(&self) -> (usize, u64) {
        let c = self.cache.lock().unwrap();
        (c.bytes.len(), c.misses)
    }
    pub fn load(&self, id: u64, v: &[u8]) -> OpsResult<Arc<[u8]>> {
        if let Some(v) = self.cache.lock().unwrap().bytes.get(&id) {
            return Ok(v.clone());
        }
        let mut data = vec![0; u16::from_be_bytes(v[8..10].try_into().unwrap()) as usize];
        self.file
            .as_ref()
            .unwrap()
            .read_exact_at(id * BLOCK as u64, &mut data)
            .map_err(|e| OpsError::InvalidRecord(e.to_string()))?;
        if blake3::hash(&data).as_bytes() != &v[10..] {
            return Err(OpsError::InvalidRecord(format!("bad payload {id}")));
        }
        let data: Arc<[u8]> = data.into();
        let mut c = self.cache.lock().unwrap();
        c.misses += 1;
        c.insert(id, data.clone());
        Ok(data)
    }
}
impl Page {
    pub fn slots(&self) -> impl Iterator<Item = u64> + '_ {
        self.rows
            .iter()
            .filter(|(k, _)| self.level == 0 && k.len() == 13 && k[0] == 2)
            .map(|(_, v)| number(&v[..8]))
    }
}
impl Tree {
    pub fn rebuild_slots(&mut self) -> crate::Result {
        let next = self.payloads.file.as_ref().unwrap().len()? / BLOCK as u64;
        for p in self.pages.values() {
            for slot in p.slots() {
                if slot >= next {
                    return Err("missing payload slot".into());
                }
                *self.refs.entry(slot).or_default() += 1;
            }
        }
        // Unpublished tail slots (including interrupted writes) are reusable.
        let free = (0..next)
            .rev()
            .filter(|s| !self.refs.contains_key(s))
            .collect();
        *self.payloads.slots.lock().unwrap() = Slots { free, next };
        Ok(())
    }
    pub fn release(&mut self, slot: u64) {
        let n = self.refs.get_mut(&slot).unwrap();
        *n -= 1;
        if *n == 0 {
            self.refs.remove(&slot);
            if self.staged.remove(&slot).is_some() {
                // Never detached or published. Even a single hot block must not
                // grow the free list or the data file until the next Flush.
                self.payloads.slots.lock().unwrap().free.push(slot);
            } else {
                self.retired.push(slot);
            }
        }
    }
    pub fn block(&self, v: &[u8]) -> OpsResult<Arc<[u8]>> {
        let id = number(&v[..8]);
        if let Some(data) = self.staged.get(&id).or_else(|| self.flying.get(&id)) {
            return Ok(data.clone());
        }
        self.payloads.load(id, v)
    }
    pub fn put_block(&mut self, b: u32, key: Vec<u8>, data: Option<Vec<u8>>) {
        let old = self.get(b, &key).map(|v| number(&v[..8]));
        let edge = data.map(|v| {
            let id = self.payloads.reserve();
            assert!(self.refs.insert(id, 1).is_none());
            let mut edge = Vec::with_capacity(42);
            edge.extend(id.to_be_bytes());
            edge.extend((v.len() as u16).to_be_bytes());
            edge.extend(blake3::hash(&v).as_bytes());
            self.staged.insert(id, v.into());
            edge
        });
        if !edge
            .as_ref()
            .is_some_and(|v| old.is_some() && self.overwrite(b, &key, v))
        {
            self.put(b, key, edge);
        }
        if let Some(id) = old {
            self.release(id);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use fs_winfsp::ops::Kind;
    #[test]
    fn repeated_unpublished_overwrites_reuse_slots() {
        let mut t = Tree::new(8192);
        let h = t
            .create(crate::files::identity(1, 0), b"hot", Kind::File)
            .unwrap()
            .file_id;
        for i in 0..10000 {
            t.write_at(h, 0, &[i as u8; 4096]).unwrap();
        }
        assert_eq!(t.payloads.slots.lock().unwrap().next, 2);
        assert!(t.retired.is_empty());
        assert_eq!(t.staged.len(), 1);
        t.check();
    }
}
