//! Managed hard links require the Windows writer lease.
#![cfg(windows)]

use fs_dedup::{links, DedupStore, DedupWorkspaceBackend as Backend, StoreConfig};
use fs_winfsp::ops::{Path, WorkspaceOps};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "links-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let src = dir.join("source");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("Data"), vec![37; 1_500_000]).unwrap();
        fs::write(src.join("Other"), b"other").unwrap();
        let store = DedupStore::init(dir.join("store"), StoreConfig::default()).unwrap();
        store.import_dir(src, "main", 2, None).unwrap();
        Self(dir)
    }
    fn root(&self) -> PathBuf {
        self.0.join("store")
    }
    fn link(&self, src: &str, dst: &str) {
        links::edit(&self.root(), "main", src, Some(dst), true).unwrap()
    }
    fn check(&self) {
        let store = DedupStore::open(self.root()).unwrap();
        let s = store.fsck_with_options(false, true).unwrap();
        assert_eq!(
            (
                s.missing_chunks,
                s.corrupt_chunks,
                s.mismatched_refcounts,
                s.orphan_chunks,
                s.pack_accounting_fixed
            ),
            (0, 0, 0, 0, 0)
        );
        DedupStore::verify_stats_readonly(self.root()).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if fs::symlink_metadata(self.0.join("mount")).is_err() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn id(b: &Backend, path: &str) -> u64 {
    b.lookup_info(&Path::new(path.as_bytes())).unwrap().file_id
}

#[test]
fn revision_is_opt_in_and_atomic() {
    let f = Fixture::new();
    let root = f.root();
    let revision = || {
        let db =
            fs_dedup::meta::open_readonly_meta_connection(&root.join(fs_dedup::meta::META_FILE))
                .unwrap();
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    assert!(links::edit(&root, "main", "Data", Some("link"), false).is_err());
    for bad in [
        "DATA",
        "sub",
        "../p",
        "C:/file",
        "@other:link",
        "sub/CON",
        "missing/name",
    ] {
        assert!(links::edit(&root, "main", "Data", Some(bad), true).is_err());
        assert_eq!(revision(), 2);
    }
    assert!(links::edit(&root, "main", "sub", Some("folder"), true).is_err());
    f.link("data", "sub/Two");
    assert_eq!(revision(), 3);
    assert!(links::downgrade(&root).is_err());
    links::edit(&root, "main", "sub/two", Some("Three"), false).unwrap();
    let names = links::list(&root, "main", None).unwrap();
    assert_eq!(
        names.iter().map(|p| p.1.as_str()).collect::<Vec<_>>(),
        ["Data", "Three", "sub\\Two"]
    );
    assert!(names.iter().all(|(id, _)| *id == names[0].0));
    for p in ["Data", "Three", "sub/Two"] {
        links::edit(&root, "main", p, None, false).unwrap();
        f.check();
    }
    links::downgrade(&root).unwrap();
    assert_eq!(revision(), 2);
    f.check();
}

#[test]
fn aliases_survive_copy_replace_recursive_delete_clone_and_gc() {
    let f = Fixture::new();
    f.link("Data", "sub/A");
    f.link("Data", "sub/B");
    f.link("Other", "sub/C");
    let root = f.root();
    {
        let b = Backend::open_resident(&root, "main", 0).unwrap();
        let data = id(&b, "/Data");
        assert_eq!(id(&b, "/sub/A"), data);
        b.copy_tree("Data", "copy", Default::default()).unwrap();
        let copy = id(&b, "/copy");
        assert_ne!(copy, data);
        b.write(data, 0, b"shared").unwrap();
        assert_eq!(b.read(id(&b, "/sub/B"), 0, 6).unwrap(), b"shared");
        assert_eq!(b.read(copy, 0, 6).unwrap(), [37; 6]);
        b.rename(&Path::new(b"/copy"), &Path::new(b"/sub/A"), true)
            .unwrap();
        assert_eq!(id(&b, "/sub/A"), copy);
        assert_eq!(id(&b, "/sub/B"), data);
        b.flush().unwrap();
    }
    let store = DedupStore::open(&root).unwrap();
    store.clone_workspace("main", "clone").unwrap();
    {
        let b = Backend::open(store.clone(), "clone").unwrap();
        assert_eq!(id(&b, "/Data"), id(&b, "/sub/B"));
        b.write(id(&b, "/sub/B"), 0, b"cloned").unwrap();
        b.flush().unwrap();
    }
    {
        let b = Backend::open(store.clone(), "main").unwrap();
        b.remove_tree("sub", |_| false).unwrap();
        assert_eq!(b.read(id(&b, "/Data"), 0, 6).unwrap(), b"shared");
        assert_eq!(b.read(id(&b, "/Other"), 0, 5).unwrap(), b"other");
    }
    store.dedup_workspace(None, 0, |_, _| false).unwrap();
    store.gc(0).unwrap();
    drop(store);
    f.check();
    let b = Backend::open_resident(&root, "clone", 0).unwrap();
    assert_eq!(b.read(id(&b, "/Data"), 0, 6).unwrap(), b"cloned");
}

#[test]
fn delayed_release_and_interrupted_unlink_recovery() {
    let f = Fixture::new();
    f.link("Data", "alias");
    for path in ["Data", "Other"] {
        let b = Backend::open_resident(&f.root(), "main", 0).unwrap();
        let inode = id(&b, &format!("/{path}"));
        if path == "Data" {
            b.remove_at(0, b"alias", inode).unwrap();
        }
        b.unlink_open(0, path.as_bytes(), inode).unwrap();
        assert!(b
            .lookup_info(&Path::new(format!("/{path}").as_bytes()))
            .is_err());
        assert!(!b.read(inode, 0, 1).unwrap().is_empty());
        if path == "Data" {
            b.finish_unlink(inode).unwrap();
            assert!(b.get_info(inode).is_err());
        }
        // Drop without the final Close on the second iteration.
        drop(b);
        f.check();
        let b = Backend::open_resident(&f.root(), "main", 0).unwrap();
        assert!(b.get_info(inode).is_err());
    }
}

#[test]
fn update_replaces_changed_names_independently() {
    let f = Fixture::new();
    f.link("Data", "sub/A");
    f.link("Data", "sub/B");
    let src = f.0.join("source");
    fs::write(src.join("sub/A"), b"first").unwrap();
    fs::write(src.join("sub/B"), b"second").unwrap();
    let store = DedupStore::open(f.root()).unwrap();
    assert_eq!(
        store
            .import_dir_update(src, "main", 2, None)
            .unwrap()
            .errors,
        0
    );
    drop(store);
    f.check();
    let b = Backend::open_resident(&f.root(), "main", 0).unwrap();
    assert_eq!(b.read(id(&b, "/Data"), 0, 4).unwrap(), [37; 4]);
    assert_eq!(b.get_info(id(&b, "/sub/A")).unwrap().size, 5);
    assert_eq!(b.read(id(&b, "/sub/A"), 0, 5).unwrap(), b"first");
    assert_eq!(b.read(id(&b, "/sub/B"), 0, 6).unwrap(), b"second");
}

#[test]
fn live_winfsp_mount_managed_links() {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::process::Command;
    use std::time::Duration;

    for mode in ["sqlite", "resident"] {
        let f = Fixture::new();
        let root = f.root();
        let point = f.0.join("mount");
        let run = |args: &[&str]| {
            let output = Command::new(env!("CARGO_BIN_EXE_dedupfs"))
                .env("LOCALAPPDATA", &f.0)
                .arg("--store")
                .arg(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["link", "--upgrade", "Data", "sub/alias"]);
        run(&["link", "Data", "third"]);
        let mount = point.to_str().unwrap();
        run(&[
            "mount",
            "main",
            mount,
            "--daemon",
            "--fast-read",
            "--meta-mode",
            mode,
            "--dedup-interval",
            "0",
        ]);
        let result = std::panic::catch_unwind(|| {
            let a = point.join("Data");
            let b = point.join("sub/alias");
            let c = point.join("third");
            assert_eq!(
                fs::symlink_metadata(&b).unwrap().file_attributes() & 0x400,
                0
            );
            assert_eq!(fs::read(&b).unwrap().len(), 1_500_000);
            let exclusive = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&a)
                .unwrap();
            assert_eq!(
                fs::write(&b, b"denied").unwrap_err().raw_os_error(),
                Some(32)
            );
            drop(exclusive);
            assert_eq!(fs::read(&a).unwrap().len(), 1_500_000);
            fs::write(&a, b"changed").unwrap();
            assert_eq!(fs::metadata(&b).unwrap().len(), 7, "{mode} truncate");
            let read = fs::read(&b).unwrap();
            assert_eq!(read.len(), 7, "{mode} read");
            assert_eq!(read, b"changed");
            fs::write(&b, b"short").unwrap();
            assert_eq!(fs::metadata(&a).unwrap().len(), 5);
            fs::remove_file(&a).unwrap();
            assert_eq!(fs::read(&b).unwrap(), b"short");
            let d = point.join("renamed");
            fs::rename(&b, &d).unwrap();
            fs::rename(point.join("Other"), &c).unwrap();
            assert_eq!(fs::read(&c).unwrap(), b"other");
            assert_eq!(fs::metadata(&d).unwrap().len(), 5);
            assert_eq!(fs::read(&d).unwrap(), b"short");
            let mut held = fs::File::open(&d).unwrap();
            fs::remove_file(&d).unwrap();
            assert!(!d.exists());
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut held, &mut bytes).unwrap();
            assert_eq!(bytes, b"short");
        });
        run(&["umount", mount]);
        for _ in 0..200 {
            if !point.exists() && DedupStore::open(&root).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!point.exists());
        if let Err(e) = result {
            std::panic::resume_unwind(e)
        }
        f.check();
    }
}
