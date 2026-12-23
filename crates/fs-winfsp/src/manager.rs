//! Windows Mount Manager registration. Only the registration helper needs elevation.
use std::path::PathBuf;

/// Validate the display path in both the ordinary daemon and the elevated helper.
pub fn manager_point(text: &str) -> std::result::Result<PathBuf, String> {
    let path = text.trim_end_matches('\\');
    let bytes = path.as_bytes();
    if bytes.len() < 2
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes.len() > 2
            && (bytes[2] != b'\\'
                || path[3..].split('\\').any(|s| {
                    s.is_empty()
                        || s.ends_with([' ', '.'])
                        || s.contains([':', '"', '*', '?', '<', '>', '|'])
                        || s.chars().any(char::is_control)
                })))
    {
        return Err(
            "expected a local drive letter or absolute directory for --mount-manager".into(),
        );
    }
    Ok(PathBuf::from(format!(
        "{}{}",
        (bytes[0] as char).to_ascii_uppercase(),
        &path[1..]
    )))
}

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::run_helper_if_requested;
#[cfg(windows)]
pub(crate) use windows::{private_descriptor, RecycleBinSecurity, Registration};
