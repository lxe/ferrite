//! `"nvidia-drm"` KMS + Atomic + GEM + `dma-buf` + `syncobj` driver over
//! NVIDIA's `nv-modeset-kernel.o` (`NvKmsKapiFunctionsTable`), exposing
//! `/dev/dri/card0` (minor 0) and `/dev/dri/renderD128` (minor 128) for full
//! RTX 5090 hardware-accelerated Wayland (`wlroots`/Sway), GBM (`nvidia-drm_gbm`),
//! EGL (`libEGL_nvidia`), Vulkan (`nvidia_icd.json`), and Chromium/Helium!
#![allow(non_upper_case_globals)]
use alloc::{
    collections::{BTreeMap, VecDeque},
    format,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    any::Any,
    ffi::c_void,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use crate::{
    drm::{self, DmaBufOps, SharedDmaBuf},
    drm_sync::{next_drm_file_id, DrmFence, SyncFile, SyncObjTable},
    errno::*,
    fs::{self, dev::mkdev, File, Inode, IoBuf, Stat, POLLIN, POLLRDNORM, S_IFCHR},
    mm::{frame, paging::PWT, uaccess},
    sync::{Once, SpinLock},
    task::wait::{wait_until, WaitQueue},
};
use super::{
    dev,
    layout::*,
    modeset::{self, KapiTable},
};

const DRM_MAJOR: u64 = 226;

// DRM object types
const OBJ_CRTC: u32 = 0xcccc_cccc;
const OBJ_CONNECTOR: u32 = 0xc0c0_c0c0;
const OBJ_ENCODER: u32 = 0xe0e0_e0e0;
const OBJ_PLANE: u32 = 0xeeee_eeee;

// DRM fourcc formats
const XR24: u32 = 0x3432_5258; // XRGB8888
const AR24: u32 = 0x3432_5241; // ARGB8888
const XB24: u32 = 0x3432_4258; // XBGR8888
const AB24: u32 = 0x3432_4241; // ABGR8888
const XB30: u32 = 0x3033_4258; // XBGR2101010
const AB30: u32 = 0x3033_4241; // ABGR2101010

// DRM property IDs
const P_TYPE: u32 = 1;
const P_DPMS: u32 = 2;
const P_EDID: u32 = 3;
const P_LINK: u32 = 4;
const P_NONDESKTOP: u32 = 5;
const P_CRTC_ID: u32 = 6;
const P_ACTIVE: u32 = 7;
const P_MODE_ID: u32 = 8;
const P_FB_ID: u32 = 9;
const P_SRC_X: u32 = 10;
const P_SRC_Y: u32 = 11;
const P_SRC_W: u32 = 12;
const P_SRC_H: u32 = 13;
const P_CRTC_X: u32 = 14;
const P_CRTC_Y: u32 = 15;
const P_CRTC_W: u32 = 16;
const P_CRTC_H: u32 = 17;
const P_IN_FORMATS: u32 = 18;
const P_IN_FENCE_FD: u32 = 19;
const P_OUT_FENCE_PTR: u32 = 20;

const PF_RANGE: u32 = 1 << 1;
const PF_IMMUTABLE: u32 = 1 << 2;
const PF_ENUM: u32 = 1 << 3;
const PF_BLOB: u32 = 1 << 4;
const PF_SIGNED_RANGE: u32 = 1 << 5;
const PF_ATOMIC: u32 = 0x8000_0000;
const PF_OBJECT: u32 = 1 << 6;

struct PropDef {
    id: u32,
    name: &'static str,
    flags: u32,
    range: (u64, u64),
    enums: &'static [&'static str],
    obj_type: u32,
}

const PROPS: &[PropDef] = &[
    PropDef { id: P_TYPE, name: "type", flags: PF_ENUM | PF_IMMUTABLE, range: (0, 2), enums: &["Overlay", "Primary", "Cursor"], obj_type: 0 },
    PropDef { id: P_DPMS, name: "DPMS", flags: PF_ENUM, range: (0, 3), enums: &["On", "Standby", "Suspend", "Off"], obj_type: 0 },
    PropDef { id: P_EDID, name: "EDID", flags: PF_BLOB | PF_IMMUTABLE, range: (0, 0), enums: &[], obj_type: 0 },
    PropDef { id: P_LINK, name: "link-status", flags: PF_ENUM, range: (0, 1), enums: &["Good", "Bad"], obj_type: 0 },
    PropDef { id: P_NONDESKTOP, name: "non-desktop", flags: PF_RANGE | PF_IMMUTABLE, range: (0, 1), enums: &[], obj_type: 0 },
    PropDef { id: P_CRTC_ID, name: "CRTC_ID", flags: PF_OBJECT | PF_ATOMIC, range: (0, 0), enums: &[], obj_type: OBJ_CRTC },
    PropDef { id: P_ACTIVE, name: "ACTIVE", flags: PF_RANGE | PF_ATOMIC, range: (0, 1), enums: &[], obj_type: 0 },
    PropDef { id: P_MODE_ID, name: "MODE_ID", flags: PF_BLOB | PF_ATOMIC, range: (0, 0), enums: &[], obj_type: 0 },
    PropDef { id: P_FB_ID, name: "FB_ID", flags: PF_OBJECT | PF_ATOMIC, range: (0, 0), enums: &[], obj_type: 0xfbfb_fbfb },
    PropDef { id: P_SRC_X, name: "SRC_X", flags: PF_RANGE | PF_ATOMIC, range: (0, u32::MAX as u64), enums: &[], obj_type: 0 },
    PropDef { id: P_SRC_Y, name: "SRC_Y", flags: PF_RANGE | PF_ATOMIC, range: (0, u32::MAX as u64), enums: &[], obj_type: 0 },
    PropDef { id: P_SRC_W, name: "SRC_W", flags: PF_RANGE | PF_ATOMIC, range: (0, u32::MAX as u64), enums: &[], obj_type: 0 },
    PropDef { id: P_SRC_H, name: "SRC_H", flags: PF_RANGE | PF_ATOMIC, range: (0, u32::MAX as u64), enums: &[], obj_type: 0 },
    PropDef { id: P_CRTC_X, name: "CRTC_X", flags: PF_SIGNED_RANGE | PF_ATOMIC, range: (i32::MIN as i64 as u64, i32::MAX as u64), enums: &[], obj_type: 0 },
    PropDef { id: P_CRTC_Y, name: "CRTC_Y", flags: PF_SIGNED_RANGE | PF_ATOMIC, range: (i32::MIN as i64 as u64, i32::MAX as u64), enums: &[], obj_type: 0 },
    PropDef { id: P_CRTC_W, name: "CRTC_W", flags: PF_RANGE | PF_ATOMIC, range: (0, i32::MAX as u64), enums: &[], obj_type: 0 },
    PropDef { id: P_CRTC_H, name: "CRTC_H", flags: PF_RANGE | PF_ATOMIC, range: (0, i32::MAX as u64), enums: &[], obj_type: 0 },
    PropDef { id: P_IN_FORMATS, name: "IN_FORMATS", flags: PF_BLOB | PF_IMMUTABLE, range: (0, 0), enums: &[], obj_type: 0 },
    PropDef { id: P_IN_FENCE_FD, name: "IN_FENCE_FD", flags: PF_SIGNED_RANGE | PF_ATOMIC, range: ((-1i64) as u64, i32::MAX as u64), enums: &[], obj_type: 0 },
    PropDef { id: P_OUT_FENCE_PTR, name: "OUT_FENCE_PTR", flags: PF_RANGE | PF_ATOMIC, range: (0, u64::MAX), enums: &[], obj_type: 0 },
];

fn fourcc_to_nvkms(fmt: u32) -> Option<u32> {
    Some(match fmt {
        AR24 => 4, // A8R8G8B8
        XR24 => 5, // X8R8G8B8
        AB30 => 6, // A2B10G10R10
        XB30 => 7, // X2B10G10R10
        AB24 => 8, // A8B8G8R8
        XB24 => 9, // X8B8G8R8
        _ => return None,
    })
}

/// `DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(c, s, g, k, h)` (`drm_fourcc.h`).
fn nv_block_linear_mod(c: u64, s: u64, g: u64, k: u64, h: u64) -> u64 {
    (0x03u64 << 56)
        | 0x10
        | (h & 0xf)
        | ((k & 0xff) << 12)
        | ((g & 0x3) << 20)
        | ((s & 0x1) << 22)
        | ((c & 0x7) << 23)
}

#[inline] fn g32(b: &[u8], o: usize) -> u32 { u32::from_ne_bytes(b[o..o + 4].try_into().unwrap()) }
#[inline] fn g64(b: &[u8], o: usize) -> u64 { u64::from_ne_bytes(b[o..o + 8].try_into().unwrap()) }
#[inline] fn p16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_ne_bytes()) }
#[inline] fn p32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_ne_bytes()) }
#[inline] fn p64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_ne_bytes()) }

fn put_ids(b: &mut [u8], ptr_off: usize, count_off: usize, ids: &[u32]) -> KResult<()> {
    if g32(b, count_off) as usize >= ids.len() && !ids.is_empty() {
        let bytes: Vec<u8> = ids.iter().flat_map(|v| v.to_ne_bytes()).collect();
        uaccess::copy_to_user(g64(b, ptr_off), &bytes)?;
    }
    p32(b, count_off, ids.len() as u32);
    Ok(())
}

// ============================================================================
// KAPI typed call helpers
// ============================================================================

type FnAllocDev = extern "C" fn(*const u8) -> *mut c_void;
type FnFreeDev = extern "C" fn(*mut c_void);
type FnGrabOwn = extern "C" fn(*mut c_void) -> u8;
type FnRelOwn = extern "C" fn(*mut c_void);
type FnGrantPerms = extern "C" fn(i32, *mut c_void, u32, u32) -> u8;
type FnRevokePerms = extern "C" fn(*mut c_void, u32, u32) -> u8;
type FnGrantSub = extern "C" fn(i32, *mut c_void) -> u8;
type FnRevokeSub = extern "C" fn(*mut c_void) -> u8;
type FnDeclareEv = extern "C" fn(*const c_void, u32) -> u8;
type FnGetRes = extern "C" fn(*mut c_void, *mut u8) -> u8;
type FnGetDpys = extern "C" fn(*mut c_void, *mut u32, *mut u32) -> u8;
type FnGetConn = extern "C" fn(*mut c_void, u32, *mut u8) -> u8;
type FnGetStaticDpy = extern "C" fn(*mut c_void, u32, *mut u8) -> u8;
type FnGetDynDpy = extern "C" fn(*mut c_void, *mut u8) -> u8;
type FnGetDpyMode = extern "C" fn(*mut c_void, u32, u32, *mut u8, *mut u8, *mut u8) -> i32;
type FnAllocMem = extern "C" fn(*mut c_void, *mut u8) -> *mut c_void;
type FnImportMem = extern "C" fn(*mut c_void, u64, u64, u64) -> *mut c_void;
type FnExportMem = extern "C" fn(*const c_void, *const c_void, u64, u64) -> u8;
type FnFreeMem = extern "C" fn(*mut c_void, *mut c_void);
type FnMapMem = extern "C" fn(*const c_void, *const c_void, u32, *mut *mut c_void) -> u8;
type FnUnmapMem = extern "C" fn(*const c_void, *const c_void, u32, *const c_void);
type FnIsBoolMem = extern "C" fn(*const c_void) -> u8;
type FnGc6 = extern "C" fn(*const c_void) -> u8;
type FnCreateSurf = extern "C" fn(*mut c_void, *mut u8) -> *mut c_void;
type FnDestroySurf = extern "C" fn(*mut c_void, *mut c_void);
type FnApplyCfg = extern "C" fn(*mut c_void, *const u8, *mut u8, u8) -> u8;
type FnGetMemPages = extern "C" fn(*const c_void, *const c_void, *mut *mut u64, *mut u32) -> u8;
type FnFreeMemPages = extern "C" fn(*mut u64);
type FnImportSemSurf = extern "C" fn(*mut c_void, u64, u64, *mut *mut c_void, *mut *mut c_void) -> *mut c_void;
type FnFreeSemSurf = extern "C" fn(*mut c_void, *mut c_void);
type SemCbProc = extern "C" fn(*mut c_void);
type FnRegSemCb = extern "C" fn(*mut c_void, *mut c_void, Option<SemCbProc>, *mut c_void, u64, u64, u64, *mut *mut c_void) -> u32;
type FnUnregSemCb = extern "C" fn(*mut c_void, *mut c_void, u64, u64, *mut c_void) -> u8;
type FnTryInitDispSem = extern "C" fn(*mut c_void, u32) -> u8;
type FnSigDispSem = extern "C" fn(*mut c_void, u32);
type FnCancelDispSem = extern "C" fn(*mut c_void, u32);
type FnFbDisabled = extern "C" fn(*mut c_void);

// ============================================================================
// GEM Objects (NVKMS vidmem/sysmem, UserMemory, SemSurf Fence Context)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum GemKind {
    NvKms = 0,
    DmaBuf = 1,
    UserMemory = 2,
    SemSurfFenceCtx = 3,
}

struct SemCbToken {
    fence: Arc<DrmFence>,
    fired: AtomicBool,
}

struct NvGem {
    id: u64,
    kind: GemKind,
    size: usize,
    /// `NvKmsKapiMemory*` (for `NvKms` / `DmaBuf`).
    kapi_mem: *mut c_void,
    is_vidmem: bool,
    /// Cached BAR1 physical base for vidmem mmap (`mapMemory(USER)`).
    vidmem_pa: AtomicU64,
    /// Cached sysmem physical page addresses (`getMemoryPages` or `UserMemory`).
    sys_pages: SpinLock<Vec<u64>>,
    owns_user_pins: bool,
    /// Implicit sync fence attached via `SEMSURF_FENCE_ATTACH`.
    resv_fence: SpinLock<Option<Arc<DrmFence>>>,
    /// For `SemSurfFenceCtx`: `(NvKmsKapiSemaphoreSurface*, index, pending callbacks)`.
    semsurf: *mut c_void,
    semsurf_index: u64,
    semsurf_cbs: SpinLock<Vec<(u64, *mut c_void, Arc<SemCbToken>)>>,
}
unsafe impl Send for NvGem {}
unsafe impl Sync for NvGem {}

impl NvGem {
    fn next_id() -> u64 {
        static ID: AtomicU64 = AtomicU64::new(1);
        ID.fetch_add(1, Ordering::Relaxed)
    }
    fn ensure_vidmem_pa(&self, dev: &NvDrmDev) -> Option<u64> {
        let cur = self.vidmem_pa.load(Ordering::Acquire);
        if cur != 0 { return Some(cur) }
        if self.kapi_mem.is_null() || !self.is_vidmem { return None }
        let mut pa_ptr: *mut c_void = core::ptr::null_mut();
        let gc6_inc: FnGc6 = dev.kapi.fn_ptr(NVKMS_KAPI_FN_GC6_INC);
        let gc6_dec: FnGc6 = dev.kapi.fn_ptr(NVKMS_KAPI_FN_GC6_DEC);
        let map_mem: FnMapMem = dev.kapi.fn_ptr(NVKMS_KAPI_FN_MAP_MEM);
        let unmap: FnUnmapMem = dev.kapi.fn_ptr(NVKMS_KAPI_FN_UNMAP_MEM);
        let _ = gc6_inc(dev.p_dev);
        // NVKMS_KAPI_MAPPING_TYPE_USER = 1
        if map_mem(dev.p_dev, self.kapi_mem, 1, &mut pa_ptr) != 0 && !pa_ptr.is_null() {
            let pa = pa_ptr as u64;
            match self.vidmem_pa.compare_exchange(0, pa, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => Some(pa),
                Err(existing) => {
                    // Lost race against concurrent mapper: release duplicate BAR1 + GC6 ref.
                    unmap(dev.p_dev, self.kapi_mem, 1, pa_ptr as *const c_void);
                    let _ = gc6_dec(dev.p_dev);
                    Some(existing)
                }
            }
        } else {
            let _ = gc6_dec(dev.p_dev);
            None
        }
    }
    fn ensure_sys_pages(&self, dev: &NvDrmDev) -> bool {
        if !self.sys_pages.lock().is_empty() { return true }
        if self.kapi_mem.is_null() || self.is_vidmem { return false }
        // Call NVKMS KAPI outside `self.sys_pages` SpinLock (IRQs must stay enabled).
        let get_pages: FnGetMemPages = dev.kapi.fn_ptr(NVKMS_KAPI_FN_GET_MEM_PAGES);
        let free_pages: FnFreeMemPages = dev.kapi.fn_ptr(NVKMS_KAPI_FN_FREE_MEM_PAGES);
        let mut ptr: *mut u64 = core::ptr::null_mut();
        let mut count: u32 = 0;
        if get_pages(dev.p_dev, self.kapi_mem, &mut ptr, &mut count) != 0 && !ptr.is_null() && count > 0 {
            let mut local = Vec::with_capacity(count as usize);
            for i in 0..(count as usize) {
                local.push(unsafe { *ptr.add(i) });
            }
            free_pages(ptr);
            let mut pages = self.sys_pages.lock();
            if pages.is_empty() {
                *pages = local;
            }
            true
        } else {
            false
        }
    }
}

impl Drop for NvGem {
    fn drop(&mut self) {
        let Some(dev) = NV_DRM_DEV.try_get() else { return };
        if self.kind == GemKind::SemSurfFenceCtx && !self.semsurf.is_null() {
            // Unregister any pending RM semaphore callbacks BEFORE freeing the
            // semaphore surface, and force-signal pending fences so waiters never hang.
            let pending = core::mem::take(&mut *self.semsurf_cbs.lock());
            let unreg: FnUnregSemCb = dev.kapi.fn_ptr(NVKMS_KAPI_FN_UNREG_SEM_CB);
            for (wait_val, cb_handle, tok) in &pending {
                if !tok.fired.load(Ordering::Acquire) && !cb_handle.is_null() {
                    if unreg(dev.p_dev, self.semsurf, self.semsurf_index, *wait_val, *cb_handle) != 0 {
                        // Callback canceled before firing: reclaim the raw Arc ref we gave RM.
                        tok.fired.store(true, Ordering::Release);
                        drop(unsafe { Arc::from_raw(Arc::as_ptr(tok)) });
                    }
                }
            }
            let free_ss: FnFreeSemSurf = dev.kapi.fn_ptr(NVKMS_KAPI_FN_FREE_SEMSURF);
            free_ss(dev.p_dev, self.semsurf);
            for (_, _, tok) in pending {
                tok.fence.signal();
            }
            return;
        }
        if self.owns_user_pins {
            let pages = self.sys_pages.lock();
            for &pa in pages.iter() { frame::put((pa >> 12) as usize); }
            return;
        }
        if !self.kapi_mem.is_null() {
            let pa = self.vidmem_pa.swap(0, Ordering::AcqRel);
            if pa != 0 {
                let unmap: FnUnmapMem = dev.kapi.fn_ptr(NVKMS_KAPI_FN_UNMAP_MEM);
                let gc6_dec: FnGc6 = dev.kapi.fn_ptr(NVKMS_KAPI_FN_GC6_DEC);
                unmap(dev.p_dev, self.kapi_mem, 1, pa as *const c_void);
                let _ = gc6_dec(dev.p_dev);
            }
            let free_mem: FnFreeMem = dev.kapi.fn_ptr(NVKMS_KAPI_FN_FREE_MEM);
            free_mem(dev.p_dev, self.kapi_mem);
        }
    }
}

impl DmaBufOps for NvGem {
    fn size(&self) -> usize { self.size }
    fn mmio_page(&self, idx: u64) -> Option<(u64, bool)> {
        if !self.is_vidmem { return None }
        // Pre-mapped in mmap_object / PRIME_HANDLE_TO_FD (never invoke NVKMS KAPI in #PF).
        let pa = self.vidmem_pa.load(Ordering::Acquire);
        if pa == 0 { return None }
        let off = idx * 4096;
        if off >= self.size as u64 { return None }
        Some((pa + off, true)) // BAR1 Write-Combining!
    }
    fn get_page(&self, idx: u64) -> KResult<usize> {
        if self.is_vidmem { return Err(ENODEV) }
        // Pre-populated in mmap_object / PRIME_HANDLE_TO_FD (never invoke NVKMS KAPI in #PF).
        let pages = self.sys_pages.lock();
        let &pa = pages.get(idx as usize).ok_or(EFAULT)?;
        let pfn = (pa >> 12) as usize;
        frame::get(pfn);
        Ok(pfn)
    }
    fn page_cache(&self, _idx: u64) -> u64 { PWT }
    fn get_fence(&self) -> Option<Arc<DrmFence>> { self.resv_fence.lock().clone() }
    fn set_fence(&self, fence: Arc<DrmFence>) { *self.resv_fence.lock() = Some(fence); }
    fn as_any(&self) -> &dyn Any { self }
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> { self }
}

/// Per-VMA mmap object for `GEM_MAP_OFFSET` / `MODE_MAP_DUMB`.
struct NvGemMap {
    gem: Arc<NvGem>,
    base_pgoff: u64,
    ino: u64,
}
impl Inode for NvGemMap {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: mkdev(DRM_MAJOR, 0), blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn mmio_page(&self, idx: u64) -> Option<(u64, bool)> {
        let rel = idx.checked_sub(self.base_pgoff)?;
        self.gem.mmio_page(rel)
    }
    fn get_page(&self, idx: u64) -> KResult<usize> {
        let rel = idx.checked_sub(self.base_pgoff).ok_or(EFAULT)?;
        self.gem.get_page(rel)
    }
    fn page_cache(&self, idx: u64) -> u64 { self.gem.page_cache(idx) }
    fn as_any(&self) -> &dyn Any { self }
}

// ============================================================================
// Display / Connector / Mode / Framebuffer / CRTC State
// ============================================================================

#[derive(Clone)]
struct NvMode {
    raw_kapi: [u8; NVKMS_DPY_MODE_SIZE],
    drm_mode: [u8; 68],
    w: u32,
    h: u32,
    hz: u32,
    preferred: bool,
    width_mm: u32,
    height_mm: u32,
}

struct NvConnector {
    id: u32,
    encoder_id: u32,
    dpy_handle: u32,
    conn_type: u32,
    conn_type_id: u32,
    head_mask: u32,
    connected: bool,
    edid_blob_id: u32,
    width_mm: u32,
    height_mm: u32,
    modes: Vec<NvMode>,
    crtc_id: u32,
    dpms: u64,
}

struct NvCrtc {
    id: u32,
    head: u32,
    primary_plane_id: u32,
    active: bool,
    mode_blob_id: u32,
    cur_mode: Option<NvMode>,
    fb_id: u32,
    /// Pending hardware flip completions: `(event_queue, user_data, submitted_ns)`.
    pending_flips: VecDeque<(Weak<EventQ>, u64, u64)>,
}

struct NvPlane {
    id: u32,
    head: u32,
    layer: u32,
    plane_type: u64, // 0=Overlay, 1=Primary, 2=Cursor
    crtc_id: u32,
    fb_id: u32,
    src_x: u64, src_y: u64, src_w: u64, src_h: u64,
    crtc_x: i32, crtc_y: i32, crtc_w: u32, crtc_h: u32,
}

struct NvFb {
    id: u32,
    owner: u64,
    gem: Arc<NvGem>,
    surface: *mut c_void,
    w: u32,
    h: u32,
    pitch: u32,
    format: u32,
}
unsafe impl Send for NvFb {}
unsafe impl Sync for NvFb {}

impl Drop for NvFb {
    fn drop(&mut self) {
        if !self.surface.is_null() {
            if let Some(dev) = NV_DRM_DEV.try_get() {
                let destroy: FnDestroySurf = dev.kapi.fn_ptr(NVKMS_KAPI_FN_DESTROY_SURF);
                destroy(dev.p_dev, self.surface);
            }
        }
    }
}

struct EventQ {
    q: SpinLock<VecDeque<[u8; 32]>>,
    wq: WaitQueue,
}

struct NvKmsState {
    crtcs: Vec<NvCrtc>,
    planes: Vec<NvPlane>,
    connectors: Vec<NvConnector>,
    fbs: BTreeMap<u32, Arc<NvFb>>,
    blobs: BTreeMap<u32, Vec<u8>>,
    next_id: u32,
    in_formats_blob_id: u32,
    magics: BTreeMap<u32, u64>,
    next_disp_sem: u32,
}

struct NvDrmDev {
    gpu_id: u32,
    pci_bdf: String,
    kapi: &'static KapiTable,
    p_dev: *mut c_void,
    num_heads: u32,
    min_w: u32, max_w: u32,
    min_h: u32, max_h: u32,
    pitch_align: u32,
    has_vidmem: bool,
    num_disp_sems: u32,
    generic_page_kind: u8,
    semsurf_stride: u64,
    master: AtomicU64,
    has_ownership: AtomicBool,
    kms: SpinLock<NvKmsState>,
}
unsafe impl Send for NvDrmDev {}
unsafe impl Sync for NvDrmDev {}

static NV_DRM_DEV: Once<NvDrmDev> = Once::new();

fn kapi_mode_to_drm(raw: &[u8; NVKMS_DPY_MODE_SIZE], preferred: bool) -> NvMode {
    let pclk_hz = g32(raw, NVKMS_DPY_MODE_PCLK);
    let clock_khz = pclk_hz.saturating_add(500) / 1000;
    let hvis = g32(raw, NVKMS_DPY_MODE_HVIS) as u16;
    let hss = g32(raw, NVKMS_DPY_MODE_HSYNC_S) as u16;
    let hse = g32(raw, NVKMS_DPY_MODE_HSYNC_E) as u16;
    let htot = g32(raw, NVKMS_DPY_MODE_HTOTAL) as u16;
    let hskew = g32(raw, NVKMS_DPY_MODE_HSKEW) as u16;
    let vvis = g32(raw, NVKMS_DPY_MODE_VVIS) as u16;
    let vss = g32(raw, NVKMS_DPY_MODE_VSYNC_S) as u16;
    let vse = g32(raw, NVKMS_DPY_MODE_VSYNC_E) as u16;
    let vtot = g32(raw, NVKMS_DPY_MODE_VTOTAL) as u16;
    let refresh_mhz = g32(raw, NVKMS_DPY_MODE_REFRESH);
    let hz = if refresh_mhz > 1000 { (refresh_mhz + 500) / 1000 } else { refresh_mhz.max(60) };
    let kflags = g32(raw, NVKMS_DPY_MODE_FLAGS);
    // Bitfield layout in NvKmsKapiDisplayModeTimings::flags:
    // bit0=interlaced, bit1=doubleScan, bit2=hSyncPos, bit3=hSyncNeg, bit4=vSyncPos, bit5=vSyncNeg
    let mut drm_flags = 0u32;
    if (kflags & (1 << 2)) != 0 { drm_flags |= 1 << 0; } // DRM_MODE_FLAG_PHSYNC
    if (kflags & (1 << 3)) != 0 { drm_flags |= 1 << 1; } // DRM_MODE_FLAG_NHSYNC
    if (kflags & (1 << 4)) != 0 { drm_flags |= 1 << 2; } // DRM_MODE_FLAG_PVSYNC
    if (kflags & (1 << 5)) != 0 { drm_flags |= 1 << 3; } // DRM_MODE_FLAG_NVSYNC
    if (kflags & (1 << 0)) != 0 { drm_flags |= 1 << 4; } // DRM_MODE_FLAG_INTERLACE
    if (kflags & (1 << 1)) != 0 { drm_flags |= 1 << 5; } // DRM_MODE_FLAG_DBLSCAN
    let width_mm = g32(raw, NVKMS_DPY_MODE_WIDTH_MM);
    let height_mm = g32(raw, NVKMS_DPY_MODE_HEIGHT_MM);
    let mut out = [0u8; 68];
    p32(&mut out, 0, clock_khz);
    for (i, v) in [hvis, hss, hse, htot, hskew, vvis, vss, vse, vtot, 0u16].iter().enumerate() {
        out[4 + i * 2..6 + i * 2].copy_from_slice(&v.to_ne_bytes());
    }
    p32(&mut out, 24, hz);
    p32(&mut out, 28, drm_flags);
    let ty = (1 << 6) | if preferred { 1 << 3 } else { 0 };
    p32(&mut out, 32, ty);
    let name = format!("{}x{}", hvis, vvis);
    out[36..36 + name.len().min(31)].copy_from_slice(&name.as_bytes()[..name.len().min(31)]);
    NvMode { raw_kapi: *raw, drm_mode: out, w: hvis as u32, h: vvis as u32, hz, preferred, width_mm, height_mm }
}

/// Convert a raw 68-byte `struct drm_mode_modeinfo` into `NvMode` when a user-supplied
/// mode blob isn't an exact entry in the cached connector modelist (mirrors `nvidia-drm-utils.c`).
fn drm_mode_to_kapi(b: &[u8]) -> NvMode {
    let clock_khz = g32(b, 0);
    let u16_at = |o: usize| u16::from_ne_bytes([b[o], b[o + 1]]) as u32;
    let hvis = u16_at(4);
    let hss = u16_at(6);
    let hse = u16_at(8);
    let htot = u16_at(10);
    let hskew = u16_at(12);
    let vvis = u16_at(14);
    let vss = u16_at(16);
    let vse = u16_at(18);
    let vtot = u16_at(20);
    let vrefresh = g32(b, 24);
    let dflags = g32(b, 28);
    let mut kflags = 0u32;
    if (dflags & (1 << 4)) != 0 { kflags |= 1 << 0; }
    if (dflags & (1 << 5)) != 0 { kflags |= 1 << 1; }
    if (dflags & (1 << 0)) != 0 { kflags |= 1 << 2; }
    if (dflags & (1 << 1)) != 0 { kflags |= 1 << 3; }
    if (dflags & (1 << 2)) != 0 { kflags |= 1 << 4; }
    if (dflags & (1 << 3)) != 0 { kflags |= 1 << 5; }
    let mut raw = [0u8; NVKMS_DPY_MODE_SIZE];
    let hz = if vrefresh > 0 {
        vrefresh
    } else if htot > 0 && vtot > 0 {
        ((clock_khz as u64 * 1000) / (htot as u64 * vtot as u64)).max(1) as u32
    } else {
        60
    };
    p32(&mut raw, NVKMS_DPY_MODE_REFRESH, hz * 1000);
    p32(&mut raw, NVKMS_DPY_MODE_PCLK, clock_khz.saturating_mul(1000));
    p32(&mut raw, NVKMS_DPY_MODE_HVIS, hvis);
    p32(&mut raw, NVKMS_DPY_MODE_HSYNC_S, hss);
    p32(&mut raw, NVKMS_DPY_MODE_HSYNC_E, hse);
    p32(&mut raw, NVKMS_DPY_MODE_HTOTAL, htot);
    p32(&mut raw, NVKMS_DPY_MODE_HSKEW, hskew);
    p32(&mut raw, NVKMS_DPY_MODE_VVIS, vvis);
    p32(&mut raw, NVKMS_DPY_MODE_VSYNC_S, vss);
    p32(&mut raw, NVKMS_DPY_MODE_VSYNC_E, vse);
    p32(&mut raw, NVKMS_DPY_MODE_VTOTAL, vtot);
    p32(&mut raw, NVKMS_DPY_MODE_FLAGS, kflags);
    let mut drm_mode = [0u8; 68];
    drm_mode.copy_from_slice(&b[..68]);
    NvMode { raw_kapi: raw, drm_mode, w: hvis, h: vvis, hz, preferred: false, width_mm: 0, height_mm: 0 }
}

fn match_drm_mode(all_modes: &[NvMode], b: &[u8]) -> Option<NvMode> {
    if b.len() < 68 { return None }
    // Exact 68-byte drm_mode_modeinfo match first (clock + timings + flags)
    if let Some(m) = all_modes.iter().find(|m| m.drm_mode[..32] == b[..32]) {
        return Some(m.clone());
    }
    let mw = u16::from_ne_bytes([b[4], b[5]]) as u32;
    let mh = u16::from_ne_bytes([b[14], b[15]]) as u32;
    let clk = g32(b, 0);
    let hz = g32(b, 24);
    if let Some(m) = all_modes.iter().find(|m| m.w == mw && m.h == mh && g32(&m.drm_mode, 0) == clk) {
        return Some(m.clone());
    }
    if let Some(m) = all_modes.iter().find(|m| m.w == mw && m.h == mh && (hz == 0 || m.hz == hz)) {
        return Some(m.clone());
    }
    if mw > 0 && mh > 0 && clk > 0 {
        Some(drm_mode_to_kapi(b))
    } else {
        all_modes.iter().find(|m| m.w == mw && m.h == mh).cloned()
    }
}

fn push_flip_event(q: &EventQ, crtc_id: u32, user_data: u64) {
    let now = crate::time::now();
    let mut e = [0u8; 32];
    p32(&mut e, 0, 2); // DRM_EVENT_FLIP_COMPLETE
    p32(&mut e, 4, 32);
    p64(&mut e, 8, user_data);
    p32(&mut e, 16, (now / 1_000_000_000) as u32);
    p32(&mut e, 20, ((now % 1_000_000_000) / 1000) as u32);
    p32(&mut e, 24, (now / 8_333_333) as u32);
    p32(&mut e, 28, crtc_id);
    q.q.lock().push_back(e);
    q.wq.wake_all();
}

fn build_in_formats_blob(generic_page_kind: u8) -> Vec<u8> {
    let fmts: [u32; 6] = [XR24, AR24, XB24, AB24, XB30, AB30];
    let page_gen: u64 = if generic_page_kind == 0x06 { 2 } else { 0 };
    let mut mods = Vec::with_capacity(7);
    for h in (0..=5u64).rev() {
        mods.push(nv_block_linear_mod(0, 1, page_gen, generic_page_kind as u64, h));
    }
    mods.push(0); // DRM_FORMAT_MOD_LINEAR

    // struct drm_format_modifier_blob (32B header + formats[] + 24B drm_format_modifier[])
    let fmt_off: u32 = 32;
    let mod_off: u32 = fmt_off + (fmts.len() as u32 * 4).next_multiple_of(8);
    let total = mod_off as usize + mods.len() * 24;
    let mut blob = vec![0u8; total];
    p32(&mut blob, 0, 1); // version
    p32(&mut blob, 4, 0); // flags
    p32(&mut blob, 8, fmts.len() as u32);
    p32(&mut blob, 12, fmt_off);
    p32(&mut blob, 16, mods.len() as u32);
    p32(&mut blob, 20, mod_off);
    for (i, &f) in fmts.iter().enumerate() {
        p32(&mut blob, fmt_off as usize + i * 4, f);
    }
    let all_mask: u64 = (1u64 << fmts.len()) - 1;
    for (i, &m) in mods.iter().enumerate() {
        let off = mod_off as usize + i * 24;
        p64(&mut blob, off, all_mask);
        p32(&mut blob, off + 8, 0);
        p32(&mut blob, off + 12, 0);
        p64(&mut blob, off + 16, m);
    }
    blob
}

/// Hardware flip / hotplug callback invoked from `nvKmsKapiHandleEventQueueChange`.
extern "C" fn nvkms_event_callback(event: *const u8) {
    if event.is_null() { return }
    let Some(dev) = NV_DRM_DEV.try_get() else { return };
    let ev_type = unsafe { *(event.add(NVKMS_EVENT_TYPE) as *const u32) };
    // NVKMS_EVENT_TYPE_FLIP_OCCURRED = 5
    if ev_type == 5 {
        let head = unsafe { *(event.add(NVKMS_EVENT_FLIP_HEAD) as *const u32) };
        let completed = {
            let mut k = dev.kms.lock();
            k.crtcs.iter_mut()
                .find(|c| c.head == head)
                .and_then(|c| c.pending_flips.pop_front().map(|p| (c.id, p)))
        };
        if let Some((crtc_id, (q_weak, user_data, _ts))) = completed {
            if let Some(q) = q_weak.upgrade() {
                push_flip_event(&q, crtc_id, user_data);
            }
        }
    }
}

/// Callback invoked by RM when a semaphore surface reaches `wait_value`.
extern "C" fn semsurf_fence_signal_cb(data: *mut c_void) {
    if !data.is_null() {
        let tok = unsafe { Arc::from_raw(data as *const SemCbToken) };
        tok.fired.store(true, Ordering::Release);
        tok.fence.signal();
    }
}

// ============================================================================
// Per-open `/dev/dri/card0` or `/dev/dri/renderD128` file
// ============================================================================

struct NvDrmFile {
    ino: u64,
    rdev: u64,
    is_render: bool,
    unique_id: u64,
    stereo_cap: AtomicBool,
    univ_planes_cap: AtomicBool,
    atomic_cap: AtomicBool,
    handles: SpinLock<BTreeMap<u32, Arc<NvGem>>>,
    next_handle: AtomicU32,
    ev: Arc<EventQ>,
    syncobjs: SyncObjTable,
}

impl NvDrmFile {
    fn dev() -> &'static NvDrmDev { NV_DRM_DEV.get() }
    fn is_master(&self) -> bool { !self.is_render && Self::dev().master.load(Ordering::Acquire) == self.ino }
    fn gem(&self, h: u32) -> KResult<Arc<NvGem>> { self.handles.lock().get(&h).cloned().ok_or(ENOENT) }
    fn add_gem(&self, g: Arc<NvGem>) -> u32 {
        let mut hs = self.handles.lock();
        if let Some((&h, _)) = hs.iter().find(|(_, x)| Arc::ptr_eq(x, &g)) { return h }
        let h = self.next_handle.fetch_add(1, Ordering::Relaxed);
        hs.insert(h, g);
        h
    }

    fn ensure_ownership(&self) {
        let d = Self::dev();
        if !d.has_ownership.load(Ordering::Acquire) {
            // Never call NVKMS KAPI while holding an IRQ-disabling SpinLock!
            let grab: FnGrabOwn = d.kapi.fn_ptr(NVKMS_KAPI_FN_GRAB_OWNERSHIP);
            let fb_dis: FnFbDisabled = d.kapi.fn_ptr(NVKMS_KAPI_FN_FB_DISABLED);
            if grab(d.p_dev) != 0 {
                if !d.has_ownership.swap(true, Ordering::AcqRel) {
                    fb_dis(d.p_dev);
                }
            }
        }
    }

    fn create_semsurf_fence(&self, ctx_gem: &NvGem, wait_value: u64) -> KResult<Arc<DrmFence>> {
        if ctx_gem.kind != GemKind::SemSurfFenceCtx || ctx_gem.semsurf.is_null() {
            return Err(EINVAL);
        }
        let d = Self::dev();
        let fence = DrmFence::new(false);
        let tok = Arc::new(SemCbToken { fence: fence.clone(), fired: AtomicBool::new(false) });
        let raw_tok = Arc::into_raw(tok.clone()) as *mut c_void;
        let mut cb_handle: *mut c_void = core::ptr::null_mut();
        let reg: FnRegSemCb = d.kapi.fn_ptr(NVKMS_KAPI_FN_REG_SEM_CB);
        // 0=FAILED, 1=SUCCESS, 2=ALREADY_SIGNALLED
        let res = reg(
            d.p_dev,
            ctx_gem.semsurf,
            Some(semsurf_fence_signal_cb),
            raw_tok,
            ctx_gem.semsurf_index,
            wait_value,
            0,
            &mut cb_handle,
        );
        match res {
            1 => {
                let mut cbs = ctx_gem.semsurf_cbs.lock();
                cbs.retain(|(_, _, t)| !t.fired.load(Ordering::Acquire));
                if !tok.fired.load(Ordering::Acquire) {
                    cbs.push((wait_value, cb_handle, tok));
                }
                Ok(fence)
            }
            2 => {
                // Already signaled; reclaim the Arc ref we passed to callback
                drop(unsafe { Arc::from_raw(raw_tok as *const SemCbToken) });
                fence.signal();
                Ok(fence)
            }
            _ => {
                drop(unsafe { Arc::from_raw(raw_tok as *const SemCbToken) });
                Err(EINVAL)
            }
        }
    }

    /// Handle all `DRM_IOCTL_NVIDIA_*` driver-private ioctls (`0x40..=0x5e`).
    fn nvidia_ioctl(&self, nr: u32, b: &mut [u8]) -> KResult<i64> {
        let d = Self::dev();
        match nr {
            0x41 => { // GEM_IMPORT_NVKMS_MEMORY
                let mem_size = g64(b, 0);
                let params_ptr = g64(b, 8);
                let params_sz = g64(b, 16);
                let imp: FnImportMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_IMPORT_MEM);
                let is_vm: FnIsBoolMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_IS_VIDMEM);
                let mem = imp(d.p_dev, mem_size, params_ptr, params_sz);
                if mem.is_null() { return Err(EINVAL) }
                let g = Arc::new(NvGem {
                    id: NvGem::next_id(),
                    kind: GemKind::NvKms,
                    size: mem_size as usize,
                    kapi_mem: mem,
                    is_vidmem: is_vm(mem) != 0,
                    vidmem_pa: AtomicU64::new(0),
                    sys_pages: SpinLock::new(Vec::new()),
                    owns_user_pins: false,
                    resv_fence: SpinLock::new(None),
                    semsurf: core::ptr::null_mut(),
                    semsurf_index: 0,
                    semsurf_cbs: SpinLock::new(Vec::new()),
                });
                p32(b, 24, self.add_gem(g));
            }
            0x42 => { // GEM_IMPORT_USERSPACE_MEMORY
                let size = g64(b, 0);
                let addr = g64(b, 8);
                if size == 0 || (addr & 0xfff) != 0 || (size & 0xfff) != 0 { return Err(EINVAL) }
                let npages = (size / 4096) as usize;
                let pfns = crate::task::current().mm().pin_user_pages(addr, npages, true)?;
                let phys: Vec<u64> = pfns.into_iter().map(|p| (p as u64) << 12).collect();
                let g = Arc::new(NvGem {
                    id: NvGem::next_id(),
                    kind: GemKind::UserMemory,
                    size: size as usize,
                    kapi_mem: core::ptr::null_mut(),
                    is_vidmem: false,
                    vidmem_pa: AtomicU64::new(0),
                    sys_pages: SpinLock::new(phys),
                    owns_user_pins: true,
                    resv_fence: SpinLock::new(None),
                    semsurf: core::ptr::null_mut(),
                    semsurf_index: 0,
                    semsurf_cbs: SpinLock::new(Vec::new()),
                });
                p32(b, 16, self.add_gem(g));
            }
            0x43 => { // GET_DEV_INFO (36B)
                p32(b, 0, d.gpu_id);
                p32(b, 4, 0); // mig_device
                p32(b, 8, 0); // primary_index
                p32(b, 12, 1); // supports_alloc
                p32(b, 16, d.generic_page_kind as u32);
                p32(b, 20, if d.generic_page_kind == 0x06 { 2 } else { 0 });
                p32(b, 24, 1); // sector_layout
                p32(b, 28, 1); // supports_sync_fd
                p32(b, 32, (d.semsurf_stride != 0) as u32);
            }
            0x44 | 0x4f => {} // FENCE_SUPPORTED / DMABUF_SUPPORTED -> 0
            0x48 => { // GET_CLIENT_CAPABILITY
                if self.is_render { return Err(EACCES) }
                let v = match g64(b, 0) {
                    1 => self.stereo_cap.load(Ordering::Relaxed) as u64,
                    2 => self.univ_planes_cap.load(Ordering::Relaxed) as u64,
                    3 => self.atomic_cap.load(Ordering::Relaxed) as u64,
                    _ => return Err(EINVAL),
                };
                p64(b, 8, v);
            }
            0x49 | 0x4d => { // GEM_EXPORT_NVKMS_MEMORY / GEM_EXPORT_DMABUF_MEMORY
                if g32(b, 4) != 0 { return Err(EINVAL) }
                let gem = self.gem(g32(b, 0))?;
                if gem.kapi_mem.is_null() { return Err(EINVAL) }
                let exp: FnExportMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_EXPORT_MEM);
                if exp(d.p_dev, gem.kapi_mem, g64(b, 8), g64(b, 16)) == 0 { return Err(EINVAL) }
            }
            0x4a => { // GEM_MAP_OFFSET
                if g32(b, 4) != 0 { return Err(EINVAL) }
                let gem = self.gem(g32(b, 0))?;
                p64(b, 8, gem.id << 32);
            }
            0x4b => { // GEM_ALLOC_NVKMS_MEMORY (24B)
                let block_linear = b[4];
                let mut compressible = b[5];
                let pad0 = u16::from_ne_bytes([b[6], b[7]]);
                let mem_size = g64(b, 8);
                let flags = g32(b, 16);
                let pad1 = g32(b, 20);
                if pad0 != 0 || pad1 != 0 || mem_size == 0 { return Err(EINVAL) }
                let no_scanout = (flags & 1) != 0;
                let mut params = [0u8; NVKMS_ALLOC_MEM_SIZE];
                p32(&mut params, NVKMS_ALLOC_MEM_LAYOUT, if block_linear != 0 { 0 } else { 1 });
                p32(&mut params, NVKMS_ALLOC_MEM_TYPE, if no_scanout { 2 } else { 0 });
                p64(&mut params, NVKMS_ALLOC_MEM_BYTES, mem_size);
                params[NVKMS_ALLOC_MEM_NO_CACHE] = 0;
                params[NVKMS_ALLOC_MEM_VIDMEM] = d.has_vidmem as u8;
                unsafe { *(params.as_mut_ptr().add(NVKMS_ALLOC_MEM_COMPR) as *mut *mut u8) = &mut compressible };

                let alloc_mem: FnAllocMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_ALLOC_MEM);
                let is_vm: FnIsBoolMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_IS_VIDMEM);
                let mut mem = alloc_mem(d.p_dev, params.as_mut_ptr());
                if mem.is_null() && no_scanout && d.has_vidmem {
                    params[NVKMS_ALLOC_MEM_VIDMEM] = 0;
                    mem = alloc_mem(d.p_dev, params.as_mut_ptr());
                }
                if mem.is_null() { return Err(ENOMEM) }
                let g = Arc::new(NvGem {
                    id: NvGem::next_id(),
                    kind: GemKind::NvKms,
                    size: mem_size as usize,
                    kapi_mem: mem,
                    is_vidmem: is_vm(mem) != 0,
                    vidmem_pa: AtomicU64::new(0),
                    sys_pages: SpinLock::new(Vec::new()),
                    owns_user_pins: false,
                    resv_fence: SpinLock::new(None),
                    semsurf: core::ptr::null_mut(),
                    semsurf_index: 0,
                    semsurf_cbs: SpinLock::new(Vec::new()),
                });
                p32(b, 0, self.add_gem(g));
                b[5] = compressible;
            }
            0x4e => { // GEM_IDENTIFY_OBJECT
                let ty = match self.gem(g32(b, 0)) {
                    Ok(g) => match g.kind {
                        GemKind::NvKms => 0u32,
                        GemKind::DmaBuf => 1,
                        GemKind::UserMemory => 2,
                        GemKind::SemSurfFenceCtx => 0x7fff_ffff,
                    },
                    Err(_) => 0x7fff_ffff,
                };
                p32(b, 4, ty);
            }
            0x50 => { // GET_DPY_ID_FOR_CONNECTOR_ID
                let cid = g32(b, 0);
                let k = d.kms.lock();
                let dpy = k.connectors.iter().find(|c| c.id == cid).map(|c| c.dpy_handle).ok_or(ENOENT)?;
                p32(b, 4, dpy);
            }
            0x51 => { // GET_CONNECTOR_ID_FOR_DPY_ID
                let dpy = g32(b, 0);
                let k = d.kms.lock();
                let cid = k.connectors.iter().find(|c| c.dpy_handle == dpy).map(|c| c.id).ok_or(ENOENT)?;
                p32(b, 4, cid);
            }
            0x52 => { // GRANT_PERMISSIONS
                if !self.is_master() { return Err(EACCES) }
                let (fd, dpy, ty) = (g32(b, 0) as i32, g32(b, 4), g32(b, 8));
                let ok = match ty {
                    2 => { let f: FnGrantPerms = d.kapi.fn_ptr(NVKMS_KAPI_FN_GRANT_PERMS); f(fd, d.p_dev, 0, dpy) }
                    3 => { let f: FnGrantSub = d.kapi.fn_ptr(NVKMS_KAPI_FN_GRANT_SUB_OWNER); f(fd, d.p_dev) }
                    _ => return Err(EINVAL),
                };
                if ok == 0 { return Err(EINVAL) }
            }
            0x53 => { // REVOKE_PERMISSIONS
                if !self.is_master() { return Err(EACCES) }
                let (dpy, ty) = (g32(b, 0), g32(b, 4));
                let ok = match ty {
                    2 => { let f: FnRevokePerms = d.kapi.fn_ptr(NVKMS_KAPI_FN_REVOKE_PERMS); f(d.p_dev, 0, dpy) }
                    3 => { let f: FnRevokeSub = d.kapi.fn_ptr(NVKMS_KAPI_FN_REVOKE_SUB_OWNER); f(d.p_dev) }
                    _ => return Err(EINVAL),
                };
                if ok == 0 { return Err(EINVAL) }
            }
            0x54 => { // SEMSURF_FENCE_CTX_CREATE (32B)
                let index = g64(b, 0);
                let ptr = g64(b, 8);
                let sz = g64(b, 16);
                let imp: FnImportSemSurf = d.kapi.fn_ptr(NVKMS_KAPI_FN_IMPORT_SEMSURF);
                let mut sem_map: *mut c_void = core::ptr::null_mut();
                let mut max_map: *mut c_void = core::ptr::null_mut();
                let ss = imp(d.p_dev, ptr, sz, &mut sem_map, &mut max_map);
                if ss.is_null() { return Err(EINVAL) }
                let g = Arc::new(NvGem {
                    id: NvGem::next_id(),
                    kind: GemKind::SemSurfFenceCtx,
                    size: 4096,
                    kapi_mem: core::ptr::null_mut(),
                    is_vidmem: false,
                    vidmem_pa: AtomicU64::new(0),
                    sys_pages: SpinLock::new(Vec::new()),
                    owns_user_pins: false,
                    resv_fence: SpinLock::new(None),
                    semsurf: ss,
                    semsurf_index: index,
                    semsurf_cbs: SpinLock::new(Vec::new()),
                });
                p32(b, 24, self.add_gem(g));
            }
            0x55 => { // SEMSURF_FENCE_CREATE (24B)
                let ctx = self.gem(g32(b, 0))?;
                let wait_val = g64(b, 8);
                let fence = self.create_semsurf_fence(&ctx, wait_val)?;
                let fd = SyncFile::create_fd(fence, true)?;
                p32(b, 16, fd as u32);
            }
            0x56 => { // SEMSURF_FENCE_WAIT (24B)
                let ctx = self.gem(g32(b, 0))?;
                let fd = g32(b, 4) as i32;
                let pre = g64(b, 8);
                let post = g64(b, 16);
                if pre >= post || ctx.semsurf.is_null() { return Err(EINVAL) }
                let fence = SyncFile::from_fd(fd)?;
                // Hold Arc<NvGem> to prevent UAF and defer NVKMS KAPI registration onto
                // kworker so it never runs re-entrantly inside an RM callback lockchain.
                let ctx_keep = ctx.clone();
                let idx = ctx.semsurf_index;
                fence.add_callback(move || {
                    let c = ctx_keep.clone();
                    crate::task::kthread::enqueue(move || {
                        if let Some(d) = NV_DRM_DEV.try_get() {
                            if !c.semsurf.is_null() {
                                let reg: FnRegSemCb = d.kapi.fn_ptr(NVKMS_KAPI_FN_REG_SEM_CB);
                                let mut h: *mut c_void = core::ptr::null_mut();
                                let _ = reg(d.p_dev, c.semsurf, None, core::ptr::null_mut(), idx, pre, post, &mut h);
                            }
                        }
                    });
                });
            }
            0x57 => { // SEMSURF_FENCE_ATTACH (24B)
                let target = self.gem(g32(b, 0))?;
                let ctx = self.gem(g32(b, 4))?;
                let wait_val = g64(b, 16);
                let fence = self.create_semsurf_fence(&ctx, wait_val)?;
                *target.resv_fence.lock() = Some(fence);
            }
            0x58 => { // GET_DRM_FILE_UNIQUE_ID
                p64(b, 0, self.unique_id);
            }
            0x5d => { // SEMSURF_EXPORT_TO_SYNCOBJ_POINT (24B)
                let ctx = self.gem(g32(b, 0))?;
                let so = self.syncobjs.get(g32(b, 4))?;
                let wait_val = g64(b, 8);
                let pt = g64(b, 16);
                let fence = self.create_semsurf_fence(&ctx, wait_val)?;
                so.add_point(pt, fence);
            }
            0x5e => { // SYNCOBJ_GET_SYNCFD (16B)
                let so = self.syncobjs.get(g32(b, 0))?;
                let pt = g64(b, 8);
                let fence = so.find_fence(pt).ok_or(ENOENT)?;
                let fd = SyncFile::create_fd(fence, true)?;
                p32(b, 4, fd as u32);
            }
            _ => return Err(EINVAL),
        }
        Ok(0)
    }

    fn add_fb2(&self, w: u32, h: u32, fmt: u32, handle: u32, pitch: u32, offset: u32, modifier: u64, has_mod: bool) -> KResult<u32> {
        let nvkms_fmt = fourcc_to_nvkms(fmt).ok_or(EINVAL)?;
        let gem = self.gem(handle)?;
        let d = Self::dev();
        let mut surface: *mut c_void = core::ptr::null_mut();
        if !gem.kapi_mem.is_null() {
            let mut sp = [0u8; NVKMS_CREATE_SURF_SIZE];
            unsafe {
                let p0 = sp.as_mut_ptr().add(NVKMS_CREATE_SURF_PLANES);
                *(p0 as *mut *mut c_void) = gem.kapi_mem;
                *(p0.add(8) as *mut u32) = offset;
                *(p0.add(12) as *mut u32) = pitch;
            }
            p32(&mut sp, NVKMS_CREATE_SURF_W, w);
            p32(&mut sp, NVKMS_CREATE_SURF_H, h);
            p32(&mut sp, NVKMS_CREATE_SURF_FMT, nvkms_fmt);
            if has_mod {
                // Reject DRM_FORMAT_MOD_INVALID (0x00ff_ffff_ffff_ffff)
                if modifier == 0x00ff_ffff_ffff_ffff { return Err(EINVAL) }
                sp[NVKMS_CREATE_SURF_EXPLICIT] = 1;
                if modifier == 0 {
                    p32(&mut sp, NVKMS_CREATE_SURF_LAYOUT, 1); // Pitch
                } else {
                    // Require NVIDIA vendor (0x03<<56), 2D block-linear (0x10),
                    // and uncompressed (compression bits [25:23] == 0).
                    if (modifier >> 56) != 0x03 || (modifier & 0x10) == 0 || ((modifier >> 23) & 0x7) != 0 {
                        return Err(EINVAL);
                    }
                    p32(&mut sp, NVKMS_CREATE_SURF_LAYOUT, 0); // BlockLinear
                    sp[NVKMS_CREATE_SURF_LOG2Y] = (modifier & 0xf) as u8;
                }
            }
            let create: FnCreateSurf = d.kapi.fn_ptr(NVKMS_KAPI_FN_CREATE_SURF);
            surface = create(d.p_dev, sp.as_mut_ptr());
            if surface.is_null() && gem.is_vidmem { return Err(EINVAL) }
        }
        let mut k = d.kms.lock();
        k.next_id += 1;
        let id = k.next_id;
        k.fbs.insert(id, Arc::new(NvFb { id, owner: self.ino, gem, surface, w, h, pitch, format: fmt }));
        Ok(id)
    }

    fn apply_head_commit(
        &self,
        crtc_id: u32,
        head: u32,
        active: bool,
        displays: &[u32],
        mode: Option<&NvMode>,
        fb: Option<&Arc<NvFb>>,
        rect: Option<(u16, u16, u16, u16, i16, i16, u16, u16)>,
        in_fence: Option<Arc<DrmFence>>,
        mode_flags: u8,
        hw_flip_event: bool,
        want_event: Option<u64>,
        test_only: bool,
    ) -> KResult<()> {
        let d = Self::dev();
        self.ensure_ownership();
        let mut req = vec![0u8; NVKMS_REQ_CFG_SIZE];
        let mut reply = vec![0u8; NVKMS_REPLY_CFG_SIZE];
        p32(&mut req, NVKMS_REQ_CFG_HEADS_MASK, 1u32 << head);

        let h_off = NVKMS_REQ_CFG_HEADS + (head as usize) * NVKMS_HEAD_CFG_SIZE;
        let mc_off = h_off + NVKMS_HEAD_CFG_MODECFG;
        // Per nvidia-drm-crtc.c / nvidia-drm-connector.c / nvkms-kapi.c:
        // - olutFpNormScale MUST default to NVKMS_OLUT_FP_NORM_SCALE_DEFAULT (0xFFFF_FFFF)
        // - colorFormat MUST default to NV_KMS_DPY_ATTRIBUTE_REQUESTED_COLOR_FORMAT_UNKNOWN (3)
        p32(&mut req, mc_off + NVKMS_HEAD_MODECFG_OLUT_SCALE, 0xFFFF_FFFF);
        p32(&mut req, mc_off + NVKMS_HEAD_MODECFG_COLOR_FMT, 3);
        req[mc_off + NVKMS_HEAD_MODECFG_ACTIVE] = active as u8;
        if active {
            let ndpy = displays.len().min(16);
            p32(&mut req, mc_off + NVKMS_HEAD_MODECFG_NUM_DPY, ndpy as u32);
            for (i, &dpy) in displays.iter().take(ndpy).enumerate() {
                p32(&mut req, mc_off + NVKMS_HEAD_MODECFG_DPYS + i * 4, dpy);
            }
            if let Some(m) = mode {
                req[mc_off + NVKMS_HEAD_MODECFG_MODE..mc_off + NVKMS_HEAD_MODECFG_MODE + NVKMS_DPY_MODE_SIZE]
                    .copy_from_slice(&m.raw_kapi);
            }
        }
        req[h_off + NVKMS_HEAD_CFG_FLAGS] = mode_flags;

        // Primary layer (layer 0): NvKmsKapiLayerConfig uses u16/i16 for src/dst geometry,
        // and MUST carry NVKMS_IDENTITY_CSC_MATRIX (0x10000 on 3x4 diagonal) or KmsSetMode
        // programs an all-zero CSC matrix resulting in a 100% black screen!
        let l_off = h_off + NVKMS_HEAD_CFG_LAYERS;
        let csc_off = l_off + NVKMS_LAYER_CFG_CSC;
        p32(&mut req, csc_off + 0, 0x0001_0000);  // m[0][0] = 1.0 (S15.16)
        p32(&mut req, csc_off + 20, 0x0001_0000); // m[1][1] = 1.0 (S15.16)
        p32(&mut req, csc_off + 40, 0x0001_0000); // m[2][2] = 1.0 (S15.16)
        if let Some(fb) = fb {
            let (sx, sy, sw, sh, dx, dy, dw, dh) = rect.unwrap_or((
                0,
                0,
                fb.w as u16,
                fb.h as u16,
                0,
                0,
                mode.map(|m| m.w as u16).unwrap_or(fb.w as u16),
                mode.map(|m| m.h as u16).unwrap_or(fb.h as u16),
            ));
            unsafe { *(req.as_mut_ptr().add(l_off + NVKMS_LAYER_CFG_SURFACE) as *mut *mut c_void) = fb.surface };
            req[l_off + NVKMS_LAYER_CFG_MIN_PRESENT] = 1;
            req[l_off + NVKMS_LAYER_CFG_TEARING] = 0;
            p16(&mut req, l_off + NVKMS_LAYER_CFG_SRCX, sx);
            p16(&mut req, l_off + NVKMS_LAYER_CFG_SRCY, sy);
            p16(&mut req, l_off + NVKMS_LAYER_CFG_SRCW, if sw == 0 { fb.w as u16 } else { sw });
            p16(&mut req, l_off + NVKMS_LAYER_CFG_SRCH, if sh == 0 { fb.h as u16 } else { sh });
            p16(&mut req, l_off + NVKMS_LAYER_CFG_DSTX, dx as u16);
            p16(&mut req, l_off + NVKMS_LAYER_CFG_DSTY, dy as u16);
            p16(&mut req, l_off + NVKMS_LAYER_CFG_DSTW, if dw == 0 { mode.map(|m| m.w as u16).unwrap_or(fb.w as u16) } else { dw });
            p16(&mut req, l_off + NVKMS_LAYER_CFG_DSTH, if dh == 0 { mode.map(|m| m.h as u16).unwrap_or(fb.h as u16) } else { dh });
            // surfaceChanged | srcXYChanged | srcWHChanged | dstXYChanged | dstWHChanged = 0x1f
            req[l_off + NVKMS_LAYER_CFG_FLAGS] = 0x1f;
        } else if active {
            // Blanking an active CRTC (FB_ID=0 with mode_flags==0): mark surfaceChanged with surface=NULL
            req[l_off + NVKMS_LAYER_CFG_FLAGS] = 0x01;
        }

        // Wait for any explicit/implicit GPU rendering fence before scanout flip
        if !test_only {
            let eff_fence = in_fence.or_else(|| fb.and_then(|f| f.gem.resv_fence.lock().clone()));
            if let Some(f) = eff_fence {
                if !f.is_signaled() {
                    let _ = f.wait(Some(crate::time::now() + 2_000_000_000));
                }
            }
            unsafe { core::arch::asm!("sfence") };
        }

        // Per nvidia-drm-modeset.c:133 & 891-905: hardware only emits
        // NVKMS_EVENT_TYPE_FLIP_OCCURRED when `old_active && old_fb != NULL && new_active`.
        // On initial modeset or CRTC disable, synthesize DRM_EVENT_FLIP_COMPLETE immediately.
        let use_hw_event = !test_only && want_event.is_some() && hw_flip_event;
        if use_hw_event {
            if let Some(ud) = want_event {
                let now = crate::time::now();
                let mut k = d.kms.lock();
                if let Some(c) = k.crtcs.iter_mut().find(|c| c.head == head) {
                    c.pending_flips.push_back((Arc::downgrade(&self.ev), ud, now));
                }
            }
        }

        let apply: FnApplyCfg = d.kapi.fn_ptr(NVKMS_KAPI_FN_APPLY_MODESET);
        let ok = apply(d.p_dev, req.as_ptr(), reply.as_mut_ptr(), (!test_only) as u8);
        if ok == 0 {
            let flip_res = g32(&reply, 0);
            if !test_only {
                crate::println!(
                    "nvidia-drm: apply_modeset FAILED head={} active={} dpys={:?} mode={:?} fb={} flags={:#x} flipResult={}",
                    head, active, displays, mode.map(|m| (m.w, m.h, m.hz)), fb.is_some(), mode_flags, flip_res
                );
            }
            if use_hw_event {
                let mut k = d.kms.lock();
                if let Some(c) = k.crtcs.iter_mut().find(|c| c.head == head) {
                    let _ = c.pending_flips.pop_back();
                }
            }
            // NV_KMS_FLIP_RESULT_IN_PROGRESS = 2 -> EBUSY so wlroots retries cleanly
            return Err(if flip_res == 2 { EBUSY } else { EINVAL });
        }
        if !test_only {
            static FIRST_MODESET_LOGGED: AtomicBool = AtomicBool::new(false);
            if active && fb.is_some() && !FIRST_MODESET_LOGGED.swap(true, Ordering::AcqRel) {
                crate::println!(
                    "nvidia-drm: first modeset OK head={} dpys={:?} mode={:?} flags={:#x}",
                    head, displays, mode.map(|m| (m.w, m.h, m.hz)), mode_flags
                );
            }
        }
        if !test_only && !use_hw_event {
            if let Some(ud) = want_event {
                push_flip_event(&self.ev, crtc_id, ud);
            }
        }
        Ok(())
    }

    fn obj_props_locked(k: &NvKmsState, obj_id: u32) -> KResult<Vec<(u32, u64)>> {
        if let Some(c) = k.connectors.iter().find(|c| c.id == obj_id) {
            return Ok(vec![
                (P_DPMS, c.dpms),
                (P_EDID, c.edid_blob_id as u64),
                (P_LINK, 0),
                (P_NONDESKTOP, 0),
                (P_CRTC_ID, c.crtc_id as u64),
            ]);
        }
        if let Some(cr) = k.crtcs.iter().find(|c| c.id == obj_id) {
            return Ok(vec![
                (P_ACTIVE, cr.active as u64),
                (P_MODE_ID, cr.mode_blob_id as u64),
                (P_OUT_FENCE_PTR, 0),
            ]);
        }
        if let Some(pl) = k.planes.iter().find(|p| p.id == obj_id) {
            return Ok(vec![
                (P_TYPE, pl.plane_type),
                (P_FB_ID, pl.fb_id as u64),
                (P_CRTC_ID, pl.crtc_id as u64),
                (P_SRC_X, pl.src_x),
                (P_SRC_Y, pl.src_y),
                (P_SRC_W, pl.src_w),
                (P_SRC_H, pl.src_h),
                (P_CRTC_X, pl.crtc_x as i64 as u64),
                (P_CRTC_Y, pl.crtc_y as i64 as u64),
                (P_CRTC_W, pl.crtc_w as u64),
                (P_CRTC_H, pl.crtc_h as u64),
                (P_IN_FORMATS, k.in_formats_blob_id as u64),
                (P_IN_FENCE_FD, (-1i64) as u64),
            ]);
        }
        Err(ENOENT)
    }

    fn obj_props(&self, obj_id: u32) -> KResult<Vec<(u32, u64)>> {
        let k = Self::dev().kms.lock();
        Self::obj_props_locked(&k, obj_id)
    }

    fn mode_ioctl(&self, nr: u32, b: &mut [u8]) -> KResult<i64> {
        let d = Self::dev();
        match nr {
            0xA0 => { // GETRESOURCES
                let k = d.kms.lock();
                let fbs: Vec<u32> = k.fbs.values().filter(|x| x.owner == self.ino).map(|x| x.id).collect();
                let crtcs: Vec<u32> = k.crtcs.iter().map(|c| c.id).collect();
                let conns: Vec<u32> = k.connectors.iter().map(|c| c.id).collect();
                let encs: Vec<u32> = k.connectors.iter().map(|c| c.encoder_id).collect();
                drop(k);
                put_ids(b, 0, 32, &fbs)?;
                put_ids(b, 8, 36, &crtcs)?;
                put_ids(b, 16, 40, &conns)?;
                put_ids(b, 24, 44, &encs)?;
                p32(b, 48, d.min_w.max(1));
                p32(b, 52, d.max_w.max(8192));
                p32(b, 56, d.min_h.max(1));
                p32(b, 60, d.max_h.max(8192));
            }
            0xA1 => { // GETCRTC
                let cid = g32(b, 12);
                let k = d.kms.lock();
                let cr = k.crtcs.iter().find(|c| c.id == cid).ok_or(ENOENT)?;
                p32(b, 16, if cr.active { cr.fb_id } else { 0 });
                p32(b, 20, 0); p32(b, 24, 0); p32(b, 28, 0);
                p32(b, 32, cr.active as u32);
                if let Some(m) = &cr.cur_mode {
                    b[36..104].copy_from_slice(&m.drm_mode);
                } else {
                    b[36..104].fill(0);
                }
            }
            0xA2 => { // SETCRTC
                if !self.is_master() { return Err(EACCES) }
                let cid = g32(b, 12);
                let fb_id = g32(b, 16);
                let mode_valid = g32(b, 32) != 0;
                let (head, dpys, mode, fb) = {
                    let mut k = d.kms.lock();
                    let fb = if mode_valid {
                        if fb_id == u32::MAX {
                            let cur_fb = k.crtcs.iter().find(|c| c.id == cid).map(|c| c.fb_id).unwrap_or(0);
                            k.fbs.get(&cur_fb).cloned()
                        } else {
                            k.fbs.get(&fb_id).cloned()
                        }
                    } else { None };
                    let req_mode = if mode_valid {
                        let all_modes: Vec<NvMode> = k.connectors.iter().flat_map(|c| c.modes.iter().cloned()).collect();
                        match_drm_mode(&all_modes, &b[36..104])
                            .or_else(|| all_modes.into_iter().next())
                    } else { None };
                    let dpys: Vec<u32> = k.connectors.iter().filter(|c| c.connected).map(|c| c.dpy_handle).collect();
                    let cr = k.crtcs.iter_mut().find(|c| c.id == cid).ok_or(ENOENT)?;
                    cr.active = mode_valid;
                    cr.cur_mode = req_mode.clone();
                    cr.fb_id = fb.as_ref().map(|f| f.id).unwrap_or(0);
                    (cr.head, dpys, req_mode, fb)
                };
                self.apply_head_commit(cid, head, mode_valid, &dpys, mode.as_ref(), fb.as_ref(), None, None, 0x07, false, None, false)?;
            }
            0xA3 | 0xBB => return Err(ENXIO), // CURSOR / CURSOR2
            0xA6 => { // GETENCODER
                let eid = g32(b, 0);
                let k = d.kms.lock();
                let conn = k.connectors.iter().find(|c| c.encoder_id == eid).ok_or(ENOENT)?;
                p32(b, 4, 2); // TMDS
                p32(b, 8, conn.crtc_id);
                p32(b, 12, conn.head_mask.max(1));
                p32(b, 16, 0);
            }
            0xA7 => { // GETCONNECTOR
                let cid = g32(b, 48);
                let (enc, active_enc, modes, props, conn_type, conn_type_id, connected, mm_w, mm_h) = {
                    let k = d.kms.lock();
                    let c = k.connectors.iter().find(|c| c.id == cid).ok_or(ENOENT)?;
                    let active_enc = if c.crtc_id != 0 { c.encoder_id } else { 0 };
                    (c.encoder_id, active_enc, c.modes.clone(), Self::obj_props_locked(&k, cid)?, c.conn_type, c.conn_type_id, c.connected, c.width_mm, c.height_mm)
                };
                put_ids(b, 0, 40, &[enc])?;
                if g32(b, 32) as usize >= modes.len() && !modes.is_empty() {
                    let mut raw = Vec::with_capacity(modes.len() * 68);
                    for m in &modes { raw.extend_from_slice(&m.drm_mode); }
                    uaccess::copy_to_user(g64(b, 8), &raw)?;
                }
                p32(b, 32, modes.len() as u32);
                if g32(b, 36) as usize >= props.len() {
                    let ids: Vec<u8> = props.iter().flat_map(|p| p.0.to_ne_bytes()).collect();
                    let vals: Vec<u8> = props.iter().flat_map(|p| p.1.to_ne_bytes()).collect();
                    uaccess::copy_to_user(g64(b, 16), &ids)?;
                    uaccess::copy_to_user(g64(b, 24), &vals)?;
                }
                p32(b, 36, props.len() as u32);
                p32(b, 44, active_enc);
                p32(b, 52, conn_type);
                p32(b, 56, conn_type_id);
                p32(b, 60, if connected { 1 } else { 2 });
                p32(b, 64, mm_w); p32(b, 68, mm_h);
                p32(b, 72, 0); // DRM_MODE_SUBPIXEL_UNKNOWN (matches Linux nvidia-drm; avoids RGB LCD fringing under fractional scale)
            }
            0xAA => { // GETPROPERTY
                let p = PROPS.iter().find(|p| p.id == g32(b, 16)).ok_or(ENOENT)?;
                p32(b, 20, p.flags);
                b[24..56].fill(0);
                b[24..24 + p.name.len()].copy_from_slice(p.name.as_bytes());
                let values: Vec<u64> = if (p.flags & PF_OBJECT) != 0 {
                    vec![p.obj_type as u64]
                } else if (p.flags & (PF_RANGE | PF_SIGNED_RANGE)) != 0 {
                    vec![p.range.0, p.range.1]
                } else if (p.flags & PF_ENUM) != 0 {
                    (0..p.enums.len() as u64).collect()
                } else {
                    Vec::new()
                };
                if g32(b, 56) as usize >= values.len() && !values.is_empty() {
                    let v: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
                    uaccess::copy_to_user(g64(b, 0), &v)?;
                }
                if (p.flags & PF_ENUM) != 0 && g32(b, 60) as usize >= p.enums.len() {
                    let mut v = vec![0u8; 40 * p.enums.len()];
                    for (i, e) in p.enums.iter().enumerate() {
                        p64(&mut v, i * 40, i as u64);
                        v[i * 40 + 8..i * 40 + 8 + e.len()].copy_from_slice(e.as_bytes());
                    }
                    uaccess::copy_to_user(g64(b, 8), &v)?;
                }
                p32(b, 56, values.len() as u32);
                p32(b, 60, if (p.flags & PF_ENUM) != 0 { p.enums.len() as u32 } else { 0 });
            }
            0xAB | 0xBA => { // SETPROPERTY / OBJ_SETPROPERTY
                if !self.is_master() { return Err(EACCES) }
                let (val, prop, obj) = (g64(b, 0), g32(b, 8), g32(b, 12));
                if prop == P_DPMS {
                    let mut k = d.kms.lock();
                    if let Some(c) = k.connectors.iter_mut().find(|c| c.id == obj) {
                        c.dpms = val;
                    }
                }
            }
            0xAC => { // GETPROPBLOB
                let blob = d.kms.lock().blobs.get(&g32(b, 0)).ok_or(ENOENT)?.clone();
                if g32(b, 4) as usize >= blob.len() { uaccess::copy_to_user(g64(b, 8), &blob)?; }
                p32(b, 4, blob.len() as u32);
            }
            0xAD => { // GETFB
                let fb = d.kms.lock().fbs.get(&g32(b, 0)).cloned().ok_or(ENOENT)?;
                for (o, v) in [(4, fb.w), (8, fb.h), (12, fb.pitch), (16, 32), (20, 24), (24, 0)] { p32(b, o, v); }
            }
            0xAE => { // ADDFB
                let fmt = match (g32(b, 16), g32(b, 20)) { (32, 24) => XR24, (32, 32) => AR24, _ => return Err(EINVAL) };
                let id = self.add_fb2(g32(b, 4), g32(b, 8), fmt, g32(b, 24), g32(b, 12), 0, 0, false)?;
                p32(b, 0, id);
            }
            0xAF | 0xD0 => { // RMFB / CLOSEFB
                let id = g32(b, 0);
                // Drop Arc<NvFb> (which calls destroySurface KAPI) OUTSIDE d.kms SpinLock!
                let removed = d.kms.lock().fbs.remove(&id).ok_or(ENOENT)?;
                drop(removed);
            }
            0xB0 => { // PAGE_FLIP
                if !self.is_master() { return Err(EACCES) }
                let (cid, fb_id, flags, ud) = (g32(b, 0), g32(b, 4), g32(b, 8), g64(b, 16));
                let (head, dpys, mode, fb, hw_ev) = {
                    let mut k = d.kms.lock();
                    let fb = k.fbs.get(&fb_id).cloned().ok_or(ENOENT)?;
                    let dpys: Vec<u32> = k.connectors.iter().filter(|c| c.connected).map(|c| c.dpy_handle).collect();
                    let cr = k.crtcs.iter_mut().find(|c| c.id == cid).ok_or(ENOENT)?;
                    if !cr.pending_flips.is_empty() { return Err(EBUSY) }
                    let hw_ev = cr.active && cr.fb_id != 0;
                    cr.fb_id = fb_id;
                    (cr.head, dpys, cr.cur_mode.clone(), fb, hw_ev)
                };
                let ev = if (flags & 1) != 0 { Some(ud) } else { None };
                self.apply_head_commit(cid, head, true, &dpys, mode.as_ref(), Some(&fb), None, None, 0, hw_ev, ev, false)?;
            }
            0xB1 => {} // DIRTYFB (no-op for hardware scanout)
            0xB2 => { // CREATE_DUMB
                let (h, w, bpp) = (g32(b, 0), g32(b, 4), g32(b, 8));
                if w == 0 || h == 0 || bpp == 0 || bpp > 32 { return Err(EINVAL) }
                let pitch = (w * bpp.div_ceil(8)).next_multiple_of(d.pitch_align.max(64));
                let size = (pitch as u64 * h as u64).next_multiple_of(4096);
                let mut params = [0u8; NVKMS_ALLOC_MEM_SIZE];
                let mut compressible: u8 = 0;
                p32(&mut params, NVKMS_ALLOC_MEM_LAYOUT, 1); // Pitch
                p32(&mut params, NVKMS_ALLOC_MEM_TYPE, 0);   // SCANOUT
                p64(&mut params, NVKMS_ALLOC_MEM_BYTES, size);
                params[NVKMS_ALLOC_MEM_NO_CACHE] = 1;
                params[NVKMS_ALLOC_MEM_VIDMEM] = d.has_vidmem as u8;
                unsafe {
                    *(params.as_mut_ptr().add(NVKMS_ALLOC_MEM_COMPR) as *mut *mut u8) = &mut compressible;
                }
                let alloc_mem: FnAllocMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_ALLOC_MEM);
                let is_vm: FnIsBoolMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_IS_VIDMEM);
                let mem = alloc_mem(d.p_dev, params.as_mut_ptr());
                if mem.is_null() { return Err(ENOMEM) }
                let g = Arc::new(NvGem {
                    id: NvGem::next_id(),
                    kind: GemKind::NvKms,
                    size: size as usize,
                    kapi_mem: mem,
                    is_vidmem: is_vm(mem) != 0,
                    vidmem_pa: AtomicU64::new(0),
                    sys_pages: SpinLock::new(Vec::new()),
                    owns_user_pins: false,
                    resv_fence: SpinLock::new(None),
                    semsurf: core::ptr::null_mut(),
                    semsurf_index: 0,
                    semsurf_cbs: SpinLock::new(Vec::new()),
                });
                p32(b, 16, self.add_gem(g));
                p32(b, 20, pitch);
                p64(b, 24, size);
            }
            0xB3 => { p64(b, 8, self.gem(g32(b, 0))?.id << 32); } // MAP_DUMB
            0xB4 | 0x09 => {
                // Drop Arc<NvGem> (unmapMemory/freeMemory KAPI) OUTSIDE self.handles SpinLock!
                let removed = self.handles.lock().remove(&g32(b, 0)).ok_or(EINVAL)?;
                drop(removed);
            }
            0xB5 => { // GETPLANERESOURCES
                let ids: Vec<u32> = d.kms.lock().planes.iter().map(|p| p.id).collect();
                put_ids(b, 0, 8, &ids)?;
            }
            0xB6 => { // GETPLANE
                let pid = g32(b, 0);
                let (crtc_id, fb_id, head) = {
                    let k = d.kms.lock();
                    let pl = k.planes.iter().find(|p| p.id == pid).ok_or(ENOENT)?;
                    (pl.crtc_id, pl.fb_id, pl.head)
                };
                p32(b, 4, crtc_id);
                p32(b, 8, fb_id);
                p32(b, 12, 1u32 << head);
                p32(b, 16, 0);
                put_ids(b, 24, 20, &[XR24, AR24, XB24, AB24, XB30, AB30])?;
            }
            0xB8 => { // ADDFB2 (with modifiers!)
                let flags = g32(b, 16);
                let has_mod = (flags & 2) != 0;
                let modifier = if has_mod { g64(b, 72) } else { 0 };
                let id = self.add_fb2(g32(b, 4), g32(b, 8), g32(b, 12), g32(b, 20), g32(b, 36), g32(b, 52), modifier, has_mod)?;
                p32(b, 0, id);
            }
            0xB9 => { // OBJ_GETPROPERTIES
                let props = self.obj_props(g32(b, 20))?;
                if g32(b, 16) as usize >= props.len() && !props.is_empty() {
                    let ids: Vec<u8> = props.iter().flat_map(|p| p.0.to_ne_bytes()).collect();
                    let vals: Vec<u8> = props.iter().flat_map(|p| p.1.to_ne_bytes()).collect();
                    uaccess::copy_to_user(g64(b, 0), &ids)?;
                    uaccess::copy_to_user(g64(b, 8), &vals)?;
                }
                p32(b, 16, props.len() as u32);
            }
            0xBC => { // MODE_ATOMIC
                if !self.is_master() { return Err(EACCES) }
                let flags = g32(b, 0);
                let count_objs = g32(b, 4) as usize;
                let objs_ptr = g64(b, 8);
                let cnts_ptr = g64(b, 16);
                let props_ptr = g64(b, 24);
                let vals_ptr = g64(b, 32);
                let user_data = g64(b, 48);
                let test_only = (flags & 0x100) != 0;
                let nonblock = (flags & 0x200) != 0;
                let allow_modeset = (flags & 0x400) != 0;
                let want_ev = if (flags & 1) != 0 { Some(user_data) } else { None };
                if count_objs > 64 { return Err(EINVAL) }

                let mut obj_ids = vec![0u8; count_objs * 4];
                let mut prop_cnts = vec![0u8; count_objs * 4];
                if count_objs > 0 {
                    uaccess::copy_from_user(&mut obj_ids, objs_ptr)?;
                    uaccess::copy_from_user(&mut prop_cnts, cnts_ptr)?;
                }
                let mut total_props = 0usize;
                for c in prop_cnts.chunks_exact(4) {
                    total_props += u32::from_ne_bytes(c.try_into().unwrap()) as usize;
                }
                if total_props > 512 { return Err(EINVAL) }
                let mut prop_ids = vec![0u8; total_props * 4];
                let mut prop_vals = vec![0u8; total_props * 8];
                if total_props > 0 {
                    uaccess::copy_from_user(&mut prop_ids, props_ptr)?;
                    uaccess::copy_from_user(&mut prop_vals, vals_ptr)?;
                }

                // Snapshot current KMS state into local scratch copies so BOTH TEST_ONLY and
                // real commits validate the exact proposed configuration against NVKMS, and
                // only commit state mutations to `d.kms` when `!test_only` and NVKMS accepts.
                let mut touched_heads: Vec<u32> = Vec::new();
                let mut in_fence: Option<Arc<DrmFence>> = None;
                let mut out_fence_ptrs: Vec<u64> = Vec::new();

                #[derive(Clone)]
                struct PropCrtc { id: u32, head: u32, active: bool, mode_blob_id: u32, cur_mode: Option<NvMode>, fb_id: u32 }
                #[derive(Clone)]
                struct PropPlane { id: u32, head: u32, plane_type: u64, crtc_id: u32, fb_id: u32, src_x: u64, src_y: u64, src_w: u64, src_h: u64, crtc_x: i32, crtc_y: i32, crtc_w: u32, crtc_h: u32 }
                #[derive(Clone)]
                struct PropConn { id: u32, dpy_handle: u32, connected: bool, crtc_id: u32 }

                let (orig_crtcs, orig_conns, mut prop_crtcs, mut prop_planes, mut prop_conns, fbs_snap, blobs_snap, all_modes) = {
                    let k = d.kms.lock();
                    let crtcs: Vec<PropCrtc> = k.crtcs.iter().map(|c| PropCrtc {
                        id: c.id, head: c.head, active: c.active, mode_blob_id: c.mode_blob_id,
                        cur_mode: c.cur_mode.clone(), fb_id: c.fb_id,
                    }).collect();
                    let planes: Vec<PropPlane> = k.planes.iter().map(|p| PropPlane {
                        id: p.id, head: p.head, plane_type: p.plane_type, crtc_id: p.crtc_id, fb_id: p.fb_id,
                        src_x: p.src_x, src_y: p.src_y, src_w: p.src_w, src_h: p.src_h,
                        crtc_x: p.crtc_x, crtc_y: p.crtc_y, crtc_w: p.crtc_w, crtc_h: p.crtc_h,
                    }).collect();
                    let conns: Vec<PropConn> = k.connectors.iter().map(|c| PropConn {
                        id: c.id, dpy_handle: c.dpy_handle, connected: c.connected, crtc_id: c.crtc_id,
                    }).collect();
                    let modes: Vec<NvMode> = k.connectors.iter().flat_map(|c| c.modes.iter().cloned()).collect();
                    (crtcs.clone(), conns.clone(), crtcs, planes, conns, k.fbs.clone(), k.blobs.clone(), modes)
                };

                let mut cursor = 0usize;
                for i in 0..count_objs {
                    let oid = u32::from_ne_bytes(obj_ids[i * 4..i * 4 + 4].try_into().unwrap());
                    let n = u32::from_ne_bytes(prop_cnts[i * 4..i * 4 + 4].try_into().unwrap()) as usize;
                    for j in 0..n {
                        let pid = u32::from_ne_bytes(prop_ids[(cursor + j) * 4..(cursor + j) * 4 + 4].try_into().unwrap());
                        let val = u64::from_ne_bytes(prop_vals[(cursor + j) * 8..(cursor + j) * 8 + 8].try_into().unwrap());
                        if let Some(cr) = prop_crtcs.iter_mut().find(|c| c.id == oid) {
                            let head = cr.head;
                            if !touched_heads.contains(&head) { touched_heads.push(head); }
                            match pid {
                                P_ACTIVE => cr.active = val != 0,
                                P_MODE_ID => {
                                    cr.mode_blob_id = val as u32;
                                    if val == 0 {
                                        cr.cur_mode = None;
                                    } else if let Some(blob) = blobs_snap.get(&(val as u32)) {
                                        if let Some(m) = match_drm_mode(&all_modes, blob) {
                                            cr.cur_mode = Some(m);
                                        }
                                    }
                                }
                                P_OUT_FENCE_PTR => {
                                    if val != 0 { out_fence_ptrs.push(val); }
                                }
                                _ => {}
                            }
                        } else if let Some(pl) = prop_planes.iter_mut().find(|p| p.id == oid) {
                            let head = pl.head;
                            if !touched_heads.contains(&head) { touched_heads.push(head); }
                            match pid {
                                P_FB_ID => {
                                    pl.fb_id = val as u32;
                                    if pl.plane_type == 1 {
                                        if let Some(cr) = prop_crtcs.iter_mut().find(|c| c.head == head) {
                                            cr.fb_id = val as u32;
                                        }
                                    }
                                }
                                P_CRTC_ID => pl.crtc_id = val as u32,
                                P_SRC_X => pl.src_x = val,
                                P_SRC_Y => pl.src_y = val,
                                P_SRC_W => pl.src_w = val,
                                P_SRC_H => pl.src_h = val,
                                P_CRTC_X => pl.crtc_x = val as i32,
                                P_CRTC_Y => pl.crtc_y = val as i32,
                                P_CRTC_W => pl.crtc_w = val as u32,
                                P_CRTC_H => pl.crtc_h = val as u32,
                                P_IN_FENCE_FD => {
                                    let fd = val as i32;
                                    if fd >= 0 { in_fence = SyncFile::from_fd(fd).ok(); }
                                }
                                _ => {}
                            }
                        } else if let Some(conn) = prop_conns.iter_mut().find(|c| c.id == oid) {
                            if pid == P_CRTC_ID {
                                let old_crtc = conn.crtc_id;
                                conn.crtc_id = val as u32;
                                for cid in [old_crtc, conn.crtc_id] {
                                    if let Some(cr) = prop_crtcs.iter().find(|c| c.id == cid) {
                                        if !touched_heads.contains(&cr.head) { touched_heads.push(cr.head); }
                                    }
                                }
                            }
                        }
                    }
                    cursor += n;
                }
                if touched_heads.is_empty() { touched_heads.push(0); }
                // Reject any attempt to attach an FB to a non-primary plane until overlay layers are wired.
                if prop_planes.iter().any(|p| p.plane_type != 1 && p.fb_id != 0) {
                    return Err(EINVAL);
                }
                if !test_only && nonblock {
                    let now = crate::time::now();
                    let mut timed_out: Vec<(u32, Weak<EventQ>, u64)> = Vec::new();
                    let mut busy = false;
                    {
                        let mut k = d.kms.lock();
                        for &head in &touched_heads {
                            if let Some(cr) = k.crtcs.iter_mut().find(|c| c.head == head) {
                                while let Some((_, _, ts)) = cr.pending_flips.front() {
                                    if now.saturating_sub(*ts) > 3_000_000_000 {
                                        if let Some((q, ud, _)) = cr.pending_flips.pop_front() {
                                            timed_out.push((cr.id, q, ud));
                                        }
                                    } else {
                                        break;
                                    }
                                }
                                if !cr.pending_flips.is_empty() { busy = true; }
                            }
                        }
                    }
                    for (cid, q_weak, ud) in timed_out {
                        crate::println!("nvidia-drm: flip event timeout on crtc {}, synthesizing completion", cid);
                        if let Some(q) = q_weak.upgrade() { push_flip_event(&q, cid, ud); }
                    }
                    if busy { return Err(EBUSY) }
                }
                for &head in &touched_heads {
                    let cr = prop_crtcs.iter().find(|c| c.head == head).ok_or(ENOENT)?;
                    let old_cr = orig_crtcs.iter().find(|c| c.head == head).ok_or(ENOENT)?;
                    let mut old_dpys: Vec<u32> = orig_conns.iter()
                        .filter(|c| c.connected && c.crtc_id == old_cr.id)
                        .map(|c| c.dpy_handle)
                        .collect();
                    if old_dpys.is_empty() && head == 0 && old_cr.active {
                        old_dpys = orig_conns.iter()
                            .filter(|c| c.connected && c.crtc_id == 0)
                            .map(|c| c.dpy_handle)
                            .collect();
                    }
                    let mut dpys: Vec<u32> = prop_conns.iter()
                        .filter(|c| c.connected && c.crtc_id == cr.id)
                        .map(|c| c.dpy_handle)
                        .collect();
                    if dpys.is_empty() && head == 0 && cr.active {
                        dpys = prop_conns.iter()
                            .filter(|c| c.connected && c.crtc_id == 0)
                            .map(|c| c.dpy_handle)
                            .collect();
                    }
                    // Skip untouched inactive heads (e.g. heads 1..3 initialized to inactive by wlroots)
                    if !old_cr.active && !cr.active {
                        continue;
                    }
                    let mut mode_flags = 0u8;
                    if cr.active != old_cr.active { mode_flags |= 1 << 0; }
                    if dpys != old_dpys || (allow_modeset && cr.active != old_cr.active) { mode_flags |= 1 << 1; }
                    if cr.mode_blob_id != old_cr.mode_blob_id || (allow_modeset && cr.active && !old_cr.active) { mode_flags |= 1 << 2; }
                    let hw_ev = old_cr.active && old_cr.fb_id != 0 && cr.active;
                    let fb = if cr.active { fbs_snap.get(&cr.fb_id).cloned() } else { None };
                    let rect = prop_planes.iter()
                        .find(|p| p.head == head && p.plane_type == 1)
                        .map(|p| (
                            (p.src_x >> 16) as u16,
                            (p.src_y >> 16) as u16,
                            (p.src_w >> 16) as u16,
                            (p.src_h >> 16) as u16,
                            p.crtc_x as i16,
                            p.crtc_y as i16,
                            p.crtc_w as u16,
                            p.crtc_h as u16,
                        ));
                    self.apply_head_commit(cr.id, head, cr.active, &dpys, cr.cur_mode.as_ref(), fb.as_ref(), rect, in_fence.clone(), mode_flags, hw_ev, want_ev, test_only)?;
                }
                if !test_only {
                    let mut k = d.kms.lock();
                    for pc in prop_crtcs {
                        if let Some(cr) = k.crtcs.iter_mut().find(|c| c.id == pc.id) {
                            cr.active = pc.active;
                            cr.mode_blob_id = pc.mode_blob_id;
                            cr.cur_mode = pc.cur_mode;
                            cr.fb_id = pc.fb_id;
                        }
                    }
                    for pp in prop_planes {
                        if let Some(pl) = k.planes.iter_mut().find(|p| p.id == pp.id) {
                            pl.crtc_id = pp.crtc_id;
                            pl.fb_id = pp.fb_id;
                            pl.src_x = pp.src_x; pl.src_y = pp.src_y; pl.src_w = pp.src_w; pl.src_h = pp.src_h;
                            pl.crtc_x = pp.crtc_x; pl.crtc_y = pp.crtc_y; pl.crtc_w = pp.crtc_w; pl.crtc_h = pp.crtc_h;
                        }
                    }
                    for pconn in prop_conns {
                        if let Some(c) = k.connectors.iter_mut().find(|c| c.id == pconn.id) {
                            c.crtc_id = pconn.crtc_id;
                        }
                    }
                    drop(k);
                    for uptr in out_fence_ptrs {
                        let _ = uaccess::copy_to_user(uptr, &(-1i32).to_ne_bytes());
                    }
                }
            }
            0xBD => { // CREATEPROPBLOB
                let len = g32(b, 8) as usize;
                if len == 0 || len > 65536 { return Err(EINVAL) }
                let mut data = vec![0u8; len];
                uaccess::copy_from_user(&mut data, g64(b, 0))?;
                let mut k = d.kms.lock();
                k.next_id += 1;
                let id = k.next_id;
                k.blobs.insert(id, data);
                p32(b, 12, id);
            }
            0xBE => { d.kms.lock().blobs.remove(&g32(b, 0)).ok_or(ENOENT)?; }
            _ => return Err(EINVAL),
        }
        Ok(0)
    }
}

impl Drop for NvDrmFile {
    fn drop(&mut self) {
        let d = Self::dev();
        // Always clean up this file's owned FBs and auth magics even if DROP_MASTER
        // already cleared `d.master`. Drop Arc<NvFb> and release NVKMS ownership
        // OUTSIDE `d.kms` SpinLock!
        let mut removed_fbs: Vec<Arc<NvFb>> = Vec::new();
        {
            let mut k = d.kms.lock();
            let rm_ids: Vec<u32> = k.fbs.iter().filter(|(_, f)| f.owner == self.ino).map(|(&id, _)| id).collect();
            for id in rm_ids {
                if let Some(fb) = k.fbs.remove(&id) { removed_fbs.push(fb); }
            }
            k.magics.retain(|_, &mut i| i != self.ino);
        }
        drop(removed_fbs);
        if !self.is_render && d.master.compare_exchange(self.ino, 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            if d.has_ownership.swap(false, Ordering::AcqRel) {
                let rel: FnRelOwn = d.kapi.fn_ptr(NVKMS_KAPI_FN_RELEASE_OWNERSHIP);
                rel(d.p_dev);
            }
        }
    }
}

impl Inode for NvDrmFile {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        if buf.len() < 32 { return Err(EINVAL) }
        let nb = file.map(|f| f.nonblock()).unwrap_or(false);
        let evs: Vec<[u8; 32]> = wait_until(&[&self.ev.wq], None, || {
            let mut q = self.ev.q.lock();
            if q.is_empty() { return if nb { Some(Err(EAGAIN)) } else { None } }
            let n = (buf.len() / 32).min(q.len());
            Some(Ok(q.drain(..n).collect()))
        })??;
        for (i, e) in evs.iter().enumerate() { buf.put(i * 32, e)?; }
        Ok(evs.len() * 32)
    }
    fn poll(&self, _f: &File) -> u32 { if self.ev.q.lock().is_empty() { 0 } else { POLLIN | POLLRDNORM } }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.ev.wq) }
    fn mmap_object(&self, off: u64, len: u64, _prot: u32) -> Option<KResult<Arc<dyn Inode>>> {
        let gem = self.handles.lock().values().find(|g| g.id == (off >> 32)).cloned();
        Some(match gem {
            Some(g) if (off & 0xffff_ffff) + len <= g.size as u64 => {
                // Pre-map vidmem BAR1 / sysmem pages here (in syscall context with IRQs enabled)
                // instead of inside page fault handlers.
                let dev = Self::dev();
                if g.is_vidmem {
                    let _ = g.ensure_vidmem_pa(dev);
                } else {
                    let _ = g.ensure_sys_pages(dev);
                }
                Ok(Arc::new(NvGemMap { base_pgoff: g.id << 20, gem: g, ino: self.ino }) as Arc<dyn Inode>)
            }
            _ => Err(EINVAL),
        })
    }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(ENXIO) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if (cmd >> 8) & 0xff != b'd' as u32 { return Err(ENOTTY) }
        let (nr, size, dir) = (cmd & 0xff, ((cmd >> 16) & 0x3fff) as usize, cmd >> 30);
        let mut stack_buf = [0u8; 128];
        let mut heap_buf = Vec::new();
        let b: &mut [u8] = if size <= 128 {
            &mut stack_buf[..size.max(128)]
        } else {
            heap_buf.resize(size, 0);
            &mut heap_buf
        };
        if (dir & 1) != 0 && size > 0 { uaccess::copy_from_user(&mut b[..size], arg)?; }
        let d = Self::dev();
        let r = match nr {
            0x00 => { // VERSION: "nvidia-drm" 0.0.0
                p32(b, 0, 0); p32(b, 4, 0); p32(b, 8, 0);
                for (lo, po, s) in [(16, 24, "nvidia-drm"), (32, 40, "20160202"), (48, 56, "NVIDIA DRM driver")] {
                    let n = (g64(b, lo) as usize).min(s.len());
                    if n > 0 && g64(b, po) != 0 { uaccess::copy_to_user(g64(b, po), &s.as_bytes()[..n])?; }
                    p64(b, lo, s.len() as u64);
                }
                Ok(0)
            }
            0x01 => { // GET_UNIQUE
                let u = format!("pci:{}", d.pci_bdf);
                let n = (g64(b, 0) as usize).min(u.len());
                if n > 0 && g64(b, 8) != 0 { uaccess::copy_to_user(g64(b, 8), &u.as_bytes()[..n])?; }
                p64(b, 0, u.len() as u64);
                Ok(0)
            }
            0x02 => { // GET_MAGIC
                let mut k = d.kms.lock();
                let m = k.magics.iter().find(|(_, i)| **i == self.ino).map(|(&m, _)| m).unwrap_or_else(|| {
                    let m = k.magics.keys().next_back().copied().unwrap_or(0) + 1;
                    k.magics.insert(m, self.ino);
                    m
                });
                p32(b, 0, m);
                Ok(0)
            }
            0x11 => { // AUTH_MAGIC
                if !self.is_master() { return Err(EACCES) }
                let m = g32(b, 0);
                if m == 0 || !d.kms.lock().magics.contains_key(&m) { return Err(EINVAL) }
                Ok(0)
            }
            0x0c => { // GET_CAP
                let v = match g64(b, 0) {
                    1 => 1,      // DUMB_BUFFER
                    3 => 24,     // DUMB_PREFERRED_DEPTH
                    4 => 1,      // DUMB_PREFER_SHADOW
                    5 => 3,      // PRIME: import | export
                    6 => 1,      // TIMESTAMP_MONOTONIC
                    7 => 1,      // ASYNC_PAGE_FLIP
                    8 | 9 => 256,// CURSOR_WIDTH/HEIGHT
                    0x10 => 1,   // ADDFB2_MODIFIERS
                    0x12 => 1,   // CRTC_IN_VBLANK_EVENT
                    0x13 => 1,   // SYNCOBJ
                    0x14 => 1,   // SYNCOBJ_TIMELINE
                    _ => 0,
                };
                p64(b, 8, v);
                Ok(0)
            }
            0x0d => { // SET_CLIENT_CAP
                let val = g64(b, 8) != 0;
                match g64(b, 0) {
                    1 => { self.stereo_cap.store(val, Ordering::Relaxed); Ok(0) }
                    2 => { self.univ_planes_cap.store(val, Ordering::Relaxed); Ok(0) }
                    3 => { self.atomic_cap.store(val, Ordering::Relaxed); self.univ_planes_cap.store(true, Ordering::Relaxed); Ok(0) }
                    _ => Err(EINVAL),
                }
            }
            0x1e => { // SET_MASTER
                if self.is_render { return Err(EACCES) }
                let ok = d.master.compare_exchange(0, self.ino, Ordering::AcqRel, Ordering::Acquire)
                    .map(|_| ()).or_else(|m| if m == self.ino { Ok(()) } else { Err(EBUSY) });
                if ok.is_ok() { self.ensure_ownership(); }
                ok.map(|_| 0)
            }
            0x1f => { // DROP_MASTER
                if self.is_render { return Err(EACCES) }
                d.master.compare_exchange(self.ino, 0, Ordering::AcqRel, Ordering::Acquire).map_err(|_| EINVAL)?;
                if d.has_ownership.swap(false, Ordering::AcqRel) {
                    let rel: FnRelOwn = d.kapi.fn_ptr(NVKMS_KAPI_FN_RELEASE_OWNERSHIP);
                    rel(d.p_dev);
                }
                Ok(0)
            }
            0x2d => { // PRIME_HANDLE_TO_FD
                let gem = self.gem(g32(b, 0))?;
                let flags = g32(b, 4);
                // Pre-map vidmem BAR1 / sysmem pages in syscall context so mmap(dmabuf_fd)
                // never invokes NVKMS KAPI inside a page fault handler under mm.inner.
                if gem.is_vidmem {
                    let _ = gem.ensure_vidmem_pa(d);
                } else {
                    let _ = gem.ensure_sys_pages(d);
                }
                let fd = SharedDmaBuf::create_fd(gem, (flags & fs::O_CLOEXEC) != 0)?;
                p32(b, 8, fd as u32);
                Ok(0)
            }
            0x2e => { // PRIME_FD_TO_HANDLE: share the exact Arc<NvGem> (preserving live kapi_mem + fences!)
                let f = crate::syscall::fs::file(g32(b, 8) as i32)?;
                let dmabuf = f.inode.as_any().downcast_ref::<SharedDmaBuf>().ok_or(EINVAL)?;
                let gem = dmabuf.ops.clone().as_any_arc().downcast::<NvGem>().map_err(|_| EINVAL)?;
                let h = self.add_gem(gem);
                p32(b, 0, h);
                Ok(0)
            }
            0x40..=0x5f => self.nvidia_ioctl(nr, b),
            0xBF..=0xC5 | 0xCA..=0xCD => self.syncobjs.ioctl(nr, b),
            0xC6..=0xC9 | 0xCF => Err(EOPNOTSUPP), // MODE_*_LEASE / SYNCOBJ_EVENTFD
            _ => self.mode_ioctl(nr, b),
        };
        r?;
        if (dir & 2) != 0 && size > 0 { uaccess::copy_to_user(arg, &b[..size])?; }
        Ok(0)
    }
    fn as_any(&self) -> &dyn Any { self }
}

fn open_nv_drm(rdev: u64, is_render: bool) -> KResult<Arc<dyn Inode>> {
    let Some(d) = NV_DRM_DEV.try_get() else { return Err(ENXIO) };
    let ino = fs::alloc_ino();
    let f = Arc::new(NvDrmFile {
        ino,
        rdev,
        is_render,
        unique_id: next_drm_file_id(),
        stereo_cap: AtomicBool::new(false),
        univ_planes_cap: AtomicBool::new(false),
        atomic_cap: AtomicBool::new(false),
        handles: SpinLock::new(BTreeMap::new()),
        next_handle: AtomicU32::new(1),
        ev: Arc::new(EventQ { q: SpinLock::new(VecDeque::new()), wq: WaitQueue::new() }),
        syncobjs: SyncObjTable::new(),
    });
    if !is_render {
        if d.master.compare_exchange(0, ino, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            f.ensure_ownership();
        }
    }
    Ok(f)
}

fn open_nv_card(rdev: u64) -> KResult<Arc<dyn Inode>> { open_nv_drm(rdev, false) }
fn open_nv_render(rdev: u64) -> KResult<Arc<dyn Inode>> { open_nv_drm(rdev, true) }

// ============================================================================
// Initialization: attach `nvidia-drm` to GPU 0 via `NvKmsKapi`
// ============================================================================

pub fn init() {
    let Some(kapi) = modeset::kapi() else { return };
    let Some(gpu) = dev::gpu_by_index(0) else { return };
    let gid = dev::gpu_id(gpu);
    let bdf = format!("0000:{:02x}:{:02x}.{}", gpu.pci_bus, gpu.pci_dev, gpu.pci_func);

    let mut alloc_p = [0u8; NVKMS_ALLOC_DEV_SIZE];
    p32(&mut alloc_p, NVKMS_ALLOC_DEV_GPU_ID, gid);
    unsafe {
        *(alloc_p.as_mut_ptr().add(NVKMS_ALLOC_DEV_CB) as *mut extern "C" fn(*const u8)) = nvkms_event_callback;
    }
    let alloc_dev: FnAllocDev = kapi.fn_ptr(NVKMS_KAPI_FN_ALLOC_DEV);
    let p_dev = alloc_dev(alloc_p.as_ptr());
    if p_dev.is_null() {
        crate::println!("nvidia-drm: {}: allocateDevice(gpu_id={:#x}) FAILED", bdf, gid);
        return;
    }

    let mut res = vec![0u8; NVKMS_DEV_RES_SIZE];
    let get_res: FnGetRes = kapi.fn_ptr(NVKMS_KAPI_FN_GET_DEV_RES);
    if get_res(p_dev, res.as_mut_ptr()) == 0 {
        let free_dev: FnFreeDev = kapi.fn_ptr(NVKMS_KAPI_FN_FREE_DEV);
        free_dev(p_dev);
        crate::println!("nvidia-drm: {}: getDeviceResourcesInfo FAILED", bdf);
        return;
    }

    let num_heads = g32(&res, NVKMS_DEV_RES_NUM_HEADS).clamp(1, 4);
    let min_w = g32(&res, NVKMS_DEV_RES_MIN_W);
    let max_w = g32(&res, NVKMS_DEV_RES_MAX_W);
    let min_h = g32(&res, NVKMS_DEV_RES_MIN_H);
    let max_h = g32(&res, NVKMS_DEV_RES_MAX_H);
    let pitch_align = g32(&res, NVKMS_DEV_RES_PITCH_ALIGN).max(64);
    let has_vidmem = g32(&res, NVKMS_DEV_RES_HAS_VIDMEM) != 0;
    let num_disp_sems = g32(&res, NVKMS_DEV_RES_NUM_DISP_SEMS);
    let generic_page_kind = res[NVKMS_DEV_RES_PAGE_KIND];
    let semsurf_stride = g64(&res, NVKMS_DEV_RES_SEMSURF_STRIDE);

    // Declare event interest: DPY_CHANGED(1) | DYNAMIC_DPY_CONNECTED(2) | FLIP_OCCURRED(32)
    let decl_ev: FnDeclareEv = kapi.fn_ptr(NVKMS_KAPI_FN_DECLARE_EVENT);
    let _ = decl_ev(p_dev, (1 << 0) | (1 << 1) | (1 << 5));

    let mut next_id = 30u32;
    let mut blobs = BTreeMap::new();
    next_id += 1;
    let in_formats_blob_id = next_id;
    blobs.insert(in_formats_blob_id, build_in_formats_blob(generic_page_kind));

    // Create CRTCs and Primary planes per head (expose only primary layer 0
    // until overlay layers are wired in apply_head_commit, so wlroots/libliftoff
    // never schedules surfaces onto an unprogrammed overlay layer).
    let mut crtcs = Vec::new();
    let mut planes = Vec::new();
    for h in 0..num_heads {
        next_id += 1;
        let crtc_id = next_id;
        next_id += 1;
        let primary_plane_id = next_id;
        planes.push(NvPlane {
            id: primary_plane_id, head: h, layer: 0,
            plane_type: 1,
            crtc_id: 0, fb_id: 0,
            src_x: 0, src_y: 0, src_w: 0, src_h: 0,
            crtc_x: 0, crtc_y: 0, crtc_w: 0, crtc_h: 0,
        });
        crtcs.push(NvCrtc {
            id: crtc_id, head: h, primary_plane_id,
            active: false, mode_blob_id: 0, cur_mode: None, fb_id: 0,
            pending_flips: VecDeque::new(),
        });
    }

    // Enumerate displays, connectors, EDIDs, and real hardware display modes!
    let get_dpys: FnGetDpys = kapi.fn_ptr(NVKMS_KAPI_FN_GET_DISPLAYS);
    let get_static: FnGetStaticDpy = kapi.fn_ptr(NVKMS_KAPI_FN_GET_STATIC_DPY);
    let get_conn: FnGetConn = kapi.fn_ptr(NVKMS_KAPI_FN_GET_CONN_INFO);
    let get_dyn: FnGetDynDpy = kapi.fn_ptr(NVKMS_KAPI_FN_GET_DYN_DPY);
    let get_mode: FnGetDpyMode = kapi.fn_ptr(NVKMS_KAPI_FN_GET_DPY_MODE);

    let mut dpy_count: u32 = 16;
    let mut dpy_handles = [0u32; 16];
    let _ = get_dpys(p_dev, &mut dpy_count, dpy_handles.as_mut_ptr());
    let ndpys = (dpy_count as usize).min(16);

    let mut connectors = Vec::new();
    let mut type_counts: BTreeMap<u32, u32> = BTreeMap::new();
    for i in 0..ndpys {
        let dpy = dpy_handles[i];
        let mut sinfo = vec![0u8; NVKMS_STATIC_DPY_SIZE];
        if get_static(p_dev, dpy, sinfo.as_mut_ptr()) == 0 { continue }
        let conn_h = g32(&sinfo, NVKMS_STATIC_DPY_CONN);
        let head_mask = g32(&sinfo, NVKMS_STATIC_DPY_HEADMASK);

        let mut cinfo = vec![0u8; NVKMS_CONN_INFO_SIZE];
        let mut drm_conn_type = 11u32; // HDMI-A default
        if get_conn(p_dev, conn_h, cinfo.as_mut_ptr()) != 0 {
            // NvKmsConnectorType (nvkms-api-types.h): DP=0->10, VGA=1->1, DVI-I=2->2, DVI-D=3->3, LVDS=5->7, HDMI=6->11, USBC=7->10
            drm_conn_type = match g32(&cinfo, NVKMS_CONN_INFO_TYPE) {
                0 | 7 => 10, // DisplayPort / USB-C DP
                1 => 1,      // VGA
                2 => 2,      // DVI-I
                3 => 3,      // DVI-D
                5 => 7,      // LVDS
                6 => 11,     // HDMI-A
                _ => 11,
            };
        }
        let type_id = {
            let cnt = type_counts.entry(drm_conn_type).or_insert(0);
            *cnt += 1;
            *cnt
        };

        let mut dyn_p = vec![0u8; NVKMS_DYN_DPY_SIZE];
        p32(&mut dyn_p, NVKMS_DYN_DPY_HANDLE, dpy);
        let connected = get_dyn(p_dev, dyn_p.as_mut_ptr()) != 0 && g32(&dyn_p, NVKMS_DYN_DPY_CONNECTED) != 0;
        let mut edid_blob_id = 0u32;
        let mut edid_mm = (0u32, 0u32);
        let mut modes = Vec::new();
        if connected {
            let edid_len = u16::from_ne_bytes([dyn_p[NVKMS_DYN_DPY_EDID_SIZE], dyn_p[NVKMS_DYN_DPY_EDID_SIZE + 1]]) as usize;
            if edid_len > 0 && edid_len <= 2048 {
                let edid_bytes = &dyn_p[NVKMS_DYN_DPY_EDID_BUF..NVKMS_DYN_DPY_EDID_BUF + edid_len];
                if edid_len >= 23 && edid_bytes[21] > 0 && edid_bytes[22] > 0 {
                    // Standard EDID 1.3/1.4 Basic Display Parameters: max H/V image size in cm -> mm.
                    edid_mm = (edid_bytes[21] as u32 * 10, edid_bytes[22] as u32 * 10);
                }
                next_id += 1;
                edid_blob_id = next_id;
                blobs.insert(edid_blob_id, edid_bytes.to_vec());
            }
            // Enumerate all candidate modes without an arbitrary 128-entry cap (mirrors nvidia-drm-connector.c)
            let mut midx = 0u32;
            loop {
                let mut raw_m = [0u8; NVKMS_DPY_MODE_SIZE];
                let mut valid = 0u8;
                let mut pref = 0u8;
                let rc = get_mode(p_dev, dpy, midx, raw_m.as_mut_ptr(), &mut valid, &mut pref);
                if rc <= 0 { break }
                if valid != 0 {
                    modes.push(kapi_mode_to_drm(&raw_m, pref != 0));
                }
                midx += 1;
                if midx >= 4096 { break }
            }
            // Sort by native pixel area descending first so DisplayID 2.0 modes >4095px wide
            // (e.g. 7680x2160@120Hz) are not overshadowed by legacy EDID 1.4 half-res DTDs
            // (e.g. 3840x1080@60Hz). At equal max resolution, prefer crisp <=120Hz over >120Hz
            // (avoids 240Hz overdrive ghosting), then highest refresh rate.
            modes.sort_by(|a, b| {
                ((b.w as u64) * (b.h as u64)).cmp(&((a.w as u64) * (a.h as u64)))
                    .then_with(|| (b.hz <= 125).cmp(&(a.hz <= 125)))
                    .then_with(|| b.hz.cmp(&a.hz))
                    .then_with(|| b.preferred.cmp(&a.preferred))
            });
            // Mark the top native mode as DRM_MODE_TYPE_PREFERRED (1 << 3) so compositors
            // (Sway/wlroots) default straight to native resolution instead of legacy half-res DTDs.
            if !modes.is_empty() {
                for (idx, m) in modes.iter_mut().enumerate() {
                    let is_top = idx == 0;
                    m.preferred = is_top;
                    let ty = (1u32 << 6) | if is_top { 1 << 3 } else { 0 };
                    p32(&mut m.drm_mode, 32, ty);
                }
            }
            let (width_mm, height_mm) = modes.iter()
                .find(|m| m.width_mm > 0 && m.height_mm > 0)
                .map(|m| (m.width_mm, m.height_mm))
                .unwrap_or(edid_mm);
            if let Some(m0) = modes.first() {
                crate::println!("nvidia-drm: {}: dpy {:#x} CONNECTED ({} modes, top {}x{}@{}Hz pref={} phys={}x{}mm)", bdf, dpy, modes.len(), m0.w, m0.h, m0.hz, m0.preferred, width_mm, height_mm);
            }
            next_id += 1;
            let enc_id = next_id;
            next_id += 1;
            let conn_id = next_id;
            connectors.push(NvConnector {
                id: conn_id,
                encoder_id: enc_id,
                dpy_handle: dpy,
                conn_type: drm_conn_type,
                conn_type_id: type_id,
                head_mask,
                connected,
                edid_blob_id,
                width_mm,
                height_mm,
                modes,
                crtc_id: 0,
                dpms: 0,
            });
            continue;
        }
        next_id += 1;
        let enc_id = next_id;
        next_id += 1;
        let conn_id = next_id;
        connectors.push(NvConnector {
            id: conn_id,
            encoder_id: enc_id,
            dpy_handle: dpy,
            conn_type: drm_conn_type,
            conn_type_id: type_id,
            head_mask,
            connected,
            edid_blob_id,
            width_mm: 0,
            height_mm: 0,
            modes,
            crtc_id: 0,
            dpms: 0,
        });
    }

    let any_connected = connectors.iter().any(|c| c.connected);
    NV_DRM_DEV.set(NvDrmDev {
        gpu_id: gid,
        pci_bdf: bdf.clone(),
        kapi,
        p_dev,
        num_heads,
        min_w, max_w, min_h, max_h,
        pitch_align,
        has_vidmem,
        num_disp_sems,
        generic_page_kind,
        semsurf_stride,
        master: AtomicU64::new(0),
        has_ownership: AtomicBool::new(false),
        kms: SpinLock::new(NvKmsState {
            crtcs, planes, connectors,
            fbs: BTreeMap::new(), blobs,
            next_id, in_formats_blob_id,
            magics: BTreeMap::new(),
            next_disp_sem: 0,
        }),
    });

    // Register BOTH /dev/dri/card0 (taking over from simpledrm) AND /dev/dri/renderD128!
    drm::register_minor(0, open_nv_card, Some(&bdf));
    drm::register_minor(128, open_nv_render, Some(&bdf));
    if any_connected {
        // Power down any idle secondary Intel/AMD iGPU (e.g. UEFI GOP 1 on UHD 770) via
        // standard PCI PM D3hot so its stale boot sync signal drops and dual-cable monitors
        // with Auto Source Switch automatically flip to the active NVIDIA display output.
        for pci in crate::pci::devices() {
            if (pci.class >> 16) == 0x03 && (pci.vendor == 0x8086 || pci.vendor == 0x1002) {
                if let Some(pm) = pci.cap(0x01) {
                    let cmd = pci.r16(0x04);
                    pci.w16(0x04, cmd & !0x0007); // disable IO/Mem/BusMaster
                    let pmcsr = pci.r16(pm + 4);
                    pci.w16(pm + 4, (pmcsr & !0x0003) | 0x0003); // D3hot
                    crate::println!(
                        "nvidia-drm: suspended idle secondary iGPU {} ({:04x}:{:04x}) to D3hot",
                        pci.name(), pci.vendor, pci.device
                    );
                }
            }
        }
    }
    crate::println!(
        "nvidia-drm: /dev/dri/card0 + /dev/dri/renderD128 READY on {} ({} heads, vidmem={}, semsurf_stride={})",
        bdf, num_heads, has_vidmem, semsurf_stride
    );
}
