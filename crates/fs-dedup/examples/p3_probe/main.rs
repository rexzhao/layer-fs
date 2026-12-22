//! P3 experiments on explicitly supplied fixtures.
mod mount;
mod walk;
use fs_dedup::resident::MetaMode;
mod compare;
mod fixture;
#[cfg(feature = "bench-snapshot")]
mod snapshot;
mod verify;
use fs_dedup::resident::ResidentIndex;

use fs_dedup::{meta, DedupStore};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;
use std::{path::Path, time::Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const POINTS: u64 = 50_000;

fn probes(max: u64) -> impl Iterator<Item = u64> {
    let mut seed = 9341u64;
    (0..POINTS).map(move |_| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 1) % (max + 1)
    })
}

fn elapsed(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn digest<'a>(items: impl Iterator<Item = (u64, &'a [u8])>) -> String {
    let mut hasher = blake3::Hasher::new();
    for (id, name) in items {
        hasher.update(&id.to_le_bytes());
        hasher.update(&(name.len() as u64).to_le_bytes());
        hasher.update(name);
    }
    hasher.finalize().to_hex().to_string()
}

// A direct SQLite comparison, without the existing backend caches or WinFsp.
fn sql(db: &Connection, ws: i64, max: u64, wide: i64) -> Result<()> {
    let mut stmt = db.prepare("SELECT size FROM inodes WHERE ws_id=? AND inode_id=?")?;
    let mut list=db.prepare("SELECT child_id,display_name(folded_name,case_mask) FROM dentries WHERE ws_id=? AND parent_id=?")?;
    for round in 0..5 {
        let t = Instant::now();
        let mut sum = 0u64;
        let mut hits = 0;
        for id in probes(max) {
            if let Some(n) = stmt
                .query_row(params![ws, id as i64], |r| r.get::<_, i64>(0))
                .optional()?
            {
                sum = sum.wrapping_add(n as u64);
                hits += 1;
            }
        }
        let stat = elapsed(t);
        let t = Instant::now();
        let mut names = Vec::new();
        let mut rows = list.query(params![ws, wide])?;
        while let Some(row) = rows.next()? {
            let bytes: Vec<u8> = row.get(1)?;
            let utf16: Vec<u16> = String::from_utf8_lossy(&bytes).encode_utf16().collect();
            names.push((utf16, row.get::<_, i64>(0)? as u64, bytes));
        }
        names.sort_unstable();
        let hash = digest(names.iter().map(|(_, id, name)| (*id, name.as_slice())));
        let list_ms = elapsed(t);
        println!(
            "{}",
            json!({"mode":"sql","round":round,"stat_ms":stat,"queries":POINTS+1,
            "hits":hits,"sum":sum,"list_ms":list_ms,"entries":names.len(),"digest":hash})
        );
    }
    Ok(())
}

fn read_index(root: &Path, ws: &str, check: bool) -> Result<()> {
    let t = Instant::now();
    let index = ResidentIndex::load(root, ws)?;
    let load_ms = elapsed(t);
    println!(
        "{}",
        json!({"mode":"index","load_ms":load_ms,"metrics":index.metrics()})
    );
    if !check {
        let max = index.metrics().max_inode;
        let wide = index.metrics().widest_dir;
        for round in 0..5 {
            let t = Instant::now();
            let mut hits = 0;
            let mut sum = 0u64;
            for id in probes(max) {
                if let Some(i) = index.inode(id) {
                    sum = sum.wrapping_add(i.size);
                    hits += 1;
                }
            }
            let stat = elapsed(t);
            let t = Instant::now();
            let list = index.list(wide).unwrap();
            let entries = list.len();
            let hash = digest(list);
            let list_ms = elapsed(t);
            println!(
                "{}",
                json!({"mode":"resident","round":round,"stat_ms":stat,"queries":0,
                "hits":hits,"sum":sum,"list_ms":list_ms,"entries":entries,"digest":hash})
            );
        }
    }
    if check {
        let mut db = meta::open_readonly_meta_connection(&root.join(meta::META_FILE))?;
        let tx = db.transaction()?;
        assert_eq!(index.workspace, meta::find_workspace_id(&tx, ws)?);
        verify::verify(&tx, &index)?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let usage = "usage: p3_probe generate NEW_DIR FILES | compare NEW_DIR FILES | sql DIR | index DIR WS | verify DIR WS | walk MOUNT THREADS | dirs NEW_DIR WIDTH | mount FIXTURE POINT --meta-mode sqlite|resident";
    match args.as_slice() {
        #[cfg(feature = "bench-snapshot")]
        [action, path, mode] if action == "snapshot" => snapshot::run(Path::new(path), mode),
        [action, path, n] if action == "walk" => walk::run(Path::new(path), n.parse()?),
        [action, root, point, flag, mode] if action == "mount" && flag == "--meta-mode" => {
            let mode = match mode.as_str() {
                "sqlite" => MetaMode::Sqlite,
                "resident" => MetaMode::Resident,
                _ => return Err(usage.into()),
            };
            mount::run(Path::new(root), Path::new(point), mode)
        }
        [action, path, width] if action == "dirs" => directories(Path::new(path), width.parse()?),
        [action, path, count] if action == "compare" => {
            compare::run(Path::new(path), count.parse()?)
        }
        [action, path, count] if action == "generate" => {
            fixture::generate(Path::new(path), count.parse()?)
        }
        [action, path] if action == "sql" => {
            let root = Path::new(path);
            DedupStore::read_config(root)?;
            let mut db = meta::open_readonly_meta_connection(&root.join(meta::META_FILE))?;
            let tx = db.transaction()?;
            let ws = meta::find_workspace_id(&tx, "main")? as i64;
            let max = tx.query_row(
                "SELECT max(inode_id) FROM inodes WHERE ws_id=?",
                [ws],
                |r| r.get::<_, i64>(0),
            )? as u64;
            let wide = tx.query_row(
                "SELECT parent_id FROM dentries WHERE ws_id=? GROUP BY parent_id
                 ORDER BY count(*) DESC,parent_id LIMIT 1",
                [ws],
                |r| r.get(0),
            )?;
            sql(&tx, ws, max, wide)
        }
        [action, path, ws] if action == "index" || action == "verify" => {
            read_index(Path::new(path), ws, action == "verify")
        }
        _ => Err(usage.into()),
    }
}

// Compare whole WinFsp listings including dot entries, ordering and attributes.
fn directories(root: &Path, width: usize) -> Result<()> {
    use fs_dedup::resident::{MetaMode, ReadOnlyBackend};
    use fs_winfsp::ops::WorkspaceOps;
    fixture::generate_wide(root, (width * 2).max(4096), width)?;
    let mut expected = None;
    for mode in [MetaMode::Sqlite, MetaMode::Resident] {
        let reader = ReadOnlyBackend::open(root, "main", mode, 0)?;
        for round in 0..6 {
            let start = Instant::now();
            let entries = reader
                .read_dir_utf16_cached(1)
                .map_err(|e| format!("{e:?}"))?;
            let ms = elapsed(start);
            assert_eq!(entries.len(), width + 2);
            assert_eq!(&entries, expected.get_or_insert_with(|| entries.clone()));
            println!(
                "{}",
                json!({"mode":format!("{mode:?}"),"width":width,"round":round,"ms":ms,"cache":reader.name_cache_stats()})
            );
        }
    }
    Ok(())
}
