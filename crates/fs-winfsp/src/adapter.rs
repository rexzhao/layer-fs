//! The adapter: a handle table in front of a `WorkspaceOps` backend (P3-4 step 0b).
//!
//! P3-3a built the two halves and deliberately did not wire them: the handle table and the backend were tested separately,
//! and criterion 3's **adapter half** (`DeletePending`) was left to this card. Wiring them here — still in pure Rust, still
//! without FFI — keeps the FFI layer to "plumbing" instead of "plumbing + first semantic verification of delete-pending",
//! which is the part that cannot be debugged through a real mount.
//!
//! **One mount = one `Adapter`.** It owns the backend and the table; an FFI callback borrows it. A callback that built a
//! fresh adapter would re-open the workspace per operation: two tables, two views of delete-pending, and a cost.

use fs_windows::share::Mask;

use crate::handles::{CloseEffect, HandleId, HandleTable};
use crate::ops::{
    Attributes, DirEntry, Kind, NodeInfo, OpsError, OpsResult, RenameOutcome, WorkspaceOps,
};

/// The per-mount configuration the callbacks need: what a path resolves to, what an entry looks like, how to create one, and
/// what a directory holds.
///
/// These used to be process-wide `OnceLock`s. That worked for exactly one mount and made every test share one configuration —
/// and worse, a lookup with no configuration returned **the previous configuration** instead of nothing (352: a process-wide
/// static invents an answer where `None` is the truth). They live here now because they belong to the mount.
#[derive(Clone, Default)]
pub struct AdapterConfig {
    /// The volume answer (`GetVolumeInfo`). Configuration, not state: it is decided before the mount starts and does not
    /// change while it runs — which is why it belongs to the mount rather than to the process.
    pub volume: Option<crate::abi::VolumeInfo>,
    /// Where the two capacity numbers come from, asked on **every** `GetVolumeInfo`.
    ///
    /// The label above is configuration; these numbers are state. A placeholder here is not a rounding error — it is a number the user reads and cannot reconcile
    /// with anything (measured: Explorer showed "1 GB, 512 MB used" for every mount, because the placeholder was never replaced).
    pub capacity: Option<crate::callbacks::CapacitySource>,
    /// `path -> FileId`, for `Open`/`Create`/`GetSecurityByName`.
    pub resolve: Option<fn(&str) -> Option<u64>>,
    /// `FileId -> metadata`, for `GetFileInfo`.
    pub lookup: Option<fn(u64) -> Option<NodeInfo>>,
    /// `path -> FileId`, creating the entry: the one path→id entry point (`create_or_open`), not a second translation.
    pub make: Option<fn(&str) -> Option<u64>>,
    /// `dir id -> entries`, for `ReadDirectory`.
    pub list: Option<fn(u64) -> Vec<ListEntry>>,
}

impl std::fmt::Debug for AdapterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdapterConfig")
            .field("resolve", &self.resolve.is_some())
            .field("lookup", &self.lookup.is_some())
            .field("make", &self.make.is_some())
            .field("list", &self.list.is_some())
            .finish()
    }
}

/// One directory entry as the callbacks see it.
pub type ListEntry = (std::sync::Arc<[u16]>, NodeInfo);

/// Number of independent handle-table shards (power of two).
/// Every `file_id` hashes to `file_id & (HANDLE_SHARDS - 1)`, and each shard issues `HandleId`s
/// congruent to its shard index mod `HANDLE_SHARDS`, so `open_handle`, `cleanup`, `close`,
/// `set_delete`, and `has_open_handles` touch ONLY 1 of 32 shard mutexes in O(1).
const HANDLE_SHARDS: usize = 32;
const HANDLE_SHARD_MASK: usize = HANDLE_SHARDS - 1;

fn new_handle_shards() -> [std::sync::Mutex<HandleTable>; HANDLE_SHARDS] {
    std::array::from_fn(|idx| {
        std::sync::Mutex::new(HandleTable::with_stride(idx as u64, HANDLE_SHARDS as u64))
    })
}

/// A backend plus the handle table that gives its operations Windows handle semantics.
pub struct Adapter<B: WorkspaceOps> {
    ops: B,
    pub(crate) private_descriptor: Option<Vec<u8>>,
    #[cfg(windows)]
    pub(crate) recycle_bin: Option<crate::manager::RecycleBinSecurity>,
    #[cfg(windows)]
    pub(crate) resolver: Option<crate::reparse::Resolver>,
    #[cfg(windows)]
    pub(crate) trace: Option<Box<crate::trace::Trace>>,
    /// Sharded handle tables so concurrent WinFsp dispatcher threads serving different files
    /// never serialize behind a single global `Mutex<HandleTable>` on `Open`/`Cleanup`/`Close`.
    handles: [std::sync::Mutex<HandleTable>; HANDLE_SHARDS],
    config: AdapterConfig,
    /// The admission gate (S3 card §3): `restore` / `switch` close it, and the three path-entering callbacks hold a ticket for their whole run.
    ///
    /// One per mount, like the handle table, and for the same reason: the decision is "may this mount change its view right now", not a process-wide policy.
    admission: crate::admission::Gatekeeper,
    /// `FileContext` allocations and frees **for this mount**.
    ///
    /// Process-wide counters answered the question "did anything leak anywhere"; per-mount counters answer "did *this* mount
    /// balance", which is the question a teardown actually asks — and the reason 300 moves them here.
    contexts: (
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicUsize,
    ),
}

impl<B: WorkspaceOps> std::fmt::Debug for Adapter<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Adapter")
            .field(
                "handles",
                &self
                    .shard_for_file(0)
                    .lock()
                    .expect("handle table")
                    .handles_of(0)
                    .len(),
            )
            .finish_non_exhaustive()
    }
}

impl<B: WorkspaceOps> Adapter<B> {
    #[inline]
    fn shard_for_file(&self, file_id: u64) -> &std::sync::Mutex<HandleTable> {
        &self.handles[(file_id as usize) & HANDLE_SHARD_MASK]
    }

    #[inline]
    fn shard_for_handle(&self, handle: HandleId) -> &std::sync::Mutex<HandleTable> {
        &self.handles[(handle.get() as usize) & HANDLE_SHARD_MASK]
    }

    /// Restricted ACL for this volume and its local control pipe, if configured.
    pub fn private_descriptor(&self) -> Option<&[u8]> {
        self.private_descriptor.as_deref()
    }

    /// Only the live, direct /$RECYCLE.BIN/<mount user SID> directory gets
    /// Shell's compatibility descriptor. GetSecurityByName stays private.
    #[cfg(windows)]
    pub(crate) fn recycle_descriptor(&self, handle: HandleId) -> Option<&[u8]> {
        let bin = self.recycle_bin.as_ref()?;
        let id = {
            let table = self.shard_for_handle(handle).lock().ok()?;
            let h = table.get(handle)?;
            if !h.is_dir || !table.bound_name(h.file_id)?.eq_ignore_ascii_case(bin.user.as_bytes()) {
                return None;
            }
            h.file_id
        };
        // Revalidate after renames, including moves of the parent. Never
        // consult the backend under the handle lock or cache a stale id.
        let _ticket = self.admit().ok()?;
        let path = format!("/$RECYCLE.BIN/{}", bin.user);
        let node = self.ops.lookup_info(&crate::ops::Path::new(path.as_bytes())).ok()?;
        (node.file_id == id && node.kind == Kind::Directory
            && node.attributes.0 & crate::file_info::REPARSE == 0)
            .then_some(bin.descriptor.as_slice())
    }

    /// Wraps a backend. One adapter per mounted volume.
    pub fn new(ops: B) -> Self {
        Self {
            ops,
            private_descriptor: None,
            #[cfg(windows)]
            recycle_bin: None,
            #[cfg(windows)]
            resolver: None,
            #[cfg(windows)]
            trace: None,
            handles: new_handle_shards(),
            config: AdapterConfig::default(),
            admission: crate::admission::Gatekeeper::new(),
            contexts: (
                std::sync::atomic::AtomicUsize::new(0),
                std::sync::atomic::AtomicUsize::new(0),
            ),
        }
    }

    /// Wraps a backend together with this mount's configuration.
    pub fn with_config(ops: B, config: AdapterConfig) -> Self {
        Self {
            ops,
            private_descriptor: None,
            #[cfg(windows)]
            recycle_bin: None,
            #[cfg(windows)]
            resolver: None,
            #[cfg(windows)]
            trace: None,
            handles: new_handle_shards(),
            config,
            admission: crate::admission::Gatekeeper::new(),
            contexts: (
                std::sync::atomic::AtomicUsize::new(0),
                std::sync::atomic::AtomicUsize::new(0),
            ),
        }
    }

    /// Records one `FileContext` allocation for this mount.
    pub fn note_context_allocated(&self) {
        self.contexts
            .0
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records one `FileContext` free for this mount.
    pub fn note_context_freed(&self) {
        self.contexts
            .1
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// `(allocated, freed)` for this mount: equal after a clean teardown.
    #[must_use]
    pub fn context_counts(&self) -> (usize, usize) {
        (
            self.contexts.0.load(std::sync::atomic::Ordering::Relaxed),
            self.contexts.1.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// How many file objects this mount currently has open.
    ///
    /// Read from the **handle table**, not from the context counters: the counters answer "was every context released", which is a teardown question, while
    /// this answers "is a file open right now", which is the question `status.handles` reports and the one a remote `umount` refuses on (ADR-010 §7.2).
    #[must_use]
    pub fn open_handles(&self) -> usize {
        self.handles
            .iter()
            .map(|shard| shard.lock().expect("handle table").len())
            .sum()
    }

    /// **File** handles open on this adapter, and directory handles (S3 card §3.2).
    ///
    /// Exposed as a pair on purpose: `restore`/`switch` block on the first and merely report the second, and a caller that could ask for only one of them
    /// would be free to forget the other half of the rule.
    #[must_use]
    pub fn open_handle_kinds(&self) -> (usize, usize) {
        self.handles
            .iter()
            .fold((0, 0), |(files, dirs), shard| {
                let (f, d) = shard.lock().expect("handle table").handle_kinds();
                (files + f, dirs + d)
            })
    }

    /// True when at least one handle is currently open on `file_id` (O(1)).
    #[must_use]
    pub fn has_open_handles(&self, file_id: u64) -> bool {
        self.shard_for_file(file_id)
            .lock()
            .expect("handle table")
            .has_open_handles(file_id)
    }

    /// Takes a **ticket** for one path-entering callback (S3 card §3.2).
    ///
    /// The ticket must be held for the whole callback — resolve, backend call, handle registration — because that is the window a `restore` has to exclude: a
    /// callback that resolved against the old view and registers afterwards would hand out a handle to an object that no longer exists.
    ///
    /// # Errors
    ///
    /// [`crate::admission::Refused::Closing`] while a `switch` is running. The status this becomes is **not** decided here: it is the measured Win32 answer
    /// for an open on a volume that is being dismounted, and it is filled in with the pipe step rather than guessed (429).
    pub fn admit(&self) -> Result<crate::admission::Ticket<'_>, crate::admission::Refused> {
        self.admission.admit()
    }

    /// What the admission gate says right now.
    #[must_use]
    pub fn admission_kind(&self) -> crate::admission::Admission {
        self.admission.admission()
    }

    /// Stops new opens and waits for the ones in flight; the file/directory split comes from **this** adapter's table.
    ///
    /// The counts are read here rather than passed in, so a caller cannot hand `quiesce` a different table's numbers — the rule and the table belong to the
    /// same mount.
    pub fn quiesce(
        &self,
        kind: crate::admission::QuiesceKind,
        wait: std::time::Duration,
    ) -> crate::admission::Quiesce<'_> {
        self.admission
            .quiesce(kind, || self.open_handle_kinds(), wait)
    }

    /// The backend, borrowed: the callbacks need `read_dir`/`get_info` directly, and going through the adapter's handle semantics
    /// would be the wrong question for a listing (there is no handle — the directory id is already known).
    #[must_use]
    pub fn backend(&self) -> &B {
        &self.ops
    }

    /// This mount's configuration.
    #[must_use]
    pub fn config(&self) -> AdapterConfig {
        self.config.clone()
    }

    /// The backend, for the operations that are path-based by nature.
    pub fn ops(&self) -> &B {
        &self.ops
    }

    /// Opens `path` and registers a handle.
    ///
    /// The delete-pending check has to happen **before** the backend is asked to create or truncate anything, or a
    /// refused open would leave a truncated file behind. The trait has no "resolve only" call, so this probes with
    /// `Disposition::Open` — the one value that cannot mutate — and refuses if the entry it names is pending. That costs
    /// one extra backend call per open, which is the price of "refused means unchanged"; the alternative is to let the
    /// mutation happen and then refuse the handle, which is a log that says "denied" over a file that was already emptied.
    ///
    /// # Errors
    ///
    /// [`OpsError::DeletePending`] when the entry is pending, [`OpsError::SharingViolation`] per the share matrix, or
    /// whatever the backend reports.
    pub fn open(
        &mut self,
        path: &[u8],
        disposition: fs_semantics::disposition::Disposition,
        desired: Mask,
        share: Mask,
        delete_on_close: bool,
    ) -> OpsResult<(HandleId, u64, Kind)> {
        if let Ok(existing) = self.ops.create_or_open(
            &crate::ops::Path::new(path),
            fs_semantics::disposition::Disposition::Open,
        ) {
            let table = self
                .shard_for_file(existing.file_id)
                .lock()
                .expect("handle table");
            if table.is_pending(existing.file_id) {
                return Err(OpsError::DeletePending);
            }
            if self.ops.managed_links()
                && table.different_binding(
                    existing.file_id,
                    existing.binding.0,
                    &existing.binding.1,
                )
            {
                return Err(OpsError::SharingViolation);
            }
        }

        let outcome = self
            .ops
            .create_or_open(&crate::ops::Path::new(path), disposition)?;
        let mut table = self
            .shard_for_file(outcome.file_id)
            .lock()
            .expect("handle table");
        table.remember_binding(
            outcome.file_id,
            outcome.binding.0,
            outcome.binding.1.clone(),
        );
        let handle = table.open(
            outcome.file_id,
            desired,
            share,
            delete_on_close,
            // The kind comes from the **backend's own answer**, not from the disposition: a `FILE_OPEN` can land on either, and this field is what
            // `restore`/`switch` count when deciding whether a file handle is in the way (S3 §3.2).
            outcome.kind == crate::ops::Kind::Directory,
        )?;
        Ok((handle, outcome.file_id, outcome.kind))
    }

    /// Registers a handle on an entry **without touching the backend**.
    ///
    /// `open` cannot be used for this: it resolves the path again (`create_or_open`), and a second resolution is a second answer to a
    /// question already answered. The callbacks therefore ask the backend once and register the result here.
    ///
    /// **Sharing is not enforced yet** (`ALL_BITS` on both sides): the table has the entry, so `Cleanup`/`Close` can act on an
    /// **identity**, but the 9-cell share rule belongs to its own delivery (card U3) and arrives with its own criterion. Saying so here
    /// is what keeps "the table is wired" from being read as "sharing is implemented".
    ///
    /// # Errors
    ///
    /// [`OpsError::DeletePending`] when the entry is already delete-pending.
    pub fn open_handle(
        &self,
        file_id: u64,
        binding: Option<(u64, Vec<u8>)>,
        is_dir: bool,
    ) -> OpsResult<HandleId> {
        let wait = crate::profile::HANDLE_LOCK_WAIT.start();
        let mut table = self.shard_for_file(file_id).lock().expect("handle table");
        drop(wait);
        if table.is_pending(file_id) {
            return Err(OpsError::DeletePending);
        }
        // The binding is what `remove_at` will need at the last close. Without one the entry can still be opened and closed, but a
        // pending deletion would have no name to remove — so it is recorded here, from the backend's own answer, never guessed.
        if let Some((parent, name)) = binding {
            // WinFsp enforces sharing and byte locks by name. Never admit a second
            // name for the same live file node or overwrite its deletion binding.
            if !is_dir
                && self.ops.managed_links()
                && table.different_binding(file_id, parent, &name)
            {
                return Err(OpsError::SharingViolation);
            }
            table.remember_binding(file_id, parent, name);
        }
        table.open(
            file_id,
            fs_windows::share::Mask::ALL_BITS,
            fs_windows::share::Mask::ALL_BITS,
            false,
            is_dir,
        )
    }

    /// Reads through a handle.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for an unknown handle, or whatever the backend reports.
    pub fn read(&self, handle: HandleId, offset: u64, len: usize) -> OpsResult<Vec<u8>> {
        self.ops.read(self.file_of(handle)?, offset, len)
    }

    /// Writes through a handle, requiring write access on it.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for an unknown handle, [`OpsError::AccessDenied`] without write access.
    pub fn write(&self, handle: HandleId, offset: u64, bytes: &[u8]) -> OpsResult<usize> {
        let file_id = {
            let table = self.shard_for_handle(handle).lock().expect("handle table");
            let bound = table.get(handle).ok_or(OpsError::NotFound)?;
            if !bound.desired.has(fs_windows::share::Term::Write) {
                return Err(OpsError::AccessDenied);
            }
            bound.file_id
        };
        // Outside the lock: the backend call must not run under the table lock.
        self.ops.write(file_id, offset, bytes)
    }

    /// `get_info` through a handle.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for an unknown handle.
    pub fn get_info(&self, handle: HandleId) -> OpsResult<NodeInfo> {
        self.ops.get_info(self.file_of(handle)?)
    }

    /// `read_dir` through a handle.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for an unknown handle.
    pub fn read_dir(&self, handle: HandleId) -> OpsResult<Vec<DirEntry>> {
        self.ops.read_dir(self.file_of(handle)?)
    }

    /// `set_attributes` through a handle.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for an unknown handle.
    pub fn set_attributes(&self, handle: HandleId, attributes: Attributes) -> OpsResult<()> {
        self.ops.set_attributes(self.file_of(handle)?, attributes)
    }

    /// Handles `IRP_MJ_CLEANUP` for one user handle. When this was the **last user handle** of a
    /// delete-pending entry, performs `remove_at` synchronously (outside the table lock) and
    /// returns `true` so subsequent `RemoveDirectory` on the parent sees the entry gone immediately.
    pub fn cleanup(&self, handle: HandleId) -> bool {
        let _timer = crate::profile::CLEANUP_BACKEND.start();
        let removal = {
            let wait = crate::profile::HANDLE_LOCK_WAIT.start();
            let mut table = self.shard_for_handle(handle).lock().expect("handle table");
            drop(wait);
            match table.cleanup(handle) {
                CloseEffect::Nothing => None,
                CloseEffect::Remove(file_id) => table
                    .take_binding(file_id)
                    .map(|(parent, name)| (parent, name, file_id)),
            }
        };
        match removal {
            None => false,
            Some((parent, name, file_id)) => {
                // Outside the table lock, matching `close()`.
                let _ = self.ops.remove_at(parent, &name, file_id);
                true
            }
        }
    }

    /// Handles `IRP_MJ_CLEANUP` with `FspCleanupDelete` from real WinFsp (`SupportsPosixUnlinkRename`):
    /// unlinks the entry synchronously right away (even if another handle is still open, matching
    /// `winfsp.h:370-375` and `memfs.cpp:1422`), clearing `pending` and `binding` atomically so
    /// subsequent `Cleanup`/`Close` calls on remaining handles never double-delete.
    pub fn cleanup_delete_now(&self, handle: HandleId) -> bool {
        let removal = {
            let mut table = self.shard_for_handle(handle).lock().expect("handle table");
            let Some(file_id) = table.get(handle).map(|h| h.file_id) else {
                return false;
            };
            let _ = table.cleanup(handle);
            let binding = table.take_binding(file_id);
            table.removed(file_id);
            binding.map(|(parent, name)| (parent, name, file_id))
        };
        match removal {
            None => false,
            Some((parent, name, file_id)) => {
                // Outside the table lock, matching `close()`.
                let _ = self.ops.unlink_open(parent, &name, file_id);
                true
            }
        }
    }

    /// Marks the handle's entry delete-pending (phase one of two-phase deletion).
    ///
    /// # Errors
    ///
    /// [`OpsError::AccessDenied`] without `DELETE` access, [`OpsError::NotFound`] for an unknown handle.
    pub fn set_delete(&self, handle: HandleId) -> OpsResult<()> {
        self.shard_for_handle(handle)
            .lock()
            .expect("handle table")
            .set_delete(handle)
    }

    /// Closes a handle; on the last one of a pending entry the entry is removed **once**, here.
    ///
    /// The removal is the adapter's single call to `remove_at` — the table decides *when*, this performs it *once*. The name passed
    /// is the **current** one from the binding table, which is why that table exists: a stale name would make the guard refuse, and
    /// a refused removal reads as "cannot delete" rather than "wrong name".
    ///
    /// **The lock is released before the backend is called.** Holding it across `remove_at` would turn a slow backend into lock
    /// contention on every other handle operation, and would make any future backend-to-adapter call a deadlock rather than a bug.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for an unknown handle or a missing binding, or whatever the backend reports.
    pub fn close(&self, handle: HandleId) -> OpsResult<()> {
        let _timer = crate::profile::CLOSE_BACKEND.start();
        let removal = {
            let wait = crate::profile::HANDLE_LOCK_WAIT.start();
            let mut table = self.shard_for_handle(handle).lock().expect("handle table");
            drop(wait);
            let unlinked = if self.ops.managed_links() {
                table
                    .get(handle)
                    .filter(|h| h.refs == 1 && !h.is_dir && !table.has_binding(h.file_id))
                    .map(|h| h.file_id)
            } else {
                None
            };
            let effect = table.close(handle)?;
            if let Some(id) = unlinked {
                drop(table);
                return self.ops.finish_unlink(id);
            }
            match effect {
                CloseEffect::Nothing => None,
                CloseEffect::Remove(file_id) => {
                    let (parent, name) = table.binding_of(file_id).ok_or_else(|| {
                        OpsError::InvalidRecord(format!("no binding for {file_id}"))
                    })?;
                    Some((parent, name, file_id))
                }
            }
        };
        match removal {
            None => Ok(()),
            Some((parent, name, file_id)) => {
                // Outside the lock, deliberately.
                self.ops.remove_at(parent, &name, file_id)?;
                self.shard_for_file(file_id)
                    .lock()
                    .expect("handle table")
                    .removed(file_id);
                Ok(())
            }
        }
    }

    /// Renames by path and moves the recorded binding: the handle keeps naming the entry, the entry keeps being findable by the
    /// adapter's deletion path.
    ///
    /// # Errors
    ///
    /// Whatever the backend reports.
    pub fn rename(&self, from: &[u8], to: &[u8], replace: bool) -> OpsResult<RenameOutcome> {
        if replace && self.ops.managed_links() {
            if let Ok(dst) = self.ops.lookup_info(&crate::ops::Path::new(to)) {
                if self.has_open_handles(dst.file_id) && !from.eq_ignore_ascii_case(to) {
                    return Err(OpsError::SharingViolation);
                }
            }
        }
        let outcome = self.ops.rename(
            &crate::ops::Path::new(from),
            &crate::ops::Path::new(to),
            replace,
        )?;
        // The backend reports which id moved (P3-4 added that field): deriving it from the path would be guessing, and a wrong guess
        // means the binding keeps the old name, so the eventual deletion is refused by the guard.
        self.shard_for_file(outcome.file_id)
            .lock()
            .expect("handle table")
            .rebind(
                outcome.file_id,
                outcome.binding.0,
                outcome.binding.1.clone(),
            );
        Ok(outcome)
    }

    fn file_of(&self, handle: HandleId) -> OpsResult<u64> {
        Ok(self
            .shard_for_handle(handle)
            .lock()
            .expect("handle table")
            .get(handle)
            .ok_or(OpsError::NotFound)?
            .file_id)
    }
}

#[cfg(all(test, windows))]
#[test]
fn recycle_descriptor_follows_only_the_current_sid_directory() {
    use crate::ops::Path;
    let bin = crate::manager::RecycleBinSecurity::current().unwrap();
    let path = format!("/$Recycle.Bin/{}", bin.user);
    let backend = crate::MockBackend::new();
    let parent = backend.mkdir(&Path::new(b"/$Recycle.Bin")).unwrap();
    let id = backend.mkdir(&Path::new(path.as_bytes())).unwrap();
    let other = backend.mkdir(&Path::new(b"/$Recycle.Bin/S-1-0-0")).unwrap();
    let mut adapter = crate::DynAdapter::new(Box::new(backend));
    let handle = adapter.open_handle(id, Some((parent, bin.user.as_bytes().to_vec())), true).unwrap();
    let sibling = adapter.open_handle(other, Some((parent, b"S-1-0-0".to_vec())), true).unwrap();
    assert!(adapter.recycle_descriptor(handle).is_none());
    let private = crate::manager::private_descriptor().unwrap();
    adapter.private_descriptor = Some(private.clone());
    let expected = crate::callbacks::descriptor_from_sddl(&format!(
        "O:{0}G:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{0})",
        bin.user
    ));
    adapter.recycle_bin = Some(bin);
    assert_eq!(adapter.recycle_descriptor(handle).unwrap(), expected);
    assert_ne!(expected, private);
    assert!(adapter.recycle_descriptor(sibling).is_none());

    // Opening by name must still check the original private ACL.
    let wide: Vec<_> = path.replace('/', "\\").encode_utf16().chain(Some(0)).collect();
    let mut buf = [0u8; 512];
    let mut size = buf.len();
    // SAFETY: wide is terminated, and size describes the writable buffer.
    let status = unsafe {
        crate::callbacks::get_security_by_name_shell(
            Some(&adapter), wide.as_ptr(), std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size,
        )
    };
    assert_eq!(status, 0);
    assert_eq!(&buf[..size], private);
    adapter.rename(b"/$Recycle.Bin", b"/old", false).unwrap();
    assert!(adapter.recycle_descriptor(handle).is_none());
    adapter.backend().mkdir(&Path::new(b"/$Recycle.Bin")).unwrap();
    adapter.backend().mkdir(&Path::new(path.as_bytes())).unwrap();
    assert!(adapter.recycle_descriptor(handle).is_none());
    adapter.close(handle).unwrap();
    adapter.close(sibling).unwrap();
}
