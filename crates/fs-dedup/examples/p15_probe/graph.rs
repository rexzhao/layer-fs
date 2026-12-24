//! Content-addressed immutable DAG. Counts are physical edges, never multiplied by branch count.
use blake3::Hash;
use fs_semantics::name::fold_bytes;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: Arc<[u8]>,
    pub key: Arc<[u8]>,
    pub id: Hash,
}

impl Entry {
    pub fn new(name: &[u8], id: Hash) -> Self {
        Self {
            name: name.into(),
            key: fold_bytes(name).into(),
            id,
        }
    }
    pub fn size(&self) -> usize {
        2 + self.name.len() + 32
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Object {
    Manifest(Vec<u8>),
    // Size, attributes, creation, access, write, change times. Keep identity out of content hashes.
    Record(u8, [i64; 6], Hash),
    Page(u8, Vec<Entry>),
}

impl Object {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Manifest(m) => {
                out.push(0);
                out.extend(m);
            }
            Self::Record(kind, metadata, id) => {
                out.extend([1, *kind]);
                for v in metadata {
                    out.extend(v.to_le_bytes());
                }
                out.extend(id.as_bytes());
            }
            Self::Page(level, rows) => {
                out.extend([2, *level]);
                for r in rows {
                    out.extend(u16::try_from(r.name.len()).unwrap().to_le_bytes());
                    out.extend(&*r.name);
                    out.extend(r.id.as_bytes());
                }
            }
        }
        out
    }
    fn edges(&self, mut child: impl FnMut(Hash), mut chunk: impl FnMut(u64)) {
        match self {
            Self::Manifest(m) => {
                assert_eq!(m.len() % 12, 0);
                for e in m.chunks_exact(12) {
                    chunk(u64::from_le_bytes(e[..8].try_into().unwrap()));
                }
            }
            Self::Record(_, _, id) => child(*id),
            Self::Page(_, rows) => rows.iter().for_each(|e| child(e.id)),
        }
    }
}
struct Slot {
    object: Object,
    refs: usize,
    queued: bool,
    bytes: usize,
}

#[derive(Default)]
pub struct Store {
    objects: HashMap<Hash, Slot>,
    chunks: HashMap<u64, usize>,
    pending: VecDeque<Hash>,
    roots: HashMap<String, Hash>,
    pub bytes: usize,
    pub page_bytes: usize,
    pub written: usize,
}

impl Store {
    pub fn get(&self, h: Hash) -> &Object {
        &self.objects[&h].object
    }
    pub fn record(&self, h: Hash) -> (u8, [i64; 6], Hash) {
        let Object::Record(k, m, p) = self.get(h) else {
            panic!("expected record")
        };
        (*k, *m, *p)
    }
    pub fn page(&self, h: Hash) -> (u8, &[Entry]) {
        let Object::Page(level, rows) = self.get(h) else {
            panic!("expected page")
        };
        (*level, rows)
    }
    pub fn intern(&mut self, object: Object) -> Hash {
        let data = object.encode();
        let id = blake3::hash(&data);
        if let Some(old) = self.objects.get(&id) {
            assert_eq!(old.object, object);
            return id;
        }
        let bytes = data.len();
        self.bytes += bytes;
        self.written += bytes;
        if matches!(object, Object::Page(..)) {
            self.page_bytes += bytes;
        }
        object.edges(
            |h| self.objects.get_mut(&h).unwrap().refs += 1,
            |c| *self.chunks.entry(c).or_default() += 1,
        );
        // A newly staged object is collectable unless linked before the next batch.
        self.pending.push_back(id);
        self.objects.insert(
            id,
            Slot {
                object,
                refs: 0,
                queued: true,
                bytes,
            },
        );
        id
    }
    fn release(&mut self, h: Hash) {
        let s = self.objects.get_mut(&h).unwrap();
        s.refs = s.refs.checked_sub(1).unwrap();
        if s.refs == 0 && !s.queued {
            s.queued = true;
            self.pending.push_back(h);
        }
    }
    pub fn publish(&mut self, name: &str, h: Hash) {
        self.objects.get_mut(&h).unwrap().refs += 1;
        if let Some(old) = self.roots.insert(name.to_owned(), h) {
            self.release(old);
        }
    }
    pub fn root(&self, name: &str) -> Hash {
        self.roots[name]
    }
    pub fn remove(&mut self, name: &str) {
        let h = self.roots.remove(name).unwrap();
        self.release(h);
    }
    pub fn collect(&mut self, budget: usize) -> usize {
        let mut freed = 0;
        for _ in 0..budget {
            let Some(h) = self.pending.pop_front() else {
                break;
            };
            let s = self.objects.get_mut(&h).unwrap();
            s.queued = false;
            if s.refs != 0 {
                continue;
            }
            let s = self.objects.remove(&h).unwrap();
            self.bytes -= s.bytes;
            if matches!(s.object, Object::Page(..)) {
                self.page_bytes -= s.bytes;
            }
            let mut chunks = Vec::new();
            s.object
                .edges(|child| self.release(child), |c| chunks.push(c));
            for c in chunks {
                let n = self.chunks.get_mut(&c).unwrap();
                *n = n.checked_sub(1).unwrap();
                if *n == 0 {
                    self.chunks.remove(&c);
                }
            }
            freed += 1;
        }
        freed
    }
    pub fn drain(&mut self) -> usize {
        self.collect(usize::MAX)
    }
    pub fn check(&self) {
        assert!(self.pending.is_empty());
        let mut refs = HashMap::<Hash, usize>::new();
        let mut chunks = HashMap::<u64, usize>::new();
        for &r in self.roots.values() {
            *refs.entry(r).or_default() += 1;
        }
        let mut bytes = 0;
        for (&h, s) in &self.objects {
            let data = s.object.encode();
            assert_eq!(blake3::hash(&data), h);
            bytes += data.len();
            s.object.edges(
                |c| *refs.entry(c).or_default() += 1,
                |c| *chunks.entry(c).or_default() += 1,
            );
        }
        assert_eq!(bytes, self.bytes);
        assert_eq!(refs.len(), self.objects.len());
        for (h, r) in refs {
            assert_eq!(self.objects[&h].refs, r);
        }
        assert_eq!(chunks, self.chunks);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_payload_and_resurrection() {
        let mut db = Store::default();
        let m = db.intern(Object::Manifest(
            [1u64.to_le_bytes().as_slice(), &4u32.to_le_bytes()]
                .concat()
                .repeat(2),
        ));
        let a = db.intern(Object::Record(1, [1; 6], m));
        let b = db.intern(Object::Record(1, [2; 6], m));
        db.publish("a", a);
        db.publish("b", b);
        db.drain();
        assert_eq!(db.chunks[&1], 2);
        db.remove("a");
        db.publish("c", a);
        db.drain();
        db.check();
        db.remove("c");
        assert_eq!(db.collect(1), 1);
        db.check();
        assert_eq!(db.root("b"), b);
        db.remove("b");
        assert_eq!(db.drain(), 2);
        db.check();
        assert_eq!(db.bytes, 0);
    }
}
// One-time packing of the immutable base, then 100 independent durable root commits.
// No claim to implement a v3 loader, crash recovery or mutable-file transactions.
impl Store {
    pub fn pack(&self, path: &std::path::Path) -> super::Result<rusqlite::Connection> {
        use rusqlite::{params, Connection};
        std::fs::File::create_new(path)?;
        let mut db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
       CREATE TABLE objects(hash BLOB PRIMARY KEY, data BLOB NOT NULL, refs INTEGER NOT NULL) WITHOUT ROWID;
       CREATE TABLE roots(name TEXT PRIMARY KEY, hash BLOB NOT NULL) WITHOUT ROWID;")?;
        let tx = db.transaction()?;
        {
            let mut stmt = tx.prepare("INSERT INTO objects VALUES(?,?,?)")?;
            let mut sorted: Vec<_> = self.objects.iter().collect();
            sorted.sort_unstable_by_key(|(id, _)| *id.as_bytes());
            for (id, s) in sorted {
                stmt.execute(params![id.as_bytes(), s.object.encode(), s.refs as i64])?;
            }
        }
        for (name, hash) in &self.roots {
            tx.execute(
                "INSERT INTO roots VALUES(?,?)",
                params![name, hash.as_bytes()],
            )?;
        }
        tx.commit()?;
        Ok(db)
    }

    // Independently rebuild the reference graph from the fixture and compare every stored object.
    pub fn verify_snapshot(&self, path: &std::path::Path) -> super::Result {
        use rusqlite::{Connection, OpenFlags};
        self.check();
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(
            db.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?,
            "ok"
        );
        let mut query = db.prepare("SELECT name, hash FROM roots")?;
        let mut roots = query.query([])?;
        let mut seen = 0;
        while let Some(row) = roots.next()? {
            let name: String = row.get(0)?;
            assert_eq!(self.root(&name).as_bytes(), &row.get::<_, [u8; 32]>(1)?);
            seen += 1;
        }
        assert_eq!(seen, self.roots.len());
        let mut query = db.prepare("SELECT hash,data,refs FROM objects")?;
        let mut rows = query.query([])?;
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            let h = Hash::from_bytes(row.get(0)?);
            let s = &self.objects[&h];
            assert_eq!(s.refs as i64, row.get::<_, i64>(2)?);
            assert_eq!(s.object.encode(), row.get_ref(1)?.as_blob()?);
            seen += 1;
        }
        assert_eq!(seen, self.objects.len());
        Ok(())
    }

    pub fn checkpoint(&self, path: &std::path::Path) -> super::Result<serde_json::Value> {
        use rusqlite::{params, Connection};
        use std::time::Instant;
        let mut db = self.pack(path)?;
        let root = self.root("a");
        let size = |db: &Connection| {
            db.query_row(
                "SELECT page_count*page_size FROM pragma_page_count, pragma_page_size",
                [],
                |r| r.get::<_, i64>(0),
            )
        };
        let base = size(&db)?;
        let mut times = [Vec::new(), Vec::new()];
        let mut extra = 0;
        for (op, samples) in times.iter_mut().enumerate() {
            for i in 0..100 {
                let start = Instant::now();
                let tx = db.transaction()?;
                let name = format!("branch{i}");
                if op == 0 {
                    assert_eq!(
                        tx.execute(
                            "INSERT INTO roots SELECT ?,hash FROM roots WHERE name='a'",
                            [name]
                        )?,
                        1
                    );
                    assert_eq!(
                        tx.execute(
                            "UPDATE objects SET refs=refs+1 WHERE hash=?",
                            [root.as_bytes()]
                        )?,
                        1
                    );
                } else {
                    assert_eq!(
                        tx.execute(
                            "DELETE FROM roots WHERE name=? AND hash=?",
                            params![name, root.as_bytes()]
                        )?,
                        1
                    );
                    assert_eq!(
                        tx.execute(
                            "UPDATE objects SET refs=refs-1 WHERE hash=?",
                            [root.as_bytes()]
                        )?,
                        1
                    );
                }
                tx.commit()?;
                samples.push(super::ms(start));
            }
            if op == 0 {
                extra = size(&db)? - base;
            }
            samples.sort_by(f64::total_cmp);
        }
        drop(db);
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM roots", [], |r| r.get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT refs FROM objects JOIN roots USING(hash) WHERE name='a'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        Ok(
            serde_json::json!({"sqlite_bytes":base,"extra100":extra,"copy_p50_ms":times[0][49],"copy_p99_ms":times[0][98],
       "rm_p50_ms":times[1][49],"rm_p99_ms":times[1][98]}),
        )
    }
}
