//! Short-lived read-only WinFsp comparison for explicitly marked scratch fixtures.
//! EOF on stdin (including loss of the benchmark parent) tears down the mount.
use super::{elapsed, Result};
use fs_dedup::{
    resident::{MetaMode, ReadOnlyBackend},
    DedupStore,
};
use fs_winfsp::{
    abi::VolumeInfo,
    loader::default_library,
    mounted::{drive_present, mount_serving_with_options, MountOptions},
};
use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    path::Path,
    sync::Arc,
    time::Instant,
};

pub fn run(root: &Path, point: &Path, mode: MetaMode) -> Result<()> {
    if fs::read(root.join(".p3-fixture"))? != b"disposable-v2" {
        return Err("expected explicitly marked disposable fixture".into());
    }
    let drive = point
        .to_str()
        .is_some_and(|s| s.len() == 2 && s.ends_with(':') && s.as_bytes()[0].is_ascii_alphabetic());
    if (drive && drive_present(point) != Some(false))
        || (!drive && (!point.is_absolute() || fs::symlink_metadata(point).is_ok()))
    {
        return Err("expected unused drive letter or absent absolute mount directory".into());
    }
    let mut lock = fs::OpenOptions::new();
    lock.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        lock.share_mode(0);
    }
    let _guard = lock.open(root.join("pack.lock"))?;
    for file in fs::read_dir(root.join("mounts"))? {
        if file?
            .path()
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("lock"))
        {
            return Err("fixture has a mount lock".into());
        }
    }
    let total_size = DedupStore::read_config(root)?.volume_size_bytes;
    let volume = VolumeInfo {
        total_size,
        free_size: total_size / 2,
        volume_label_length: 0,
        volume_label: [0; 32],
    };
    let opts = MountOptions {
        file_info_timeout_ms: if drive { 5000 } else { u32::MAX },
        unc_prefix: drive.then(|| format!(r"\dedupfs\p3_{}", std::process::id())),
        mount_manager: false,
        no_mount_point: false,
        post_cleanup_when_modified_only: !drive,
    };
    let t = Instant::now();
    let backend = Arc::new(ReadOnlyBackend::open(
        root,
        "main",
        mode,
        if drive { 256 << 20 } else { 0 },
    )?);
    let load = elapsed(t);
    let status = mount_serving_with_options(
        &default_library(),
        point,
        Box::new(backend.clone()),
        volume,
        None,
        &opts,
        |_| {
            println!(
                "{}",
                json!({"ready":true,"load_ms":load,"start_ms":elapsed(t)})
            );
            io::stdout().flush().map_err(|e| e.to_string())?;
            io::stdin()
                .read_line(&mut String::new())
                .map_err(|e| e.to_string())?;
            Ok(())
        },
    )
    .map_err(|e| format!("{e:?}"))?;
    if !status.looked_like_a_mount
        || !status.released_after_delete
        || [
            status.create,
            status.mount,
            status.start,
            status.unmount,
            status.dispatcher_result,
        ]
        .iter()
        .any(|&s| s != 0)
    {
        return Err(format!("mount failed: {status:?}").into());
    }
    println!(
        "{}",
        json!({"lookups":backend.lookups(),"cache":backend.name_cache_stats()})
    );
    Ok(())
}
