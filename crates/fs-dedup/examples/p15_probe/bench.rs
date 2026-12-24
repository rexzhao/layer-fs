use super::{
    graph::{Entry, Object, Store},
    ms,
    sample::{Sample, Variant},
    tree::Policy,
    Result,
};
use blake3::Hash;
use serde_json::json;
use std::{path::Path, time::Instant};

fn find(db: &Store, mut h: Hash, path: &[Vec<u8>]) -> Option<Hash> {
    for (i, key) in path.iter().enumerate() {
        let id = db.lookup(h, key)?;
        if i + 1 == path.len() {
            return Some(id);
        }
        h = db.record(id).2;
    }
    None
}

#[derive(Clone, Copy)]
enum Edit {
    Write,
    Insert,
    Remove,
}

fn edit(db: &mut Store, p: Policy, h: Hash, path: &[Vec<u8>], op: Edit) -> Hash {
    let key = &path[0];

    // Recover the original spelling for case-insensitive keys.
    let row = db.entry(h, key).unwrap();
    let old = row.id;
    let mut name = row.name.to_vec();
    let (kind, mut meta, child) = db.record(old);
    let replacement = if path.len() > 1 {
        assert_eq!(kind, 2);
        let sub = edit(db, p, child, &path[1..], op);
        db.intern(Object::Record(2, meta, sub))
    } else {
        assert_eq!(kind, 1);
        match op {
            Edit::Write => {
                meta[4] += 1;
                let Object::Manifest(bytes) = db.get(child) else {
                    unreachable!()
                };
                let mut m = bytes.clone();
                m[7] ^= 1;
                let new = db.intern(Object::Manifest(m));
                db.intern(Object::Record(1, meta, new))
            }
            Edit::Insert => {
                name.push(b'~');
                old
            }
            Edit::Remove => {
                let mut key = key.clone();
                key.push(b'~');
                assert_eq!(db.lookup(h, &key), Some(old));
                return p.edit(db, h, &key, None);
            }
        }
    };
    let new = Entry::new(&name, replacement);
    p.edit(db, h, &new.key.clone(), Some(new))
}

// 7919 is prime. The sample holds at most 10,000 paths.
fn permuted(i: usize, n: usize) -> usize {
    (i * if n == 7919 { 7918 } else { 7919 }) % n
}

fn measure_edits(db: &mut Store, p: Policy, paths: &[Vec<Vec<u8>>]) -> serde_json::Value {
    let base = db.root("a");
    let bytes = db.bytes;
    let mut result = json!({});
    db.publish("b", base);
    for (op, label) in [
        (Edit::Write, "write"),
        (Edit::Insert, "insert"),
        (Edit::Remove, "remove"),
    ] {
        let mut root = db.root("b");
        let begin = db.written;
        let t = Instant::now();
        for i in 0..1000 {
            let path = &paths[permuted(i, paths.len())];
            root = edit(db, p, root, path, op);
            db.publish("b", root);
            db.collect(64);
        }
        let elapsed = ms(t);
        db.drain();
        result[label] =
            json!({"ms":elapsed,"new_bytes":db.written-begin,"live_extra":db.bytes-bytes});
        for i in 0..1000 {
            let mut path = paths[permuted(i, paths.len())].clone();
            let old = find(db, base, &path).unwrap();
            let current = find(db, root, &path).unwrap();
            if matches!(op, Edit::Write) {
                assert_ne!(old, current);
                assert_ne!(db.record(old).2, db.record(current).2);
            } else {
                assert_eq!(old, current);
                path.last_mut().unwrap().push(b'~');
                assert_eq!(find(db, base, &path), None);
                assert_eq!(
                    find(db, root, &path),
                    matches!(op, Edit::Insert).then_some(old)
                );
            }
        }
        if matches!(op, Edit::Write) {
            db.publish("b", base);
            db.drain();
        }
        if matches!(op, Edit::Remove) {
            result["restored"] = json!(root == base);
            if p.prolly {
                assert_eq!(root, base);
            }
        }
    }
    db.remove("b");
    db.drain();
    assert_eq!(db.bytes, bytes);
    result
}

fn count(db: &Store, h: Hash) -> usize {
    let mut files = 0;
    db.visit(h, &mut |r| {
        let (kind, _, child) = db.record(r.id);
        if kind == 2 {
            files += count(db, child);
        } else {
            files += 1;
        }
    });
    files
}

pub fn run(
    dir: &Path,
    shape: &str,
    method: &str,
    k: usize,
    output: &Path,
    pair: Option<&Path>,
) -> Result {
    if !matches!(shape, "wide" | "project")
        || !matches!(method, "btree" | "prolly")
        || ![4, 8, 16].contains(&k)
    {
        return Err("expected wide|project btree|prolly 4|8|16".into());
    }
    let p = Policy {
        prolly: method == "prolly",
        target: k * 1024,
    };
    let sample = Sample::load(dir, shape == "wide")?;
    let paths = sample.paths();
    let mut db = Store::default();
    let start = Instant::now();
    let base = sample.build(&mut db, p, Variant::Base);
    db.publish("a", base);
    db.drain();
    let build = ms(start);
    let bytes = db.bytes;
    let pages = db.page_bytes;
    let mut out = json!({"shape":shape,"method":method,"kib":k,"n":sample.count,"bytes":bytes,"pages":pages,"build_ms":build});
    if let Some(path) = pair {
        db.verify_snapshot(output)?;
        let other = sample.build(&mut db, p, Variant::Insert);
        db.publish("other", other);
        db.drain();
        drop(db.pack(path)?);
        db.verify_snapshot(path)?;
        println!(
            "{}",
            json!({"shape":shape,"method":method,"kib":k,"n":sample.count,"pair_bytes":std::fs::metadata(path)?.len(),"checked":true})
        );
        return Ok(());
    }
    let mut times = vec![];
    for _ in 0..3 {
        let t = Instant::now();
        for i in 0..50000 {
            let h = find(&db, base, &paths[permuted(i, paths.len())]).unwrap();
            std::hint::black_box(db.record(h));
        }
        times.push(ms(t));
    }
    out["read50k_ms"] = json!(times);
    let t = Instant::now();
    assert_eq!(count(&db, base), sample.count);
    out["walk_ms"] = json!(ms(t));
    out["edits"] = measure_edits(&mut db, p, &paths);
    for (v, label) in [
        (Variant::Insert, "insert"),
        (Variant::Change, "change"),
        (Variant::Touch, "touch"),
    ] {
        let start = Instant::now();
        let h = sample.build(&mut db, p, v);
        db.publish("other", h);
        db.drain();
        out[label] =
            json!({"ms":ms(start),"extra":db.bytes-bytes,"page_extra":db.page_bytes-pages});
        let expected = if label == "insert" {
            (sample.count + 900) / 1000
        } else {
            0
        };
        assert_eq!(count(&db, h), sample.count + expected);
        db.remove("other");
        db.drain();
        assert_eq!(db.bytes, bytes);
    }
    for i in 0..100 {
        db.publish(&format!("clone{i}"), base);
    }
    assert_eq!(db.bytes, bytes);
    db.remove("a");
    for i in 1..100 {
        db.remove(&format!("clone{i}"));
    }
    assert_eq!(db.drain(), 0);
    db.publish("a", db.root("clone0"));
    db.remove("clone0");
    db.drain();
    db.check();
    if output != Path::new("-") {
        out["checkpoint"] = db.checkpoint(output)?;
    }
    let t = Instant::now();
    db.remove("a");
    out["unlink_ms"] = json!(ms(t));
    let t = Instant::now();
    let mut freed = 0;
    loop {
        let n = db.collect(1024);
        freed += n;
        if n < 1024 {
            break;
        }
    }
    out["gc_ms"] = json!(ms(t));
    out["freed"] = json!(freed);
    db.check();
    assert_eq!(db.bytes, 0);
    println!("{out}");
    Ok(())
}
