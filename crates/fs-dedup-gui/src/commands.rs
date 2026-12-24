use crate::state::{
    available_drive_letters, is_winfsp_installed, new_store_id, norm_path_key, AppConfig, AppState,
    MountPrefs, StoreEntry,
};
use crate::update::{stable_version, system32_tool, take_update_notice, UpdateNotice};
use crate::vcs::{self, VcsInfo};
use fs_dedup::filter::{matches_any, path_matches};
use fs_dedup::meta::is_hot_db_name;
use fs_dedup::{
    list_active_mounts, request_umount, spawn_daemon_mount_with_exe, store_mount_logs,
    ActiveMountInfo, Codec, CopyOptions, DedupStore, DedupSummary, DedupWorkspaceBackend,
    FsckSummary, GcSummary, ImportProgress, ImportSummary, StoreConfig, StoreDirEntry,
    StoreStats, SubtreeSummary, WorkspaceInfo, DEFAULT_PACK_TARGET_BYTES, DEFAULT_WORKSPACE,
    UNITY_IMPORT_EXCLUDE_PRESET, UNITY_NO_DEDUP_PRESET,
};
use serde::Serialize;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;
use tauri::ipc::Channel;
use tauri::State;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapPayload {
    pub config: AppConfig,
    pub startup_error: Option<String>,
    pub startup_report: String,
    pub active_mounts: Vec<ActiveMountInfo>,
    pub winfsp_ready: bool,
    pub dedupfs_exe: Option<String>,
    pub available_drive_letters: Vec<String>,
    pub update_notice: Option<UpdateNotice>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreOverview {
    pub stats: StoreStats,
    pub config: StoreConfig,
    pub workspaces: Vec<WorkspaceInfo>,
    pub active_mount: Option<ActiveMountInfo>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreSettingsMeta {
    pub config: StoreConfig,
    pub workspace_names: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyResult {
    pub mode: String,
    pub elapsed_secs: f64,
    pub summary_text: String,
    pub details: Vec<String>,
    pub dst_mounted_path: Option<String>,
    pub vcs: Option<VcsInfo>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteResult {
    pub mode: String,
    pub elapsed_secs: f64,
    pub summary_text: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupResult {
    pub mode: String,
    pub message: String,
    pub summary: Option<DedupSummary>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportProgressEvent {
    pub elapsed_secs: f64,
    pub mb_per_sec: f64,
    pub progress: ImportProgress,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnityPresets {
    pub import_exclude: Vec<String>,
    pub no_dedup: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FilterTestResult {
    pub excluded: bool,
    pub matched_exclude: Vec<String>,
    pub no_dedup: bool,
    pub matched_no_dedup: Vec<String>,
    pub hot_db_pinned: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogFileItem {
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
    pub is_prev: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallWinfspResult {
    pub installed: bool,
    pub method: String,
    pub message: String,
}

fn find_active_mount_for_entry(entry: &StoreEntry) -> Option<ActiveMountInfo> {
    let target = norm_path_key(Path::new(&entry.path));
    list_active_mounts()
        .into_iter()
        .find(|m| norm_path_key(Path::new(&m.store)) == target)
}

fn join_mounted_path(mount_point: &str, rel_path: &str) -> PathBuf {
    let trimmed = mount_point.trim_end_matches(['\\', '/']);
    let base = if trimmed.len() == 2 && trimmed.ends_with(':') {
        PathBuf::from(format!("{trimmed}\\"))
    } else {
        PathBuf::from(trimmed)
    };
    let clean = rel_path.trim_matches(['\\', '/']);
    if clean.is_empty() {
        base
    } else {
        base.join(clean.replace('/', "\\"))
    }
}

fn push_unique(list: &mut Vec<String>, pat: &str) {
    let trimmed = pat.trim();
    if trimmed.is_empty() {
        return;
    }
    if !list.iter().any(|x| x.eq_ignore_ascii_case(trimmed)) {
        list.push(trimmed.to_owned());
    }
}

#[tauri::command]
pub async fn get_bootstrap(state: State<'_, AppState>) -> Result<BootstrapPayload, String> {
    let config = state.config.lock().unwrap().clone();
    // Migrate v0.3.3 login settings on a normal launch. A missing or unreadable
    // config must never be interpreted as a request to remove a login task.
    let startup_error = if state.loaded_config {
        let enabled = config.needs_startup();
        tauri::async_runtime::spawn_blocking(move || crate::startup::configure(enabled))
            .await.unwrap_or_else(|e| Err(e.to_string())).err()
    } else {
        None
    };
    let dedupfs_exe = state
        .resolve_dedupfs_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let (active_mounts, available_drive_letters) = refresh_mounts().await?;
    Ok(BootstrapPayload {
        config,
        startup_error,
        startup_report: crate::startup::last_report(),
        active_mounts,
        winfsp_ready: is_winfsp_installed(),
        dedupfs_exe,
        available_drive_letters,
        update_notice: take_update_notice(),
    })
}

#[tauri::command]
pub async fn refresh_mounts() -> Result<(Vec<ActiveMountInfo>, Vec<String>), String> {
    tauri::async_runtime::spawn_blocking(|| (list_active_mounts(), available_drive_letters()))
        .await
        .map_err(|e| format!("mount refresh failed: {e}"))
}

#[tauri::command]
pub async fn preview_store_upgrade(path: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        use fs_dedup::migrate::{self, Mode};
        let root = PathBuf::from(path);
        if migrate::status(&root).map_err(|e| e.to_string())? == "v1" {
            return migrate::upgrade(&root, Mode::DryRun).map(Some).map_err(|e| e.to_string());
        }
        Ok(None)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn upgrade_store(path: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        use fs_dedup::migrate::{self, Mode};
        migrate::upgrade(Path::new(&path), Mode::InPlace)
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn add_existing_store(
    state: State<'_, AppState>,
    path: String,
    name: Option<String>,
    mount_point: Option<String>,
) -> Result<AppConfig, String> {
    let store_path = PathBuf::from(path.trim());
    let _cfg = DedupStore::read_config(&store_path).map_err(|e| e.to_string())?;
    let workspaces =
        DedupStore::list_workspace_names_readonly(&store_path).map_err(|e| e.to_string())?;
    let active_ws = if workspaces.iter().any(|w| w == DEFAULT_WORKSPACE) {
        DEFAULT_WORKSPACE.to_owned()
    } else if let Some(first) = workspaces.first() {
        first.clone()
    } else {
        DEFAULT_WORKSPACE.to_owned()
    };

    let display_name = name
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            store_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| store_path.to_string_lossy().into_owned())
        });

    let norm_new = norm_path_key(&store_path);
    let live_mount_point = list_active_mounts()
        .into_iter()
        .find(|m| norm_path_key(Path::new(&m.store)) == norm_new)
        .map(|m| m.mount_point);

    let mut cfg = state.config.lock().unwrap();
    if let Some(existing) = cfg
        .stores
        .iter_mut()
        .find(|s| norm_path_key(Path::new(&s.path)) == norm_new)
    {
        if let Some(mp) = mount_point.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            existing.mount_prefs.mount_point = mp.to_owned();
        } else if let Some(live_mp) = live_mount_point {
            existing.mount_prefs.mount_point = live_mp;
        }
        let existing_id = existing.id.clone();
        cfg.selected_store_id = Some(existing_id);
        state.save(&cfg)?;
        return Ok(cfg.clone());
    }

    let chosen_drive = mount_point
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or(live_mount_point)
        .unwrap_or_else(|| {
            let free_drives = available_drive_letters();
            let used_in_cfg: Vec<String> = cfg
                .stores
                .iter()
                .map(|s| s.mount_prefs.mount_point.to_ascii_uppercase())
                .collect();
            free_drives
                .iter()
                .find(|d| !used_in_cfg.contains(&d.to_ascii_uppercase()))
                .cloned()
                .or_else(|| free_drives.into_iter().next())
                .unwrap_or_else(|| "Z:".to_owned())
        });

    let id = new_store_id();
    cfg.stores.push(StoreEntry {
        id: id.clone(),
        name: display_name,
        path: store_path.to_string_lossy().into_owned(),
        active_workspace: active_ws,
        mount_prefs: MountPrefs {
            mount_point: chosen_drive,
            ..MountPrefs::default()
        },
    });
    cfg.selected_store_id = Some(id);
    state.save(&cfg)?;
    Ok(cfg.clone())
}

#[tauri::command]
pub fn init_new_store(
    state: State<'_, AppState>,
    path: String,
    name: Option<String>,
    mount_point: Option<String>,
    codec: String,
    pack_size_mb: u64,
    unity_preset: bool,
) -> Result<AppConfig, String> {
    let store_path = PathBuf::from(path.trim());
    let mut store_cfg = StoreConfig::default();
    store_cfg.codec = Codec::parse(&codec).map_err(|e| e.to_string())?;
    store_cfg.pack_target_bytes = if pack_size_mb == 0 {
        DEFAULT_PACK_TARGET_BYTES
    } else {
        pack_size_mb.saturating_mul(1024 * 1024)
    };
    if unity_preset {
        for &p in UNITY_IMPORT_EXCLUDE_PRESET {
            push_unique(&mut store_cfg.import_exclude, p);
        }
        for &p in UNITY_NO_DEDUP_PRESET {
            push_unique(&mut store_cfg.no_dedup, p);
        }
    }

    let store = DedupStore::init(&store_path, store_cfg).map_err(|e| e.to_string())?;
    store
        .create_workspace(DEFAULT_WORKSPACE)
        .map_err(|e| e.to_string())?;
    drop(store);

    add_existing_store(state, path, name, mount_point)
}

#[tauri::command(async)]
pub fn remove_store_from_list(
    state: State<'_, AppState>,
    store_id: String,
) -> Result<AppConfig, String> {
    let mut current = state.config.lock().unwrap();
    let mut cfg = current.clone();
    cfg.stores.retain(|s| s.id != store_id);
    if cfg.selected_store_id.as_deref() == Some(&store_id) {
        cfg.selected_store_id = cfg.stores.first().map(|s| s.id.clone());
    }
    state.save_stores(&mut current, cfg)
}

#[tauri::command]
pub fn select_store(state: State<'_, AppState>, store_id: String) -> Result<AppConfig, String> {
    let mut cfg = state.config.lock().unwrap();
    if cfg.stores.iter().any(|s| s.id == store_id) {
        cfg.selected_store_id = Some(store_id);
        state.save(&cfg)?;
    }
    Ok(cfg.clone())
}

#[tauri::command(async)]
pub fn update_store_entry(
    state: State<'_, AppState>,
    store_id: String,
    name: Option<String>,
    active_workspace: Option<String>,
    mount_prefs: Option<MountPrefs>,
) -> Result<AppConfig, String> {
    if let Some(prefs) = &mount_prefs {
        prefs.options()?;
    }
    let mut current = state.config.lock().unwrap();
    let mut cfg = current.clone();
    let entry = cfg
        .stores
        .iter_mut()
        .find(|s| s.id == store_id)
        .ok_or_else(|| format!("store `{store_id}` not found"))?;
    if let Some(n) = name {
        let t = n.trim();
        if !t.is_empty() {
            entry.name = t.to_owned();
        }
    }
    if let Some(ws) = active_workspace {
        let t = ws.trim();
        if !t.is_empty() {
            entry.active_workspace = t.to_owned();
        }
    }
    if let Some(prefs) = mount_prefs {
        entry.mount_prefs = prefs;
    }
    state.save_stores(&mut current, cfg)
}

#[tauri::command]
pub fn set_dedupfs_exe(
    state: State<'_, AppState>,
    exe_path: Option<String>,
) -> Result<(AppConfig, Option<String>), String> {
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.dedupfs_exe_override = exe_path
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        state.save(&cfg)?;
    }
    let resolved = state
        .resolve_dedupfs_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let cfg = state.config.lock().unwrap().clone();
    Ok((cfg, resolved))
}

#[tauri::command]
pub fn get_store_settings_meta(
    state: State<'_, AppState>,
    store_id: String,
) -> Result<StoreSettingsMeta, String> {
    let entry = state.get_store(&store_id)?;
    let p = PathBuf::from(&entry.path);
    let config = DedupStore::read_config(&p).map_err(|e| e.to_string())?;
    let workspace_names =
        DedupStore::list_workspace_names_readonly(&p).map_err(|e| e.to_string())?;
    Ok(StoreSettingsMeta {
        config,
        workspace_names,
    })
}

#[tauri::command]
pub async fn get_store_overview(
    state: State<'_, AppState>,
    store_id: String,
) -> Result<StoreOverview, String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let p = PathBuf::from(&entry.path);
        let config = DedupStore::read_config(&p).map_err(|e| e.to_string())?;
        let (stats, workspaces) =
            DedupStore::read_overview_readonly(&p).map_err(|e| e.to_string())?;
        let active_mount = find_active_mount_for_entry(&entry);
        Ok(StoreOverview {
            stats,
            config,
            workspaces,
            active_mount,
        })
    })
    .await
    .map_err(|e| format!("task join error: {e}"))?
}

#[tauri::command]
pub async fn mount_store(
    state: State<'_, AppState>,
    store_id: String,
    mount_point: Option<String>,
    fast_read: Option<bool>,
) -> Result<(String, Vec<ActiveMountInfo>), String> {
    let mut entry = state.get_store(&store_id)?;
    if let Some(mp) = mount_point {
        let trimmed = mp.trim();
        if !trimmed.is_empty() {
            entry.mount_prefs.mount_point = trimmed.to_owned();
        }
    }
    if let Some(fr) = fast_read {
        entry.mount_prefs.fast_read = fr;
    }
    let opts = entry.mount_prefs.options()?;
    // Persist updated mount point / fast_read preference
    {
        let mut cfg = state.config.lock().unwrap();
        if let Some(s) = cfg.stores.iter_mut().find(|s| s.id == store_id) {
            s.mount_prefs.mount_point = entry.mount_prefs.mount_point.clone();
            s.mount_prefs.fast_read = entry.mount_prefs.fast_read;
            let _ = state.save(&cfg);
        }
    }
    let exe = state.resolve_dedupfs_exe()?;

    tauri::async_runtime::spawn_blocking(move || {
        let p = &entry.mount_prefs;
        let summary = spawn_daemon_mount_with_exe(
            &exe,
            Path::new(&entry.path),
            &entry.active_workspace,
            Path::new(&p.mount_point),
            &opts,
        )
        .map_err(|e| e.to_string())?;
        Ok((summary, list_active_mounts()))
    })
    .await
    .map_err(|e| format!("mount task failed: {e}"))?
}

#[tauri::command]
pub async fn unmount_point(
    mount_point: String,
    force: bool,
) -> Result<(String, Vec<ActiveMountInfo>), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let reply = request_umount(Path::new(&mount_point), force).map_err(|e| e.to_string())?;
        Ok((reply, list_active_mounts()))
    })
    .await
    .map_err(|e| format!("umount task failed: {e}"))?
}

#[tauri::command]
pub async fn list_store_entries(
    state: State<'_, AppState>,
    store_id: String,
    rel_path: String,
) -> Result<Vec<StoreDirEntry>, String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let active_mount = find_active_mount_for_entry(&entry);
        let ws = active_mount
            .as_ref()
            .map(|m| m.workspace.as_str())
            .unwrap_or(&entry.active_workspace);
        DedupStore::list_dir_readonly(&entry.path, ws, &rel_path).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("list dir task failed: {e}"))?
}

#[tauri::command]
pub async fn detect_directory_vcs(
    state: State<'_, AppState>,
    store_id: String,
    pid: u32,
    paths: Vec<String>,
) -> Result<Vec<Option<VcsInfo>>, String> {
    if paths.len() > 32 || paths.iter().any(|path| {
        path.contains([':', '\\']) || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    }) {
        return Err("invalid directory probe".into());
    }
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mount = find_active_mount_for_entry(&entry)
            .filter(|m| m.responsive && m.pid == pid)
            .ok_or("挂载已变化，请刷新目录")?;
        Ok(paths.iter().map(|p| vcs::detect_vcs(&join_mounted_path(&mount.mount_point, p))).collect())
    })
    .await
    .map_err(|e| format!("VCS detection failed: {e}"))?
}

#[tauri::command]
pub async fn get_subtree_summary(
    state: State<'_, AppState>,
    store_id: String,
    rel_path: String,
) -> Result<SubtreeSummary, String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let active_mount = find_active_mount_for_entry(&entry);
        let ws = active_mount
            .as_ref()
            .map(|m| m.workspace.as_str())
            .unwrap_or(&entry.active_workspace);
        DedupStore::subtree_summary_readonly(&entry.path, ws, &rel_path).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("subtree summary failed: {e}"))?
}

#[tauri::command]
pub fn check_store_path(
    state: State<'_, AppState>,
    store_id: String,
    rel_path: String,
) -> Result<Option<bool>, String> {
    let entry = state.get_store(&store_id)?;
    let active_mount = find_active_mount_for_entry(&entry);
    let ws = active_mount
        .as_ref()
        .map(|m| m.workspace.as_str())
        .unwrap_or(&entry.active_workspace);
    DedupStore::path_exists_readonly(&entry.path, ws, &rel_path).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn copy_store_path(
    state: State<'_, AppState>,
    store_id: String,
    src: String,
    dst: String,
    into: bool,
    keep_going: bool,
    on_progress: Channel<fs_dedup::copy::CopyProgress>,
) -> Result<CopyResult, String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let opts = CopyOptions {
            into,
            keep_going,
            allow_self: false,
        };
        let t0 = Instant::now();
        let store_path = PathBuf::from(&entry.path);
        let active_mount = find_active_mount_for_entry(&entry);
        let mut report = move |p| {
            let _ = on_progress.send(p);
        };

        if let Some(m) = active_mount {
            let (summary_text, details) = fs_dedup::mount::live_cp_with_progress(
                &m.pipe_name, src.trim(), dst.trim(), opts, Some(&mut report),
            )
            .map_err(|e| e.to_string())?;
            let dst_rel = compute_result_rel_path(src.trim(), dst.trim(), into);
            let dst_os = join_mounted_path(&m.mount_point, &dst_rel);
            let vcs_info = vcs::detect_vcs(&dst_os);
            return Ok(CopyResult {
                mode: "live".to_owned(),
                elapsed_secs: t0.elapsed().as_secs_f64(),
                summary_text,
                details,
                dst_mounted_path: Some(dst_os.to_string_lossy().into_owned()),
                vcs: vcs_info,
            });
        }

        let store = DedupStore::open(&store_path).map_err(|e| e.to_string())?;
        let backend =
            DedupWorkspaceBackend::open(store, &entry.active_workspace).map_err(|e| e.to_string())?;
        let sum = backend
            .copy_tree_with_progress(src.trim(), dst.trim(), opts, report)
            .map_err(|e| e.to_string())?;
        let summary_text = format!(
            "{} 文件, {} 目录, 共享 {} 个块, Overlay 写入 {} B",
            sum.files, sum.dirs, sum.shared_chunks, sum.overlay_bytes
        );
        Ok(CopyResult {
            mode: "offline".to_owned(),
            elapsed_secs: t0.elapsed().as_secs_f64(),
            summary_text,
            details: sum.errors,
            dst_mounted_path: None,
            vcs: None,
        })
    })
    .await
    .map_err(|e| format!("copy task failed: {e}"))?
}

#[tauri::command]
pub async fn rename_store_path(
    state: State<'_, AppState>,
    store_id: String,
    workspace: String,
    pid: Option<u32>,
    rel_path: String,
    inode: String,
    new_name: String,
) -> Result<(), String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let id = inode.parse::<u64>().map_err(|_| "文件标识无效")?;
        rename_entry(&entry, &workspace, pid, &rel_path, id, &new_name)
    })
    .await
    .map_err(|e| format!("rename task failed: {e}"))?
}

fn rename_entry(
    entry: &StoreEntry, workspace: &str, pid: Option<u32>, source: &str, inode: u64, name: &str,
) -> Result<(), String> {
    match (pid, find_active_mount_for_entry(entry)) {
        (Some(pid), Some(m)) if m.responsive && m.pid == pid && m.workspace == workspace => {
            let dest = fs_dedup::store::rename_destination(source, name).map_err(|e| e.to_string())?;
            crate::rename::online(&join_mounted_path(&m.mount_point, ""), source, &dest, inode)
        }
        (None, None) if workspace == entry.active_workspace => {
            DedupStore::rename_offline(&entry.path, workspace, source, inode, name)
                .map_err(|e| match e {
                    fs_dedup::Error::AlreadyExists(_) => "同名文件或目录已存在，不会覆盖".to_owned(),
                    other => other.to_string(),
                })
        }
        _ => Err("挂载或工作区已变化，请刷新目录后重试".to_owned()),
    }
}

#[tauri::command]
pub async fn delete_store_path(
    state: State<'_, AppState>,
    store_id: String,
    rel_path: String,
    on_progress: Channel<fs_dedup::backend::RemoveProgress>,
) -> Result<DeleteResult, String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let t0 = Instant::now();
        let target = rel_path.trim();
        let report = move |p| {
            let _ = on_progress.send(p);
        };
        if let Some(m) = find_active_mount_for_entry(&entry) {
            let summary_text = fs_dedup::mount::live_rm_with_progress(&m.pipe_name, target, report)
                .map_err(|e| e.to_string())?;
            return Ok(DeleteResult {
                mode: "live".to_owned(),
                elapsed_secs: t0.elapsed().as_secs_f64(),
                summary_text,
            });
        }

        let store = DedupStore::open(&entry.path).map_err(|e| e.to_string())?;
        let backend =
            DedupWorkspaceBackend::open(store, &entry.active_workspace).map_err(|e| e.to_string())?;
        let s = backend
            .remove_tree_with_progress(target, |_| false, report)
            .map_err(|e| e.to_string())?;
        let summary_text = format!(
            "files={} dirs={} bytes={} overlay_bytes={} released_chunks={}",
            s.files, s.dirs, s.bytes, s.overlay_bytes, s.released_chunks
        );
        Ok(DeleteResult {
            mode: "offline".to_owned(),
            elapsed_secs: t0.elapsed().as_secs_f64(),
            summary_text,
        })
    })
    .await
    .map_err(|e| format!("delete task failed: {e}"))?
}

fn compute_result_rel_path(src: &str, dst: &str, into: bool) -> String {
    let clean_dst = dst.trim_matches(['/', '\\']).replace('\\', "/");
    if !into {
        return clean_dst;
    }
    let src_leaf = src
        .trim_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    if clean_dst.is_empty() {
        src_leaf.to_owned()
    } else if src_leaf.is_empty() {
        clean_dst
    } else {
        format!("{clean_dst}/{src_leaf}")
    }
}

#[tauri::command]
pub async fn list_vcs_branches(os_path: String, kind: String) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || vcs::list_branches(Path::new(&os_path), &kind))
        .await
        .map_err(|e| format!("vcs list failed: {e}"))?
}

#[tauri::command]
pub async fn switch_vcs_branch(
    os_path: String,
    kind: String,
    target: String,
    create_new: bool,
) -> Result<(String, Option<VcsInfo>), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = PathBuf::from(&os_path);
        let output = vcs::switch_branch(&p, &kind, &target, create_new)?;
        let updated = vcs::detect_vcs(&p);
        Ok((output, updated))
    })
    .await
    .map_err(|e| format!("vcs switch failed: {e}"))?
}

#[tauri::command]
pub async fn manage_cache(
    state: State<'_, AppState>,
    store_id: String,
    pid: u32,
    action: fs_dedup::mount::CacheAction,
) -> Result<fs_dedup::pack::CacheStats, String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        fs_dedup::mount::manage_cache(Path::new(&entry.path), Some(pid), action)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("cache task failed: {e}"))?
}

#[tauri::command]
pub async fn run_dedup(
    state: State<'_, AppState>,
    store_id: String,
    idle_secs: u64,
) -> Result<DedupResult, String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(reply) = fs_dedup::mount::forward_dedup_if_mounted(
            Path::new(&entry.path), Some(&entry.active_workspace), idle_secs,
        ).map_err(|e| e.to_string())? {
            return Ok(DedupResult {
                mode: "live".to_owned(),
                message: reply,
                summary: None,
            });
        }
        let store = DedupStore::open(&entry.path).map_err(|e| e.to_string())?;
        let sum = store
            .dedup_workspace(Some(&entry.active_workspace), idle_secs, |_, _| false)
            .map_err(|e| e.to_string())?;
        let msg = format!(
            "已去重 {}/{} 个 Overlay 文件，回收 Overlay {} B",
            sum.deduped_files, sum.scanned, sum.reclaimed_overlay_bytes
        );
        Ok(DedupResult {
            mode: "offline".to_owned(),
            message: msg,
            summary: Some(sum),
        })
    })
    .await
    .map_err(|e| format!("dedup task failed: {e}"))?
}

#[tauri::command]
pub async fn run_gc(state: State<'_, AppState>, store_id: String, threshold: u8) -> Result<GcSummary, String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(m) = find_active_mount_for_entry(&entry) {
            return Err(format!("Store 当前已挂载于 {}，请先卸载后再执行 GC", m.mount_point));
        }
        let store = DedupStore::open(&entry.path).map_err(|e| e.to_string())?;
        store.gc(threshold).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("gc task failed: {e}"))?
}

#[tauri::command]
pub async fn run_fsck(
    state: State<'_, AppState>,
    store_id: String,
    fix: bool,
    verify_packs: bool,
) -> Result<FsckSummary, String> {
    let entry = state.get_store(&store_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        if fix {
            if let Some(m) = find_active_mount_for_entry(&entry) {
                return Err(format!(
                    "Store 当前已挂载于 {}，修复模式（--fix）需要先卸载",
                    m.mount_point
                ));
            }
        }
        let store = DedupStore::open(&entry.path).map_err(|e| e.to_string())?;
        store
            .fsck_with_options(fix, verify_packs)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("fsck task failed: {e}"))?
}

type ImportJobs = std::collections::HashMap<String, (String, fs_dedup::ImportControl)>;

#[derive(Clone, Default)]
pub struct Imports(std::sync::Arc<std::sync::Mutex<ImportJobs>>);

struct ImportGuard(Imports, String);

impl Drop for ImportGuard {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().remove(&self.1);
    }
}

impl Imports {
    fn register(&self, store: String, id: String, token: fs_dedup::ImportControl) -> Result<ImportGuard, String> {
        let mut jobs = self.0.lock().unwrap();
        if jobs.contains_key(&store) {
            return Err("这个库已有导入任务".into());
        }
        jobs.insert(store.clone(), (id, token));
        Ok(ImportGuard(self.clone(), store))
    }

    fn cancel(&self, store: &str, id: &str) -> bool {
        self.0.lock().unwrap().get(store)
            .is_some_and(|(job, token)| job == id && token.cancel())
    }
}

#[test]
fn late_cancel_cannot_stop_replacement_import() {
    let imports = Imports::default();
    let token = fs_dedup::ImportControl::default;
    let guard = imports.register("ws".into(), "a".into(), token()).unwrap();
    assert!(imports.register("ws".into(), "b".into(), token()).is_err());
    assert!(imports.cancel("ws", "a"));
    drop(guard);
    let _guard = imports.register("ws".into(), "b".into(), token()).unwrap();
    assert!(!imports.cancel("ws", "a"));
    assert!(imports.cancel("ws", "b"));
}

#[tauri::command]
pub fn cancel_import(imports: State<'_, Imports>, store_id: String, job_id: String) -> bool {
    imports.cancel(&store_id, &job_id)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn run_import(
    imports: State<'_, Imports>,
    job_id: String,
    stream_pinned: bool,
    state: State<'_, AppState>,
    store_id: String,
    source_dir: String,
    target_path: Option<String>,
    update: bool,
    extra_excludes: Vec<String>,
    threads: Option<usize>,
    on_progress: Channel<ImportProgressEvent>,
) -> Result<ImportSummary, String> {
    let entry = state.get_store(&store_id)?;
    let control = fs_dedup::ImportControl::default().stream_pinned(stream_pinned);
    let guard = imports.register(store_id, job_id, control.clone())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        if let Some(m) = find_active_mount_for_entry(&entry) {
            return Err(format!(
                "Store 当前已挂载于 {}，导入目录前请先卸载",
                m.mount_point
            ));
        }
        let store = DedupStore::open(&entry.path).map_err(|e| e.to_string())?;
        let thread_count = threads
            .filter(|&n| n > 0)
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(8)
            });
        let clean_target = target_path
            .map(|s| s.trim().trim_matches(['/', '\\']).replace('\\', "/"))
            .filter(|s| !s.is_empty());

        let start = Instant::now();
        let cb = Box::new(move |p: ImportProgress| {
            let elapsed = start.elapsed().as_secs_f64().max(0.001);
            let mb_s = p.logical_bytes as f64 / (1024.0 * 1024.0) / elapsed;
            let _ = on_progress.send(ImportProgressEvent {
                elapsed_secs: elapsed,
                mb_per_sec: mb_s,
                progress: p,
            });
        });

        store
            .import_controlled(
                Path::new(source_dir.trim()),
                &entry.active_workspace,
                clean_target.as_deref(),
                thread_count,
                &extra_excludes,
                update,
                control,
                Some(cb),
            )
            .map_err(|e| match e {
                fs_dedup::Error::ImportCancelled => "已取消导入。更新或子目录可能保留已提交的内容，请用同一源目录和目标执行更新以继续。".into(),
                other => other.to_string(),
            })
    })
    .await
    .map_err(|e| format!("import task failed: {e}"))?
}

#[tauri::command]
pub fn update_store_config(
    state: State<'_, AppState>,
    store_id: String,
    import_exclude: Vec<String>,
    no_dedup: Vec<String>,
    verify_reads: bool,
) -> Result<StoreConfig, String> {
    let entry = state.get_store(&store_id)?;
    DedupStore::update_config(&entry.path, |cfg| {
        cfg.import_exclude.clear();
        for p in &import_exclude {
            push_unique(&mut cfg.import_exclude, p);
        }
        cfg.no_dedup.clear();
        for p in &no_dedup {
            push_unique(&mut cfg.no_dedup, p);
        }
        cfg.verify_reads = verify_reads;
    })
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_unity_presets() -> UnityPresets {
    UnityPresets {
        import_exclude: UNITY_IMPORT_EXCLUDE_PRESET
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        no_dedup: UNITY_NO_DEDUP_PRESET
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    }
}

#[tauri::command]
pub fn test_filter_path(
    import_exclude: Vec<String>,
    no_dedup: Vec<String>,
    sample_path: String,
) -> FilterTestResult {
    let matched_exclude: Vec<String> = import_exclude
        .iter()
        .filter(|p| path_matches(&sample_path, p))
        .cloned()
        .collect();
    let matched_no_dedup: Vec<String> = no_dedup
        .iter()
        .filter(|p| path_matches(&sample_path, p))
        .cloned()
        .collect();
    let leaf = sample_path
        .trim_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    FilterTestResult {
        excluded: matches_any(&sample_path, &import_exclude),
        matched_exclude,
        no_dedup: matches_any(&sample_path, &no_dedup),
        matched_no_dedup,
        hot_db_pinned: is_hot_db_name(leaf),
    }
}

#[tauri::command]
pub fn list_store_logs(state: State<'_, AppState>, store_id: String) -> Result<Vec<LogFileItem>, String> {
    let entry = state.get_store(&store_id)?;
    let files = store_mount_logs(Path::new(&entry.path));
    let mut out = Vec::new();
    for path in files {
        if !is_mount_log(Path::new(&entry.path), &path) {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size_bytes = fs::metadata(&path).map_or(0, |m| m.len());
        let is_prev = name.ends_with(".prev.log");
        out.push(LogFileItem {
            name,
            path: path.to_string_lossy().into_owned(),
            size_bytes,
            is_prev,
        });
    }
    Ok(out)
}

fn is_mount_log(store: &Path, path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(key) = name.strip_prefix("mount-")
        .and_then(|s| s.strip_suffix(".prev.log").or_else(|| s.strip_suffix(".log")))
    else { return false };
    if key.len() != 16 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(root) = store.canonicalize() else { return false };
    path.canonicalize().is_ok_and(|p| p == root.join("mounts").join(name))
}

#[tauri::command]
pub fn read_log_tail(
    state: State<'_, AppState>, store_id: String, log_path: String, max_bytes: Option<u64>,
) -> Result<String, String> {
    let entry = state.get_store(&store_id)?;
    read_mount_log(Path::new(&entry.path), Path::new(&log_path), max_bytes)
}

fn read_mount_log(store: &Path, path: &Path, max_bytes: Option<u64>) -> Result<String, String> {
    use std::os::windows::fs::OpenOptionsExt;
    let log = store_mount_logs(store).into_iter()
        .find(|file| file == path && is_mount_log(store, file))
        .ok_or("只能读取当前库的挂载日志")?;
    let limit = max_bytes.unwrap_or(65_536).min(1024 * 1024);
    let mut file = File::options().read(true)
        .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(log).map_err(|e| format!("打开日志失败: {e}"))?;
    let len = file.metadata().map_or(0, |m| m.len());
    if len > limit {
        file.seek(SeekFrom::Start(len - limit))
            .map_err(|e| format!("读取日志偏移失败: {e}"))?;
    }
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf)
        .map_err(|e| format!("读取日志失败: {e}"))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn local_directory(path: &str) -> Result<&Path, String> {
    use std::path::{Component, Prefix};
    let dir = Path::new(path);
    if !dir.is_absolute()
        || !matches!(dir.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        || dir.components().any(|p| matches!(p, Component::ParentDir))
        || !dir.is_dir()
    {
        return Err("请选择本机盘符下的有效目录".into());
    }
    Ok(dir)
}

fn explorer() -> Result<Command, String> {
    let root = std::env::var_os("SystemRoot").ok_or("missing SystemRoot")?;
    Ok(Command::new(PathBuf::from(root).join("explorer.exe")))
}

#[tauri::command]
pub fn open_in_explorer(path: String) -> Result<(), String> {
    explorer()?.arg(local_directory(&path)?)
        .spawn()
        .map_err(|e| format!("打开资源管理器失败: {e}"))?;
    Ok(())
}

#[tauri::command]
pub fn open_in_terminal(path: String) -> Result<(), String> {
    let dir = local_directory(&path)?;
    // Keep directory names out of shell and Windows Terminal command lines.
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let wt = PathBuf::from(local).join(r"Microsoft\WindowsApps\wt.exe");
        if Command::new(wt).current_dir(dir).args(["-d", "."]).spawn().is_ok() {
            return Ok(());
        }
    }
    Command::new(system32_tool(r"WindowsPowerShell\v1.0\powershell.exe"))
        .current_dir(dir).args(["-NoProfile", "-NoExit"])
        .spawn()
        .map_err(|e| format!("打开终端失败: {e}"))?;
    Ok(())
}

#[tauri::command]
pub fn check_winfsp() -> bool {
    is_winfsp_installed()
}

#[tauri::command]
pub async fn latest_release_redirect() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(|| {
        use std::os::windows::process::CommandExt;
        let curl = PathBuf::from(std::env::var_os("SystemRoot").ok_or("missing SystemRoot")?)
            .join("System32").join("curl.exe");
        let output = Command::new(curl)
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .args([
                "-q", "--silent", "--head", "--max-time", "8", "--output", "NUL",
                "--write-out", "%{redirect_url}",
                "https://github.com/rexzhao/layer-fs/releases/latest",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() || output.stdout.is_empty() {
            return Err("无法查询 GitHub 发布页".to_owned());
        }
        String::from_utf8(output.stdout).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn allowed_url(url: &str) -> bool {
    url == "https://winfsp.dev/rel/"
        || url.strip_prefix("https://github.com/rexzhao/layer-fs/releases/tag/")
            .and_then(stable_version).is_some()
}

#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    if !allowed_url(&url) {
        return Err("仅允许打开 WinFsp 官网和本项目的正式发布页".to_owned());
    }
    explorer()?.arg(url)
        .spawn()
        .map_err(|e| format!("打开浏览器失败: {e}"))?;
    Ok(())
}

#[tauri::command]
pub async fn restart_explorer() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(|| {
        #[cfg(windows)]
        use std::os::windows::process::CommandExt;
        #[cfg(windows)]
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut kill = Command::new(system32_tool("taskkill.exe"));
        kill.args(["/F", "/IM", "explorer.exe"]);
        #[cfg(windows)]
        kill.creation_flags(CREATE_NO_WINDOW);
        let _ = kill.output();

        std::thread::sleep(std::time::Duration::from_millis(400));

        explorer()?
            .spawn()
            .map_err(|e| format!("重新启动 explorer.exe 失败: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("重启 explorer.exe 任务失败: {e}"))?
}

fn find_bundled_winfsp_msi() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let entries = fs::read_dir(&exe_dir).ok()?;
    let mut matches: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            name.starts_with("winfsp") && name.ends_with(".msi") && p.is_file()
        })
        .collect();
    matches.sort();
    matches.pop()
}

fn run_msiexec(msi_path: &Path) -> Result<(), String> {
    let status = Command::new(system32_tool("msiexec.exe"))
        .arg("/i")
        .arg(msi_path)
        .arg("/qb")
        .status()
        .map_err(|e| format!("无法启动 msiexec.exe: {e}"))?;
    if status.success() || status.code() == Some(3010) {
        Ok(())
    } else if status.code() == Some(1602) {
        Err("安装已被用户取消".to_owned())
    } else {
        Err(format!("msiexec 安装退出（退出码 {:?}）", status.code()))
    }
}

#[tauri::command]
pub async fn install_winfsp(local_msi_path: Option<String>) -> Result<InstallWinfspResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(windows)]
        use std::os::windows::process::CommandExt;
        #[cfg(windows)]
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        if is_winfsp_installed() {
            return Ok(InstallWinfspResult {
                installed: true,
                method: "existing".to_owned(),
                message: "WinFsp 已安装且就绪".to_owned(),
            });
        }

        // 1. Explicit local MSI or bundled `winfsp*.msi` next to dedupfs-gui.exe
        let msi_candidate = local_msi_path
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(find_bundled_winfsp_msi);

        if let Some(msi) = msi_candidate {
            if !msi.is_absolute()
                || !msi.extension().is_some_and(|s| s.eq_ignore_ascii_case("msi"))
                || !msi.is_file()
            {
                return Err(format!("未找到 MSI 安装包: {}", msi.display()));
            }
            run_msiexec(&msi)?;
            let ok = is_winfsp_installed();
            return Ok(InstallWinfspResult {
                installed: ok,
                method: "msi".to_owned(),
                message: if ok {
                    "已通过 MSI 完成 WinFsp 安装".to_owned()
                } else {
                    "MSI 安装器已退出，但未检测到 winfsp-x64.dll，请尝试重启或手动安装".to_owned()
                },
            });
        }

        // 2. Try winget (`WinFsp.WinFsp`) if available
        let mut winget_err: Option<String> = None;
        let has_winget = {
            let mut c = Command::new("winget.exe");
            c.arg("--version");
            #[cfg(windows)]
            c.creation_flags(CREATE_NO_WINDOW);
            c.output().is_ok_and(|o| o.status.success())
        };
        if has_winget {
            let mut c = Command::new("winget.exe");
            c.args([
                "install",
                "--id",
                "WinFsp.WinFsp",
                "-e",
                "--accept-package-agreements",
                "--accept-source-agreements",
            ]);
            #[cfg(windows)]
            c.creation_flags(CREATE_NO_WINDOW);
            match c.output() {
                Ok(out) => {
                    if is_winfsp_installed() {
                        return Ok(InstallWinfspResult {
                            installed: true,
                            method: "winget".to_owned(),
                            message: "已通过 winget 完成 WinFsp 安装".to_owned(),
                        });
                    }
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                    winget_err = Some(if !stderr.is_empty() { stderr } else { stdout });
                }
                Err(e) => {
                    winget_err = Some(e.to_string());
                }
            }
        }

        // 3. Fallback: fetch latest official MSI from GitHub Releases and launch msiexec
        let temp_msi = std::env::temp_dir().join("dedupfs-winfsp-installer.msi");
        let ps_script = format!(
            "$ErrorActionPreference = 'Stop'; \
             [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
             $rel = Invoke-RestMethod -Uri 'https://api.github.com/repos/winfsp/winfsp/releases/latest' -Headers @{{'User-Agent'='dedupfs-gui'}}; \
             $asset = $rel.assets | Where-Object {{ $_.name -like 'winfsp-*.msi' }} | Select-Object -First 1; \
             if (-not $asset) {{ throw '未在 GitHub Releases 找到 WinFsp MSI 安装包' }}; \
             Invoke-WebRequest -Uri $asset.browser_download_url -OutFile '{}'",
            temp_msi.display().to_string().replace('\'', "''")
        );
        let mut dl = Command::new(system32_tool(r"WindowsPowerShell\v1.0\powershell.exe"));
        dl.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_script]);
        #[cfg(windows)]
        dl.creation_flags(CREATE_NO_WINDOW);

        let dl_out = dl
            .output()
            .map_err(|e| format!("无法启动 PowerShell 下载 WinFsp: {e}"))?;
        if !dl_out.status.success() {
            let dl_err = String::from_utf8_lossy(&dl_out.stderr).trim().to_owned();
            let detail = match winget_err {
                Some(we) if !we.is_empty() => format!("winget 失败: {we}\nGitHub 下载失败: {dl_err}"),
                _ => format!("下载 WinFsp 安装包失败: {dl_err}"),
            };
            return Err(format!("{detail}\n可尝试点击「选择本地 .msi」离线安装，或打开官网手动下载。"));
        }

        run_msiexec(&temp_msi)?;
        let _ = fs::remove_file(&temp_msi);
        let ok = is_winfsp_installed();
        Ok(InstallWinfspResult {
            installed: ok,
            method: "github-msi".to_owned(),
            message: if ok {
                "已下载并完成 WinFsp 安装".to_owned()
            } else {
                "安装程序已退出，但未检测到 winfsp-x64.dll，请点击「重新检测」或手动安装".to_owned()
            },
        })
    })
    .await
    .map_err(|e| format!("WinFsp 安装任务失败: {e}"))?
}

#[cfg(test)]
mod gui_boundary_tests {
    use super::*;

    #[test]
    fn only_official_release_links_and_winfsp_are_allowed() {
        assert!(allowed_url("https://winfsp.dev/rel/"));
        assert!(allowed_url("https://github.com/rexzhao/layer-fs/releases/tag/v1.2.3"));
        for url in ["https://example.org/", "https://winfsp.dev/rel/?a=1",
                    "https://github.com/rexzhao/layer-fs/releases/tag/v1.2.3/extra"] {
            assert!(!allowed_url(url));
        }
    }

    #[test]
    fn directory_and_log_inputs_are_scoped() {
        let root = std::env::temp_dir().join(format!("gui-logs-{}", std::process::id()));
        let logs = root.join("mounts");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&logs).unwrap();
        assert!(local_directory(root.to_str().unwrap()).is_ok());
        for bad in ["relative", r"\\server\share", r"C:\dir\.."] {
            assert!(local_directory(bad).is_err());
        }
        for suffix in ["log", "prev.log"] {
            let log = logs.join(format!("mount-0123456789abcdef.{suffix}"));
            fs::write(&log, b"abc123").unwrap();
            assert_eq!(read_mount_log(&root, &log, Some(3)).unwrap(), "123");
            assert!(read_mount_log(&logs, &log, None).is_err());
            assert!(local_directory(log.to_str().unwrap()).is_err());
            fs::remove_file(log).unwrap();
        }
        let other = logs.join("other.log");
        fs::write(&other, b"private").unwrap();
        assert!(read_mount_log(&root, &other, None).is_err());
        fs::remove_file(other).unwrap();
        fs::remove_dir(logs).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
