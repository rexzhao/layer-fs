//! Windows login entry point. Normal launches and post-update restarts never mount.
use crate::state::{is_winfsp_installed, norm_path_key, AppState, StoreEntry};
use fs_dedup::{list_active_mounts, spawn_daemon_mount_with_exe};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

fn log_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("dedupfs-gui")
}

#[tauri::command]
pub async fn login_startup(mode: Option<String>) -> Result<(String, String), String> {
    let mode = mode.as_deref().unwrap_or("query");
    if !matches!(mode, "off" | "window" | "background" | "query") {
        return Err("无效的登录启动方式".into());
    }
    let mode = mode.to_owned();
    tauri::async_runtime::spawn_blocking(move || {
        let status = configure(&mode)?;
        let report = fs::read_to_string(log_dir().join("startup.log")).unwrap_or_default();
        Ok((status, report))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(windows)]
fn configure(mode: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let system = std::env::var_os("SystemRoot").ok_or("找不到 Windows 目录")?;
    let output = std::process::Command::new(
        PathBuf::from(system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
    )
    .args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        include_str!("startup.ps1"),
    ])
    .env("DEDUPFS_STARTUP_MODE", mode)
    .env(
        "DEDUPFS_STARTUP_EXE",
        std::env::current_exe().map_err(|e| e.to_string())?,
    )
    .creation_flags(0x08000000) // CREATE_NO_WINDOW
    .output()
    .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "无法配置登录启动：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(not(windows))]
fn configure(_: &str) -> Result<String, String> {
    Err("仅支持 Windows".into())
}

fn point_key(point: &str) -> String {
    point
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

fn drive(point: &str) -> bool {
    matches!(point.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic())
}

fn mount_one(entry: &StoreEntry, exe: &Path) -> Result<String, String> {
    let root = Path::new(&entry.path);
    let point = &entry.mount_prefs.mount_point;
    let opts = entry.mount_prefs.options()?;
    let key = point_key(point);
    if !root.is_absolute() || !(drive(&key) || Path::new(point).is_absolute()) {
        return Err("自动挂载需要绝对路径或盘符".into());
    }
    // A secondary disk can appear after logon. Never create a missing store,
    // and never retry a failed mount or a cancelled UAC request.
    for seconds in [1, 2, 4, 8, 15] {
        if root.join("store.json").is_file() && is_winfsp_installed() {
            break;
        }
        std::thread::sleep(Duration::from_secs(seconds));
    }
    if !is_winfsp_installed() {
        return Err("WinFsp 尚未就绪".into());
    }
    if !root.join("store.json").is_file() {
        return Err("存储库尚未就绪".into());
    }
    // Serialize consent prompts only. Ordinary mounts can start concurrently.
    static CONSENT: Mutex<()> = Mutex::new(());
    let _guard = opts.mount_manager.then(|| CONSENT.lock().unwrap());
    let store = norm_path_key(root);
    for m in list_active_mounts() {
        if norm_path_key(Path::new(&m.store)) == store {
            return Ok(format!("已挂载于 {}，跳过", m.mount_point));
        }
        if point_key(&m.mount_point) == key {
            return Err("挂载位置已占用".into());
        }
    }
    if drive(&key) {
        if Path::new(&format!("{key}\\")).exists() {
            return Err("盘符已占用".into());
        }
    } else if !key.starts_with(r"\\") && fs::symlink_metadata(point).is_ok() {
        return Err("挂载目录已存在，请选择尚不存在的目录".into());
    }
    spawn_daemon_mount_with_exe(exe, root, &entry.active_workspace, Path::new(point), &opts)
        .map(|_| "已挂载".to_owned())
        .map_err(|e| e.to_string())
}

pub fn mount_selected(state: &AppState) {
    use std::io::Write;
    let dir = log_dir();
    let _ = fs::create_dir_all(&dir);
    let mut options = fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1); // allow reading the report, exclude a second launcher
    }
    let Ok(log) = options
        .create(true)
        .write(true)
        .truncate(true)
        .open(dir.join("startup.log"))
    else {
        return;
    };
    let log = Mutex::new(log);
    let entries = state.config.lock().unwrap().stores.clone();
    let exe = state.resolve_dedupfs_exe().and_then(|path| {
        if path.is_absolute() {
            Ok(path)
        } else {
            Err("自动挂载需要守护程序的绝对路径".into())
        }
    });
    std::thread::scope(|scope| {
        let mut points = HashSet::new();
        let mut stores = HashSet::new();
        for entry in entries.iter().filter(|entry| entry.mount_prefs.auto_mount) {
            let label = format!("{} → {}", entry.name, entry.mount_prefs.mount_point);
            let store = norm_path_key(Path::new(&entry.path));
            let point = point_key(&entry.mount_prefs.mount_point);
            if stores.contains(&store) || points.contains(&point) {
                let _ = writeln!(log.lock().unwrap(), "{label}：存储库或挂载位置重复，跳过");
                continue;
            }
            stores.insert(store);
            points.insert(point);
            let (exe, log) = (&exe, &log);
            scope.spawn(move || {
                let result = exe
                    .as_ref()
                    .map_err(Clone::clone)
                    .and_then(|path| mount_one(entry, path));
                let message = result.unwrap_or_else(|e| format!("失败，{e}"));
                let _ = writeln!(log.lock().unwrap(), "{label}：{message}");
            });
        }
    });
}

#[test]
fn normalize_login_points_without_resolving_a_mounted_drive() {
    assert_eq!(point_key("R:\\"), point_key("r:"));
    assert_eq!(point_key("F:/APP/"), point_key(r"f:\app"));
    assert!(drive("x:"));
    assert!(!drive("1:"));
    assert!(!drive(""));
}
