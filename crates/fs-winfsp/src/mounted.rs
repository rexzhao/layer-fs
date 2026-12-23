//! Mounting the file system read-only at a directory (P3-4 step ④).
//!
//! Kept apart from `mount.rs` on purpose: that module answers "does the library's lifecycle work" without a mount point, and
//! this one answers "can Windows see us". Mixing them would put two different unknowns behind one crash.
//!
//! The four calls, in the order that matters: `create` → `SetMountPoint(dir)` → `start` → `SetMountPoint(NULL)` →
//! `stop` → `delete`. **Unmounting before stopping** is not cosmetic: a mount point that outlives the process is the failure
//! mode that needs a reboot to clear.

use std::path::Path;

use crate::loader::{resolve_library, LoadError};

/// The device name this frontend creates (`fsctl.h:52`: `winfsp` + `.Disk`), shared with the lifecycle experiment.
pub use crate::mount::{DISK_DEVICE, NET_DEVICE};

/// Options controlling how a WinFsp volume is created and attached.
#[derive(Clone, Debug, Default)]
pub struct MountOptions {
    /// WinFsp kernel metadata cache timeout in milliseconds (`0` disables caching; `u32::MAX`
    /// (`INFINITE`) enables persistent Windows NTOS Cache Manager file data caching).
    pub file_info_timeout_ms: u32,
    /// Optional UNC prefix (`\server\share`). When set, the volume uses [`NET_DEVICE`] (`WinFsp.Net`)
    /// so Windows MUP resolves `GetFinalPathNameByHandleW(VOLUME_NAME_DOS)` to `\\?\UNC\server\share\...`.
    pub unc_prefix: Option<String>,
    /// When `true`, skips `FspFileSystemSetMountPoint` (for pure UNC `\\server\share` mounts or
    /// mounts exposed through a separate directory symbolic link).
    pub no_mount_point: bool,
    /// Register a local mount through an elevated Mount Manager helper.
    pub mount_manager: bool,
    /// When `true`, sets WinFsp `PostCleanupWhenModifiedOnly` so read-only `stat`/`open`/`close`
    /// operations skip the synchronous `IRP_MJ_CLEANUP` kernel↔user-mode IPC round trip.
    pub post_cleanup_when_modified_only: bool,
}

/// What a read-only mount reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MountReport {
    /// `FspFileSystemCreate`.
    pub create: i32,
    /// `FspFileSystemSetMountPoint` with the directory.
    pub mount: i32,
    /// `FspFileSystemStartDispatcher`. Zero if creation or registration failed before dispatch.
    pub start: i32,
    /// `FspFileSystemSetMountPoint(NULL)` — the unmount.
    pub unmount: i32,
    /// The dispatcher's own death cause, read with `FspFileSystemGetDispatcherResultF` (`winfsp.h:1392`).
    ///
    /// `0` means the dispatcher is alive. Anything else is the NTSTATUS the dispatcher threads died with — and a dead dispatcher
    /// produces exactly the shape we observed: the volume is mounted, every callback counter is zero, and IRPs come back as
    /// `ERROR_INVALID_FUNCTION`. Reading it replaces "we infer the dispatcher is fine" with a value.
    pub dispatcher_result: i32,
    /// How many times the **probe marker** callback fired (all 64 slots filled with it, `LAYER_FS_PROBE=1`).
    ///
    /// `> 0` proves the table we filled is the table the dispatcher reads; `0` means it is not, whatever the indices say.
    pub probe_hits: usize,
    /// Whether the drive letter / directory was **gone after `delete`**.
    ///
    /// A status code says what one call thought; this says what the OS now believes. For a drive letter it is read back with
    /// `GetLogicalDrives`, which is the hard evidence that nothing was left mounted.
    pub released_after_delete: bool,
    /// Whether the directory was readable **while mounted**, as seen through the OS by the caller.
    ///
    /// Reported rather than asserted inside: a failure here is a result, not a bug in this function — the caller decides what
    /// it means, and the message carries the OS error.
    pub looked_like_a_mount: bool,
}

/// Mounts read-only at `mount_point`, observes it through the OS, unmounts, and tears everything down.
///
/// `probe` is called **while the mount is up**; its result is reported, never swallowed. Passing it in keeps the OS access out
/// of this module, which is what lets the same code run with or without a mount point in tests.
///
/// # Errors
///
/// [`LoadError`] from the loader or a missing export.
/// Whether the OS currently lists `path` as a drive letter.
///
/// Exposed so a caller can ask **during** the mount, which is the one moment that distinguishes "the mount point was recorded"
/// from "the volume is there".
#[must_use]
pub fn drive_present(path: &Path) -> Option<bool> {
    platform::drive_present(path)
}

/// Mounts read-only at `mount_point`, observes it through the OS, unmounts, and tears everything down.
///
/// `probe` is called **while the mount is up**; its result is reported, never swallowed.
///
/// # Errors
///
/// [`LoadError`] from the loader or a missing export.
pub fn mount_read_only(
    library: &Path,
    mount_point: &Path,
    backend: crate::ops::DynOps,
    volume: crate::abi::VolumeInfo,
    capacity: Option<crate::callbacks::CapacitySource>,
    probe: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<MountReport, LoadError> {
    // A thin wrapper: the probe only ever wanted the path, and the existing criteria keep saying so (ADR-010 §10.5).
    mount_serving(
        library,
        mount_point,
        backend,
        volume,
        capacity,
        |mounted: &Mounted| probe(mounted.path()),
    )
}

/// A mount that is **serving**, as the closure of [`mount_serving`] sees it.
///
/// The closure is handed this instead of a bare path because a mount has more than one thing worth asking while it is up: where it is attached, and how
/// many file objects are open on it — the number `status.handles` reports and the one a **remote** `umount` refuses on (ADR-010 §7.2).
pub struct Mounted {
    path: std::path::PathBuf,
    adapter: std::sync::Arc<crate::DynAdapter>,
}

impl Mounted {
    /// Where the mount is attached.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// How many file objects are open right now.
    #[must_use]
    pub fn open_handles(&self) -> usize {
        self.adapter.open_handles()
    }

    /// The adapter behind this mount.
    ///
    /// Handed out so a control channel can answer `status.handles` **after** the closure has started: the number has to be read at the moment of the ask, not
    /// captured once, or every mount would report whatever was open when it booted.
    #[must_use]
    pub fn adapter(&self) -> std::sync::Arc<crate::DynAdapter> {
        std::sync::Arc::clone(&self.adapter)
    }
}

/// Mounts read-only at `mount_point` and runs `serve` **while the volume is up**, then unmounts and tears everything down.
///
/// `serve` is the mount's whole lifetime: it returns when the caller wants the mount gone, and its `Result` decides whether the mount "looked like a mount".
///
/// # Errors
///
/// [`LoadError`] from the loader or a missing export.
pub fn mount_serving(
    library: &Path,
    mount_point: &Path,
    backend: crate::ops::DynOps,
    volume: crate::abi::VolumeInfo,
    capacity: Option<crate::callbacks::CapacitySource>,
    serve: impl FnOnce(&Mounted) -> Result<(), String>,
) -> Result<MountReport, LoadError> {
    mount_serving_with_timeout(library, mount_point, backend, volume, capacity, 0, serve)
}

/// Same as [`mount_serving`], with an explicit WinFsp kernel `FileInfoTimeout` in milliseconds
/// (`0` disables kernel metadata caching; `1000` matches standard WinFsp disk mounts and speeds
/// up rapid `git status` / IDE stat sweeps).
///
/// # Errors
///
/// [`LoadError`] from the loader or a missing export.
pub fn mount_serving_with_timeout(
    library: &Path,
    mount_point: &Path,
    backend: crate::ops::DynOps,
    volume: crate::abi::VolumeInfo,
    capacity: Option<crate::callbacks::CapacitySource>,
    file_info_timeout_ms: u32,
    serve: impl FnOnce(&Mounted) -> Result<(), String>,
) -> Result<MountReport, LoadError> {
    mount_serving_with_options(
        library,
        mount_point,
        backend,
        volume,
        capacity,
        &MountOptions {
            file_info_timeout_ms,
            ..MountOptions::default()
        },
        serve,
    )
}

/// Same as [`mount_serving`], with explicit [`MountOptions`] (metadata timeout, optional `WinFsp.Net`
/// UNC prefix, optional `FspFsctlMakeMountdev`, or mountpoint-less UNC serving).
///
/// # Errors
///
/// [`LoadError`] from the loader or a missing export.
pub fn mount_serving_with_options(
    library: &Path,
    mount_point: &Path,
    backend: crate::ops::DynOps,
    volume: crate::abi::VolumeInfo,
    capacity: Option<crate::callbacks::CapacitySource>,
    options: &MountOptions,
    serve: impl FnOnce(&Mounted) -> Result<(), String>,
) -> Result<MountReport, LoadError> {
    // **Fail before anything is created** when the DLL cannot be resolved: a version problem must not look like a mount problem.
    resolve_library(library)?;
    platform::mount_serving(
        library,
        mount_point,
        backend,
        volume,
        capacity,
        options,
        serve,
    )
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use crate::abi::{slot, FileSystemInterface, VolumeParams};
    use crate::loader::LoadError;

    type CreateFn = extern "system" fn(
        *const u16,
        *const VolumeParams,
        *const FileSystemInterface,
        *mut *mut c_void,
    ) -> i32;
    type SetMountPointFn = extern "system" fn(*mut c_void, *const u16) -> i32;
    type StartFn = extern "system" fn(*mut c_void, u32) -> i32;
    type StopFn = extern "system" fn(*mut c_void);
    type DeleteFn = extern "system" fn(*mut c_void);
    type DispatcherResultFn = extern "system" fn(*mut c_void, *mut i32);
    type RemoveMountPointFn = extern "system" fn(*mut c_void);

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
        fn GetLastError() -> u32;
        fn GetLogicalDrives() -> u32;
    }

    pub(super) fn drive_present(path: &Path) -> Option<bool> {
        let text = path.to_string_lossy();
        let bytes = text.as_bytes();
        if bytes.len() != 2 || bytes[1] != b':' {
            return None;
        }
        Some(drive_letter_present(path))
    }

    /// Whether `path` still looks like a live drive letter (`Y:`), as the OS reports it.
    fn drive_letter_present(path: &Path) -> bool {
        let text = path.to_string_lossy();
        let bytes = text.as_bytes();
        if bytes.len() != 2 || bytes[1] != b':' {
            return false;
        }
        let Some(letter) = text.chars().next() else {
            return false;
        };
        if !letter.is_ascii_alphabetic() {
            return false;
        }
        // SAFETY: `GetLogicalDrives` has no arguments and no preconditions.
        let mask = unsafe { GetLogicalDrives() };
        let index = u32::from(letter.to_ascii_uppercase() as u8 - b'A');
        mask & (1 << index) != 0
    }

    /// `GetVolumeInfo`: `(FSP_FILE_SYSTEM*, FSP_FSCTL_VOLUME_INFO *VolumeInfo)` — **two** arguments (`winfsp.h:206-207`).
    ///
    /// There is **no length argument**. The third parameter this trampoline used to declare was a phantom: the dispatcher calls
    /// `GetVolumeInfo(FileSystem, &VolumeInfo)` with an 88-byte stack local, memsets it and copies all 88 bytes back
    /// (`fsop.c:1245-1260`). Reading a third slot read **whatever was left on the stack** — which is where the "WinFsp asks with 8
    /// bytes" reading came from, and why every answer built on that number answered a constraint nobody had set.
    unsafe extern "system" fn volume_info_trampoline(
        file_system: *mut c_void,
        volume_info: *mut c_void,
    ) -> i32 {
        // The **mount this callback belongs to**, not the process's last configuration: the pointer WinFsp hands back is the key
        // it was registered under. `None` means the pointer is not a live mount; the shell refuses rather than inventing an answer.
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: WinFsp passes a buffer of `sizeof(FSP_FSCTL_VOLUME_INFO)` bytes; the shell writes exactly that much.
        unsafe { crate::callbacks::get_volume_info_shell(adapter.as_deref(), volume_info) }
    }

    /// `GetFileInfo`: `(FSP_FILE_SYSTEM*, PVOID FileContext, PVOID FileInfo)` — `winfsp.h:507`.
    unsafe extern "system" fn file_info_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        file_info: *mut c_void,
    ) -> i32 {
        let _timer = crate::profile::FILE_INFO.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: `file_context` is the `EntryContext` this frontend allocated, and `file_info` is WinFsp's output buffer.
        unsafe {
            crate::callbacks::get_file_info_shell(adapter.as_deref(), file_context, file_info)
        }
    }

    /// `SetFileSize`: `(FSP_FILE_SYSTEM*, PVOID FileContext, UINT64 NewSize, FSP_FSCTL_FILE_INFO*)` — `winfsp.h:576`.
    /// `SetFileSize` — `winfsp.h:576-577`, slot **13**.
    ///
    /// `(FSP_FILE_SYSTEM*, PVOID FileContext, UINT64 NewSize, BOOLEAN SetAllocationSize, FSP_FSCTL_FILE_INFO*)` — **five** parameters.
    /// The fourth one was missing from this declaration until the real chain failed: without it `info_out` sat one slot early and the
    /// shell read a `BOOLEAN` as its output pointer. Signature again settled by reading the header, not by compiling.
    unsafe extern "system" fn set_file_size_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        new_size: u64,
        set_allocation_size: u8,
        info_out: *mut crate::abi::FileInfo,
    ) -> i32 {
        let _timer = crate::profile::SET_FILE_SIZE.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: WinFsp's contract — `file_context` is ours and `info_out` is its output buffer.
        unsafe {
            crate::callbacks::set_file_size_shell(
                adapter.as_deref(),
                file_context,
                new_size,
                set_allocation_size != 0,
                info_out,
            )
        }
    }

    /// `ReadDirectory`: `(FSP_FILE_SYSTEM*, PVOID FileContext, PVOID Buffer, UINT64 Offset, PWSTR Pattern, PWSTR Marker,
    /// ULONG Length)` — `winfsp.h:703`.
    unsafe extern "system" fn read_directory_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        _pattern: *const u16,
        marker: *const u16,
        buffer: *mut c_void,
        length: u32,
        bytes_transferred: *mut u32,
    ) -> i32 {
        let _timer = crate::profile::READ_DIRECTORY.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: WinFsp's contract — `file_context` is ours, `buffer` is valid for `length` bytes, `marker` is NUL-terminated
        // and `bytes_transferred` is writable.
        unsafe {
            crate::callbacks::read_directory_shell(
                adapter.as_deref(),
                file_context,
                buffer,
                marker,
                length,
                bytes_transferred,
            )
        }
    }

    /// `GetDirInfoByName`: `(FSP_FILE_SYSTEM*, PVOID FileContext, PWSTR FileName, FSP_FSCTL_DIR_INFO*)` — `winfsp.h:852`, slot **24**.
    unsafe extern "system" fn get_dir_info_by_name_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        file_name: *const u16,
        dir_info_out: *mut c_void,
    ) -> i32 {
        let _timer = crate::profile::GET_DIR_INFO_BY_NAME.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: WinFsp's contract — `file_context` is ours, `file_name` is NUL-terminated, and
        // `dir_info_out` is WinFsp's `FSP_FSCTL_DIR_INFO` + `MAX_PATH` output buffer.
        unsafe {
            crate::callbacks::get_dir_info_by_name_shell(
                adapter.as_deref(),
                file_context,
                file_name,
                dir_info_out,
            )
        }
    }

    /// `Open`: `(FSP_FILE_SYSTEM*, PWSTR FileName, UINT32 CreateOptions, UINT32 GrantedAccess, PVOID *PFileContext,
    /// FSP_FSCTL_FILE_INFO *FileInfo)` — `winfsp.h:322`.
    /// `FileInfo` is actually `FSP_FSCTL_OPEN_FILE_INFO*` (`winfsp.h:1500`).
    unsafe extern "system" fn open_trampoline(
        file_system: *mut c_void,
        file_name: *const u16,
        create_options: u32,
        granted_access: u32,
        context_out: *mut *mut c_void,
        info_out: *mut crate::abi::FileInfo,
    ) -> i32 {
        let _timer = crate::profile::OPEN.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: inside a live dispatcher callback.
        let span = unsafe { crate::trace::begin_named(adapter.as_deref(), "open", file_name) };
        // A cached write can complete in Windows before the Write callback runs.
        // Refuse writable opens, including DELETE_ON_CLOSE, at handle creation.
        const WRITE_DATA_APPEND_EA: u32 = 0x02 | 0x04 | 0x10;
        const DELETE_CHILD_WRITE_ATTRIBUTES: u32 = 0x40 | 0x100;
        const DELETE_WRITE_DAC_OWNER: u32 = 0x10000 | 0x40000 | 0x80000;
        const DELETE_ON_CLOSE: u32 = 0x1000;
        let mutating = WRITE_DATA_APPEND_EA | DELETE_CHILD_WRITE_ATTRIBUTES | DELETE_WRITE_DAC_OWNER;
        if (granted_access & mutating != 0 || create_options & DELETE_ON_CLOSE != 0)
            && adapter.as_ref().is_some_and(|a| a.backend().read_only_volume())
        {
            let status = crate::error::to_status_of(&crate::ops::OpsError::ReadOnly).code() as i32;
            if let Some(span) = span {
                span.finish(status, std::ptr::null_mut(), 0);
            }
            return status;
        }
        // SAFETY: WinFsp passes an `FSP_FSCTL_OPEN_FILE_INFO*` typed as `FSP_FSCTL_FILE_INFO*` (`winfsp.h:1500`).
        let status = unsafe {
            crate::callbacks::open_shell_open_info(
                adapter.as_deref(),
                file_name,
                context_out,
                info_out.cast::<crate::abi::OpenFileInfo>(),
            )
        };
        if let Some(span) = span {
            // SAFETY: on success the shell has written both outputs.
            unsafe { span.finish_open(status, context_out, info_out) };
        }
        status
    }

    /// `Create`: `(FSP_FILE_SYSTEM*, PWSTR FileName, UINT32 CreateOptions, UINT32 GrantedAccess, UINT32 FileAttributes,
    /// PSECURITY_DESCRIPTOR, UINT64 AllocationSize, PVOID *PFileContext, FSP_FSCTL_FILE_INFO*)` — `winfsp.h:291`, slot **3**.
    /// `FileInfo` is actually `FSP_FSCTL_OPEN_FILE_INFO*` (`winfsp.h:1500`).
    unsafe extern "system" fn create_trampoline(
        file_system: *mut c_void,
        file_name: *const u16,
        create_options: u32,
        _granted_access: u32,
        _file_attributes: u32,
        _security: *mut c_void,
        _allocation_size: u64,
        context_out: *mut *mut c_void,
        info_out: *mut crate::abi::FileInfo,
    ) -> i32 {
        let _timer = crate::profile::CREATE.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: inside a live dispatcher callback.
        let span = unsafe { crate::trace::begin_named(adapter.as_deref(), "create", file_name) };
        // SAFETY: WinFsp passes an `FSP_FSCTL_OPEN_FILE_INFO*` typed as `FSP_FSCTL_FILE_INFO*` (`winfsp.h:1500`).
        let status = unsafe {
            crate::callbacks::create_shell_open_info(
                adapter.as_deref(),
                file_name,
                create_options,
                context_out,
                info_out.cast::<crate::abi::OpenFileInfo>(),
            )
        };
        if let Some(span) = span {
            // SAFETY: on success the shell has written both outputs.
            unsafe { span.finish_open(status, context_out, info_out) };
        }
        status
    }

    /// `Overwrite` — `winfsp.h:326-346`, slot **5**.
    ///
    /// `(FSP_FILE_SYSTEM*, PVOID FileContext, UINT32 FileAttributes, BOOLEAN ReplaceFileAttributes, UINT64 AllocationSize,
    /// FSP_FSCTL_FILE_INFO*)` — the shape the header gives, and the one the interface table registers.
    unsafe extern "system" fn overwrite_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        file_attributes: u32,
        replace_attributes: u8,
        allocation_size: u64,
        file_info: *mut crate::abi::FileInfo,
    ) -> i32 {
        let _timer = crate::profile::OVERWRITE.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: WinFsp's contract for this callback.
        unsafe {
            crate::callbacks::overwrite_shell(
                adapter.as_deref(),
                file_context,
                file_attributes,
                replace_attributes != 0,
                allocation_size,
                file_info,
            )
        }
    }

    /// `GetSecurity` — `winfsp.h:652`, slot **16**.
    ///
    /// `(FSP_FILE_SYSTEM*, PVOID FileContext, PSECURITY_DESCRIPTOR SecurityDescriptor, SIZE_T *PSecurityDescriptorSize)` — **four**
    /// parameters. There used to be a fifth one here (`SecurityInformation`), which the header does not have: every argument after the
    /// context was therefore read **one slot late**, so the size pointer we wrote through was the caller's *descriptor pointer* and the
    /// pointer we treated as "size" was whatever came next on the stack. That is a write to an address nobody chose — the shape of the
    /// `0xc0000374` this hunt started from.
    unsafe extern "system" fn get_security_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        descriptor_out: *mut c_void,
        descriptor_size_out: *mut usize,
    ) -> i32 {
        // SAFETY: WinFsp's contract for this callback.
        let Some(adapter) = crate::registry::mounts().get(file_system as usize) else {
            return 0xc000_0022_u32 as i32;
        };
        let descriptor = adapter.recycle_bin.as_ref()
            .and_then(|_| crate::callbacks::entry_of(file_context))
            .and_then(|entry| adapter.recycle_descriptor(entry.handle))
            .or_else(|| adapter.private_descriptor());
        unsafe { crate::callbacks::get_security_for_mount(descriptor, file_context, descriptor_out, descriptor_size_out) }
    }

    /// `Write` — `winfsp.h:471-475`, slot **9**.
    ///
    /// The signature the header gives is
    /// `(FSP_FILE_SYSTEM*, PVOID FileContext, PVOID Buffer, UINT64 Offset, ULONG Length, BOOLEAN WriteToEndOfFile,
    /// BOOLEAN ConstrainedIo, PULONG PBytesTransferred, FSP_FSCTL_FILE_INFO*)` — **the offset comes after the buffer**, and the
    /// byte count comes **before** the file info. The earlier version of this trampoline had no `Offset` at all and the two
    /// out-pointers the other way round; it went unnoticed because the body only ever returned `STATUS_MEDIA_WRITE_PROTECTED`.
    unsafe extern "system" fn write_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        buffer: *const c_void,
        offset: u64,
        length: u32,
        write_to_end_of_file: u8,
        constrained_io: u8,
        bytes_written: *mut u32,
        file_info: *mut crate::abi::FileInfo,
    ) -> i32 {
        let _timer = crate::profile::WRITE.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: inside a live dispatcher callback.
        let span = unsafe { crate::trace::begin(adapter.as_deref(), "write") };
        // SAFETY: WinFsp's contract for this callback.
        let status = unsafe {
            crate::callbacks::write_shell(
                adapter.as_deref(),
                file_context,
                buffer,
                offset,
                length,
                write_to_end_of_file != 0,
                constrained_io != 0,
                bytes_written,
                file_info,
            )
        };
        if let Some(span) = span {
            span.finish(status, file_context, 0);
        }
        status
    }
    /// `Read` — `winfsp.h:441-444`, slot **8**.
    ///
    /// `(FSP_FILE_SYSTEM*, PVOID FileContext, PVOID Buffer, UINT64 Offset, ULONG Length, PULONG PBytesTransferred)`.
    unsafe extern "system" fn read_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        buffer: *mut c_void,
        offset: u64,
        length: u32,
        bytes_transferred: *mut u32,
    ) -> i32 {
        let _timer = crate::profile::READ.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: inside a live dispatcher callback.
        let span = unsafe { crate::trace::begin(adapter.as_deref(), "read") };
        // SAFETY: WinFsp's contract for this callback.
        let status = unsafe {
            crate::callbacks::read_shell(
                adapter.as_deref(),
                file_context,
                buffer,
                offset,
                length,
                bytes_transferred,
            )
        };
        if let Some(span) = span {
            span.finish(status, file_context, 0);
        }
        status
    }

    /// `Flush`: `(FSP_FILE_SYSTEM*, PVOID FileContext, FSP_FSCTL_FILE_INFO*)` — `winfsp.h:490-492`, slot **10**.
    ///
    /// Registered because **its absence is visible**: a `WriteFile` followed by a close makes WinFsp flush, and an unset slot answers
    /// `STATUS_INVALID_DEVICE_REQUEST`, which surfaces as `ERROR_INVALID_FUNCTION` on the very operation that had just succeeded.
    /// The backend's own `flush` is the answer; a null `FileContext` means "the whole volume", which this layer has nothing to add to.
    /// `SetBasicInfo` — `winfsp.h:538-543`, slot **12**.
    ///
    /// `(fs, ctx, UINT32 FileAttributes, UINT64 CreationTime, UINT64 LastAccessTime, UINT64 LastWriteTime, UINT64 ChangeTime, FileInfo*)`.
    unsafe extern "system" fn set_basic_info_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        change_time: u64,
        info_out: *mut crate::abi::FileInfo,
    ) -> i32 {
        let _timer = crate::profile::SET_BASIC_INFO.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: WinFsp's contract for this callback.
        unsafe {
            crate::callbacks::set_basic_info_shell(
                adapter.as_deref(),
                file_context,
                file_attributes,
                creation_time,
                last_access_time,
                last_write_time,
                change_time,
                info_out,
            )
        }
    }

    /// `CanDelete` — `winfsp.h:606-607`, slot **14**.
    ///
    /// `(FSP_FILE_SYSTEM*, PVOID FileContext, PWSTR FileName)`.
    unsafe extern "system" fn can_delete_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        _file_name: *const u16,
    ) -> i32 {
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: WinFsp's contract for this callback.
        unsafe { crate::callbacks::can_delete_shell(adapter.as_deref(), file_context) }
    }

    /// `Rename` — `winfsp.h:631-632`, slot **15**.
    ///
    /// `(FSP_FILE_SYSTEM*, PVOID FileContext, PWSTR FileName, PWSTR NewFileName, BOOLEAN ReplaceIfExists)` — the boolean is `u8`, per the
    /// sub-register rule this layer keeps re-learning.
    unsafe extern "system" fn rename_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        file_name: *const u16,
        new_name: *const u16,
        replace_if_exists: u8,
    ) -> i32 {
        let _timer = crate::profile::RENAME.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: WinFsp's contract for this callback.
        unsafe {
            crate::callbacks::rename_shell(
                adapter.as_deref(),
                file_context,
                file_name,
                new_name,
                replace_if_exists,
            )
        }
    }

    unsafe extern "system" fn flush_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        file_info: *mut crate::abi::FileInfo,
    ) -> i32 {
        let _timer = crate::profile::FLUSH.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: WinFsp's contract — `file_context` is null (volume flush) or ours, and
        // `file_info` (when non-null) is writable for `size_of::<FileInfo>()` bytes.
        unsafe { crate::callbacks::flush_shell(adapter.as_deref(), file_context, file_info) }
    }

    /// `Close`: `(FSP_FILE_SYSTEM*, PVOID FileContext)` — `winfsp.h:420`.
    unsafe extern "system" fn close_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
    ) {
        let _timer = crate::profile::CLOSE.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: inside a live dispatcher callback.
        let span = unsafe { crate::trace::begin(adapter.as_deref(), "close") };
        // SAFETY: the context came from `open_like`, and WinFsp calls `Close` once per open.
        unsafe { crate::callbacks::close_shell(adapter.as_deref(), file_context) };
        if let Some(span) = span {
            span.finish(0, file_context, 0);
        }
    }

    /// `Cleanup`: `(FSP_FILE_SYSTEM*, PVOID FileContext, PWSTR FileName, ULONG Flags)` — `winfsp.h:410`, slot **6**.
    unsafe extern "system" fn cleanup_trampoline(
        file_system: *mut c_void,
        file_context: *mut c_void,
        _file_name: *const u16,
        flags: u32,
    ) -> i32 {
        let _timer = crate::profile::CLEANUP.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: inside a live dispatcher callback.
        let span = unsafe { crate::trace::begin(adapter.as_deref(), "cleanup") };
        // SAFETY: WinFsp's contract for this callback.
        let status = unsafe {
            crate::callbacks::cleanup_shell_immediate_delete(
                adapter.as_deref(),
                file_context,
                flags,
            )
        };
        if let Some(span) = span {
            span.finish(status, file_context, 0);
        }
        status
    }

    /// `GetSecurityByName`: `(FSP_FILE_SYSTEM*, PWSTR FileName, PUINT32 Attributes, PSECURITY_DESCRIPTOR,
    /// SIZE_T *Size)` — `winfsp.h:252`.
    unsafe extern "system" fn security_by_name_trampoline(
        file_system: *mut c_void,
        file_name: *const u16,
        attributes_out: *mut u32,
        descriptor_out: *mut c_void,
        descriptor_size_out: *mut usize,
    ) -> i32 {
        let _timer = crate::profile::SECURITY_BY_NAME.start();
        let adapter = crate::registry::mounts().get(file_system as usize);
        // SAFETY: inside a live dispatcher callback.
        let span = unsafe { crate::trace::begin_named(adapter.as_deref(), "security_by_name", file_name) };
        // SAFETY: WinFsp's contract for this callback.
        let status = unsafe {
            crate::callbacks::get_security_by_name_shell(
                adapter.as_deref(),
                file_name,
                attributes_out,
                descriptor_out,
                descriptor_size_out,
            )
        };
        if let Some(span) = span {
            span.finish(status, std::ptr::null_mut(), 0);
        }
        status
    }

    /// The marker used by the slot probe: records that it was called, changes nothing else.
    unsafe extern "system" fn probe_marker() -> i32 {
        PROBE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Refuse, so the probe does not accidentally answer something correctly and hide the fact that it fired.
        0xC000_0010u32 as i32
    }

    /// How many times the probe marker fired.
    static PROBE_HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn interface_with_callbacks() -> FileSystemInterface {
        let mut interface = FileSystemInterface::empty();
        // `LAYER_FS_PROBE=1` fills **every** slot with one marker: if the marker never fires, the dispatcher is not reading the
        // table we filled, and no amount of index arithmetic will help.
        // `LAYER_FS_PROBE_SLOT=n` fills only that index: running it for 0..24 says **which** slot the dispatcher actually calls,
        // which is what turns "our indices are wrong" into a number.
        if let Some(raw) = std::env::var_os("LAYER_FS_PROBE_SLOT") {
            if let Ok(index) = raw.to_string_lossy().parse::<usize>() {
                // SAFETY: same shape assertion as the bulk probe below.
                let marker: unsafe extern "C" fn() -> i32 = unsafe {
                    std::mem::transmute::<
                        unsafe extern "system" fn() -> i32,
                        unsafe extern "C" fn() -> i32,
                    >(probe_marker)
                };
                if let Some(slot) = interface.slots.get_mut(index) {
                    *slot = Some(marker);
                }
                return interface;
            }
        }
        if std::env::var_os("LAYER_FS_PROBE").is_some() {
            // SAFETY: `probe_marker` has the shape the slot type encodes; the cast is the same hand-asserted match the real
            // registrations use.
            let marker: unsafe extern "C" fn() -> i32 = unsafe {
                std::mem::transmute::<
                    unsafe extern "system" fn() -> i32,
                    unsafe extern "C" fn() -> i32,
                >(probe_marker)
            };
            for slot in interface.slots.iter_mut() {
                *slot = Some(marker);
            }
            return interface;
        }
        // SAFETY: the slot type carries **no signature** (the SDK's slots differ in arity), so registering a callback is a
        // hand-asserted shape match. Each index comes from `abi::slot`, which cites the header line it was read from.
        unsafe {
            let volume: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 =
                volume_info_trampoline;
            let file: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32 =
                file_info_trampoline;
            let listing: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *const u16,
                *const u16,
                *mut c_void,
                u32,
                *mut u32,
            ) -> i32 = read_directory_trampoline;
            interface.slots[slot::GET_VOLUME_INFO] = Some(std::mem::transmute::<
                unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
                unsafe extern "C" fn() -> i32,
            >(volume));
            let opening: unsafe extern "system" fn(
                *mut c_void,
                *const u16,
                u32,
                u32,
                *mut *mut c_void,
                *mut crate::abi::FileInfo,
            ) -> i32 = open_trampoline;
            let closing: unsafe extern "system" fn(*mut c_void, *mut c_void) = close_trampoline;
            let security: unsafe extern "system" fn(
                *mut c_void,
                *const u16,
                *mut u32,
                *mut c_void,
                *mut usize,
            ) -> i32 = security_by_name_trampoline;
            interface.slots[slot::GET_SECURITY_BY_NAME] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *const u16,
                    *mut u32,
                    *mut c_void,
                    *mut usize,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(security));
            let creating: unsafe extern "system" fn(
                *mut c_void,
                *const u16,
                u32,
                u32,
                u32,
                *mut c_void,
                u64,
                *mut *mut c_void,
                *mut crate::abi::FileInfo,
            ) -> i32 = create_trampoline;
            interface.slots[crate::abi::measured::CREATE] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *const u16,
                    u32,
                    u32,
                    u32,
                    *mut c_void,
                    u64,
                    *mut *mut c_void,
                    *mut crate::abi::FileInfo,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(creating));
            let overwriting: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                u32,
                u8,
                u64,
                *mut crate::abi::FileInfo,
            ) -> i32 = overwrite_trampoline;
            interface.slots[slot::OVERWRITE] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    u32,
                    u8,
                    u64,
                    *mut crate::abi::FileInfo,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(overwriting));
            let security_get: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
                *mut usize,
            ) -> i32 = get_security_trampoline;
            interface.slots[slot::GET_SECURITY] = Some(std::mem::transmute::<
                unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut usize) -> i32,
                unsafe extern "C" fn() -> i32,
            >(security_get));
            let writing: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *const c_void,
                u64,
                u32,
                u8,
                u8,
                *mut u32,
                *mut crate::abi::FileInfo,
            ) -> i32 = write_trampoline;
            interface.slots[slot::WRITE] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    *const c_void,
                    u64,
                    u32,
                    u8,
                    u8,
                    *mut u32,
                    *mut crate::abi::FileInfo,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(writing));
            // `Read` — `winfsp.h:441`, slot **8**: `(fs, FileContext, Buffer, UINT64 Offset, ULONG Length, PULONG PBytesTransferred)`.
            interface.slots[slot::READ] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    *mut c_void,
                    u64,
                    u32,
                    *mut u32,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(read_trampoline));
            // `Flush` — slot **10**: without it, a flush after a write answers INVALID_DEVICE_REQUEST and the write looks failed.
            interface.slots[slot::FLUSH] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    *mut crate::abi::FileInfo,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(flush_trampoline));
            interface.slots[slot::OPEN] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *const u16,
                    u32,
                    u32,
                    *mut *mut c_void,
                    *mut crate::abi::FileInfo,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(opening));
            interface.slots[slot::CLOSE] = Some(std::mem::transmute::<
                unsafe extern "system" fn(*mut c_void, *mut c_void),
                unsafe extern "C" fn() -> i32,
            >(closing));
            // `Cleanup` — slot **6**, before `Close`: phase one of the two-phase deletion.
            interface.slots[slot::CLEANUP] = Some(std::mem::transmute::<
                unsafe extern "system" fn(*mut c_void, *mut c_void, *const u16, u32) -> i32,
                unsafe extern "C" fn() -> i32,
            >(cleanup_trampoline));
            interface.slots[slot::READ_DIRECTORY] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    *const u16,
                    *const u16,
                    *mut c_void,
                    u32,
                    *mut u32,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(listing));
            // `GetDirInfoByName` — slot **24** (`winfsp.h:852`): O(1) single-file `FindFirstFile` lookup.
            let dir_info_by_name: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *const u16,
                *mut c_void,
            ) -> i32 = get_dir_info_by_name_trampoline;
            interface.slots[slot::GET_DIR_INFO_BY_NAME] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    *const u16,
                    *mut c_void,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(dir_info_by_name));
            interface.slots[slot::GET_FILE_INFO] = Some(std::mem::transmute::<
                unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32,
                unsafe extern "C" fn() -> i32,
            >(file));
            // `SetFileSize`: `(FSP_FILE_SYSTEM*, PVOID FileContext, UINT64 NewSize, FSP_FSCTL_FILE_INFO*)` — `winfsp.h:576`,
            // slot **13**. Registered together with `GetFileInfo` because the answer to "make it this big" is the same record.
            interface.slots[slot::SET_FILE_SIZE] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    u64,
                    u8,
                    *mut crate::abi::FileInfo,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(set_file_size_trampoline));
            // `SetBasicInfo` — slot **12**: attributes + four timestamps, each with its own "leave alone" sentinel.
            interface.slots[slot::SET_BASIC_INFO] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    u32,
                    u64,
                    u64,
                    u64,
                    u64,
                    *mut crate::abi::FileInfo,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(set_basic_info_trampoline));
            // `CanDelete` — slot **14**: `(fs, FileContext, FileName)`.
            interface.slots[slot::CAN_DELETE] = Some(std::mem::transmute::<
                unsafe extern "system" fn(*mut c_void, *mut c_void, *const u16) -> i32,
                unsafe extern "C" fn() -> i32,
            >(can_delete_trampoline));
            // `Rename` — slot **15**: `(fs, FileContext, FileName, NewFileName, BOOLEAN)`.
            interface.slots[slot::RENAME] = Some(std::mem::transmute::<
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    *const u16,
                    *const u16,
                    u8,
                ) -> i32,
                unsafe extern "C" fn() -> i32,
            >(rename_trampoline));
        }
        interface
    }

    fn wide(path: &std::ffi::OsStr) -> Vec<u16> {
        let mut units: Vec<u16> = path.encode_wide().collect();
        units.push(0);
        units
    }

    pub(super) fn mount_serving(
        library: &Path,
        mount_point: &Path,
        backend: crate::ops::DynOps,
        volume: crate::abi::VolumeInfo,
        capacity: Option<crate::callbacks::CapacitySource>,
        options: &super::MountOptions,
        serve: impl FnOnce(&super::Mounted) -> Result<(), String>,
    ) -> Result<super::MountReport, LoadError> {
        // All disk, network and Mount Manager volumes share the daemon's ACL.
        let private = crate::manager::private_descriptor().map_err(|e| LoadError::LoadFailed {
            path: mount_point.to_owned(), last_error: e.raw_os_error().unwrap_or(5) as u32,
        })?;
        let recycle_bin = options.mount_manager.then(crate::manager::RecycleBinSecurity::current)
            .transpose().map_err(|e| LoadError::LoadFailed {
                path: mount_point.to_owned(), last_error: e.raw_os_error().unwrap_or(5) as u32,
            })?;
        let file_info_timeout_ms = options.file_info_timeout_ms;
        let module_path = wide(library.as_os_str());
        // SAFETY: `module_path` is NUL-terminated and outlives the call.
        let module = unsafe { LoadLibraryW(module_path.as_ptr()) };
        if module.is_null() {
            let last_error = unsafe { GetLastError() };
            return Err(LoadError::LoadFailed {
                path: library.to_path_buf(),
                last_error,
            });
        }

        let resolve = |name: &str| -> Result<*const c_void, LoadError> {
            let mut narrow: Vec<u8> = name.as_bytes().to_vec();
            narrow.push(0);
            // SAFETY: both pointers are valid for the call.
            let address = unsafe { GetProcAddress(module, narrow.as_ptr()) };
            if address.is_null() {
                return Err(LoadError::MissingExport {
                    name: name.to_owned(),
                });
            }
            Ok(address)
        };

        // A missing export is reported before anything is created, so a version problem never looks like a mount problem.
        let result = (|| -> Result<super::MountReport, LoadError> {
            let create_address = resolve("FspFileSystemCreate")?;
            let set_mount_address = resolve("FspFileSystemSetMountPoint")?;
            let start_address = resolve("FspFileSystemStartDispatcher")?;
            let stop_address = resolve("FspFileSystemStopDispatcher")?;
            let delete_address = resolve("FspFileSystemDelete")?;
            // Optional on purpose: a build without this export must still be able to mount, so its absence only costs us the
            // observation, not the function.
            let dispatcher_result_address = resolve("FspFileSystemGetDispatcherResultF").ok();
            let remove_mount_address = resolve("FspFileSystemRemoveMountPoint").ok();

            // SAFETY: each address came from this module's export table and the signatures are the SDK's.
            let (create, set_mount_point, start, stop, delete) = unsafe {
                (
                    std::mem::transmute::<*const c_void, CreateFn>(create_address),
                    std::mem::transmute::<*const c_void, SetMountPointFn>(set_mount_address),
                    std::mem::transmute::<*const c_void, StartFn>(start_address),
                    std::mem::transmute::<*const c_void, StopFn>(stop_address),
                    std::mem::transmute::<*const c_void, DeleteFn>(delete_address),
                )
            };

            let mut params = VolumeParams::zeroed();
            params.set_version_size();
            params.set_sector_size(4096);
            params.set_sectors_per_allocation_unit(1);
            params.set_max_component_length(255);
            params.set_name_flags();
            if backend.read_only_volume() {
                params.set_read_only_volume();
            }
            if backend.managed_links() {
                params.set_flush_and_purge_on_cleanup();
            }
            if options.post_cleanup_when_modified_only {
                // Skip synchronous `IRP_MJ_CLEANUP` user-mode round trips on read-only handles
                // (high-throughput read/pack mounts). Note: read-only handles stay tracked until
                // `IRP_MJ_CLOSE` (or `umount --force`).
                params.set_post_cleanup_when_modified_only();
            }
            params.set_pass_query_directory_file_name();
            params.set_supports_posix_unlink_rename();
            params.set_file_info_timeout(file_info_timeout_ms);
            if file_info_timeout_ms == u32::MAX {
                // `FileInfoTimeout == INFINITE (-1)` enables full Windows NTOS Cache Manager
                // persistent file-data caching. Keep `DirInfoTimeout` / `VolumeInfoTimeout`
                // finite (5s) so store-level `dedupfs cp` entries remain visible promptly.
                params.set_dir_info_timeout(5_000);
                params.set_volume_info_timeout(5_000);
                params.set_security_timeout(60_000);
            } else if file_info_timeout_ms > 0 {
                // V1 per-class kernel timeouts (`Version == 504`): enable kernel DirInfo caching,
                // VolumeInfo caching, and long-lived Security caching (our volume SDDL is static).
                params.set_dir_info_timeout(file_info_timeout_ms);
                params.set_volume_info_timeout(file_info_timeout_ms);
                params.set_security_timeout(file_info_timeout_ms.max(60_000));
            }
            // **A directory mount has no name of its own**, unlike a drive letter, so the volume must carry one. Applied only for
            // that shape: a drive-letter volume should not advertise a UNC prefix it will never be reached by.
            // **No `Prefix` for a directory mount.** It is the UNC form (`\server\share`); a volume whose name looks like a
            // network share is refused as a junction target (`mount.c`: `VolumeName` with three or more backslashes ⇒
            // `STATUS_NETWORK_ACCESS_DENIED`). The accessor stays, the call does not: one variable at a time.
            // **The table must outlive the file system.** `FspFileSystemCreate` takes a pointer to the interface and — like
            // most C libraries — keeps it rather than copying it; a table owned by this stack frame would be dangling the
            // moment `create` returns, and a dangling table reads as "every slot is None", which WinFsp reports as
            // `ERROR_INVALID_FUNCTION` with **no callback ever invoked**.
            //
            // Leaked deliberately: this mount's lifetime is the process's (one adapter per process, see `callbacks`), and a
            // `Box::leak` is the honest way to say "this table is not owned by a scope".
            if let Some(prefix) = options.unc_prefix.as_deref() {
                params.set_prefix(prefix);
            }
            let mut table = interface_with_callbacks();
            let resolver = if backend.supports_reparse() {
                let addr = resolve("FspFileSystemResolveReparsePoints")?;
                params.set_reparse_points();
                crate::reparse::register(&mut table);
                // SAFETY: signature from the WinFsp SDK. Dispatch stops before FreeLibrary.
                Some(crate::reparse::Resolver {
                    resolve: unsafe { std::mem::transmute::<*const c_void, crate::reparse::ResolveFn>(addr) },
                    network: options.unc_prefix.is_some(),
                })
            } else {
                None
            };
            let interface: &'static FileSystemInterface = Box::leak(Box::new(table));

            let device_name = if options.unc_prefix.is_some() {
                super::NET_DEVICE
            } else {
                super::DISK_DEVICE
            };
            let device = wide(std::ffi::OsStr::new(device_name));
            let mut file_system: *mut c_void = std::ptr::null_mut();
            // The log handle is process-wide, so it is set up **before** create or the first traces are lost.
            let debug_log = std::env::var_os("LAYER_FS_DEBUG_LOG")
                .map(std::path::PathBuf::from)
                .and_then(|path: std::path::PathBuf| crate::debuglog::open(path.as_path()));
            eprintln!(
                "interface table: filled at {:p}, passed at {:p}, equal = {}",
                interface,
                interface,
                std::ptr::eq(interface, interface)
            );
            let create_status = create(device.as_ptr(), &params, interface, &mut file_system);
            if create_status != 0 || file_system.is_null() {
                return Ok(super::MountReport {
                    create: create_status,
                    mount: 0,
                    start: 0,
                    unmount: 0,
                    dispatcher_result: 0,
                    probe_hits: 0,
                    released_after_delete: true,
                    looked_like_a_mount: false,
                });
            }

            if let Some(log) = debug_log {
                crate::debuglog::attach(log, module, file_system);
            }

            // **Register right after `create`** — that is the first moment the pointer exists, and a callback can arrive as soon
            // as the dispatcher starts. The backend comes from the caller (the real one in production, a fixture in tests): the
            // bridge that used to synthesise one from process-wide closures is gone — that is what "the bridge dies here" meant.
            let mut mounted_adapter = crate::DynAdapter::with_config(
                backend,
                crate::adapter::AdapterConfig {
                    volume: Some(volume),
                    capacity,
                    ..crate::adapter::AdapterConfig::default()
                },
            );
            mounted_adapter.resolver = resolver;
            mounted_adapter.private_descriptor = Some(private);
            mounted_adapter.recycle_bin = recycle_bin;
            if std::env::var("DEDUPFS_TRACE_IO").as_deref() == Ok("1") {
                let address = resolve("FspFileSystemGetOperationContext").ok();
                // SAFETY: from this dispatcher DLL, only used in its live callbacks.
                mounted_adapter.trace = Some(Box::new(unsafe { crate::trace::Trace::new(address) }));
            }
            let mounted_adapter = std::sync::Arc::new(mounted_adapter);
            let key = file_system as usize;
            crate::registry::mounts().insert(key, std::sync::Arc::clone(&mounted_adapter));

            let mut registration = None;
            let mount_status = if options.mount_manager {
                // SAFETY: file_system is live from create through delete below.
                match unsafe { crate::manager::Registration::start(file_system, mount_point) } {
                    Ok(guard) => {
                        registration = Some(guard);
                        0
                    }
                    Err(e) => e.raw_os_error().unwrap_or(1),
                }
            } else if options.no_mount_point {
                0
            } else {
                let mount_path = wide(mount_point.as_os_str());
                set_mount_point(file_system, mount_path.as_ptr())
            };
            // Explicit multi-thread dispatcher count (4..=16 based on CPU cores) so concurrent
            // VS Code / Unity / Explorer I/O does not queue behind 2 threads.
            let dispatcher_threads = std::thread::available_parallelism()
                .map(|n| n.get().clamp(4, 16) as u32)
                .unwrap_or(8);
            let start_status = if mount_status == 0 {
                start(file_system, dispatcher_threads)
            } else {
                0
            };
            let started = mount_status == 0 && start_status == 0;

            // Observe **while mounted**: this is the only window in which the OS can see the file system.
            let looked_like_a_mount = started
                && serve(&super::Mounted {
                    path: mount_point.to_path_buf(),
                    adapter: mounted_adapter,
                })
                .is_ok();
            let dispatcher_result = if let Some(address) = dispatcher_result_address.filter(|_| started) {
                // SAFETY: the address came from this module's export table; the signature is the SDK's.
                let read: DispatcherResultFn = unsafe { std::mem::transmute(address) };
                let mut value: i32 = 0;
                read(file_system, &mut value);
                value
            } else {
                0
            };

            let unmount_status = if let Some(guard) = registration {
                guard.detach()
            } else if mount_status != 0 || options.no_mount_point {
                0
            } else if let Some(address) = remove_mount_address {
                // SAFETY: `FspFileSystemRemoveMountPoint` cleanly detaches drive letters and directory mounts.
                let remove_mount: RemoveMountPointFn = unsafe { std::mem::transmute(address) };
                remove_mount(file_system);
                0
            } else {
                set_mount_point(file_system, std::ptr::null())
            };
            if started {
                stop(file_system);
            }
            if let Some(adapter) = crate::registry::mounts().get(key) {
                if let Some(trace) = &adapter.trace {
                    trace.dump();
                }
            }
            // Unregister **after `stop` and before `delete`**: a callback arriving after the stop must find no mount, and the
            // assertion below is what makes "cannot dangle" checkable rather than a comment (351).
            crate::registry::mounts().remove(key);
            delete(file_system);
            assert!(
                !crate::registry::mounts().contains(key),
                "after `delete` the registry must not answer for that pointer"
            );
            // The context table is process-wide, so teardown is where its residue is bounded: whatever this mount left behind is dropped here,
            // instead of being inherited by the next mount.
            crate::callbacks::clear_contexts();
            if let Some(log) = debug_log {
                // Close **before** anyone reads the file, or the tail is still buffered.
                crate::debuglog::close(log);
            }
            // The hard evidence, read back from the OS: is the mount point gone? A status code alone does not say.
            let was_drive = {
                let text = mount_point.to_string_lossy();
                text.len() == 2 && text.ends_with(':')
            };
            let released_after_delete = if was_drive {
                !drive_letter_present(mount_point)
            } else {
                // A directory mount point is not a drive; "absent" would be the wrong question there.
                true
            };

            Ok(super::MountReport {
                create: create_status,
                mount: mount_status,
                start: start_status,
                unmount: unmount_status,
                dispatcher_result,
                probe_hits: PROBE_HITS.load(std::sync::atomic::Ordering::Relaxed),
                released_after_delete,
                looked_like_a_mount,
            })
        })();

        // SAFETY: paired with the successful load, on every path.
        unsafe { FreeLibrary(module) };
        result
    }
}

#[cfg(not(windows))]
mod platform {
    use std::path::Path;

    use crate::loader::LoadError;

    pub(super) fn drive_present(_path: &Path) -> Option<bool> {
        None
    }

    pub(super) fn mount_read_only(
        library: &Path,
        _mount_point: &Path,
        _backend: crate::ops::DynOps,
        _volume: crate::abi::VolumeInfo,
        _probe: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<super::MountReport, LoadError> {
        Err(LoadError::LoadFailed {
            path: library.to_path_buf(),
            last_error: 0,
        })
    }
}
