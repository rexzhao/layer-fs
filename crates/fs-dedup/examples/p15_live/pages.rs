//! Resident B+Tree with mutable private pages. The dirty set is a bounded write-back
//! delta, not a chain of parent snapshots. Parent entries store inclusive high keys.
use crate::files::branch;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;
const FIRST_SCOPE: u32 = 1 << 31;
#[derive(Default)]
pub struct Scopes {
    ids: HashMap<u64, u32>,
    pub parents: Vec<u64>,
    pub saved: usize,
    pub offset: usize,
}
impl Scopes {
    pub fn id(&mut self, p: u64) -> u32 {
        *self.ids.entry(p).or_insert_with(|| {
            let id = FIRST_SCOPE.checked_add(self.parents.len() as u32).unwrap();
            self.parents.push(p);
            id
        })
    }
}
pub fn directory(id: u64) -> [u8; 5] {
    let mut key = [4; 5];
    key[1..].copy_from_slice(&(id as u32).to_be_bytes());
    key
}
pub type Row = (Vec<u8>, Vec<u8>);
pub fn number(b: &[u8]) -> u64 {
    u64::from_be_bytes(b.try_into().unwrap())
}
fn edge(k: Vec<u8>, id: u64) -> Row {
    (k, id.to_be_bytes().to_vec())
}
fn bytes(r: &Row) -> usize {
    6 + r.0.len() + r.1.len()
}

#[derive(Clone, Default)]
pub struct Page {
    pub level: u8,
    pub rows: Vec<Row>,
    pub size: usize,
    pub refs: usize,
}
impl Page {
    pub fn new(level: u8, rows: Vec<Row>, refs: usize) -> Self {
        let size = rows.iter().map(bytes).sum();
        Self {
            level,
            rows,
            size,
            refs,
        }
    }
    pub fn children(&self) -> impl Iterator<Item = u64> + '_ {
        self.rows
            .iter()
            .filter(|(k, _)| self.level != 0 || (k.len() == 5 && k[0] == 4))
            .map(|r| number(&r.1))
    }
    fn max(&self) -> Vec<u8> {
        self.rows.last().unwrap().0.clone()
    }
    fn index(&self, k: &[u8]) -> usize {
        self.rows.partition_point(|r| r.0.as_slice() < k)
    }
}
#[derive(Clone)]
pub struct Head {
    pub name: Vec<u8>,
    pub root: u64,
}

#[derive(Default)]
pub struct Tree {
    pub refs: HashMap<u64, usize>,
    pub retired: Vec<u64>,
    pub staged: crate::blocks::Blocks,
    pub flying: crate::blocks::Blocks,
    pub payloads: std::sync::Arc<crate::blocks::Payloads>,
    pub scopes: Mutex<Scopes>,
    pub base: Option<std::sync::Arc<fs_dedup::DedupWorkspaceBackend>>,
    pub pages: HashMap<u64, Page>,
    pub heads: BTreeMap<u32, Head>,
    pub pending: BTreeSet<u64>,
    pub dirty: HashSet<u64>,
    pub counts: HashSet<u64>,
    pub changed: HashSet<u32>,
    pub last_page: u64,
    pub last_branch: u32,
    pub last_inode: u32,
    pub target: usize,
}
impl Tree {
    pub fn new(target: usize) -> Self {
        assert!([4096, 8192].contains(&target));
        let mut t = Tree {
            target,
            ..Self::default()
        };
        let h = t.alloc(Page::new(0, vec![], 1));
        t.add(b"main", h);
        t
    }
    pub fn alloc(&mut self, p: Page) -> u64 {
        self.last_page += 1;
        self.pages.insert(self.last_page, p);
        self.dirty.insert(self.last_page);
        self.last_page
    }
    fn add(&mut self, name: &[u8], root: u64) -> u32 {
        assert!(!name.is_empty() && self.named(name).is_none());
        self.last_branch += 1;
        assert!(self.last_branch < FIRST_SCOPE);
        let id = self.last_branch;
        self.heads.insert(
            id,
            Head {
                name: name.to_vec(),
                root,
            },
        );
        self.changed.insert(id);
        id
    }
    pub fn named(&self, name: &[u8]) -> Option<u32> {
        self.heads
            .iter()
            .find(|(_, h)| h.name.eq_ignore_ascii_case(name))
            .map(|(&id, _)| id)
    }
    pub fn inc(&mut self, id: u64) {
        let p = self.pages.get_mut(&id).unwrap();
        assert!(p.refs > 0);
        p.refs += 1;
        self.counts.insert(id);
    }
    pub fn dec(&mut self, id: u64) {
        let p = self.pages.get_mut(&id).unwrap();
        p.refs = p.refs.checked_sub(1).unwrap();
        if p.refs == 0 {
            self.pending.insert(id);
        }
        self.counts.insert(id);
    }
    pub fn fork(&mut self, src: u32, name: &[u8]) -> u32 {
        let root = self.heads[&src].root;
        let id = self.add(name, root);
        self.inc(root);
        id
    }
    pub fn unlink(&mut self, id: u32) {
        let old = self.heads.remove(&id).unwrap();
        self.changed.insert(id);
        self.dec(old.root);
    }
    pub fn collect(&mut self, limit: usize) -> usize {
        let mut n = 0;
        while n < limit {
            let Some(id) = self.pending.pop_first() else {
                break;
            };
            let p = self.pages.remove(&id).unwrap();
            for slot in p.slots() {
                self.release(slot);
            }
            assert_eq!(p.refs, 0);
            for child in p.children() {
                self.dec(child);
            }
            self.dirty.insert(id);
            n += 1;
        }
        n
    }
    // One physical B+Tree per directory. Only traversed logical directories need
    // a scope. A path of pointers, not the shared page ID, determines identity.
    pub fn owner(&self, p: u64) -> u32 {
        if p as u32 == 0 {
            branch(p)
        } else {
            self.scopes.lock().unwrap().id(p)
        }
    }
    pub fn parent_of(&self, b: u32) -> Option<u64> {
        let i = b.checked_sub(FIRST_SCOPE)?;
        self.scopes.lock().unwrap().parents.get(i as usize).copied()
    }
    fn path(&self, mut b: u32) -> (u32, smallvec::SmallVec<[u64; 8]>) {
        let mut path = smallvec::SmallVec::new();
        while let Some(p) = self.parent_of(b) {
            path.push(p);
            b = branch(p);
        }
        (b, path)
    }
    pub fn root(&self, b: u32) -> Option<u64> {
        let (head, path) = self.path(b);
        let mut id = self.heads.get(&head)?.root;
        for p in path.into_iter().rev() {
            id = number(self.lookup(id, &directory(p))?);
        }
        Some(id)
    }
    fn private_root(&mut self, b: u32) -> u64 {
        let (head, path) = self.path(b);
        let old = self.heads[&head].root;
        let mut id = self.private(old);
        if old != id {
            self.set_root(head, id);
        }
        for p in path.into_iter().rev() {
            let key = directory(p);
            loop {
                let page = &self.pages[&id];
                let leaf = page.level == 0;
                let i = page.index(&key);
                if leaf {
                    assert_eq!(page.rows[i].0, key);
                }
                let old = number(&page.rows[i].1);
                let next = self.private(old);
                if next != old {
                    self.pages.get_mut(&id).unwrap().rows[i]
                        .1
                        .copy_from_slice(&next.to_be_bytes());
                    self.dirty.insert(id);
                }
                id = next;
                if leaf {
                    break;
                }
            }
        }
        id
    }
    fn set_root(&mut self, b: u32, root: u64) {
        if let Some(p) = self.parent_of(b) {
            assert!(self.overwrite(branch(p), &directory(p), &root.to_be_bytes()));
        } else {
            self.heads.get_mut(&b).unwrap().root = root;
            self.changed.insert(b);
        }
    }
    pub fn get(&self, b: u32, key: &[u8]) -> Option<&[u8]> {
        self.lookup(self.root(b)?, key)
    }
    fn lookup(&self, mut id: u64, key: &[u8]) -> Option<&[u8]> {
        loop {
            let p = &self.pages[&id];
            let (k, v) = p.rows.get(p.index(key))?;
            if p.level == 0 {
                return (k == key).then_some(v);
            }
            id = number(v);
        }
    }
    pub fn scan(&self, b: u32, prefix: &[u8], mut visit: impl FnMut(&[u8], &[u8])) {
        self.range(self.root(b).unwrap(), prefix, &mut visit);
    }
    fn range(&self, id: u64, prefix: &[u8], visit: &mut impl FnMut(&[u8], &[u8])) -> bool {
        let p = &self.pages[&id];
        for (k, v) in &p.rows[p.index(prefix)..] {
            if p.level != 0 {
                if !self.range(number(v), prefix, visit) {
                    return false;
                }
            } else if k.starts_with(prefix) {
                visit(k, v)
            } else {
                return false;
            }
        }
        true
    }
    // Replace a single incoming edge with an edge to a private page.
    fn private(&mut self, id: u64) -> u64 {
        if self.pages[&id].refs == 1 {
            return id;
        }
        let mut p = self.pages[&id].clone();
        self.dec(id);
        p.refs = 1;
        for child in p.children() {
            self.inc(child);
        }
        for slot in p.slots() {
            *self.refs.get_mut(&slot).unwrap() += 1;
        }
        self.alloc(p)
    }
    // Replace a fixed-length value without copying keys or touching parent separators.
    pub fn overwrite(&mut self, b: u32, k: &[u8], v: &[u8]) -> bool {
        let mut id = self.private_root(b);
        loop {
            let p = &self.pages[&id];
            if p.refs != 1 {
                return false;
            }
            let i = p.index(k);
            let Some((key, val)) = p.rows.get(i) else {
                return false;
            };
            if p.level == 0 {
                if key != k || val.len() != v.len() {
                    return false;
                }
                self.pages.get_mut(&id).unwrap().rows[i]
                    .1
                    .copy_from_slice(v);
                self.dirty.insert(id);
                return true;
            }
            id = number(val);
        }
    }
    pub fn put(&mut self, b: u32, key: Vec<u8>, value: Option<Vec<u8>>) {
        let old = self.private_root(b);
        let mut root = old;
        let split = self.edit(root, key, value);
        if let Some(right) = split {
            let left = &self.pages[&root];
            let rows = vec![
                edge(left.max(), root),
                edge(self.pages[&right].max(), right),
            ];
            root = self.alloc(Page::new(left.level + 1, rows, 1));
        }
        while self.pages[&root].level != 0 && self.pages[&root].rows.len() == 1 {
            let child = number(&self.pages[&root].rows[0].1);
            self.inc(child);
            self.dec(root);
            root = child;
        }
        if old != root {
            self.set_root(b, root);
        }
    }
    fn edit(&mut self, id: u64, key: Vec<u8>, value: Option<Vec<u8>>) -> Option<u64> {
        let page = &self.pages[&id];
        let i = page.index(&key);
        if page.level == 0 {
            let p = self.pages.get_mut(&id).unwrap();
            let hit = p.rows.get(i).is_some_and(|r| r.0 == key);
            if hit {
                p.size -= bytes(&p.rows[i]);
            }
            if let Some(v) = value {
                let row = (key, v);
                p.size += bytes(&row);
                if hit {
                    p.rows[i] = row;
                } else {
                    p.rows.insert(i, row);
                }
            } else if hit {
                p.rows.remove(i);
            }
            self.dirty.insert(id);
        } else {
            let mut i = i.min(page.rows.len() - 1);
            // Fill the left leaf in a key gap instead of repeatedly splitting a full block on the right.
            if page.level == 1 && i > 0 && value.is_some() {
                let left = &self.pages[&number(&page.rows[i - 1].1)];
                let next = &self.pages[&number(&page.rows[i].1)];
                if left.size < self.target && key < next.rows[0].0 {
                    i -= 1;
                }
            }
            let old = number(&page.rows[i].1);
            let child = self.private(old);
            let right = self.edit(child, key, value);
            let c = &self.pages[&child];
            if right.is_none()
                && child == old
                && c.rows
                    .last()
                    .is_some_and(|r| r.0 == self.pages[&id].rows[i].0)
                && c.size >= self.target / 4
            {
                return None;
            }
            let mut links = Vec::new();
            if c.rows.is_empty() {
                self.dec(child);
            } else {
                links.push(edge(c.max(), child));
            }
            if let Some(r) = right {
                links.push(edge(self.pages[&r].max(), r));
            }
            let p = self.pages.get_mut(&id).unwrap();
            p.rows.splice(i..=i, links);
            self.dirty.insert(id);
            if right.is_none() && p.rows.len() > 1 {
                self.merge(id, i);
            }
            let p = self.pages.get_mut(&id).unwrap();
            p.size = p.rows.iter().map(bytes).sum();
        }
        let p = self.pages.get_mut(&id).unwrap();
        // Leave room for the SQLite record header, key and hash in a single cell.
        if p.size <= self.target - 128 || p.rows.len() < 2 {
            return None;
        }
        let mut left = 0;
        let mid = (p
            .rows
            .iter()
            .position(|r| {
                left += bytes(r);
                left >= p.size / 2
            })
            .unwrap()
            + 1)
        .min(p.rows.len() - 1);
        let rows = p.rows.split_off(mid);
        let right = Page::new(p.level, rows, 1);
        p.size -= right.size;
        Some(self.alloc(right))
    }
    fn merge(&mut self, id: u64, i: usize) {
        let p = &self.pages[&id];
        let j = i.min(p.rows.len() - 2);
        let l = number(&p.rows[j].1);
        let r = number(&p.rows[j + 1].1);
        let (a, b) = (&self.pages[&l], &self.pages[&r]);
        if a.size.min(b.size) >= self.target / 4 || a.size + b.size > self.target {
            return;
        }
        let level = a.level;
        let mut rows = a.rows.clone();
        rows.extend_from_slice(&b.rows);
        let combined = Page::new(level, rows, 1);
        for c in combined.children() {
            self.inc(c);
        }
        for slot in combined.slots() {
            *self.refs.get_mut(&slot).unwrap() += 1;
        }
        let link = edge(combined.max(), self.alloc(combined));
        self.pages
            .get_mut(&id)
            .unwrap()
            .rows
            .splice(j..=j + 1, [link]);
        self.dec(l);
        self.dec(r);
    }
    pub fn check(&self) {
        let mut refs = HashMap::<u64, usize>::new();
        for h in self.heads.values() {
            *refs.entry(h.root).or_default() += 1;
        }
        for p in self.pages.values() {
            assert!(p.rows.windows(2).all(|w| w[0].0 < w[1].0));
            assert_eq!(p.size, p.rows.iter().map(bytes).sum::<usize>());
            if p.level != 0 {
                for ((k, _), child) in p.rows.iter().zip(p.children()) {
                    let c = &self.pages[&child];
                    assert_eq!(c.level + 1, p.level);
                    assert_eq!(k, &c.max());
                }
            }
            for child in p.children() {
                *refs.entry(child).or_default() += 1;
            }
        }
        for (&id, p) in &self.pages {
            assert_eq!(p.refs, refs.remove(&id).unwrap_or(0));
            assert_eq!(p.refs == 0, self.pending.contains(&id));
        }
        assert!(refs.is_empty());
        let mut slots = HashMap::new();
        for s in self.pages.values().flat_map(Page::slots) {
            *slots.entry(s).or_insert(0) += 1;
        }
        assert_eq!(slots, self.refs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_pages_and_bounded_snapshots() {
        for target in [4096, 8192] {
            let mut t = Tree::new(target);
            let mut expected = BTreeMap::new();
            for i in 0..10000u64 {
                let k = i.to_be_bytes().to_vec();
                let v = vec![i as u8; 120];
                t.put(1, k.clone(), Some(v.clone()));
                expected.insert(k, v);
            }
            t.collect(usize::MAX);
            let pages = t.pages.len();
            let height = t.pages[&t.heads[&1].root].level;
            for i in 0..100 {
                t.fork(1, format!("d{i}").as_bytes());
            }
            assert_eq!(t.pages.len(), pages);
            t.dirty.clear();
            for _ in 0..1000 {
                t.put(2, 1u64.to_be_bytes().to_vec(), Some(vec![77; 120]));
            }
            assert_eq!(t.dirty.len(), height as usize + 1);
            assert_eq!(t.get(1, &1u64.to_be_bytes()).unwrap(), [1; 120]);
            for i in 0..25000u64 {
                let k = (i * 8123 % 15000).to_be_bytes().to_vec();
                let v = (i % 7 != 0).then(|| vec![i as u8; (i % 153 + 10) as usize]);
                if let Some(value) = &v {
                    expected.insert(k.clone(), value.clone());
                } else {
                    expected.remove(&k);
                }
                t.put(1, k, v);
                t.collect(8);
                if i % 2000 == 0 {
                    t.check();
                }
            }
            let mut iter = expected.iter();
            t.scan(1, &[], |k, v| {
                let (a, b) = iter.next().unwrap();
                assert_eq!(k, a);
                assert_eq!(v, b);
            });
            assert!(iter.next().is_none());
            for k in expected.into_keys() {
                t.put(1, k, None);
                t.collect(4);
            }
            t.check();
            assert!(t.pages[&t.heads[&1].root].rows.is_empty());
            assert_eq!(t.get(2, &1u64.to_be_bytes()).unwrap(), [77; 120]);
            for i in 1..=101 {
                t.unlink(i);
            }
            t.collect(usize::MAX);
            assert!(t.pages.is_empty());
        }
    }
}
