use super::{
    graph::{Entry, Object, Store},
    tree::Policy,
};
use std::collections::BTreeMap;

#[test]
fn fixed_pages() {
    exercise(false);
}
#[test]
fn key_boundaries() {
    exercise(true);
}

fn exercise(prolly: bool) {
    let p = Policy {
        prolly,
        target: 1024,
    };
    let mut db = Store::default();
    let m = db.intern(Object::Manifest(vec![]));
    let ids: Vec<_> = (0..5)
        .map(|i| db.intern(Object::Record(1, [i; 6], m)))
        .collect();
    for (i, &h) in ids.iter().enumerate() {
        db.publish(&format!("pinned{i}"), h);
    }
    let empty = p.build(&mut db, vec![]);
    let mut root = empty;
    let mut model = BTreeMap::new();
    let mut seed = 10u64;
    for step in 0..12000 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let n = if step < 1500 {
            step
        } else {
            (seed >> 32) % 3000
        };
        let name = format!("资产-{n:04}-{}", "x".repeat((n % 20) as usize));
        let r = Entry::new(name.as_bytes(), ids[(step % 5) as usize]);
        let key = r.key.clone();
        let change = if step >= 1500 && seed % 3 == 0 {
            model.remove(&key);
            None
        } else {
            model.insert(key.clone(), r.clone());
            Some(r)
        };
        root = p.edit(&mut db, root, &key, change);
        db.publish("branch", root);
        assert_eq!(db.lookup(root, &key), model.get(&key).map(|r| r.id));
        if step % 97 == 0 {
            let mut iter = model.values();
            db.visit(root, &mut |r| {
                assert_eq!(Some(r), iter.next());
                assert_eq!(db.lookup(root, &r.key), Some(r.id));
            });
            assert!(iter.next().is_none());
            if prolly {
                assert_eq!(root, p.build(&mut db, model.values().cloned().collect()));
            }
            db.drain();
            db.check();
        }
    }
    for key in model.keys().rev() {
        root = p.edit(&mut db, root, key, None);
        db.publish("branch", root);
        db.collect(64);
    }
    assert_eq!(root, empty);
    db.drain();
    db.check();
}

#[test]
fn fork_change_both_and_collect_one_edge_at_a_time() {
    for prolly in [false, true] {
        let p = Policy {
            prolly,
            target: 4096,
        };
        let mut db = Store::default();
        let payload = db.intern(Object::Manifest(vec![]));
        let original = db.intern(Object::Record(1, [1; 6], payload));
        let rows = (0..4096)
            .map(|i| Entry::new(format!("Asset-{i:04}").as_bytes(), original))
            .collect();
        let base = p.build(&mut db, rows);
        db.publish("src", base);
        db.publish("dst", base);
        db.drain();

        let a = db.intern(Object::Record(1, [2; 6], payload));
        let b = db.intern(Object::Record(1, [3; 6], payload));
        let key = b"ASSET-0012";
        let left = p.edit(&mut db, base, key, Some(Entry::new(b"Asset-0012", a)));
        let right = p.edit(&mut db, base, key, Some(Entry::new(b"asset-0012", b)));
        db.publish("src", left);
        db.publish("dst", right);
        db.drain();
        db.check();
        assert_eq!(db.lookup(left, key), Some(a));
        assert_eq!(db.lookup(right, key), Some(b));
        assert_eq!(&*db.entry(right, key).unwrap().name, b"asset-0012");
        assert_eq!(db.lookup(left, b"ASSET-4027"), Some(original));
        db.remove("src");
        db.publish("src", right);
        while db.collect(1) > 0 {
            assert_eq!(db.lookup(db.root("src"), key), Some(b));
            assert_eq!(db.lookup(db.root("dst"), b"ASSET-4027"), Some(original));
        }
        db.check();
        db.remove("dst");
        assert_eq!(db.drain(), 0);
        db.remove("src");
        db.drain();
        db.check();
        assert_eq!(db.bytes, 0);
    }
}

#[test]
fn key_cuts_converge_after_concentrated_splits() {
    for prolly in [false, true] {
        let p = Policy {
            prolly,
            target: 4096,
        };
        let mut db = Store::default();
        let m = db.intern(Object::Manifest(vec![]));
        let file = db.intern(Object::Record(1, [0; 6], m));
        let rows: Vec<_> = (0..4096)
            .map(|i| Entry::new(format!("X{i:06}").as_bytes(), file))
            .collect();
        let base = p.build(&mut db, rows.clone());
        db.publish("a", base);
        let mut h = base;
        for i in 0..500 {
            let r = Entry::new(format!("X000123-{i:05}").as_bytes(), file);
            h = p.edit(&mut db, h, &r.key.clone(), Some(r));
        }
        for i in (0..500).rev() {
            h = p.edit(&mut db, h, format!("X000123-{i:05}").as_bytes(), None);
        }
        db.publish("b", h);
        db.drain();
        db.check();
        let mut it = rows.iter();
        db.visit(h, &mut |r| assert_eq!(it.next(), Some(r)));
        assert!(it.next().is_none());
        if prolly {
            assert_eq!(h, base);
        }
    }
}
