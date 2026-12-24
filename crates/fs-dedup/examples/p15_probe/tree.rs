//! Same ordered representation and DAG for both policies. Separators are inclusive upper bounds.
use super::graph::{Entry, Object, Store};
use blake3::Hash;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct Policy {
    pub prolly: bool,
    pub target: usize,
}

fn lower(rows: &[Entry], key: &[u8]) -> usize {
    rows.partition_point(|r| &*r.key < key)
}
fn upper(rows: &[Entry], key: &[u8]) -> usize {
    rows.partition_point(|r| &*r.key <= key)
}

impl Store {
    pub fn lookup(&self, root: Hash, key: &[u8]) -> Option<Hash> {
        self.entry(root, key).map(|e| e.id)
    }
    pub fn entry(&self, mut root: Hash, key: &[u8]) -> Option<&Entry> {
        loop {
            let (level, rows) = self.page(root);
            let r = rows.get(lower(rows, key))?;
            if level == 0 {
                return (&*r.key == key).then_some(r);
            }
            root = r.id;
        }
    }
    pub fn visit(&self, root: Hash, f: &mut impl FnMut(&Entry)) {
        let (level, rows) = self.page(root);
        for r in rows {
            if level == 0 {
                f(r)
            } else {
                self.visit(r.id, f)
            }
        }
    }
    // Locate a page in the old tree without maintaining mutable sibling pointers.
    fn seek(&self, mut root: Hash, height: u8, key: &[u8], after: bool) -> Option<Hash> {
        loop {
            let (level, rows) = self.page(root);
            if level == height {
                return (!after || rows.last().is_some_and(|r| &*r.key > key)).then_some(root);
            }
            let i = if after {
                upper(rows, key)
            } else {
                lower(rows, key).min(rows.len() - 1)
            };
            root = rows.get(i)?.id;
        }
    }
    fn save(&mut self, level: u8, rows: Vec<Entry>) -> Entry {
        let key = rows.last().unwrap().key.clone();
        let id = self.intern(Object::Page(level, rows));
        Entry {
            name: key.clone(),
            key,
            id,
        }
    }
}

impl Policy {
    // Key and accumulated encoded size determine the cut. Child hashes do not move it.
    fn cut(self, r: &Entry, used: usize) -> bool {
        if !self.prolly {
            return used >= self.target;
        }
        if used < self.target / 4 {
            return false;
        }
        if used >= self.target * 4 {
            return true;
        }
        let digest = blake3::hash(&r.key);
        let sample = u32::from_le_bytes(digest.as_bytes()[..4].try_into().unwrap()) as u64;
        let divisor = if used < self.target {
            self.target * 2
        } else {
            self.target / 4
        };
        sample * (divisor as u64) < (r.size() as u64) << 32
    }
    fn pack(self, db: &mut Store, level: u8, rows: Vec<Entry>) -> Vec<Entry> {
        let mut out = Vec::new();
        let mut page = Vec::new();
        let mut used = 0;
        for r in rows {
            used += r.size();
            let end = self.cut(&r, used);
            page.push(r);
            if end {
                out.push(db.save(level, std::mem::take(&mut page)));
                used = 0;
            }
        }
        if !page.is_empty() {
            out.push(db.save(level, page));
        }
        out
    }
    fn finish(self, db: &mut Store, mut level: u8, mut pages: Vec<Entry>) -> Hash {
        if pages.is_empty() {
            return db.intern(Object::Page(0, vec![]));
        }
        while pages.len() > 1 {
            level += 1;
            pages = self.pack(db, level, pages);
        }
        let mut root = pages[0].id;
        while let (1.., [only]) = db.page(root) {
            root = only.id;
        }
        root
    }
    pub fn build(self, db: &mut Store, rows: Vec<Entry>) -> Hash {
        assert!(rows.windows(2).all(|w| w[0].key < w[1].key));
        let leaves = self.pack(db, 0, rows);
        self.finish(db, 0, leaves)
    }
    // Apply one logical edit bottom up. Each level replaces the range of old separators
    // consumed below. A content-defined cut may need to read beyond the immediate sibling.
    pub fn edit(self, db: &mut Store, root: Hash, key: &[u8], entry: Option<Entry>) -> Hash {
        let top = db.page(root).0;
        let mut lo: Arc<[u8]> = key.into();
        let mut hi = lo.clone();
        let mut patch: Vec<Entry> = entry.into_iter().collect();
        for level in 0..=top {
            let first = db.seek(root, level, &lo, false).unwrap();
            let mut rows = db.page(first).1.to_vec();
            let first_max = rows.last().map(|r| r.key.clone()).unwrap_or_default();
            let mut last = first_max.clone();
            while last < hi {
                let Some(h) = db.seek(root, level, &last, true) else {
                    break;
                };
                let next = db.page(h).1;
                rows.extend_from_slice(next);
                last = next.last().unwrap().key.clone();
            }
            let a = lower(&rows, &lo);
            let b = upper(&rows, &hi);
            let stable = rows[a..b]
                .iter()
                .map(|r| &r.key)
                .eq(patch.iter().map(|r| &r.key));
            rows.splice(a..b, patch);
            lo = first_max;
            if stable && rows.is_empty() {
                return root;
            } else if stable && lo == last {
                patch = vec![db.save(level, rows)];
            } else if !self.prolly {
                let mut bytes = rows.iter().map(Entry::size).sum::<usize>();
                if bytes < self.target / 2 {
                    if let Some(h) = db.seek(root, level, &last, true) {
                        let next = db.page(h).1;
                        rows.extend_from_slice(next);
                        last = next.last().unwrap().key.clone();
                        bytes += next.iter().map(Entry::size).sum::<usize>();
                    }
                }
                patch = if rows.is_empty() {
                    vec![]
                } else if bytes > self.target * 3 / 2 {
                    let mut sum = 0;
                    let mid = rows
                        .iter()
                        .position(|r| {
                            sum += r.size();
                            sum >= bytes / 2
                        })
                        .unwrap()
                        + 1;
                    let right = rows.split_off(mid);
                    vec![db.save(level, rows), db.save(level, right)]
                } else {
                    vec![db.save(level, rows)]
                };
            } else {
                patch = Vec::new();
                let mut used = 0;
                let mut page = Vec::new();
                loop {
                    for r in rows {
                        used += r.size();
                        let cut = self.cut(&r, used);
                        page.push(r);
                        if cut {
                            patch.push(db.save(level, std::mem::take(&mut page)));
                            used = 0;
                        }
                    }
                    if page.is_empty() {
                        break;
                    }
                    let Some(h) = db.seek(root, level, &last, true) else {
                        patch.push(db.save(level, page));
                        break;
                    };
                    rows = db.page(h).1.to_vec();
                    last = rows.last().unwrap().key.clone();
                }
            }
            hi = last;
        }
        self.finish(db, top, patch)
    }
}
