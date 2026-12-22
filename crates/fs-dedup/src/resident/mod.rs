//! Compact v2 metadata for live mounts and the quiescent read-only comparison.
mod content;
mod live;
mod names;
mod pages;
mod reader;
mod tree;
use self::pages::Table;
use crate::{
    meta::{
        self, ChunkRef, KIND_DIR, KIND_FILE, MANIFEST_ENTRY_BYTES, STORAGE_CHUNKS, STORAGE_OVERLAY,
    },
    pack::ChunkLoc,
    Codec, DedupStore, Error, Result,
};
pub(crate) use live::{ChunkSpans, LiveIndex};
pub use live::ResidentStats;
pub use reader::ReadOnlyBackend;
use rusqlite::Connection;
use std::{path::Path, time::Instant};
use tree::Tree;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MetaMode {
    #[default]
    Sqlite,
    Resident,
}

impl std::str::FromStr for MetaMode {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "sqlite" => Ok(Self::Sqlite),
            "resident" => Ok(Self::Resident),
            _ => Err(format!(
                "invalid --meta-mode {s:?}, expected sqlite or resident"
            )),
        }
    }
}

fn invalid(reason: &str) -> Error {
    Error::Corrupt(reason.into())
}

fn positive_or_zero(n: i64) -> Result<u64> {
    u64::try_from(n).map_err(|_| invalid("negative ID, size, offset or refcount"))
}

#[derive(Debug)]
#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
pub struct Chunk {
    pub hash: [u8; 32],
    pub location: ChunkLoc,
    pub refcount: u64,
    pub corrupt: bool,
}

#[derive(Debug)]
#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
pub struct Inode {
    pub size: u64,
    pub created_ns: i64,
    pub accessed_ns: i64,
    pub written_ns: i64,
    pub changed_ns: i64,
    pub attributes: u32,
    pub chunk_count: u32,
    pub kind: u8,
    pub storage_mode: u8,
    pub pinned_overlay: bool,
    // Single chunk ID, or byte offset into the validated manifest arena.
    payload: u64,
    extra: u32,
}

const _: () = assert!(size_of::<Inode>() <= 64);

#[derive(Debug, PartialEq)]
#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
pub struct Extra {
    pub dirty_since_ns: i64,
    pub import_epoch: i64,
}

/// Byte counts cover the capacities owned by the snapshot, excluding SQLite,
/// allocator overhead and transient sorting / validation buffers.
#[derive(Default, serde::Serialize)]
#[cfg_attr(feature = "bench-snapshot", derive(serde::Deserialize))]
pub struct Metrics {
    pub chunks: usize,
    pub inodes: usize,
    pub chunk_bytes: usize,
    pub inode_bytes: usize,
    pub manifest_bytes: usize,
    pub chunk_ms: f64,
    pub inode_ms: f64,
    pub directory_ms: f64,
    pub directory_rows_ms: f64,
    pub directory_order_ms: f64,
    pub dentries: usize,
    pub directory_bytes: usize,
    pub name_bytes: usize,
    pub max_inode: u64,
    /// Parent inode ID, not a count.
    pub widest_dir: u64,
    pub widest_entries: usize,
}

const STRIDE: usize = 64;
type Offsets = std::collections::HashMap<u64, Vec<u64>>;
#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
pub struct ResidentIndex {
    offsets: Offsets,
    pub workspace: u64,
    inodes: Table<Inode>,
    chunks: Table<Chunk>,
    extra: Vec<Extra>,
    manifests: Vec<u8>,
    tree: Tree,
    metrics: Metrics,
}

// Mapped scans visit pages in table order, often far apart on disk. Sample
// 32 KiB first: if all probes are fast, avoid rereading an already hot file.
#[cfg(windows)]
fn prefetch(path: &Path, size: u64, done: &std::sync::atomic::AtomicBool) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::atomic::Ordering;
    let mut file = std::fs::File::open(path)?;
    let limit = size.min(2 << 30);
    let start = Instant::now();
    let mut sample = [0; 4096];
    for i in 1..=8 {
        file.seek(SeekFrom::Start(limit / 9 / 4096 * i * 4096))?;
        file.read_exact(&mut sample)?;
        if start.elapsed() >= std::time::Duration::from_micros(250) {
            file.rewind()?;
            let mut reader = file.take(limit);
            let mut buffer = vec![0; 1 << 20];
            while !done.load(Ordering::Relaxed) && reader.read(&mut buffer)? != 0 {}
            break;
        }
    }
    Ok(())
}

impl ResidentIndex {
    /// Load the workspace namespace and the shared chunk table in one read
    /// transaction. This does not run recovery, pin packs or validate their contents.
    pub fn load(root: &Path, workspace: &str) -> Result<Self> {
        DedupStore::read_config(root)?;
        let path = root.join(meta::META_FILE);
        let mut db = meta::open_readonly_meta_connection(&path)?;
        #[cfg(windows)]
        const MIN_PREFETCH: u64 = 64 << 20;
        #[cfg(windows)]
        if let Ok(size @ MIN_PREFETCH..) = std::fs::metadata(&path).map(|m| m.len()) {
            use std::sync::atomic::{AtomicBool, Ordering};
            let done = AtomicBool::new(false);
            return std::thread::scope(|scope| {
                // Failure only loses a cache hint. SQLite is the sole source of data.
                let _reader = std::thread::Builder::new()
                    .spawn_scoped(scope, || prefetch(&path, size, &done));
                let index = Self::load_from_db(&mut db, workspace);
                done.store(true, Ordering::Relaxed);
                index
            });
        }
        Self::load_from_db(&mut db, workspace)
    }

    fn load_from_db(db: &mut Connection, workspace: &str) -> Result<Self> {
        let tx = db.transaction()?;
        let ws = meta::find_workspace_id(&tx, workspace)?;
        let mut metrics = Metrics::default();
        let start = Instant::now();
        let chunks = load_chunks(&tx)?;
        metrics.chunk_ms = start.elapsed().as_secs_f64() * 1000.;
        metrics.chunks = chunks.len;
        metrics.chunk_bytes = chunks.bytes();
        let start = Instant::now();
        let mut extra = Vec::new();
        let mut manifests = Vec::new();
        let mut offsets = Offsets::new();
        let inodes = load_inodes(
            &tx,
            ws as i64,
            &chunks,
            &mut extra,
            &mut manifests,
            &mut offsets,
        )?;
        metrics.inode_ms = start.elapsed().as_secs_f64() * 1000.;
        metrics.inodes = inodes.len;
        metrics.inode_bytes = inodes.bytes() + extra.capacity() * size_of::<Extra>();
        metrics.manifest_bytes = manifests.capacity()
            + offsets.capacity() * size_of::<(u64, Vec<u64>)>()
            + offsets
                .values()
                .map(|v| v.capacity() * size_of::<u64>())
                .sum::<usize>();
        if inodes
            .get(meta::ROOT_INODE)
            .is_none_or(|i| i.kind != KIND_DIR)
        {
            return Err(invalid("missing directory root"));
        }
        let t = Instant::now();
        let tree = Tree::load(&tx, ws as i64, &inodes, &mut metrics)?;
        metrics.directory_ms = t.elapsed().as_secs_f64() * 1000.;
        tx.commit()?;
        Ok(Self {
            workspace: ws,
            offsets,
            inodes,
            chunks,
            extra,
            manifests,
            tree,
            metrics,
        })
    }

    pub fn lookup(&self, parent: u64, name: &[u8]) -> Option<(u64, &[u8])> {
        self.tree.lookup(parent, name)
    }

    /// Children only. Dot entries and pagination belong to the mount adapter.
    pub fn list(&self, parent: u64) -> Option<impl ExactSizeIterator<Item = (u64, &[u8])>> {
        (self.inode(parent)?.kind == KIND_DIR).then(|| self.tree.list(parent, false))
    }

    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }
    pub fn inode(&self, id: u64) -> Option<&Inode> {
        self.inodes.get(id)
    }
    pub fn extra(&self, id: u64) -> Option<&Extra> {
        Some(&self.extra[self.inode(id)?.extra as usize])
    }
    pub fn chunk(&self, id: i64) -> Option<&Chunk> {
        self.chunks.get(u64::try_from(id).ok()?)
    }

    pub fn manifest(&self, id: u64) -> Option<impl ExactSizeIterator<Item = ChunkRef> + '_> {
        let i = self.inode(id)?;
        Some((0..i.chunk_count).map(move |k| {
            if i.chunk_count == 1 {
                ChunkRef {
                    id: i.payload as i64,
                    raw_len: i.size as u32,
                }
            } else {
                let off = i.payload as usize + k as usize * MANIFEST_ENTRY_BYTES;
                ChunkRef::decode(&self.manifests[off..off + MANIFEST_ENTRY_BYTES])
                    .expect("validated at load")
            }
        }))
    }
}

fn load_chunks(db: &Connection) -> Result<Table<Chunk>> {
    let mut stmt = db.prepare(
        "SELECT chunk_id,hash,pack_id,offset,raw_len,stored_len,codec,refcount,corrupt
         FROM chunks ORDER BY chunk_id",
    )?;
    let mut rows = stmt.query([])?;
    Table::load(|| {
        let Some(r) = rows.next()? else {
            return Ok(None);
        };
        let id = positive_or_zero(r.get(0)?)?;
        let location = ChunkLoc {
            pack_id: positive_or_zero(r.get(2)?)?,
            offset: positive_or_zero(r.get(3)?)?,
            raw_len: r.get(4)?,
            stored_len: r.get(5)?,
            codec: Codec::from_u8(r.get(6)?)?,
        };
        if id == 0 || location.raw_len == 0 || location.stored_len == 0 {
            return Err(invalid("invalid chunk record"));
        }
        Ok(Some((
            id,
            Chunk {
                hash: r.get(1)?,
                location,
                refcount: positive_or_zero(r.get(7)?)?,
                corrupt: r.get(8)?,
            },
        )))
    })
}

fn load_inodes(
    db: &Connection,
    ws: i64,
    chunks: &Table<Chunk>,
    extra: &mut Vec<Extra>,
    manifests: &mut Vec<u8>,
    offsets: &mut Offsets,
) -> Result<Table<Inode>> {
    let mut stmt = db.prepare(
        "SELECT inode_id,kind,size,attributes,created_ns,accessed_ns,written_ns,changed_ns,
        storage_mode,inline_chunk_id,chunk_count,dirty_since_ns,pinned_overlay,import_epoch
        FROM inodes WHERE ws_id=? ORDER BY inode_id",
    )?;
    let mut rows = stmt.query([ws])?;
    // Merge two ordered streams so only multi-chunk files need a manifest row.
    let mut multi =
        db.prepare("SELECT inode_id,entries FROM inode_manifests WHERE ws_id=? ORDER BY inode_id")?;
    let mut blobs = multi.query([ws])?;
    let inodes = Table::load(|| {
        let Some(r) = rows.next()? else {
            return Ok(None);
        };
        let id = positive_or_zero(r.get(0)?)?;
        let kind = r.get(1)?;
        let size = positive_or_zero(r.get(2)?)?;
        let storage_mode = r.get(8)?;
        let inline: i64 = r.get(9)?;
        let count: u32 = r.get(10)?;
        let mut payload = 0;
        let expected = if kind == KIND_FILE && storage_mode == STORAGE_CHUNKS {
            size
        } else {
            0
        };
        if !matches!(kind, KIND_FILE | KIND_DIR)
            || !matches!(storage_mode, STORAGE_CHUNKS | STORAGE_OVERLAY)
            || (kind == KIND_DIR && (size != 0 || storage_mode != STORAGE_CHUNKS))
            || (count == 0) != (expected == 0)
            || (count != 1 && inline != 0)
        {
            return Err(invalid("invalid inode layout"));
        }
        if count == 1 {
            let chunk = chunks
                .get(positive_or_zero(inline)?)
                .ok_or_else(|| invalid("missing inline chunk"))?;
            if u64::from(chunk.location.raw_len) != size {
                return Err(invalid("inline size mismatch"));
            }
            payload = inline as u64;
        } else if count > 1 {
            let m = blobs
                .next()?
                .ok_or_else(|| invalid("missing multi-chunk manifest"))?;
            let blob = m
                .get_ref(1)?
                .as_blob()
                .map_err(|_| invalid("invalid manifest type"))?;
            if m.get::<_, i64>(0)? != id as i64
                || blob.len() as u64 != u64::from(count) * MANIFEST_ENTRY_BYTES as u64
            {
                return Err(invalid("manifest key or count mismatch"));
            }
            let mut total = 0u64;
            for (pos, bytes) in blob.chunks_exact(MANIFEST_ENTRY_BYTES).enumerate() {
                if pos != 0 && pos % STRIDE == 0 {
                    offsets.entry(id).or_default().push(total);
                }
                let e = ChunkRef::decode(bytes)?;
                if chunks
                    .get(e.id as u64)
                    .is_none_or(|c| c.location.raw_len != e.raw_len)
                {
                    return Err(invalid("missing chunk or length mismatch"));
                }
                total += u64::from(e.raw_len);
            }
            if total != size {
                return Err(invalid("multi-chunk size mismatch"));
            }
            payload = manifests.len() as u64;
            manifests.extend_from_slice(blob);
        }
        // Consecutive inodes in an import commonly share both cold fields.
        let attrs = Extra {
            dirty_since_ns: r.get(11)?,
            import_epoch: r.get(13)?,
        };
        if extra.last() != Some(&attrs) {
            extra.push(attrs);
        }
        Ok(Some((
            id,
            Inode {
                kind,
                size,
                attributes: r.get(3)?,
                created_ns: r.get(4)?,
                accessed_ns: r.get(5)?,
                written_ns: r.get(6)?,
                changed_ns: r.get(7)?,
                storage_mode,
                chunk_count: count,
                pinned_overlay: r.get(12)?,
                payload,
                extra: u32::try_from(extra.len() - 1)
                    .map_err(|_| invalid("too many inode attributes"))?,
            },
        )))
    })?;
    if blobs.next()?.is_some() {
        return Err(invalid("orphan manifest"));
    }
    Ok(inodes)
}
