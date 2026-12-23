//! `fs-dedup`: streamlined multi-workspace deduplicating WinFsp filesystem for large
//! Unity repositories (`FastCDC-256K` + `Zstd-1`/`LZ4` external 128 MiB packs + lightweight
//! SQLite metadata + NTFS sparse-file CoW overlay + background cold-file dedup).

pub mod backend;
pub mod chunker;
pub mod copy;
pub mod error;
pub mod filter;
mod io_profile;
pub mod links;
pub mod meta;
pub mod migrate;
pub mod mount;
pub use fs_winfsp::loader::default_library as winfsp_library;
#[cfg(windows)]
pub use fs_winfsp::manager::run_helper_if_requested;
pub mod overlay;
pub mod pack;
pub mod parallel_io;
mod reparse;
pub mod resident;
pub mod scrub;
pub mod slab;
mod import_monitor;
pub use import_monitor::{ImportControl, Pipeline};
pub mod store;

pub use backend::{DedupWorkspaceBackend, RemoveSummary};
pub use chunker::Codec;
pub use copy::{CopyOptions, CopySummary};
pub use error::{Error, Result};
pub use filter::{UNITY_IMPORT_EXCLUDE_PRESET, UNITY_NO_DEDUP_PRESET};
pub use meta::{StoreConfig, StoreStats, WorkspaceInfo, DEFAULT_WORKSPACE};
pub use mount::{
    list_active_mounts, live_rm, mount_log_paths, request_umount, run_mount, spawn_daemon_mount,
    spawn_daemon_mount_with_exe, store_mount_logs, ActiveMountInfo, MountOptions,
};
pub use pack::{DEFAULT_CACHE_BYTES, DEFAULT_PACK_TARGET_BYTES};
pub use store::{
    DedupStore, DedupSummary, FsckSummary, GcSummary, ImportProgress, ImportSummary, StoreDirEntry,
    SubtreeSummary,
};
