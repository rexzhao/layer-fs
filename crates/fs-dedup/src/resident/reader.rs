//! Read-only WorkspaceOps for the P3 comparison. No maintenance or control pipe.
use super::{MetaMode, ResidentIndex};
use crate::meta::{KIND_DIR, ROOT_INODE};
use crate::{DedupStore, DedupWorkspaceBackend};
use fs_semantics::{
    attributes::report,
    disposition::{Action, Disposition},
};
use fs_winfsp::ops::*;
use std::sync::atomic::{AtomicU64, Ordering};

enum Source {
    Sqlite(Box<DedupWorkspaceBackend>),
    Resident(Box<ResidentIndex>, Box<super::content::Content>),
}

pub struct ReadOnlyBackend {
    source: Source,
    lookups: AtomicU64,
    names: super::names::NameCache,
}

impl ReadOnlyBackend {
    /// Only use with quiescent, disposable fixtures. P2 runs its usual open/close maintenance.
    pub fn open(
        root: &std::path::Path,
        ws: &str,
        mode: MetaMode,
        cache: usize,
    ) -> crate::Result<Self> {
        let source = match mode {
            MetaMode::Sqlite => Source::Sqlite(Box::new(DedupWorkspaceBackend::open(
                DedupStore::open_with_cache(root, cache)?,
                ws,
            )?)),
            MetaMode::Resident => {
                let index = ResidentIndex::load(root, ws)?;
                let content = super::content::Content::open(root, index.workspace, cache)?;
                Source::Resident(Box::new(index), Box::new(content))
            }
        };
        Ok(Self {
            source,
            lookups: AtomicU64::new(0),
            names: super::names::NameCache::new(128 * 1024 * 1024),
        })
    }

    pub fn with_name_budget(mut self, bytes: usize) -> Self {
        self.names = super::names::NameCache::new(bytes);
        self
    }
    pub fn name_cache_stats(&self) -> (usize, u64) {
        self.names.stats()
    }
    pub fn lookups(&self) -> u64 {
        self.lookups.load(Ordering::Relaxed)
    }

    fn resolve<'a>(
        index: &'a ResidentIndex,
        path: &Path<'_>,
        mut normalized: Option<&mut String>,
    ) -> OpsResult<(u64, u64, &'a [u8])> {
        let key = path.key();
        let sep = |b: &u8| matches!(b, b'/' | b'\\');
        let start = usize::from(key.first().is_some_and(sep));
        let end = key.len() - usize::from(key[start..].last().is_some_and(sep));
        if start == end {
            if let Some(s) = normalized {
                s.push('\\');
            }
            return Ok((ROOT_INODE, ROOT_INODE, b""));
        }
        let mut parts = key[start..end].split(sep).peekable();
        if parts
            .clone()
            .any(|p| p.is_empty() || p == b"." || p == b"..")
        {
            return Err(OpsError::InvalidParameter);
        }
        let mut parent = ROOT_INODE;
        while let Some(part) = parts.next() {
            let (id, name) = index.lookup(parent, part).ok_or(OpsError::NotFound)?;
            if let Some(s) = normalized.as_deref_mut() {
                s.push('\\');
                s.push_str(&String::from_utf8_lossy(name));
            }
            if parts.peek().is_none() {
                return Ok((id, parent, name));
            }
            if index.inode(id).ok_or(OpsError::NotFound)?.kind != KIND_DIR {
                return Err(OpsError::NotADirectory);
            }
            parent = id;
        }
        Err(OpsError::InvalidParameter)
    }

    fn open_path(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
        normalize: bool,
    ) -> OpsResult<(OpenOutcome, Option<String>)> {
        if !matches!(disposition, Disposition::Open | Disposition::OpenIf) {
            return Err(OpsError::ReadOnly);
        }
        self.lookups.fetch_add(1, Ordering::Relaxed);
        match &self.source {
            Source::Sqlite(db) if normalize => {
                db.open_entry_normalized(path, Disposition::Open, target)
            }
            Source::Sqlite(db) => db
                .open_entry(path, Disposition::Open, target)
                .map(|out| (out, None)),
            Source::Resident(index, _) => {
                let mut canonical = normalize.then(|| String::with_capacity(path.display().len()));
                let (id, parent, name) = Self::resolve(index, path, canonical.as_mut())?;
                let node = info(index, id)?;
                match (target, node.kind) {
                    (OpenTarget::FileOnly, Kind::Directory) => return Err(OpsError::IsADirectory),
                    (OpenTarget::DirOnly, Kind::File) => return Err(OpsError::NotADirectory),
                    _ => {}
                }
                Ok((
                    OpenOutcome {
                        file_id: id,
                        kind: node.kind,
                        action: Action::Open,
                        size: node.size,
                        times: node.times,
                        attributes: node.attributes,
                        binding: (parent, name.to_vec()),
                        replaced: None,
                    },
                    canonical,
                ))
            }
        }
    }
}

fn info(index: &ResidentIndex, id: u64) -> OpsResult<NodeInfo> {
    Ok(node_info(id, index.inode(id).ok_or(OpsError::NotFound)?))
}

pub(super) fn node_info(id: u64, r: &super::Inode) -> NodeInfo {
    let dir = r.kind == KIND_DIR;
    NodeInfo {
        file_id: id,
        kind: if dir { Kind::Directory } else { Kind::File },
        size: if dir { 0 } else { r.size },
        attributes: Attributes(report(dir, r.attributes)),
        times: Times {
            created: r.created_ns,
            accessed: r.accessed_ns,
            written: r.written_ns,
            changed: r.changed_ns,
        },
    }
}

impl WorkspaceOps for ReadOnlyBackend {
    fn read_only_volume(&self) -> bool {
        true
    }
    fn get_info(&self, id: u64) -> OpsResult<NodeInfo> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        match &self.source {
            Source::Sqlite(db) => db.get_info(id),
            Source::Resident(index, _) => info(index, id),
        }
    }
    fn lookup_info(&self, path: &Path<'_>) -> OpsResult<NodeInfo> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        match &self.source {
            Source::Sqlite(db) => db.lookup_info(path),
            Source::Resident(index, _) => info(index, Self::resolve(index, path, None)?.0),
        }
    }
    fn lookup_child_info(&self, parent: u64, name: &[u8]) -> OpsResult<(Vec<u8>, NodeInfo)> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        match &self.source {
            Source::Sqlite(db) => db.lookup_child_info(parent, name),
            Source::Resident(index, _) => {
                let (id, stored) = index.lookup(parent, name).ok_or(OpsError::NotFound)?;
                Ok((stored.to_vec(), info(index, id)?))
            }
        }
    }
    fn open_entry_normalized(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<(OpenOutcome, Option<String>)> {
        self.open_path(path, disposition, target, true)
    }
    fn open_entry(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<OpenOutcome> {
        Ok(self.open_path(path, disposition, target, false)?.0)
    }
    fn create_or_open(&self, path: &Path<'_>, d: Disposition) -> OpsResult<OpenOutcome> {
        self.open_entry(path, d, OpenTarget::FileOnly)
    }
    fn open_dir(&self, path: &Path<'_>) -> OpsResult<u64> {
        Ok(self
            .open_entry(path, Disposition::Open, OpenTarget::DirOnly)?
            .file_id)
    }
    fn dir_binding(&self, path: &Path<'_>) -> Option<DirOutcome> {
        let out = self
            .open_entry(path, Disposition::Open, OpenTarget::DirOnly)
            .ok()?;
        (out.file_id != ROOT_INODE).then_some(DirOutcome {
            id: out.file_id,
            binding: out.binding,
        })
    }
    fn read_dir_utf16_cached(&self, id: u64) -> OpsResult<DirListingUtf16> {
        let index = match &self.source {
            Source::Sqlite(db) => return db.read_dir_utf16_cached(id),
            Source::Resident(index, _) => index,
        };
        listing(index, &self.names, id, |child| info(index, child))
    }

    fn try_fill_dir_first_page(
        &self,
        id: u64,
        out: &mut fs_winfsp::dir_buffer::DirBuffer<'_>,
    ) -> OpsResult<Option<bool>> {
        let index = match &self.source {
            Source::Sqlite(db) => return db.try_fill_dir_first_page(id, out),
            Source::Resident(index, _) => index,
        };
        first_page(index, id, out, |child| info(index, child))
    }
    fn read_dir(&self, id: u64) -> OpsResult<Vec<DirEntry>> {
        match &self.source {
            Source::Sqlite(db) => db.read_dir(id),
            Source::Resident(index, _) => index
                .list(id)
                .ok_or(OpsError::NotADirectory)?
                .map(|(file_id, name)| {
                    Ok(DirEntry {
                        file_id,
                        name: name.to_vec(),
                        kind: info(index, file_id)?.kind,
                    })
                })
                .collect(),
        }
    }
    fn read(&self, id: u64, offset: u64, len: usize) -> OpsResult<Vec<u8>> {
        let size = self.get_info(id)?.size.saturating_sub(offset);
        let mut buf = vec![0; size.min(len as u64) as usize];
        let n = self.read_into(id, offset, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }
    fn read_file(&self, id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        self.read_into(id, offset, dst)
    }
    fn read_into(&self, id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        match &self.source {
            Source::Sqlite(db) => db.read_into(id, offset, dst),
            Source::Resident(index, content) => {
                if index.inode(id).ok_or(OpsError::NotFound)?.kind == KIND_DIR {
                    return Err(OpsError::IsADirectory);
                }
                content
                    .read(index, id, offset, dst)
                    .map_err(|e| OpsError::Other(e.to_string()))
            }
        }
    }
    fn mkdir(&self, _: &Path<'_>) -> OpsResult<u64> {
        Err(OpsError::ReadOnly)
    }
    fn write(&self, _: u64, _: u64, _: &[u8]) -> OpsResult<usize> {
        Err(OpsError::ReadOnly)
    }
    fn set_size(&self, _: u64, _: u64) -> OpsResult<()> {
        Err(OpsError::ReadOnly)
    }
    fn set_basic_info(&self, _: u64, _: BasicInfoUpdate) -> OpsResult<NodeInfo> {
        Err(OpsError::ReadOnly)
    }
    fn set_times(
        &self,
        _: u64,
        _: Option<i64>,
        _: Option<i64>,
        _: Option<i64>,
        _: Option<i64>,
    ) -> OpsResult<()> {
        Err(OpsError::ReadOnly)
    }
    fn set_attributes(&self, _: u64, _: Attributes) -> OpsResult<()> {
        Err(OpsError::ReadOnly)
    }
    fn rename(&self, _: &Path<'_>, _: &Path<'_>, _: bool) -> OpsResult<RenameOutcome> {
        Err(OpsError::ReadOnly)
    }
    fn remove_at(&self, _: u64, _: &[u8], _: u64) -> OpsResult<()> {
        Err(OpsError::ReadOnly)
    }
    fn flush(&self) -> OpsResult<()> {
        Ok(())
    }
}

pub(super) fn listing(
    index: &ResidentIndex,
    names: &super::names::NameCache,
    id: u64,
    get: impl Fn(u64) -> OpsResult<NodeInfo>,
) -> OpsResult<DirListingUtf16> {
    let own = get(id)?;
    let names = names.names(index, id)?;
    let mut out = Vec::with_capacity(names.len() + 2);
    if id != ROOT_INODE {
        out.push((std::sync::Arc::from([46u16]), own.clone()));
        out.push((std::sync::Arc::from([46u16, 46]), own));
    }
    for (name, child) in names.iter() {
        out.push((name.clone(), get(*child)?));
    }
    Ok(std::sync::Arc::new(out))
}

pub(super) fn first_page(
    index: &ResidentIndex,
    id: u64,
    out: &mut fs_winfsp::dir_buffer::DirBuffer<'_>,
    get: impl Fn(u64) -> OpsResult<NodeInfo>,
) -> OpsResult<Option<bool>> {
    use fs_winfsp::file_info::file_info;
    let items = index.list(id).ok_or(OpsError::NotADirectory)?;
    if !out.can_fit_records(items.len() + 2 * usize::from(id != ROOT_INODE)) {
        crate::io_profile::DIR_TOO_WIDE.add(1);
        return Ok(None);
    }
    let mut push = |child, name: &[u16]| -> OpsResult<bool> {
        let record = file_info(&get(child)?).map_err(|_| OpsError::InvalidParameter)?;
        Ok(out.push(name, &record))
    };
    if id != ROOT_INODE && (!push(id, &[46])? || !push(id, &[46, 46])?) {
        out.reset();
        return Ok(None);
    }
    let mut buf = [0u16; 255];
    for (child, name) in items {
        let text = String::from_utf8_lossy(name);
        if text.len() > buf.len() {
            crate::io_profile::DIR_NAME_OVERFLOW.add(1);
            out.reset();
            return Ok(None);
        }
        let mut n = 0;
        for unit in text.encode_utf16() {
            buf[n] = unit;
            n += 1;
        }
        if !push(child, &buf[..n])? {
            out.reset();
            return Ok(None);
        }
    }
    if !out.push_eof() {
        out.reset();
        return Ok(None);
    }
    Ok(Some(true))
}
