use crate::{
    engine::{err, Engine, File},
    files::{branch, identity},
    pages::Tree,
};
use fs_winfsp::ops::{Kind, OpsError, OpsResult, WorkspaceOps};
use rusqlite::params;
use std::{
    io::Write,
    sync::{atomic::Ordering::Relaxed, Arc, Mutex},
};

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct Progress {
    pub bytes: u64,
    pub total: u64,
    pub files: usize,
    pub count: usize,
    pub published: bool,
}
impl Progress {
    pub fn display(&self) {
        let pct = if self.published {
            100
        } else {
            (self.bytes.saturating_mul(100) / self.total.max(1)).min(99)
        };
        eprint!(
            "\rOverlay [{}{}] {pct:3}%  {}/{} bytes  {}/{} files  {}",
            "#".repeat(pct as usize / 5),
            ".".repeat(20 - pct as usize / 5),
            self.bytes,
            self.total,
            self.files,
            self.count,
            if self.published {
                "published\n"
            } else if self.files == self.count {
                "syncing"
            } else {
                "copying"
            }
        );
        let _ = std::io::stderr().flush();
    }
}
// Only the private-file index is scanned. The same local inode numbers
// resolve in the copied directory tree, under newly assigned logical scopes.
fn relative(t: &Tree, root: u64, mut id: u64) -> Option<Vec<u32>> {
    let mut path = vec![];
    while id != root {
        if id as u32 == 0 {
            return None;
        }
        path.push(id as u32);
        id = t
            .parent_of(branch(id))
            .unwrap_or_else(|| identity(branch(id), 0));
    }
    Some(path)
}
impl Engine {
    pub fn copy(
        &self,
        source: u64,
        dest: u64,
        name: &[u8],
        mut progress: impl FnMut(Progress) -> bool,
    ) -> OpsResult<Progress> {
        let _writers = self.writers.write().unwrap();
        let mut plan = vec![];
        let mut state = Progress::default();
        {
            let t = self.meta.tree.read().unwrap();
            if source == 0
                || (source as u32 == 0) != (dest == 0)
                || name.is_empty()
                || name.iter().any(|c| matches!(c, b'/' | b'\\' | 0))
                || matches!(name, b"." | b"..")
            {
                return Err(OpsError::InvalidParameter);
            }
            if t.info(source)?.kind != Kind::Directory || t.info(dest)?.kind != Kind::Directory {
                return Err(OpsError::NotADirectory);
            }
            if relative(&t, source, dest).is_some() {
                return Err(OpsError::InvalidParameter);
            }
            if t.child(dest, name).is_ok() {
                return Err(OpsError::NameCollision);
            }
            for (&id, e) in self.files.read().unwrap().iter() {
                if let Some(path) = relative(&t, source, id) {
                    match t.info(id) {
                        Ok(_) => (),
                        Err(OpsError::NotFound) => continue, // detached, pending GC
                        Err(e) => return Err(e),
                    }
                    let f = *e.lock().unwrap();
                    state.total = state
                        .total
                        .checked_add(f.size)
                        .ok_or(OpsError::OutOfRange)?;
                    plan.push((path, f));
                }
            }
        }
        state.count = plan.len();
        if !progress(state) {
            return Err(err("copy cancelled"));
        }
        self.sync_all()?;
        let mut staged = vec![];
        let mut buf = vec![0; state.total.min(1 << 20) as usize];
        let result = (|| {
            for (path, src) in plan {
                let object = self.next.fetch_add(1, Relaxed);
                self.data.create_empty_new(1, object).map_err(err)?;
                staged.push((path, File { object, ..src }));
                let mut off = 0;
                while off < src.size {
                    let n = buf.len().min((src.size - off) as usize);
                    let got = self
                        .data
                        .read_into_known_len(1, src.object, Some(src.size), off, &mut buf[..n])
                        .map_err(err)?;
                    if got != n {
                        return Err(err("short copy source"));
                    }
                    self.data
                        .write_at_fast(1, object, off, &buf[..n])
                        .map_err(err)?;
                    off += n as u64;
                    state.bytes += n as u64;
                    if off < src.size && !progress(state) {
                        return Err(err("copy cancelled"));
                    }
                }
                state.files += 1;
                if !progress(state) {
                    return Err(err("copy cancelled"));
                }
            }
            self.sync_many(staged.iter().map(|(_, f)| f.object))?;
            Ok(())
        })();
        if let Err(e) = result {
            for (_, f) in staged {
                self.data.remove_file(1, f.object).map_err(err)?;
            }
            return Err(e);
        }
        // No namespace changes during byte copying. The TEMP trigger installs
        // all private bindings in the same transaction as the new tree root.
        {
            let _view = self.namespace.write().unwrap();
            let mut t = self.meta.tree.write().unwrap();
            let copy = if dest == 0 {
                identity(t.fork(branch(source), name), 0)
            } else {
                t.clone_dir(source, dest, name)?
            };
            let mut bindings = Vec::with_capacity(staged.len());
            let prepare = (|| {
                let mut db = self.meta.db.lock().unwrap();
                let tx = db.transaction().map_err(err)?;
                {
                    let mut insert = tx
                        .prepare_cached("INSERT INTO staged VALUES(?,?,?,?)")
                        .map_err(err)?;
                    for (path, f) in &staged {
                        let id = path
                            .iter()
                            .rev()
                            .fold(copy, |p, &i| identity(t.owner(p), i));
                        if t.info(id)?.kind != Kind::File {
                            return Err(err("bad overlay mapping"));
                        }
                        insert
                            .execute(params![
                                id as i64,
                                f.object as i64,
                                f.size as i64,
                                f.written
                            ])
                            .map_err(err)?;
                        bindings.push((id, Arc::new(Mutex::new(File { dirty: false, ..*f }))));
                    }
                }
                tx.commit().map_err(err)?;
                Ok(())
            })();
            if let Err(e) = prepare {
                if dest == 0 {
                    t.unlink(branch(copy));
                } else {
                    t.remove(dest, name, copy, true)?;
                }
                for (_, f) in staged {
                    self.data.remove_file(1, f.object).map_err(err)?;
                }
                return Err(e);
            }
            // A failed publication poisons Live. Never unlink payloads whose
            // commit status may be ambiguous after a device error.
            self.meta.persist(&mut t)?;
            self.files.write().unwrap().extend(bindings);
            self.invalidate();
        }
        state.published = true;
        progress(state);
        Ok(state)
    }
    pub fn retire(&self, dir: bool) -> OpsResult<()> {
        let _write = self.writers.write().unwrap();
        let _view = self.namespace.write().unwrap();
        self.meta.retire_copy(dir)?;
        self.invalidate();
        Ok(())
    }
    // Run from the control worker after the durable cut, outside the foreground
    // delete. IDs are never recycled, including on same-name recreation.
    pub fn collect(&self) -> OpsResult<usize> {
        let mut removed = 0;
        loop {
            let _write = self.writers.write().unwrap();
            if self.meta.gc_batch()? == 0 {
                break;
            }
            drop(_write);
            std::thread::yield_now();
        }
        let ids: Vec<_> = self.files.read().unwrap().keys().copied().collect();
        for batch in ids.chunks(64) {
            let _write = self.writers.write().unwrap();
            let _view = self.namespace.write().unwrap();
            let mut files = self.files.write().unwrap();
            let mut stale = vec![];
            for &id in batch {
                match self.meta.get_info(id) {
                    Ok(_) => continue,
                    Err(OpsError::NotFound) => {
                        if let Some(f) = files.get(&id) {
                            stale.push((id, f.lock().unwrap().object));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            if !stale.is_empty() {
                self.meta.flush()?;
                let mut db = self.meta.db.lock().unwrap();
                let tx = db.transaction().map_err(err)?;
                for &(id, _) in &stale {
                    tx.execute("DELETE FROM overlays WHERE id=?", [id as i64])
                        .map_err(err)?;
                }
                tx.commit().map_err(err)?;
                for &(_, object) in &stale {
                    self.data.remove_file(1, object).map_err(err)?;
                }
                self.data.sync_slab(1).map_err(err)?;
                removed += stale.len();
                for (id, _) in stale {
                    files.remove(&id);
                }
            }
        }
        Ok(removed)
    }
}

pub fn progress_bar() -> impl FnMut(Progress) -> bool {
    let mut last = None;
    move |p| {
        let pct = p.bytes.saturating_mul(100) / p.total.max(1);
        if last != Some(pct) || p.published {
            p.display();
            last = Some(pct);
        }
        true
    }
}
