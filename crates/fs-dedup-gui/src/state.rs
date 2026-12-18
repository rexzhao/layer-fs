use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountPrefs {
    pub mount_point: String,
    pub net: bool,
    pub unc_prefix: Option<String>,
    pub cache_mb: u64,
    pub dedup_interval_secs: u64,
    pub dedup_idle_secs: u64,
    pub fast_read: bool,
    #[serde(default)]
    pub meta_mode: fs_dedup::resident::MetaMode,
}

impl Default for MountPrefs {
    fn default() -> Self {
        Self {
            mount_point: "Z:".to_owned(),
            net: true,
            unc_prefix: None,
            cache_mb: 256,
            dedup_interval_secs: 60,
            dedup_idle_secs: 30,
            fast_read: false,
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

pub struct AppState {
    pub config: Mutex<AppConfig>,
    config_path: PathBuf,
}

impl AppState {
    pub fn load() -> Self {
        let config_path = default_config_path();
        let config = fs::read_to_string(&config_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<AppConfig>(&raw).ok())
            .unwrap_or_default();
        Self {
            config: Mutex::new(config),
            config_path,
        }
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
    let candidates = [
        r"C:\Program Files (x86)\WinFsp\bin\winfsp-x64.dll",
        r"C:\Program Files\WinFsp\bin\winfsp-x64.dll",
    ];
    candidates.iter().any(|p| Path::new(p).is_file())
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
fn mount_prefs_legacy_and_resident_roundtrip() {
    use fs_dedup::resident::MetaMode;
    let mut old = serde_json::to_value(MountPrefs::default()).unwrap();
    old.as_object_mut().unwrap().remove("metaMode");
    let mut prefs: MountPrefs = serde_json::from_value(old).unwrap();
    assert_eq!(prefs.meta_mode, MetaMode::Sqlite);
    prefs.meta_mode = MetaMode::Resident;
    let json = serde_json::to_value(&prefs).unwrap();
    assert_eq!(json["metaMode"], "resident");
    assert_eq!(serde_json::from_value::<MountPrefs>(json).unwrap().meta_mode, MetaMode::Resident);
}
