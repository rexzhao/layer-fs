//! Imported from the two measured subtrees. Input numbers only select edits and directories.
use super::{
    graph::{Entry, Object, Store},
    tree::Policy,
    Result,
};
use blake3::Hash;
use rusqlite::{Connection, OpenFlags};
use std::{collections::HashMap, path::Path};

struct Item {
    name: Vec<u8>,
    meta: [i64; 6],
    subdir: Option<i64>,
    manifest: Vec<u8>,
    ordinal: usize,
}
#[derive(Clone, Copy)]
pub enum Variant {
    Base,
    Insert,
    Touch,
    Change,
}

pub struct Sample {
    dirs: HashMap<i64, Vec<Item>>,
    root: i64,
    pub count: usize,
}

impl Sample {
    pub fn load(dir: &Path, wide: bool) -> Result<Self> {
        let db =
            Connection::open_with_flags(dir.join("input.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let root = db.query_row(
            "SELECT id FROM entries WHERE parent=0 AND name=?",
            [if wide {
                b"Dir_00000001".as_slice()
            } else {
                b"project"
            }],
            |r| r.get(0),
        )?;
        let mut stmt =
            db.prepare("SELECT * FROM entries WHERE parent<>0 AND (parent=1)=? ORDER BY rowid")?;
        let mut cursor = stmt.query([wide])?;
        let mut dirs = HashMap::<i64, Vec<Item>>::new();
        let mut count = 0;
        while let Some(row) = cursor.next()? {
            let subdir = match row.get::<_, i64>(3)? {
                1 => {
                    count += 1;
                    None
                }
                2 => Some(row.get(2)?),
                _ => unreachable!(),
            };
            dirs.entry(row.get(0)?).or_default().push(Item {
                name: row.get(1)?,
                meta: [
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ],
                subdir,
                manifest: row.get(10)?,
                ordinal: count,
            });
        }
        assert!(count >= 4096);
        Ok(Self { dirs, root, count })
    }
    pub fn build(&self, db: &mut Store, p: Policy, v: Variant) -> Hash {
        self.build_dir(db, p, self.root, v)
    }
    fn build_dir(&self, db: &mut Store, p: Policy, dir: i64, v: Variant) -> Hash {
        let mut rows = Vec::new();
        for r in &self.dirs[&dir] {
            let mut meta = r.meta;
            let obj = if let Some(id) = r.subdir {
                Object::Record(2, meta, self.build_dir(db, p, id, v))
            } else {
                let mut manifest = r.manifest.clone();
                match v {
                    Variant::Touch => meta[4] += 1,
                    Variant::Change if r.ordinal % 100 == 0 => {
                        meta[4] += 1;
                        manifest[..8]
                            .copy_from_slice(&(10_000_000 + r.ordinal as u64).to_le_bytes());
                    }
                    _ => {}
                }
                Object::Record(1, meta, db.intern(Object::Manifest(manifest)))
            };
            let id = db.intern(obj);
            rows.push(Entry::new(&r.name, id));
            if matches!(v, Variant::Insert) && r.subdir.is_none() && r.ordinal % 1000 == 100 {
                let mut name = r.name.clone();
                name.push(b'~');
                rows.push(Entry::new(&name, id));
            }
        }
        p.build(db, rows)
    }
    pub fn paths(&self) -> Vec<Vec<Vec<u8>>> {
        let mut paths = Vec::new();
        self.walk(self.root, &mut Vec::new(), &mut paths);
        assert_eq!(paths.len(), self.count.min(10000));
        paths
    }
    fn walk(&self, dir: i64, path: &mut Vec<Vec<u8>>, out: &mut Vec<Vec<Vec<u8>>>) {
        for r in &self.dirs[&dir] {
            path.push(fs_semantics::name::fold_bytes(&r.name));
            if let Some(id) = r.subdir {
                self.walk(id, path, out);
            } else if r.ordinal * self.count.min(10000) / self.count
                != (r.ordinal - 1) * self.count.min(10000) / self.count
            {
                out.push(path.clone());
            }
            path.pop();
        }
    }
}
