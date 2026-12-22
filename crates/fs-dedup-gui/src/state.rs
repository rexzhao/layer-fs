use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MountMode {
    Disk,
    Manager,
    Net,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountPrefs {
    #[serde(default)]
    pub auto_mount: bool,
    pub mount_point: String,
    pub net: bool,
    #[serde(default)]
    pub mount_mode: Option<MountMode>,
    pub unc_prefix: Option<String>,
    pub cache_mb: u64,
    pub dedup_interval_secs: u64,
    pub dedup_idle_secs: u64,
    pub fast_read: bool,
    #[serde(default)]
    pub auto_gc: Option<bool>,
    #[serde(default)]
    pub meta_mode: fs_dedup::resident::MetaMode,
}

impl MountPrefs {
    pub fn options(&self) -> Result<fs_dedup::MountOptions, String> {
        let prefix = self.unc_prefix.clone().filter(|s| !s.trim().is_empty());
        let unc_point = self.mount_point.starts_with(r"\\") || self.mount_point.starts_with("//");
        let net = match self.mount_mode {
            Some(MountMode::Disk) if unc_point => return Err("本地磁盘不能使用 UNC 挂载点".into()),
            Some(mode) => mode == MountMode::Net,
            None => self.net || prefix.is_some() || unc_point,
        };
        let opts = fs_dedup::MountOptions {
            meta_mode: self.meta_mode,
            auto_gc: self.auto_gc,
            cache_bytes: (self.cache_mb as usize).saturating_mul(1024 * 1024),
            dedup_interval_secs: self.dedup_interval_secs,
            dedup_idle_secs: self.dedup_idle_secs,
            info_timeout_ms: if self.fast_read { u32::MAX } else { 5000 },
            post_cleanup_when_modified_only: false,
            net,
            mount_manager: self.mount_mode == Some(MountMode::Manager),
            unc_prefix: if net { prefix } else { None },
        };
        opts.checked_point(Path::new(&self.mount_point)).map_err(|e| e.to_string())?;
        Ok(opts)
    }
}

impl Default for MountPrefs {
    fn default() -> Self {
        Self {
            auto_mount: false,
            mount_point: "Z:".to_owned(),
            net: true,
            mount_mode: None,
            unc_prefix: None,
            cache_mb: 256,
            dedup_interval_secs: 60,
            dedup_idle_secs: 30,
            fast_read: false,
            auto_gc: None,
            meta_mode: Default::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub active_workspace: String,
    #[serde(default)]
    pub mount_prefs: MountPrefs,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub stores: Vec<StoreEntry>,
    pub selected_store_id: Option<String>,
    pub dedupfs_exe_override: Option<String>,
}

impl AppConfig {
    pub fn needs_startup(&self) -> bool {
        self.stores.iter().any(|s| s.mount_prefs.auto_mount)
    }
}

#[test]
fn startup_follows_first_opt_in_and_last_opt_out_or_removal() {
    let mut cfg = AppConfig::default();
    assert!(!cfg.needs_startup());
    for id in ["one", "two", "three"] {
        cfg.stores.push(StoreEntry {
            id: id.into(),
            name: id.into(),
            path: id.into(),
            active_workspace: "main".into(),
            mount_prefs: MountPrefs::default(),
        });
    }
    assert!(!cfg.needs_startup());
    cfg.stores[1].mount_prefs.auto_mount = true;
    assert!(cfg.needs_startup());
    cfg.stores[2].mount_prefs.auto_mount = true;
    cfg.stores[1].mount_prefs.auto_mount = false;
    assert!(cfg.needs_startup());
    cfg.stores[2].mount_prefs.auto_mount = false;
    assert!(!cfg.needs_startup());
    cfg.stores[2].mount_prefs.auto_mount = true;
    cfg.stores.pop();
    assert!(!cfg.needs_startup());
}

pub struct AppState {
    pub config: Mutex<AppConfig>,
    config_path: PathBuf,
    pub loaded_config: bool,
}

impl AppState {
    pub fn load() -> Self {
        let config_path = default_config_path();
        let config = fs::read_to_string(&config_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<AppConfig>(&raw).ok());
        Self {
            loaded_config: config.is_some(),
            config: Mutex::new(config.unwrap_or_default()),
            config_path,
        }
    }

    // Keep the old preferences if Windows refuses registration. If saving
    // fails after registration, restore the previous login behavior.
    pub fn save_stores(&self, current: &mut AppConfig, next: AppConfig) -> Result<AppConfig, String> {
        let before = current.needs_startup();
        let after = next.needs_startup();
        if before != after {
            crate::startup::configure(after)?;
        }
        if let Err(error) = self.save(&next) {
            if before != after {
                crate::startup::configure(before)
                    .map_err(|e| format!("{error}。恢复登录启动设置失败：{e}"))?;
            }
            return Err(error);
        }
        *current = next;
        Ok(current.clone())
    }

    pub fn save(&self, cfg: &AppConfig) -> Result<(), String> {
        if let Some(parent) = self.config_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create config dir {}: {e}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(cfg)
            .map_err(|e| format!("failed to serialize gui config: {e}"))?;
        let tmp = self.config_path.with_extension("json.tmp");
        fs::write(&tmp, json)
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &self.config_path)
            .map_err(|e| format!("failed to save {}: {e}", self.config_path.display()))?;
        Ok(())
    }

    pub fn get_store(&self, store_id: &str) -> Result<StoreEntry, String> {
        let cfg = self.config.lock().unwrap();
        cfg.stores
            .iter()
            .find(|s| s.id == store_id)
            .cloned()
            .ok_or_else(|| format!("store `{store_id}` not found in app config"))
    }

    pub fn resolve_dedupfs_exe(&self) -> Result<PathBuf, String> {
        let override_path = self.config.lock().unwrap().dedupfs_exe_override.clone();
        if let Some(raw) = override_path.filter(|s| !s.trim().is_empty()) {
            let p = PathBuf::from(raw.trim());
            if p.is_file() {
                return Ok(p);
            }
            return Err(format!(
                "configured daemon executable not found at {}",
                p.display()
            ));
        }

        // Single-file self-hosted daemon mode: spawn this same executable with
        // `--store <dir> mount ...`, which runs `fs_dedup::run_mount` directly in a detached
        // background process without initializing Tauri / WebView2.
        std::env::current_exe()
            .map_err(|e| format!("failed to locate current executable for daemon mount: {e}"))
    }
}

fn default_config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("dedupfs-gui").join("config.json")
}

pub fn norm_path_key(p: &Path) -> String {
    let canon = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = canon.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    stripped
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

pub fn is_winfsp_installed() -> bool {
    fs_dedup::winfsp_library().is_file()
}

pub fn available_drive_letters() -> Vec<String> {
    let mut free = Vec::new();
    for letter in (b'D'..=b'Z').rev() {
        let root = format!("{}:\\", letter as char);
        if !Path::new(&root).exists() {
            free.push(format!("{}:", letter as char));
        }
    }
    free
}

pub fn new_store_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("store-{nanos:x}")
}

#[test]
fn enhanced_mount_preferences() {
    let mut prefs = MountPrefs {
        mount_point: r"F:\测试 数据\目录".into(),
        net: false,
        mount_mode: Some(MountMode::Manager),
        ..Default::default()
    };
    let json = serde_json::to_value(&prefs).unwrap();
    assert_eq!(json["mountMode"], "manager");
    let opts = serde_json::from_value::<MountPrefs>(json).unwrap().options().unwrap();
    assert!(opts.mount_manager && !opts.net && opts.unc_prefix.is_none());
    prefs.unc_prefix = Some(r"\test\share".into());
    assert!(prefs.options().unwrap().unc_prefix.is_none());
    prefs.mount_mode = Some(MountMode::Disk);
    assert!(!prefs.options().unwrap().net && prefs.options().unwrap().unc_prefix.is_none());
    prefs.mount_mode = Some(MountMode::Net);
    assert_eq!(prefs.options().unwrap().unc_prefix, prefs.unc_prefix);
    prefs.mount_mode = None;
    assert!(prefs.options().unwrap().net);
    prefs.mount_mode = Some(MountMode::Manager);
    prefs.mount_point = "relative".into();
    assert!(prefs.options().is_err());
    prefs.mount_point = r"\\test\share".into();
    prefs.unc_prefix = None;
    prefs.mount_mode = None;
    assert!(prefs.options().unwrap().net);
    prefs.mount_mode = Some(MountMode::Disk);
    assert!(prefs.options().is_err());
}

#[test]
fn mount_prefs_legacy_and_resident_roundtrip() {
    use fs_dedup::resident::MetaMode;
    let mut old = serde_json::to_value(MountPrefs::default()).unwrap();
    old.as_object_mut().unwrap().remove("metaMode");
    old.as_object_mut().unwrap().remove("mountMode");
    old.as_object_mut().unwrap().remove("autoGc");
    old.as_object_mut().unwrap().remove("autoMount");
    let mut prefs: MountPrefs = serde_json::from_value(old).unwrap();
    assert_eq!(prefs.meta_mode, MetaMode::Sqlite);
    assert!(prefs.net && prefs.mount_mode.is_none());
    assert_eq!(prefs.options().unwrap().auto_gc, None);
    assert!(!prefs.auto_mount);
    prefs.auto_mount = true;
    prefs.auto_gc = Some(false);
    prefs.net = false;
    assert!(!prefs.options().unwrap().mount_manager);
    prefs.meta_mode = MetaMode::Resident;
    let json = serde_json::to_value(&prefs).unwrap();
    assert_eq!(json["metaMode"], "resident");
    assert_eq!(json["autoGc"], false);
    assert_eq!(json["autoMount"], true);
    assert_eq!(serde_json::from_value::<MountPrefs>(json).unwrap().meta_mode, MetaMode::Resident);
}
