//! Compact directory rows in SQLite key order plus a permutation for WinFsp order.
use super::{invalid, positive_or_zero, Inode, Metrics, Result, Table, KIND_DIR};
use crate::meta;
use rusqlite::Connection;
use std::{collections::HashMap, ops::Range};

#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
struct Entry {
    child: u64,
    offset: usize,
    len: u32,
    // The nth entry stores the slot for the nth item in UTF-16 order.
    order: u32,
}

impl Entry {
    fn name<'a>(&self, arena: &'a [u8]) -> &'a [u8] {
        &arena[self.offset..self.offset + self.len as usize]
    }
}

#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
struct Directory {
    parent: u64,
    range: Range<usize>,
    hashes: Box<[(u32, u32)]>,
}

// FNV-1a is a filter only. Always compare the actual bytes on a hit.
fn folded_hash(name: &[u8]) -> u32 {
    name.iter().fold(2166136261, |hash, byte| {
        (hash ^ u32::from(byte.to_ascii_uppercase())).wrapping_mul(16777619)
    })
}

#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
pub(super) struct Tree {
    names: Vec<u8>,
    entries: Vec<Entry>,
    dirs: Vec<Directory>,
}

impl Tree {
    pub fn load(
        db: &Connection,
        ws: i64,
        inodes: &Table<Inode>,
        metrics: &mut Metrics,
    ) -> Result<Self> {
        let start = std::time::Instant::now();
        // Reserve a rough name budget instead of scanning all dentries twice.
        // Long names and extra hard links grow the arena normally.
        let mut names = Vec::with_capacity((inodes.len - 1).saturating_mul(40));
        let mut entries = Vec::with_capacity(inodes.len - 1);
        let mut dirs: Vec<Directory> = Vec::new();
        let mut linked = vec![false; inodes.len];
        let allow_links = crate::links::enabled(db)?;
        let mut unique_children = 0;
        let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
        let mut stmt = db.prepare(
            "SELECT parent_id,folded_name,case_mask,child_id,kind
            FROM dentries WHERE ws_id=? ORDER BY parent_id,folded_name",
        )?;
        let mut rows = stmt.query([ws])?;
        while let Some(r) = rows.next()? {
            let parent = positive_or_zero(r.get(0)?)?;
            if dirs.last().is_none_or(|d| d.parent != parent) {
                if inodes.get(parent).is_none_or(|i| i.kind != KIND_DIR) {
                    return Err(invalid("invalid parent directory"));
                }
                dirs.push(Directory {
                    parent,
                    range: entries.len()..entries.len(),
                    hashes: Box::default(),
                });
            }
            let child = positive_or_zero(r.get(3)?)?;
            metrics.max_inode = metrics.max_inode.max(child);
            let (slot, inode) = inodes
                .indexed(child)
                .ok_or_else(|| invalid("missing child"))?;
            let regular = inode.kind == meta::KIND_FILE
                && inode.attributes & fs_winfsp::file_info::REPARSE == 0;
            if child == meta::ROOT_INODE || (linked[slot] && !(allow_links && regular))
                || inode.kind != r.get::<_, u8>(4)?
            {
                return Err(invalid("invalid child type or duplicate link"));
            }
            unique_children += usize::from(!linked[slot]);
            linked[slot] = true;
            if inode.kind == KIND_DIR {
                children.entry(parent).or_default().push(child);
            }
            let folded = r
                .get_ref(1)?
                .as_blob()
                .map_err(|_| invalid("invalid name"))?;
            let mask = r
                .get_ref(2)?
                .as_blob()
                .map_err(|_| invalid("invalid mask"))?;
            if folded.is_empty() || folded.iter().any(u8::is_ascii_lowercase) {
                return Err(invalid("non-canonical folded name"));
            }
            let offset = names.len();
            names.extend_from_slice(folded);
            meta::apply_case_mask(&mut names[offset..], mask)?;
            entries.push(Entry {
                child,
                offset,
                len: u32::try_from(folded.len()).map_err(|_| invalid("oversize name"))?,
                order: 0,
            });
            dirs.last_mut().unwrap().range.end = entries.len();
        }
        if unique_children + 1 != inodes.len {
            return Err(invalid("unlinked inode"));
        }
        let mut todo = vec![meta::ROOT_INODE];
        while let Some(dir) = todo.pop() {
            if let Some(subdirs) = children.remove(&dir) {
                todo.extend(subdirs);
            }
        }
        if !children.is_empty() {
            return Err(invalid("disconnected directory cycle"));
        }
        names.shrink_to_fit();
        metrics.directory_rows_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = std::time::Instant::now();
        let mut widest = 0;
        let mut slots = Vec::new();
        let mut hash_bytes = 0;
        for dir in &mut dirs {
            let entries = &mut entries[dir.range.clone()];
            if entries.len() > widest {
                widest = entries.len();
                metrics.widest_dir = dir.parent;
                metrics.widest_entries = widest;
            }
            slots.clear();
            slots.extend(
                0..u32::try_from(entries.len()).map_err(|_| invalid("directory too large"))?,
            );
            if entries.len() > 1024 {
                let mut hashes: Vec<_> = slots
                    .iter()
                    .map(|&slot| (folded_hash(entries[slot as usize].name(&names)), slot))
                    .collect();
                hashes.sort_unstable();
                hash_bytes += hashes.len() * size_of::<(u32, u32)>();
                dir.hashes = hashes.into_boxed_slice();
            }
            // UTF-8 byte order agrees with UTF-16 order for valid BMP-only names.
            let bmp = entries.iter().all(|entry| {
                let b = entry.name(&names);
                b.is_ascii() || (std::str::from_utf8(b).is_ok() && b.iter().all(|v| *v < 0xf0))
            });
            slots.sort_unstable_by(|&a, &b| {
                let left = &entries[a as usize];
                let right = &entries[b as usize];
                let x = left.name(&names);
                let y = right.name(&names);
                if bmp {
                    x.cmp(y)
                } else {
                    String::from_utf8_lossy(x)
                        .encode_utf16()
                        .cmp(String::from_utf8_lossy(y).encode_utf16())
                        .then_with(|| left.child.cmp(&right.child))
                }
            });
            for (entry, &slot) in entries.iter_mut().zip(&slots) {
                entry.order = slot;
            }
        }
        metrics.directory_order_ms = start.elapsed().as_secs_f64() * 1000.0;
        metrics.dentries = entries.len();
        metrics.name_bytes = names.capacity();
        metrics.directory_bytes = hash_bytes
            + dirs.capacity() * size_of::<Directory>()
            + entries.capacity() * size_of::<Entry>();
        Ok(Self {
            entries,
            names,
            dirs,
        })
    }

    fn directory(&self, parent: u64) -> Option<&Directory> {
        let i = self.dirs.binary_search_by_key(&parent, |d| d.parent).ok()?;
        Some(&self.dirs[i])
    }

    pub fn lookup(&self, parent: u64, name: &[u8]) -> Option<(u64, &[u8])> {
        let dir = self.directory(parent)?;
        let rows = &self.entries[dir.range.clone()];
        if !dir.hashes.is_empty() {
            let hash = folded_hash(name);
            let i = dir
                .hashes
                .binary_search_by_key(&hash, |&(key, _)| key)
                .ok()?;
            let candidate = &rows[dir.hashes[i].1 as usize];
            let actual = candidate.name(&self.names);
            if actual.eq_ignore_ascii_case(name) {
                return Some((candidate.child, actual));
            }
            // A hash collision falls through to the complete folded-key search.
        }
        let found = if rows.len() <= 32 {
            rows.iter()
                .find(|e| e.name(&self.names).eq_ignore_ascii_case(name))?
        } else {
            let index = rows
                .binary_search_by(|e| {
                    e.name(&self.names)
                        .iter()
                        .map(u8::to_ascii_uppercase)
                        .cmp(name.iter().map(u8::to_ascii_uppercase))
                })
                .ok()?;
            &rows[index]
        };
        Some((found.child, found.name(&self.names)))
    }

    pub fn list(&self, parent: u64, folded: bool) -> impl ExactSizeIterator<Item = (u64, &[u8])> {
        let rows = self
            .directory(parent)
            .map_or(&[][..], |d| &self.entries[d.range.clone()]);
        rows.iter().map(move |slot| {
            let e = if folded {
                slot
            } else {
                &rows[slot.order as usize]
            };
            (e.child, e.name(&self.names))
        })
    }
}
