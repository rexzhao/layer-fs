//! Live Windows WinFsp mount with background periodic cold-file deduplication and
//! clean remote `umount [--force]` / `dedup` control via Windows named pipe.

use crate::backend::{DedupWorkspaceBackend, RemoveProgress};
use crate::copy::CopyProgress;
use crate::resident::{MetaMode, ResidentStats};
use crate::error::{Error, Result};
use crate::store::DedupStore;
use fs_winfsp::abi::VolumeInfo;
use fs_winfsp::loader::default_library;
use fs_winfsp::manager::manager_point;
use fs_winfsp::mounted::{mount_serving_with_options, MountOptions as WinFspMountOptions};
use fs_winfsp::ops::DynOps;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Options for mounting a workspace via WinFsp.
#[derive(Clone, Debug)]
pub struct MountOptions {
    pub meta_mode: MetaMode,
    pub auto_gc: Option<bool>,
    pub cache_bytes: usize,
    /// Seconds between background cold-file dedup sweeps (`0` disables background dedup).
    pub dedup_interval_secs: u64,
    /// Minimum idle time in seconds before a closed overlay file is eligible for background dedup.
    pub dedup_idle_secs: u64,
    /// WinFsp kernel `FileInfoTimeout` in milliseconds (`5000` default for read-write workspaces so
    /// delayed cache writes do not outlive deleted temp files; use `u32::MAX` (`infinite`) / `--fast-read`
    /// for read-heavy mounts to enable persistent NTOS Cache Manager caching).
    pub info_timeout_ms: u32,
    /// Explicit opt-in only. Fast read needs Cleanup on read-only handles so cached
    /// file objects waiting for Close do not count as active users during unmount.
    pub post_cleanup_when_modified_only: bool,
    /// Mount via `WinFsp.Net` (UNC/MUP provider) so Win32 `GetFinalPathNameByHandleW(VOLUME_NAME_DOS)`
    /// — used by `git-lfs`, C++ `std::filesystem::relative`, Go `filepath.EvalSymlinks`, Rust
    /// `std::fs::canonicalize`, etc. — succeeds without `ERROR_UNRECOGNIZED_VOLUME` (1005).
    pub net: bool,
    /// Register a local drive or directory with Windows Mount Manager.
    pub mount_manager: bool,
    /// Explicit UNC prefix (e.g. `\dedupfs\BossLove_Client` or `\\dedupfs\BossLove_Client`). Implies `net = true`.
    pub unc_prefix: Option<String>,
}

impl MountOptions {
    fn auto_gc_enabled(&self) -> bool {
        self.auto_gc.unwrap_or(self.meta_mode == MetaMode::Resident)
    }

    /// Keep the user-facing path as the registry, log and unmount key.
    pub fn checked_point(&self, point: &Path) -> Result<PathBuf> {
        let text = point.to_string_lossy().replace('/', "\\");
        if text.starts_with(r"\\.\") || text.starts_with(r"\\?\") {
            return Err(Error::Other("use a normal drive or directory with --mount-manager, not a device path".into()));
        }
        if !self.mount_manager {
            return Ok(point.to_owned());
        }
        if self.net || self.unc_prefix.is_some() || is_unc_mount(point) {
            return Err(Error::Other("--mount-manager cannot be combined with --net, --unc or a UNC path".into()));
        }
        manager_point(&text).map_err(Error::Other)
    }

    /// An implicit workspace can require a write even before the daemon starts.
    pub fn ensure_workspace(&self, root: &Path) -> Result<String> {
        DedupStore::open_for_mount(root, self.cache_bytes, self.meta_mode == MetaMode::Resident, self.auto_gc_enabled())?
            .ensure_default_workspace()
    }
}

#[cfg(test)]
mod manager_tests {
    use super::*;

    #[test]
    fn manager_accepts_only_local_paths() {
        for name in ["", "R", "1:", "R:relative", r"R:\..\x", r"R:\a:b", r"R:\a.", r"\\host\share", r"\\.\R:"] {
            assert!(manager_point(name).is_err(), "{name}");
        }
        for (raw, expected) in [(r"r:\", "R:"), (r"f:\测试 数据\盘\", r"F:\测试 数据\盘")] {
            let point = manager_point(raw).unwrap();
            assert_eq!(point, Path::new(expected));
            assert_eq!(mount_key(&point), mount_key(Path::new(raw)));
        }
    }

    #[test]
    fn old_mount_records_do_not_guess_mode() {
        let json = r#"{"pid":1,"store":"test","workspace":"main","mount_point":"R:","pipe_name":"test"}"#;
        assert!(serde_json::from_str::<MountRecord>(json).unwrap().mount_mode.is_none());
    }
}

fn sanitize_unc_component(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "main".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_drive_letter_mount(p: &Path) -> Option<String> {
    let raw = p.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(format!("{}:", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

fn is_unc_mount(p: &Path) -> bool {
    let s = p.to_string_lossy();
    (s.starts_with(r"\\") || s.starts_with("//"))
        && !s.starts_with(r"\\.\")
        && !s.starts_with(r"\\?\")
}

fn normalize_unc_prefix(raw: &str) -> Result<String> {
    let norm = raw.replace('/', "\\");
    let stripped = norm.trim_matches('\\');
    let parts: Vec<&str> = stripped.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.len() != 2 {
        return Err(Error::Other(format!(
            "invalid UNC prefix {raw:?}: expected `\\server\\share` or `\\\\server\\share`"
        )));
    }
    Ok(format!(r"\{}\{}", parts[0], parts[1]))
}

fn default_unc_prefix(ws_name: &str, mount_point: &Path) -> String {
    let share = if ws_name != "main" {
        sanitize_unc_component(ws_name)
    } else if let Some(drv) = is_drive_letter_mount(mount_point) {
        format!("main_{}", drv.chars().next().unwrap_or('x'))
    } else if let Some(leaf) = mount_point.file_name().and_then(|s| s.to_str()) {
        sanitize_unc_component(leaf)
    } else {
        "main".to_owned()
    };
    format!(r"\dedupfs\{share}")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MountRecord {
    #[serde(default)]
    mount_mode: Option<String>,
    #[serde(default)]
    metrics: bool,
    #[serde(default)]
    meta_mode: MetaMode,
    pid: u32,
    store: String,
    workspace: String,
    mount_point: String,
    pipe_name: String,
}

#[cfg(windows)]
impl MountRecord {
    // Probe only this PID/mount pair. A live lock denies writers; never delete it here.
    fn lock_held(&self) -> bool {
        let key = mount_key(Path::new(&self.mount_point));
        let path = Path::new(&self.store).join("mounts").join(format!("mount-{}-{key}.lock", self.pid));
        matches!(fs::OpenOptions::new().write(true).open(path), Err(e) if e.kind() != std::io::ErrorKind::NotFound)
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Maintenance {
    #[serde(default)]
    pub auto_gc: Option<crate::store::auto_gc::AutoGcStats>,
    pub flush: Option<(i64, bool)>,
    pub checkpoint: Option<(i64, bool)>,
    pub dedup: Option<(i64, u64, Option<crate::store::DedupSummary>)>,
    pub errors: u64,
    pub last_error: Option<(i64, String)>,
}

impl Maintenance {
    fn record(&mut self, op: &str, error: Option<&dyn std::fmt::Debug>) -> (i64, bool) {
        let ts = crate::meta::now_ns() / 1_000_000_000;
        if let Some(e) = error {
            self.errors += 1;
            let msg: String = format!("{op} {e:?}").chars().take(256).collect();
            eprintln!("[dedupfs] {msg}");
            self.last_error = Some((ts, msg));
        }
        (ts, error.is_none())
    }

    fn record_flush(&mut self, res: &fs_winfsp::ops::OpsResult<()>) {
        self.flush = Some(self.record("flush", res.as_ref().err().map(|e| e as _)));
    }

    fn record_dedup(&mut self, start: std::time::Instant, res: &Result<crate::store::DedupSummary>) {
        let (ts, _) = self.record("dedup", res.as_ref().err().map(|e| e as _));
        self.dedup = Some((ts, start.elapsed().as_millis() as u64, res.as_ref().ok().copied()));
    }
}

/// Process-wide WinFsp counters alongside this store's reader pool size.
/// The CLI and GUI each dispatch one mount per daemon.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct HandleStats {
    pub refs_acquired: usize,
    pub refs_released: usize,
    pub live_refs: usize,
    pub cleanups: usize,
    pub stale_releases: usize,
    pub pack_readers: usize,
}

impl HandleStats {
    fn sample(store: &DedupStore) -> Self {
        use fs_winfsp::callbacks;
        let (refs_acquired, refs_released) = callbacks::context_counts();
        Self {
            refs_acquired,
            refs_released,
            live_refs: callbacks::live_reference_count(),
            cleanups: callbacks::cleanup_call_count(),
            stale_releases: callbacks::stale_release_count(),
            pack_readers: store.packs().reader_count(),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RuntimeStats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<std::collections::BTreeMap<String, [u64; 6]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<std::collections::BTreeMap<String, u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callbacks: Option<std::collections::BTreeMap<String, [u64; 3]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handles: Option<HandleStats>,
    pub uptime_secs: u64,
    pub open_files: usize,
    pub open_dirs: usize,
    pub cache: crate::pack::CacheStats,
    pub dirty_inodes: usize,
    pub dirty_logical_bytes: Option<u64>,
    pub overlay: Option<(u64, u64)>,
    pub wal_bytes: Option<u64>,
    pub checkpoint_pending: bool,
    pub dedup_running: bool,
    pub maintenance: Maintenance,
}

/// Snapshot of a currently live `dedupfs mount` daemon discovered via its control pipe.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ActiveMountInfo {
    pub mount_mode: Option<String>,
    pub meta_mode: MetaMode,
    pub resident: Option<ResidentStats>,
    pub responsive: bool,
    pub runtime: Option<RuntimeStats>,
    pub pid: u32,
    pub store: String,
    pub workspace: String,
    pub mount_point: String,
    pub pipe_name: String,
    pub log_path: String,
    pub prev_log_path: String,
}

/// Returns `(current_log_path, prev_log_path)` for a `(store_dir, mount_point)` pair.
pub fn mount_log_paths(store_dir: &Path, mount_point: &Path) -> (PathBuf, PathBuf) {
    let dir = store_dir.join("mounts");
    let key = mount_key(mount_point);
    (
        dir.join(format!("mount-{key}.log")),
        dir.join(format!("mount-{key}.prev.log")),
    )
}

/// Lists all existing mount log files (`mount-*.log` and `mount-*.prev.log`) inside `<store>/mounts`.
pub fn store_mount_logs(store_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(store_dir.join("mounts")) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("log") {
            out.push(path);
        }
    }
    out.sort();
    out
}

/// Includes unresponsive daemons when their per-mount liveness lock is still held.
pub fn list_active_mounts() -> Vec<ActiveMountInfo> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(mounts_dir()) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(rec) = serde_json::from_str::<MountRecord>(&raw) else {
            continue;
        };
        #[cfg(windows)]
        let (responsive, resident, runtime) = {
            let cmd = if rec.metrics { "metrics" } else if rec.meta_mode == MetaMode::Resident { "meta" } else { "ping" };
            let snapshot = win_pipe::send_command(&rec.pipe_name, cmd).ok().and_then(|reply| {
                let payload = reply.strip_prefix("OK ")?.trim();
                match cmd {
                    "metrics" => serde_json::from_str::<(Option<ResidentStats>, RuntimeStats)>(payload)
                        .ok().map(|(index, stats)| (index, Some(stats))),
                    "meta" => serde_json::from_str(payload).ok().map(|index| (index, None)),
                    _ if payload == "pong" => Some((None, None)),
                    _ => None,
                }
            });
            match snapshot {
                Some((index, stats)) => (true, index, stats),
                None if rec.lock_held() => (false, None, None),
                None => continue,
            }
        };
        #[cfg(not(windows))]
        let (responsive, resident, runtime) = (false, None, None);
        let (log_path, prev_log_path) =
            mount_log_paths(Path::new(&rec.store), Path::new(&rec.mount_point));
        out.push(ActiveMountInfo {
            mount_mode: rec.mount_mode,
            responsive,
            runtime,
            meta_mode: rec.meta_mode,
            resident,
            pid: rec.pid,
            store: rec.store,
            workspace: rec.workspace,
            mount_point: rec.mount_point,
            pipe_name: rec.pipe_name,
            log_path: log_path.to_string_lossy().into_owned(),
            prev_log_path: prev_log_path.to_string_lossy().into_owned(),
        });
    }
    out.sort_by(|a, b| {
        a.mount_point
            .to_ascii_lowercase()
            .cmp(&b.mount_point.to_ascii_lowercase())
    });
    out
}

fn mounts_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("dedupfs").join("mounts")
}

fn mount_key(mount_point: &Path) -> String {
    let norm = mount_point
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    let hash = blake3::hash(norm.as_bytes());
    let hex: String = hash.as_bytes()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    hex
}

fn record_path(mount_point: &Path) -> PathBuf {
    mounts_dir().join(format!("{}.json", mount_key(mount_point)))
}

fn norm_path_key(p: &Path) -> String {
    let canon = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

/// Conservatively reports inaccessible lock files as occupied.
/// Returns `Some(mount_point)` immediately if any live `dedupfs mount` process holds an active
/// OS liveness lock file under `<store_root>/mounts/*.lock`.
///
/// Stale lock files left behind by crashed processes are deleted automatically during this check.
#[cfg(windows)]
pub fn has_active_mount_lock(store_root: &Path) -> Option<String> {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let dir = store_root.join("mounts");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(format!("unverified mount directory {} ({e})", dir.display())),
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => return Some(format!("unverified mount entry in {} ({e})", dir.display())),
        };
        if path.extension().and_then(|s| s.to_str()) != Some("lock") {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                // Stale lock from a dead process — cleaned up automatically.
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                // `FILE_SHARE_READ`-only handle held by a live mount blocks `remove_file` with
                // `ERROR_SHARING_VIOLATION` (32), proving the mount process is alive right now.
                let label = fs::read_to_string(&path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<MountRecord>(&raw).ok())
                    .map(|rec| rec.mount_point)
                    .unwrap_or_else(|| path.display().to_string());
                return Some(label);
            }
            Err(e) => {
                // Do not authorize offline mutation when the lock cannot be inspected.
                return Some(format!("unverified mount lock {} ({e})", path.display()));
            }
        }
    }
    None
}

/// Non-Windows stub: WinFsp mounts are Windows-only, so never delete lock files without
/// `FILE_SHARE_READ` sharing semantics.
#[cfg(not(windows))]
pub fn has_active_mount_lock(_store_root: &Path) -> Option<String> {
    None
}

/// Returns `Some((mount_point, workspace, pipe_name))` if a live `dedupfs mount` process is
/// currently serving `store_root` AND its control named pipe is reachable (used for forwarding
/// `umount` and online `dedup`).
pub fn active_mount_info_for_store(store_root: &Path) -> Option<(String, String, String)> {
    find_mount_pipe(store_root, None)
}

fn store_mount_records(store_root: &Path) -> impl Iterator<Item = MountRecord> {
    let target = norm_path_key(store_root);
    fs::read_dir(mounts_dir()).into_iter().flatten().flatten().filter_map(move |entry| {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            return None;
        }
        let rec: MountRecord = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        (norm_path_key(Path::new(&rec.store)) == target).then_some(rec)
    })
}

fn find_mount_pipe(store_root: &Path, ws: Option<&str>) -> Option<(String, String, String)> {
    for rec in store_mount_records(store_root) {
        if ws.is_some_and(|name| name != rec.workspace) {
            continue;
        }
        #[cfg(windows)]
        {
            if win_pipe::send_command(&rec.pipe_name, "ping").is_ok_and(|s| s.trim() == "OK pong") {
                return Some((rec.mount_point, rec.workspace, rec.pipe_name));
            }
        }
        #[cfg(not(windows))]
        {
            return Some((rec.mount_point, rec.workspace, rec.pipe_name));
        }
    }
    None
}

/// Returns `Some(mount_point)` if a live `dedupfs mount` process is starting up or actively
/// serving `store_root`. Used by `import`, `gc`, and `fsck --fix` to refuse concurrent pack/meta
/// mutations with zero startup race window.
pub fn active_mount_for_store(store_root: &Path) -> Option<String> {
    has_active_mount_lock(store_root)
        .or_else(|| active_mount_info_for_store(store_root).map(|(mp, _, _)| mp))
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CacheAction {
    Clear,
    TrimHandles,
    Resize(usize),
}

pub fn manage_cache(
    root: &Path,
    pid: Option<u32>,
    action: CacheAction,
) -> Result<crate::pack::CacheStats> {
    #[cfg(windows)]
    {
        let mut mounts = store_mount_records(root)
            .filter(|rec| pid.is_none_or(|id| id == rec.pid) && rec.lock_held());
        let rec = mounts.next()
            .ok_or_else(|| Error::Other("no matching live mount for this store".into()))?;
        if mounts.next().is_some() {
            return Err(Error::InvalidInput("multiple mounts, specify --pid from dedupfs mounts".into()));
        }
        let request = serde_json::to_string(&(rec.pid, action)).unwrap();
        let reply = win_pipe::send_command(&rec.pipe_name, &format!("cache {request}"))?;
        let data = reply.strip_prefix("OK ")
            .ok_or_else(|| Error::Other(reply.trim().to_owned()))?;
        serde_json::from_str(data).map_err(|_| Error::Other("invalid cache reply".into()))
    }
    #[cfg(not(windows))]
    {
        let _ = (root, pid, action);
        Err(Error::Other("mount control pipe is Windows-only".into()))
    }
}

/// Shared CLI/GUI routing. A missing pipe alone never authorizes an offline sweep.
pub fn forward_dedup_if_mounted(
    root: &Path,
    workspace: Option<&str>,
    idle_secs: u64,
) -> Result<Option<String>> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some((mp, ws, pipe)) = find_mount_pipe(root, workspace) {
            let reply = trigger_live_dedup(&pipe, idle_secs)?;
            return Ok(Some(format!("forwarded dedup to active mount at {mp} ({ws}): {reply}")));
        }
        if let Some((mp, ws, _)) = active_mount_info_for_store(root) {
            return Err(Error::Other(format!(
                "refusing offline dedup while mounted at {mp} (workspace {ws}); check the target workspace"
            )));
        }
        let Some(mp) = has_active_mount_lock(root) else { return Ok(None) };
        if std::time::Instant::now() >= deadline {
            return Err(Error::Other(format!("mount at {mp} is unavailable; retry dedup shortly")));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Triggers a safe online `dedup` sweep through a running mount's control pipe so active handles,
/// dirty overlay metadata, and `--idle <idle_secs>` are all respected (N8).
pub fn trigger_live_dedup(pipe_name: &str, idle_secs: u64) -> Result<String> {
    #[cfg(windows)]
    {
        let cmd = format!("dedup {idle_secs}");
        let reply = win_pipe::send_command(pipe_name, &cmd)?;
        if let Some(err_msg) = reply.strip_prefix("ERR ") {
            return Err(Error::Other(err_msg.trim().to_owned()));
        }
        if !reply.starts_with("OK deduped_files=") {
            return Err(Error::Other("invalid dedup reply".into()));
        }
        Ok(reply.trim().to_owned())
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_name, idle_secs);
        Err(Error::Other("mount control pipe is Windows-only".into()))
    }
}

/// Runs a `cp` **inside** a live mount's process, so the copy lands in the same caches the mount
/// serves from and in its batch-reserved inode window.
///
/// Returns the summary line (`files=… dirs=…`) plus one `detail …` line per entry that failed under
/// `--keep-going`. Goes through the named pipe because a second process opening the same
/// `meta.sqlite` would allocate inode ids outside the mount's reservation, and its writes would stay
/// invisible behind the mount's negative dentry cache until eviction.
#[cfg(windows)]
pub fn live_cp(
    pipe_name: &str,
    src: &str,
    dst: &str,
    opts: crate::copy::CopyOptions,
) -> Result<(String, Vec<String>)> {
    live_cp_with_progress(pipe_name, src, dst, opts, None)
}

/// 'p' requests file/byte counts and 'n' adds node counts. Older daemons
/// ignore unknown flags. Never retry an already issued copy.
#[cfg(windows)]
pub fn live_cp_with_progress(
    pipe_name: &str,
    src: &str,
    dst: &str,
    opts: crate::copy::CopyOptions,
    progress: Option<&mut dyn FnMut(CopyProgress)>,
) -> Result<(String, Vec<String>)> {
    let flag = if progress.is_some() { "pn" } else { "" };
    let request = format!(
        "cp\t{}{flag}\t{src}\t{dst}",
        crate::copy::flags_of(opts)
    );
    let reply = win_pipe::send_all_command(pipe_name, &request, progress)?;
    let mut lines = reply.lines();
    let head = lines.next().unwrap_or("");
    if let Some(err) = head.strip_prefix("ERR ") {
        return Err(Error::Other(err.trim().to_owned()));
    }
    let Some(summary) = head.strip_prefix("OK ") else {
        return Err(Error::Other(format!("unexpected cp reply {head:?}")));
    };
    let details = lines
        .filter_map(|line| line.strip_prefix("detail ").map(str::to_owned))
        .collect();
    Ok((summary.to_owned(), details))
}

/// Non-Windows stub: the mount control pipe is Windows-only.
#[cfg(not(windows))]
pub fn live_cp(
    _pipe_name: &str,
    _src: &str,
    _dst: &str,
    _opts: crate::copy::CopyOptions,
) -> Result<(String, Vec<String>)> {
    Err(Error::Other("mount control pipe is Windows-only".into()))
}

#[cfg(not(windows))]
pub fn live_cp_with_progress(
    pipe_name: &str,
    src: &str,
    dst: &str,
    opts: crate::copy::CopyOptions,
    _progress: Option<&mut dyn FnMut(CopyProgress)>,
) -> Result<(String, Vec<String>)> {
    live_cp(pipe_name, src, dst, opts)
}

/// Runs a store-internal fast recursive remove **inside** a live mount's process so open handles
/// are checked and in-memory dentry/inode caches are invalidated atomically.
#[cfg(windows)]
pub fn live_rm(pipe_name: &str, rel_path: &str) -> Result<String> {
    let request = format!("rm\t{rel_path}");
    let reply = win_pipe::send_command(pipe_name, &request)?;
    rm_result(&reply)
}

#[cfg(windows)]
fn rm_result(reply: &str) -> Result<String> {
    if let Some(err) = reply.strip_prefix("ERR ") {
        return Err(Error::Other(err.trim().to_owned()));
    }
    if let Some(ok) = reply.strip_prefix("OK ") {
        return Ok(ok.trim().to_owned());
    }
    Err(Error::Other(format!("unexpected rm reply {reply:?}")))
}

/// Non-Windows stub: the mount control pipe is Windows-only.
#[cfg(not(windows))]
pub fn live_rm(_pipe_name: &str, _rel_path: &str) -> Result<String> {
    Err(Error::Other("mount control pipe is Windows-only".into()))
}

#[cfg(windows)]
pub fn live_rm_with_progress(
    pipe_name: &str,
    rel_path: &str,
    mut report: impl FnMut(RemoveProgress),
) -> Result<String> {
    if rel_path.contains(['\r', '\n']) {
        return Err(Error::InvalidInput("invalid remove path".into()));
    }
    let request = format!("rm-progress\t{rel_path}");
    if let Some(result) = win_pipe::send_remove(pipe_name, &request, &mut report)? {
        return Ok(result);
    }
    report(RemoveProgress { phase: crate::backend::RemovePhase::Legacy, done: 0, total: 0 });
    live_rm(pipe_name, rel_path)
}

#[cfg(not(windows))]
pub fn live_rm_with_progress(
    pipe_name: &str,
    rel_path: &str,
    _report: impl FnMut(RemoveProgress),
) -> Result<String> {
    live_rm(pipe_name, rel_path)
}

fn volume_info(total_size: u64) -> VolumeInfo {
    let label_str = "dedupfs";
    let mut volume_label = [0u16; 32];
    for (i, u) in label_str.encode_utf16().enumerate() {
        volume_label[i] = u;
    }
    VolumeInfo {
        total_size,
        free_size: total_size / 2,
        volume_label_length: (label_str.len() * 2) as u16,
        volume_label,
    }
}

/// Environment variable set by `spawn_daemon_mount` so the detached child process can atomically
/// report either `OK\n<banner>` (once WinFsp and the control pipe are live) or `ERR\n<message>`.
const READY_FILE_ENV: &str = "DEDUPFS_MOUNT_READY_FILE";

fn write_ready_signal(payload: &str) {
    let Some(path) = std::env::var_os(READY_FILE_ENV).map(PathBuf::from) else {
        return;
    };
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, payload.as_bytes()).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

/// Spawns `dedupfs mount` as a detached background process (Windows `DETACHED_PROCESS |
/// CREATE_NEW_PROCESS_GROUP`), waits until the mount and its control pipe are live (or fail),
/// and returns the ready status summary.
#[cfg(windows)]
pub fn spawn_daemon_mount(
    store_dir: &Path,
    ws_name: &str,
    mount_point: &Path,
    opts: &MountOptions,
) -> Result<String> {
    let exe = std::env::current_exe()
        .map_err(|e| Error::Other(format!("locate current dedupfs binary: {e}")))?;
    spawn_daemon_mount_with_exe(&exe, store_dir, ws_name, mount_point, opts)
}

/// Like [`spawn_daemon_mount`], but launches an explicit `dedupfs.exe` binary path (used by
/// external callers such as `fs-dedup-gui` so mounts run in an independent daemon process).
#[cfg(windows)]
pub fn spawn_daemon_mount_with_exe(
    exe: &Path,
    store_dir: &Path,
    ws_name: &str,
    mount_point: &Path,
    opts: &MountOptions,
) -> Result<String> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const FILE_SHARE_ALL: u32 = 0x0000_0007;

    let point = opts.checked_point(mount_point)?;
    let mount_point = point.as_path();
    // Do not overwrite the record while the previous process is starting or stopping.
    let rec_path = record_path(mount_point);
    if let Ok(raw) = fs::read_to_string(&rec_path) {
        if let Ok(rec) = serde_json::from_str::<MountRecord>(&raw) {
            if rec.lock_held() || win_pipe::send_command(&rec.pipe_name, "ping").is_ok_and(|s| s.trim() == "OK pong") {
                return Err(Error::Other(format!(
                    "mount point {} is already mounted (pid={})",
                    mount_point.display(),
                    rec.pid
                )));
            }
        }
    }

    let mounts_log_dir = store_dir.join("mounts");
    fs::create_dir_all(&mounts_log_dir)?;
    let key = mount_key(mount_point);
    let log_path = mounts_log_dir.join(format!("mount-{key}.log"));
    // Preserve the previous mount's log (including any crash/panic backtrace) before truncating
    // so remounting after an unexpected exit never wipes the forensic evidence.
    if fs::metadata(&log_path).is_ok_and(|m| m.len() > 0) {
        let prev_log = mounts_log_dir.join(format!("mount-{key}.prev.log"));
        let _ = fs::remove_file(&prev_log);
        let _ = fs::rename(&log_path, &prev_log);
    }
    let log_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .share_mode(FILE_SHARE_ALL)
        .open(&log_path)
        .map_err(|e| Error::Other(format!("open daemon log {}: {e}", log_path.display())))?;
    let log_file_err = log_file
        .try_clone()
        .map_err(|e| Error::Other(format!("clone daemon log handle: {e}")))?;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let ready_path = std::env::temp_dir().join(format!(
        "dedupfs-ready-{}-{nanos}.txt",
        std::process::id()
    ));
    struct ReadyCleanup(PathBuf);
    impl Drop for ReadyCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let _ = fs::remove_file(self.0.with_extension("tmp"));
        }
    }
    let _ready_cleanup = ReadyCleanup(ready_path.clone());

    let mut cmd = Command::new(exe);
    cmd.arg("--store")
        .arg(store_dir)
        .arg("mount")
        .arg(ws_name)
        .arg(mount_point)
        .arg("--cache")
        .arg(opts.cache_bytes.to_string())
        .arg("--dedup-interval")
        .arg(opts.dedup_interval_secs.to_string())
        .arg("--dedup-idle")
        .arg(opts.dedup_idle_secs.to_string())
        .arg("--info-timeout")
        .arg(if opts.info_timeout_ms == u32::MAX {
            "infinite".to_owned()
        } else {
            opts.info_timeout_ms.to_string()
        });
    if opts.meta_mode == MetaMode::Resident {
        cmd.arg("--meta-mode").arg("resident");
    }
    if let Some(enabled) = opts.auto_gc {
        cmd.arg(if enabled { "--auto-gc" } else { "--no-auto-gc" });
    }
    if opts.net {
        cmd.arg("--net");
    }
    if opts.mount_manager {
        cmd.arg("--mount-manager");
    }
    if opts.post_cleanup_when_modified_only {
        cmd.arg("--post-cleanup-modified-only");
    }
    if let Some(ref unc) = opts.unc_prefix {
        cmd.arg("--unc").arg(unc);
    }
    cmd.env(READY_FILE_ENV, &ready_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_file_err))
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);

    // Clear `HANDLE_FLAG_INHERIT` on the parent's own std handles before `CreateProcessW`
    // (`bInheritHandles = TRUE` for `log_file` redirection would otherwise leak piped
    // stdout/stderr handles into the detached child and stall PowerShell/CI callers on EOF).
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(std_handle: u32) -> *mut std::ffi::c_void;
        fn SetHandleInformation(
            object: *mut std::ffi::c_void,
            mask: u32,
            flags: u32,
        ) -> i32;
    }
    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    unsafe {
        for std_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let h = GetStdHandle(std_id);
            if !h.is_null() && h as isize != -1 {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| Error::Other(format!("spawn background mount process: {e}")))?;
    let child_pid = child.id();

    let timeout = if opts.meta_mode == MetaMode::Resident || opts.mount_manager { 300 } else { 30 };
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout);
    loop {
        if let Ok(content) = fs::read_to_string(&ready_path) {
            if let Some(ok_msg) = content.strip_prefix("OK\n") {
                return Ok(format!(
                    "{} (pid={child_pid}, log={})",
                    ok_msg.trim(),
                    log_path.display()
                ));
            }
            if let Some(err_msg) = content.strip_prefix("ERR\n") {
                let _ = child.wait();
                return Err(Error::Other(err_msg.trim().to_owned()));
            }
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|e| Error::Other(format!("poll background mount process: {e}")))?
        {
            // One final check in case the child wrote ready_path right before exiting.
            if let Ok(content) = fs::read_to_string(&ready_path) {
                if let Some(err_msg) = content.strip_prefix("ERR\n") {
                    return Err(Error::Other(err_msg.trim().to_owned()));
                }
            }
            let log_tail = fs::read_to_string(&log_path)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            return Err(Error::Other(match log_tail {
                Some(detail) => format!("background mount exited ({status}):\n{detail}"),
                None => format!(
                    "background mount exited unexpectedly ({status}); see {}",
                    log_path.display()
                ),
            }));
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::Other(format!(
                "timed out waiting for background mount to become ready (pid={child_pid}, log={})",
                log_path.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Non-Windows stub for `spawn_daemon_mount`.
#[cfg(not(windows))]
pub fn spawn_daemon_mount(
    _store_dir: &Path,
    _ws_name: &str,
    _mount_point: &Path,
    _opts: &MountOptions,
) -> Result<String> {
    Err(Error::Other("background WinFsp mount is Windows-only".into()))
}

/// Non-Windows stub for `spawn_daemon_mount_with_exe`.
#[cfg(not(windows))]
pub fn spawn_daemon_mount_with_exe(
    _exe: &Path,
    _store_dir: &Path,
    _ws_name: &str,
    _mount_point: &Path,
    _opts: &MountOptions,
) -> Result<String> {
    Err(Error::Other("background WinFsp mount is Windows-only".into()))
}

fn install_mount_panic_hook() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let thread = std::thread::current();
            let tname = thread.name().unwrap_or("<unnamed>");
            let bt = std::backtrace::Backtrace::force_capture();
            let mut stderr = std::io::stderr().lock();
            let _ = writeln!(
                stderr,
                "[mount panic ts={secs} pid={} thread={tname}] {info}\n{bt}",
                std::process::id()
            );
            let _ = stderr.flush();
            drop(stderr);
            prev(info);
        }));
    });
}

/// Mounts `ws_name` from `store_dir` at `mount_point`, running a background cold-file dedup thread
/// and a named-pipe control server so `dedupfs umount <mount_point> [--force]` can stop it cleanly.
pub fn run_mount(
    store_dir: &Path,
    ws_name: &str,
    mount_point: &Path,
    opts: MountOptions,
) -> Result<()> {
    install_mount_panic_hook();
    let res = opts.checked_point(mount_point)
        .and_then(|point| run_mount_inner(store_dir, ws_name, &point, opts));
    if let Err(ref e) = res {
        write_ready_signal(&format!("ERR\n{e}\n"));
    }
    res
}

fn run_mount_inner(
    store_dir: &Path,
    ws_name: &str,
    mount_point: &Path,
    opts: MountOptions,
) -> Result<()> {
    let profile = std::env::var_os("DEDUPFS_PROFILE_STARTUP").is_some_and(|v| v == "1");
    let started = std::time::Instant::now();
    let elapsed_ms = move || started.elapsed().as_secs_f64() * 1000.0;
    let store = DedupStore::open_for_mount(
        store_dir, opts.cache_bytes, opts.meta_mode == MetaMode::Resident, opts.auto_gc_enabled(),
    )?;
    let opened = elapsed_ms();
    let mut opts = opts;
    if store.link_format {
        // WinFsp caches per name. Another name would see stale bytes and size.
        eprintln!("Hard-link store: disabling per-name kernel caches and enabling Cleanup");
        opts.info_timeout_ms = 0;
        opts.post_cleanup_when_modified_only = false;
    }
    let ws_name_owned = ws_name.to_owned();
    let total_size = store.config().volume_size_bytes;
    let key = mount_key(mount_point);
    let pipe_name = format!(r"\\.\pipe\dedupfs-{key}-{}", std::process::id());
    let mp_clone = mount_point.to_path_buf();
    let rec_path = record_path(mount_point);
    let store_path_str = store.root().display().to_string();

    // Problem 2 / R2: Hold the per-mount OS liveness lock (`<store>/mounts/mount-<pid>-<key>.lock`)
    // AND write the global mount record atomically while holding `pack.lock` (bounded 10s retry)
    // BEFORE opening the workspace backend or starting WinFsp. `_liveness_guard` stays held until
    // `run_mount` returns so there is zero startup or shutdown race window against `import`/`gc`.
    let use_net = opts.net || opts.unc_prefix.is_some() || is_unc_mount(mount_point);
    let mode = if opts.mount_manager { "manager" } else if use_net { "net" } else { "disk" };
    let record = MountRecord {
        mount_mode: Some(mode.to_owned()),
        metrics: true,
        meta_mode: opts.meta_mode,
        pid: std::process::id(),
        store: store_path_str.clone(),
        workspace: ws_name_owned.clone(),
        mount_point: mp_clone.display().to_string(),
        pipe_name: pipe_name.clone(),
    };
    let record_json = serde_json::to_string_pretty(&record)
        .map_err(|e| Error::Other(format!("serialize mount record: {e}")))?;
    let _liveness_guard =
        store.register_mount_under_pack_lock(&key, &rec_path, &record_json)?;

    struct MountRecordCleanup(PathBuf);
    impl Drop for MountRecordCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _rec_cleanup = MountRecordCleanup(rec_path.clone());

    if store.resident {
        eprintln!("Loading resident metadata for {ws_name}...");
    }
    let registered = elapsed_ms();
    let mut startup = crate::backend::BackendStartup::default();
    let backend = DedupWorkspaceBackend::open_mounted(
        Arc::clone(&store), ws_name, &mut startup,
    )?;
    #[cfg(all(windows, feature = "bench-unity-db"))]
    let backend = backend.with_unity_probe(use_net)?;
    let backend = Arc::new(backend);
    let backend_ready = elapsed_ms();
    if let Some(stats) = backend.resident_stats() {
        eprintln!("Loaded {stats:?}");
    }
    let ws_id = backend.ws_id();

    let library = default_library();
    let cap_store_path = store.root().to_path_buf();
    let capacity: fs_winfsp::callbacks::CapacitySource = Arc::new(move || {
        Some(
            fs_winfsp::callbacks::host_capacity(&cap_store_path)
                .unwrap_or((total_size, total_size / 2)),
        )
    });

    let stop_pair = Arc::new((Mutex::new(false), Condvar::new()));
    let stop_flag = Arc::new(AtomicBool::new(false));

    if std::env::var("DEDUPFS_PROFILE_IO").as_deref() == Ok("1") {
        fs_winfsp::profile::enable();
    }
    let (winfsp_mount_point, winfsp_opts, symlink_target): (PathBuf, WinFspMountOptions, Option<PathBuf>) =
        if use_net {
            let prefix = if let Some(explicit) = opts.unc_prefix.as_deref() {
                normalize_unc_prefix(explicit)?
            } else if is_unc_mount(mount_point) {
                normalize_unc_prefix(&mount_point.to_string_lossy())?
            } else {
                default_unc_prefix(ws_name, mount_point)
            };
            let unc_path = PathBuf::from(format!(r"\{prefix}"));
            if let Some(drv) = is_drive_letter_mount(mount_point) {
                (
                    PathBuf::from(drv),
                    WinFspMountOptions {
                        file_info_timeout_ms: opts.info_timeout_ms,
                        unc_prefix: Some(prefix),
                        mount_manager: false,
                        no_mount_point: false,
                        post_cleanup_when_modified_only: opts.post_cleanup_when_modified_only,
                    },
                    None,
                )
            } else if is_unc_mount(mount_point) {
                (
                    unc_path,
                    WinFspMountOptions {
                        file_info_timeout_ms: opts.info_timeout_ms,
                        unc_prefix: Some(prefix),
                        mount_manager: false,
                        no_mount_point: true,
                        post_cleanup_when_modified_only: opts.post_cleanup_when_modified_only,
                    },
                    None,
                )
            } else {
                // Local directory path under `--net`: expose via `WinFsp.Net` UNC and link `mount_point` -> `\\server\share`.
                if fs::symlink_metadata(mount_point).is_ok() {
                    return Err(Error::Other(format!(
                        "mount point {} already exists; remove it or unmount first",
                        mount_point.display()
                    )));
                }
                (
                    mount_point.to_path_buf(),
                    WinFspMountOptions {
                        file_info_timeout_ms: opts.info_timeout_ms,
                        unc_prefix: Some(prefix),
                        mount_manager: false,
                        no_mount_point: true,
                        post_cleanup_when_modified_only: opts.post_cleanup_when_modified_only,
                    },
                    Some(unc_path),
                )
            }
        } else {
            (
                mount_point.to_path_buf(),
                WinFspMountOptions {
                    file_info_timeout_ms: opts.info_timeout_ms,
                    unc_prefix: None,
                    mount_manager: opts.mount_manager,
                    no_mount_point: false,
                    post_cleanup_when_modified_only: opts.post_cleanup_when_modified_only,
                },
                None,
            )
        };

    let unc_display = winfsp_opts
        .unc_prefix
        .as_ref()
        .map(|p| format!(r"\{p}"));
    let serve_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let serve_error_inner = Arc::clone(&serve_error);

    let dyn_backend: DynOps = Box::new(Arc::clone(&backend));
    let pipe_backend = Arc::clone(&backend);

    let before_winfsp = elapsed_ms();
    let report = mount_serving_with_options(
        &library,
        &winfsp_mount_point,
        dyn_backend,
        volume_info(total_size),
        Some(capacity),
        &winfsp_opts,
        move |mounted| {
            let serving = elapsed_ms();
            struct SymlinkCleanup(Option<PathBuf>);
            impl Drop for SymlinkCleanup {
                fn drop(&mut self) {
                    if let Some(ref link) = self.0 {
                        let _ = fs::remove_dir(link);
                    }
                }
            }
            let _symlink_guard = if let Some(ref target) = symlink_target {
                #[cfg(windows)]
                {
                    if let Err(e) = std::os::windows::fs::symlink_dir(target, &mp_clone) {
                        let msg = if e.raw_os_error() == Some(1314) {
                            format!(
                                "cannot create directory symlink {} -> {} (os error 1314: privilege not held).\n\
                                 Options:\n  \
                                 1. Enable Windows Developer Mode (Settings -> System -> For developers) and retry (no Admin needed afterwards), OR\n  \
                                 2. Run `dedupfs mount` from an Administrator terminal, OR\n  \
                                 3. Mount as a drive letter without Admin: `dedupfs mount {} Z: --net`",
                                mp_clone.display(),
                                target.display(),
                                ws_name_owned,
                            )
                        } else {
                            format!(
                                "cannot create directory symlink {} -> {}: {e}",
                                mp_clone.display(),
                                target.display()
                            )
                        };
                        *serve_error_inner.lock().unwrap() = Some(msg.clone());
                        return Err(msg);
                    }
                    SymlinkCleanup(Some(mp_clone.clone()))
                }
                #[cfg(not(windows))]
                {
                    let _ = target;
                    SymlinkCleanup(None)
                }
            } else {
                SymlinkCleanup(None)
            };

            let adapter = mounted.adapter();

            let mounted_banner = if let Some(ref unc) = unc_display {
                format!(
                    "mounted workspace `{}` at {} (net {}, store={}, cache={} MiB, dedup={}s/{}s)",
                    ws_name_owned,
                    mp_clone.display(),
                    unc,
                    store_path_str,
                    opts.cache_bytes / (1024 * 1024),
                    opts.dedup_interval_secs,
                    opts.dedup_idle_secs,
                )
            } else {
                format!(
                    "mounted workspace `{}` at {} (store={}, cache={} MiB, dedup={}s/{}s)",
                    ws_name_owned,
                    mp_clone.display(),
                    store_path_str,
                    opts.cache_bytes / (1024 * 1024),
                    opts.dedup_interval_secs,
                    opts.dedup_idle_secs,
                )
            };
            let mounted_banner = format!("{mounted_banner} meta={:?} mode={mode}", opts.meta_mode);
            eprintln!("{mounted_banner}");

            // M7: Shared atomic guard preventing pipe-triggered `dedup` and periodic background
            // maintenance `dedup_workspace` from colliding on `pack.lock` (5s stall -> error).
            struct DedupBusyGuard(Arc<AtomicBool>);
            impl DedupBusyGuard {
                fn try_acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
                    flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .ok()
                        .map(|_| Self(Arc::clone(flag)))
                }
            }
            impl Drop for DedupBusyGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let dedup_in_progress = Arc::new(AtomicBool::new(false));

            // Spawn dedicated lightweight flush + WAL checkpoint thread so long-running
            // `dedup_workspace` sweeps never starve dirty-metadata flushes or WAL checkpoints.
            let maint_handle = {
                let m_adapter = Arc::clone(&adapter);
                let monitor = Arc::clone(&pipe_backend);
                let m_stop = Arc::clone(&stop_pair);
                let flush_tick = Duration::from_secs(2);
                let checkpoint_interval = Duration::from_secs(5);
                std::thread::spawn(move || {
                    let (lock, cvar) = &*m_stop;
                    let mut last_checkpoint = std::time::Instant::now();
                    loop {
                        let guard = lock.lock().unwrap();
                        if *guard {
                            break;
                        }
                        let (guard, _) = cvar.wait_timeout(guard, flush_tick).unwrap();
                        if *guard {
                            break;
                        }
                        drop(guard);

                        // Persist any buffered foreground overlay size/mtime updates promptly.
                        let result = monitor.flush_all_dirty();
                        monitor.maintenance.lock().unwrap().record_flush(&result);

                        // Keep WAL bounded off the foreground dispatcher threads.
                        if last_checkpoint.elapsed() >= checkpoint_interval {
                            last_checkpoint = std::time::Instant::now();
                            let result = m_adapter.backend().checkpoint_wal();
                            let mut stats = monitor.maintenance.lock().unwrap();
                            stats.checkpoint = Some(stats.record("checkpoint", result.err().as_ref().map(|e| e as _)));
                        }
                    }
                })
            };

            // Spawn separate background cold-file deduplication thread when enabled.
            let mut collector = store.gc_readers.as_ref().map(|_| crate::store::auto_gc::Collector::default());
            if collector.is_some() {
                pipe_backend.maintenance.lock().unwrap().auto_gc = Some(Default::default());
            }
            let dedup_handle = if opts.dedup_interval_secs > 0 || collector.is_some() {
                let d_store = Arc::clone(&store);
                let d_adapter = Arc::clone(&adapter);
                let monitor = Arc::clone(&pipe_backend);
                let d_stop = Arc::clone(&stop_pair);
                let d_stop_flag = Arc::clone(&stop_flag);
                let d_ws = ws_name_owned.clone();
                let d_busy = Arc::clone(&dedup_in_progress);
                let dedup_interval = Duration::from_secs(opts.dedup_interval_secs);
                let idle = opts.dedup_idle_secs;
                Some(std::thread::spawn(move || {
                    let (lock, cvar) = &*d_stop;
                    let gc_interval = Duration::from_secs(60);
                    let mut last_gc = std::time::Instant::now();
                    let mut last_dedup = last_gc;
                    loop {
                        let guard = lock.lock().unwrap();
                        if *guard {
                            break;
                        }
                        let since_dedup = if dedup_interval.is_zero() { Duration::MAX }
                            else { dedup_interval.saturating_sub(last_dedup.elapsed()) };
                        let since_gc = if collector.is_some() { gc_interval.saturating_sub(last_gc.elapsed()) }
                            else { Duration::MAX };
                        let (guard, _) = cvar.wait_timeout(guard, since_gc.min(since_dedup)).unwrap();
                        if *guard {
                            break;
                        }
                        drop(guard);

                        let gc_due = collector.is_some() && last_gc.elapsed() >= gc_interval;
                        let dedup_due = !dedup_interval.is_zero() && last_dedup.elapsed() >= dedup_interval;
                        if gc_due { last_gc = std::time::Instant::now(); }
                        if dedup_due { last_dedup = std::time::Instant::now(); }
                        let Some(_dedup_guard) = DedupBusyGuard::try_acquire(&d_busy) else {
                            continue;
                        };
                        if let Some(gc) = collector.as_mut().filter(|_| gc_due) {
                            let result = gc.tick(&d_store, &d_stop_flag);
                            let mut stats = monitor.maintenance.lock().unwrap();
                            stats.record("auto_gc", result.as_ref().err().map(|e| e as _));
                            stats.auto_gc = Some(gc.stats.clone());
                        }
                        if !dedup_due || d_stop_flag.load(Ordering::Relaxed) {
                            continue;
                        }
                        let start = std::time::Instant::now();
                        let result = d_store.dedup_mounted(&d_ws, idle, |w, inode| {
                            d_stop_flag.load(Ordering::Relaxed)
                                || (w == ws_id
                                    && (d_adapter.has_open_handles(inode)
                                        || d_adapter.backend().is_file_dirty(inode)))
                        });
                        last_dedup = std::time::Instant::now();
                        monitor.maintenance.lock().unwrap().record_dedup(start, &result);
                        match result {
                            Ok(sum) => {
                                if sum.deduped_files > 0 {
                                    eprintln!(
                                        "[dedup] `{}`: {} files -> {:.1} MiB reclaimed ({:.1} MiB new stored)",
                                        d_ws,
                                        sum.deduped_files,
                                        sum.reclaimed_overlay_bytes as f64 / (1024.0 * 1024.0),
                                        sum.stored_bytes as f64 / (1024.0 * 1024.0),
                                    );
                                }
                            }
                            Err(err) => {
                                eprintln!("[dedup] `{d_ws}` error: {err}");
                            }
                        }
                    }
                }))
            } else {
                None
            };

            // Start Windows named-pipe control server on a background thread.
            #[cfg(windows)]
            let (pipe_handle, pipe_ready_rx) = {
                let (tx, rx) = std::sync::mpsc::channel();
                let p_name = pipe_name.clone();
                let p_adapter = Arc::clone(&adapter);
                let p_store = Arc::clone(&store);
                let p_backend = Arc::clone(&pipe_backend);
                let p_ws = ws_name_owned.clone();
                let p_stop = Arc::clone(&stop_pair);
                let p_flag = Arc::clone(&stop_flag);
                let p_busy = Arc::clone(&dedup_in_progress);
                let cached_root = (opts.info_timeout_ms == u32::MAX).then_some(mp_clone);
                let handle = std::thread::spawn(move || {
                    win_pipe::serve_pipe(
                        &p_name,
                        ws_id,
                        &p_ws,
                        &p_store,
                        &p_adapter,
                        Some(p_backend),
                        &p_stop,
                        &p_flag,
                        &p_busy,
                        cached_root.as_deref(),
                        Some(tx),
                    );
                });
                (handle, rx)
            };

            #[cfg(windows)]
            let ready = pipe_ready_rx.recv_timeout(Duration::from_secs(5)).is_ok();
            #[cfg(not(windows))]
            let ready = true;
            if ready {
                if profile {
                    let ready_ms = elapsed_ms();
                    // The backend breakdown is nested, not additional elapsed time.
                    let sample = serde_json::json!({
                        "open_ms": opened,
                        "register_ms": registered - opened,
                        "backend_ms": backend_ready - registered,
                        "backend": startup,
                        "prepare_ms": before_winfsp - backend_ready,
                        "winfsp_ms": serving - before_winfsp,
                        "workers_ms": ready_ms - serving,
                        "ready_ms": ready_ms,
                    });
                    eprintln!("[startup] {sample}");
                }
                write_ready_signal(&format!("OK\n{mounted_banner}\n"));
            } else {
                *serve_error_inner.lock().unwrap() = Some("mount control pipe did not start".into());
                *stop_pair.0.lock().unwrap() = true;
                stop_pair.1.notify_all();
            }

            // Wait until signaled to stop (via `umount` pipe command or Ctrl-C).
            {
                let (lock, cvar) = &*stop_pair;
                let mut stopped = lock.lock().unwrap();
                while !*stopped {
                    stopped = cvar.wait(stopped).unwrap();
                }
            }

            stop_flag.store(true, Ordering::SeqCst);
            let mut worker_failed = maint_handle.join().is_err();
            if let Some(h) = dedup_handle {
                worker_failed |= h.join().is_err();
            }
            #[cfg(windows)]
            {
                // Wake blocked ConnectNamedPipe if needed and join cleanly.
                let _ = win_pipe::send_command(&pipe_name, "ping");
                worker_failed |= pipe_handle.join().is_err();
            }
            if worker_failed {
                *serve_error_inner.lock().unwrap() = Some("mount worker failed during shutdown".into());
            }
            Ok(())
        },
    )
    .map_err(|e| Error::Other(format!("WinFsp mount failed: {e:?}")))?;

    // No new writes can arrive after WinFsp has stopped the dispatcher.
    let mut backend = Arc::try_unwrap(backend)
        .map_err(|_| Error::Other("workspace backend is still in use after shutdown".into()))?;
    backend.finish()?;
    if let Some(msg) = serve_error.lock().unwrap().take() {
        return Err(Error::Other(msg));
    }
    if report.create != 0 {
        return Err(Error::Other(format!(
            "WinFsp FspFileSystemCreate failed with NTSTATUS 0x{:08x}",
            report.create as u32
        )));
    }
    if report.mount != 0 && opts.mount_manager {
        let reason = if report.mount == 1223 {
            "已取消 UAC 授权".to_owned()
        } else if report.mount == 5 {
            "访问被拒绝。增强模式需要当前登录账号具备管理员权限，并使用同一账号确认 UAC。请同时检查挂载目录权限。".to_owned()
        } else {
            std::io::Error::from_raw_os_error(report.mount).to_string()
        };
        return Err(Error::Other(format!("Mount Manager 注册失败 ({:#x}): {reason}", report.mount)));
    }
    if report.mount != 0 {
        return Err(Error::Other(format!(
            "WinFsp FspFileSystemSetMountPoint failed with NTSTATUS 0x{:08x}",
            report.mount as u32
        )));
    }
    if report.start != 0 {
        return Err(Error::Other(format!(
            "WinFsp FspFileSystemStartDispatcher failed with NTSTATUS 0x{:08x}",
            report.start as u32
        )));
    }
    if report.unmount != 0 || !report.released_after_delete {
        return Err(Error::Other(format!("WinFsp failed to release mount point (status {:#x})", report.unmount)));
    }
    if report.dispatcher_result != 0 {
        return Err(Error::Other(format!(
            "WinFsp dispatcher exited with NTSTATUS 0x{:08x}",
            report.dispatcher_result as u32
        )));
    }
    Ok(())
}

/// Sends an unmount request to a running `dedupfs mount` instance for `mount_point`.
pub fn request_umount(mount_point: &Path, force: bool) -> Result<String> {
    let rec_path = record_path(mount_point);
    if !rec_path.exists() {
        return Err(Error::NotFound(format!(
            "no active dedupfs mount record for {}",
            mount_point.display()
        )));
    }
    let raw = fs::read_to_string(&rec_path)?;
    let record: MountRecord = serde_json::from_str(&raw)
        .map_err(|e| Error::Corrupt(format!("bad mount record: {e}")))?;

    #[cfg(windows)]
    {
        let process = win_pipe::open_daemon(record.pid)?;
        let cmd = if force { "umount-force" } else { "umount" };
        let reply = win_pipe::send_command(&record.pipe_name, cmd)?;
        if let Some(err_msg) = reply.strip_prefix("ERR ") {
            return Err(Error::Other(err_msg.trim().to_owned()));
        }
        if reply.trim() != "OK unmounting" {
            return Err(Error::Other("unexpected unmount response".into()));
        }
        win_pipe::wait_for_exit(&process, Duration::from_secs(60))?;
        if record.lock_held() {
            return Err(Error::Other("mount lock still held after daemon exit".into()));
        }
        Ok("OK unmounted".to_owned())
    }
    #[cfg(not(windows))]
    {
        let _ = (record, force);
        Err(Error::Other("umount control pipe is Windows-only".into()))
    }
}

#[cfg(windows)]
pub(crate) mod win_pipe {
    use super::*;
    use std::ffi::c_void;
    use std::fs::OpenOptions;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::time::Instant;

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_UNLIMITED_INSTANCES: u32 = 255;
    const INVALID_HANDLE_VALUE: isize = -1;
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PIPE_BUSY: u32 = 231;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const PIPE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
    const PIPE_NOT_FOUND_RETRY: Duration = Duration::from_millis(500);

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_buf_size: u32,
            in_buf_size: u32,
            default_timeout: u32,
            security_attrs: *const c_void,
        ) -> *mut c_void;
        fn ConnectNamedPipe(handle: *mut c_void, overlapped: *mut c_void) -> i32;
        fn WaitNamedPipeW(name: *const u16, timeout_ms: u32) -> i32;
        fn FlushFileBuffers(handle: *mut c_void) -> i32;
        fn DisconnectNamedPipe(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
        fn PeekNamedPipe(handle: *mut c_void, buf: *mut c_void, len: u32, read: *mut u32,
                         available: *mut u32, left: *mut u32) -> i32;
    }

    pub(super) fn open_daemon(pid: u32) -> Result<std::os::windows::io::OwnedHandle> {
        // Hold the exact process across the request, even if Windows later reuses its PID.
        let handle = unsafe { OpenProcess(0x0010_0000 | 0x1000, 0, pid) }; // SYNCHRONIZE | QUERY_LIMITED_INFORMATION
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) })
    }

    pub(super) fn wait_for_exit(process: &std::os::windows::io::OwnedHandle, timeout: Duration) -> Result<()> {
        let handle = process.as_raw_handle();
        match unsafe { WaitForSingleObject(handle, timeout.as_millis() as u32) } {
            0 => {}
            258 => return Err(Error::Other("卸载等待超时，尚未确认挂载服务退出，请刷新状态".into())),
            _ => return Err(std::io::Error::last_os_error().into()),
        }
        let mut code = 0;
        if unsafe { GetExitCodeProcess(handle, &mut code) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if code != 0 {
            return Err(Error::Other(format!("挂载服务异常退出（{code}），请检查挂载日志和刷盘结果")));
        }
        Ok(())
    }

    fn create_pipe_instance(wide: &[u16], descriptor: &[u8], first: bool) -> Option<fs::File> {
        #[repr(C)]
        struct SecurityAttributes {
            size: u32,
            descriptor: *const c_void,
            inherit: i32,
        }
        if descriptor.is_empty() {
            return None;
        }
        let security = SecurityAttributes {
            size: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: descriptor.as_ptr().cast(),
            inherit: 0,
        };
        let raw = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 },
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                std::ptr::from_ref(&security).cast(),
            )
        };
        if raw as isize == INVALID_HANDLE_VALUE || raw.is_null() {
            None
        } else {
            // Wrap handle in File so it always closes cleanly on drop.
            Some(unsafe { fs::File::from_raw_handle(raw) })
        }
    }

    fn reply_and_disconnect(pipe_file: &mut fs::File, response: &str) {
        let _ = pipe_file.write_all(response.as_bytes());
        let _ = pipe_file.flush();
        let raw = pipe_file.as_raw_handle();
        unsafe {
            FlushFileBuffers(raw);
            DisconnectNamedPipe(raw);
        }
    }

    fn reap_finished(handles: &mut Vec<std::thread::JoinHandle<()>>) {
        let mut i = 0;
        while i < handles.len() {
            if handles[i].is_finished() {
                let _ = handles.swap_remove(i).join();
            } else {
                i += 1;
            }
        }
    }

    fn prepare_unmount(
        adapter: &fs_winfsp::DynAdapter,
        cached_root: Option<&Path>,
        force: bool,
    ) -> std::result::Result<(), String> {
        use fs_winfsp::admission::{Quiesce, QuiesceKind};
        use std::os::windows::fs::OpenOptionsExt;

        let busy = |n| format!("{n} open file handle(s); close files or pass --force");
        let (files, _) = adapter.open_handle_kinds();
        if files != 0 && !force {
            return Err(busy(files));
        }
        let Some(point) = cached_root else {
            return Ok(());
        };

        // WinFsp flush.c treats a root directory flush as a volume flush. With
        // infinite caching, even a closed file's Write may not have arrived yet.
        // Open the root before closing admission. "R:" alone is drive-relative.
        let root = is_drive_letter_mount(point)
            .map(|drive| PathBuf::from(format!("{drive}\\")))
            .unwrap_or_else(|| point.to_owned());
        const FILE_WRITE_DATA: u32 = 2;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let volume = fs::OpenOptions::new()
            .access_mode(FILE_WRITE_DATA)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(root)
            .map_err(|e| format!("cannot open mount root for flush: {e}"))?;

        let closing = match adapter.quiesce(QuiesceKind::Switch, Duration::from_secs(5)) {
            Quiesce::Quiesced(guard) => Some(guard),
            Quiesce::HandlesOpen { .. } if force => None,
            Quiesce::HandlesOpen { files, .. } => return Err(busy(files)),
            Quiesce::TimedOut { .. } => return Err("opens still in progress; retry unmount".into()),
        };
        volume.sync_all().map_err(|e| format!("volume flush failed: {e}"))?;
        // On error Drop reopens admission. On success keep it closed until the
        // dispatcher stops. The guard holds only a reference to this mount's gate.
        std::mem::forget(closing);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn serve_pipe(
        pipe_name: &str,
        ws_id: u64,
        ws_name: &str,
        store: &Arc<DedupStore>,
        adapter: &Arc<fs_winfsp::DynAdapter>,
        rm_backend: Option<Arc<super::DedupWorkspaceBackend>>,
        stop_pair: &Arc<(Mutex<bool>, Condvar)>,
        stop_flag: &Arc<AtomicBool>,
        dedup_in_progress: &Arc<AtomicBool>,
        cached_root: Option<&Path>,
        mut pipe_ready: Option<std::sync::mpsc::Sender<()>>,
    ) {
        let wide: Vec<u16> = std::ffi::OsStr::new(pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let started = Instant::now();
        let mut active_dedup_handle: Option<std::thread::JoinHandle<()>> = None;
        let mut cp_handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
        let cp_lock = Arc::new(Mutex::new(()));
        let mut next_pipe: Option<fs::File> = None;
        let descriptor = adapter.private_descriptor()
            .unwrap_or_else(|| fs_winfsp::callbacks::volume_descriptor());

        while !stop_flag.load(Ordering::Relaxed) {
            reap_finished(&mut cp_handles);

            let mut pipe_file = match next_pipe.take().or_else(|| {
                create_pipe_instance(&wide, descriptor, pipe_ready.is_some())
            }) {
                Some(f) => f,
                None => {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            if let Some(tx) = pipe_ready.take() {
                let _ = tx.send(());
            }
            let raw = pipe_file.as_raw_handle();
            let connected = unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) } != 0
                || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;

            // Keep a listening instance open at all times before serving or closing this one so
            // back-to-back callers (such as `ping` immediately followed by `cp`) never see zero
            // pipe instances (`ERROR_FILE_NOT_FOUND`) or a single busy instance (`ERROR_PIPE_BUSY`).
            if !stop_flag.load(Ordering::Relaxed) {
                next_pipe = create_pipe_instance(&wide, descriptor, false);
            }

            if !connected {
                continue;
            }
            let mut line = String::new();
            {
                let mut reader = BufReader::new(&pipe_file);
                let _ = reader.read_line(&mut line);
            }
            let cmd = line.trim();

            if let Some(request) = cmd.strip_prefix("cache ") {
                let Ok((pid, action)) = serde_json::from_str::<(u32, super::CacheAction)>(request) else {
                    reply_and_disconnect(&mut pipe_file, "ERR invalid cache action\n");
                    continue;
                };
                if pid != std::process::id() {
                    reply_and_disconnect(&mut pipe_file, "ERR mount changed, refresh and retry\n");
                    continue;
                }
                let packs = store.packs();
                match action {
                    super::CacheAction::Clear => packs.adjust_cache(None),
                    super::CacheAction::TrimHandles => packs.trim_idle_readers(),
                    super::CacheAction::Resize(bytes) => packs.adjust_cache(Some(bytes)),
                }
                let stats = serde_json::to_string(&packs.cache_stats()).unwrap();
                reply_and_disconnect(&mut pipe_file, &format!("OK {stats}\n"));
                continue;
            }

            // N8 / M7: Run `dedup [idle_secs]` asynchronously while enforcing single-flight via
            // `dedup_in_progress` (returning `ERR busy` immediately on conflict instead of waiting
            // 5s on `pack.lock`) and tracking the `JoinHandle` so unmount joins it cleanly.
            if cmd == "dedup" || cmd.starts_with("dedup ") {
                if dedup_in_progress
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    reply_and_disconnect(&mut pipe_file, "ERR busy: dedup already in progress\n");
                    continue;
                }
                if let Some(prev) = active_dedup_handle.take() {
                    let _ = prev.join();
                }
                struct PipeDedupReset(Arc<AtomicBool>);
                impl Drop for PipeDedupReset {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let busy_reset = PipeDedupReset(Arc::clone(dedup_in_progress));
                let idle_secs: u64 = cmd
                    .strip_prefix("dedup")
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .unwrap_or(0);
                let d_store = Arc::clone(store);
                let d_adapter = Arc::clone(adapter);
                let d_ws = ws_name.to_owned();
                let monitor = rm_backend.clone();
                active_dedup_handle = Some(std::thread::spawn(move || {
                    let _busy_guard = busy_reset;
                    let result = match &monitor {
                        Some(backend) => backend.flush_all_dirty(),
                        None => d_adapter.backend().flush(),
                    };
                    if let Some(m) = &monitor {
                        m.maintenance.lock().unwrap().record_flush(&result);
                    }
                    if let Err(e) = result {
                        reply_and_disconnect(&mut pipe_file, &format!("ERR flush failed: {e:?}\n"));
                        return;
                    }
                    let start = Instant::now();
                    let result = d_store.dedup_mounted(
                        &d_ws,
                        idle_secs,
                        |w, inode| {
                            w == ws_id
                                && (d_adapter.has_open_handles(inode)
                                    || d_adapter.backend().is_file_dirty(inode))
                        },
                    );
                    if let Some(m) = &monitor {
                        m.maintenance.lock().unwrap().record_dedup(start, &result);
                    }
                    let response = match result {
                        Ok(s) => format!(
                            "OK deduped_files={} reclaimed_bytes={} idle_secs={}\n",
                            s.deduped_files, s.reclaimed_overlay_bytes, idle_secs
                        ),
                        Err(e) => format!("ERR {e}\n"),
                    };
                    reply_and_disconnect(&mut pipe_file, &response);
                }));
                continue;
            }

            // `cp` runs INSIDE the mount process on purpose: only that process owns this
            // workspace's dentry/inode caches and its batch-reserved `next_inode` window, so a
            // copy performed here is immediately visible through the mount instead of hiding
            // behind a negative dentry cache until eviction. Run it on a worker thread (serialized
            // by `cp_lock`) so slow copies never stall `ping` / `status` / queued commands.
            if cmd.starts_with("cp\t") {
                let req = cmd.to_owned();
                let c_adapter = Arc::clone(adapter);
                let backend = rm_backend.clone();
                let c_lock = Arc::clone(&cp_lock);
                cp_handles.push(std::thread::spawn(move || {
                    let _guard = c_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let response = cp_via_pipe(&c_adapter, &req, backend.as_deref(), &mut pipe_file);
                    reply_and_disconnect(&mut pipe_file, &response);
                }));
                continue;
            }

            let reporting = cmd.strip_prefix("rm-progress\t");
            if let Some(rel) = reporting.or_else(|| cmd.strip_prefix("rm\t")) {
                let rel_owned = rel.to_owned();
                let with_progress = reporting.is_some();
                let c_adapter = Arc::clone(adapter);
                let c_backend = rm_backend.clone();
                let c_lock = Arc::clone(&cp_lock);
                cp_handles.push(std::thread::spawn(move || {
                    let _guard = c_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let is_open = |inode| c_adapter.has_open_handles(inode);
                    let result = match c_backend {
                        Some(ref b) if with_progress => b.remove_tree_with_progress(&rel_owned, is_open, |p| {
                            let _ = writeln!(pipe_file, "remove {}", serde_json::json!(p));
                        }),
                        Some(ref b) => b.remove_tree(&rel_owned, is_open),
                        None => return reply_and_disconnect(&mut pipe_file, "ERR fast rm is not supported by this mount backend\n"),
                    };
                    let response = match result {
                        Ok(s) => format!(
                            "OK files={} dirs={} bytes={} overlay_bytes={} released_chunks={}\n",
                            s.files, s.dirs, s.bytes, s.overlay_bytes, s.released_chunks
                        ),
                        Err(e) => format!("ERR {e}\n"),
                    };
                    reply_and_disconnect(&mut pipe_file, &response);
                }));
                continue;
            }

            let response = match cmd {
                "ping" => "OK pong\n".to_owned(),
                "meta" => {
                    let stats = rm_backend.as_ref().and_then(|b| b.resident_stats());
                    format!("OK {}\n", serde_json::to_string(&stats).unwrap())
                }
                "metrics" if rm_backend.is_some() => {
                    let backend = rm_backend.as_ref().unwrap();
                    let (open_files, open_dirs) = adapter.open_handle_kinds();
                    let (dirty_inodes, dirty_logical_bytes) = backend.dirty_stats();
                    let wal = store.root().join(format!("{}-wal", crate::meta::META_FILE));
                    let callbacks = fs_winfsp::profile::snapshot();
                    let stats = RuntimeStats {
                        timings: callbacks.as_ref().map(|_| {
                            let mut times = fs_winfsp::profile::timings();
                            times.extend(crate::io_profile::stages());
                            times
                        }),
                        counts: callbacks.as_ref().map(|_| {
                            let mut counts = fs_winfsp::profile::counts();
                            counts.extend(crate::io_profile::counts());
                            counts
                        }),
                        handles: callbacks.as_ref().map(|_| HandleStats::sample(store)),
                        callbacks,
                        uptime_secs: started.elapsed().as_secs(),
                        open_files,
                        open_dirs,
                        cache: store.packs().cache_stats(),
                        dirty_inodes,
                        dirty_logical_bytes,
                        overlay: store.overlay_counts(ws_id),
                        wal_bytes: fs::metadata(wal).ok().map(|m| m.len()),
                        checkpoint_pending: backend.checkpoint_pending.load(Ordering::Relaxed),
                        dedup_running: dedup_in_progress.load(Ordering::Relaxed),
                        maintenance: backend.maintenance.lock().unwrap().clone(),
                    };
                    format!("OK {}\n", serde_json::to_string(&(backend.resident_stats(), stats)).unwrap())
                }
                "status" => {
                    let (files, dirs) = adapter.open_handle_kinds();
                    format!("OK workspace={ws_name} open_files={files} open_dirs={dirs}\n")
                }
                "umount" | "umount-force" => {
                    let force = cmd == "umount-force";
                    let prepare = || prepare_unmount(adapter, cached_root, force);
                    #[cfg(feature = "bench-unity-db")]
                    let prepare = || match &rm_backend {
                        Some(b) => b.prepare_unity_stop(prepare),
                        None => prepare(),
                    };
                    if let Err(err) = prepare() {
                        format!("ERR {err}\n")
                    } else {
                        let (lock, cvar) = &**stop_pair;
                        *lock.lock().unwrap() = true;
                        cvar.notify_all();
                        stop_flag.store(true, Ordering::SeqCst);
                        "OK unmounting\n".to_owned()
                    }
                }
                other => format!("ERR unknown command {other:?}\n"),
            };

            reply_and_disconnect(&mut pipe_file, &response);
        }

        // Stop accepting new clients immediately before waiting on in-flight workers.
        drop(next_pipe);

        // M7: Wait for any in-flight pipe-triggered `dedup` or `cp` threads to finish cleanly
        // before `run_mount` completes unmount and drops `DedupWorkspaceBackend`.
        if let Some(handle) = active_dedup_handle.take() {
            let _ = handle.join();
        }
        for handle in cp_handles {
            let _ = handle.join();
        }
    }

    /// Serves one `cp\t<flags>\t<src>\t<dst>` control request on the mount's own backend.
    ///
    /// The copy runs in the mount process because that process owns the workspace's caches and its
    /// batch-reserved inode window. The reply is an `OK`/`ERR` line, one `detail` line per failed
    /// entry, and an explicit `end` terminator.
    fn cp_via_pipe(
        adapter: &Arc<fs_winfsp::DynAdapter>,
        request: &str,
        backend: Option<&DedupWorkspaceBackend>,
        pipe: &mut (impl Write + Send),
    ) -> String {
        let mut fields = request.splitn(4, '\t').skip(1);
        let flags = fields.next().unwrap_or("");
        let src = fields.next().unwrap_or("");
        let dst = fields.next().unwrap_or("");
        if src.is_empty() || dst.is_empty() {
            return "ERR cp needs a source and a destination\nend\n".to_owned();
        }
        let opts = crate::copy::options_from_flags(flags);
        let outcome = if let Some(backend) = backend.filter(|_| flags.contains('p')) {
            backend.copy_bytes_with_progress(src.as_bytes(), dst.as_bytes(), opts, |p| {
                // A disconnected viewer must not change transaction semantics.
                if flags.contains('n') {
                    let _ = writeln!(pipe, "nodes {}", serde_json::json!(p));
                } else {
                    let _ = writeln!(pipe, "progress {} {}", p.files, p.overlay_bytes);
                }
            })
        } else {
            adapter.backend().copy_in_place(
                &fs_winfsp::ops::Path::new(src.as_bytes()),
                &fs_winfsp::ops::Path::new(dst.as_bytes()),
                opts.into(),
            )
        };
        match outcome {
            Ok(outcome) => {
                let mut out = format!("OK {}\n", crate::copy::outcome_line(&outcome));
                for err in &outcome.errors {
                    out.push_str(&format!("detail {err}\n"));
                }
                // Explicit terminator: the client must not infer "the reply ended" from the pipe
                // disconnecting, which would make a truncated response look complete.
                out.push_str("end\n");
                out
            }
            Err(e) => format!("ERR {e:?}\nend\n"),
        }
    }

    fn open_pipe(pipe_name: &str, retry_not_found: Duration) -> Result<fs::File> {
        let wide: Vec<u16> = std::ffi::OsStr::new(pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let start = Instant::now();
        let busy_deadline = start + PIPE_BUSY_TIMEOUT;
        let not_found_deadline = start + retry_not_found;

        loop {
            match OpenOptions::new().read(true).write(true).open(pipe_name) {
                Ok(pipe) => return Ok(pipe),
                Err(e) => match e.raw_os_error().map(|code| code as u32) {
                    Some(ERROR_PIPE_BUSY) => {
                        let now = Instant::now();
                        if now >= busy_deadline {
                            return Err(Error::Other(format!(
                                "connect mount pipe {pipe_name}: {e}"
                            )));
                        }
                        let wait_ms = busy_deadline
                            .saturating_duration_since(now)
                            .as_millis()
                            .clamp(1, 5_000) as u32;
                        let waited = unsafe { WaitNamedPipeW(wide.as_ptr(), wait_ms) };
                        if waited == 0 {
                            let wait_err = unsafe { GetLastError() };
                            if wait_err == ERROR_FILE_NOT_FOUND {
                                if !retry_not_found.is_zero() && Instant::now() < not_found_deadline
                                {
                                    std::thread::sleep(Duration::from_millis(5));
                                    continue;
                                }
                                return Err(Error::Other(format!(
                                    "connect mount pipe {pipe_name}: {e}"
                                )));
                            }
                            if Instant::now() >= busy_deadline {
                                return Err(Error::Other(format!(
                                    "connect mount pipe {pipe_name}: {e}"
                                )));
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    Some(ERROR_FILE_NOT_FOUND)
                        if !retry_not_found.is_zero() && Instant::now() < not_found_deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    _ => {
                        return Err(Error::Other(format!(
                            "connect mount pipe {pipe_name}: {e}"
                        )));
                    }
                },
            }
        }
    }

    pub(super) fn send_remove(
        pipe_name: &str,
        request: &str,
        report: impl FnMut(RemoveProgress),
    ) -> Result<Option<String>> {
        let mut pipe = open_pipe(pipe_name, PIPE_NOT_FOUND_RETRY)?;
        writeln!(pipe, "{request}")?;
        read_remove(BufReader::new(pipe), request, report)
    }

    fn read_remove(
        mut reader: impl BufRead,
        request: &str,
        mut report: impl FnMut(RemoveProgress),
    ) -> Result<Option<String>> {
        let mut started = false;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            if !line.ends_with('\n') {
                return Err(Error::Other("incomplete remove reply".into()));
            }
            if let Some(data) = line.strip_prefix("remove ") {
                started = true;
                report(serde_json::from_str(data)
                    .map_err(|_| Error::Other("invalid remove progress".into()))?);
                continue;
            }
            // Only a legacy daemon's explicit rejection is safe to retry. A lost
            // response may mean deletion already committed.
            if !started && line.trim_end() == format!("ERR unknown command {request:?}") {
                return Ok(None);
            }
            return rm_result(&line).map(Some);
        }
    }

    pub fn send_command(pipe_name: &str, cmd: &str) -> Result<String> {
        // `ping` probes potentially stale mount records (and wakes the accept loop on shutdown),
        // so fail immediately on ERROR_FILE_NOT_FOUND while still waiting on ERROR_PIPE_BUSY.
        // Control commands (`dedup`, `umount`, `status`) tolerate a brief gap (e.g. against an
        // older running mount daemon that closes its pipe between requests).
        let retry_not_found = if matches!(cmd, "ping" | "meta") {
            Duration::ZERO
        } else {
            PIPE_NOT_FOUND_RETRY
        };
        let mut pipe = open_pipe(pipe_name, retry_not_found)?;
        pipe.write_all(format!("{cmd}\n").as_bytes())?;
        pipe.flush()?;
        // Cached unmount may need to drain many loose files before acknowledging.
        if matches!(cmd, "umount" | "umount-force") {
            return read_control_reply(&mut pipe, Duration::from_secs(60));
        }
        if matches!(cmd, "ping" | "meta" | "status" | "metrics") {
            return read_control_reply(&mut pipe, Duration::from_secs(2));
        }
        if cmd.starts_with("cache ") {
            return read_control_reply(&mut pipe, Duration::from_secs(15));
        }
        // File operations may legitimately take minutes.
        let mut resp = String::new();
        BufReader::new(pipe).read_line(&mut resp)?;
        if !resp.ends_with('\n') {
            return Err(Error::Other("incomplete mount response".into()));
        }
        Ok(resp)
    }

    fn read_control_reply(pipe: &mut fs::File, timeout: Duration) -> Result<String> {
        use std::io::Read;
        use std::ptr::null_mut;
        let deadline = Instant::now() + timeout;
        let mut bytes = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let mut available = 0;
            // This client is the only reader. Consume only bytes already buffered, including
            // partial lines, so an unresponsive daemon cannot hang GUI refresh or unmount.
            if unsafe { PeekNamedPipe(pipe.as_raw_handle(), null_mut(), 0, null_mut(), &mut available, null_mut()) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if available != 0 {
                let len = buf.len().min(available as usize);
                pipe.read_exact(&mut buf[..len])?;
                bytes.extend_from_slice(&buf[..len]);
                if bytes.len() > 65536 {
                    return Err(Error::Other("oversized mount response".into()));
                }
                if bytes.ends_with(b"\n") {
                    return String::from_utf8(bytes).map_err(|_| Error::Other("invalid mount response".into()));
                }
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
            if Instant::now() >= deadline {
                return Err(Error::Other("挂载服务响应超时，请刷新状态".into()));
            }
        }
    }

    /// Sends a request whose reply spans several lines and reads up to the server's `end`
    /// terminator, so a truncated reply can never be mistaken for a complete one.
    pub fn send_all_command(
        pipe_name: &str,
        cmd: &str,
        mut progress: Option<&mut dyn FnMut(CopyProgress)>,
    ) -> Result<String> {
        let mut pipe = open_pipe(pipe_name, PIPE_NOT_FOUND_RETRY)?;
        pipe.write_all(format!("{cmd}\n").as_bytes())?;
        pipe.flush()?;
        let mut out = String::new();
        let mut reader = BufReader::new(pipe);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Err(Error::Other("incomplete copy reply".into()));
            }
            let trimmed = line.trim_end();
            if trimmed == "end" {
                return Ok(out);
            }
            if let Some(msg) = trimmed.strip_prefix("nodes ") {
                if let Some(report) = progress.as_mut() {
                    report(serde_json::from_str(msg)
                        .map_err(|_| Error::Other("invalid node progress".into()))?);
                }
            } else if let Some(msg) = trimmed.strip_prefix("progress ") {
                if let Some(report) = progress.as_mut() {
                    let (files, bytes) = msg.split_once(' ')
                        .and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))
                        .ok_or_else(|| Error::Other("invalid copy progress".into()))?;
                    report(CopyProgress { files, overlay_bytes: bytes, ..Default::default() });
                }
            } else {
                out.push_str(&line);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::meta::{StoreConfig, ROOT_INODE};
        use fs_winfsp::ops::{CopyPolicy, WorkspaceOps};
        use std::sync::atomic::AtomicU64;

        #[test]
        fn maintenance_preserves_last_failure_after_recovery() {
            let mut stats = Maintenance::default();
            stats.record_dedup(Instant::now(), &Err(Error::Other("test fault".into())));
            stats.record_flush(&Ok(()));
            assert_eq!(stats.errors, 1);
            assert!(stats.last_error.unwrap().1.contains("test fault"));
            assert!(stats.flush.unwrap().1);
            assert!(stats.dedup.unwrap().2.is_none());
        }

        #[test]
        fn control_requires_descriptor_and_exclusive_first_instance() {
            let name = format!(r"\\.\pipe\dedupfs-private-{}", std::process::id());
            let wide = std::ffi::OsStr::new(&name).encode_wide().chain([0]).collect::<Vec<_>>();
            let acl = fs_winfsp::callbacks::volume_descriptor();
            assert!(create_pipe_instance(&wide, &[], true).is_none());
            let _first = create_pipe_instance(&wide, acl, true).unwrap();
            assert!(create_pipe_instance(&wide, acl, true).is_none());
            assert!(create_pipe_instance(&wide, acl, false).is_some());
        }

        #[test]
        fn control_never_accepts_partial_or_stalled_responses() {
            let name = format!(r"\\.\pipe\dedupfs-stalled-{}", std::process::id());
            let wide = std::ffi::OsStr::new(&name).encode_wide().chain([0]).collect::<Vec<_>>();
            let mut server = create_pipe_instance(&wide, fs_winfsp::callbacks::volume_descriptor(), false).unwrap();
            let mut client = open_pipe(&name, Duration::ZERO).unwrap();
            server.write_all(b"OK unmounting").unwrap();
            let err = read_control_reply(&mut client, Duration::from_millis(30)).unwrap_err();
            assert!(err.to_string().contains("超时"));
            drop(server);
            assert!(read_control_reply(&mut client, Duration::from_secs(1)).is_err());
        }

        #[test]
        fn wait_rejects_timeout_and_abnormal_exit() {
            let current = open_daemon(std::process::id()).unwrap();
            assert!(wait_for_exit(&current, Duration::ZERO).is_err());
            let mut child = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "exit 7"]).spawn().unwrap();
            let process = open_daemon(child.id()).unwrap();
            child.wait().unwrap();
            let err = wait_for_exit(&process, Duration::from_secs(1)).unwrap_err();
            assert!(err.to_string().contains('7'));
        }

        fn temp_store(label: &str) -> PathBuf {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let dir = std::env::temp_dir().join(format!(
                "fs-dedup-pipe-{label}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let src = dir.join("src");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join("Big.bin"), vec![0x5Au8; 300_000]).unwrap();
            let store_dir = dir.join("store");
            let store = DedupStore::init(&store_dir, StoreConfig::default()).unwrap();
            store.import_dir(&src, "ws", 2, None).unwrap();
            store_dir
        }

        fn backend_for(store_dir: &Path) -> Arc<crate::DedupWorkspaceBackend> {
            Arc::new(
                crate::DedupWorkspaceBackend::open(DedupStore::open(store_dir).unwrap(), "ws")
                    .unwrap(),
            )
        }

        fn list_root(backend: &crate::DedupWorkspaceBackend) -> Vec<String> {
            backend
                .read_dir(ROOT_INODE)
                .unwrap()
                .into_iter()
                .map(|e| String::from_utf8_lossy(&e.name).into_owned())
                .collect()
        }

        /// A copy made on a backend that already has the directory cached must be visible
        /// immediately, both in the listing and in a by-name open.
        ///
        /// `read_dir` marks a directory `complete = true` and then answers lookups for absent
        /// names from RAM, so a copy that only commits rows leaves the new name invisible to the
        /// live mount until the cache happens to be evicted.
        #[test]
        fn copy_is_visible_to_a_backend_that_already_listed_the_directory() {
            let store_dir = temp_store("visible");
            let backend = backend_for(&store_dir);
            assert_eq!(list_root(&backend), ["Big.bin"]);

            backend
                .copy_bytes(b"Big.bin", b"Big.copy.bin", crate::CopyOptions::default())
                .unwrap();

            let after = list_root(&backend);
            assert!(
                after.iter().any(|n| n == "Big.copy.bin"),
                "copy missing from listing: {after:?}"
            );
            let opened = backend
                .create_or_open(
                    &fs_winfsp::ops::Path::new(b"/Big.copy.bin"),
                    fs_semantics::disposition::Disposition::Open,
                )
                .unwrap_or_else(|e| panic!("open of copy failed: {e:?}"));
            assert_eq!(opened.size, 300_000);
        }

        /// A `cp` request must round-trip through the real serve loop and report its summary.
        #[test]
        fn serve_pipe_answers_cp_with_a_shareable_copy() {
            let store_dir = temp_store("cp_ok");
            let adapter: Arc<fs_winfsp::DynAdapter> = Arc::new(fs_winfsp::DynAdapter::new(Box::new(
                crate::DedupWorkspaceBackend::open(DedupStore::open(&store_dir).unwrap(), "ws")
                    .unwrap(),
            )));

            let reply = cp_via_pipe(&adapter, "cp\tk\tBig.bin\tBig.copy.bin", None, &mut std::io::sink());
            let mut lines = reply.lines();
            let head = lines.next().unwrap_or("");
            let summary = head
                .strip_prefix("OK ")
                .unwrap_or_else(|| panic!("expected OK, got {reply:?}"));
            assert!(summary.contains("files=1"), "{summary}");
            assert!(summary.contains("written_bytes=0"), "{summary}");
            assert_eq!(lines.next(), Some("end"), "reply must be terminated");

            // Read the copy back through the same backend the pipe served.
            let node = adapter
                .backend()
                .create_or_open(
                    &fs_winfsp::ops::Path::new(b"/Big.copy.bin"),
                    fs_semantics::disposition::Disposition::Open,
                )
                .unwrap();
            assert_eq!(node.size, 300_000);
            assert_eq!(
                adapter.backend().read(node.file_id, 0, node.size as usize).unwrap(),
                vec![0x5Au8; 300_000]
            );
        }

        /// A request naming a missing source must fail loudly, not produce an empty success.
        #[test]
        fn serve_pipe_reports_cp_failures_as_err() {
            let store_dir = temp_store("cp_err");
            let adapter: Arc<fs_winfsp::DynAdapter> = Arc::new(fs_winfsp::DynAdapter::new(Box::new(
                crate::DedupWorkspaceBackend::open(DedupStore::open(&store_dir).unwrap(), "ws")
                    .unwrap(),
            )));
            let reply = cp_via_pipe(&adapter, "cp\t\tMissing.bin\tCopy.bin", None, &mut std::io::sink());
            assert!(reply.starts_with("ERR "), "{reply:?}");
            assert!(reply.trim_end().ends_with("end"), "{reply:?}");
        }

        /// The backend-level entry point the pipe calls shares payload and refuses to replace.
        #[test]
        fn copy_in_place_shares_payload_and_refuses_existing_destinations() {
            let store_dir = temp_store("cp_policy");
            let backend = backend_for(&store_dir);
            let policy = CopyPolicy::default();

            let outcome = backend
                .copy_in_place(
                    &fs_winfsp::ops::Path::new(b"Big.bin"),
                    &fs_winfsp::ops::Path::new(b"Big.copy.bin"),
                    policy,
                )
                .unwrap();
            assert_eq!(outcome.files, 1, "the fresh destination must be created");
            assert_eq!(outcome.shared_files, 1);
            assert_eq!(outcome.written_bytes, 0);

            let again = backend.copy_in_place(
                &fs_winfsp::ops::Path::new(b"Big.bin"),
                &fs_winfsp::ops::Path::new(b"Big.copy.bin"),
                policy,
            );
            assert!(
                matches!(again, Err(fs_winfsp::ops::OpsError::NameCollision)),
                "an existing destination must be refused, got {again:?}"
            );
            // The refused copy must not have damaged the destination.
            let kept = backend
                .create_or_open(
                    &fs_winfsp::ops::Path::new(b"/Big.copy.bin"),
                    fs_semantics::disposition::Disposition::Open,
                )
                .unwrap();
            assert_eq!(kept.size, 300_000);
        }

        #[test]
        fn remove_fallback_requires_explicit_rejection_before_any_progress() {
            let req = "rm-progress\t目录/a";
            let legacy = format!("ERR unknown command {req:?}\n");
            let read = |s: &str| read_remove(s.as_bytes(), req, |_| {});
            assert!(read(&legacy).unwrap().is_none());
            let sample = "remove {\"phase\":\"commit\",\"done\":0,\"total\":0}\n";
            for reply in ["", "OK files=2", "ERR busy\n", "remove bad\n", sample, &format!("{sample}{legacy}")] {
                assert!(read(reply).is_err());
            }
            assert_eq!(read(&format!("{sample}OK files=2\n")).unwrap().unwrap(), "files=2");
        }

        /// Reproduces the back-to-back `ping` -> `cp` sequence from `dedupfs cp` in a tight loop
        /// and under concurrency to verify the pipe never drops to zero instances (os error 2) or
        /// fails with busy (os error 231).
        #[test]
        fn serve_pipe_handles_back_to_back_ping_and_cp_without_races() {
            static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);
            let store_dir = temp_store("pipe_race");
            let store = DedupStore::open(&store_dir).unwrap();
            let backend = Arc::new(crate::DedupWorkspaceBackend::open(Arc::clone(&store), "ws").unwrap());
            let ws_id = backend.ws_id();
            let adapter: Arc<fs_winfsp::DynAdapter> =
                Arc::new(fs_winfsp::DynAdapter::new(Box::new(backend.clone())));
            let stop_pair = Arc::new((Mutex::new(false), Condvar::new()));
            let stop_flag = Arc::new(AtomicBool::new(false));
            let dedup_in_progress = Arc::new(AtomicBool::new(false));
            let pipe_name = format!(
                r"\\.\pipe\dedupfs-test-race-{}-{}",
                std::process::id(),
                PIPE_SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();

            let s_pipe = pipe_name.clone();
            let s_store = Arc::clone(&store);
            let s_adapter = Arc::clone(&adapter);
            let s_stop_pair = Arc::clone(&stop_pair);
            let s_stop_flag = Arc::clone(&stop_flag);
            let s_dedup = Arc::clone(&dedup_in_progress);
            let server = std::thread::spawn(move || {
                serve_pipe(
                    &s_pipe,
                    ws_id,
                    "ws",
                    &s_store,
                    &s_adapter,
                    Some(backend),
                    &s_stop_pair,
                    &s_stop_flag,
                    &s_dedup,
                    None,
                    Some(ready_tx),
                );
            });
            ready_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("pipe server failed to become ready");

            // 1. Tight back-to-back `ping` immediately followed by `cp` (same pattern as `dedupfs cp`).
            for i in 0..40 {
                let pong = send_command(&pipe_name, "ping")
                    .unwrap_or_else(|e| panic!("ping #{i} failed: {e}"));
                assert_eq!(pong.trim(), "OK pong");
                let dst = format!("Copy-{i}.bin");
                let (summary, details) =
                    live_cp(&pipe_name, "Big.bin", &dst, crate::CopyOptions::default())
                        .unwrap_or_else(|e| panic!("live_cp #{i} failed: {e}"));
                assert!(summary.contains("files=1"), "copy #{i}: {summary}");
                assert!(details.is_empty(), "copy #{i} details: {details:?}");
            }

            let mut progress = Vec::new();
            let (summary, details) = live_cp_with_progress(
                &pipe_name,
                "Big.bin",
                "reported.bin",
                Default::default(),
                Some(&mut |p| progress.push(p)),
            ).unwrap();
            assert!(summary.contains("files=1") && details.is_empty());
            assert_eq!(progress.first().unwrap().dirs, Some(0));
            assert_eq!(progress.last(), Some(&CopyProgress {
                files: 1, dirs: Some(0), overlay_bytes: 0, finalizing: true,
            }));

            let mut removed = Vec::new();
            let summary = live_rm_with_progress(&pipe_name, "reported.bin", |p| removed.push(p)).unwrap();
            assert!(summary.contains("files=1"));
            use crate::backend::RemovePhase;
            assert_eq!(removed.first().unwrap().phase, RemovePhase::Scan);
            assert!(removed.iter().any(|p| p.phase == RemovePhase::Chunks && p.done == p.total && p.total > 0));
            assert_eq!(removed.last().unwrap().phase, RemovePhase::Cleanup);
            assert!(live_rm_with_progress(&pipe_name, "reported.bin", |_| {}).is_err());
            assert!(live_rm(&pipe_name, "Copy-0.bin").unwrap().contains("files=1"));

            // 2. Concurrent callers hitting `ping`, `status`, and `live_cp` simultaneously.
            let mut workers = Vec::new();
            for t in 0..6 {
                let p = pipe_name.clone();
                workers.push(std::thread::spawn(move || {
                    for j in 0..5 {
                        let pong = send_command(&p, "ping")
                            .unwrap_or_else(|e| panic!("thread {t} ping #{j} failed: {e}"));
                        assert_eq!(pong.trim(), "OK pong");
                        let status = send_command(&p, "status")
                            .unwrap_or_else(|e| panic!("thread {t} status #{j} failed: {e}"));
                        assert!(status.starts_with("OK workspace=ws "), "{status:?}");
                        let dst = format!("Conc-{t}-{j}.bin");
                        let (summary, _) =
                            live_cp(&p, "Big.bin", &dst, crate::CopyOptions::default())
                                .unwrap_or_else(|e| panic!("thread {t} cp #{j} failed: {e}"));
                        assert!(summary.contains("files=1"), "{summary}");
                    }
                }));
            }
            for w in workers {
                w.join().unwrap();
            }

            // Clean unmount through the pipe.
            let reply = send_command(&pipe_name, "umount").unwrap();
            assert_eq!(reply.trim(), "OK unmounting");
            server.join().unwrap();

            // After shutdown, `ping` fails immediately without hanging.
            let t0 = Instant::now();
            assert!(send_command(&pipe_name, "ping").is_err());
            assert!(
                t0.elapsed() < Duration::from_millis(200),
                "ping against closed pipe took too long: {:?}",
                t0.elapsed()
            );
        }

        /// Client retries across a brief close-and-recreate gap (compatible with an older
        /// already-running mount daemon that drops its sole pipe instance between requests).
        #[test]
        fn client_recovers_from_brief_pipe_recreate_gap() {
            static GAP_SEQ: AtomicU64 = AtomicU64::new(1);
            let pipe_name = format!(
                r"\\.\pipe\dedupfs-test-gap-{}-{}",
                std::process::id(),
                GAP_SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let wide: Vec<u16> = std::ffi::OsStr::new(&pipe_name)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();

            let server = std::thread::spawn(move || {
                // First request (`ping`), then deliberately close the sole handle and sleep 25ms
                // before recreating — guaranteeing the next client initially sees os error 2.
                let mut first = create_pipe_instance(&wide, fs_winfsp::callbacks::volume_descriptor(), false).unwrap();
                let _ = ready_tx.send(());
                let raw = first.as_raw_handle();
                assert!(
                    unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) } != 0
                        || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED
                );
                let mut line = String::new();
                let _ = BufReader::new(&first).read_line(&mut line);
                reply_and_disconnect(&mut first, "OK pong\n");
                drop(first);

                std::thread::sleep(Duration::from_millis(25));

                let mut second = create_pipe_instance(&wide, fs_winfsp::callbacks::volume_descriptor(), false).unwrap();
                let raw = second.as_raw_handle();
                assert!(
                    unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) } != 0
                        || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED
                );
                line.clear();
                let _ = BufReader::new(&second).read_line(&mut line);
                reply_and_disconnect(&mut second, "OK files=1\nend\n");
            });

            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(send_command(&pipe_name, "ping").unwrap().trim(), "OK pong");
            // Legacy server ignores the progress flag and answers exactly once.
            let (reply, details) = live_cp_with_progress(
                &pipe_name,
                "a",
                "b",
                Default::default(),
                Some(&mut |_| panic!("unexpected legacy progress")),
            )
            .unwrap();
            assert_eq!(reply, "files=1");
            assert!(details.is_empty());
            server.join().unwrap();
        }
    }
}
