//! Independent second scan for an offline, quiescent fixture. Compare the v2
//! projection (including synthesized inline manifests) with every loaded record.
use super::Result;
use fs_dedup::{
    meta::{self, ChunkRef},
    resident::ResidentIndex,
};
use rusqlite::Connection;

pub fn verify(db: &Connection, index: &ResidentIndex) -> Result<()> {
    let ws = index.workspace as i64;
    let mut q = db.prepare(
        "SELECT chunk_id,hash,pack_id,offset,raw_len,stored_len,codec,refcount,corrupt FROM chunks",
    )?;
    let mut rows = q.query([])?;
    let mut chunks = 0;
    while let Some(r) = rows.next()? {
        let id = r.get::<_, i64>(0)?;
        let c = index.chunk(id).ok_or("missing chunk")?;
        let loc = c.location;
        assert_eq!(c.hash, r.get::<_, [u8; 32]>(1)?, "hash for chunk {id}");
        let nums = [
            loc.pack_id as i64,
            loc.offset as i64,
            loc.raw_len as i64,
            loc.stored_len as i64,
            loc.codec as i64,
            c.refcount as i64,
            c.corrupt as i64,
        ];
        for (k, v) in nums.iter().enumerate() {
            assert_eq!(*v, r.get::<_, i64>(k + 2)?, "chunk {id} column {}", k + 2);
        }
        chunks += 1;
    }
    assert_eq!(chunks, index.metrics().chunks);
    let mut q=db.prepare("SELECT inode_id,kind,size,attributes,created_ns,accessed_ns,written_ns,changed_ns,
        storage_mode,inline_chunk_id,chunk_count,dirty_since_ns,pinned_overlay,import_epoch,manifest FROM inode_payloads WHERE ws_id=?")?;
    let mut rows = q.query([ws])?;
    let mut inodes = 0;
    let mut refs = 0u64;
    while let Some(r) = rows.next()? {
        let id = r.get::<_, i64>(0)? as u64;
        let i = index.inode(id).ok_or("missing inode")?;
        let e = index.extra(id).unwrap();
        let manifest = index.manifest(id).unwrap();
        let inline = if i.chunk_count == 1 {
            index.manifest(id).unwrap().next().unwrap().id
        } else {
            0
        };
        let nums = [
            i.kind as i64,
            i.size as i64,
            i.attributes as i64,
            i.created_ns,
            i.accessed_ns,
            i.written_ns,
            i.changed_ns,
            i.storage_mode as i64,
            inline,
            i.chunk_count as i64,
            e.dirty_since_ns,
            i.pinned_overlay as i64,
            e.import_epoch,
        ];
        for (k, v) in nums.iter().enumerate() {
            assert_eq!(*v, r.get::<_, i64>(k + 1)?, "inode {id} column {}", k + 1);
        }
        let bytes = r.get_ref(14)?.as_blob()?;
        assert_eq!(bytes.len(), manifest.len() * meta::MANIFEST_ENTRY_BYTES);
        for (item, b) in manifest.zip(bytes.chunks_exact(12)) {
            let expected = ChunkRef {
                id: i64::from_le_bytes(b[..8].try_into()?),
                raw_len: u32::from_le_bytes(b[8..].try_into()?),
            };
            assert_eq!(item, expected, "inode {id}");
            refs += 1;
        }
        inodes += 1;
    }
    assert_eq!(inodes, index.metrics().inodes);
    let dentries = directories(db, index)?;
    println!(
        "{}",
        serde_json::json!({"verified_dentries":dentries,"verified_inodes":inodes,"verified_refs":refs,"verified_chunks":chunks})
    );
    Ok(())
}

fn directories(db: &Connection, index: &ResidentIndex) -> Result<usize> {
    let mut q = db.prepare(
        "SELECT parent_id,child_id,kind,folded_name,case_mask,display_name(folded_name,case_mask)
        FROM dentries WHERE ws_id=? ORDER BY parent_id,folded_name",
    )?;
    let mut rows = q.query([index.workspace as i64])?;
    let mut names = Vec::new();
    let mut parent = 0;
    let mut count = 0;
    while let Some(r) = rows.next()? {
        let p = r.get::<_, i64>(0)? as u64;
        if p != parent {
            check_order(index, parent, &mut names);
            parent = p;
        }
        let child = r.get::<_, i64>(1)? as u64;
        let kind = r.get::<_, u8>(2)?;
        let folded = r.get_ref(3)?.as_blob()?;
        let mask = r.get_ref(4)?.as_blob()?;
        let name: Vec<u8> = r.get(5)?;
        assert_eq!(index.lookup(p, folded), Some((child, name.as_slice())));
        assert_eq!(index.inode(child).unwrap().kind, kind);
        assert_eq!(name.len(), folded.len());
        for (i, &byte) in name.iter().enumerate() {
            assert_eq!(byte.to_ascii_uppercase(), folded[i]);
            assert_eq!(
                byte.is_ascii_lowercase(),
                mask.get(i / 8).is_some_and(|v| v & (1 << (i % 8)) != 0)
            );
        }
        names.push((
            String::from_utf8_lossy(&name).encode_utf16().collect(),
            child,
            name,
        ));
        count += 1;
    }
    check_order(index, parent, &mut names);
    assert_eq!(index.metrics().dentries, count);
    Ok(count)
}

fn check_order(index: &ResidentIndex, parent: u64, names: &mut Vec<(Vec<u16>, u64, Vec<u8>)>) {
    names.sort_unstable();
    let children = index.list(parent).unwrap();
    assert_eq!(children.len(), names.len());
    for ((id, name), (_, expected_id, expected)) in children.zip(names.drain(..)) {
        assert_eq!(id, expected_id);
        assert_eq!(name, expected);
    }
}
