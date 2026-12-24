//! A single-writer experimental WAL file. Zero-reference pages are the durable GC queue.
//! One SQLite transaction covers root publication, page bodies, edge counts and allocation.
use crate::blocks::Payloads;
use crate::{
    pages::{Head, Page, Tree},
    Result,
};
use rusqlite::{params, Connection, OpenFlags};
use std::path::Path;

fn encode(p: &Page) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + p.size);
    out.push(p.level);
    for (k, v) in &p.rows {
        out.extend(u16::try_from(k.len()).unwrap().to_le_bytes());
        out.extend(u32::try_from(v.len()).unwrap().to_le_bytes());
        out.extend(k);
        out.extend(v);
    }
    out
}
fn decode(data: &[u8], refs: usize) -> Page {
    let mut rows = Vec::new();
    let mut buf = &data[1..];
    while !buf.is_empty() {
        let k = u16::from_le_bytes(buf[..2].try_into().unwrap()) as usize;
        let v = u32::from_le_bytes(buf[2..6].try_into().unwrap()) as usize;
        rows.push((buf[6..6 + k].to_vec(), buf[6 + k..6 + k + v].to_vec()));
        buf = &buf[6 + k + v..];
    }
    Page::new(data[0], rows, refs)
}
pub fn new(path: &Path, size: usize) -> Result<(Connection, Tree)> {
    std::fs::File::create_new(path)?;
    let mut c = connect(path, Some(size))?;
    c.execute_batch("CREATE TABLE state(target INTEGER, page INTEGER, branch INTEGER, inode INTEGER);
 CREATE TABLE pages(id INTEGER PRIMARY KEY,refs INTEGER NOT NULL CHECK(refs>=0),body BLOB NOT NULL,hash BLOB NOT NULL);
 CREATE INDEX gc ON pages(id) WHERE refs=0;
 CREATE TABLE scopes(idx INTEGER PRIMARY KEY, parent BLOB NOT NULL UNIQUE);
 CREATE TABLE heads(id INTEGER PRIMARY KEY,name BLOB NOT NULL UNIQUE,root INTEGER NOT NULL);
 INSERT INTO state VALUES(0,0,0,0);")?;
    let mut t = Tree::new(size);
    t.payloads = Payloads::open(path, true)?.into();
    save(&mut c, &mut t)?;
    Ok((c, t))
}
fn connect(path: &Path, size: Option<usize>) -> Result<Connection> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    if let Some(size) = size {
        c.pragma_update(None, "page_size", size as i64)?;
    }
    c.execute_batch("PRAGMA cache_size=-32768;PRAGMA locking_mode=EXCLUSIVE;PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL;PRAGMA wal_autocheckpoint=4096;")?;
    Ok(c)
}
pub fn recover(path: &Path) -> Result<(Connection, Tree)> {
    let c = connect(path, None)?;
    let mut t = c.query_row("SELECT * FROM state", [], |r| {
        Ok(Tree {
            target: r.get::<_, u32>(0)? as usize,
            last_page: r.get::<_, i64>(1)? as u64,
            last_branch: r.get(2)?,
            last_inode: r.get(3)?,
            ..Tree::default()
        })
    })?;
    {
        t.payloads = Payloads::open(path, false)?.into();
        let mut s = c.prepare("SELECT id,refs,body,hash FROM pages")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let id = r.get::<_, i64>(0)? as u64;
            let refs = r.get::<_, i64>(1)? as usize;
            if refs == 0 {
                t.pending.insert(id);
            }
            let bytes = r.get_ref(2)?.as_blob()?;
            if blake3::hash(bytes).as_bytes() != r.get_ref(3)?.as_blob()? {
                return Err("corrupt page".into());
            }
            t.pages.insert(id, decode(bytes, refs));
        }
        let scopes = t.scopes.get_mut().unwrap();
        let mut s = c.prepare("SELECT idx,parent FROM scopes ORDER BY idx")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            assert_eq!(r.get::<_, u32>(0)? as usize, scopes.parents.len());
            scopes.id(crate::pages::number(r.get_ref(1)?.as_blob()?));
        }
        scopes.saved = scopes.parents.len();
        let mut s = c.prepare("SELECT * FROM heads")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            t.heads.insert(
                r.get(0)?,
                Head {
                    name: r.get(1)?,
                    root: r.get::<_, i64>(2)? as u64,
                },
            );
        }
    }
    t.rebuild_slots()?;
    t.check();
    Ok((c, t))
}
// Snapshot only the commit delta. A second batch cannot overtake this one.
// Payload IDs never change contents and remain readable until publication.
pub fn detach(t: &mut Tree) -> Tree {
    use std::mem::take;
    let mut batch = Tree {
        target: t.target,
        last_page: t.last_page,
        last_inode: t.last_inode,
        last_branch: t.last_branch,
        dirty: take(&mut t.dirty),
        counts: take(&mut t.counts),
        changed: take(&mut t.changed),
        retired: take(&mut t.retired),
        staged: take(&mut t.staged),
        payloads: t.payloads.clone(),
        ..Tree::default()
    };
    t.flying.clone_from(&batch.staged);
    for id in &batch.dirty {
        if let Some(page) = t.pages.get(id) {
            batch.pages.insert(*id, page.clone());
        }
    }
    for id in batch.counts.difference(&batch.dirty) {
        batch.pages.insert(
            *id,
            Page {
                refs: t.pages[id].refs,
                ..Page::default()
            },
        );
    }
    for id in &batch.changed {
        if let Some(h) = t.heads.get(id) {
            batch.heads.insert(*id, h.clone());
        }
    }
    let src = t.scopes.get_mut().unwrap();
    let dst = batch.scopes.get_mut().unwrap();
    dst.offset = src.saved;
    dst.parents = src.parents[src.saved..].to_vec();
    src.saved = src.parents.len();
    batch
}
pub fn save(c: &mut Connection, t: &mut Tree) -> rusqlite::Result<()> {
    let scopes = t.scopes.get_mut().unwrap();
    if scopes.saved == scopes.parents.len()
        && t.changed.is_empty()
        && t.dirty.is_empty()
        && t.counts.is_empty()
    {
        return Ok(());
    }
    t.payloads
        .write(&t.staged)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    #[cfg(test)]
    crash("data");
    let tx = c.transaction()?;
    for i in scopes.saved..scopes.parents.len() {
        tx.execute(
            "INSERT INTO scopes VALUES(?,?)",
            params![(scopes.offset + i) as i64, scopes.parents[i].to_be_bytes()],
        )?;
    }
    {
        let mut up=tx.prepare_cached("INSERT INTO pages VALUES(?,?,?,?) ON CONFLICT(id) DO UPDATE SET refs=excluded.refs,body=excluded.body,hash=excluded.hash")?;
        let mut del = tx.prepare_cached("DELETE FROM pages WHERE id=?")?;
        let mut count = tx.prepare_cached("UPDATE pages SET refs=? WHERE id=?")?;
        let mut ids: Vec<_> = t.dirty.iter().copied().collect();
        ids.sort_unstable();
        for id in ids {
            if let Some(p) = t.pages.get(&id) {
                let blob = encode(p);
                up.execute(params![
                    id as i64,
                    p.refs as i64,
                    &blob,
                    blake3::hash(&blob).as_bytes()
                ])?;
            } else {
                del.execute([id as i64])?;
            }
        }
        for id in t.counts.difference(&t.dirty) {
            assert_eq!(
                count.execute(params![t.pages[id].refs as i64, *id as i64])?,
                1
            );
        }
    }
    for &id in &t.changed {
        tx.execute("DELETE FROM heads WHERE id=?", [id])?;
    }
    for &id in &t.changed {
        if let Some(h) = t.heads.get(&id) {
            tx.execute(
                "INSERT INTO heads VALUES(?,?,?)",
                params![id, &h.name, h.root as i64],
            )?;
        }
    }
    tx.execute(
        "UPDATE state SET target=?,page=?,branch=?,inode=?",
        params![
            t.target as i64,
            t.last_page as i64,
            t.last_branch,
            t.last_inode
        ],
    )?;
    #[cfg(test)]
    crash("before");
    tx.commit()?;
    #[cfg(test)]
    crash("after");
    scopes.saved = scopes.parents.len();
    t.payloads.committed(&t.staged, &mut t.retired);
    t.staged.clear();
    t.dirty.clear();
    t.changed.clear();
    t.counts.clear();
    Ok(())
}
#[cfg(test)]
fn crash(point: &str) {
    if std::env::var("P15_INJECT").as_deref() == Ok(point) {
        std::process::exit(37);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::identity;
    use fs_winfsp::ops::Kind;
    #[test]
    fn spill_and_corruption() -> Result {
        let path = std::env::temp_dir().join(format!("p15-spill-{}.db", std::process::id()));
        let (mut c, mut t) = new(&path, 8192)?;
        let h = t
            .create(identity(1, 0), b"large", Kind::File)
            .unwrap()
            .file_id;
        for i in 0..16384u64 {
            t.write_at(h, i * 4096, &[(i % 251) as u8; 4096]).unwrap();
            if t.staged.len() >= crate::blocks::WATERMARK {
                save(&mut c, &mut t)?;
            }
        }
        t.fork(1, b"copy");
        t.resize(h, 100).unwrap();
        t.write_at(h, 50, b"private").unwrap();
        t.collect(usize::MAX);
        save(&mut c, &mut t)?;
        drop((c, t));
        let (c, t) = recover(&path)?;
        let mut block = [0; 4096];
        for i in 0..16384u64 {
            let pos = i * 8111 % 16384;
            assert_eq!(
                t.read_at(identity(2, h as u32), pos * 4096, &mut block)
                    .unwrap(),
                4096
            );
            assert_eq!(block, [(pos % 251) as u8; 4096]);
        }
        assert_eq!(t.payloads.stats(), (2048, 16384));
        assert_eq!(t.read_at(h, 0, &mut block).unwrap(), 100);
        assert_eq!(&block[50..57], b"private");
        let slot =
            crate::pages::number(&t.get(1, &[2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap()[..8]);
        let data =
            fs_dedup::parallel_io::ParallelFile::open_existing_rw(&path.with_extension("blocks"))?;
        data.write_all_at(slot * 4096, b"bad")?;
        drop(data);
        drop((c, t));
        let (_, t) = recover(&path)?;
        assert!(t.read_at(h, 0, &mut block).is_err());
        drop(t);
        std::fs::remove_file(path.with_extension("blocks"))?;
        std::fs::remove_file(path)?;
        Ok(())
    }
    #[test]
    fn nested_snapshot() -> Result {
        for size in [4096, 8192] {
            let path =
                std::env::temp_dir().join(format!("p15-nested-{}-{size}.db", std::process::id()));
            let (mut c, mut t) = new(&path, size)?;
            let root = identity(1, 0);
            let a = t.create(root, b"src", Kind::Directory).unwrap().file_id;
            let b = t.create(root, b"dest", Kind::Directory).unwrap().file_id;
            let sub = t.create(a, b"inner", Kind::Directory).unwrap().file_id;
            let h = t.create(sub, b"file", Kind::File).unwrap().file_id;
            t.write_at(h, 0, &[1; 8192]).unwrap();
            assert!(t.clone_dir(a, sub, b"cycle").is_err());
            assert!(t.clone_dir(a, root, b"SRC").is_err());
            let copy = t.clone_dir(a, b, b"copy").unwrap();
            let child = t.child(copy, b"inner").unwrap().0;
            let f = t.child(child, b"file").unwrap().0;
            assert_ne!(h, f);
            t.write_at(h, 4094, b"test").unwrap();
            t.write_at(f, 10, b"copy").unwrap();
            let more = t.clone_dir(child, root, b"again").unwrap();
            let other = t.child(more, b"file").unwrap().0;
            t.remove(b, b"copy", copy, true).unwrap();
            assert!(t.info(f).is_err());
            assert_ne!(t.clone_dir(a, b, b"copy").unwrap(), copy);
            t.collect(usize::MAX);
            save(&mut c, &mut t)?;
            drop(t);
            drop(c);
            let (c, mut t) = recover(&path)?;
            assert_eq!(t.child(more, b"file").unwrap().0, other);
            let mut v = [0; 8192];
            t.read_at(other, 0, &mut v).unwrap();
            assert_eq!(&v[10..14], b"copy");
            assert_eq!(&v[4094..4098], &[1; 4]);
            t.read_at(h, 0, &mut v).unwrap();
            assert_eq!(&v[4094..4098], b"test");
            assert_eq!(&v[10..14], &[1; 4]);
            t.check_files();
            t.unlink(1);
            t.collect(usize::MAX);
            assert!(t.pages.is_empty());
            drop(t);
            drop(c);
            std::fs::remove_file(path.with_extension("blocks"))?;
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
    #[test]
    fn crash_and_resume() -> Result {
        if let Ok(file) = std::env::var("P15_CHILD_DB") {
            let (mut c, mut t) = recover(Path::new(&file))?;
            match std::env::var("P15_OP")?.as_str() {
                "fork" => {
                    t.fork(1, b"snapshot");
                    t.write_at(identity(1, 1), 0, &[2; 8192]).unwrap();
                }
                "remove" => t.unlink(1),
                "gc" => {
                    assert_eq!(t.collect(1), 1);
                }
                _ => unreachable!(),
            }
            save(&mut c, &mut t)?;
            panic!("injection missing");
        }
        let path = std::env::temp_dir().join(format!("p15-crash-{}.db", std::process::id()));
        let (mut c, mut t) = new(&path, 8192)?;
        let file = t.create(identity(1, 0), b"x", Kind::File).unwrap().file_id;
        t.write_at(file, 0, &vec![1; 512 * 1024]).unwrap();
        t.collect(usize::MAX);
        save(&mut c, &mut t)?;
        drop(t);
        drop(c);
        for op in ["fork", "remove", "gc"] {
            for point in ["data", "before", "after"] {
                let code = std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", "disk::tests::crash_and_resume"])
                    .env("P15_CHILD_DB", &path)
                    .env("P15_INJECT", point)
                    .env("P15_OP", op)
                    .output()?;
                assert_eq!(
                    code.status.code(),
                    Some(37),
                    "{}",
                    String::from_utf8_lossy(&code.stderr)
                );
                let (db, t) = recover(&path)?;
                let applied = point == "after";
                assert_eq!(
                    t.heads.contains_key(&1),
                    op == "fork" || op == "remove" && !applied
                );
                let mut buf = vec![0; 512 * 1024];
                if op != "fork" || applied {
                    assert_eq!(t.read_at(identity(2, 1), 0, &mut buf).unwrap(), buf.len());
                    assert!(buf.iter().all(|&x| x == 1));
                }
                if op == "fork" {
                    assert_eq!(t.heads.len(), if applied { 2 } else { 1 });
                    t.read_at(file, 0, &mut buf).unwrap();
                    assert!(buf[..8192]
                        .iter()
                        .all(|&x| x == if applied { 2 } else { 1 }));
                }
                assert_eq!(
                    db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
                    "ok"
                );
            }
        }
        let (mut c, mut t) = recover(&path)?;
        t.unlink(2);
        while t.collect(11) > 0 {
            save(&mut c, &mut t)?;
        }
        drop(t);
        drop(c);
        let (c, t) = recover(&path)?;
        assert!(t.pages.is_empty() && t.pending.is_empty());
        drop(t);
        drop(c);
        std::fs::remove_file(path.with_extension("blocks"))?;
        std::fs::remove_file(path)?;
        Ok(())
    }
}
