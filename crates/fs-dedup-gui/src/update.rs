use fs_dedup::list_active_mounts;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tauri::AppHandle;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const REPO: &str = "rexzhao/layer-fs";
const GUI_ASSET: &str = "dedupfs-gui.exe";
const SUMS_ASSET: &str = "SHA256SUMS.txt";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateNotice {
    pub version: String,
    pub mounts: Vec<String>,
}

pub fn take_update_notice() -> Option<UpdateNotice> {
    let path = updates_root().ok()?.join("update-notice.json");
    let raw = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    serde_json::from_str(&raw).ok()
}

fn updates_root() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    Ok(base.join("dedupfs-gui").join("updates"))
}

pub fn system32_tool(name: &str) -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
        .join(name)
}

pub fn stable_version(tag: &str) -> Option<semver::Version> {
    let version = semver::Version::parse(tag.strip_prefix(['v', 'V']).unwrap_or(tag)).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(version)
}

fn newer_version(tag: &str, current: &semver::Version) -> Result<String, String> {
    stable_version(tag)
        .filter(|version| version > current)
        .map(|version| version.to_string())
        .ok_or_else(|| "仅允许更新到更高的正式版本".into())
}

fn parse_checksum(sums: &str, asset: &str) -> Option<String> {
    let mut result = None;
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        if name.strip_prefix('*').unwrap_or(name) != asset {
            continue;
        }
        if result.is_some()
            || parts.next().is_some()
            || hash.len() != 64
            || !hash.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return None;
        }
        result = Some(hash.to_ascii_lowercase());
    }
    result
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|e| format!("无法打开 {} 计算校验值: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let out = hasher.finalize();
    Ok(out.iter().map(|b| format!("{b:02x}")).collect())
}

fn run_download(url: &str, dst: &Path) -> Result<(), String> {
    if let Err(e) = fs::remove_file(dst) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(format!("无法清理下载目标: {e}"));
        }
    }
    let mut cmd = Command::new(system32_tool("curl.exe"));
    cmd.args([
        "-q",
        "--fail",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--silent",
        "--show-error",
        "--retry",
        "2",
        "--connect-timeout",
        "15",
        "--max-time",
        "600",
        "--output",
    ])
    .arg(dst)
    .arg(url);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let output = cmd
        .output()
        .map_err(|e| format!("无法启动 curl.exe 下载更新: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("下载更新失败（curl 退出码 {:?}）", output.status.code())
        } else {
            format!("下载更新失败：{stderr}")
        });
    }
    if !dst.is_file() {
        return Err("下载更新失败：未生成目标文件".into());
    }
    Ok(())
}

struct Download {
    version: String,
    path: PathBuf,
    digest: String,
}

// Only the process that checked the release can install it. Never take a path or hash from IPC.
static DOWNLOAD: std::sync::Mutex<Option<Download>> = std::sync::Mutex::new(None);

fn download_update_blocking(tag: &str, current: &semver::Version) -> Result<(), String> {
    let version = newer_version(tag, current)?;
    let mut pending = DOWNLOAD.try_lock().map_err(|_| "更新任务正在运行")?;
    *pending = None;
    let root = updates_root()?;
    let dir = root.join(tag);
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建更新目录 {}: {e}", dir.display()))?;
    let canonical = fs::canonicalize(&root)
        .map_err(|e| e.to_string())?
        .join(tag);
    if fs::canonicalize(&dir).map_err(|e| e.to_string())? != canonical {
        return Err("更新目录不能重定向".into());
    }

    let sums_path = dir.join(SUMS_ASSET);
    run_download(
        &format!("https://github.com/{REPO}/releases/download/{tag}/{SUMS_ASSET}"),
        &sums_path,
    )?;
    let sums = fs::read_to_string(&sums_path)
        .map_err(|e| format!("读取 {} 失败: {e}", sums_path.display()))?;
    let expected = parse_checksum(&sums, GUI_ASSET)
        .ok_or_else(|| format!("{SUMS_ASSET} 中缺少 {GUI_ASSET} 的 SHA-256 校验值"))?;

    let exe_path = dir.join(GUI_ASSET);
    if !exe_path.is_file() || sha256_file(&exe_path).as_deref() != Ok(expected.as_str()) {
        let part = dir.join(format!("{GUI_ASSET}.part"));
        run_download(
            &format!("https://github.com/{REPO}/releases/download/{tag}/{GUI_ASSET}"),
            &part,
        )?;
        if sha256_file(&part)? != expected {
            let _ = fs::remove_file(&part);
            return Err(format!("下载的 {GUI_ASSET} 校验失败"));
        }
        fs::rename(&part, &exe_path)
            .map_err(|e| format!("无法保存更新文件 {}: {e}", exe_path.display()))?;
    }
    *pending = Some(Download {
        version,
        path: canonical.join(GUI_ASSET),
        digest: expected,
    });
    Ok(())
}

#[tauri::command]
pub async fn download_update(app: AppHandle, tag: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        download_update_blocking(&tag, &app.package_info().version)
    })
    .await
    .map_err(|e| format!("下载更新任务失败: {e}"))?
}

fn verified_copy(download: &Download, version: &str, replacement: &Path) -> Result<(), String> {
    if download.version != version
        || fs::canonicalize(&download.path).map_err(|e| e.to_string())? != download.path
    {
        return Err("更新版本或路径与已验证下载不一致".into());
    }
    let mut input = fs::File::open(&download.path).map_err(|e| e.to_string())?;
    let mut output =
        fs::File::create_new(replacement).map_err(|e| format!("无法写入程序目录: {e}"))?;
    let result = std::io::copy(&mut input, &mut output);
    drop(output);
    if result.is_err() || sha256_file(replacement).as_deref() != Ok(download.digest.as_str()) {
        let _ = fs::remove_file(replacement);
        return Err("更新文件复制或二次校验失败，请重新下载".into());
    }
    Ok(())
}

fn apply_update_blocking(version: &str) -> Result<(), String> {
    let mut pending = DOWNLOAD.try_lock().map_err(|_| "更新任务正在运行")?;
    let download = pending.take().ok_or("请先下载并验证更新")?;
    let root = updates_root()?;
    let current = std::env::current_exe().map_err(|e| format!("无法定位当前程序路径: {e}"))?;
    let target = {
        let raw = current.to_string_lossy();
        PathBuf::from(raw.strip_prefix(r"\\?\").unwrap_or(&raw))
    };
    let target_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if target_name != GUI_ASSET {
        return Err(format!(
            "自动更新仅支持替换 {GUI_ASSET}（当前程序为 {}）",
            target.display()
        ));
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let replacement =
        target.with_file_name(format!("{GUI_ASSET}.new-{}-{nanos}", std::process::id()));
    let backup = target.with_file_name(format!("{GUI_ASSET}.old-{}-{nanos}", std::process::id()));
    let mounts: Vec<String> = list_active_mounts()
        .into_iter()
        .map(|m| m.mount_point)
        .collect();
    let notice_path = root.join("update-notice.json");
    let notice = UpdateNotice {
        version: version.to_owned(),
        mounts,
    };
    let notice_json = serde_json::to_string(&notice).map_err(|e| e.to_string())?;
    verified_copy(&download, version, &replacement)?;
    let mut cmd = Command::new(system32_tool(r"WindowsPowerShell\v1.0\powershell.exe"));
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-WindowStyle",
        "Hidden",
        "-Command",
        include_str!("apply-update.ps1"),
    ])
    .env("DEDUPFS_UPDATE_PARENT", std::process::id().to_string())
    .env("DEDUPFS_UPDATE_TARGET", &target)
    .env("DEDUPFS_UPDATE_REPLACEMENT", &replacement)
    .env("DEDUPFS_UPDATE_BACKUP", &backup)
    .env("DEDUPFS_UPDATE_HASH", &download.digest)
    .env("DEDUPFS_UPDATE_VERSION", version)
    .env("DEDUPFS_UPDATE_NOTICE", &notice_path)
    .env("DEDUPFS_UPDATE_JSON", notice_json)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);

    cmd.spawn().map_err(|e| {
        let _ = fs::remove_file(&replacement);
        format!("无法启动更新辅助程序: {e}")
    })?;
    let _ = fs::remove_file(download.path);
    Ok(())
}

#[tauri::command]
pub async fn apply_update(app: AppHandle, version: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || apply_update_blocking(&version))
        .await
        .map_err(|e| format!("应用更新任务失败: {e}"))??;
    app.exit(0);
    Ok(())
}

#[tauri::command]
pub fn confirm_update(app: AppHandle) -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--update-health") {
        return Ok(());
    }
    let id = args
        .next()
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("无效的更新确认参数")?;
    let ready = updates_root()?.join(format!("{id}.ready"));
    let tmp = ready.with_extension("tmp");
    fs::write(
        &tmp,
        format!("{} {}", std::process::id(), app.package_info().version),
    )
    .and_then(|_| fs::rename(tmp, ready))
    .map_err(|e| format!("无法确认更新: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_stable_releases_are_accepted() {
        let current = semver::Version::new(1, 2, 3);
        for tag in ["v1.2.4", "V1.2.4", "1.2.4"] {
            assert_eq!(newer_version(tag, &current).unwrap(), "1.2.4");
        }
        for tag in [
            "",
            "v1.2.3",
            "v1.1.0",
            "../2.0.0",
            "2.0.0-rc.1",
            "2.0.0+x",
            "v2/0",
        ] {
            assert!(newer_version(tag, &current).is_err());
        }
    }

    #[test]
    fn install_binds_version_digest_and_new_destination() {
        let dir = std::env::temp_dir().join(format!("gui-update-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join(GUI_ASSET);
        let target = dir.join("new");
        fs::write(&path, b"release").unwrap();
        let download = Download {
            version: "1.2.3".into(),
            path: fs::canonicalize(&path).unwrap(),
            digest: sha256_file(&path).unwrap(),
        };
        assert!(verified_copy(&download, "1.2.4", &target).is_err());
        verified_copy(&download, "1.2.3", &target).unwrap();
        assert!(verified_copy(&download, "1.2.3", &target).is_err());
        fs::remove_file(&target).unwrap();
        fs::write(&path, b"changed").unwrap();
        assert!(verified_copy(&download, "1.2.3", &target).is_err());
        assert!(!target.exists());
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn checksum_parser_selects_the_gui_asset() {
        let sums = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  dedupfs.exe\n\
BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB  *dedupfs-gui.exe\n";
        assert_eq!(
            parse_checksum(sums, GUI_ASSET).as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(parse_checksum(sums, "missing.exe"), None);
        assert_eq!(parse_checksum(&sums.repeat(2), GUI_ASSET), None);
    }
}
