//! Compare the current backend with the prototype using the same result shapes.
//! Only called immediately after successful generation of a fresh fixture.
use super::{elapsed, fixture, Result};
use fs_dedup::{meta::KIND_DIR, resident::ResidentIndex, DedupStore, DedupWorkspaceBackend};
use fs_winfsp::ops::{Attributes, Kind, NodeInfo, Times, WorkspaceOps};
use std::{path::Path, sync::Arc, time::Instant};

fn info(index: &ResidentIndex, id: u64) -> NodeInfo {
    let i = index.inode(id).unwrap();
    let dir = i.kind == KIND_DIR;
    NodeInfo {
        file_id: id,
        kind: if dir { Kind::Directory } else { Kind::File },
        size: i.size,
        times: Times {
            created: i.created_ns,
            accessed: i.accessed_ns,
            written: i.written_ns,
            changed: i.changed_ns,
        },
        attributes: Attributes(fs_semantics::attributes::report(dir, i.attributes)),
    }
}

fn listing(index: &ResidentIndex, dir: u64) -> fs_winfsp::ops::DirListingUtf16 {
    let entries = index.list(dir).unwrap();
    let mut out = Vec::with_capacity(entries.len() + 2);
    if dir != 0 {
        out.push((Arc::<[u16]>::from([46]), info(index, dir)));
        out.push((Arc::<[u16]>::from([46, 46]), info(index, dir)));
    }
    for (id, name) in entries {
        let wide: Vec<u16> = String::from_utf8_lossy(name).encode_utf16().collect();
        out.push((Arc::from(wide), info(index, id)));
    }
    Arc::new(out)
}

pub fn run(root: &Path, files: usize) -> Result<()> {
    fixture::generate(root, files)?;
    let backend = DedupWorkspaceBackend::open(DedupStore::open(root)?, "main")?;
    let index = ResidentIndex::load(root, "main")?;
    let wide = index.metrics().widest_dir;
    let sample: Vec<_> = index.list(wide).unwrap().collect();
    let probes: Vec<_> = (0..20_000)
        .map(|i| sample[(i * 137) % sample.len()])
        .collect();
    for round in 0..6 {
        for resident in [round % 2 == 0, round % 2 != 0] {
            let mode = if resident { "resident" } else { "cached" };
            let t = Instant::now();
            let mut sum = 0;
            for &(id, _) in &probes {
                let row = if resident {
                    info(&index, id)
                } else {
                    backend.get_info(id).unwrap()
                };
                sum += std::hint::black_box(row).size;
            }
            let stat = elapsed(t);
            let t = Instant::now();
            for &(expected, name) in &probes {
                let (canonical, row) = if resident {
                    let (id, canonical) = index.lookup(wide, name).unwrap();
                    (canonical.to_vec(), info(&index, id))
                } else {
                    backend.lookup_child_info(wide, name).unwrap()
                };
                assert_eq!(std::hint::black_box(row).file_id, expected);
                assert_eq!(std::hint::black_box(canonical), name);
            }
            let lookup = elapsed(t);
            let fetch = |dir| {
                if resident {
                    listing(&index, dir)
                } else {
                    backend.read_dir_utf16_cached(dir).unwrap()
                }
            };
            let t = Instant::now();
            let list = fetch(wide);
            let list_ms = elapsed(t);
            assert_eq!(list.len(), sample.len() + 2);
            drop(list);
            let t = Instant::now();
            let mut stack = vec![0];
            let (mut count, mut bytes) = (0, 0u64);
            while let Some(dir) = stack.pop() {
                let page = fetch(dir);
                for (_, node) in page.iter().skip(if dir == 0 { 0 } else { 2 }) {
                    count += 1;
                    bytes += node.size;
                    if node.kind == Kind::Directory {
                        stack.push(node.file_id);
                    }
                }
            }
            let walk = elapsed(t);
            assert_eq!(count, index.metrics().dentries);
            println!(
                "{}",
                serde_json::json!({"mode":mode,"round":round,"stat_ms":stat,"lookup_ms":lookup,
                "list_ms":list_ms,"walk_ms":walk,"entries":count,"logical":bytes,"sum":sum})
            );
        }
    }
    let expected = backend.read_dir_utf16_cached(wide).unwrap();
    assert_eq!(listing(&index, wide), expected);
    // A separate, single-directory experiment. Keep only UTF-16 names and IDs.
    // Materialize fresh NodeInfo every time, including for dot entries.
    let t = Instant::now();
    let names: Vec<_> = listing(&index, wide)
        .iter()
        .map(|(n, i)| (n.clone(), i.file_id))
        .collect();
    let prepare_ms = elapsed(t);
    let units: usize = names.iter().map(|(n, _)| n.len()).sum();
    println!(
        "{}",
        serde_json::json!({"mode":"prepare","prepare_ms":prepare_ms,
        "utf16_bytes":units*2,"slots_bytes":size_of_val(&names[..])})
    );
    for round in 0..6 {
        for reuse in [round % 2 == 0, round % 2 != 0] {
            let t = Instant::now();
            let actual = if reuse {
                Arc::new(
                    names
                        .iter()
                        .map(|(n, id)| (n.clone(), info(&index, *id)))
                        .collect(),
                )
            } else {
                listing(&index, wide)
            };
            let list_ms = elapsed(t);
            assert_eq!(actual, expected);
            println!(
                "{}",
                serde_json::json!({"mode":if reuse{"reuse"}else{"encode"},"round":round,"list_ms":list_ms})
            );
        }
    }
    Ok(())
}
