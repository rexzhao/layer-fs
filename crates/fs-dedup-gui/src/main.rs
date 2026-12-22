#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod startup;
mod state;
mod update;
mod vcs;

use fs_dedup::{run_mount, MountOptions, DEFAULT_CACHE_BYTES};
use state::AppState;
use std::path::PathBuf;

/// When `dedupfs-gui.exe` is spawned by itself via `spawn_daemon_mount_with_exe` as an independent
/// background mount daemon (`--store <dir> mount <ws> <mount_point> ...`), handle it directly in
/// pure Rust BEFORE initializing Tauri / WebView2 and exit.
fn try_run_daemon_mount() -> Option<i32> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.is_empty() {
        return None;
    }

    let mut store_dir: Option<PathBuf> = None;
    let mut args: Vec<String> = Vec::with_capacity(raw_args.len());
    let mut k = 0;
    while k < raw_args.len() {
        if raw_args[k] == "--store" {
            let Some(val) = raw_args.get(k + 1) else {
                eprintln!("dedupfs-gui daemon: --store requires a directory path");
                return Some(1);
            };
            store_dir = Some(PathBuf::from(val));
            k += 2;
        } else if let Some(val) = raw_args[k].strip_prefix("--store=") {
            store_dir = Some(PathBuf::from(val));
            k += 1;
        } else {
            args.push(raw_args[k].clone());
            k += 1;
        }
    }

    if args.first().map(String::as_str) != Some("mount") {
        return None;
    }

    let res = run_daemon_mount_args(store_dir, &args[1..]);
    match res {
        Ok(()) => Some(0),
        Err(err) => {
            eprintln!("dedupfs-gui daemon mount failed: {err}");
            Some(1)
        }
    }
}

fn run_daemon_mount_args(store_dir: Option<PathBuf>, args: &[String]) -> Result<(), String> {
    let store_dir = store_dir.ok_or_else(|| "missing --store <dir>".to_owned())?;
    let mut opts = MountOptions {
        meta_mode: Default::default(),
        cache_bytes: DEFAULT_CACHE_BYTES,
        dedup_interval_secs: 60,
        dedup_idle_secs: 30,
        info_timeout_ms: 5000,
        post_cleanup_when_modified_only: false,
        net: false,
        auto_gc: None,
        mount_manager: false,
        unc_prefix: None,
    };

    let mut pos: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--auto-gc" | "--no-auto-gc" => {
                opts.auto_gc = Some(args[i] == "--auto-gc");
                i += 1;
            }
            "--mount-manager" => {
                opts.mount_manager = true;
                i += 1;
            }
            "--net" => {
                opts.net = true;
                i += 1;
            }
            "--meta-mode" => {
                opts.meta_mode = args.get(i + 1).ok_or("--meta-mode requires sqlite or resident")?.parse()?;
                i += 2;
            }
            "--fast-read" => {
                opts.info_timeout_ms = u32::MAX;
                i += 1;
            }
            "--post-cleanup-modified-only" => {
                opts.post_cleanup_when_modified_only = true;
                i += 1;
            }
            "--unc" => {
                let raw = args.get(i + 1).ok_or("--unc requires value")?;
                opts.net = true;
                opts.unc_prefix = Some(raw.clone());
                i += 2;
            }
            "--cache" => {
                let raw = args.get(i + 1).ok_or("--cache requires bytes")?;
                opts.cache_bytes = raw
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --cache {raw:?}: {e}"))?;
                i += 2;
            }
            "--dedup-interval" => {
                let raw = args.get(i + 1).ok_or("--dedup-interval requires seconds")?;
                opts.dedup_interval_secs = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --dedup-interval {raw:?}: {e}"))?;
                i += 2;
            }
            "--dedup-idle" => {
                let raw = args.get(i + 1).ok_or("--dedup-idle requires seconds")?;
                opts.dedup_idle_secs = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --dedup-idle {raw:?}: {e}"))?;
                i += 2;
            }
            "--info-timeout" => {
                let raw = args.get(i + 1).ok_or("--info-timeout requires value")?;
                opts.info_timeout_ms = if raw.eq_ignore_ascii_case("infinite")
                    || raw.eq_ignore_ascii_case("inf")
                    || raw == "-1"
                {
                    u32::MAX
                } else {
                    raw.parse::<u32>()
                        .map_err(|e| format!("invalid --info-timeout {raw:?}: {e}"))?
                };
                i += 2;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown daemon mount option {other:?}"));
            }
            other => {
                pos.push(other.to_owned());
                i += 1;
            }
        }
    }

    if pos.len() != 2 {
        return Err(format!(
            "expected <workspace> <mount_point>, got {} positional arg(s)",
            pos.len()
        ));
    }

    run_mount(&store_dir, &pos[0], PathBuf::from(&pos[1]).as_path(), opts)
        .map_err(|e| e.to_string())
}

fn main() {
    #[cfg(windows)]
    fs_dedup::run_helper_if_requested();
    if let Some(code) = try_run_daemon_mount() {
        std::process::exit(code);
    }

    // Keep the login worker independent of WebView2 and the window lifetime.
    match std::env::args().nth(1).as_deref() {
        Some("--startup-background") => {
            startup::mount_selected(&AppState::load());
            return;
        }
        Some("--startup") => {
            if std::env::current_exe()
                .and_then(|exe| std::process::Command::new(exe).arg("--startup-background").spawn())
                .is_err()
            {
                startup::mount_selected(&AppState::load());
            }
        }
        _ => {}
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::load())
        .manage(commands::Imports::default())
        .invoke_handler(tauri::generate_handler![
            startup::login_startup,
            commands::get_bootstrap,
            commands::refresh_mounts,
            commands::preview_store_upgrade,
            commands::upgrade_store,
            commands::add_existing_store,
            commands::init_new_store,
            commands::remove_store_from_list,
            commands::select_store,
            commands::update_store_entry,
            commands::set_dedupfs_exe,
            commands::get_store_settings_meta,
            commands::get_store_overview,
            commands::mount_store,
            commands::unmount_point,
            commands::list_store_entries,
            commands::detect_directory_vcs,
            commands::get_subtree_summary,
            commands::check_store_path,
            commands::copy_store_path,
            commands::delete_store_path,
            commands::list_vcs_branches,
            commands::switch_vcs_branch,
            commands::run_dedup,
            commands::run_gc,
            commands::run_fsck,
            commands::run_import,
            commands::cancel_import,
            commands::update_store_config,
            commands::get_unity_presets,
            commands::test_filter_path,
            commands::list_store_logs,
            commands::read_log_tail,
            commands::open_in_explorer,
            commands::open_in_terminal,
            commands::check_winfsp,
            commands::install_winfsp,
            commands::latest_release_redirect,
            commands::open_url,
            commands::restart_explorer,
            update::download_update,
            update::apply_update,
            update::quit_for_update,
        ])
        .run(tauri::generate_context!())
        .expect("error while running dedupfs-gui");
}
