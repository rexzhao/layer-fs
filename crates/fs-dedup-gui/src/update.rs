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

fn system32_tool(name: &str) -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
        .join(name)
}

fn validate_tag(tag: &str) -> Result<(), String> {
    if tag.is_empty()
        || tag.len() > 128
        || tag.contains("..")
        || !tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!("无效的发布标签: {tag:?}"));
    }
    Ok(())
}

fn parse_checksum(sums: &str, asset: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(raw_name) = parts.next() else { continue };
        let name = raw_name.trim_start_matches('*');
        if name == asset
            && hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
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
    let _ = fs::remove_file(dst);
    let mut cmd = Command::new(system32_tool("curl.exe"));
    cmd.args([
        "-q",
        "--fail",
        "--location",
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

fn download_update_blocking(tag: &str) -> Result<String, String> {
    validate_tag(tag)?;
    let root = updates_root()?;
    let dir = root.join(tag);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("无法创建更新目录 {}: {e}", dir.display()))?;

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
    if exe_path.is_file() && sha256_file(&exe_path).ok().as_deref() == Some(expected.as_str()) {
        return Ok(exe_path.to_string_lossy().into_owned());
    }

    let part = dir.join(format!("{GUI_ASSET}.part"));
    run_download(
        &format!("https://github.com/{REPO}/releases/download/{tag}/{GUI_ASSET}"),
        &part,
    )?;
    let actual = sha256_file(&part)?;
    if actual != expected {
        let _ = fs::remove_file(&part);
        return Err(format!(
            "下载的 {GUI_ASSET} 校验失败（期望 {expected}，实际 {actual}）"
        ));
    }
    let _ = fs::remove_file(&exe_path);
    fs::rename(&part, &exe_path)
        .map_err(|e| format!("无法保存更新文件 {}: {e}", exe_path.display()))?;
    Ok(exe_path.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn download_update(tag: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || download_update_blocking(&tag))
        .await
        .map_err(|e| format!("下载更新任务失败: {e}"))?
}

const APPLY_SCRIPT: &str = r#"param(
 [Parameter(Mandatory=$true)][int]$ParentPid,
 [Parameter(Mandatory=$true)][string]$Target,
 [Parameter(Mandatory=$true)][string]$Replacement,
 [Parameter(Mandatory=$true)][string]$Backup,
 [Parameter(Mandatory=$true)][string]$StagedDir,
 [Parameter(Mandatory=$true)][string]$Notice,
 [Parameter(Mandatory=$true)][string]$Log
)
$ErrorActionPreference = 'Stop'
function Write-Log([string]$Message) {
  try { Add-Content -LiteralPath $Log -Value ("[{0}] {1}" -f (Get-Date -Format 's'), $Message) } catch { }
}
try {
  Write-Log ("waiting for process {0}" -f $ParentPid)
  $deadline = (Get-Date).AddSeconds(30)
  while ((Get-Process -Id $ParentPid -ErrorAction SilentlyContinue) -and ((Get-Date) -lt $deadline)) {
    Start-Sleep -Milliseconds 200
  }
  $swapped = $false
  $deadline = (Get-Date).AddSeconds(60)
  while (-not $swapped -and ((Get-Date) -lt $deadline)) {
    try {
      if (Test-Path -LiteralPath $Target) { Move-Item -LiteralPath $Target -Destination $Backup -Force -ErrorAction Stop }
      Move-Item -LiteralPath $Replacement -Destination $Target -Force -ErrorAction Stop
      $swapped = $true
    } catch {
      Write-Log ("swap attempt failed: {0}" -f $_.Exception.Message)
      if (-not (Test-Path -LiteralPath $Target) -and (Test-Path -LiteralPath $Backup)) {
        try { Move-Item -LiteralPath $Backup -Destination $Target -Force -ErrorAction Stop } catch { }
      }
      Start-Sleep -Milliseconds 500
    }
  }
  if (-not $swapped) { throw "target is still in use after timeout" }
  Write-Log "updated successfully; restarting"
  Start-Process -FilePath $Target
  Start-Sleep -Seconds 2
  if (Test-Path -LiteralPath $Backup) { try { Remove-Item -LiteralPath $Backup -Force -ErrorAction SilentlyContinue } catch { } }
  if (Test-Path -LiteralPath $StagedDir) { try { Remove-Item -LiteralPath $StagedDir -Recurse -Force -ErrorAction SilentlyContinue } catch { } }
  if (Test-Path -LiteralPath $Replacement) { try { Remove-Item -LiteralPath $Replacement -Force -ErrorAction SilentlyContinue } catch { } }
} catch {
  Write-Log ("update failed: {0}" -f $_.Exception.Message)
  if (Test-Path -LiteralPath $Notice) { try { Remove-Item -LiteralPath $Notice -Force -ErrorAction SilentlyContinue } catch { } }
  if (Test-Path -LiteralPath $Replacement) { try { Remove-Item -LiteralPath $Replacement -Force -ErrorAction SilentlyContinue } catch { } }
  if (Test-Path -LiteralPath $Target) { try { Start-Process -FilePath $Target } catch { } }
}
"#;

fn apply_update_blocking(staged_exe: &str, version: &str) -> Result<(), String> {
    let staged = PathBuf::from(staged_exe);
    let root = updates_root()?;
    let canon_root = fs::canonicalize(&root).unwrap_or(root.clone());
    let canon_staged = fs::canonicalize(&staged)
        .map_err(|e| format!("找不到已下载的更新文件 {}: {e}", staged.display()))?;
    if !canon_staged.starts_with(&canon_root)
        || canon_staged.file_name().and_then(|s| s.to_str()) != Some(GUI_ASSET)
    {
        return Err("无效的更新文件路径".into());
    }
    if version.is_empty()
        || version.len() > 64
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("无效的版本号".into());
    }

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

    // Clean stale files from previous updates when they are no longer locked by old daemons.
    if let Some(dir) = target.parent() {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(&format!("{GUI_ASSET}.old-"))
                    || name.starts_with(&format!("{GUI_ASSET}.new-"))
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let replacement = target.with_file_name(format!("{GUI_ASSET}.new-{}-{nanos}", std::process::id()));
    let backup = target.with_file_name(format!("{GUI_ASSET}.old-{}-{nanos}", std::process::id()));
    fs::copy(&canon_staged, &replacement).map_err(|e| {
        format!(
            "无法写入程序目录 {}（可能需要管理员权限）: {e}",
            target
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        )
    })?;

    let mounts: Vec<String> = list_active_mounts()
        .into_iter()
        .map(|m| m.mount_point)
        .collect();
    let notice_path = root.join("update-notice.json");
    let notice = UpdateNotice {
        version: version.to_owned(),
        mounts,
    };
    fs::write(
        &notice_path,
        serde_json::to_vec_pretty(&notice).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("无法写入更新提示 {}: {e}", notice_path.display()))?;

    let script_path = root.join("apply-update.ps1");
    if let Some(parent) = script_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("无法创建更新目录 {}: {e}", parent.display()))?;
    }
    fs::write(&script_path, APPLY_SCRIPT)
        .map_err(|e| format!("无法写入更新辅助脚本 {}: {e}", script_path.display()))?;
    let log_path = root.join("update.log");
    let staged_dir = canon_staged
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| canon_root.clone());
    let staged_dir = {
        let raw = staged_dir.to_string_lossy();
        PathBuf::from(raw.strip_prefix(r"\\?\").unwrap_or(&raw))
    };

    let mut cmd = Command::new(system32_tool(r"WindowsPowerShell\v1.0\powershell.exe"));
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
    ])
    .arg(&script_path)
    .arg("-ParentPid")
    .arg(std::process::id().to_string())
    .arg("-Target")
    .arg(&target)
    .arg("-Replacement")
    .arg(&replacement)
    .arg("-Backup")
    .arg(&backup)
    .arg("-StagedDir")
    .arg(&staged_dir)
    .arg("-Notice")
    .arg(&notice_path)
    .arg("-Log")
    .arg(&log_path)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);

    cmd.spawn().map_err(|e| {
        let _ = fs::remove_file(&replacement);
        let _ = fs::remove_file(&notice_path);
        format!("无法启动更新辅助程序: {e}")
    })?;
    Ok(())
}

#[tauri::command]
pub async fn apply_update(staged_exe: String, version: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || apply_update_blocking(&staged_exe, &version))
        .await
        .map_err(|e| format!("应用更新任务失败: {e}"))?
}

#[tauri::command]
pub fn quit_for_update(app: AppHandle) {
    app.exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_tags_are_restricted_to_safe_characters() {
        assert!(validate_tag("v1.2.3").is_ok());
        assert!(validate_tag("v1.2.3-rc.1").is_ok());
        assert!(validate_tag("").is_err());
        assert!(validate_tag("../v1.2.3").is_err());
        assert!(validate_tag("v1/2").is_err());
        assert!(validate_tag("v1 2").is_err());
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
    }
}
