use super::*;
use fs_dedup::overlay::OverlayStore;
use fs_winfsp::ops::Kind;

// Reopen with no resident handles. Check the metadata graph, every live
// private binding and the length of its backing object (including the slab).
pub fn reopen(dir: &Path) -> Result {
    let (c, t) = disk::recover(&dir.join("p16.db"))?;
    t.check_files();
    assert_eq!(
        c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
        "ok"
    );
    let data = OverlayStore::new(dir.join("private"));
    let mut stmt = c.prepare("SELECT id,object,size FROM overlays")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let id = r.get::<_, i64>(0)? as u64;
        let obj = r.get::<_, i64>(1)? as u64;
        let size = r.get::<_, i64>(2)? as u64;
        assert_eq!(t.info(id).unwrap().kind, Kind::File);
        assert_eq!(data.file_len_if_exists(1, obj), Some(size));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use files::identity;
    use fs_semantics::disposition::Disposition;
    fn fresh(name: &str) -> Result<(std::path::PathBuf, Engine)> {
        let dir = env::temp_dir().join(format!("p16-{name}-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let e = Engine::new(&dir)?;
        Ok((dir, e))
    }
    #[test]
    fn copy_cancel_repeat_retire_reopen() -> Result {
        let (dir, e) = fresh("copy")?;
        let a = e.mkdir(&VPath::new(b"/main/assets")).unwrap();
        let b = e.mkdir(&VPath::new(b"/main/snapshots")).unwrap();
        e.mkdir(&VPath::new(b"/main/assets/sub")).unwrap();
        let h = e
            .create_or_open(&VPath::new(b"/main/assets/sub/file"), Disposition::Create)
            .unwrap()
            .file_id;
        let small = e
            .create_or_open(&VPath::new(b"/main/assets/a"), Disposition::Create)
            .unwrap()
            .file_id;
        e.write(small, 0, b"test").unwrap();
        let buf = vec![21; 3 * 1024 * 1024 + 13];
        e.write(h, 0, &buf).unwrap();
        let p = VPath::new(b"/main/snapshots/snapshot/sub/file");
        assert!(e.copy(a, a, b"cycle", |_| true).is_err());
        assert!(e.copy(a, b, b"snapshot", |x| x.bytes < 1 << 20).is_err());
        assert!(e.lookup_info(&p).is_err());
        for obj in 3..e.next.load(std::sync::atomic::Ordering::Relaxed) {
            assert!(!e.data.exists(1, obj));
        }
        let mut last = 0;
        let stats = e
            .copy(a, b, b"snapshot", |x| {
                assert!(x.bytes >= last && x.bytes <= x.total);
                last = x.bytes;
                if !x.published {
                    assert!(e.lookup_info(&p).is_err());
                }
                true
            })
            .unwrap();
        assert_eq!(
            (stats.files, stats.bytes, stats.published),
            (2, buf.len() as u64 + 4, true)
        );
        let other = e.lookup_info(&p).unwrap().file_id;
        assert_ne!(other, h);
        assert_eq!(e.read(other, 0, buf.len()).unwrap(), buf);
        e.write(h, 5, b"source").unwrap();
        e.write(other, 5, b"branch").unwrap();
        assert_eq!(e.read(h, 5, 6).unwrap(), b"source");
        e.flush().unwrap();
        e.retire(true).unwrap();
        assert!(e.get_info(other).is_err());
        assert!(e.read(other, 0, 1).is_err());
        assert_eq!(e.collect().unwrap(), 2);
        assert_eq!(e.copy(a, b, b"snapshot", |_| true).unwrap().files, 2);
        let new = e.lookup_info(&p).unwrap().file_id;
        assert_ne!(other, new);
        assert_eq!(e.read(new, 5, 6).unwrap(), b"source");
        e.set_size(h, 8).unwrap();
        e.set_size(h, 8192).unwrap();
        assert_eq!(e.read(h, 8, 8184).unwrap(), vec![0; 8184]);
        let parent = e.open_dir(&VPath::new(b"/main/assets/sub")).unwrap();
        e.remove_at(parent, b"file", h).unwrap();
        assert_eq!(e.collect().unwrap(), 1);
        assert_eq!(e.read(new, 5, 6).unwrap(), b"source");
        e.flush().unwrap();
        drop(e);
        reopen(&dir)?;
        let (c, t) = disk::recover(&dir.join("p16.db"))?;
        let object: i64 = c.query_row(
            "SELECT object FROM overlays WHERE id=?",
            [new as i64],
            |r| r.get(0),
        )?;
        let data = OverlayStore::new(dir.join("private"));
        assert_eq!(data.read_at(1, object as u64, 5, 6)?.as_slice(), b"source");
        drop((c, t, data));
        fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn failed_copy_publication_leaves_only_source_on_disk() -> Result {
        let (dir, e) = fresh("rollback")?;
        let h = e
            .create_or_open(&VPath::new(b"/main/file"), Disposition::Create)
            .unwrap()
            .file_id;
        e.write(h, 0, b"original").unwrap();
        e.flush().unwrap();
        e.meta.db.lock().unwrap().execute_batch(
            "CREATE TEMP TRIGGER inject BEFORE INSERT ON overlays
             BEGIN SELECT RAISE(ABORT,'publication failed'); END;",
        )?;
        assert!(e.copy(identity(1, 0), 0, b"copy", |_| true).is_err());
        drop(e);
        reopen(&dir)?;
        let (c, t) = disk::recover(&dir.join("p16.db"))?;
        assert!(t.named(b"copy").is_none());
        assert_eq!(t.child(identity(1, 0), b"file").unwrap().0, h);
        assert_eq!(
            c.query_row("SELECT count(*) FROM overlays", [], |r| r.get::<_, i64>(0))?,
            1
        );
        drop((c, t));
        fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn concurrent_copy_and_whole_write() -> Result {
        let (dir, e) = fresh("race")?;
        let id = e
            .create_or_open(&VPath::new(b"/main/db"), Disposition::Create)
            .unwrap()
            .file_id;
        e.write(id, 0, &[0; 8192]).unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 1..=24 {
                    barrier.wait();
                    e.write(id, 0, &[i; 8192]).unwrap();
                }
            });
            for i in 1..=24 {
                barrier.wait();
                e.copy(identity(1, 0), 0, b"copy", |_| true).unwrap();
                let other = e.lookup_info(&VPath::new(b"/copy/db")).unwrap().file_id;
                let v = e.read(other, 0, 8192).unwrap();
                assert!(v[0] == i - 1 || v[0] == i);
                assert!(v.iter().all(|&b| b == v[0]));
                e.retire(false).unwrap();
                e.collect().unwrap();
            }
        });
        e.flush().unwrap();
        drop(e);
        reopen(&dir)?;
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
