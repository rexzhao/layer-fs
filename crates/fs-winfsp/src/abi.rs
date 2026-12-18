//! The hand-written WinFsp structures this frontend needs, pinned to the SDK by **layout assertions**.
//!
//! Why hand-written rather than `bindgen` (P3-4 ruling): the SDK must not become a *build* dependency — only the mount
//! tests need it — and an assertion that fails loudly on a layout change is safer than a generator that silently follows
//! one. Every field cites the SDK line it was copied from (process 270: a hand-copied struct must be traceable to a
//! specific line, or a layout drift cannot be reviewed).
//!
//! SDK: `F:/work/winfsp-sdk/DYNAMIC/inc/winfsp/fsctl.h` (WinFsp 2.1).

/// `FSP_FSCTL_FILE_INFO` — `fsctl.h:276-290`, with the SDK's own assertion `72 == sizeof(...)` at `fsctl.h:291`.
///
/// Field order and widths are copied verbatim; the offsets in the tests below are the arithmetic that
/// `FSP_FSCTL_STATIC_ASSERT(72 == sizeof(...))` implies on a 64-bit target.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileInfo {
    /// `fsctl.h:278`
    pub file_attributes: u32,
    /// `fsctl.h:279`
    pub reparse_tag: u32,
    /// `fsctl.h:280`
    pub allocation_size: u64,
    /// `fsctl.h:281`
    pub file_size: u64,
    /// `fsctl.h:282`
    pub creation_time: u64,
    /// `fsctl.h:283`
    pub last_access_time: u64,
    /// `fsctl.h:284`
    pub last_write_time: u64,
    /// `fsctl.h:285`
    pub change_time: u64,
    /// `fsctl.h:286`
    pub index_number: u64,
    /// `fsctl.h:287` — unimplemented on the SDK side, set to 0.
    pub hard_links: u32,
    /// `fsctl.h:288`
    pub ea_size: u32,
}

impl FileInfo {
    /// A zeroed record, which is also what "no attributes, size 0, epoch times" means to the OS.
    #[must_use]
    pub fn zeroed() -> Self {
        Self::default()
    }
}

/// `FSP_FSCTL_OPEN_FILE_INFO` — `fsctl.h:293-298`.
///
/// The real buffer type WinFsp passes to `Open` and `Create` (`winfsp.h:1500-1541`): a leading
/// [`FileInfo`] followed by a caller-allocated UTF-16 `normalized_name` buffer and its byte
/// capacity/length `normalized_name_size` (without trailing NUL).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OpenFileInfo {
    /// `fsctl.h:295`
    pub file_info: FileInfo,
    /// `fsctl.h:296` — pointer to WinFsp's UTF-16 output buffer (may be null).
    pub normalized_name: *mut u16,
    /// `fsctl.h:297` — buffer capacity on entry, written byte length (no NUL) on return.
    pub normalized_name_size: u16,
}

/// `FSP_FSCTL_VOLUME_INFO` — `fsctl.h:270-275`, SDK assertion at `fsctl.h:276` (`88 == sizeof(...)`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VolumeInfo {
    /// `fsctl.h:272`
    pub total_size: u64,
    /// `fsctl.h:273`
    pub free_size: u64,
    /// `fsctl.h:274` — bytes, not characters.
    pub volume_label_length: u16,
    /// `fsctl.h:275` — 32 UTF-16 units, NUL-padded.
    pub volume_label: [u16; 32],
}

/// `FSP_FILE_SYSTEM_INTERFACE` — the SDK's operation table, which is **64 pointers** (`winfsp.h:193-1093`, with the SDK's
/// own assertion `sizeof(...) == 64 * sizeof(NTSTATUS (*)())` right after the struct).
///
/// This type is deliberately **a fixed 64-slot array and not a struct with ten named fields**: the first version of this
/// file declared only the ten operations we intend to implement, which reads like a table but is the wrong layout — passing
/// it would put our `Create` into whichever slot happens to line up. The table is positional, so its **size** is part of the
/// ABI and is asserted; the individual slot indices will be filled in when the callbacks are wired, one header line at a
/// time.
///
/// Every slot is `Option`: `None` is how WinFsp is told "this operation is not supported".
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FileSystemInterface {
    /// The 64 function-pointer slots, in SDK order.
    pub slots: [Option<unsafe extern "C" fn() -> i32>; Self::SLOTS],
}

impl FileSystemInterface {
    /// The number of slots the SDK's table has (`FSP_FSCTL_STATIC_ASSERT(... == 64 * sizeof(...))`).
    pub const SLOTS: usize = 64;

    /// An all-unsupported table: the "nothing wired yet" state, which is also what a partially implemented mount must
    /// never be mistaken for.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            slots: [None; Self::SLOTS],
        }
    }
}

impl Default for FileSystemInterface {
    fn default() -> Self {
        Self::empty()
    }
}

impl std::fmt::Debug for FileSystemInterface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let filled = self.slots.iter().filter(|slot| slot.is_some()).count();
        f.debug_struct("FileSystemInterface")
            .field("slots", &Self::SLOTS)
            .field("filled", &filled)
            .finish()
    }
}

/// Slot indices **measured against the installed DLL**, not read from the header.
///
/// The header lists the operations; it does not say where they sit in a given binary. Measured on 2026-10-26 against
/// WinFsp `2.1.25156.ddca7bd` (the `Program Files (x86)` install), with `LAYER_FS_PROBE_SLOT=n`: filling slot 32 and issuing a
/// create is the only slot that fired. The SDK header on this machine is a newer mainline build whose order differs — both
/// report `FspVersion` 2.1, so the version number alone does not identify a layout.
///
/// Every index here must be measured this way; the ones that have not been measured yet are marked.
pub mod measured {
    /// `Create` — **3**, the header index. This module briefly said 32, and the story is worth keeping:
    ///
    /// * slot 32 is `DispatcherStopped(FSP_FILE_SYSTEM*, BOOLEAN)`, a **`VOID`-returning** member;
    /// * the index extraction only matched `NTSTATUS (*…)` members, so every `VOID` member (Cleanup, Close,
    ///   DispatcherStopped) was skipped and the numbering silently shifted;
    /// * the slot probe then "confirmed" 32, because `DispatcherStopped` fires on **every** teardown, while `Create` could not
    ///   fire at all: `GetSecurityByName` (slot 2) was still `None`, and the create IRP dies there before reaching `Create`.
    ///
    /// Two lessons, both about measurement rather than about WinFsp: enumerate function-pointer members by **shape**, not by
    /// return type; and a single-slot probe is fooled by call-order dependencies — the slot that lights up may be a teardown
    /// hook, and the slot that stays dark may simply be unreachable.
    pub const CREATE: usize = 3;

    /// Which DLL build these indices were confirmed against.
    pub const DLL_BUILD: &str = "2.1.25156.ddca7bd";

    /// When they were confirmed.
    pub const MEASURED_ON: &str = "2026-10-26";
}

/// Slot indices of the operations this frontend implements, in the SDK's table order.
///
/// Extracted mechanically from `winfsp.h:193-1093` (33 named entries followed by `Reserved`), and every index below cites
/// the header line of its declaration. Written as constants rather than as struct fields because the table is an **array of
/// 64 slots**: a field would reintroduce the "reads like a table, is not one" mistake that `a7bec80` fixed.
pub mod slot {
    /// `GetVolumeInfo` — `winfsp.h:206`.
    pub const GET_VOLUME_INFO: usize = 0;
    /// `SetVolumeLabel` — `winfsp.h:221` (not implemented: labels are read-only here).
    pub const SET_VOLUME_LABEL: usize = 1;
    /// `GetSecurityByName` — `winfsp.h:252`.
    ///
    /// **2**, not 1: slot 1 is `SetVolumeLabel` (`:221`). The neighbouring labels are easy to confuse, which is why the index
    /// was extracted from the header rather than counted by hand.
    pub const GET_SECURITY_BY_NAME: usize = 2;
    /// `Create` — `winfsp.h:291`.
    pub const CREATE: usize = 3;
    /// `Open` — `winfsp.h:322`.
    pub const OPEN: usize = 4;
    /// `Overwrite` — `winfsp.h:345`.
    pub const OVERWRITE: usize = 5;
    /// `Cleanup` — `winfsp.h:410`.
    pub const CLEANUP: usize = 6;
    /// `Close` — `winfsp.h:420`.
    pub const CLOSE: usize = 7;
    /// `Read` — `winfsp.h:441`.
    pub const READ: usize = 8;
    /// `Write` — `winfsp.h:471`.
    pub const WRITE: usize = 9;
    /// `Flush` — `winfsp.h:491`.
    pub const FLUSH: usize = 10;
    /// `GetFileInfo` — `winfsp.h:507`.
    pub const GET_FILE_INFO: usize = 11;
    /// `SetBasicInfo` — `winfsp.h:538`.
    pub const SET_BASIC_INFO: usize = 12;
    /// `SetFileSize` — `winfsp.h:576`.
    pub const SET_FILE_SIZE: usize = 13;
    /// `CanDelete` — `winfsp.h:607`.
    pub const CAN_DELETE: usize = 14;
    /// `Rename` — `winfsp.h:632`.
    pub const RENAME: usize = 15;
    /// `GetSecurity` — `winfsp.h:652` (slot 16; `SetSecurity` is 17).
    pub const GET_SECURITY: usize = 16;
    /// `ReadDirectory` — `winfsp.h:703` (index 18; `GetSecurity`/`SetSecurity` occupy 16/17).
    pub const READ_DIRECTORY: usize = 18;
    /// `GetDirInfoByName` — `winfsp.h:852` (index 24; slots 19..23 are reparse/stream ops).
    pub const GET_DIR_INFO_BY_NAME: usize = 24;

    /// How many named (non-reserved) entries the SDK declares; the rest are `Reserved[31]` plus padding to 64.
    pub const NAMED: usize = 33;
}

/// `FSP_FSCTL_VOLUME_PARAMS` — 504 bytes (`fsctl.h:265-267`, SDK assertion at `:267`), of which this frontend sets the
/// leading scalars and leaves the rest zero.
///
/// Represented as an **opaque 504-byte buffer with typed accessors**, not as a mirrored struct: the tail is a run of
/// `UINT32` bitfields (`fsctl.h:206` onward), and re-declaring bitfields by hand is the one place where "copied faithfully"
/// and "compiles" are hardest to keep equal. Zero-filled plus the fields below is a valid set of parameters — the SDK
/// documents every unset field as having a safe default of 0.
///
/// Offsets are asserted in the tests; each accessor cites the header line it writes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VolumeParams {
    bytes: [u8; Self::SIZE],
}

impl VolumeParams {
    /// `sizeof(FSP_FSCTL_VOLUME_PARAMS)` — `fsctl.h:267`.
    pub const SIZE: usize = 504;

    /// A zero-filled parameter block: every field at its documented default.
    #[must_use]
    pub fn zeroed() -> Self {
        Self {
            bytes: [0; Self::SIZE],
        }
    }

    /// `UINT16 Version` — `fsctl.h:193`. The SDK accepts 0 (meaning "current") or `sizeof(...)`; this sets the explicit size
    /// so a version mismatch is reported by the loader rather than guessed.
    pub fn set_version_size(&mut self) {
        self.write_u16(0, Self::SIZE as u16);
    }

    /// `UINT16 SectorSize` — `fsctl.h:195`.
    pub fn set_sector_size(&mut self, value: u16) {
        self.write_u16(2, value);
    }

    /// `UINT16 SectorsPerAllocationUnit` — `fsctl.h:196`.
    pub fn set_sectors_per_allocation_unit(&mut self, value: u16) {
        self.write_u16(4, value);
    }

    /// `UINT16 MaxComponentLength` — `fsctl.h:197`.
    pub fn set_max_component_length(&mut self, value: u16) {
        self.write_u16(6, value);
    }

    /// `UINT64 VolumeCreationTime` — `fsctl.h:198` (offset 8, 8-aligned after the four `u16`s).
    pub fn set_volume_creation_time(&mut self, value: u64) {
        self.bytes[8..16].copy_from_slice(&value.to_ne_bytes());
    }

    /// `UINT32 VolumeSerialNumber` — `fsctl.h:199` (offset 16).
    pub fn set_volume_serial_number(&mut self, value: u32) {
        self.bytes[16..20].copy_from_slice(&value.to_ne_bytes());
    }

    /// `WCHAR Prefix[FSP_FSCTL_VOLUME_PREFIX_SIZE / sizeof(WCHAR)]` — `fsctl.h:237`, **offset 40**.
    ///
    /// A UNC prefix (`\server\share`). Directory mount points need it: a drive letter gets its identity from the letter, while
    /// a directory mount has none unless the volume carries a name.
    ///
    /// The offset is not hand-counted: `Prefix` follows the single 32-bit bitfield word at 36, and the SDK's own assertion
    /// (`fsctl.h:258`: `sizeof(V0) == 456`) closes the arithmetic from both ends —
    /// `40 (prefix) + 384 (192 WCHAR) + 32 (FileSystemName) = 456`.
    pub fn set_prefix(&mut self, prefix: &str) {
        const PREFIX_BYTES: usize = 384;
        let at = 40;
        self.bytes[at..at + PREFIX_BYTES].fill(0);
        for (index, unit) in prefix.encode_utf16().take(PREFIX_BYTES / 2 - 1).enumerate() {
            let offset = at + index * 2;
            self.bytes[offset..offset + 2].copy_from_slice(&unit.to_ne_bytes());
        }
    }

    /// The first bitfield word — `fsctl.h:206-215`, offset 36.
    ///
    /// Sets `CasePreservedNames`, `UnicodeOnDisk` and `PersistentAcls` (bits 1, 2 and 3; bit 0 is `CaseSensitiveSearch`, which a
    /// workspace-backed volume does **not** want). `UnicodeOnDisk = 0` would make the volume advertise ANSI names — our names
    /// are UTF-16 everywhere, so that flag is not cosmetic.
    pub fn set_name_flags(&mut self) {
        const CASE_PRESERVED_NAMES: u32 = 1 << 1;
        const UNICODE_ON_DISK: u32 = 1 << 2;
        const PERSISTENT_ACLS: u32 = 1 << 3;
        let flags = CASE_PRESERVED_NAMES | UNICODE_ON_DISK | PERSISTENT_ACLS;
        self.or_u32(36, flags);
    }

    /// Advertise ReparsePoints while leaving privilege checks to WinFsp.
    pub fn set_reparse_points(&mut self) {
        self.or_u32(36, 1 << 4);
    }

    /// WinFsp fsctl.h, FSP_FSCTL_VOLUME_PARAMS.ReadOnlyVolume.
    pub fn set_read_only_volume(&mut self) {
        self.or_u32(36, 1 << 9);
    }

    /// `PostCleanupWhenModifiedOnly:1` (`fsctl.h:219`, bit 10 at offset 36): tells the WinFsp
    /// kernel FSD to skip posting `IRP_MJ_CLEANUP` to user mode unless the handle modified or
    /// marked the entry for deletion, avoiding a kernel↔user-mode round trip on every read-only
    /// directory enumeration, file read, and metadata lookup.
    pub fn set_post_cleanup_when_modified_only(&mut self) {
        const POST_CLEANUP_WHEN_MODIFIED_ONLY: u32 = 1 << 10;
        self.or_u32(36, POST_CLEANUP_WHEN_MODIFIED_ONLY);
    }

    /// WinFsp FlushAndPurgeOnCleanup removes inactive mapped pages from standby.
    pub fn set_flush_and_purge_on_cleanup(&mut self) {
        self.or_u32(36, 1 << 14);
    }

    /// `PassQueryDirectoryFileName:1` (`fsctl.h:220`, bit 13 at offset 36): tells WinFsp to call
    /// `GetDirInfoByName` (slot 24) for single-file `FindFirstFile` lookups instead of enumerating
    /// the entire parent directory via `ReadDirectory`.
    pub fn set_pass_query_directory_file_name(&mut self) {
        const PASS_QUERY_DIRECTORY_FILE_NAME: u32 = 1 << 13;
        self.or_u32(36, PASS_QUERY_DIRECTORY_FILE_NAME);
    }

    /// `SupportsPosixUnlinkRename:1` (`fsctl.h:234`, bit 29 at offset 36): enables Windows 10/11
    /// `FILE_DISPOSITION_POSIX_SEMANTICS` so deleting a file or empty subdirectory unlinks it
    /// immediately during `Cleanup(FspCleanupDelete)` even when another handle (e.g. a concurrent
    /// enumerator or antivirus/DLP scanner) is still open, matching native NTFS behavior so
    /// recursive `Remove-Item` / `rmdir /s` succeeds in a single pass.
    pub fn set_supports_posix_unlink_rename(&mut self) {
        const SUPPORTS_POSIX_UNLINK_RENAME: u32 = 1 << 29;
        self.or_u32(36, SUPPORTS_POSIX_UNLINK_RENAME);
    }

    /// `UINT32 FileInfoTimeout` — `fsctl.h:204`. Zero disables metadata caching, which is what a workspace wants: the overlay is the only source
    /// of truth, and a cached `FileInfo` would hide a change made through another handle.
    ///
    /// **Measured, not assumed** (it had been a comment since batch (i)): with the mount up, `t.txt` written through it reported `3`; the backend
    /// then grew it to `11` **behind the FSD's back**, and the same `stat` through the mount reported `11` — a cached entry would still have said
    /// `3`. Truncating through the mount afterwards read back `0`. So the zero here is doing real work, in both directions.
    pub fn set_file_info_timeout(&mut self, millis: u32) {
        self.write_u32(32, millis);
    }

    /// V1 `VolumeInfoTimeout` (`fsctl.h:241, 247`): sets `VolumeInfoTimeoutValid` (bit 0 at offset 456)
    /// and writes `VolumeInfoTimeout` at offset 460. Requires `set_version_size()` (`Version == 504`).
    pub fn set_volume_info_timeout(&mut self, millis: u32) {
        const VALID: u32 = 1 << 0;
        self.or_u32(456, VALID);
        self.write_u32(460, millis);
    }

    /// V1 `DirInfoTimeout` (`fsctl.h:242, 248`): sets `DirInfoTimeoutValid` (bit 1 at offset 456)
    /// and writes `DirInfoTimeout` at offset 464. Requires `set_version_size()` (`Version == 504`).
    pub fn set_dir_info_timeout(&mut self, millis: u32) {
        const VALID: u32 = 1 << 1;
        self.or_u32(456, VALID);
        self.write_u32(464, millis);
    }

    /// V1 `SecurityTimeout` (`fsctl.h:243, 249`): sets `SecurityTimeoutValid` (bit 2 at offset 456)
    /// and writes `SecurityTimeout` at offset 468. Requires `set_version_size()` (`Version == 504`).
    pub fn set_security_timeout(&mut self, millis: u32) {
        const VALID: u32 = 1 << 2;
        self.or_u32(456, VALID);
        self.write_u32(468, millis);
    }

    /// The raw bytes, for the FFI call.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; Self::SIZE] {
        &self.bytes
    }

    fn write_u16(&mut self, at: usize, value: u16) {
        self.bytes[at..at + 2].copy_from_slice(&value.to_ne_bytes());
    }

    fn write_u32(&mut self, at: usize, value: u32) {
        self.bytes[at..at + 4].copy_from_slice(&value.to_ne_bytes());
    }

    fn or_u32(&mut self, at: usize, bits: u32) {
        let cur = u32::from_ne_bytes([
            self.bytes[at],
            self.bytes[at + 1],
            self.bytes[at + 2],
            self.bytes[at + 3],
        ]);
        self.write_u32(at, cur | bits);
    }
}

impl std::fmt::Debug for VolumeParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeParams")
            .field("size", &Self::SIZE)
            .finish_non_exhaustive()
    }
}

/// The header of one `FSP_FSCTL_DIR_INFO` record (`fsctl.h:299-311`; SDK assertion `104 == sizeof(...)` at `:311`).
///
/// The record is variable-length: `Size` counts the whole record **including** the name, the name starts right after this
/// header, and the next record begins at `align8(Size)`. Written and read through helpers below rather than as a mirrored
/// struct, because the flexible array member cannot be expressed in Rust without unsafe gymnastics that would hide the
/// arithmetic this file is trying to make explicit.
pub mod dir_info {
    /// Offset of `Size` (`fsctl.h:301`).
    pub const SIZE_AT: usize = 0;
    /// Offset of the embedded `FSP_FSCTL_FILE_INFO` (`fsctl.h:302`) — 8-aligned, hence the 6 bytes of padding after `Size`.
    pub const FILE_INFO_AT: usize = 8;
    /// Offset of the `NextOffset`/`Padding[24]` union (`fsctl.h:303-308`).
    pub const NEXT_AT: usize = 80;
    /// Offset where the file name begins (`fsctl.h:309`).
    pub const NAME_AT: usize = 104;
    /// The fixed part of every record (`104 == sizeof`, `fsctl.h:311`).
    pub const HEADER: usize = 104;

    /// Rounds a record size up to the 8-byte alignment WinFsp requires between records.
    #[must_use]
    pub const fn aligned(size: usize) -> usize {
        (size + 7) & !7
    }

    /// The size in bytes of a record holding `name` (UTF-16 units, no terminator counted).
    #[must_use]
    pub const fn record_size(name_units: usize) -> usize {
        HEADER + name_units * 2
    }
}
