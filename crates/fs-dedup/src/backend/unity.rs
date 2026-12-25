//! Experimental, per-mount projection. Nothing in inode_reparse or the stored attributes.
use super::*;
use std::fs::{self, File, FileTimes};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

const NAMES: [&[u8]; 4] = [
    b"ARTIFACTDB",
    b"ARTIFACTDB-LOCK",
    b"SOURCEASSETDB",
    b"SOURCEASSETDB-LOCK",
];

pub(super) struct Projection {
    pub(super) library: u64,
    ancestors: Vec<u64>,
    files: Vec<(u64, Target)>,
    closing: Mutex<Option<Vec<File>>>,
}

pub(super) struct Target {
    pub(super) link: Vec<u8>,
    path: PathBuf,
    persisted: Mutex<(u64, i64)>,
    _guards: Vec<File>,
}

const SHARE_READ: u32 = 1;
const SHARE_WRITE: u32 = 2;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const DELETE_ON_CLOSE: u32 = 0x0400_0000;

// NTFS checks delete sharing across streams, but read/write sharing per stream.
// A data-stream read handle would itself prevent the exclusive shutdown check.
fn protect(path: &std::path::Path, database: bool) -> crate::Result<Vec<File>> {
    let mut guards = Vec::new();
    let dir = File::options()
        .read(true)
        .share_mode(SHARE_READ | SHARE_WRITE)
        .custom_flags(OPEN_REPARSE_POINT | 0x0200_0000) // BACKUP_SEMANTICS
        .open(path.parent().unwrap())?;
    if !dir.metadata()?.is_dir() {
        return Err(invalid("redirected overlay shard"));
    }
    guards.push(dir);
    let pin = File::options()
        .read(true)
        .share_mode(SHARE_READ | SHARE_WRITE)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    if !pin.metadata()?.is_file() {
        return Err(invalid("invalid overlay target"));
    }
    let reserve = |suffix: &str| -> crate::Result<File> {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        Ok(File::options()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(OPEN_REPARSE_POINT | DELETE_ON_CLOSE)
            .open(name)?)
    };
    guards.push(reserve(":dedupfs-p18")?);
    // LMDB appends "-lock" to its input path. Fail closed if a caller resolves
    // the DB first and would otherwise use a different, physical lock file.
    if database {
        guards.push(reserve("-lock")?);
    }
    Ok(guards)
}

impl Projection {
    fn fence(&self, share: u32) -> crate::Result<Vec<File>> {
        self.files
            .iter()
            .map(|(id, t)| {
                File::options()
                    .read(true)
                    .write(true)
                    .share_mode(share)
                    .custom_flags(OPEN_REPARSE_POINT)
                    .open(&t.path)
                    .map_err(|e| {
                        Error::Other(format!(
                            "Unity DB busy or unavailable (inode {id}), close Unity and retry: {e}"
                        ))
                    })
            })
            .collect()
    }
}

fn invalid(msg: &str) -> Error {
    Error::InvalidInput(format!("Unity DB probe: {msg}"))
}

// Slab replay treats a loose file as authoritative. Never publish a partially
// copied payload under its final name, even if the process dies during promotion.
fn promote(
    store: &DedupStore,
    ws: u64,
    row: &InodeRow,
    path: &std::path::Path,
) -> crate::Result<()> {
    use std::io::Write;
    let slab = store.overlay().slab(ws)?;
    let bytes = slab.read_all(row.inode_id)?.unwrap_or_default();
    if bytes.len() as u64 != row.size {
        return Err(Error::Corrupt(format!(
            "invalid staging length for {}",
            row.inode_id
        )));
    }
    let tmp = path.with_extension(format!("p18-{}-{}", std::process::id(), now_ns()));
    let mut file = File::create_new(&tmp)?;
    let publish = || -> std::io::Result<()> {
        file.write_all(&bytes)?;
        if let Ok(ns) = u64::try_from(row.written_ns) {
            file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_nanos(ns)))?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    };
    if let Err(e) = publish() {
        let _ = fs::remove_file(tmp);
        return Err(e.into());
    }
    slab.remove(row.inode_id)?;
    slab.sync_data()
}

fn symlink(path: &std::path::Path) -> crate::Result<Vec<u8>> {
    let dest = path.to_str().ok_or_else(|| invalid("invalid local path"))?;
    if dest.as_bytes().get(1..3) != Some(b":\\") || !dest.as_bytes()[0].is_ascii_alphabetic() {
        return Err(invalid("local drive path required"));
    }
    let sub = format!(r"\??\{dest}");
    let sub_len = sub.encode_utf16().count() * 2;
    let print_len = dest.encode_utf16().count() * 2;
    let len = 12 + sub_len + print_len + 4;
    if len + 8 > 16384 {
        return Err(invalid("target path too long"));
    }
    let mut buf = fs_winfsp::file_info::SYMLINK_TAG.to_le_bytes().to_vec();
    for n in [len, 0, 0, sub_len, sub_len + 2, print_len, 0, 0] {
        buf.extend_from_slice(&(n as u16).to_le_bytes());
    }
    for s in [sub.as_str(), dest] {
        for unit in s.encode_utf16().chain([0]) {
            buf.extend_from_slice(&unit.to_le_bytes());
        }
    }
    debug_assert!(crate::reparse::validate(&buf, false).is_some());
    Ok(buf)
}

impl Target {
    fn stat(&self) -> crate::Result<(u64, i64)> {
        let meta = self.path.symlink_metadata()?;
        if !meta.is_file() {
            return Err(invalid("lost physical overlay"));
        }
        let written = fs_windows::time::filetime_to_unix_ns(meta.last_write_time())
            .map_err(|_| invalid("unrepresentable last write time"))?;
        Ok((meta.len(), written))
    }

    pub(super) fn present(&self, info: &mut NodeInfo) -> OpsResult<()> {
        let (size, written) = self.stat().map_err(map_err)?;
        info.size = size;
        info.times.written = written;
        info.times.changed = info.times.changed.max(written);
        info.attributes.0 = (info.attributes.0 & !fs_semantics::attributes::NORMAL) | REPARSE;
        Ok(())
    }
}

impl DedupWorkspaceBackend {
    pub(super) fn unity_protected(&self, id: u64) -> bool {
        self.projected(id).is_some()
            || self
                .unity
                .as_ref()
                .is_some_and(|p| p.ancestors.contains(&id))
    }

    pub(super) fn check_unity_mutation(&self, id: u64) -> OpsResult<()> {
        let Some(p) = &self.unity else { return Ok(()) };
        if self.unity_protected(id) {
            return Err(OpsError::AccessDenied);
        }
        // A lock created since mount still uses WinFsp. Don't let its name be
        // removed or redirected while the associated database is projected.
        if p.files.len() < NAMES.len() {
            let db = self.ro_pool.get()?;
            for name in NAMES {
                if crate::copy::lookup_child(&db, self.ws_id, p.library, name)
                    .map_err(map_err)?
                    .is_some_and(|(child, _)| child == id)
                {
                    return Err(OpsError::AccessDenied);
                }
            }
        }
        Ok(())
    }

    // Hold exclusive handles until the dispatcher and final durable flush have
    // finished. A failed WinFsp preflight must reopen access to all targets.
    pub(crate) fn prepare_unity_stop(
        &self,
        prepare: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(p) = &self.unity else {
            return prepare();
        };
        *p.closing.lock().unwrap() = Some(p.fence(0).map_err(|e| e.to_string())?);
        if let Err(e) = prepare() {
            p.closing.lock().unwrap().take();
            return Err(e);
        }
        Ok(())
    }

    // A copy may open additional readers, but no writers (including writable
    // mapped sections) may exist from the metadata sample through commit.
    pub(super) fn unity_copy_guard(
        &self,
        opts: crate::copy::CopyOptions,
    ) -> crate::Result<Vec<File>> {
        let Some(p) = &self.unity else {
            return Ok(Vec::new());
        };
        if opts.keep_going || opts.allow_self {
            return Err(invalid("partial copies are disabled for Unity DB mounts"));
        }
        if p.files.len() != NAMES.len() {
            return Err(invalid(
                "copy requires both databases and both locks projected; close Unity and remount",
            ));
        }
        let files = p.fence(SHARE_READ)?;
        for file in &files {
            file.sync_all()?;
        }
        Ok(files)
    }

    // v2 cp preserves written_ns in SQLite. A later direct mount reads NTFS
    // first, so stamp newly copied loose databases before publishing the tree.
    pub(super) fn finish_unity_copy(
        &self,
        tx: &Connection,
        inv: &crate::copy::CopyInvalidations,
    ) -> crate::Result<()> {
        let ws = inv.dst_ws_id;
        let overlay = self.store.overlay();
        for (parent, name) in &inv.dentries {
            if !NAMES.contains(&name.as_slice()) {
                continue;
            }
            let Some((id, KIND_FILE)) = crate::copy::lookup_child(tx, ws, *parent, name)? else {
                continue;
            };
            let row = load_inode(tx, ws, id)?.ok_or_else(|| invalid("missing copy"))?;
            if row.storage_mode != STORAGE_OVERLAY || row.attributes & REPARSE != 0 {
                continue;
            }
            if overlay.slab(ws)?.contains(id) {
                overlay.sync_slab(ws)?; // promote() restores the timestamp later.
                continue;
            }
            overlay.evict_handle(ws, id);
            let file = File::options()
                .write(true)
                .open(overlay.file_path(ws, id))?;
            if file.metadata()?.len() != row.size {
                return Err(invalid("copied database length mismatch"));
            }
            if let Ok(ns) = u64::try_from(row.written_ns) {
                file.set_modified(UNIX_EPOCH + Duration::from_nanos(ns))?;
            }
            file.sync_all()?;
        }
        Ok(())
    }

    pub(super) fn present_listing<T>(
        &self,
        dir: u64,
        items: &mut [(T, NodeInfo)],
    ) -> OpsResult<()> {
        if self.unity.as_ref().is_some_and(|p| p.library == dir) {
            for (_, info) in items {
                if let Some(target) = self.projected(info.file_id) {
                    target.present(info)?;
                }
            }
        }
        Ok(())
    }

    // Direct NTFS writes never enter dirty_inodes. Sample only the four selected
    // files at existing flush boundaries, even when there are no WinFsp writes.
    pub(super) fn sync_unity(&self, durable: bool) -> crate::Result<()> {
        let Some(probe) = &self.unity else {
            return Ok(());
        };
        let closing = probe.closing.lock().unwrap();
        for (i, &(id, ref target)) in probe.files.iter().enumerate() {
            let mut prev = target.persisted.lock().unwrap();
            if durable {
                if let Some(files) = closing.as_ref() {
                    files[i].sync_all()?;
                } else {
                    File::options().write(true).open(&target.path)?.sync_all()?;
                }
            }
            let (size, written) = target.stat()?;
            if *prev == (size, written) {
                continue;
            }
            let conn = self.store.lock_meta();
            let changed = conn.execute(
                "UPDATE inodes SET size=?1, written_ns=?2, changed_ns=max(changed_ns,?2)
                 WHERE ws_id=?3 AND inode_id=?4 AND storage_mode=?5 AND pinned_overlay=1",
                params![
                    size as i64,
                    written,
                    self.ws_id as i64,
                    id as i64,
                    STORAGE_OVERLAY
                ],
            )?;
            if changed != 1 {
                return Err(invalid("projected inode disappeared or changed storage"));
            }
            self.store.invalidate_inode(self.ws_id, id);
            if let Some(index) = &self.resident {
                index.invalidate(id);
            }
            *prev = (size, written);
        }
        Ok(())
    }

    pub(super) fn unity_name(&self, parent: u64, folded: &[u8]) -> bool {
        self.unity
            .as_ref()
            .is_some_and(|p| p.library == parent && NAMES.contains(&folded))
    }

    pub(super) fn projected(&self, id: u64) -> Option<&Target> {
        self.unity
            .as_ref()?
            .files
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, f)| f)
    }

    pub(crate) fn with_unity_probe(mut self, network: bool) -> crate::Result<Self> {
        let Some(rel) = std::env::var_os("DEDUPFS_P18_LIBRARY") else {
            return Ok(self);
        };
        // A failed attach (e.g. live native handles after a crash) must not
        // let Drop publish a clean shutdown marker.
        self.finalized = true;
        if network || self.store.link_format {
            return Err(invalid("requires a local v2 test mount without hard links"));
        }
        let rel = rel
            .to_str()
            .ok_or_else(|| invalid("invalid Library path"))?;
        let parts = rel.split(['/', '\\']);
        if !parts
            .clone()
            .next_back()
            .is_some_and(|s| s.eq_ignore_ascii_case("Library"))
        {
            return Err(invalid("expected workspace-relative Library directory"));
        }
        let conn = self.store.lock_meta();
        let lookup =
            |parent, name: &[u8]| crate::copy::lookup_child(&conn, self.ws_id, parent, name);
        let mut library = ROOT_INODE;
        let mut ancestors = Vec::new();
        for part in parts {
            if matches!(part, "" | "." | "..") || part.contains(':') {
                return Err(invalid("invalid Library component"));
            }
            let Some((id, KIND_DIR)) = lookup(library, &fold_bytes(part.as_bytes()))? else {
                return Err(invalid("Library directory missing"));
            };
            library = id;
            ancestors.push(id);
        }
        let mut files = Vec::new();
        for name in NAMES {
            let Some((id, KIND_FILE)) = lookup(library, name)? else {
                continue;
            };
            let row = load_inode(&conn, self.ws_id, id)?.ok_or_else(|| invalid("missing inode"))?;
            // Direct NTFS writes would bypass an inode's virtual read-only bit.
            const READONLY: u32 = 1;
            if !row.pinned_overlay
                || row.storage_mode != STORAGE_OVERLAY
                || row.attributes & (REPARSE | READONLY) != 0
            {
                continue;
            }
            let path: PathBuf = self.store.overlay().file_path(self.ws_id, id);
            let parent = path.parent().unwrap();
            if crate::meta::normalize_local_path(&parent.canonicalize()?) != parent {
                return Err(invalid("redirected overlay directory"));
            }
            match path.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    promote(&self.store, self.ws_id, &row, &path)?
                }
                Err(e) => return Err(e.into()),
                Ok(m) if !m.is_file() => return Err(invalid("not a regular overlay")),
                Ok(_) => {}
            }
            let real = crate::meta::normalize_local_path(&path.canonicalize()?);
            if real != crate::meta::normalize_local_path(&path) {
                return Err(invalid("unsafe overlay path"));
            }
            files.push((
                id,
                Target {
                    link: symlink(&real)?,
                    _guards: protect(&real, !name.ends_with(b"-LOCK"))?,
                    path: real,
                    persisted: Mutex::new((row.size, row.written_ns)),
                },
            ));
        }
        drop(conn);
        eprintln!("Unity DB probe: {} direct files", files.len());
        self.unity = Some(Projection {
            library,
            ancestors,
            files,
            closing: Mutex::new(None),
        });
        let _startup = self.unity.as_ref().unwrap().fence(0)?;
        self.sync_unity(false)?;
        self.finalized = false;
        Ok(self)
    }
}

#[test]
fn encodes_local_utf16_targets_only() {
    let path = std::path::Path::new(r"F:\库\🗃\i12.dat");
    let data = symlink(path).unwrap();
    assert_eq!(
        crate::reparse::validate(&data, false),
        Some(fs_winfsp::file_info::SYMLINK_TAG)
    );
    let len = u16::from_le_bytes([data[10], data[11]]) as usize;
    let target = data[20..20 + len]
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect::<Vec<_>>();
    assert_eq!(String::from_utf16(&target).unwrap(), r"\??\F:\库\🗃\i12.dat");
    for name in [r"\\server\share\i.dat", r"C:i.dat", r"..\i.dat", ""] {
        assert!(symlink(std::path::Path::new(name)).is_err());
    }
}
