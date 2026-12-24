//! An exclusive experimental WAL file. Zero-reference pages are the durable GC queue.
//! One SQLite transaction covers root publication, page bodies, edge counts and allocation.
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
    let mut c = connect(path)?;
    c.execute_batch("CREATE TABLE state(target INTEGER, page INTEGER, branch INTEGER, inode INTEGER);
 CREATE TABLE pages(id INTEGER PRIMARY KEY,refs INTEGER NOT NULL CHECK(refs>=0),body BLOB NOT NULL,hash BLOB NOT NULL);
 CREATE INDEX gc ON pages(id) WHERE refs=0;
 CREATE TABLE heads(id INTEGER PRIMARY KEY,name BLOB NOT NULL UNIQUE,root INTEGER NOT NULL);
 INSERT INTO state VALUES(0,0,0,0);")?;
    let mut t = Tree::new(size);
    save(&mut c, &mut t)?;
    Ok((c, t))
}
fn connect(path: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    c.execute_batch("PRAGMA page_size=8192;PRAGMA cache_size=-32768;PRAGMA locking_mode=EXCLUSIVE;PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL;PRAGMA wal_autocheckpoint=4096;")?;
    Ok(c)
}
pub fn recover(path: &Path) -> Result<(Connection, Tree)> {
    let c = connect(path)?;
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
        let mut s = c.prepare("SELECT id,refs,body,hash FROM pages")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let id = r.get::<_, i64>(0)? as u64;
            let refs = r.get::<_, i64>(1)? as usize;
            let bytes = r.get_ref(2)?.as_blob()?;
            if blake3::hash(bytes).as_bytes() != r.get_ref(3)?.as_blob()? {
                return Err("corrupt page".into());
            }
            if refs == 0 {
                t.pending.insert(id);
            }
            t.pages.insert(id, decode(bytes, refs));
        }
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
    t.check();
    Ok((c, t))
}
pub fn save(c: &mut Connection, t: &mut Tree) -> rusqlite::Result<()> {
    if t.changed.is_empty() && t.dirty.is_empty() && t.counts.is_empty() {
        return Ok(());
    }
    let tx = c.transaction()?;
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
        drop(c);
        for op in ["fork", "remove", "gc"] {
            for point in ["before", "after"] {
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
        drop(c);
        let (c, t) = recover(&path)?;
        assert!(t.pages.is_empty() && t.pending.is_empty());
        drop(c);
        std::fs::remove_file(path)?;
        Ok(())
    }
}
