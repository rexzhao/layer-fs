use super::{ResidentIndex, STRIDE};
use crate::{
    meta::STORAGE_OVERLAY, overlay::OverlayStore, pack::PackStore, parallel_io::ParallelFile,
    slab::WorkspaceSlab, DedupStore, Error, Result,
};
use std::path::Path;

pub(super) struct Content {
    packs: PackStore,
    overlay: OverlayStore,
    slab: WorkspaceSlab,
}

impl Content {
    pub fn open(root: &Path, ws: u64, cache: usize) -> Result<Self> {
        let cfg = DedupStore::read_config(root)?;
        let packs = PackStore::open(root.join("packs"), cfg.pack_target_bytes, 0, cache)
            .with_verify_reads(cfg.verify_reads);
        let overlay = OverlayStore::new(root.join("overlay"));
        let marker = overlay.clean_marker_path(ws);
        if marker.try_exists()? && std::fs::read(marker)? != b"clean" {
            return Err(Error::InvalidInput(
                "dirty overlay, recover offline before probing".into(),
            ));
        }
        let slab = WorkspaceSlab::inspect(overlay.workspace_dir(ws))?;
        Ok(Self {
            packs,
            overlay,
            slab,
        })
    }

    pub fn read(
        &self,
        index: &ResidentIndex,
        id: u64,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize> {
        let node = index
            .inode(id)
            .ok_or_else(|| Error::NotFound("missing inode".into()))?;
        let len = node.size.saturating_sub(offset).min(dst.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let dst = &mut dst[..len];
        if node.storage_mode == STORAGE_OVERLAY {
            if let Some(n) = self.slab.read_into(id, None, offset, dst)? {
                if n != len {
                    return Err(Error::Corrupt("short slab read".into()));
                }
            } else {
                let path = self.overlay.file_path(index.workspace, id);
                ParallelFile::open_read(&path)?.read_exact_at(offset, dst)?;
            }
            return Ok(len);
        }
        let mode = self.packs.read_mode(id, node.size, offset, len);
        let mut done = 0;
        for (entry, within) in index.slices(id, node, offset) {
            let chunk = index.chunk(entry.id).unwrap(); // validated by load_inodes
            if chunk.corrupt {
                return Err(Error::Corrupt("chunk marked corrupt".into()));
            }
            let take = (len - done).min(entry.raw_len as usize - within as usize);
            self.packs.read_slice(
                &chunk.hash,
                chunk.location,
                within as usize,
                &mut dst[done..done + take],
                mode,
            )?;
            done += take;
            if done == len {
                return Ok(done);
            }
        }
        Err(Error::Corrupt("incomplete manifest".into()))
    }
}

impl ResidentIndex {
    pub(super) fn slices(
        &self,
        id: u64,
        node: &super::Inode,
        offset: u64,
    ) -> impl Iterator<Item = (crate::meta::ChunkRef, u64)> + '_ {
        // Jump to the preceding 64-chunk boundary for positional reads on long manifests.
        let (start, mut cursor) = if node.chunk_count as usize > STRIDE {
            let offsets = &self.offsets[&id];
            let n = offsets.partition_point(|&b| b <= offset);
            (n * STRIDE, if n == 0 { 0 } else { offsets[n - 1] })
        } else {
            (0, 0)
        };
        self.manifest(id)
            .unwrap()
            .skip(start)
            .filter_map(move |entry| {
                let within = offset.saturating_sub(cursor);
                cursor += u64::from(entry.raw_len);
                if cursor <= offset {
                    return None;
                }
                Some((entry, within))
            })
    }
}
