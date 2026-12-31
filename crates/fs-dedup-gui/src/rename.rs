use std::path::Path;

#[cfg(windows)]
fn file_id(file: &std::fs::File) -> std::io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the open handle and output structure both outlive this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow))
}

#[cfg(windows)]
pub fn online(root: &Path, source: &str, dest: &str, inode: u64) -> Result<(), String> {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::*;

    fn opened_name(file: &File) -> io::Result<Vec<u16>> {
        // DOS names cannot be resolved on all WinFsp mounts. Compare NT names instead.
        let mut path = vec![0; 32768];
        // SAFETY: the buffer holds path.len() UTF-16 units and remains live during the call.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                path.as_mut_ptr(),
                path.len() as u32,
                VOLUME_NAME_NT | FILE_NAME_OPENED,
            )
        } as usize;
        if n == 0 || n >= path.len() {
            return Err(io::Error::last_os_error());
        }
        path.truncate(n);
        Ok(path)
    }

    let io_error = |e: io::Error| match e.raw_os_error() {
        Some(80 | 183) => "同名文件或目录已存在，不会覆盖".to_owned(),
        Some(32 | 33) => "文件或目录正在使用，请关闭占用它的程序后重试".to_owned(),
        _ => format!("改名失败：{e}"),
    };
    let volume = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(root)
        .map_err(io_error)?;
    let file = OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join(source))
        .map_err(io_error)?;
    let mut expected = opened_name(&volume).map_err(io_error)?;
    if !expected.ends_with(&[b'\\' as u16]) {
        expected.push(b'\\' as u16);
    }
    expected.extend(source.replace('/', "\\").encode_utf16());
    if inode == 0
        || file_id(&file).map_err(io_error)? != inode
        || opened_name(&file).map_err(io_error)? != expected
    {
        return Err("文件已变化或路径被重定向，请刷新目录".into());
    }

    let target: Vec<u16> = root
        .join(dest.replace('/', "\\"))
        .as_os_str()
        .encode_wide()
        .collect();
    if target.len() >= 32767 {
        return Err("目标路径过长".into());
    }
    let bytes = target.len() * 2;
    let size = size_of::<FILE_RENAME_INFO>() + bytes;
    // Aligned, zero-initialized variable-length FILE_RENAME_INFO. Leave ReplaceIfExists false.
    let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
    let rename = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: buffer owns the entire header and the UTF-16 tail through the synchronous call.
    let ok = unsafe {
        (*rename).FileNameLength = bytes as u32;
        std::ptr::copy_nonoverlapping(
            target.as_ptr(),
            std::ptr::addr_of_mut!((*rename).FileName).cast(),
            target.len(),
        );
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfo,
            rename.cast(),
            size as u32,
        )
    };
    if ok == 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn online(_: &Path, _: &str, _: &str, _: u64) -> Result<(), String> {
    Err("在线改名需要 Windows".into())
}

#[cfg(test)]
mod tests {
    use fs_dedup::store::rename_destination as destination;

    #[test]
    fn main_window_can_invoke_rename() {
        use tauri::ipc::Origin;

        let mut context: tauri::Context<tauri::Wry> = tauri::generate_context!();
        let acl = context.runtime_authority_mut();
        let allowed = |window| {
            acl.resolve_access("rename_store_path", window, window, &Origin::Local)
                .is_some()
        };
        assert!(allowed("main"));
        assert!(!allowed("other"));
    }

    #[cfg(windows)]
    #[test]
    fn native_rename_refuses_replacement_stale_ids_and_exclusive_handles() {
        use std::fs;
        use std::os::windows::fs::OpenOptionsExt;
        let root =
            std::env::temp_dir().join(format!("dedupfs-native-rename-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let src = root.join("src");
        let dst = root.join("dst");
        fs::write(&src, b"first").unwrap();
        fs::write(&dst, b"second").unwrap();
        let id = super::file_id(&fs::File::open(&src).unwrap()).unwrap();
        let rename =
            |name, inode| super::online(&root, "src", &destination("src", name).unwrap(), inode);
        assert!(rename("dst", id).is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"second");
        fs::remove_file(&dst).unwrap();
        assert!(rename("dst", id ^ 1).is_err());
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&src)
            .unwrap();
        assert!(rename("dst", id).is_err());
        drop(held);
        rename("dst", id).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"first");
        fs::remove_file(dst).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn rename_is_confined_to_one_valid_component() {
        assert_eq!(destination("a/旧", "新 1").unwrap(), "a/新 1");
        assert_eq!(destination("File.txt", "file.TXT").unwrap(), "file.TXT");
        for bad in [
            "",
            ".",
            "..",
            "../a",
            "a/../b",
            "/a",
            "a//b",
            "a\\b",
            "C:x",
            "bad.",
            "bad ",
            "f:s",
            "NUL",
            "Lpt4.txt",
            "com²",
            "x\0y",
            "a?",
            &"😀".repeat(128),
        ] {
            assert!(destination("a", bad).is_err(), "{bad}");
            assert!(destination(bad, "b").is_err(), "{bad}");
        }
        assert!(destination("a", "b/c").is_err());
    }
}
