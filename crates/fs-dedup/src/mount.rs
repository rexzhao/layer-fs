//! Live Windows WinFsp mount with background periodic cold-file deduplication and
//! clean remote `umount [--force]` / `dedup` control via Windows named pipe.

use crate::backend::DedupWorkspaceBackend;
use crate::error::{Error, Result};
use crate::store::DedupStore;
use fs_winfsp::abi::VolumeInfo;
use fs_winfsp::loader::default_library;
use fs_winfsp::mounted::mount_serving_with_timeout;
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
    pub cache_bytes: usize,
    /// Seconds between background cold-file dedup sweeps (`0` disables background dedup).
    pub dedup_interval_secs: u64,
    /// Minimum idle time in seconds before a closed overlay file is eligible for background dedup.
    pub dedup_idle_secs: u64,
    /// WinFsp kernel `FileInfoTimeout` in milliseconds (`5000` default for fast Unity / `git status` / IDE stat sweeps).
    pub info_timeout_ms: u32,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MountRecord {
    pid: u32,
    store: String,
    workspace: String,
    mount_point: String,
    pipe_name: String,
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

/// Returns `Some(mount_point)` immediately if any live `dedupfs mount` process holds an active
/// OS liveness lock file under `<store_root>/mounts/*.lock`.
///
/// Stale lock files left behind by crashed processes are deleted automatically during this check.
#[cfg(windows)]
pub fn has_active_mount_lock(store_root: &Path) -> Option<String> {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let entries = fs::read_dir(store_root.join("mounts")).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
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
                // Non-sharing error (e.g. ACL permission error on a stale lock): log and ignore
                // rather than permanently blocking `import` / `gc`.
                eprintln!(
                    "[dedupfs] warning: ignoring unexpected error removing mount lock {}: {e}",
                    path.display()
                );
                continue;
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
    let target = norm_path_key(store_root);
    let entries = fs::read_dir(mounts_dir()).ok()?;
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
        if norm_path_key(Path::new(&rec.store)) != target {
            continue;
        }
        #[cfg(windows)]
        {
            if win_pipe::send_command(&rec.pipe_name, "ping").is_ok() {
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
    let request = format!(
        "cp\t{}\t{src}\t{dst}",
        crate::copy::flags_of(opts)
    );
    let reply = win_pipe::send_all_command(pipe_name, &request)?;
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

/// Mounts `ws_name` from `store_dir` at `mount_point`, running a background cold-file dedup thread
/// and a named-pipe control server so `dedupfs umount <mount_point> [--force]` can stop it cleanly.
pub fn run_mount(
    store_dir: &Path,
    ws_name: &str,
    mount_point: &Path,
    opts: MountOptions,
) -> Result<()> {
    let store = DedupStore::open_with_cache(store_dir, opts.cache_bytes)?;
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
    let record = MountRecord {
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

    let backend = DedupWorkspaceBackend::open(Arc::clone(&store), ws_name)?;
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

    let dyn_backend: DynOps = Box::new(backend);

    let report = mount_serving_with_timeout(
        &library,
        mount_point,
        dyn_backend,
        volume_info(total_size),
        Some(capacity),
        opts.info_timeout_ms,
        move |mounted| {
            let adapter = mounted.adapter();

            eprintln!(
                "mounted workspace `{}` at {} (store={}, cache={} MiB, dedup={}s/{}s)",
                ws_name_owned,
                mp_clone.display(),
                store_path_str,
                opts.cache_bytes / (1024 * 1024),
                opts.dedup_interval_secs,
                opts.dedup_idle_secs,
            );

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

            // Spawn background maintenance thread:
            // - Periodically flushes buffered dirty overlay metadata every 2s (caps crash-loss window).
            // - Periodically runs cold-file deduplication when `dedup_interval_secs > 0`.
            let maint_handle = {
                let d_store = Arc::clone(&store);
                let d_adapter = Arc::clone(&adapter);
                let d_stop = Arc::clone(&stop_pair);
                let d_ws = ws_name_owned.clone();
                let d_busy = Arc::clone(&dedup_in_progress);
                let dedup_interval = if opts.dedup_interval_secs > 0 {
                    Some(Duration::from_secs(opts.dedup_interval_secs))
                } else {
                    None
                };
                let flush_tick =
                    dedup_interval.map_or(Duration::from_secs(2), |d| d.min(Duration::from_secs(2)));
                let idle = opts.dedup_idle_secs;
                std::thread::spawn(move || {
                    let (lock, cvar) = &*d_stop;
                    let mut last_dedup = std::time::Instant::now();
                    let mut last_checkpoint = std::time::Instant::now();
                    let checkpoint_interval = Duration::from_secs(30);
                    loop {
                        let guard = lock.lock().unwrap();
                        let (guard, _) = cvar.wait_timeout(guard, flush_tick).unwrap();
                        if *guard {
                            break;
                        }
                        drop(guard);

                        // Persist any buffered foreground overlay size/mtime updates promptly.
                        let _ = d_adapter.backend().flush();

                        // Run non-blocking PASSIVE WAL checkpoint off the foreground dispatcher
                        // threads so write commits never stall on auto-checkpoint fsyncs.
                        if last_checkpoint.elapsed() >= checkpoint_interval {
                            last_checkpoint = std::time::Instant::now();
                            let _ = d_adapter.backend().checkpoint_wal();
                        }

                        if let Some(interval) = dedup_interval {
                            if last_dedup.elapsed() >= interval {
                                last_dedup = std::time::Instant::now();
                                let Some(_dedup_guard) = DedupBusyGuard::try_acquire(&d_busy) else {
                                    continue;
                                };
                                match d_store.dedup_workspace(Some(&d_ws), idle, |w, inode| {
                                    w == ws_id
                                        && (d_adapter.has_open_handles(inode)
                                            || d_adapter.backend().is_file_dirty(inode))
                                }) {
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
                        }
                    }
                })
            };

            // Start Windows named-pipe control server on a background thread.
            #[cfg(windows)]
            let pipe_handle = {
                let p_name = pipe_name.clone();
                let p_adapter = Arc::clone(&adapter);
                let p_store = Arc::clone(&store);
                let p_ws = ws_name_owned.clone();
                let p_stop = Arc::clone(&stop_pair);
                let p_flag = Arc::clone(&stop_flag);
                let p_busy = Arc::clone(&dedup_in_progress);
                std::thread::spawn(move || {
                    win_pipe::serve_pipe(
                        &p_name,
                        ws_id,
                        &p_ws,
                        &p_store,
                        &p_adapter,
                        &p_stop,
                        &p_flag,
                        &p_busy,
                    );
                })
            };

            // Wait until signaled to stop (via `umount` pipe command or Ctrl-C).
            {
                let (lock, cvar) = &*stop_pair;
                let mut stopped = lock.lock().unwrap();
                while !*stopped {
                    stopped = cvar.wait(stopped).unwrap();
                }
            }

            stop_flag.store(true, Ordering::SeqCst);
            let _ = adapter.backend().flush();
            let _ = fs::remove_file(&rec_path);
            let _ = maint_handle.join();
            #[cfg(windows)]
            {
                // Wake blocked ConnectNamedPipe if needed and join cleanly.
                let _ = win_pipe::send_command(&pipe_name, "ping");
                let _ = pipe_handle.join();
            }
            Ok(())
        },
    )
    .map_err(|e| Error::Other(format!("WinFsp mount failed: {e:?}")))?;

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
        let cmd = if force { "umount-force" } else { "umount" };
        let reply = win_pipe::send_command(&record.pipe_name, cmd)?;
        if let Some(err_msg) = reply.strip_prefix("ERR ") {
            return Err(Error::Other(err_msg.trim().to_owned()));
        }
        Ok(reply.trim().to_owned())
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
    use std::os::windows::io::FromRawHandle;

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const INVALID_HANDLE_VALUE: isize = -1;
    const ERROR_PIPE_CONNECTED: u32 = 535;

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
        fn FlushFileBuffers(handle: *mut c_void) -> i32;
        fn DisconnectNamedPipe(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn serve_pipe(
        pipe_name: &str,
        ws_id: u64,
        ws_name: &str,
        store: &Arc<DedupStore>,
        adapter: &Arc<fs_winfsp::DynAdapter>,
        stop_pair: &Arc<(Mutex<bool>, Condvar)>,
        stop_flag: &Arc<AtomicBool>,
        dedup_in_progress: &Arc<AtomicBool>,
    ) {
        let wide: Vec<u16> = std::ffi::OsStr::new(pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut active_dedup_handle: Option<std::thread::JoinHandle<()>> = None;

        while !stop_flag.load(Ordering::Relaxed) {
            let raw = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_WAIT,
                    4,
                    4096,
                    4096,
                    0,
                    std::ptr::null(),
                )
            };
            if raw as isize == INVALID_HANDLE_VALUE || raw.is_null() {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            let connected = unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) } != 0
                || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;

            // Wrap handle in File so it always closes cleanly on drop.
            let mut pipe_file = unsafe { fs::File::from_raw_handle(raw) };
            if !connected {
                continue;
            }
            let mut line = String::new();
            {
                let mut reader = BufReader::new(&pipe_file);
                let _ = reader.read_line(&mut line);
            }
            let cmd = line.trim();

            // N8 / M7: Run `dedup [idle_secs]` asynchronously while enforcing single-flight via
            // `dedup_in_progress` (returning `ERR busy` immediately on conflict instead of waiting
            // 5s on `pack.lock`) and tracking the `JoinHandle` so unmount joins it cleanly.
            if cmd == "dedup" || cmd.starts_with("dedup ") {
                if dedup_in_progress
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    let _ = pipe_file.write_all(b"ERR busy: dedup already in progress\n");
                    let _ = pipe_file.flush();
                    unsafe {
                        FlushFileBuffers(raw);
                        DisconnectNamedPipe(raw);
                    }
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
                let raw_usize = raw as usize;
                active_dedup_handle = Some(std::thread::spawn(move || {
                    let _busy_guard = busy_reset;
                    let _ = d_adapter.backend().flush();
                    let response = match d_store.dedup_workspace(
                        Some(&d_ws),
                        idle_secs,
                        |w, inode| {
                            w == ws_id
                                && (d_adapter.has_open_handles(inode)
                                    || d_adapter.backend().is_file_dirty(inode))
                        },
                    ) {
                        Ok(s) => format!(
                            "OK deduped_files={} reclaimed_bytes={} idle_secs={}\n",
                            s.deduped_files, s.reclaimed_overlay_bytes, idle_secs
                        ),
                        Err(e) => format!("ERR {e}\n"),
                    };
                    let _ = pipe_file.write_all(response.as_bytes());
                    let _ = pipe_file.flush();
                    unsafe {
                        let h = raw_usize as *mut c_void;
                        FlushFileBuffers(h);
                        DisconnectNamedPipe(h);
                    }
                }));
                continue;
            }

            let response = match cmd {
                "ping" => "OK pong\n".to_owned(),
                "status" => {
                    let (files, dirs) = adapter.open_handle_kinds();
                    format!("OK workspace={ws_name} open_files={files} open_dirs={dirs}\n")
                }
                // `cp` runs INSIDE the mount process on purpose: only that process owns this
                // workspace's dentry/inode caches and its batch-reserved `next_inode` window, so a
                // copy performed here is immediately visible through the mount instead of hiding
                // behind a negative dentry cache until eviction.
                other if other.starts_with("cp\t") => cp_via_pipe(adapter, other),
                "umount" | "umount-force" => {
                    let force = cmd == "umount-force";
                    let (open_files, _) = adapter.open_handle_kinds();
                    if open_files > 0 && !force {
                        format!(
                            "ERR {open_files} open file handle(s); close files or pass --force\n"
                        )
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

            let _ = pipe_file.write_all(response.as_bytes());
            let _ = pipe_file.flush();
            unsafe {
                FlushFileBuffers(raw);
                DisconnectNamedPipe(raw);
            }
        }

        // M7: Wait for any in-flight pipe-triggered `dedup` thread to finish cleanly before
        // `run_mount` completes unmount and drops `DedupWorkspaceBackend`.
        if let Some(handle) = active_dedup_handle.take() {
            let _ = handle.join();
        }
    }

    /// Serves one `cp\t<flags>\t<src>\t<dst>` control request on the mount's own backend.
    ///
    /// The copy runs in the mount process because that process owns the workspace's caches and its
    /// batch-reserved inode window. The reply is an `OK`/`ERR` line, one `detail` line per failed
    /// entry, and an explicit `end` terminator.
    fn cp_via_pipe(adapter: &Arc<fs_winfsp::DynAdapter>, request: &str) -> String {
        let mut fields = request.splitn(4, '\t').skip(1);
        let flags = fields.next().unwrap_or("");
        let src = fields.next().unwrap_or("");
        let dst = fields.next().unwrap_or("");
        if src.is_empty() || dst.is_empty() {
            return "ERR cp needs a source and a destination\nend\n".to_owned();
        }
        let policy = fs_winfsp::ops::CopyPolicy::from(crate::copy::options_from_flags(flags));
        let outcome = adapter
            .backend()
            .copy_in_place(
                &fs_winfsp::ops::Path::new(src.as_bytes()),
                &fs_winfsp::ops::Path::new(dst.as_bytes()),
                policy,
            );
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

    pub fn send_command(pipe_name: &str, cmd: &str) -> Result<String> {
        let mut pipe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe_name)
            .map_err(|e| Error::Other(format!("connect mount pipe {pipe_name}: {e}")))?;
        pipe.write_all(format!("{cmd}\n").as_bytes())?;
        pipe.flush()?;
        let mut resp = String::new();
        let mut reader = BufReader::new(pipe);
        reader.read_line(&mut resp)?;
        Ok(resp)
    }

    /// Sends a request whose reply spans several lines and reads up to the server's `end`
    /// terminator, so a truncated reply can never be mistaken for a complete one.
    pub fn send_all_command(pipe_name: &str, cmd: &str) -> Result<String> {
        let mut pipe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe_name)
            .map_err(|e| Error::Other(format!("connect mount pipe {pipe_name}: {e}")))?;
        pipe.write_all(format!("{cmd}\n").as_bytes())?;
        pipe.flush()?;
        let mut out = String::new();
        let mut reader = BufReader::new(pipe);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if line.trim_end() == "end" {
                        break;
                    }
                    out.push_str(&line);
                }
                Err(e) => {
                    if out.is_empty() {
                        return Err(Error::Other(format!("read mount pipe: {e}")));
                    }
                    break;
                }
            }
        }
        Ok(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::meta::{StoreConfig, ROOT_INODE};
        use fs_winfsp::ops::{CopyPolicy, WorkspaceOps};
        use std::sync::atomic::AtomicU64;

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

            let reply = cp_via_pipe(&adapter, "cp\tk\tBig.bin\tBig.copy.bin");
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
            let reply = cp_via_pipe(&adapter, "cp\t\tMissing.bin\tCopy.bin");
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
    }
}
