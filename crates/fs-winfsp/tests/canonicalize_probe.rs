//! Verifies that:
//! 1. `OpenFileInfo` matches WinFsp 2.1's `FSP_FSCTL_OPEN_FILE_INFO` ABI layout (`fsctl.h:293-298`).
//! 2. `WinFsp.Net` mounts (`unc_prefix = Some("\dedupfs\...")`) resolve `std::fs::canonicalize`
//!    (`GetFinalPathNameByHandleW(VOLUME_NAME_DOS)`) cleanly without `ERROR_UNRECOGNIZED_VOLUME`
//!    (1005) AND preserve the exact original file name case via `OpenFileInfo::NormalizedName`
//!    (even when opened with mismatched case like `ALPHA.TXT`).

use std::path::Path;

use fs_winfsp::abi::{OpenFileInfo, VolumeInfo};
use fs_winfsp::loader::{default_library, resolve_library, LoadError};
use fs_winfsp::mounted::{mount_serving_with_options, MountOptions};
use fs_winfsp::{MockBackend, WorkspaceOps};

fn make_backend() -> fs_winfsp::ops::DynOps {
    let backend = MockBackend::new();
    let p = fs_winfsp::ops::Path::new(b"/AlphaMixed.txt");
    backend
        .create_or_open(&p, fs_semantics::disposition::Disposition::Create)
        .unwrap();
    Box::new(backend)
}

fn volume() -> VolumeInfo {
    VolumeInfo {
        total_size: 1 << 20,
        free_size: 1 << 19,
        volume_label_length: 8,
        volume_label: {
            let mut label = [0u16; 32];
            label[..4].copy_from_slice(&[b't' as u16, b'e' as u16, b's' as u16, b't' as u16]);
            label
        },
    }
}

#[test]
fn open_file_info_matches_sdk_layout() {
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(std::mem::size_of::<OpenFileInfo>(), 88);
        assert_eq!(std::mem::offset_of!(OpenFileInfo, file_info), 0);
        assert_eq!(std::mem::offset_of!(OpenFileInfo, normalized_name), 72);
        assert_eq!(std::mem::offset_of!(OpenFileInfo, normalized_name_size), 80);
    }
}

#[test]
fn winfsp_net_mount_supports_canonicalize_and_preserves_case() {
    let library = default_library();
    if let Err(LoadError::NotFound { .. }) = resolve_library(&library) {
        return;
    }

    // 1. WinFsp.Net + drive letter (W:) — open with wrong case, verify exact stored case!
    let mut drv_ok = false;
    let mut unc_ok = false;
    let rep = mount_serving_with_options(
        &library,
        Path::new("W:"),
        make_backend(),
        volume(),
        None,
        &MountOptions {
            file_info_timeout_ms: 1000,
            unc_prefix: Some(r"\dedupfs\test_net_drv".to_string()),
            no_mount_point: false,
            ..MountOptions::default()
        },
        |_m| {
            // Open using mismatched case ("alphamixed.txt") to verify WinFsp returns exact "AlphaMixed.txt"
            let c1 = std::fs::canonicalize(Path::new(r"W:\alphamixed.txt"))
                .map_err(|e| format!("canonicalize W: failed: {e}"))?;
            let c2 = std::fs::canonicalize(Path::new(r"\\dedupfs\test_net_drv\ALPHAMIXED.TXT"))
                .map_err(|e| format!("canonicalize UNC failed: {e}"))?;
            let s1 = c1.to_string_lossy();
            let s2 = c2.to_string_lossy();
            assert!(
                s1.ends_with(r"\dedupfs\test_net_drv\AlphaMixed.txt"),
                "expected preserved case AlphaMixed.txt, got {s1}"
            );
            assert!(
                s2.ends_with(r"\dedupfs\test_net_drv\AlphaMixed.txt"),
                "expected preserved case AlphaMixed.txt, got {s2}"
            );
            drv_ok = true;
            unc_ok = true;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(rep.create, 0);
    assert_eq!(rep.mount, 0);
    assert_eq!(rep.start, 0);
    assert_eq!(rep.unmount, 0);
    assert!(rep.released_after_delete);
    assert!(drv_ok && unc_ok);

    // 2. WinFsp.Net + pure UNC (no drive letter)
    let mut pure_unc_ok = false;
    let rep2 = mount_serving_with_options(
        &library,
        Path::new(r"\\dedupfs\test_net_unc"),
        make_backend(),
        volume(),
        None,
        &MountOptions {
            file_info_timeout_ms: 1000,
            unc_prefix: Some(r"\dedupfs\test_net_unc".to_string()),
            no_mount_point: true,
            ..MountOptions::default()
        },
        |_m| {
            let c = std::fs::canonicalize(Path::new(r"\\dedupfs\test_net_unc\alphamixed.txt"))
                .map_err(|e| format!("canonicalize pure UNC failed: {e}"))?;
            let s = c.to_string_lossy();
            assert!(
                s.ends_with(r"\dedupfs\test_net_unc\AlphaMixed.txt"),
                "expected preserved case AlphaMixed.txt, got {s}"
            );
            pure_unc_ok = true;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(rep2.create, 0);
    assert_eq!(rep2.mount, 0);
    assert_eq!(rep2.start, 0);
    assert!(pure_unc_ok);
}
