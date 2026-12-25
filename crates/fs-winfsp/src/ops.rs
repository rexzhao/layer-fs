//! The core-side surface the adapter needs, and nothing more (P3-3a card §2).
//!
//! **One method = one core call.** Anything that is a frontend *policy* — delete-pending bookkeeping, share-bit
//! adjudication, `DELETE_ON_CLOSE`, handle reference counts — lives in the adapter, not here, because the core has no
//! notion of a handle. The two places where that line is thin are documented at the method that straddles it:
//! [`WorkspaceOps::remove_at`] (called only when the last handle closes) and [`WorkspaceOps::flush`].
//!
//! # Why the trait, and not `fs-api` directly
//!
//! The contract tests in P3-3a run against a mock; P3-3b runs **the same tests** against the real backend. If the
//! adapter called `fs-api` directly, the mock would have to fake `fs-api`'s shape instead of the semantics the adapter
//! actually needs, and every test would then be a test of the fake.

use fs_semantics::disposition::{Action, Disposition};

/// A path crossing the ops boundary: **the key to match by** and **the bytes to hand back** (443/470/473).
///
/// The two are not interchangeable and neither can be derived from the other at the far side of the boundary:
///
/// - `key` is folded with the one implementation ([`fs_semantics::name::fold_bytes`]), and it is what a lookup must match on, or `README` and
///   `readme` would be two entries;
/// - `display` is exactly what the caller wrote, and it is what must be **stored** and handed back, or an entry created as `ReadMe.txt` would come
///   back as `readme.txt` (measured once already: folding inside a split made the display name folded too).
///
/// Carrying them as one value is the whole point. A backend that received only the raw bytes would have to fold for itself — a second definition of
/// the matching key — and a backend that received only the folded key could not preserve spelling. `Path` is how the boundary says "both, decided
/// once, upstream".
///
/// The separator is not folded specially: `/` has no case, so folding the whole path is the same as folding each component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path<'a> {
    key: std::borrow::Cow<'a, [u8]>,
    display: &'a [u8],
}

#[test]
fn borrowed_keys_match_ascii_folding_without_changing_display() {
    for raw in [b"/".as_slice(), b"", b"/DIR/NAME", b"/Dir/Name", b"/\xc3\xa9/A"] {
        let path = Path::new(raw);
        assert_eq!(path.key(), fs_semantics::name::fold_bytes(raw));
        assert_eq!(path.display(), raw);
    }
    assert!(matches!(Path::new(b"/").key, std::borrow::Cow::Borrowed(_)));
}

impl<'a> Path<'a> {
    /// Builds both fields from the bytes a frontend handed us.
    #[must_use]
    pub fn new(raw: &'a [u8]) -> Self {
        let _timer = crate::profile::PATH_FOLD.start();
        Self {
            // Root and already folded paths need no second copy.
            key: if raw.iter().any(u8::is_ascii_lowercase) {
                std::borrow::Cow::Owned(fs_semantics::name::fold_bytes(raw))
            } else {
                std::borrow::Cow::Borrowed(raw)
            },
            display: raw,
        }
    }

    /// The folded key: what a lookup matches on.
    #[must_use]
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// The bytes the caller wrote: what gets stored and handed back.
    #[must_use]
    pub fn display(&self) -> &[u8] {
        self.display
    }

    /// The display bytes the last component contributes, i.e. the name a `bind` records.
    ///
    /// `None` when the path ends in the separator or has no components at all (the root) — a caller that needs a name has asked the wrong
    /// question of the wrong path, and answering `b""` would turn that into an empty name in the store.
    #[must_use]
    pub fn display_name(&self) -> Option<&'a [u8]> {
        let start = self
            .display
            .iter()
            .rposition(|byte| *byte == b'/')
            .map_or(0, |at| at + 1);
        let name = &self.display[start..];
        if name.is_empty() || name == b"\\" {
            None
        } else {
            Some(name)
        }
    }
}

/// The kind of a namespace entry, as the adapter needs to report it.
///
/// # Why this is not the core's `Kind`
///
/// The core's `fs_namespace::Kind` would drag `rusqlite` (bundled SQLite, hence a C toolchain and a platform) into a
/// crate that must build and test anywhere — the same reason the disposition table lives in `fs-semantics` rather than
/// in `fs-namespace`. The alternative would be to move `Kind` into `fs-semantics`; it is not moved **yet** because this
/// crate is the only second consumer, `fs-semantics` is zero-dependency by an asserted boundary, and a two-variant
/// vocabulary is not worth a boundary change before P3-3b proves the real adapter needs it.
///
/// The consequence is a **single** conversion point: the P3-3b adapter maps `fs_namespace::Kind` to this one, and a
/// `Kind` variant added on either side fails that conversion to compile (both matches are exhaustive, no `_` arm).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A file: has bytes, has a size.
    File,
    /// A directory: has entries, has no bytes.
    Directory,
}

/// Timestamps in nanoseconds since the Unix epoch, all four of them.
///
/// The adapter must not map these to `FILETIME` itself in this crate: the 1601 offset and its `i128` intermediate live
/// in `fs_windows::time`, so there is exactly one place that can get the epoch wrong.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Times {
    /// Creation time.
    pub created: i64,
    /// Last access time.
    pub accessed: i64,
    /// Last write time.
    pub written: i64,
    /// Metadata change time (NT's `ChangeTime`).
    pub changed: i64,
}

/// File attributes, in the `FILE_ATTRIBUTE_*` sense.
///
/// A newtype rather than a bare `u32`: it keeps attribute bits from being passed where a length or a mask is expected,
/// which is the kind of mistake that compiles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attributes(pub u32);

/// Optional fields of a single SetBasicInfo request. Missing fields are unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BasicInfoUpdate {
    /// Writable bits only, excluding derived DIRECTORY/NORMAL.
    pub attributes: Option<Attributes>,
    /// Creation timestamp in Unix nanoseconds.
    pub created: Option<i64>,
    /// Access timestamp in Unix nanoseconds.
    pub accessed: Option<i64>,
    /// Write timestamp in Unix nanoseconds.
    pub written: Option<i64>,
    /// Change timestamp in Unix nanoseconds.
    pub changed: Option<i64>,
}

/// Everything `get_info` reports about one inode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeInfo {
    /// The identity — stable across rename, never reused.
    pub file_id: u64,
    /// File or directory.
    pub kind: Kind,
    /// Current byte length (0 for directories).
    pub size: u64,
    /// The four timestamps.
    pub times: Times,
    /// Attribute bits.
    pub attributes: Attributes,
}

/// What `create_or_open` produced.
///
/// `size`/`times`/`attributes` are read **at return time**, not cached from the open: the card's §2 note is explicit
/// that a cached copy makes the "a new handle sees size 0 after `SUPERSEDE`" assertion falsely green.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenOutcome {
    /// The entry the name now refers to.
    pub file_id: u64,
    /// File or directory.
    pub kind: Kind,
    /// What the call had to do (core's `Action`, re-exported so the adapter does not keep a second copy).
    pub action: fs_semantics::disposition::Action,
    /// Size at return time.
    pub size: u64,
    /// Timestamps at return time.
    pub times: Times,
    /// Attribute bits at return time.
    pub attributes: Attributes,
    /// Where the name lives: `(parent id, raw name bytes)`.
    pub binding: (u64, Vec<u8>),
    /// The entry that lost the name.
    ///
    /// **Always `None`** for `SUPERSEDE` since ruling (a): the disposition truncates the entry in place, so nothing loses a
    /// name. The field stays for the dispositions that might later replace an entry, and `RenameOutcome::replaced` is a
    /// different field with different semantics (the inode that lost a *destination* name during a rename).
    pub replaced: Option<u64>,
}

/// What `rename` produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameOutcome {
    /// The entry that moved.
    ///
    /// Added in P3-4: the adapter has to update its `(parent, name)` binding after a rename, and deriving the id from a
    /// path is exactly the kind of guessing this crate avoids. The core already knows it.
    pub file_id: u64,
    /// Where the moved entry now lives: `(parent id, raw destination name bytes)`.
    pub binding: (u64, Vec<u8>),
    /// The entry that lost the destination name, already retired by the core.
    pub replaced: Option<u64>,
}

/// Knobs for [`WorkspaceOps::copy_in_place`], mirroring `cp`'s command-line switches.
///
/// A struct rather than three `bool` parameters: at a call site like
/// `copy_in_place(src, dst, false, true, false)` nobody can tell which flag is which.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyPolicy {
    /// Place the source **inside** the destination directory (`cp src dir/`).
    pub into: bool,
    /// Continue past failing entries and report them in [`CopyOutcome::errors`].
    pub keep_going: bool,
    /// Allow a destination inside the source (an intentionally partial self-copy).
    pub allow_self: bool,
}

/// What [`WorkspaceOps::copy_in_place`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopyOutcome {
    /// Files created.
    pub files: u64,
    /// Directories created, including missing destination parents.
    pub dirs: u64,
    /// Files whose payload was shared rather than rewritten (manifest sharing, block clone, …).
    pub shared_files: u64,
    /// Logical bytes reachable at the destination after the copy.
    pub bytes: u64,
    /// Physical bytes the backend had to write; `0` for a fully shared copy.
    pub written_bytes: u64,
    /// Per-entry failures gathered under [`CopyPolicy::keep_going`].
    pub errors: Vec<String>,
}

/// One directory entry, as `read_dir` returns it.
///
/// No `.`/`..`: the adapter synthesises those, and a backend that also returned them would make the adapter show them
/// twice. The name is raw bytes on purpose — case is preserved and compared byte-wise (ADR-009 §4.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Raw name bytes, without any path prefix.
    pub name: Vec<u8>,
    /// File or directory, so the adapter can fill `FileAttributes` without a second call.
    pub kind: Kind,
    /// The entry's identity — the same number `get_info` answers with.
    ///
    /// Added in P3-4 batch (i): a directory listing needs each entry's **metadata**, and the backend answers metadata *by id*. Without
    /// it a listing could only be built by looking the name up again, i.e. by a second, subtly different translation (367).
    pub file_id: u64,
}

/// A typed operation failure.
///
/// Deliberately **not** `NTSTATUS`: mapping is the adapter's job (one place, `fs_windows::error`), and a mock that
/// could already produce `NTSTATUS` would let a wrong mapping test pass by construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpsError {
    /// The entry or a parent does not exist (or the `remove_at` guard did not match).
    NotFound,
    /// A name is already taken and the call did not ask to replace.
    NameCollision,
    /// Types disagree (file over directory or the reverse).
    TypeMismatch,
    /// A directory that still has entries blocks the operation.
    NotEmpty,
    /// A path component that must be a directory is a file.
    NotADirectory,
    /// A directory operation was applied to a file.
    IsADirectory,
    /// The namespace is read-only.
    ReadOnly,
    /// An existing handle's share bits forbid the requested access (or the reverse).
    SharingViolation,
    /// The entry is delete-pending: a new open is refused while it is.
    DeletePending,
    /// The handle lacks the access the operation needs.
    AccessDenied,
    /// The request is outside the file.
    OutOfRange,
    /// A malformed path (empty component, embedded separator, reserved name).
    InvalidParameter,
    /// The backend refused because a **stored record** is not something it can interpret (a guard mismatch on the
    /// underlying row, a corrupt entry).
    ///
    /// Distinct from [`Self::NotFound`] on purpose, and the distinction is the whole point of this variant: the core
    /// reports `NamespaceError::InvalidRecord` where this used to fold into `NotFound`, and those two map to **different**
    /// NTSTATUS values (`Internal` vs `OBJECT_NAME_NOT_FOUND`). Folding "the name now belongs to another entry" into
    /// "the name is gone" tells the caller the wrong thing about its own handle.
    InvalidRecord(String),
    /// Anything the core reported that has no dedicated variant here.
    Other(String),
}

/// The result type of every operation.
pub type OpsResult<T> = Result<T, OpsError>;

/// Where an entry **lives** and **what it is**: its identity and the binding its name carries.
///
/// The two halves travel together because a caller that needs one almost always needs the other, and resolving them separately is how they drift
/// apart. `remove_at` guards with `(parent, name, expected id)`; a handle that knows only the binding cannot say *which* entry it is about to
/// remove, and a handle that knows only the id cannot name it.
///
/// Keeping them in one value also gives the adapter a **free consistency check**: the id the door answered and the id the binding resolves to are
/// the same question asked twice, and answering them together makes a disagreement observable instead of silent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirOutcome {
    /// The entry's identity.
    pub id: u64,
    /// Where its name is bound: the parent's id and the raw name bytes.
    pub binding: (u64, Vec<u8>),
}

/// Pre-encoded, UTF-16-sorted directory listing snapshot (including `.` and `..` for non-root dirs).
/// Uses `Arc<[u16]>` per filename so cached listings share encoded names with zero per-entry heap cloning (Q6).
pub type DirListingUtf16 = std::sync::Arc<Vec<(std::sync::Arc<[u16]>, NodeInfo)>>;

/// Target node kind requested by an `open_entry` call (derived from WinFsp `FILE_DIRECTORY_FILE` /
/// `FILE_NON_DIRECTORY_FILE` create options).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenTarget {
    /// Caller did not constrain whether the target is a file or directory.
    Any,
    /// Caller passed `FILE_NON_DIRECTORY_FILE`: target must be a regular file.
    FileOnly,
    /// Caller passed `FILE_DIRECTORY_FILE`: target must be a directory.
    DirOnly,
}

/// Everything the adapter needs from the core.
///
/// Implementors: `mock::MockBackend` (this card) and the real `fs-api` adapter (P3-3b). The contract tests are generic
/// over this trait, so a behaviour that only one backend has is a bug in that backend, not a footnote.
pub trait WorkspaceOps {
    /// Supports Windows reparse points.
    fn supports_reparse(&self) -> bool {
        false
    }
    /// Reads a raw REPARSE_DATA_BUFFER without following the link.
    fn get_reparse(&self, _id: u64) -> OpsResult<Option<Vec<u8>>> {
        Ok(None)
    }
    /// Sets or removes the buffer (delete supplies the tag header).
    fn change_reparse(&self, _id: u64, _data: &[u8], _delete: bool) -> OpsResult<()> {
        Err(OpsError::AccessDenied)
    }

    /// Reject protected entries before Windows reports a successful delete.
    fn check_delete(&self, _id: u64) -> OpsResult<()> {
        Ok(())
    }

    /// Advertise write protection to the kernel before it can accept cached writes.
    fn read_only_volume(&self) -> bool {
        false
    }

    /// Opens or creates `path` according to `disposition`, returning the resulting entry **and its current metadata**.
    ///
    /// # Errors
    ///
    /// [`OpsError::NameCollision`] for `Create` on an existing name, [`OpsError::TypeMismatch`] where the disposition
    /// and the existing kind disagree.
    fn create_or_open(&self, path: &Path<'_>, disposition: Disposition) -> OpsResult<OpenOutcome>;

    /// Creates a directory (and only a directory — `create_or_open` has no kind argument in this trait, because the
    /// adapter only ever needs "make a directory" or "make/open a file").
    ///
    /// # Errors
    ///
    /// [`OpsError::NameCollision`] when the name is taken, [`OpsError::NotFound`] for a missing parent.
    fn mkdir(&self, path: &Path<'_>) -> OpsResult<u64>;

    /// Opens an **existing** directory by path, answering its id.
    ///
    /// Separate from `create_or_open` on purpose: that method is the *file* door (it carries a disposition and refuses a directory), and the
    /// kind × disposition matrix belongs in the dispatcher rather than folded into one signature. Windows opens a directory **twice** — once to
    /// create it (`mkdir`) and again with `FILE_OPEN + FILE_DIRECTORY_FILE` — and without this method the second open has nowhere to go, which is
    /// how `mkdir` could report success while the directory stayed unusable for every later call.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for a missing name; the kind rule (a file is not a directory) is the backend's to enforce, and both backends must
    /// answer the same way (asserted by the shared contract).
    ///
    /// The default **refuses** rather than fabricating an answer: a fixture that never opens a directory by path says "I cannot", which is
    /// falsifiable the moment a caller tries it, and both real backends override this.
    fn open_dir(&self, _path: &Path<'_>) -> OpsResult<u64> {
        Err(OpsError::NotFound)
    }

    /// Where the directory at `path` **lives**: `(parent id, name bytes)`.
    ///
    /// The directory doors answer an id, and a handle needs more than that: `remove_at` guards with `(parent, name, expected id)`, so a
    /// directory handle without a binding cannot take part in the two-phase deletion — its `set_delete` and `close` have no name to remove,
    /// and the failure is invisible (measured: `rmdir` on a **non-empty** directory succeeded, because the deletion went around the rule that
    /// refuses it).
    ///
    /// The information is not new work for a backend: resolving the path already **walked the parent segment**. The default answers `None`,
    /// which means "this backend cannot tell", and a directory then behaves as it did before — an explicit gap rather than a guessed name.
    fn dir_binding(&self, _path: &Path<'_>) -> Option<DirOutcome> {
        None
    }

    /// Reads up to `len` bytes at `offset`; a short read at EOF is zero-padded by the caller's contract, not here.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for a retired inode, [`OpsError::IsADirectory`] for a directory.
    fn read(&self, file_id: u64, offset: u64, len: usize) -> OpsResult<Vec<u8>>;

    /// Writes all of `bytes` at `offset`, extending the file if needed.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`], [`OpsError::IsADirectory`], [`OpsError::ReadOnly`].
    fn write(&self, file_id: u64, offset: u64, bytes: &[u8]) -> OpsResult<usize>;

    /// Sets the length, truncating or zero-extending.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`], [`OpsError::IsADirectory`].
    fn set_size(&self, file_id: u64, len: u64) -> OpsResult<()>;

    /// Lists the entries of a directory **by FileId**, so a directory handle stays valid across a rename.
    ///
    /// Returned order is the backend's; the adapter sorts by its own folded key (§3.6's snapshot, not this call).
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for a retired inode, [`OpsError::NotADirectory`] for a file.
    fn read_dir(&self, dir_id: u64) -> OpsResult<Vec<DirEntry>>;

    /// Current metadata for one inode. Never cached by the adapter: `GetFileInformation` reports the current state.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] for a retired inode.
    fn get_info(&self, file_id: u64) -> OpsResult<NodeInfo>;

    /// Sets the writable timestamps (`accessed`, `written`, `changed`, `created`), leaving `None` fields alone.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`].
    fn set_times(
        &self,
        file_id: u64,
        accessed: Option<i64>,
        written: Option<i64>,
        changed: Option<i64>,
        created: Option<i64>,
    ) -> OpsResult<()>;

    /// Replaces the **stored** attribute bits.
    ///
    /// Accepts only the four writable bits (`READONLY`, `HIDDEN`, `SYSTEM`, `ARCHIVE`). `DIRECTORY` and `NORMAL` are
    /// **derived** — they are reported by `get_info`/`Stat`, never stored — so passing either is a refusal, not a
    /// no-op: a caller that "set DIRECTORY" on a file would otherwise believe it had changed the kind of an entry.
    /// (`SetFileAttributes` rejects `FILE_ATTRIBUTE_DIRECTORY` for the same reason: directories are made with
    /// `CreateDirectory`.)
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`], or [`OpsError::InvalidParameter`] for a derived/unknown bit.
    fn set_attributes(&self, file_id: u64, attributes: Attributes) -> OpsResult<()>;

    /// Moves `from` to `to`, replacing the destination when `replace` is true.
    ///
    /// # Errors
    ///
    /// [`OpsError::NameCollision`] when `replace` is false and the name is taken, [`OpsError::NotEmpty`] for a
    /// non-empty destination directory, [`OpsError::TypeMismatch`] for a cross-type move.
    fn rename(&self, from: &Path<'_>, to: &Path<'_>, replace: bool) -> OpsResult<RenameOutcome>;

    /// Removes one entry, guarded by the identity the caller believes is there.
    ///
    /// The adapter calls this **once**, when the last handle closes — that ordering is the adapter's job, which is why
    /// this signature takes a name pair and an identity rather than a `delete_pending` flag. A guard mismatch is
    /// [`OpsError::NotFound`]: the name no longer refers to the entry the caller meant, and **retiring whatever is
    /// there now would delete the wrong object** (the §3.9 path-reuse case).
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] when the name is gone, belongs to another inode, or the inode is already retired.
    fn remove_at(&self, parent: u64, name: &[u8], expected_id: u64) -> OpsResult<()>;

    /// POSIX unlink while the kernel still owns an open file object.
    fn unlink_open(&self, parent: u64, name: &[u8], id: u64) -> OpsResult<()> {
        self.remove_at(parent, name, id)
    }

    /// Release storage retained by unlink_open after the last Close.
    fn finish_unlink(&self, _id: u64) -> OpsResult<()> {
        Ok(())
    }

    /// Whether distinct path bindings can name the same file.
    fn managed_links(&self) -> bool {
        false
    }

    /// Flushes the workspace's pending state to its durable form.
    ///
    /// # Errors
    ///
    /// [`OpsError::Other`] when the backend reports a failure that has no dedicated variant.
    fn flush(&self) -> OpsResult<()>;

    /// Flushes one file's pending data and metadata to durable storage.
    /// Defaults to volume-wide [`Self::flush`].
    ///
    /// # Errors
    ///
    /// [`OpsError::Other`] when the backend reports a failure.
    fn flush_file(&self, _file_id: u64) -> OpsResult<()> {
        self.flush()
    }

    /// Reads up to `dst.len()` bytes at `offset` directly into `dst`, returning the number of bytes written.
    /// Defaults to [`Self::read`] + copy; backends can override for zero-copy reads into WinFsp buffers.
    ///
    /// # Errors
    ///
    /// Same as [`Self::read`].
    fn read_into(&self, file_id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        let bytes = self.read(file_id, offset, dst.len())?;
        let n = bytes.len().min(dst.len());
        dst[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    /// Lists a directory's children together with their `NodeInfo` in one pass, avoiding N+1 `get_info` calls.
    /// Defaults to [`Self::read_dir`] + [`Self::get_info`].
    ///
    /// # Errors
    ///
    /// Same as [`Self::read_dir`].
    fn read_dir_with_info(&self, dir_id: u64) -> OpsResult<Vec<(Vec<u8>, NodeInfo)>> {
        let items = self.read_dir(dir_id)?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            if let Ok(info) = self.get_info(item.file_id) {
                out.push((item.name, info));
            }
        }
        Ok(out)
    }

    /// Returns `true` if `dir_id` has no child entries. Defaults to [`Self::read_dir`]; backends can
    /// override with an O(1) `EXISTS (... LIMIT 1)` query.
    ///
    /// # Errors
    ///
    /// Same as [`Self::read_dir`].
    fn is_dir_empty(&self, dir_id: u64) -> OpsResult<bool> {
        Ok(self.read_dir(dir_id)?.is_empty())
    }

    /// Returns `true` when `file_id` has buffered metadata not yet committed to persistent storage.
    /// Used by background deduplication to skip files with in-memory dirty metadata.
    fn is_file_dirty(&self, _file_id: u64) -> bool {
        false
    }

    /// Called on WinFsp `Cleanup` (non-delete) so backends with buffered write metadata can
    /// persist per-file size/mtime promptly when user handles close.
    ///
    /// # Errors
    ///
    /// [`OpsError::Other`] when the backend reports a failure.
    fn on_cleanup(&self, _file_id: u64) -> OpsResult<()> {
        Ok(())
    }

    /// Atomically appends `bytes` to the current end of `file_id`, returning `(write_offset, written_len)`.
    /// Defaults to `get_info` + `write`; backends with per-inode locks override this so concurrent
    /// `WriteToEndOfFile` appends never overwrite each other.
    ///
    /// # Errors
    ///
    /// Same as [`Self::write`].
    fn write_append(&self, file_id: u64, bytes: &[u8]) -> OpsResult<(u64, usize)> {
        let at = self.get_info(file_id)?.size;
        let written = self.write(file_id, at, bytes)?;
        Ok((at, written))
    }

    /// Reads without EOF padding. A nonempty request at or past EOF returns zero.
    /// The default clamps first because legacy `read_into` may pad to the requested size.
    ///
    /// # Errors
    /// Propagates metadata and read errors.
    fn read_file(&self, file_id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        let remaining = self.get_info(file_id)?.size.saturating_sub(offset);
        let len = remaining.min(dst.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        self.read_into(file_id, offset, &mut dst[..len]).map(|n| n.min(len))
    }

    /// Writes at an offset (None = atomic append) and returns the actual offset, count and metadata.
    ///
    /// # Errors
    /// Propagates write and metadata errors.
    fn write_with_info(
        &self,
        file_id: u64,
        offset: Option<u64>,
        bytes: &[u8],
    ) -> OpsResult<(u64, usize, NodeInfo)> {
        let (at, written) = match offset {
            Some(at) => (at, self.write(file_id, at, bytes)?),
            None => self.write_append(file_id, bytes)?,
        };
        Ok((at, written, self.get_info(file_id)?))
    }

    /// Applies attributes before explicit timestamps so a requested change time wins.
    ///
    /// # Errors
    /// Propagates attribute, timestamp and metadata errors.
    fn set_basic_info(&self, file_id: u64, update: BasicInfoUpdate) -> OpsResult<NodeInfo> {
        if let Some(attrs) = update.attributes {
            self.set_attributes(file_id, attrs)?;
        }
        let BasicInfoUpdate { accessed, written, changed, created, .. } = update;
        if accessed.is_some() || written.is_some() || changed.is_some() || created.is_some() {
            self.set_times(file_id, accessed, written, changed, created)?;
        }
        self.get_info(file_id)
    }

    /// Runs a non-blocking background metadata WAL checkpoint when supported.
    ///
    /// # Errors
    ///
    /// [`OpsError::Other`] when the backend reports a failure.
    fn checkpoint_wal(&self) -> OpsResult<()> {
        Ok(())
    }

    /// Copies `src` to `dst` **inside this volume**, using whatever internal shortcut the backend
    /// has — manifest sharing, block cloning, a reflink — instead of reading and rewriting the
    /// bytes. `cp` through the mount cannot do that on its own: Windows only offloads a local copy
    /// for ReFS block cloning or NTFS ODX, so a user-mode file system is otherwise condemned to
    /// `read` + `write` for every byte.
    ///
    /// The default refuses, which is the truthful answer for a backend that treats payload as
    /// opaque bytes: there is nothing cheaper than `read` + `write` for it, and pretending
    /// otherwise would hand the caller a silent, slower fallback.
    ///
    /// This is **not** a WinFsp callback — the kernel never calls it. It exists for the mount's
    /// control channel, so a store-side command can reach the one backend instance that owns the
    /// caches and the inode id window, instead of a second process fighting over the same metadata.
    ///
    /// The destination must not already exist: a copy never replaces an entry, so no live handle
    /// can lose the inode it is reading and the backend never has to retire a name out from under
    /// the mount.
    ///
    /// # Errors
    ///
    /// [`OpsError::Other`] when the backend has no shortcut (the default).
    fn copy_in_place(
        &self,
        _src: &Path<'_>,
        _dst: &Path<'_>,
        _policy: CopyPolicy,
    ) -> OpsResult<CopyOutcome> {
        Err(OpsError::Other(
            "copy_in_place is not supported by this backend".into(),
        ))
    }

    /// Single-pass open/create handling both files and directories in one path traversal, returning
    /// the entry's full metadata and `(parent_id, stored_name)` binding (with empty name for root).
    ///
    /// Real backends override this to avoid redundant `open_dir` + `dir_binding` + `get_info` calls.
    ///
    /// # Errors
    ///
    /// Same error mapping as [`create_or_open`], [`mkdir`], and [`open_dir`].
    fn open_entry(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<OpenOutcome> {
        let dir_outcome = |id: u64, action: Action| -> OpsResult<OpenOutcome> {
            let info = self.get_info(id)?;
            let binding = self
                .dir_binding(path)
                .map_or((0, Vec::new()), |d| d.binding);
            Ok(OpenOutcome {
                file_id: info.file_id,
                kind: info.kind,
                action,
                size: info.size,
                times: info.times,
                attributes: info.attributes,
                binding,
                replaced: None,
            })
        };
        match target {
            OpenTarget::DirOnly => match disposition {
                Disposition::Create => {
                    let id = self.mkdir(path)?;
                    dir_outcome(id, Action::CreateNew)
                }
                Disposition::Open => {
                    let id = self.open_dir(path)?;
                    dir_outcome(id, Action::Open)
                }
                Disposition::OpenIf => match self.open_dir(path) {
                    Ok(id) => dir_outcome(id, Action::Open),
                    Err(OpsError::NotFound) => {
                        let id = self.mkdir(path)?;
                        dir_outcome(id, Action::CreateNew)
                    }
                    Err(err) => Err(err),
                },
                other => {
                    let out = self.create_or_open(path, other)?;
                    if out.kind != Kind::Directory {
                        return Err(OpsError::NotADirectory);
                    }
                    Ok(out)
                }
            },
            OpenTarget::FileOnly => {
                if disposition != Disposition::Open && self.open_dir(path).is_ok() {
                    return Err(OpsError::IsADirectory);
                }
                match self.create_or_open(path, disposition) {
                    Ok(out) if out.kind == Kind::Directory => Err(OpsError::IsADirectory),
                    Ok(out) => Ok(out),
                    Err(OpsError::NotADirectory) => Err(OpsError::IsADirectory),
                    Err(err) => Err(err),
                }
            }
            OpenTarget::Any => match self.create_or_open(path, disposition) {
                Ok(out) => Ok(out),
                Err(OpsError::NotADirectory)
                    if matches!(disposition, Disposition::Open | Disposition::OpenIf) =>
                {
                    let id = self.open_dir(path)?;
                    dir_outcome(id, Action::Open)
                }
                Err(OpsError::NotADirectory)
                    if matches!(
                        disposition,
                        Disposition::Overwrite | Disposition::OverwriteIf | Disposition::Supersede
                    ) =>
                {
                    Err(OpsError::IsADirectory)
                }
                Err(OpsError::AccessDenied)
                    if disposition == Disposition::Supersede && self.open_dir(path).is_ok() =>
                {
                    Err(OpsError::IsADirectory)
                }
                Err(err) => Err(err),
            },
        }
    }

    /// Single-entry directory lookup by `(parent_dir_id, child_name)` for WinFsp `GetDirInfoByName`
    /// (`PassQueryDirectoryFileName`), returning `(exact_stored_name, NodeInfo)` in O(1) without
    /// enumerating the entire parent directory.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] when no child matches `name` (case-insensitively).
    fn lookup_child_info(&self, parent_id: u64, name: &[u8]) -> OpsResult<(Vec<u8>, NodeInfo)> {
        let folded = fs_semantics::name::fold_bytes(name);
        for (stored, info) in self.read_dir_with_info(parent_id)? {
            if fs_semantics::name::fold_bytes(&stored) == folded {
                return Ok((stored, info));
            }
        }
        Err(OpsError::NotFound)
    }

    /// Returns a pre-encoded, UTF-16-sorted directory listing (including `.` and `..` for non-root
    /// directories). Backends may cache the `Arc` across repeated `ReadDirectory` opens (N7).
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] or [`OpsError::NotADirectory`].
    fn read_dir_utf16_cached(&self, dir_id: u64) -> OpsResult<DirListingUtf16> {
        let items = self.read_dir_with_info(dir_id)?;
        let mut children: Vec<(std::sync::Arc<[u16]>, NodeInfo)> = items
            .into_iter()
            .map(|(name, info)| {
                let wide: Vec<u16> = String::from_utf8_lossy(&name).encode_utf16().collect();
                (std::sync::Arc::<[u16]>::from(wide), info)
            })
            .collect();
        children.sort_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
        if dir_id != crate::ROOT {
            if let Ok(self_info) = self.get_info(dir_id) {
                let mut entries = Vec::with_capacity(children.len() + 2);
                entries.push((std::sync::Arc::from([u16::from(b'.')].as_slice()), self_info.clone()));
                entries.push((
                    std::sync::Arc::from([u16::from(b'.'), u16::from(b'.')].as_slice()),
                    self_info,
                ));
                entries.extend(children);
                return Ok(std::sync::Arc::new(entries));
            }
        }
        Ok(std::sync::Arc::new(children))
    }

    /// Single-pass metadata lookup by path for either a file or a directory (used by
    /// `GetSecurityByName`), avoiding the 2-3x `create_or_open -> open_dir -> get_info` fallback.
    ///
    /// # Errors
    ///
    /// [`OpsError::NotFound`] when the path does not exist.
    fn lookup_info(&self, path: &Path<'_>) -> OpsResult<NodeInfo> {
        match self.create_or_open(path, Disposition::Open) {
            Ok(outcome) => Ok(NodeInfo {
                file_id: outcome.file_id,
                kind: outcome.kind,
                size: outcome.size,
                times: outcome.times,
                attributes: outcome.attributes,
            }),
            Err(OpsError::NotADirectory) => {
                let id = self.open_dir(path)?;
                self.get_info(id)
            }
            Err(err) => Err(err),
        }
    }

    /// Same as [`open_entry`], also returning the canonical stored path (leading `\`,
    /// backslash-separated, preserving each component's exact original case) for WinFsp's
    /// `FSP_FSCTL_OPEN_FILE_INFO::NormalizedName`.
    ///
    /// Default implementation delegates to [`open_entry`] and builds a backslash path preserving
    /// the requested parent components and replacing the leaf with `outcome.binding.1` when
    /// non-empty. Backends with a full dentry cache override this to normalize every path segment
    /// in one walk.
    ///
    /// # Errors
    ///
    /// Same error mapping as [`open_entry`].
    fn open_entry_normalized(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<(OpenOutcome, Option<String>)> {
        let outcome = self.open_entry(path, disposition, target)?;
        let norm = default_normalized_windows_path(path, &outcome.binding.1);
        Ok((outcome, Some(norm)))
    }

    /// Optional zero-allocation fast path for the first page (`marker == NULL`) of `ReadDirectory`:
    /// streams a warm cached directory directly into `out` (appending WinFsp's 2-byte EOF sentinel
    /// when all entries fit) without allocating an intermediate `DirListingUtf16`.
    ///
    /// Returns:
    /// - `Ok(Some(true))` if the full directory (plus EOF sentinel when non-empty) was written,
    /// - `Ok(Some(false))` if page 1 filled `out` cleanly and more entries remain for page 2,
    /// - `Ok(None)` if the backend has no warm fast-path listing (caller falls back to
    ///   [`Self::read_dir_utf16_cached`]; `out` must be left reset to 0 bytes written).
    fn try_fill_dir_first_page(
        &self,
        _dir_id: u64,
        _out: &mut crate::dir_buffer::DirBuffer<'_>,
    ) -> OpsResult<Option<bool>> {
        Ok(None)
    }
}

/// Builds a canonical Windows backslash path (`\` for root, `\a\b\leaf` otherwise) from the
/// requested [`Path`] and the backend's stored leaf name bytes.
#[must_use]
pub fn default_normalized_windows_path(path: &Path<'_>, leaf_stored: &[u8]) -> String {
    let raw = String::from_utf8_lossy(path.display());
    let parts: Vec<&str> = raw
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return "\\".to_owned();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    for (idx, part) in parts.iter().enumerate() {
        out.push('\\');
        if idx + 1 == parts.len() && !leaf_stored.is_empty() {
            out.push_str(&String::from_utf8_lossy(leaf_stored));
        } else {
            out.push_str(part);
        }
    }
    out
}

/// A boxed backend is a backend: the mount entry point does not know which concrete type it was given, and saying so once here
/// is what lets the registry hold `dyn WorkspaceOps` without the adapter layer ever naming a backend.
///
/// The forwarding is deliberate and mechanical — eleven `(**self)` calls, no logic. `Deref` would have been shorter but would
/// also make a boxed backend *auto-deref* into other traits; an explicit impl keeps "this is a backend" a statement rather than
/// a side effect.
/// A boxed backend is a backend: the mount entry point does not know which concrete type it was given, and saying so once here
/// is what lets the registry hold `dyn WorkspaceOps` without the adapter layer ever naming a backend.
///
/// The forwarding is deliberate and mechanical — twelve `(**self)` calls, no logic. `Deref` would have been shorter but would
/// also make a boxed backend *auto-deref* into other traits; an explicit impl keeps "this is a backend" a statement rather than
/// a side effect.
impl WorkspaceOps for Box<dyn WorkspaceOps + Send + Sync> {
    fn read_only_volume(&self) -> bool {
        (**self).read_only_volume()
    }
    fn supports_reparse(&self) -> bool {
        (**self).supports_reparse()
    }
    fn get_reparse(&self, id: u64) -> OpsResult<Option<Vec<u8>>> {
        (**self).get_reparse(id)
    }
    fn change_reparse(&self, id: u64, data: &[u8], delete: bool) -> OpsResult<()> {
        (**self).change_reparse(id, data, delete)
    }
    fn check_delete(&self, id: u64) -> OpsResult<()> {
        (**self).check_delete(id)
    }
    fn read_file(&self, file_id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        (**self).read_file(file_id, offset, dst)
    }

    fn write_with_info(
        &self,
        file_id: u64,
        offset: Option<u64>,
        bytes: &[u8],
    ) -> OpsResult<(u64, usize, NodeInfo)> {
        (**self).write_with_info(file_id, offset, bytes)
    }

    fn set_basic_info(&self, file_id: u64, update: BasicInfoUpdate) -> OpsResult<NodeInfo> {
        (**self).set_basic_info(file_id, update)
    }

    fn create_or_open(&self, path: &Path<'_>, disposition: Disposition) -> OpsResult<OpenOutcome> {
        (**self).create_or_open(path, disposition)
    }

    fn mkdir(&self, path: &Path<'_>) -> OpsResult<u64> {
        (**self).mkdir(path)
    }

    fn open_dir(&self, path: &Path<'_>) -> OpsResult<u64> {
        (**self).open_dir(path)
    }

    fn dir_binding(&self, path: &Path<'_>) -> Option<DirOutcome> {
        (**self).dir_binding(path)
    }

    fn read(&self, file_id: u64, offset: u64, len: usize) -> OpsResult<Vec<u8>> {
        (**self).read(file_id, offset, len)
    }

    fn write(&self, file_id: u64, offset: u64, bytes: &[u8]) -> OpsResult<usize> {
        (**self).write(file_id, offset, bytes)
    }

    fn set_size(&self, file_id: u64, len: u64) -> OpsResult<()> {
        (**self).set_size(file_id, len)
    }

    fn read_dir(&self, dir_id: u64) -> OpsResult<Vec<DirEntry>> {
        (**self).read_dir(dir_id)
    }

    fn get_info(&self, file_id: u64) -> OpsResult<NodeInfo> {
        (**self).get_info(file_id)
    }

    fn set_times(
        &self,
        file_id: u64,
        accessed: Option<i64>,
        written: Option<i64>,
        changed: Option<i64>,
        created: Option<i64>,
    ) -> OpsResult<()> {
        (**self).set_times(file_id, accessed, written, changed, created)
    }

    fn set_attributes(&self, file_id: u64, attributes: Attributes) -> OpsResult<()> {
        (**self).set_attributes(file_id, attributes)
    }

    fn rename(&self, from: &Path<'_>, to: &Path<'_>, replace: bool) -> OpsResult<RenameOutcome> {
        (**self).rename(from, to, replace)
    }

    fn remove_at(&self, parent: u64, name: &[u8], expected_id: u64) -> OpsResult<()> {
        (**self).remove_at(parent, name, expected_id)
    }
    fn unlink_open(&self, parent: u64, name: &[u8], id: u64) -> OpsResult<()> {
        (**self).unlink_open(parent, name, id)
    }
    fn finish_unlink(&self, id: u64) -> OpsResult<()> {
        (**self).finish_unlink(id)
    }
    fn managed_links(&self) -> bool {
        (**self).managed_links()
    }

    fn flush(&self) -> OpsResult<()> {
        (**self).flush()
    }

    fn flush_file(&self, file_id: u64) -> OpsResult<()> {
        (**self).flush_file(file_id)
    }

    fn read_into(&self, file_id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        (**self).read_into(file_id, offset, dst)
    }

    fn read_dir_with_info(&self, dir_id: u64) -> OpsResult<Vec<(Vec<u8>, NodeInfo)>> {
        (**self).read_dir_with_info(dir_id)
    }

    fn is_dir_empty(&self, dir_id: u64) -> OpsResult<bool> {
        (**self).is_dir_empty(dir_id)
    }

    fn is_file_dirty(&self, file_id: u64) -> bool {
        (**self).is_file_dirty(file_id)
    }

    fn on_cleanup(&self, file_id: u64) -> OpsResult<()> {
        (**self).on_cleanup(file_id)
    }

    fn write_append(&self, file_id: u64, bytes: &[u8]) -> OpsResult<(u64, usize)> {
        (**self).write_append(file_id, bytes)
    }

    fn checkpoint_wal(&self) -> OpsResult<()> {
        (**self).checkpoint_wal()
    }

    fn copy_in_place(
        &self,
        src: &Path<'_>,
        dst: &Path<'_>,
        policy: CopyPolicy,
    ) -> OpsResult<CopyOutcome> {
        (**self).copy_in_place(src, dst, policy)
    }

    fn open_entry(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<OpenOutcome> {
        (**self).open_entry(path, disposition, target)
    }

    fn lookup_info(&self, path: &Path<'_>) -> OpsResult<NodeInfo> {
        (**self).lookup_info(path)
    }

    fn lookup_child_info(&self, parent_id: u64, name: &[u8]) -> OpsResult<(Vec<u8>, NodeInfo)> {
        (**self).lookup_child_info(parent_id, name)
    }

    fn open_entry_normalized(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<(OpenOutcome, Option<String>)> {
        (**self).open_entry_normalized(path, disposition, target)
    }

    fn read_dir_utf16_cached(&self, dir_id: u64) -> OpsResult<DirListingUtf16> {
        (**self).read_dir_utf16_cached(dir_id)
    }

    fn try_fill_dir_first_page(
        &self,
        dir_id: u64,
        out: &mut crate::dir_buffer::DirBuffer<'_>,
    ) -> OpsResult<Option<bool>> {
        (**self).try_fill_dir_first_page(dir_id, out)
    }
}

impl<T: WorkspaceOps + Send + Sync + ?Sized> WorkspaceOps for std::sync::Arc<T> {
    fn read_only_volume(&self) -> bool {
        (**self).read_only_volume()
    }
    fn supports_reparse(&self) -> bool {
        (**self).supports_reparse()
    }
    fn get_reparse(&self, id: u64) -> OpsResult<Option<Vec<u8>>> {
        (**self).get_reparse(id)
    }
    fn change_reparse(&self, id: u64, data: &[u8], delete: bool) -> OpsResult<()> {
        (**self).change_reparse(id, data, delete)
    }
    fn check_delete(&self, id: u64) -> OpsResult<()> {
        (**self).check_delete(id)
    }
    fn read_file(&self, file_id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        (**self).read_file(file_id, offset, dst)
    }

    fn write_with_info(
        &self,
        file_id: u64,
        offset: Option<u64>,
        bytes: &[u8],
    ) -> OpsResult<(u64, usize, NodeInfo)> {
        (**self).write_with_info(file_id, offset, bytes)
    }

    fn set_basic_info(&self, file_id: u64, update: BasicInfoUpdate) -> OpsResult<NodeInfo> {
        (**self).set_basic_info(file_id, update)
    }

    fn create_or_open(&self, path: &Path<'_>, disposition: Disposition) -> OpsResult<OpenOutcome> {
        (**self).create_or_open(path, disposition)
    }
    fn mkdir(&self, path: &Path<'_>) -> OpsResult<u64> {
        (**self).mkdir(path)
    }
    fn open_dir(&self, path: &Path<'_>) -> OpsResult<u64> {
        (**self).open_dir(path)
    }
    fn dir_binding(&self, path: &Path<'_>) -> Option<DirOutcome> {
        (**self).dir_binding(path)
    }
    fn read(&self, file_id: u64, offset: u64, len: usize) -> OpsResult<Vec<u8>> {
        (**self).read(file_id, offset, len)
    }
    fn write(&self, file_id: u64, offset: u64, bytes: &[u8]) -> OpsResult<usize> {
        (**self).write(file_id, offset, bytes)
    }
    fn set_size(&self, file_id: u64, len: u64) -> OpsResult<()> {
        (**self).set_size(file_id, len)
    }
    fn read_dir(&self, dir_id: u64) -> OpsResult<Vec<DirEntry>> {
        (**self).read_dir(dir_id)
    }
    fn get_info(&self, file_id: u64) -> OpsResult<NodeInfo> {
        (**self).get_info(file_id)
    }
    fn set_times(
        &self,
        file_id: u64,
        accessed: Option<i64>,
        written: Option<i64>,
        changed: Option<i64>,
        created: Option<i64>,
    ) -> OpsResult<()> {
        (**self).set_times(file_id, accessed, written, changed, created)
    }
    fn set_attributes(&self, file_id: u64, attributes: Attributes) -> OpsResult<()> {
        (**self).set_attributes(file_id, attributes)
    }
    fn rename(&self, from: &Path<'_>, to: &Path<'_>, replace: bool) -> OpsResult<RenameOutcome> {
        (**self).rename(from, to, replace)
    }
    fn remove_at(&self, parent: u64, name: &[u8], expected_id: u64) -> OpsResult<()> {
        (**self).remove_at(parent, name, expected_id)
    }
    fn unlink_open(&self, parent: u64, name: &[u8], id: u64) -> OpsResult<()> {
        (**self).unlink_open(parent, name, id)
    }
    fn finish_unlink(&self, id: u64) -> OpsResult<()> {
        (**self).finish_unlink(id)
    }
    fn managed_links(&self) -> bool {
        (**self).managed_links()
    }
    fn flush(&self) -> OpsResult<()> {
        (**self).flush()
    }
    fn flush_file(&self, file_id: u64) -> OpsResult<()> {
        (**self).flush_file(file_id)
    }
    fn read_into(&self, file_id: u64, offset: u64, dst: &mut [u8]) -> OpsResult<usize> {
        (**self).read_into(file_id, offset, dst)
    }
    fn read_dir_with_info(&self, dir_id: u64) -> OpsResult<Vec<(Vec<u8>, NodeInfo)>> {
        (**self).read_dir_with_info(dir_id)
    }
    fn is_dir_empty(&self, dir_id: u64) -> OpsResult<bool> {
        (**self).is_dir_empty(dir_id)
    }
    fn is_file_dirty(&self, file_id: u64) -> bool {
        (**self).is_file_dirty(file_id)
    }
    fn on_cleanup(&self, file_id: u64) -> OpsResult<()> {
        (**self).on_cleanup(file_id)
    }
    fn write_append(&self, file_id: u64, bytes: &[u8]) -> OpsResult<(u64, usize)> {
        (**self).write_append(file_id, bytes)
    }
    fn checkpoint_wal(&self) -> OpsResult<()> {
        (**self).checkpoint_wal()
    }
    fn copy_in_place(
        &self,
        src: &Path<'_>,
        dst: &Path<'_>,
        policy: CopyPolicy,
    ) -> OpsResult<CopyOutcome> {
        (**self).copy_in_place(src, dst, policy)
    }
    fn open_entry(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<OpenOutcome> {
        (**self).open_entry(path, disposition, target)
    }
    fn lookup_info(&self, path: &Path<'_>) -> OpsResult<NodeInfo> {
        (**self).lookup_info(path)
    }
    fn lookup_child_info(&self, parent_id: u64, name: &[u8]) -> OpsResult<(Vec<u8>, NodeInfo)> {
        (**self).lookup_child_info(parent_id, name)
    }
    fn open_entry_normalized(
        &self,
        path: &Path<'_>,
        disposition: Disposition,
        target: OpenTarget,
    ) -> OpsResult<(OpenOutcome, Option<String>)> {
        (**self).open_entry_normalized(path, disposition, target)
    }

    fn read_dir_utf16_cached(&self, dir_id: u64) -> OpsResult<DirListingUtf16> {
        (**self).read_dir_utf16_cached(dir_id)
    }

    fn try_fill_dir_first_page(
        &self,
        dir_id: u64,
        out: &mut crate::dir_buffer::DirBuffer<'_>,
    ) -> OpsResult<Option<bool>> {
        (**self).try_fill_dir_first_page(dir_id, out)
    }
}

/// The backend type a mount entry point hands over: the registry (and therefore the callbacks) never names a concrete one.
///
/// `Send + Sync` is not decoration: the dispatcher serves callbacks from **several threads** (`start(fs, 2)`), and the mount table
/// is process-wide. A backend that could not be shared across threads could not be mounted.
pub type DynOps = Box<dyn WorkspaceOps + Send + Sync>;
