use fs_dedup::list_active_mounts;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use tauri::AppHandle;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const REPO: &str = "rexzhao/layer-fs";
const GUI_ASSET: &str = "dedupfs-gui.exe";
const RELEASE_KEYS: &str = include_str!("../release-keys.json");
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    schema: u32,
    repo: String,
    platform: String,
    tag: String,
    version: String,
    files: ReleaseFiles,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseFiles {
    #[serde(rename = "dedupfs-gui.exe")]
    gui: Asset,
    #[serde(rename = "dedupfs.exe")]
    cli: Asset,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    size: u64,
    sha256: String,
}

fn verify_release(
    keys: &str,
    body: &[u8],
    signature: &[u8],
    tag: &str,
    version: &str,
) -> Result<Asset, String> {
    use base64::prelude::*;
    use ed25519_dalek::{Signature, VerifyingKey};

    let keys: Vec<String> = serde_json::from_str(keys).map_err(|_| "无效的内置公钥配置")?;
    let signature = Signature::from_slice(signature).map_err(|_| "发布签名格式错误")?;
    if !keys.iter().any(|key| {
        let Ok(bytes) = BASE64_URL_SAFE_NO_PAD.decode(key) else {
            return false;
        };
        let Ok(raw) = bytes.try_into() else {
            return false;
        };
        VerifyingKey::from_bytes(&raw).is_ok_and(|k| k.verify_strict(body, &signature).is_ok())
    }) {
        return Err("未找到匹配的受信任签名，已取消更新".into());
    }
    let release: Release = serde_json::from_slice(body).map_err(|_| "无效的发布清单")?;
    if release.schema != 1
        || release.repo != REPO
        || release.platform != "windows-x64"
        || release.tag != tag
        || release.version != version
    {
        return Err("发布清单与请求的版本或平台不匹配".into());
    }
    for file in [&release.files.gui, &release.files.cli] {
        if file.size == 0
            || file.sha256.len() != 64
            || !file.sha256.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err("发布文件信息无效".into());
        }
    }
    Ok(release.files.gui)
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

fn run_download(url: &str, dst: &Path, limit: u64) -> Result<(), String> {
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
        "--max-filesize",
    ])
    .arg(limit.to_string())
    .arg("--output")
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
    if !dst.is_file() || dst.metadata().map_err(|e| e.to_string())?.len() > limit {
        return Err("下载更新失败：文件缺失或过大".into());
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
static INSTALLING: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn installing() -> bool {
    matches!(
        INSTALLING.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    )
}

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

    let fetch = |name: &str, limit| -> Result<Vec<u8>, String> {
        let path = dir.join(name);
        run_download(
            &format!("https://github.com/{REPO}/releases/download/{tag}/{name}"),
            &path,
            limit,
        )?;
        let mut data = Vec::new();
        fs::File::open(path)
            .map_err(|e| e.to_string())?
            .take(limit + 1)
            .read_to_end(&mut data)
            .map_err(|e| e.to_string())?;
        if data.len() as u64 > limit {
            return Err("发布元数据过大".into());
        }
        Ok(data)
    };
    let body = fetch("release.json", 16 * 1024)?;
    let signature = fetch("release.json.sig", 64)?;
    let asset = verify_release(RELEASE_KEYS, &body, &signature, tag, &version)?;
    let expected = asset.sha256;

    let exe_path = dir.join(GUI_ASSET);
    if !exe_path
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() == asset.size)
        || sha256_file(&exe_path).as_deref() != Ok(expected.as_str())
    {
        let part = dir.join(format!("{GUI_ASSET}.part"));
        run_download(
            &format!("https://github.com/{REPO}/releases/download/{tag}/{GUI_ASSET}"),
            &part,
            asset.size,
        )?;
        if fs::metadata(&part).map_err(|e| e.to_string())?.len() != asset.size
            || sha256_file(&part)? != expected
        {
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
    let _installing = INSTALLING.try_lock().map_err(|_| "正在安装更新")?;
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

    let notice = UpdateNotice {
        version: version.to_owned(),
        mounts: list_active_mounts()
            .into_iter()
            .map(|m| m.mount_point)
            .collect(),
    };
    let result = install(&download, &target, &root, &notice);
    if let Err(error) = &result {
        log_update(&root, &format!("Update {version} failed: {error}"));
    } else {
        log_update(&root, &format!("Started {version}"));
        let _ = fs::remove_file(&download.path);
    }
    result
}

fn log_update(root: &Path, message: &str) {
    use std::io::Write;
    if let Ok(mut log) = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(root.join("update.log"))
    {
        let _ = writeln!(log, "[{:?}] {message}", std::time::SystemTime::now());
    }
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

// Never overwrite an unexpected file at the installation or rollback path.
fn move_new(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::MoveFileW;
        // SAFETY: both paths are terminated and live for the synchronous call.
        if unsafe { MoveFileW(wide(from).as_ptr(), wide(to).as_ptr()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if to.try_exists()? {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        fs::rename(from, to)
    }
}

#[cfg(windows)]
fn product_version(path: &Path) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
    };
    let path = wide(path);
    // SAFETY: the version buffer has the size returned for this file. The
    // root query borrows it, and we copy the fixed fields before it drops.
    unsafe {
        let size = GetFileVersionInfoSizeW(path.as_ptr(), std::ptr::null_mut());
        let mut data = vec![0u8; size as usize];
        if size == 0 || GetFileVersionInfoW(path.as_ptr(), 0, size, data.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let mut ptr = std::ptr::null_mut();
        let mut len = 0;
        if VerQueryValueW(
            data.as_ptr().cast(),
            windows_sys::w!("\\"),
            &mut ptr,
            &mut len,
        ) == 0
            || ptr.is_null()
            || (len as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let v = ptr.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        let (hi, lo) = (v.dwProductVersionMS, v.dwProductVersionLS);
        (lo & 0xffff == 0).then(|| format!("{}.{}.{}", hi >> 16, hi & 0xffff, lo >> 16))
    }
}

fn install(
    download: &Download,
    target: &Path,
    root: &Path,
    notice: &UpdateNotice,
) -> Result<(), String> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let replacement = target.with_file_name(format!("{GUI_ASSET}.new-{id}"));
    let backup = target.with_file_name(format!("{GUI_ASSET}.old-{id}"));
    let notice_path = root.join("update-notice.json");
    let json = serde_json::to_vec(notice).map_err(|e| e.to_string())?;
    verified_copy(download, &notice.version, &replacement)?;
    // Query the staged name. Windows can resolve version resources at our
    // original executable path from the still-loaded old image after rename.
    #[cfg(windows)]
    if product_version(&replacement).as_deref() != Some(&notice.version) {
        let _ = fs::remove_file(&replacement);
        return Err("安装文件版本不匹配".into());
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match move_new(target, &backup) {
            Ok(()) => break,
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => {
                let _ = fs::remove_file(&replacement);
                return Err(format!("无法备份原程序: {e}"));
            }
        }
    }

    // Keep this GUI alive until the new WebView has bootstrapped. Starting
    // a subprocess alone does not mean the update can safely commit.
    let mut installed = false;
    let result = (|| {
        move_new(&replacement, target).map_err(|e| format!("无法替换程序: {e}"))?;
        installed = true;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
        }
        let guard = options.open(target).map_err(|e| e.to_string())?;
        if sha256_file(target)? != download.digest {
            return Err("安装文件校验失败".into());
        }
        fs::write(&notice_path, json).map_err(|e| e.to_string())?;
        let mut child = Command::new(target)
            .args(["--update-health", &id])
            .spawn()
            .map_err(|e| format!("启动新版失败: {e}"))?;
        drop(guard);
        let ready = root.join(format!("{id}.ready"));
        let check = wait_for_startup(&mut child, &ready, &notice.version, Duration::from_secs(60));
        if check.is_err() && child.kill().is_ok() {
            let _ = child.wait();
        }
        let _ = fs::remove_file(ready);
        check
    })();
    if let Err(error) = result {
        let rollback = |e| format!("{error}；回滚失败: {e}。旧版位于 {}", backup.display());
        if installed {
            let _ = fs::remove_file(&notice_path);
            move_new(target, &replacement).map_err(rollback)?;
        }
        move_new(&backup, target).map_err(rollback)?;
        let _ = fs::remove_file(&replacement);
        return Err(format!("{error}，已恢复旧版"));
    }
    if fs::remove_file(&backup).is_err() {
        log_update(
            root,
            &format!("Retained in-use backup {}", backup.display()),
        );
    }
    Ok(())
}

fn wait_for_startup(
    child: &mut Child,
    ready: &Path,
    version: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let expected = format!("{} {version}", child.id());
    loop {
        let confirmation = fs::read_to_string(ready);
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Err(format!("新版提前退出: {status}"));
        }
        match confirmation {
            Ok(value) if value == expected => return Ok(()),
            Ok(_) => return Err("新版启动确认不匹配".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("无法读取启动确认: {e}")),
        }
        if Instant::now() >= deadline {
            return Err("新版启动超时".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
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
    fn startup_requires_a_live_child_and_matching_confirmation() {
        // Use this test binary as a GUI stand-in without opening a WebView.
        if std::env::var_os("DEDUPFS_TEST_WAIT_FOR_HEALTH").is_some() {
            std::thread::sleep(Duration::from_secs(10));
            return;
        }
        let ready = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("DEDUPFS_TEST_WAIT_FOR_HEALTH", "1")
            .spawn()
            .unwrap();
        let id = child.id();
        let check = |c: &mut Child| wait_for_startup(c, &ready, "1.2.3", Duration::ZERO);
        assert!(check(&mut child).is_err());
        for wrong in ["0 1.2.3".to_string(), format!("{id} 1.2.2")] {
            fs::write(&ready, wrong).unwrap();
            assert!(check(&mut child).is_err());
        }
        fs::write(&ready, format!("{id} 1.2.3")).unwrap();
        check(&mut child).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(check(&mut child).is_err());
        fs::remove_file(ready).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn invalid_staged_program_preserves_original_and_download() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let target = dir.join(GUI_ASSET);
        let path = dir.join("download");
        fs::write(&target, b"original").unwrap();
        fs::write(&path, b"no version resource").unwrap();
        let download = Download {
            version: "1.2.3".into(),
            digest: sha256_file(&path).unwrap(),
            path: fs::canonicalize(&path).unwrap(),
        };
        let notice = UpdateNotice {
            version: download.version.clone(),
            mounts: Vec::new(),
        };
        assert!(install(&download, &target, &dir, &notice)
            .unwrap_err()
            .contains("版本不匹配"));
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read(&path).unwrap(), b"no version resource");
        fs::remove_file(target).unwrap();
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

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
    fn signed_release_binds_bytes_source_platform_tag_version_and_key() {
        use base64::prelude::*;
        use ed25519_dalek::{Signer, SigningKey};
        let key = SigningKey::from_bytes(&[42; 32]);
        let other = SigningKey::from_bytes(&[43; 32]);
        let public = |k: &SigningKey| BASE64_URL_SAFE_NO_PAD.encode(k.verifying_key().as_bytes());
        let keys = serde_json::json!([public(&other), public(&key)]).to_string();
        let asset = serde_json::json!({"size":1,"sha256":"f".repeat(64)});
        let data = serde_json::json!({"schema":1,"repo":REPO,"platform":"windows-x64",
            "tag":"v1.2.3","version":"1.2.3","files":{"dedupfs.exe":asset,"dedupfs-gui.exe":asset}});
        let body = serde_json::to_vec(&data).unwrap();
        let sign = |msg: &[u8]| key.sign(msg).to_bytes();
        let sig = sign(&body);
        let verify = |k: &str, b: &[u8], s: &[u8]| verify_release(k, b, s, "v1.2.3", "1.2.3");
        assert_eq!(verify(&keys, &body, &sig).unwrap().size, 1);
        assert!(verify("[]", &body, &sig).is_err());
        assert!(verify(
            &serde_json::json!([public(&other)]).to_string(),
            &body,
            &sig
        )
        .is_err());
        assert!(verify(&keys, &body, &sig[..63]).is_err());
        assert!(verify(&keys, &body, &[0; 64]).is_err());
        assert!(verify(&keys, &[body.as_slice(), b" "].concat(), &sig).is_err());
        for field in ["repo", "platform", "tag", "version"] {
            let mut bad = data.clone();
            bad[field] = "wrong".into();
            let bytes = serde_json::to_vec(&bad).unwrap();
            assert!(verify(&keys, &bytes, &sign(&bytes)).is_err());
        }
    }
}
