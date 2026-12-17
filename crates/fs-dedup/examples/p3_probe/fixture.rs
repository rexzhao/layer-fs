//! Deterministic v2 store with real pack records. Only runs on a new directory.
use fs_dedup::{pack, Codec, DedupStore, StoreConfig};
use fs_semantics::name::fold_bytes;
use rusqlite::params;
use std::{fs, path::Path, time::Instant};

const HEADS: usize = 128;
const HEAD_BYTES: u32 = 65536;
const TAIL_BYTES: u32 = 128;
pub const WIDE: usize = 102546;

// Leave ~19% holes, as well as exercising non-contiguous IDs.
fn inode(n: usize) -> i64 {
    (n + n * 19 / 81) as i64
}

pub fn generate(root: &Path, files: usize) -> Result<(), Box<dyn std::error::Error>> {
    generate_wide(root, files, WIDE.min(files / 2))
}

pub fn generate_wide(
    root: &Path,
    files: usize,
    wide: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    if !(4096..=20_000_000).contains(&files) || wide == 0 || wide > files / 2 {
        return Err("expected 4096..=20000000 files".into());
    }
    fs::create_dir(root)?;
    let start = Instant::now();
    let store = DedupStore::init(root, StoreConfig::default())?;
    let ws = store.create_workspace("main")? as i64;
    let dirs = 1 + (files - wide).div_ceil(48);
    let tails = files * 324 / 1000;
    let mut refs = vec![0i64; HEADS + tails];
    let mut db = store.open_conn()?;
    let tx = db.transaction()?;
    {
        let mut add_inode = tx.prepare(
            "INSERT INTO inodes VALUES(?1,?2,?3,?4,?5,1001,1002,1003,1004,0,?6,?7,0,0,42)",
        )?;
        let mut add_entry = tx.prepare("INSERT INTO dentries VALUES(?,?,?,case_mask(?),?,?)")?;
        let mut manifest = tx.prepare("INSERT INTO inode_manifests VALUES(?,?,?)")?;
        let mut blob = Vec::with_capacity(84);
        for n in 1..=dirs + files {
            let id = inode(n);
            let (parent, name, kind, size, inline, count) = if n <= dirs {
                let parent = if n <= 65 { 0 } else { 2 + (n - 66) / 64 };
                (parent, format!("Dir_{n:08}"), 2, 0, 0, 0)
            } else {
                let i = n - dirs - 1;
                let parent = if i < wide { 1 } else { 2 + (i - wide) / 48 };
                let tail = HEADS + i % tails;
                refs[tail] += 1;
                let heads = if i % 16 == 0 { 5 + (i / 16) % 2 } else { 0 };
                let mut inline = (tail + 1) as i64;
                if heads != 0 {
                    blob.clear();
                    for k in 0..heads {
                        let h = (i / 16 + k) % HEADS;
                        refs[h] += 1;
                        blob.extend_from_slice(&((h + 1) as i64).to_le_bytes());
                        blob.extend_from_slice(&HEAD_BYTES.to_le_bytes());
                    }
                    blob.extend_from_slice(&inline.to_le_bytes());
                    blob.extend_from_slice(&TAIL_BYTES.to_le_bytes());
                    manifest.execute(params![ws, id, &blob])?;
                    inline = 0;
                }
                let size = heads as u32 * HEAD_BYTES + TAIL_BYTES;
                let name = if i % 19 == 0 {
                    format!("资源_{i:010}_MixedCase.asset")
                } else {
                    format!("GameObject_{i:010}.prefab.meta")
                };
                (parent, name, 1, size, inline, (heads + 1) as i64)
            };
            add_inode.execute(params![ws, id, kind, size, id % 16, inline, count])?;
            add_entry.execute(params![
                ws,
                inode(parent),
                fold_bytes(name.as_bytes()),
                name.as_bytes(),
                id,
                kind
            ])?;
            if n % 1_000_000 == 0 {
                eprintln!("{n} inodes in {:.2}s", start.elapsed().as_secs_f64());
            }
        }
    }
    tx.execute(
        "UPDATE workspaces SET next_inode=? WHERE ws_id=?",
        params![inode(files + dirs + 1), ws],
    )?;
    let mut writer = pack::PackWriter::new(root.join("packs"), pack::DEFAULT_PACK_TARGET_BYTES, 1);
    {
        let mut stmt = tx.prepare("INSERT INTO chunks VALUES(?,?,?,?,?,?,?,?,0)")?;
        let mut raw = vec![0; HEAD_BYTES as usize];
        for (index, count) in refs.iter().enumerate() {
            assert!(*count > 0);
            if index == HEADS {
                raw.truncate(TAIL_BYTES as usize);
            }
            let id = (index + 1) as i64;
            raw[..8].copy_from_slice(&id.to_le_bytes());
            let hash = *blake3::hash(&raw).as_bytes();
            let loc = writer.append(&hash, Codec::None, raw.len() as u32, &raw)?;
            stmt.execute(params![
                id,
                hash,
                loc.pack_id as i64,
                loc.offset as i64,
                loc.raw_len,
                loc.stored_len,
                loc.codec as u8,
                count
            ])?;
        }
    }
    writer.seal_active()?;
    for (id, size, sealed) in writer.take_pack_updates() {
        tx.execute(
            "INSERT INTO packs VALUES(?,?,?,0,?)",
            params![
                id as i64,
                size as i64,
                (size - pack::PACK_HEADER_BYTES) as i64,
                sealed
            ],
        )?;
    }
    tx.commit()?;
    drop(db);
    drop(store);
    DedupStore::verify_stats_readonly(root)?;
    let stats = DedupStore::read_stats_readonly(root)?;
    assert_eq!(stats.total_files, files as u64);
    println!("{}", serde_json::to_string(&stats)?);
    Ok(())
}
