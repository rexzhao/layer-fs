use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VcsInfo {
    /// `"git"` or `"svn"`
    pub kind: String,
    /// Human-readable branch or SVN relative path (e.g. `main`, `branches/release_2611`).
    pub branch: String,
    /// SVN repository root URL (when `kind == "svn"`).
    pub repo_root_url: Option<String>,
    /// Full SVN URL of this working copy (when `kind == "svn"`).
    pub current_url: Option<String>,
}

/// Fast, zero-process VCS detection for a directory on a mounted drive.
pub fn detect_vcs(dir: &Path) -> Option<VcsInfo> {
    if let Some(git) = detect_git(dir) {
        return Some(git);
    }
    detect_svn(dir)
}

fn detect_git(dir: &Path) -> Option<VcsInfo> {
    let dot_git = dir.join(".git");
    let git_dir: PathBuf = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let raw = fs::read_to_string(&dot_git).ok()?;
        let rel = raw.trim().strip_prefix("gitdir:")?.trim();
        let candidate = PathBuf::from(rel);
        if candidate.is_absolute() {
            candidate
        } else {
            dir.join(candidate)
        }
    } else {
        return None;
    };

    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = head.trim();
    let branch = if let Some(rest) = trimmed.strip_prefix("ref: refs/heads/") {
        rest.to_owned()
    } else if let Some(rest) = trimmed.strip_prefix("ref: ") {
        rest.to_owned()
    } else if trimmed.len() >= 8 {
        format!("HEAD@{}", &trimmed[..8])
    } else {
        "HEAD".to_owned()
    };

    Some(VcsInfo {
        kind: "git".to_owned(),
        branch,
        repo_root_url: None,
        current_url: None,
    })
}

fn detect_svn(dir: &Path) -> Option<VcsInfo> {
    let wc_db = dir.join(".svn").join("wc.db");
    if !wc_db.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &wc_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));

    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT n.repos_path, r.root
             FROM NODES n
             JOIN REPOSITORY r ON r.id = n.repos_id
             WHERE n.local_relpath = ''
             ORDER BY n.op_depth DESC
             LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();

    let (repos_path, root_url) = row?;
    let clean_root = root_url.trim_end_matches('/').to_owned();
    let clean_rel = repos_path.trim_matches('/');
    let current_url = if clean_rel.is_empty() {
        clean_root.clone()
    } else {
        format!("{clean_root}/{clean_rel}")
    };
    let branch = if clean_rel.is_empty() {
        "/".to_owned()
    } else {
        clean_rel.to_owned()
    };

    Some(VcsInfo {
        kind: "svn".to_owned(),
        branch,
        repo_root_url: Some(clean_root),
        current_url: Some(current_url),
    })
}

fn run_hidden_cmd(program: &str, args: &[&str], cwd: &Path) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd
        .output()
        .map_err(|e| format!("无法启动 `{program}`（请确认已安装并加入 PATH）: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if !out.status.success() {
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("退出码 {}", out.status)
        };
        return Err(detail);
    }
    Ok(if stdout.is_empty() { stderr } else { stdout })
}

pub fn list_branches(dir: &Path, kind: &str) -> Result<Vec<String>, String> {
    match kind {
        "git" => {
            let out = run_hidden_cmd(
                "git",
                &["branch", "-a", "--format=%(refname:short)"],
                dir,
            )?;
            let mut set = BTreeSet::new();
            for line in out.lines() {
                let s = line.trim();
                if s.is_empty() || s.ends_with("/HEAD") || s == "HEAD" {
                    continue;
                }
                if let Some(stripped) = s.strip_prefix("origin/") {
                    if !stripped.is_empty() && stripped != "HEAD" {
                        set.insert(stripped.to_owned());
                        continue;
                    }
                }
                set.insert(s.to_owned());
            }
            Ok(set.into_iter().collect())
        }
        "svn" => {
            let info = detect_svn(dir).ok_or_else(|| "未检测到有效的 SVN 工作副本".to_owned())?;
            let root = info
                .repo_root_url
                .ok_or_else(|| "无法读取 SVN 仓库根 URL".to_owned())?;
            let mut branches = Vec::new();
            // Always offer trunk if present
            let trunk_url = format!("{root}/trunk");
            if run_hidden_cmd("svn", &["info", &trunk_url], dir).is_ok() {
                branches.push(trunk_url);
            }
            let branches_url = format!("{root}/branches");
            if let Ok(out) = run_hidden_cmd("svn", &["ls", &branches_url], dir) {
                for line in out.lines() {
                    let name = line.trim().trim_end_matches('/');
                    if !name.is_empty() {
                        branches.push(format!("{branches_url}/{name}"));
                    }
                }
            }
            Ok(branches)
        }
        other => Err(format!("不支持的 VCS 类型: {other}")),
    }
}

pub fn switch_branch(
    dir: &Path,
    kind: &str,
    target: &str,
    create_new: bool,
) -> Result<String, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("目标分支不能为空".to_owned());
    }
    match kind {
        "git" => {
            if create_new {
                run_hidden_cmd("git", &["switch", "-c", target], dir)
            } else {
                run_hidden_cmd("git", &["switch", target], dir)
            }
        }
        "svn" => {
            // Allow either full URL (`https://...`), `^/branches/...`, or relative path (`branches/...`)
            let resolved = if target.contains("://") || target.starts_with('^') {
                target.to_owned()
            } else if let Some(info) = detect_svn(dir) {
                if let Some(root) = info.repo_root_url {
                    format!("{}/{}", root.trim_end_matches('/'), target.trim_start_matches('/'))
                } else {
                    target.to_owned()
                }
            } else {
                target.to_owned()
            };
            run_hidden_cmd("svn", &["switch", &resolved], dir)
        }
        other => Err(format!("不支持的 VCS 类型: {other}")),
    }
}
