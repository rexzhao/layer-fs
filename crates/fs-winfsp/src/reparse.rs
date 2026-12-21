//! WinFsp reparse callbacks. The resolver export belongs to the mounted DLL.
use crate::{
    abi::FileSystemInterface,
    callbacks::{entry_of, fsd_path},
    ops::Path,
    registry::mounts,
    WorkspaceOps,
};
use std::ffi::c_void;

type Ptr = *mut c_void;
type ByName = unsafe extern "system" fn(Ptr, Ptr, *const u16, u8, Ptr, *mut usize) -> i32;
#[derive(Clone, Copy)]
pub(crate) struct Resolver {
    pub resolve: ResolveFn,
    pub network: bool,
}
pub(crate) type ResolveFn =
    unsafe extern "system" fn(Ptr, ByName, Ptr, *const u16, u32, u8, Ptr, Ptr, *mut usize) -> i32;
const NOT_POINT: i32 = 0xc0000275u32 as i32;
const MISSING: i32 = 0xc0000034u32 as i32;
const INVALID: i32 = 0xc000000du32 as i32;

unsafe extern "system" fn resolve(
    fs: Ptr,
    name: *const u16,
    index: u32,
    last: u8,
    iosb: Ptr,
    out: Ptr,
    len: *mut usize,
) -> i32 {
    let Some(func) = mounts().get(fs as usize).and_then(|a| a.resolver) else {
        return INVALID;
    };
    // SAFETY: the dispatcher and its DLL live for the entire operation.
    unsafe {
        (func.resolve)(
            fs,
            by_name,
            std::ptr::null_mut(),
            name,
            index,
            last,
            iosb,
            out,
            len,
        )
    }
}

unsafe extern "system" fn by_name(
    fs: Ptr,
    _ctx: Ptr,
    name: *const u16,
    _dir: u8,
    out: Ptr,
    len: *mut usize,
) -> i32 {
    let Some(a) = mounts().get(fs as usize) else {
        return INVALID;
    };
    // SAFETY: WinFsp passes a terminated path and optional output buffer.
    let units = unsafe { std::slice::from_raw_parts(name, crate::boundary::utf16_len(name)) };
    let mut scratch = [0; 256];
    let path = fsd_path(units, &mut scratch);
    let Ok(node) = a.backend().lookup_info(&Path::new(&path)) else {
        return MISSING;
    };
    if node.attributes.0 & crate::file_info::REPARSE == 0 {
        return NOT_POINT;
    }
    unsafe {
        copy(
            a.backend(),
            node.file_id,
            out,
            len,
            a.resolver.is_some_and(|r| r.network),
        )
    }
}

unsafe fn copy(
    ops: &dyn WorkspaceOps,
    id: u64,
    out: Ptr,
    len: *mut usize,
    network_lookup: bool,
) -> i32 {
    let mut data = match ops.get_reparse(id) {
        Ok(Some(d)) => d,
        Ok(None) => return NOT_POINT,
        Err(e) => return crate::to_status_of(&e).code() as i32,
    };
    // MUP rejects a junction targeting its own mapped drive (Win32 4392).
    // Resolve its absolute substitute name as a symlink for this lookup only.
    // FSCTL_GET_REPARSE_POINT and directory enumeration still expose the junction.
    if network_lookup
        && data.len() >= 16
        && data[..4] == crate::file_info::JUNCTION_TAG.to_le_bytes()
    {
        data[..4].copy_from_slice(&crate::file_info::SYMLINK_TAG.to_le_bytes());
        let length = (data.len() - 8 + 4) as u16;
        data[4..6].copy_from_slice(&length.to_le_bytes());
        data.splice(16..16, [0u8; 4]);
    }
    if !out.is_null() {
        // SAFETY: the caller supplies *len writable bytes.
        unsafe {
            if len.is_null() || data.len() > *len {
                return 0xc0000023u32 as i32;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), out.cast(), data.len());
            *len = data.len();
        }
    }
    0
}

unsafe extern "system" fn get(
    fs: Ptr,
    ctx: Ptr,
    _name: *const u16,
    out: Ptr,
    len: *mut usize,
) -> i32 {
    let (Some(a), Some(entry)) = (mounts().get(fs as usize), entry_of(ctx)) else {
        return INVALID;
    };
    unsafe { copy(a.backend(), entry.file_id, out, len, false) }
}

unsafe extern "system" fn change<const DELETE: bool>(
    fs: Ptr,
    ctx: Ptr,
    _name: *const u16,
    data: Ptr,
    len: usize,
) -> i32 {
    let (Some(a), Some(entry)) = (mounts().get(fs as usize), entry_of(ctx)) else {
        return INVALID;
    };
    if data.is_null() || !(8..=16384).contains(&len) {
        return INVALID;
    }
    // SAFETY: WinFsp supplies the raw input buffer and its byte count.
    let raw = unsafe { std::slice::from_raw_parts(data.cast(), len) };
    match a.backend().change_reparse(entry.file_id, raw, DELETE) {
        Ok(()) => 0,
        Err(e) => crate::to_status_of(&e).code() as i32,
    }
}

pub(crate) fn register(table: &mut FileSystemInterface) {
    // SAFETY: slots 19..22 are Resolve/Get/Set/DeleteReparsePoint in winfsp.h.
    type Slot = unsafe extern "C" fn() -> i32;
    unsafe {
        table.slots[19] = Some(std::mem::transmute::<*const (), Slot>(resolve as *const ()));
        table.slots[20] = Some(std::mem::transmute::<*const (), Slot>(get as *const ()));
        table.slots[21] = Some(std::mem::transmute::<*const (), Slot>(
            change::<false> as *const (),
        ));
        table.slots[22] = Some(std::mem::transmute::<*const (), Slot>(
            change::<true> as *const (),
        ));
    }
}
