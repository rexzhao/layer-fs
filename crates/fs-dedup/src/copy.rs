//! Store-level `cp`: copy files and trees **inside** a dedup store without moving payload bytes.
//!
//! # Why this exists
//!
//! Copying an already-stored file through the WinFsp mount costs a full read + decompress + write of
//! every byte, and the duplicated data only collapses back to its deduplicated size after a later
//! `dedup` sweep — which also burns a compress pass on content that is already in a pack. Yet
//! everything such a copy would rediscover is already known here:
//!
//! - a [`STORAGE_CHUNKS`] file's payload **is** its manifest, and `chunks` already holds the
//!   `(pack_id, offset, raw_len, stored_len, codec)` location of every hash in it. A copy is
//!   `refcount += 1` per chunk plus one new inode row: **no payload read, no decompress, no hash,
//!   no compress**;
//! - a [`STORAGE_OVERLAY`] file is an ordinary local file, so its copy is a native file copy — the
//!   only I/O a copy can be asked to do.
//!
//! # What is deliberately *not* shared
//!
//! Overlay payloads are not hardlinked or refcounted between source and destination. Sharing them
//! would make even overlay copies O(1), but it would silently break the invariant every writer
//! relies on — that an overlay file belongs to exactly one inode, so `write_at`, `set_len` and
//! `remove_file` can never affect anyone else. Turning that into a refcount is a store-format
//! change; this module stays on the safe side and copies the bytes.
//!
//! # Atomicity and locking
//!
//! The whole copy runs in **one** SQLite transaction, and overlay payload bytes are written *inside*
//! that window (never after the commit), so a live mount can never observe a new inode whose overlay
//! file is still empty or short. Holding the write connection also means `storage_mode` / `manifest`
//! cannot change between the check and the copy — the race `dedup_workspace` has to defend against
//! with `is_busy` plus a clean-and-swap.
//!
//! Callers that own in-memory caches (the mount backend) pass an inode allocator so that the
//! workspace's batch-reserved `next_inode` window stays authoritative, and apply the returned
//! [`CopyInvalidations`] afterwards.

use crate::chunker::Hash32;
use crate::error::{Error, Result};
use crate::meta::{
    decode_manifest, is_hot_db_name, load_inode, now_ns, KIND_DIR, KIND_FILE, ROOT_INODE,
    STORAGE_CHUNKS, STORAGE_OVERLAY,
};
use crate::store::DedupStore;
use fs_semantics::name::fold_bytes;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::collections::HashMap;
use std::sync::atomic::{
    AtomicBool, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};

/// Work performed, not a commit acknowledgement. The final result is authoritative.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CopyProgress {
    pub files: u64,
    /// Includes the source directory itself, never auto-created destination ancestors.
    /// Older mounted servers only provide file and byte counts.
    pub dirs: Option<u64>,
    pub overlay_bytes: u64,
    pub finalizing: bool,
}

#[derive(Default)]
pub(crate) struct CopyCounters {
    files: AtomicU64,
    dirs: AtomicU64,
    overlay_bytes: AtomicU64,
    finalizing: AtomicBool,
}

impl CopyCounters {
    fn sample(&self) -> CopyProgress {
        CopyProgress {
            finalizing: self.finalizing.load(Acquire),
            files: self.files.load(Relaxed),
            dirs: Some(self.dirs.load(Relaxed)),
            overlay_bytes: self.overlay_bytes.load(Relaxed),
        }
    }

    // Never write to IPC while holding the store's SQLite writer lock.
    pub(crate) fn run<T>(
        work: impl FnOnce(&Self) -> Result<T>,
        mut report: impl FnMut(CopyProgress) + Send,
    ) -> Result<T> {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        use std::time::Duration;
        let counters = Self::default();
        std::thread::scope(|scope| {
            let (done, wait) = channel::<()>();
            let meter = &counters;
            scope.spawn(move || {
                let mut last = CopyProgress { dirs: Some(0), ..Default::default() };
                report(last);
                loop {
                    let finished = wait.recv_timeout(Duration::from_millis(100))
                        != Err(RecvTimeoutError::Timeout);
                    let current = meter.sample();
                    if current != last {
                        report(current);
                        last = current;
                    }
                    if finished {
                        break;
                    }
                }
            });
            let result = work(&counters);
            drop(done);
            result
        })
    }
}

/// What the caller asked to copy.
#[derive(Clone, Copy, Debug, Default)]
pub struct CopyOptions {
    /// Copy a directory's contents into the destination (`cp -r src/ dst/`). Implied when the
    /// destination ends in a separator or already names a directory.
    pub into: bool,
    /// Keep going past failing entries, reporting them in [`CopySummary::errors`].
    pub keep_going: bool,
    /// Allow a destination inside the source (an intentionally partial self-copy).
    pub allow_self: bool,
}

/// Counters for one copy.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct CopySummary {
    pub files: u64,
    pub dirs: u64,
    /// Files whose payload never touched the disk because their chunk manifest was shared.
    pub chunk_files: u64,
    /// Logical bytes now reachable at the destination.
    pub bytes: u64,
    /// Chunk references added to `chunks` (each keeps a pack record alive for the copy).
    pub shared_chunks: u64,
    /// Bytes physically written for overlay-backed sources.
    pub overlay_bytes: u64,
    /// Per-entry failures gathered under `keep_going`.
    pub errors: Vec<String>,
}

/// In-memory caches that must be invalidated after the transaction commits.
#[derive(Debug, Default)]
pub struct CopyInvalidations {
    /// Destination workspace id that received the copied entries.
    pub dst_ws_id: u64,
    /// `(parent_id, folded_name)` dentries the copy created, so a cached negative entry for that
    /// name (and the parent's `complete` flag) is dropped and the new entry becomes visible.
    pub dentries: Vec<(u64, Vec<u8>)>,
    /// Inodes that were created.
    pub inodes: Vec<u64>,
    /// `(dir_id, ts)` existing or newly-created parent directories whose `written_ns` /
    /// `changed_ns` were bumped when entries were inserted into them.
    pub touched_dirs: Vec<(u64, i64)>,
}

/// Inode allocation, injected so the mount backend can keep its batch-reserved id window.
pub type AllocFn<'a> = dyn FnMut(&Connection, u64) -> Result<u64> + 'a;

/// The default allocator: claims one id per call directly from `workspaces.next_inode`.
///
/// Only safe when no mount is serving the store, because a live backend caches its own id window.
pub fn sql_alloc(tx: &Connection, ws_id: u64) -> Result<u64> {
    let next: i64 = tx.query_row(
        "SELECT next_inode FROM workspaces WHERE ws_id = ?1",
        params![ws_id as i64],
        |r| r.get(0),
    )?;
    let id = (next.max((ROOT_INODE + 1) as i64)) as u64;
    tx.execute(
        "UPDATE workspaces SET next_inode = MAX(next_inode, ?1) WHERE ws_id = ?2",
        params![(id + 1) as i64, ws_id as i64],
    )?;
    Ok(id)
}

/// A store path: folded components for lookup plus the spelling the caller used.
struct StorePath {
    ws_id: u64,
    parts: Vec<Vec<u8>>,
    displays: Vec<Vec<u8>>,
    trailing_sep: bool,
}

fn looks_like_os_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    match bytes.first() {
        Some(&b'/') | Some(&b'\\') => true,
        Some(first) if first.is_ascii_alphabetic() => bytes.len() >= 2 && bytes[1] == b':',
        _ => false,
    }
}

/// Parses `@<ws>:<path>`, or a bare `<path>` resolved in `default_ws`.
///
/// A bare absolute path is rejected instead of being made store-relative: `cp F:\a F:\b` must not
/// quietly copy an unrelated Windows directory into the store's root.
fn parse(
    store: &DedupStore,
    conn: &Connection,
    raw: &str,
    default_ws: Option<&str>,
    role: &str,
) -> Result<StorePath> {
    let (ws_name, rel) = match raw.strip_prefix('@') {
        Some(rest) => match rest.find(':') {
            Some(at) if at > 0 => (&rest[..at], &rest[at + 1..]),
            _ => {
                return Err(Error::InvalidInput(format!(
                    "{role} path {raw:?}: `@` must be followed by `<workspace>:<path>`"
                )))
            }
        },
        None => {
            if looks_like_os_path(raw) {
                return Err(Error::InvalidInput(format!(
                    "{role} path {raw:?} looks like an OS path. Store paths are workspace-relative: \
                     write `@<ws>:Assets/Textures`, or mount the workspace and copy through it"
                )));
            }
            let ws = default_ws.ok_or_else(|| {
                Error::InvalidInput(format!(
                    "no workspace for {role} path {raw:?}; pass `--ws <name>` or write `@<ws>:{raw}`"
                ))
            })?;
            (ws, raw)
        }
    };
    let ws_id = crate::meta::find_workspace_id(conn, ws_name).map_err(|_| {
        Error::NotFound(format!(
            "workspace {ws_name:?} does not exist in {}",
            store.root().display()
        ))
    })?;

    let trailing_sep = rel.ends_with('/') || rel.ends_with('\\');
    let mut parts = Vec::new();
    let mut displays = Vec::new();
    for seg in rel.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(Error::InvalidInput(format!(
                "`..` is not allowed in store paths ({raw:?}); name the path from the workspace root"
            )));
        }
        parts.push(fold_bytes(seg.as_bytes()));
        displays.push(seg.as_bytes().to_vec());
    }
    Ok(StorePath {
        ws_id,
        parts,
        displays,
        trailing_sep,
    })
}

pub(crate) fn lookup_child(
    conn: &Connection,
    ws_id: u64,
    parent_id: u64,
    folded: &[u8],
) -> Result<Option<(u64, u8)>> {
    let found: Option<(i64, i64)> = conn
        .query_row(
            "SELECT child_id, kind FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
            params![ws_id as i64, parent_id as i64, folded],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(found.map(|(id, kind)| (id as u64, kind as u8)))
}

fn stored_display(conn: &Connection, ws_id: u64, parent_id: u64, folded: &[u8]) -> Result<Vec<u8>> {
    conn.query_row(
        "SELECT display_name(folded_name,case_mask) FROM dentries WHERE ws_id = ?1 AND parent_id = ?2 AND folded_name = ?3",
        params![ws_id as i64, parent_id as i64, folded],
        |r| r.get::<_, Vec<u8>>(0),
    )
    .optional()?
    .ok_or_else(|| Error::Corrupt(format!("dentry {folded:?} has no display name")))
}

/// Walks `parts` from the workspace root. Directories are required for every component but the last.
pub(crate) fn walk(conn: &Connection, ws_id: u64, parts: &[Vec<u8>]) -> Result<Option<(u64, u8)>> {
    let mut cur = (ROOT_INODE, KIND_DIR);
    for (index, part) in parts.iter().enumerate() {
        let Some((child_id, kind)) = lookup_child(conn, ws_id, cur.0, part)? else {
            return Ok(None);
        };
        if kind != KIND_DIR && index + 1 < parts.len() {
            return Ok(None);
        }
        cur = (child_id, kind);
    }
    Ok(Some(cur))
}

/// Deepest directory on `parts` that exists, starting at the workspace root.
fn deepest_dir(conn: &Connection, ws_id: u64, parts: &[Vec<u8>]) -> Result<u64> {
    let mut cur = ROOT_INODE;
    for part in parts {
        match lookup_child(conn, ws_id, cur, part)? {
            Some((id, KIND_DIR)) => cur = id,
            _ => break,
        }
    }
    Ok(cur)
}

/// True when `ancestor` is `candidate` itself or one of its ancestors.
fn contains(conn: &Connection, ws_id: u64, ancestor: u64, candidate: u64) -> Result<bool> {
    let mut cur = candidate;
    loop {
        if cur == ancestor {
            return Ok(true);
        }
        if cur == ROOT_INODE {
            return Ok(false);
        }
        let parent: Option<i64> = conn
            .query_row(
                "SELECT parent_id FROM dentries WHERE ws_id = ?1 AND child_id = ?2 LIMIT 1",
                params![ws_id as i64, cur as i64],
                |r| r.get(0),
            )
            .optional()?;
        match parent {
            Some(p) => cur = p as u64,
            None => return Ok(false),
        }
    }
}

/// One entry of a directory listing: `(folded name, display name, child id, kind)`.
type DirChild = (Vec<u8>, Vec<u8>, u64, u8);

fn list_dir(conn: &Connection, ws_id: u64, dir_id: u64) -> Result<Vec<DirChild>> {
    let mut stmt = conn.prepare_cached(
        "SELECT display_name(folded_name,case_mask), child_id, kind FROM dentries WHERE ws_id = ?1 AND parent_id = ?2",
    )?;
    let rows = stmt.query_map(params![ws_id as i64, dir_id as i64], |r| {
        Ok((
            r.get::<_, Vec<u8>>(0)?,
            r.get::<_, i64>(1)? as u64,
            r.get::<_, i64>(2)? as u8,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (display, child_id, kind) = row?;
        out.push((fold_bytes(&display), display, child_id, kind));
    }
    Ok(out)
}

fn create_dir(
    conn: &Connection,
    ws_id: u64,
    parent_id: u64,
    display: &[u8],
    alloc: &mut AllocFn<'_>,
    inv: &mut CopyInvalidations,
) -> Result<u64> {
    let ts = now_ns();
    let inode_id = alloc(conn, ws_id)?;
    conn.execute(
        "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, dirty_since_ns, pinned_overlay)
         VALUES (?1, ?2, ?3, 0, 0, ?4, ?4, ?4, ?4, ?5, 0, 0)",
        params![
            ws_id as i64,
            inode_id as i64,
            i64::from(KIND_DIR),
            ts,
            i64::from(STORAGE_CHUNKS),
        ],
    )?;
    conn.execute(
        "INSERT INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
         VALUES (?1, ?2, ?3, case_mask(?4), ?5, ?6)",
        params![
            ws_id as i64,
            parent_id as i64,
            fold_bytes(display),
            display,
            inode_id as i64,
            i64::from(KIND_DIR),
        ],
    )?;
    inv.dentries.push((parent_id, fold_bytes(display)));
    inv.inodes.push(inode_id);
    Ok(inode_id)
}

/// Walks `parts`, creating missing directories, and returns the id of the last one.
fn ensure_dir(
    conn: &Connection,
    ws_id: u64,
    parts: &[Vec<u8>],
    displays: &[Vec<u8>],
    alloc: &mut AllocFn<'_>,
    summary: &mut CopySummary,
    inv: &mut CopyInvalidations,
) -> Result<u64> {
    let mut cur = ROOT_INODE;
    for (index, part) in parts.iter().enumerate() {
        match lookup_child(conn, ws_id, cur, part)? {
            Some((id, KIND_DIR)) => cur = id,
            Some(_) => {
                return Err(Error::InvalidInput(format!(
                    "destination component {:?} is a file, not a directory",
                    String::from_utf8_lossy(&displays[index])
                )))
            }
            None => {
                cur = create_dir(conn, ws_id, cur, &displays[index], alloc, inv)?;
                summary.dirs += 1;
            }
        }
    }
    Ok(cur)
}

fn manifest_ref_counts(conn: &Connection, manifest: &[u8]) -> Result<HashMap<Hash32, u64>> {
    let mut counts = HashMap::new();
    for entry in decode_manifest(manifest)? {
        *counts
            .entry(crate::meta::chunk_hash(conn, entry.id)?)
            .or_insert(0) += 1;
    }
    Ok(counts)
}

/// Adds `+n` references to every hash in `counts`, cancelling against durably queued releases first
/// so a pending `-n` and this `+n` cannot later cancel each other into a wrong `-n`.
fn add_counts(conn: &Connection, counts: HashMap<Hash32, u64>) -> Result<()> {
    for (hash, add) in counts {
        let pending: Option<i64> = conn
            .query_row(
                "SELECT count FROM pending_chunk_releases WHERE hash = ?1",
                params![hash.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        let mut add = add;
        if let Some(pending) = pending {
            let pending = pending.max(0) as u64;
            let cancel = add.min(pending);
            add -= cancel;
            let remaining = pending - cancel;
            if remaining == 0 {
                conn.execute(
                    "DELETE FROM pending_chunk_releases WHERE hash = ?1",
                    params![hash.as_slice()],
                )?;
            } else {
                conn.execute(
                    "UPDATE pending_chunk_releases SET count = ?1 WHERE hash = ?2",
                    params![remaining as i64, hash.as_slice()],
                )?;
            }
        }
        if add == 0 {
            continue;
        }
        // The source inode references this chunk, so a missing location row is a corrupt store,
        // not a race: fail loudly instead of storing a manifest that cannot be read back.
        if crate::meta::get_chunk_loc(conn, &hash)?.is_none() {
            return Err(Error::Corrupt(format!(
                "chunk {:02x?} is referenced by the source manifest but has no location row; \
                 run `dedupfs fsck` before copying",
                &hash[..4]
            )));
        }
        let updated = conn.execute(
            "UPDATE chunks SET refcount = refcount + ?1 WHERE hash = ?2",
            params![add as i64, hash.as_slice()],
        )?;
        if updated != 1 {
            return Err(Error::Corrupt(format!(
                "chunk {:02x?} vanished during the copy",
                &hash[..4]
            )));
        }
    }
    Ok(())
}

/// Everything a recursive copy step shares, bundled so the signatures stay readable.
struct Ctx<'a> {
    counters: Option<&'a CopyCounters>,
    store: &'a DedupStore,
    conn: &'a Connection,
    opts: CopyOptions,
    alloc: &'a mut AllocFn<'a>,
    summary: CopySummary,
    inv: CopyInvalidations,
}

/// Copies one file inode to `parent/display`.
fn copy_file(
    ctx: &mut Ctx<'_>,
    src_ws: u64,
    src: &crate::meta::InodeRow,
    dst_ws: u64,
    parent_id: u64,
    display: &[u8],
) -> Result<u64> {
    let store = ctx.store;
    let conn = ctx.conn;
    let ts = now_ns();
    let inode_id = (ctx.alloc)(conn, dst_ws)?;
    let pinned = std::str::from_utf8(display)
        .map(is_hot_db_name)
        .unwrap_or(false);

    if src.storage_mode == STORAGE_CHUNKS {
        // Share the manifest verbatim: the payload is already in a pack, so the only state that
        // changes is one inode row, one dentry row and `refcount += 1` per chunk.
        let counts = manifest_ref_counts(conn, &src.manifest)?;
        add_counts(conn, counts.clone())?;
        let (inline, count) = crate::meta::store_manifest(conn, dst_ws, inode_id, &src.manifest)?;
        conn.execute(
            "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, inline_chunk_id, chunk_count, dirty_since_ns, pinned_overlay)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?6, ?9, ?10, ?12, 0, ?11)",
            params![
                dst_ws as i64,
                inode_id as i64,
                i64::from(KIND_FILE),
                src.size as i64,
                i64::from(src.attributes),
                ts,
                src.accessed_ns,
                src.written_ns,
                i64::from(STORAGE_CHUNKS),
                inline,
                i64::from(pinned),
                count,
            ],
        )?;
        ctx.summary.chunk_files += 1;
        ctx.summary.shared_chunks += counts.values().sum::<u64>();
    } else {
        // Overlay payload: copy the bytes (small payloads land directly in the destination slab).
        // `dirty_since_ns = now` keeps a background sweep from touching the destination while it
        // is still being written.
        let written = match store.overlay().copy_file_reporting(
            src_ws,
            src.inode_id,
            dst_ws,
            inode_id,
            |n| {
                if let Some(c) = ctx.counters {
                    c.overlay_bytes.fetch_add(n, Relaxed);
                }
            },
        )? {
            Some(n) => n,
            None => {
                store.overlay().create_empty_new(dst_ws, inode_id)?;
                0
            }
        };
        if written != src.size {
            store.overlay().set_len(dst_ws, inode_id, src.size)?;
        }
        conn.execute(
            "INSERT INTO inodes (ws_id, inode_id, kind, size, attributes, created_ns, accessed_ns, written_ns, changed_ns, storage_mode, dirty_since_ns, pinned_overlay)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?6, ?9, ?6, ?10)",
            params![
                dst_ws as i64,
                inode_id as i64,
                i64::from(KIND_FILE),
                src.size as i64,
                i64::from(src.attributes),
                ts,
                src.accessed_ns,
                src.written_ns,
                i64::from(STORAGE_OVERLAY),
                i64::from(pinned),
            ],
        )?;
        ctx.summary.overlay_bytes += written;
    }

    conn.execute(
        "INSERT INTO dentries (ws_id, parent_id, folded_name, case_mask, child_id, kind)
         VALUES (?1, ?2, ?3, case_mask(?4), ?5, ?6)",
        params![
            dst_ws as i64,
            parent_id as i64,
            fold_bytes(display),
            display,
            inode_id as i64,
            i64::from(KIND_FILE),
        ],
    )?;
    ctx.summary.files += 1;
    if let Some(c) = ctx.counters {
        c.files.store(ctx.summary.files, Relaxed);
    }
    ctx.summary.bytes += src.size;
    ctx.inv.dentries.push((parent_id, fold_bytes(display)));
    ctx.inv.inodes.push(inode_id);
    Ok(inode_id)
}

/// Copies `src_id` into `parent/display`. The destination name must be free.
fn copy_entry(
    ctx: &mut Ctx<'_>,
    src_ws: u64,
    src_id: u64,
    dst_ws: u64,
    parent_id: u64,
    display: &[u8],
) -> Result<()> {
    let conn = ctx.conn;
    if lookup_child(conn, dst_ws, parent_id, &fold_bytes(display))?.is_some() {
        return Err(Error::AlreadyExists(format!(
            "`{}` already exists inside the destination",
            String::from_utf8_lossy(display)
        )));
    }
    let row = load_inode(conn, src_ws, src_id)?
        .ok_or_else(|| Error::NotFound(format!("inode {src_id} vanished during the copy")))?;
    // Links are leaves even if their Windows kind is directory.
    if row.attributes & fs_winfsp::file_info::REPARSE != 0 {
        let data = crate::reparse::load(conn, src_ws, src_id)?
            .ok_or_else(|| Error::Corrupt(format!("missing reparse data for inode {src_id}")))?;
        let tag = crate::reparse::validate(&data, row.kind == KIND_DIR)
            .ok_or_else(|| Error::Corrupt(format!("invalid reparse data for inode {src_id}")))?;
        let id = (ctx.alloc)(conn, dst_ws)?;
        let attrs =
            (row.attributes & fs_semantics::attributes::WRITABLE) | crate::reparse::bits(tag);
        conn.execute(
            "INSERT INTO inodes (ws_id,inode_id,kind,size,attributes,created_ns,accessed_ns,
                written_ns,changed_ns,storage_mode,dirty_since_ns,pinned_overlay)
             VALUES (?1,?2,?3,0,?4,?5,?6,?7,?5,0,0,0)",
            params![
                dst_ws as i64,
                id as i64,
                row.kind,
                attrs,
                now_ns(),
                row.accessed_ns,
                row.written_ns
            ],
        )?;
        conn.execute(
            "INSERT INTO dentries VALUES(?1,?2,?3,case_mask(?4),?5,?6)",
            params![
                dst_ws as i64,
                parent_id as i64,
                fold_bytes(display),
                display,
                id as i64,
                row.kind
            ],
        )?;
        crate::reparse::put(conn, dst_ws, id, &data)?;
        if row.kind == KIND_DIR {
            ctx.summary.dirs += 1;
            if let Some(c) = ctx.counters {
                c.dirs.fetch_add(1, Relaxed);
            }
        } else {
            ctx.summary.files += 1;
            if let Some(c) = ctx.counters {
                c.files.store(ctx.summary.files, Relaxed);
            }
        }
        ctx.inv.dentries.push((parent_id, fold_bytes(display)));
        ctx.inv.inodes.push(id);
        return Ok(());
    }
    match row.kind {
        KIND_FILE => {
            copy_file(ctx, src_ws, &row, dst_ws, parent_id, display)?;
        }
        KIND_DIR => {
            let new_dir = create_dir(conn, dst_ws, parent_id, display, ctx.alloc, &mut ctx.inv)?;
            ctx.summary.dirs += 1;
            if let Some(c) = ctx.counters {
                c.dirs.fetch_add(1, Relaxed);
            }
            copy_children(ctx, src_ws, src_id, dst_ws, new_dir)?;
        }
        other => {
            return Err(Error::Corrupt(format!(
                "inode {src_id} has unknown kind {other}"
            )))
        }
    }
    Ok(())
}

fn copy_children(
    ctx: &mut Ctx<'_>,
    src_ws: u64,
    src_dir: u64,
    dst_ws: u64,
    dst_dir: u64,
) -> Result<()> {
    for (_, display, child_id, _) in list_dir(ctx.conn, src_ws, src_dir)? {
        if let Err(e) = copy_entry(ctx, src_ws, child_id, dst_ws, dst_dir, &display) {
            if !ctx.opts.keep_going {
                return Err(e);
            }
            ctx.summary
                .errors
                .push(format!("{}: {e}", String::from_utf8_lossy(&display)));
        }
    }
    Ok(())
}

/// Copies `src` to `dst` inside the store, sharing chunk manifests instead of moving payload bytes.
///
/// Path syntax: `@<workspace>:<path>`, or a bare path resolved in `default_ws`. A destination that
/// ends in a separator, or that already names a directory, receives the source **inside** it
/// (`cp src dir`); otherwise the destination is created at exactly that path.
///
/// The destination must not already exist. A copy therefore never replaces an entry, so no live
/// mount handle can lose the inode it is reading and the backend never has to retire a name out
/// from under the mount.
pub fn copy(
    store: &DedupStore,
    tx: &Transaction<'_>,
    src: &str,
    dst: &str,
    default_ws: Option<&str>,
    opts: CopyOptions,
    alloc: &mut AllocFn<'_>,
) -> Result<(CopySummary, CopyInvalidations)> {
    copy_reporting(store, tx, Paths::Text { src, dst, default_ws }, opts, alloc, None)
}

/// The same copy, for a caller that already knows the workspace (the mount control channel).
///
/// Taking raw bytes keeps the WinFsp path bytes byte-exact: routing them through `&str` would
/// mangle names that are not UTF-8 and copy the wrong entry, or none at all.
pub fn copy_relative(
    store: &DedupStore,
    tx: &Transaction<'_>,
    ws_id: u64,
    src: &[u8],
    dst: &[u8],
    opts: CopyOptions,
    alloc: &mut AllocFn<'_>,
) -> Result<(CopySummary, CopyInvalidations)> {
    copy_reporting(store, tx, Paths::Bytes { src, dst, ws_id }, opts, alloc, None)
}

fn from_bytes(ws_id: u64, raw: &[u8]) -> Result<StorePath> {
    let trailing_sep = matches!(raw.last(), Some(b'/') | Some(b'\\'));
    let mut parts = Vec::new();
    let mut displays = Vec::new();
    for seg in raw.split(|b| *b == b'/' || *b == b'\\') {
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            return Err(Error::InvalidInput(
                "`..` is not allowed in store paths; name the path from the workspace root".into(),
            ));
        }
        parts.push(fold_bytes(seg));
        displays.push(seg.to_vec());
    }
    Ok(StorePath {
        ws_id,
        parts,
        displays,
        trailing_sep,
    })
}

/// Human-readable rendering of a resolved path, for error messages.
fn describe(path: &StorePath) -> String {
    let mut out = String::new();
    for display in &path.displays {
        out.push('/');
        out.push_str(&String::from_utf8_lossy(display));
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

pub(crate) enum Paths<'a> {
    Text { src: &'a str, dst: &'a str, default_ws: Option<&'a str> },
    Bytes { src: &'a [u8], dst: &'a [u8], ws_id: u64 },
}

#[allow(clippy::too_many_lines)]
pub(crate) fn copy_reporting(
    store: &DedupStore,
    tx: &Transaction<'_>,
    paths: Paths<'_>,
    opts: CopyOptions,
    alloc: &mut AllocFn<'_>,
    counters: Option<&CopyCounters>,
) -> Result<(CopySummary, CopyInvalidations)> {
    let (src_path, dst_path) = match paths {
        Paths::Text { src, dst, default_ws } => (
            parse(store, tx, src, default_ws, "source")?,
            parse(store, tx, dst, default_ws, "destination")?,
        ),
        Paths::Bytes { src, dst, ws_id } => (from_bytes(ws_id, src)?, from_bytes(ws_id, dst)?),
    };
    let mut ctx = Ctx {
        counters,
        store,
        conn: tx,
        opts,
        alloc,
        summary: CopySummary::default(),
        inv: CopyInvalidations {
            dst_ws_id: dst_path.ws_id,
            ..CopyInvalidations::default()
        },
    };
    let src = describe(&src_path);
    let dst = describe(&dst_path);

    if src_path.parts.is_empty() {
        return Err(Error::InvalidInput(
            "cannot copy a workspace root; name a file or directory inside it".into(),
        ));
    }
    let Some((src_id, _)) = walk(tx, src_path.ws_id, &src_path.parts)? else {
        return Err(Error::NotFound(format!(
            "source `{src}` does not exist in the store"
        )));
    };

    let dst_existing = walk(tx, dst_path.ws_id, &dst_path.parts)?;
    if src_path.ws_id == dst_path.ws_id {
        if let Some((dst_id, _)) = dst_existing {
            if dst_id == src_id {
                return Err(Error::AlreadyExists(format!(
                    "source and destination are the same entry (`{src}`)"
                )));
            }
        }
        // `dst` inside `src` would recurse forever (or silently produce a partial copy).
        let anchor = match dst_existing {
            Some((id, _)) => id,
            None => deepest_dir(tx, dst_path.ws_id, &dst_path.parts)?,
        };
        if contains(tx, dst_path.ws_id, src_id, anchor)? && !opts.allow_self {
            return Err(Error::InvalidInput(format!(
                "destination `{dst}` is inside the source; pass --allow-self for a partial self-copy"
            )));
        }
    }

    let into = opts.into
        || dst_path.trailing_sep
        || matches!(dst_existing, Some((_, KIND_DIR)));
    let (parent_id, target_display) = if into {
        match dst_existing {
            Some((dir_id, KIND_DIR)) => {
                // Keep the spelling the source is stored under, not the one the caller typed.
                let src_parent = deepest_dir(tx, src_path.ws_id, &src_path.parts[..src_path.parts.len() - 1])?;
                let folded_leaf = src_path.parts.last().unwrap();
                let display = stored_display(tx, src_path.ws_id, src_parent, folded_leaf)?;
                (dir_id, display)
            }
            Some(_) => {
                return Err(Error::InvalidInput(format!(
                    "destination `{dst}` is a file, not a directory, so it cannot receive the \
                     source inside it"
                )))
            }
            None => {
                return Err(Error::NotFound(format!(
                    "destination directory `{dst}` does not exist"
                )))
            }
        }
    } else {
        let parent_parts = dst_path.parts[..dst_path.parts.len() - 1].to_vec();
        let parent_displays = dst_path.displays[..dst_path.displays.len() - 1].to_vec();
        let parent = ensure_dir(
            tx,
            dst_path.ws_id,
            &parent_parts,
            &parent_displays,
            ctx.alloc,
            &mut ctx.summary,
            &mut ctx.inv,
        )?;
        (parent, dst_path.displays.last().unwrap().clone())
    };

    copy_entry(&mut ctx, src_path.ws_id, src_id, dst_path.ws_id, parent_id, &target_display)?;
    if let Some(c) = counters {
        c.finalizing.store(true, Release);
    }

    if !ctx.inv.dentries.is_empty() {
        let touch_ts = now_ns();
        let mut seen = std::collections::HashSet::new();
        let mut stmt = tx.prepare_cached(
            "UPDATE inodes SET written_ns = ?1, changed_ns = ?1 WHERE ws_id = ?2 AND inode_id = ?3",
        )?;
        for &(dir_id, _) in &ctx.inv.dentries {
            if seen.insert(dir_id) {
                stmt.execute(params![touch_ts, dst_path.ws_id as i64, dir_id as i64])?;
                ctx.inv.touched_dirs.push((dir_id, touch_ts));
            }
        }
    }

    Ok((ctx.summary, ctx.inv))
}

/// Encodes options as the single-token flag string the mount control pipe carries.
pub fn flags_of(opts: CopyOptions) -> String {
    let mut out = String::new();
    if opts.into {
        out.push('i');
    }
    if opts.keep_going {
        out.push('k');
    }
    if opts.allow_self {
        out.push('s');
    }
    out
}

/// Decodes [`flags_of`] output.
pub fn options_from_flags(flags: &str) -> CopyOptions {
    let mut opts = CopyOptions::default();
    for c in flags.chars() {
        match c {
            'i' => opts.into = true,
            'k' => opts.keep_going = true,
            's' => opts.allow_self = true,
            _ => {}
        }
    }
    opts
}

/// One-line `key=value` rendering, shared by the CLI and the mount control pipe.
pub fn summary_line(summary: &CopySummary) -> String {
    format!(
        "files={} dirs={} chunk_files={} shared_chunks={} bytes={} overlay_bytes={} errors={}",
        summary.files,
        summary.dirs,
        summary.chunk_files,
        summary.shared_chunks,
        summary.bytes,
        summary.overlay_bytes,
        summary.errors.len()
    )
}

impl From<fs_winfsp::ops::CopyPolicy> for CopyOptions {
    fn from(policy: fs_winfsp::ops::CopyPolicy) -> Self {
        Self {
            into: policy.into,
            keep_going: policy.keep_going,
            allow_self: policy.allow_self,
        }
    }
}

impl From<CopyOptions> for fs_winfsp::ops::CopyPolicy {
    fn from(opts: CopyOptions) -> Self {
        Self {
            into: opts.into,
            keep_going: opts.keep_going,
            allow_self: opts.allow_self,
        }
    }
}

impl From<CopySummary> for fs_winfsp::ops::CopyOutcome {
    fn from(summary: CopySummary) -> Self {
        Self {
            files: summary.files,
            dirs: summary.dirs,
            shared_files: summary.chunk_files,
            bytes: summary.bytes,
            written_bytes: summary.overlay_bytes,
            errors: summary.errors,
        }
    }
}

/// One-line `key=value` rendering of an ops-level [`fs_winfsp::ops::CopyOutcome`].
pub fn outcome_line(outcome: &fs_winfsp::ops::CopyOutcome) -> String {
    format!(
        "files={} dirs={} shared_files={} bytes={} written_bytes={} errors={}",
        outcome.files,
        outcome.dirs,
        outcome.shared_files,
        outcome.bytes,
        outcome.written_bytes,
        outcome.errors.len()
    )
}
