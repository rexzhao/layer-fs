//! The ordinary daemon owns the store, dispatcher and control pipe. The elevated
//! process only registers a WinFsp volume and waits for detach or daemon exit.
use super::manager_point;
use std::ffi::{c_void, OsStr, OsString};
use std::io::{self, Error};
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::*,
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, TOKEN_QUERY,
        TOKEN_USER,
    },
    Storage::FileSystem::QueryDosDeviceW,
    System::{
        LibraryLoader::{
            GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        },
        Threading::*,
        IO::DeviceIoControl,
    },
    UI::Shell::*,
};

const HELPER: &str = "--dedupfs-register-volume";

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

fn success(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(Error::last_os_error())
    } else {
        Ok(())
    }
}

fn require(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32))
    }
}

// Only for newly returned, independently owned process/event/token handles.
unsafe fn own(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn sid(process: HANDLE) -> io::Result<String> {
    // SAFETY: the token lives through conversion. The aligned buffer fits
    // TOKEN_USER and SECURITY_MAX_SID_SIZE (68 bytes) on both architectures.
    unsafe {
        let mut token = null_mut();
        success(OpenProcessToken(process, TOKEN_QUERY, &mut token))?;
        let token = own(token)?;
        let mut bytes = [0usize; 32];
        let mut len = 0;
        success(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            bytes.as_mut_ptr().cast(),
            size_of_val(&bytes) as u32,
            &mut len,
        ))?;
        let user = &*bytes.as_ptr().cast::<TOKEN_USER>();
        let mut text = null_mut();
        success(ConvertSidToStringSidW(user.User.Sid, &mut text))?;
        let n = crate::boundary::utf16_len(text);
        let value = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
        LocalFree(text.cast());
        Ok(value)
    }
}

pub(crate) fn private_descriptor() -> io::Result<Vec<u8>> {
    let user = sid(unsafe { GetCurrentProcess() })?;
    let sddl = format!("O:{user}G:SYD:P(A;;FA;;;SY)(A;;FA;;;{user})");
    let bytes = crate::callbacks::descriptor_from_sddl(&sddl);
    require(!bytes.is_empty())?;
    Ok(bytes)
}

/// Shell validates this directory on the first recycle-bin query in each process.
/// Only for QuerySecurity, never for access checks, volume registration or IPC.
pub(crate) struct RecycleBinSecurity {
    pub user: String,
    pub descriptor: Vec<u8>,
}

impl RecycleBinSecurity {
    pub fn current() -> io::Result<Self> {
        let user = sid(unsafe { GetCurrentProcess() })?;
        let descriptor = crate::callbacks::descriptor_from_sddl(&format!(
            "O:{user}G:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{user})"
        ));
        require(!descriptor.is_empty())?;
        Ok(Self { user, descriptor })
    }
}

// Stable prefix of FSP_FILE_SYSTEM in winfsp.h. The handle follows
// FSP_FSCTL_VOLUME_NAME_SIZEMAX (256 WCHARs).
#[repr(C)]
struct FileSystemPrefix {
    version: u16,
    user_context: *mut c_void,
    volume_name: [u16; 256],
    volume_handle: HANDLE,
}

// FSP_MOUNT_DESC, fsctl.h. No pointers are shared between processes.
#[repr(C)]
struct MountDesc {
    volume_handle: HANDLE,
    volume_name: *mut u16,
    security: *mut c_void,
    reserved: u64,
    mount_point: *mut u16,
    mount_handle: HANDLE,
}

type MountFn = unsafe extern "system" fn(*mut MountDesc) -> i32;

fn validate_target(point: &Path) -> io::Result<()> {
    let text = point.to_str().ok_or_else(|| Error::from_raw_os_error(87))?;
    require(manager_point(text).as_deref() == Ok(point))?;
    if text.len() == 2 {
        let mut buf = [0; 512];
        let found =
            unsafe { QueryDosDeviceW(wide(text).as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if found != 0 || Error::last_os_error().raw_os_error() != Some(2) {
            return Err(Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32));
        }
    } else {
        let parent = point.parent().ok_or_else(|| Error::from_raw_os_error(87))?;
        // Require permission to add a subdirectory before prompting. Refuse
        // already existing targets, including dangling directory links.
        std::fs::OpenOptions::new()
            .access_mode(0x4) // FILE_ADD_SUBDIRECTORY
            .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
            .open(parent)?;
        // No UNC, redirected or reparse-point parent on the elevated path.
        let resolved = parent.canonicalize()?;
        require(
            resolved
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .trim_end_matches('\\')
                .eq_ignore_ascii_case(parent.to_string_lossy().trim_end_matches('\\')),
        )?;
        match point.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
            Ok(_) => return Err(Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32)),
        }
    }
    Ok(())
}

pub(crate) struct Registration {
    child: OwnedHandle,
    stop: OwnedHandle,
}

fn exit_code(child: &OwnedHandle) -> u32 {
    let mut code = ERROR_GEN_FAILURE;
    unsafe {
        GetExitCodeProcess(child.as_raw_handle(), &mut code);
    }
    code
}

impl Registration {
    /// SAFETY: fs must be a live WinFsp FSP_FILE_SYSTEM returned by Create.
    pub(crate) unsafe fn start(fs: *mut c_void, point: &Path) -> io::Result<Self> {
        validate_target(point)?;
        let volume = unsafe { (*fs.cast::<FileSystemPrefix>()).volume_handle };
        let ready = unsafe { own(CreateEventW(null(), 1, 0, null()))? };
        let stop = unsafe { own(CreateEventW(null(), 1, 0, null()))? };
        let args = wide(format!(
            "{HELPER} {} {} {} {} \"{}\"",
            std::process::id(),
            volume as usize,
            ready.as_raw_handle() as usize,
            stop.as_raw_handle() as usize,
            point.display()
        ));
        let exe = wide(std::env::current_exe()?);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: windows_sys::w!("runas"),
            lpFile: exe.as_ptr(),
            lpParameters: args.as_ptr(),
            ..Default::default()
        };
        // SAFETY: all strings live through synchronous ShellExecuteExW.
        unsafe {
            success(ShellExecuteExW(&mut info))?;
        }
        let child = unsafe { own(info.hProcess)? };
        let handles = [child.as_raw_handle(), ready.as_raw_handle()];
        match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 60_000) } {
            WAIT_OBJECT_0 => Err(Error::from_raw_os_error(exit_code(&child) as i32)),
            1 => Ok(Self { child, stop }),
            _ => {
                unsafe {
                    SetEvent(stop.as_raw_handle());
                }
                Err(Error::from_raw_os_error(ERROR_TIMEOUT as i32))
            }
        }
    }

    pub(crate) fn detach(&self) -> i32 {
        unsafe {
            SetEvent(self.stop.as_raw_handle());
            if WaitForSingleObject(self.child.as_raw_handle(), 30_000) != WAIT_OBJECT_0 {
                return ERROR_TIMEOUT as i32;
            }
        }
        exit_code(&self.child) as i32
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        unsafe {
            SetEvent(self.stop.as_raw_handle());
        }
    }
}

fn duplicate(parent: HANDLE, raw: &str) -> io::Result<OwnedHandle> {
    let id = raw
        .parse::<usize>()
        .map_err(|_| Error::from_raw_os_error(87))?;
    require(id > 0 && id <= isize::MAX as usize)?;
    let mut handle = null_mut();
    unsafe {
        success(DuplicateHandle(
            parent,
            id as HANDLE,
            GetCurrentProcess(),
            &mut handle,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        ))?;
        own(handle)
    }
}

fn register(args: &[String]) -> io::Result<()> {
    let [pid, volume_id, ready_id, stop_id, path] = args else {
        return Err(Error::from_raw_os_error(87));
    };
    let pid = pid.parse().map_err(|_| Error::from_raw_os_error(87))?;
    let point = Path::new(path);
    // Only accept this executable running as the same account. Keep its
    // process handle open until removal, even if the daemon dies abruptly.
    let parent = unsafe {
        own(OpenProcess(
            PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION | 0x0010_0000,
            0,
            pid,
        ))?
    };
    let process = parent.as_raw_handle();
    let mut image = [0; 32768];
    let mut len = image.len() as u32;
    unsafe {
        success(QueryFullProcessImageNameW(
            process,
            0,
            image.as_mut_ptr(),
            &mut len,
        ))?;
        require(sid(process)? == sid(GetCurrentProcess())?)?;
    }
    require(OsString::from_wide(&image[..len as usize]) == std::env::current_exe()?.as_os_str())?;
    let volume = duplicate(process, volume_id)?;
    let ready = duplicate(process, ready_id)?;
    let stop = duplicate(process, stop_id)?;
    let mut name = [0_u16; 256];
    let mut count = 0;
    // Query the actual WinFsp device name from the duplicated handle, never
    // take a target device name or a DLL path from the command line.
    const VOLUME_NAME: u32 = (9 << 16) | ((0x800 + b'N' as u32) << 2);
    unsafe {
        success(DeviceIoControl(
            volume.as_raw_handle(),
            VOLUME_NAME,
            null(),
            0,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &mut count,
            null_mut(),
        ))?;
    }
    let end = name.iter().position(|&v| v == 0).unwrap_or(name.len());
    let device = String::from_utf16_lossy(&name[..end]);
    require(end < name.len() && device.starts_with(r"\Device\Volume{") && device.ends_with('}'))?;
    validate_target(point)?;
    let mut mp = wide(format!(r"\\.\{path}"));
    let mut security = private_descriptor()?;
    let mut desc = MountDesc {
        volume_handle: volume.as_raw_handle(),
        volume_name: name.as_mut_ptr(),
        security: security.as_mut_ptr().cast(),
        reserved: 0,
        mount_point: mp.as_mut_ptr(),
        mount_handle: null_mut(),
    };
    let library = crate::loader::installed_library()
        .ok_or_else(|| Error::from_raw_os_error(ERROR_MOD_NOT_FOUND as i32))?;
    // SAFETY: use only the installed WinFsp DLL and the SDK signatures.
    // The single-use helper exits immediately after FspMountRemove.
    unsafe {
        let dll = LoadLibraryExW(
            wide(library).as_ptr(),
            null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if dll.is_null() {
            return Err(Error::last_os_error());
        }
        let get = |symbol: &std::ffi::CStr| -> io::Result<MountFn> {
            let ptr =
                GetProcAddress(dll, symbol.as_ptr().cast()).ok_or_else(Error::last_os_error)?;
            Ok(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                MountFn,
            >(ptr))
        };
        let attach = get(c"FspMountSet")?;
        let remove = get(c"FspMountRemove")?;
        let status = attach(&mut desc);
        if status != 0 {
            return Err(Error::from_raw_os_error(status));
        }
        if SetEvent(ready.as_raw_handle()) != 0 {
            WaitForMultipleObjects(2, [process, stop.as_raw_handle()].as_ptr(), 0, INFINITE);
        }
        if path.len() == 2 {
            // A drive can be reassigned externally. Never detach someone else's drive.
            let mut target = [0; 512];
            let n = QueryDosDeviceW(
                wide(path).as_ptr(),
                target.as_mut_ptr(),
                target.len() as u32,
            );
            let current = String::from_utf16_lossy(
                &target[..target.iter().position(|&x| x == 0).unwrap_or(target.len())],
            );
            require(n != 0 && current.eq_ignore_ascii_case(&device))?;
        }
        let status = remove(&mut desc);
        if status != 0 {
            return Err(Error::from_raw_os_error(status));
        }
    }
    Ok(())
}

/// Called before CLI or GUI initialization. This branch never opens a store.
pub fn run_helper_if_requested() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some(HELPER) {
        let code = register(&args.collect::<Vec<_>>())
            .err()
            .map_or(0, |e| e.raw_os_error().unwrap_or(1));
        std::process::exit(code);
    }
}
