//! Diagnosing and loading the WinFsp DLL (P3-4), with failures that say **which** problem happened.
//!
//! "load failed" is the least useful error a mount can produce: it covers "the SDK is not installed", "the path is wrong",
//! "the DLL is the wrong architecture" and "the DLL is there but too old to export what we need", and each of those has a
//! different fix. This module splits them before any `LoadLibraryW` call is attempted, so a first-handshake failure points
//! at one of them.

use std::path::{Path, PathBuf};

/// Why the library could not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadError {
    /// The file is not there. Almost always "the SDK is not installed" or "the path points at another machine's layout".
    NotFound {
        /// The path that was tried.
        path: PathBuf,
    },
    /// The file exists but an expected export is missing: a **version** problem, not an installation one.
    MissingExport {
        /// The export name that was not found.
        name: String,
    },
    /// `LoadLibraryW` itself failed, with the OS error that says why (wrong architecture, dependencies missing, …).
    LoadFailed {
        /// The path that was tried.
        path: PathBuf,
        /// `GetLastError` from the loader.
        last_error: u32,
    },
}

impl LoadError {
    /// A one-line description for the caller's log, naming the *kind* of problem before the detail.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            LoadError::NotFound { path } => {
                format!(
                    "winfsp library not found at {} (is the SDK installed?)",
                    path.display()
                )
            }
            LoadError::MissingExport { name } => format!(
                "winfsp library is present but does not export `{name}` (wrong or too-old version)"
            ),
            LoadError::LoadFailed { path, last_error } => format!(
                "winfsp library at {} failed to load (GetLastError = {last_error})",
                path.display()
            ),
        }
    }
}

/// Legacy diagnostic fallback when Windows cannot locate an installation.
pub const PROGRAM_FILES_X86: &str = "C:/Program Files (x86)/WinFsp/bin/winfsp-x64.dll";

#[cfg(windows)]
fn install_dll(directory: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    let mut parts = directory.components();
    let Component::Prefix(prefix) = parts.next()? else {
        return None;
    };
    if !matches!(prefix.kind(), Prefix::Disk(_))
        || parts.next() != Some(Component::RootDir)
        || !parts.all(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    Some(directory.join(r"bin\winfsp-x64.dll"))
}

/// Resolve the machine installation without consulting the caller's environment.
/// Only the ordinary process may additionally use WINFSP_DLL.
#[cfg(windows)]
pub fn installed_library() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows_sys::Win32::System::Registry::*;
    use windows_sys::Win32::UI::Shell::{
        SHGetFolderPathW, CSIDL_PROGRAM_FILES, CSIDL_PROGRAM_FILESX86,
    };

    let mut buf = [0u16; 32768];
    let mut size = size_of_val(&buf) as u32;
    // SAFETY: use the 32-bit view used by the WinFsp installer. Do not expand
    // environment variables or accept a per-user registry override.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            windows_sys::w!(r"SOFTWARE\WinFsp"),
            windows_sys::w!("InstallDir"),
            RRF_SUBKEY_WOW6432KEY | RRF_RT_REG_SZ | RRF_NOEXPAND,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let local_dll = |buf: &[u16], program_files: bool| {
        let end = buf.iter().position(|&v| v == 0)?;
        let mut dir = PathBuf::from(OsString::from_wide(&buf[..end]));
        if program_files {
            dir.push("WinFsp");
        }
        let path = install_dll(&dir)?;
        let root = [buf[0], b':' as u16, b'\\' as u16, 0];
        // SAFETY: a NUL-terminated drive root. Reject mapped network drives.
        const DRIVE_FIXED: u32 = 3;
        (unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_FIXED && path.is_file()).then_some(path)
    };
    if status == 0 {
        if let Some(dll) = local_dll(&buf, false) {
            return Some(dll);
        }
    }
    for folder in [CSIDL_PROGRAM_FILESX86, CSIDL_PROGRAM_FILES] {
        // SAFETY: buf exceeds MAX_PATH and is read only on success.
        if unsafe { SHGetFolderPathW(null_mut(), folder as i32, null_mut(), 0, buf.as_mut_ptr()) }
            == 0
        {
            if let Some(dll) = local_dll(&buf, true) {
                return Some(dll);
            }
        }
    }
    None
}

#[cfg(all(test, windows))]
#[test]
fn only_absolute_drive_installations_are_candidates() {
    assert_eq!(
        install_dll(Path::new(r"E:\Apps\WinFsp\")),
        Some(PathBuf::from(r"E:\Apps\WinFsp\bin\winfsp-x64.dll"))
    );
    for invalid in [
        r"relative",
        r"E:apps",
        r"E:\a\..\b",
        r"\\host\share",
        r"\\?\C:\WinFsp",
    ] {
        assert!(install_dll(Path::new(invalid)).is_none());
    }
}

/// Environment override, so a test can point at another build without editing code.
pub const ENV_OVERRIDE: &str = "WINFSP_DLL";

/// The ordinary process tries the environment override, then the machine installation.
///
/// **Do not** use `F:/work/winfsp-sdk/.../DYNAMIC/SxS/.../winfsp-x64.dll`: that is the dynamic-loader variant, and calling
/// its exports through `GetProcAddress` crashes with `0xC0000005`. Three same-named DLLs on one machine, only one callable
/// that way — which is why the handshake exists.
#[must_use]
pub fn default_library() -> PathBuf {
    match std::env::var_os(ENV_OVERRIDE) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        #[cfg(windows)]
        _ => installed_library().unwrap_or_else(|| PathBuf::from(PROGRAM_FILES_X86)),
        #[cfg(not(windows))]
        _ => PathBuf::from(PROGRAM_FILES_X86),
    }
}

/// Checks that `path` exists before a loader call.
///
/// Separated from the `LoadLibraryW` call so the "not installed" case can be tested without Windows in the picture, and so
/// the error carries the **path that was tried** rather than a bare failure.
///
/// # Errors
///
/// [`LoadError::NotFound`] with the path.
pub fn resolve_library(path: &Path) -> Result<(), LoadError> {
    if path.is_file() {
        return Ok(());
    }
    Err(LoadError::NotFound {
        path: path.to_path_buf(),
    })
}
