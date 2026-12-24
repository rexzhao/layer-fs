use super::{fixture, ms, Result};
use fs_dedup::{CopyOptions, DedupStore, DedupWorkspaceBackend};
use fs_winfsp::{ops::Path as VPath, WorkspaceOps};
use serde_json::json;
use std::{fs, path::Path, time::Instant};

pub fn run(dir: &Path, n: usize) -> Result {
    if !(4096..=1_000_000).contains(&n) {
        return Err("expected 4096..1000000".into());
    }
    fs::create_dir(dir)?;
    let root = dir.join("v2");
    fixture::generate_wide(&root, 2 * n, n)?;
    let store = DedupStore::open(&root)?;
    let b = DedupWorkspaceBackend::open(store.clone(), "main")?;
    b.mkdir(&VPath::new(b"/project")).unwrap();
    for i in 2..=65 {
        let name = format!("/Dir_{i:08}");
        b.rename(
            &VPath::new(name.as_bytes()),
            &VPath::new(format!("/project{name}").as_bytes()),
            false,
        )
        .unwrap();
    }
    // Export the exact test inputs, including times and original spelling. No paths into a live store.
    fs::File::create_new(dir.join("input.db"))?;
    let db = store.open_conn()?;
    db.execute(
        "ATTACH DATABASE ? AS sample",
        [dir.join("input.db").to_str().unwrap()],
    )?;
    db.execute_batch(
        "CREATE TABLE sample.entries AS
 SELECT d.parent_id AS parent,display_name(d.folded_name,d.case_mask) AS name,
 d.child_id AS id,d.kind AS kind,i.size AS size,i.attributes AS attr,
 i.created_ns AS created,i.accessed_ns AS accessed,i.written_ns AS written,i.changed_ns AS changed,
 i.manifest AS manifest FROM dentries d JOIN inode_payloads i
 ON d.ws_id=i.ws_id AND d.child_id=i.inode_id ORDER BY d.parent_id,d.folded_name;
 DETACH DATABASE sample;",
    )?;
    drop(db);
    for src in ["Dir_00000001", "project"] {
        for r in 0..3 {
            let t = Instant::now();
            let count = DedupStore::subtree_summary_readonly(&root, "main", src)?;
            let scan = ms(t);
            assert_eq!(count.files, n as u64);
            let t = Instant::now();
            let cp = b.copy_tree(src, "tmpcopy", CopyOptions::default())?;
            let copy = ms(t);
            assert_eq!((cp.files, cp.overlay_bytes), (n as u64, 0));
            let t = Instant::now();
            let rm = b.remove_tree("tmpcopy", |_| false)?;
            let delete = ms(t);
            assert_eq!((rm.files, rm.released_chunks), (n as u64, 0));
            println!(
                "{}",
                json!({"v2":src,"files":n,"round":r,"scan_ms":scan,"copy_ms":copy,"delete_ms":delete})
            );
        }
    }
    drop(b);
    let ck = store.fsck_with_options(false, true)?;
    assert_eq!(
        ck.missing_chunks
            + ck.mismatched_refcounts
            + ck.orphan_chunks
            + ck.pack_accounting_diffs
            + ck.corrupt_chunks,
        0
    );
    drop(store);
    DedupStore::verify_stats_readonly(&root)?;
    fs::write(root.join(".p3-fixture"), b"disposable-v2")?;
    println!("{}", json!({"checked":n}));
    Ok(())
}
