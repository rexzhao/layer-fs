use super::{names::NameCache, reader, Inode, ResidentIndex};
use crate::{meta::KIND_DIR, pack::ChunkLoc};
use fs_winfsp::ops::*;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

// Slots are dense even when the SQLite ID space is sparse. A rollback can cost
// a cache hit, but can never resurrect a stale value. Only remount resets bits.
struct Invalid(Box<[AtomicU64]>);
impl Invalid {
    fn new(n: usize) -> Self {
        Self((0..n.div_ceil(64)).map(|_| AtomicU64::new(0)).collect())
    }
    fn mark(&self, slot: usize) {
        self.0[slot / 64].fetch_or(1 << (slot % 64), Ordering::Release);
    }
    fn valid(&self, slot: usize) -> bool {
        self.0[slot / 64].load(Ordering::Acquire) & (1 << (slot % 64)) == 0
    }
    fn count(&self) -> u64 {
        self.0
            .iter()
            .map(|v| u64::from(v.load(Ordering::Relaxed).count_ones()))
            .sum()
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ResidentStats {
    pub inodes: usize,
    pub chunks: usize,
    pub index_bytes: usize,
    pub name_bytes: usize,
    pub invalid_inodes: u64,
    pub invalid_dirs: u64,
    pub invalid_chunks: u64,
    pub hits: u64,
    pub fallbacks: u64,
    pub load_ms: u64,
}

/// Most reads touch a single chunk. Keep that plan on the stack, spilling
/// only multi-chunk reads to the heap.
pub(crate) type ChunkSpans = smallvec::SmallVec<[([u8; 32], ChunkLoc, usize, usize); 1]>;

pub(crate) struct LiveIndex {
    inodes: Invalid,
    dirs: Invalid,
    chunks: Invalid,
    hits: AtomicU64,
    fallbacks: AtomicU64,
    index: ResidentIndex,
    names: NameCache,
}

impl LiveIndex {
    pub fn new(index: ResidentIndex) -> Self {
        Self {
            inodes: Invalid::new(index.metrics.inodes),
            dirs: Invalid::new(index.metrics.inodes),
            chunks: Invalid::new(index.metrics.chunks),
            hits: AtomicU64::new(0),
            fallbacks: AtomicU64::new(0),
            index,
            names: NameCache::new(128 * 1024 * 1024),
        }
    }
    pub fn stats(&self) -> ResidentStats {
        let m = &self.index.metrics;
        ResidentStats {
            inodes: m.inodes,
            chunks: m.chunks,
            index_bytes: m.chunk_bytes
                + m.inode_bytes
                + m.directory_bytes
                + m.name_bytes
                + m.manifest_bytes
                + 8 * (self.inodes.0.len() + self.dirs.0.len() + self.chunks.0.len()),
            name_bytes: self.names.stats().0,
            invalid_inodes: self.inodes.count(),
            invalid_dirs: self.dirs.count(),
            invalid_chunks: self.chunks.count(),
            hits: self.hits.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
            load_ms: (m.chunk_ms + m.inode_ms + m.directory_ms).round() as u64,
        }
    }
    pub fn invalidate(&self, id: u64) {
        if let Some((slot, _)) = self.index.inodes.indexed(id) {
            self.inodes.mark(slot);
        }
    }

    // TEMP triggers belong only to the mount's single writer. They run before the
    // mutation, including bulk cp/rm and dedup, and never change the v2 schema.
    pub fn attach(self: &Arc<Self>, db: &rusqlite::Connection) -> crate::Result<()> {
        let live = Arc::clone(self);
        db.create_scalar_function(
            "resident_invalidate",
            2,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let id = ctx.get::<i64>(1)? as u64;
                match ctx.get::<u8>(0)? {
                    0 => live.invalidate(id),
                    1 => {
                        if let Some((slot, _)) = live.index.inodes.indexed(id) {
                            live.dirs.mark(slot);
                        }
                    }
                    _ => {
                        if let Some((slot, _)) = live.index.chunks.indexed(id) {
                            live.chunks.mark(slot);
                        }
                    }
                }
                Ok(0)
            },
        )?;
        db.execute_batch(&format!(
            "
CREATE TEMP TRIGGER live_inode_update BEFORE UPDATE ON main.inodes WHEN OLD.ws_id={ws}
BEGIN SELECT resident_invalidate(0,OLD.inode_id); END;
CREATE TEMP TRIGGER live_inode_delete BEFORE DELETE ON main.inodes WHEN OLD.ws_id={ws}
BEGIN SELECT resident_invalidate(0,OLD.inode_id);
      SELECT resident_invalidate(1,OLD.inode_id) WHERE OLD.kind={dir}; END;
CREATE TEMP TRIGGER live_add BEFORE INSERT ON main.dentries WHEN NEW.ws_id={ws}
BEGIN SELECT resident_invalidate(1,NEW.parent_id); END;
CREATE TEMP TRIGGER live_remove BEFORE DELETE ON main.dentries WHEN OLD.ws_id={ws}
BEGIN SELECT resident_invalidate(1,OLD.parent_id); END;
CREATE TEMP TRIGGER live_move BEFORE UPDATE ON main.dentries
BEGIN SELECT resident_invalidate(1,OLD.parent_id) WHERE OLD.ws_id={ws};
      SELECT resident_invalidate(1,NEW.parent_id) WHERE NEW.ws_id={ws}; END;
CREATE TEMP TRIGGER live_chunk_update BEFORE UPDATE OF hash,pack_id,offset,raw_len,stored_len,codec,corrupt ON main.chunks
BEGIN SELECT resident_invalidate(2,OLD.chunk_id); END;
CREATE TEMP TRIGGER live_chunk_delete BEFORE DELETE ON main.chunks
BEGIN SELECT resident_invalidate(2,OLD.chunk_id); END;",
            ws = self.index.workspace,
            dir = KIND_DIR,
        ))?;
        Ok(())
    }
    pub fn inode(&self, id: u64) -> Option<&Inode> {
        let hit = self
            .index
            .inodes
            .indexed(id)
            .filter(|(slot, _)| self.inodes.valid(*slot));
        let counter = if hit.is_some() {
            &self.hits
        } else {
            &self.fallbacks
        };
        counter.fetch_add(1, Ordering::Relaxed);
        hit.map(|(_, i)| i)
    }
    pub fn directory(&self, id: u64) -> bool {
        self.index
            .inodes
            .indexed(id)
            .is_some_and(|(slot, i)| i.kind == KIND_DIR && self.dirs.valid(slot))
    }
    pub fn info(&self, id: u64) -> Option<NodeInfo> {
        Some(reader::node_info(id, self.inode(id)?))
    }
    pub fn lookup(&self, id: u64, name: &[u8]) -> Option<(u64, u8, &[u8])> {
        let (child, stored) = self.index.lookup(id, name)?;
        Some((child, self.index.inode(child)?.kind, stored))
    }
    pub fn children(&self, id: u64) -> impl ExactSizeIterator<Item = (u64, &[u8])> {
        self.index.tree.list(id, true)
    }
    pub fn listing(
        &self,
        id: u64,
        get: impl Fn(u64) -> OpsResult<NodeInfo>,
    ) -> OpsResult<DirListingUtf16> {
        reader::listing(&self.index, &self.names, id, get)
    }
    pub fn first_page(
        &self,
        id: u64,
        out: &mut fs_winfsp::dir_buffer::DirBuffer<'_>,
        get: impl Fn(u64) -> OpsResult<NodeInfo>,
    ) -> OpsResult<Option<bool>> {
        reader::first_page(&self.index, id, out, get)
    }
    pub fn spans(&self, id: u64, node: &Inode, offset: u64, len: usize) -> Option<ChunkSpans> {
        let mut spans = ChunkSpans::new();
        let mut remaining = len;
        for (entry, within) in self.index.slices(id, node, offset) {
            let (slot, chunk) = self.index.chunks.indexed(entry.id as u64)?;
            if !self.chunks.valid(slot) || chunk.corrupt {
                return None;
            }
            let start = within as usize;
            let take = remaining.min(entry.raw_len as usize - start);
            spans.push((chunk.hash, chunk.location, start, start + take));
            remaining -= take;
            if remaining == 0 {
                return Some(spans);
            }
        }
        None
    }
}
