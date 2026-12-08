//! RM's firmware loader: `nv_get_firmware` / `nv_put_firmware` read the GSP
//! images from `/lib/firmware/nvidia/<version>/` on the root filesystem.
use alloc::{
    boxed::Box,
    format,
    vec,
    vec::Vec,
};
use core::ffi::c_void;
use crate::fs::{self, IoBuf};
use super::layout::*;


struct LoadedFw {
    /// Owned here so the pointer `nv_get_firmware` hands RM stays valid
    /// until `nv_put_firmware`.
    data: Vec<u8>,
}

fn read_vfs_file(path: &str) -> Option<Vec<u8>> {
    let (inode, _) = fs::resolve(None, path.as_bytes(), true).ok()?;
    let sz = inode.stat().size as usize;
    if sz == 0 || sz > 256 * 1024 * 1024 { return None }
    let mut out = vec![0u8; sz];
    let mut off = 0usize;
    while off < sz {
        let mut buf = IoBuf::K(&mut out[off..]);
        let n = inode.read_at(off as u64, &mut buf, None).ok()?;
        if n == 0 { break }
        off += n;
    }
    out.truncate(off);
    Some(out)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_get_firmware(
    _nv: *mut c_void,
    fw_type: u32,
    fw_chip_family: u32,
    fw_buf: *mut *const c_void,
    fw_size: *mut u32,
) -> *const c_void {
    // nv_firmware_type_t: 0 = GSP, 1 = GSP_LOG, 2 = UCODES
    // For GA10X..GR10X (4..=12, incl. GB20X=9), 620.73.04 uses `*_ga10x.bin`
    let suffix = match fw_chip_family {
        1..=3 => "tu10x",
        _ => "ga10x",
    };
    let stem = match fw_type {
        0 => "gsp",
        1 => "gsp_log",
        2 => "ucodes",
        _ => return core::ptr::null(),
    };
    let rel = format!("nvidia/{NV_VERSION}/{stem}_{suffix}.bin");
    let candidates = [
        format!("/lib/firmware/{rel}"),
        format!("/usr/lib/firmware/{rel}"),
    ];
    for p in &candidates {
        if let Some(data) = read_vfs_file(p) {
            let len = data.len() as u32;
            let ptr = data.as_ptr() as *const c_void;
            crate::println!("nvidia: loaded firmware {} ({} KiB)", p, len / 1024);
            let h = Box::into_raw(Box::new(LoadedFw { data }));
            unsafe {
                if !fw_buf.is_null() { *fw_buf = ptr; }
                if !fw_size.is_null() { *fw_size = len; }
            }
            return h as *const c_void;
        }
    }
    if fw_type != 1 {
        crate::println!("nvidia: firmware not found: /lib/firmware/{rel}");
    }
    core::ptr::null()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_put_firmware(fw_handle: *const c_void) {
    if !fw_handle.is_null() {
        drop(unsafe { Box::from_raw(fw_handle as *mut LoadedFw) });
    }
}
