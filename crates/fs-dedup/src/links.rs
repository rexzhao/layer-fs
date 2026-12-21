//! Offline hard links. The v2 container and packs stay unchanged. SQLite revision
//! 3 fences older writers which would free an inode on the first unlink.
use crate::error::{Error, Result};
use crate::meta::{self, KIND_DIR, KIND_FILE, ROOT_INODE};
use crate::DedupStore;
use fs_semantics::name::fold_bytes;
use rusqlite::{params, Connection};
use std::path::Path;

pub(crate) const REVISION: u32 = 3;

pub(crate) fn enabled(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row("PRAGMA user_version", [], |r| {
        Ok(r.get::<_, u32>(0)? == REVISION)
    })
}

pub(crate) fn linked(db: &Connection, ws: u64, id: u64) -> rusqlite::Result<bool> {
    db.prepare_cached("SELECT EXISTS(SELECT 1 FROM dentries WHERE ws_id=? AND child_id=?)")?
        .query_row([ws as i64, id as i64], |r| r.get(0))
}

pub(crate) fn multiple(db: &Connection, ws: u64, id: u64) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM dentries WHERE ws_id=? AND child_id=? LIMIT 1 OFFSET 1)",
    )?
    .query_row([ws as i64, id as i64], |r| r.get(0))
}

fn parent(db: &Connection, ws: u64, path: &str) -> Result<(u64, String)> {
    let raw = path.replace('/', "\\");
    if raw.starts_with('\\')
        || raw.ends_with('\\')
        || raw.split('\\').any(|s| matches!(s, "." | ".." | ""))
    {
        return Err(Error::InvalidInput(format!(
            "expected workspace-relative file path: {path}"
        )));
    }
    let mut parts = fs_windows::path::normalize(&format!("\\{raw}"))
        .map_err(|_| Error::InvalidInput(format!("invalid file path: {path}")))?
        .components;
    let name = parts
        .pop()
        .ok_or_else(|| Error::InvalidInput("empty link name".into()))?;
    let folded = parts
        .iter()
        .map(|s| fold_bytes(s.as_bytes()))
        .collect::<Vec<_>>();
    let Some((id, KIND_DIR)) = crate::copy::walk(db, ws, &folded)? else {
        return Err(Error::NotFound(format!("parent of {path}")));
    };
    if id != ROOT_INODE && crate::reparse::load(db, ws, id)?.is_some() {
        return Err(Error::InvalidInput(
            "cannot link into a reparse point".into(),
        ));
    }
    Ok((id, name))
}

fn file(db: &Connection, ws: u64, path: &str) -> Result<(u64, Vec<u8>, u64)> {
    let (dir, name) = parent(db, ws, path)?;
    let key = fold_bytes(name.as_bytes());
    let Some((id, kind)) = crate::copy::lookup_child(db, ws, dir, &key)? else {
        return Err(Error::NotFound(path.into()));
    };
    if kind != KIND_FILE || crate::reparse::load(db, ws, id)?.is_some() {
        return Err(Error::InvalidInput(
            "only regular files can be linked".into(),
        ));
    }
    Ok((dir, key, id))
}

/// Edit one name under the exclusive writer lease. No mounted client may have
/// cached the old namespace or still be using the v2 deletion rules.
pub fn edit(
    root: &Path,
    workspace: &str,
    source: &str,
    dest: Option<&str>,
    upgrade: bool,
) -> Result<()> {
    let store = DedupStore::open_for_mount(root, 0, true, false)?;
    let mut db = store.lock_meta();
    let tx = meta::begin_write_tx(&mut db)?;
    let ws = meta::find_workspace_id(&tx, workspace)?;
    let (src_dir, src_key, id) = file(&tx, ws, source)?;
    if !enabled(&tx)? {
        if !upgrade || dest.is_none() {
            return Err(Error::InvalidInput("first link requires --upgrade (SQLite revision 3, older clients will refuse this store)".into()));
        }
        verify(&tx)?;
        tx.execute_batch(
            "CREATE TABLE pending_unlinks(
            ws_id INTEGER NOT NULL, inode_id INTEGER NOT NULL,
            PRIMARY KEY(ws_id,inode_id)) WITHOUT ROWID;",
        )?;
        tx.pragma_update(None, "user_version", REVISION)?;
    }
    let ts = meta::now_ns();
    let mut overlays = Vec::new();
    let dir = if let Some(dst) = dest {
        let (dir, name) = parent(&tx, ws, dst)?;
        let key = fold_bytes(name.as_bytes());
        if crate::copy::lookup_child(&tx, ws, dir, &key)?.is_some() {
            return Err(Error::AlreadyExists(dst.into()));
        }
        tx.execute(
            "INSERT INTO dentries(ws_id,parent_id,folded_name,case_mask,child_id,kind)
            VALUES (?1,?2,?3,case_mask(?4),?5,?6)",
            params![
                ws as i64,
                dir as i64,
                key,
                name.as_bytes(),
                id as i64,
                KIND_FILE
            ],
        )?;
        tx.execute("UPDATE inodes SET changed_ns=?, pinned_overlay=max(pinned_overlay,?) WHERE ws_id=? AND inode_id=?",
            params![ts,meta::is_hot_db_name(&name),ws as i64,id as i64])?;
        dir
    } else {
        DedupStore::delete_subtree(&tx, ws, src_dir, &src_key, id, KIND_FILE, &mut overlays)?;
        src_dir
    };
    tx.execute(
        "UPDATE inodes SET written_ns=?1,changed_ns=?1 WHERE ws_id=?2 AND inode_id=?3",
        params![ts, ws as i64, dir as i64],
    )?;
    tx.commit()?;
    drop(db);
    for id in overlays {
        store.overlay().remove_file(ws, id)?;
    }
    Ok(())
}

/// Restore v2 compatibility only when no workspace requires revision 3.
pub fn downgrade(root: &Path) -> Result<()> {
    let store = DedupStore::open_for_mount(root, 0, true, false)?;
    let mut db = store.lock_meta();
    let tx = meta::begin_write_tx(&mut db)?;
    if enabled(&tx)? {
        let shared: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM dentries GROUP BY ws_id,child_id HAVING count(*) > 1)",
            [],
            |r| r.get(0),
        )?;
        if shared {
            return Err(Error::InvalidInput(
                "hard links still exist in this store".into(),
            ));
        }
        verify(&tx)?;
        tx.execute_batch("DROP TABLE pending_unlinks")?;
        tx.pragma_update(None, "user_version", meta::STORE_FORMAT_VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

/// Report actual stored spelling. Ascend only through single-parent directories.
pub fn list(root: &Path, workspace: &str, path: Option<&str>) -> Result<Vec<(u64, String)>> {
    DedupStore::read_config(root)?;
    let mut db = meta::open_readonly_meta_connection(&root.join(meta::META_FILE))?;
    let tx = db.transaction()?;
    let ws = meta::find_workspace_id(&tx, workspace)?;
    let ids = if let Some(p) = path {
        vec![file(&tx, ws, p)?.2]
    } else {
        let mut q = tx.prepare("SELECT child_id FROM dentries WHERE ws_id=? AND kind=1 GROUP BY child_id HAVING count(*)>1")?;
        let ids = q
            .query_map([ws as i64], |r| Ok(r.get::<_, i64>(0)? as u64))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids
    };
    let mut result = Vec::new();
    let mut q = tx.prepare("SELECT parent_id,display_name(folded_name,case_mask) FROM dentries WHERE ws_id=? AND child_id=?")?;
    for id in ids {
        let mut rows = q.query([ws as i64, id as i64])?;
        while let Some(r) = rows.next()? {
            let mut dir: i64 = r.get(0)?;
            let mut names = vec![r.get::<_, Vec<u8>>(1)?];
            let mut seen = std::collections::HashSet::new();
            while dir != ROOT_INODE as i64 {
                if !seen.insert(dir) {
                    return Err(Error::Corrupt("directory cycle".into()));
                }
                let (up, name) = tx.prepare_cached("SELECT parent_id,display_name(folded_name,case_mask) FROM dentries WHERE ws_id=? AND child_id=?")?
                    .query_row([ws as i64,dir],|r|Ok((r.get(0)?,r.get(1)?)))?;
                names.push(name);
                dir = up;
            }
            names.reverse();
            result.push((
                id,
                String::from_utf8(names.join(&b'\\'))
                    .map_err(|_| Error::Corrupt("invalid file name".into()))?,
            ));
        }
    }
    result.sort();
    Ok(result)
}

// A POSIX unlink may precede the last Close. Persist that gap so a crash or
// forced dismount cannot strand an unreachable inode or its chunk references.
pub(crate) fn reap(store: &DedupStore, ws: u64, id: u64) -> Result<bool> {
    let mut db = store.lock_meta();
    let tx = meta::begin_write_tx(&mut db)?;
    if tx.execute(
        "DELETE FROM pending_unlinks WHERE ws_id=? AND inode_id=?",
        [ws as i64, id as i64],
    )? == 0
    {
        return Ok(false);
    }
    if linked(&tx, ws, id)? {
        return Err(Error::Corrupt("pending unlink still has a name".into()));
    }
    let row = meta::load_inode(&tx, ws, id)?
        .ok_or_else(|| Error::Corrupt("missing pending inode".into()))?;
    if row.kind != KIND_FILE {
        return Err(Error::Corrupt("invalid pending directory".into()));
    }
    let deleted = meta::release_manifest_chunks(&tx, &row.manifest)?;
    tx.execute(
        "DELETE FROM inodes WHERE ws_id=? AND inode_id=?",
        [ws as i64, id as i64],
    )?;
    tx.commit()?;
    drop(db);
    store.invalidate_chunk_locs(&deleted);
    store.invalidate_inode(ws, id);
    if row.storage_mode == meta::STORAGE_OVERLAY {
        store.overlay().remove_file(ws, id)?;
    }
    Ok(true)
}

pub(crate) fn recover(store: &DedupStore) -> Result<()> {
    let pending = {
        let db = store.lock_meta();
        let mut stmt = db.prepare("SELECT ws_id,inode_id FROM pending_unlinks")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (ws, id) in pending {
        reap(store, ws as u64, id as u64)?;
    }
    Ok(())
}

pub(crate) fn verify(db: &Connection) -> Result<()> {
    let allow = enabled(db)?;
    let invalid: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM dentries d
            LEFT JOIN inodes i ON i.ws_id=d.ws_id AND i.inode_id=d.child_id
            LEFT JOIN inodes p ON p.ws_id=d.ws_id AND p.inode_id=d.parent_id
            WHERE i.kind IS NULL OR i.kind<>d.kind OR p.kind IS NOT 2 OR d.child_id=0)
        OR EXISTS(SELECT 1 FROM inodes i WHERE i.inode_id<>0 AND NOT EXISTS
            (SELECT 1 FROM dentries d WHERE d.ws_id=i.ws_id AND d.child_id=i.inode_id))
        OR EXISTS(SELECT 1 FROM dentries d JOIN inodes i
            ON i.ws_id=d.ws_id AND i.inode_id=d.child_id
            GROUP BY d.ws_id,d.child_id HAVING count(*)>1 AND
            (NOT ?1 OR i.kind<>1 OR (i.attributes & ?2)<>0))",
        params![allow, fs_winfsp::file_info::REPARSE],
        |r| r.get(0),
    )?;
    if invalid {
        return Err(Error::Corrupt(
            "invalid dentry, missing inode or illegal hard link".into(),
        ));
    }
    Ok(())
}
