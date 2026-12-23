//! The adapter's handle table: sharing, reference counts, delete-pending and `DELETE_ON_CLOSE`.
//!
//! These are **adapter policy**, not core operations (P3-3a card §2): the core has no notion of a handle, so everything
//! here is about which caller may act on which `FileId` while other callers hold it. Two consequences run through the
//! whole module:
//!
//! - a handle is bound to a **`FileId`**, never to a path. A rename therefore cannot invalidate a handle, and no method
//!   here takes a path at all;
//! - the removal itself is **not** performed here. [`HandleTable::close`] reports `Remove` when the last handle of a
//!   delete-pending entry goes away, and the adapter then calls `WorkspaceOps::remove_at` once. If this module deleted
//!   anything itself, there would be two deletion paths and the "exactly once" criterion would be untestable.
//!
//! Sharing is **not** re-derived: [`fs_windows::share::admit`] is the one implementation of the 3×3 rule (card §3
//! criterion 8). A second copy here would drift, and the drift would be invisible until a real mount.

use fs_windows::share::{admit, Admission, Mask};

use crate::ops::OpsError;

/// Which handle, as an opaque token. Not a `FileId`: two handles on the same file are common and must be told apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HandleId(u64);

impl HandleId {
    /// The raw token, for assertion messages.
    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }

    /// Rebuilds a handle token from its raw value.
    ///
    /// Needed by the callbacks' direct tests, which build an `EntryContext` by hand. **A forged token cannot do any harm**: it names
    /// no open handle, so every table lookup refuses it — the token is an index, not an authority.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

/// One open handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handle {
    /// The entry this handle refers to. Stable across rename, never reused.
    pub file_id: u64,
    /// What this caller asked to do.
    pub desired: Mask,
    /// What this caller allows others to do.
    pub share: Mask,
    /// `FILE_FLAG_DELETE_ON_CLOSE`: the entry goes away when the **last** handle closes.
    pub delete_on_close: bool,
    /// How many kernel file objects refer to this entry (incremented on open, decremented on Close).
    pub refs: usize,
    /// How many user-mode handles are still open (incremented on open, decremented on Cleanup or Close).
    /// Windows Cache Manager (`Cc`) may keep kernel file objects alive after `Cleanup` until `Close`;
    /// `umount` and `quiesce` check `active_refs` so cached files do not block orderly unmount after all user handles closed.
    pub active_refs: usize,
    /// Whether the entry this handle names is a **directory** (S3 card §3.2).
    ///
    /// Needed because `restore` / `switch` block on **file** handles only (D8 = B): the shell that starts the command holds a directory handle on the volume
    /// itself, so counting those would make "`checkout` from inside the mount" impossible forever. A directory handle that outlives a restore is the NTFS
    /// "volume was dismounted" case — the view goes stale, no data is lost.
    pub is_dir: bool,
}

/// What the adapter must do after a [`HandleTable::close`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseEffect {
    /// Other handles on the entry remain; nothing to do.
    Nothing,
    /// This was the last handle and the entry is delete-pending: call `remove_at` **once**.
    ///
    /// The `FileId` is reported so the caller can use it in the guard (`expected_id`), which is what makes a
    /// delete-after-rename remove the right object rather than whatever is now at the old path.
    Remove(u64),
}

/// The table of open handles.
#[derive(Debug)]
pub struct HandleTable {
    handles: std::collections::HashMap<HandleId, Handle>,
    /// O(1) reverse index `file_id -> HandleId` (one shared handle per open file).
    by_file: std::collections::HashMap<u64, HandleId>,
    /// `FileId -> (parent, name)`: where each open entry currently lives.
    ///
    /// Keyed by **FileId**, not by handle: `remove_at` guards with an id, so the binding's lifetime has to follow the id.
    /// Cleaned up on the last close (or after `remove_at`) so long-lived mounts never leak entries.
    bindings: std::collections::HashMap<u64, (u64, Vec<u8>)>,
    next: u64,
    stride: u64,
    /// `FileId`s that have been marked delete-pending. Kept per **id**, not per name: the entry may be renamed
    /// between `set_delete(true)` and the last close, and the deletion must follow the object.
    pending: std::collections::HashSet<u64>,
}

impl Default for HandleTable {
    fn default() -> Self {
        Self::with_stride(0, 1)
    }
}

/// The whole of criterion 3's third case, as one expression.
///
/// **Criterion aid only.** This is not the adapter's policy entry point: the adapter decides when to call
/// `remove_at`, and it must not route that decision through this function to "reuse the tested rule" — a single call
/// site is what makes the "exactly once" criterion observable in `calls()`. It is `pub` so the criterion can run the
/// real rule and two wrong policies side by side in one process; production code has exactly one caller, [`HandleTable::close`].
///
/// Extracted so the criterion can be **falsified in-process**: the test runs the same table of `(remaining, pending)`
/// through this function and through two wrong policies, and requires the wrong ones to disagree. A version of this
/// criterion that could only be checked by editing the source and re-running is a criterion that will not be re-checked.
#[must_use]
pub fn close_removes(remaining: usize, pending: bool) -> bool {
    remaining == 0 && pending
}

impl HandleTable {
    /// Records where `file_id` currently lives (from `OpenOutcome.binding`).
    pub fn remember_binding(&mut self, file_id: u64, parent: u64, name: Vec<u8>) {
        self.bindings.insert(file_id, (parent, name));
    }

    /// Where `file_id` currently lives, if a handle ever recorded it.
    ///
    /// `None` is **not** "guess from the last path": an unrecorded id must fail loudly, because a guessed name would name
    /// some other object and the guard would then refuse the removal — a silent non-deletion.
    #[must_use]
    pub fn binding_of(&self, file_id: u64) -> Option<(u64, Vec<u8>)> {
        self.bindings.get(&file_id).cloned()
    }

    #[cfg(windows)]
    pub(crate) fn bound_name(&self, file_id: u64) -> Option<&[u8]> {
        self.bindings.get(&file_id).map(|(_, name)| name.as_slice())
    }

    /// WinFsp locks by name. A live, unbound node may still have mapped I/O.
    pub(crate) fn different_binding(&self, id: u64, parent: u64, name: &[u8]) -> bool {
        self.has_open_handles(id)
            && self.bindings.get(&id).is_none_or(|(p, n)| *p != parent || n != name)
    }

    pub(crate) fn has_binding(&self, id: u64) -> bool {
        self.bindings.contains_key(&id)
    }

    /// Removes and returns the recorded binding of `file_id`, if any.
    pub fn take_binding(&mut self, file_id: u64) -> Option<(u64, Vec<u8>)> {
        self.bindings.remove(&file_id)
    }

    /// Updates the binding of `file_id` after a rename moved it to `(parent, name)`.
    pub fn rebind(&mut self, file_id: u64, parent: u64, name: Vec<u8>) {
        if let Some(binding) = self.bindings.get_mut(&file_id) {
            *binding = (parent, name);
        }
    }

    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty table whose issued [`HandleId`]s follow `offset + k * stride`, allowing sharded
    /// callers (such as [`crate::Adapter`]) to route every `HandleId` directly to its shard in O(1).
    #[must_use]
    pub(crate) fn with_stride(offset: u64, stride: u64) -> Self {
        Self {
            handles: std::collections::HashMap::new(),
            by_file: std::collections::HashMap::new(),
            bindings: std::collections::HashMap::new(),
            next: offset,
            stride: stride.max(1),
            pending: std::collections::HashSet::new(),
        }
    }

    /// Opens a handle on `file_id` if sharing allows it.
    ///
    /// The 9-cell table is `fs_windows::share::admit`; this only collects the existing handles of the **same** file,
    /// which is the part the rule needs and the part a bit table cannot supply.
    ///
    /// # Errors
    ///
    /// [`OpsError::SharingViolation`] when either the new request or an existing handle forbids it;
    /// [`OpsError::DeletePending`] when the entry is already delete-pending and this is not the handle that marked it.
    pub fn open(
        &mut self,
        file_id: u64,
        desired: Mask,
        share: Mask,
        delete_on_close: bool,
        is_dir: bool,
    ) -> Result<HandleId, OpsError> {
        if self.pending.contains(&file_id) {
            // Two-phase deletion (card §3 criterion 3): once an entry is delete-pending, a **new** open is refused.
            // The handles that were already open stay usable — that is the other half of the criterion.
            return Err(OpsError::DeletePending);
        }
        // O(1) lookup via `by_file` instead of O(N) full-table scans.
        if let Some(&existing_id) = self.by_file.get(&file_id) {
            if let Some(entry) = self.handles.get_mut(&existing_id) {
                let existing = [(entry.desired, entry.share)];
                if let Admission::Refuse(_) = admit(desired, share, &existing) {
                    return Err(OpsError::SharingViolation);
                }
                entry.refs += 1;
                entry.active_refs += 1;
                if delete_on_close {
                    self.pending.insert(file_id);
                }
                return Ok(existing_id);
            }
        }
        let id = HandleId(self.next);
        self.next += self.stride;
        self.handles.insert(
            id,
            Handle {
                file_id,
                desired,
                share,
                delete_on_close,
                refs: 1,
                active_refs: 1,
                is_dir,
            },
        );
        self.by_file.insert(file_id, id);
        if delete_on_close {
            // `DELETE_ON_CLOSE` *is* delete-pending from the moment of open: new opens must be refused immediately, not
            // only after the flag is observed at close time.
            self.pending.insert(file_id);
        }
        Ok(id)
    }

    /// Marks the entry behind `handle_id` delete-pending.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for an unknown handle, [`OpsError::AccessDenied`] when the handle lacks `DELETE` access.
    pub fn set_delete(&mut self, handle_id: HandleId) -> Result<(), OpsError> {
        let handle = self.handles.get(&handle_id).ok_or(OpsError::NotFound)?;
        if !handle.desired.has(fs_windows::share::Term::Delete) {
            return Err(OpsError::AccessDenied);
        }
        self.pending.insert(handle.file_id);
        Ok(())
    }

    /// The entry behind `handle_id`, if the handle is open.
    #[must_use]
    pub fn get(&self, handle_id: HandleId) -> Option<&Handle> {
        self.handles.get(&handle_id)
    }

    /// Marks one user-mode handle as closed (`IRP_MJ_CLEANUP`) while keeping kernel file-object
    /// refs alive until `IRP_MJ_CLOSE` (e.g. while Windows Cache Manager retains a section).
    ///
    /// Per WinFsp's contract (`winfsp.h:365-374`), once the **last user handle** (`active_refs == 0`)
    /// of a delete-pending entry completes `Cleanup`, returns [`CloseEffect::Remove`] and clears
    /// the pending mark so the adapter unlinks the entry synchronously before `DeleteFileW` /
    /// `RemoveDirectoryW` returns to the caller — preventing `STATUS_DIRECTORY_NOT_EMPTY` races
    /// when a recursive delete immediately removes the parent directory before `IRP_MJ_CLOSE` fires.
    pub fn cleanup(&mut self, handle_id: HandleId) -> CloseEffect {
        let Some(handle) = self.handles.get_mut(&handle_id) else {
            return CloseEffect::Nothing;
        };
        handle.active_refs = handle.active_refs.saturating_sub(1);
        let file_id = handle.file_id;
        if handle.active_refs == 0 && self.pending.remove(&file_id) {
            CloseEffect::Remove(file_id)
        } else {
            CloseEffect::Nothing
        }
    }

    /// How many handles currently have open user-mode references.
    #[must_use]
    pub fn len(&self) -> usize {
        self.handles
            .values()
            .filter(|handle| handle.active_refs > 0)
            .count()
    }

    /// How many **file** handles are open, and how many directory handles (S3 card §3.2, D8 = B).
    ///
    /// The split is the admission rule for `restore` / `switch`: a file handle blocks, because the object under it may vanish; a directory handle is reported
    /// and let through, because the view going stale is not lost data.
    #[must_use]
    pub fn handle_kinds(&self) -> (usize, usize) {
        self.handles.values().fold((0, 0), |(files, dirs), handle| {
            if handle.is_dir {
                (files, dirs + handle.active_refs)
            } else {
                (files + handle.active_refs, dirs)
            }
        })
    }

    /// File handles only — the number that makes `restore` wait (§3.2).
    #[must_use]
    pub fn file_handles(&self) -> usize {
        self.handle_kinds().0
    }

    /// Directory handles only — reported, never blocking (§3.2, D8 = B).
    #[must_use]
    pub fn dir_handles(&self) -> usize {
        self.handle_kinds().1
    }

    /// Whether no handle is open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// Every open handle of `file_id`, in O(1).
    #[must_use]
    pub fn handles_of(&self, file_id: u64) -> Vec<HandleId> {
        self.by_file.get(&file_id).copied().into_iter().collect()
    }

    /// O(1) check whether `file_id` currently has any open handle.
    #[must_use]
    pub fn has_open_handles(&self, file_id: u64) -> bool {
        self.by_file.contains_key(&file_id)
    }

    /// Whether `file_id` is delete-pending (a new open must be refused).
    #[must_use]
    pub fn is_pending(&self, file_id: u64) -> bool {
        self.pending.contains(&file_id)
    }

    /// Closes a handle and reports whether the adapter must now remove the entry.
    ///
    /// Removing the last handle of a **non**-pending entry returns [`CloseEffect::Nothing`]: closing is not deleting.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for an unknown handle (a double close is a caller bug, not an idempotent no-op: the second
    /// close would otherwise be able to "close" a handle that a later open reused, if ids were ever reused).
    pub fn close(&mut self, handle_id: HandleId) -> Result<CloseEffect, OpsError> {
        // **One close releases one open**, not the entry: the entry goes when its last open does.
        use std::collections::hash_map::Entry;
        let Entry::Occupied(mut slot) = self.handles.entry(handle_id) else {
            return Err(OpsError::NotFound);
        };
        let handle = slot.get_mut();
        if handle.refs > 1 {
            handle.refs -= 1;
            handle.active_refs = handle.active_refs.min(handle.refs);
            return Ok(CloseEffect::Nothing);
        }
        let handle = slot.remove();
        let remaining = match self.by_file.entry(handle.file_id) {
            Entry::Occupied(slot) if *slot.get() != handle_id => 1,
            Entry::Occupied(slot) => {
                slot.remove();
                0
            }
            Entry::Vacant(_) => 0,
        };
        let should_remove = close_removes(remaining, self.pending.contains(&handle.file_id));
        if should_remove {
            // Leave `pending` and `bindings` set until the adapter finishes `remove_at` and calls `removed()`.
            return Ok(CloseEffect::Remove(handle.file_id));
        }
        if remaining == 0 {
            self.bindings.remove(&handle.file_id);
        }
        Ok(CloseEffect::Nothing)
    }

    /// Clears the pending flag and binding once the adapter has actually removed the entry.
    ///
    /// Separate from [`Self::close`] on purpose: "the last handle closed" and "the entry was removed" are two events,
    /// and a failure between them must not leave the adapter believing the entry is gone.
    pub fn removed(&mut self, file_id: u64) {
        self.pending.remove(&file_id);
        self.bindings.remove(&file_id);
    }
}
