//! `"nvidia-drm"` KMS + Atomic + GEM + `dma-buf` + `syncobj` driver over
//! NVIDIA's `nv-modeset-kernel.o` (`NvKmsKapiFunctionsTable`), exposing
//! `/dev/dri/card0` (minor 0) and `/dev/dri/renderD128` (minor 128) for full
//! RTX 5090 hardware-accelerated Wayland (`wlroots`/Sway), GBM (`nvidia-drm_gbm`),
//! EGL (`libEGL_nvidia`), Vulkan (`nvidia_icd.json`), and Chromium/Helium!
mod gem;
mod ioctl;
use gem::{NvGem, SemCbToken};
use ioctl::NvDrmFile;
use alloc::{
    collections::{BTreeMap, VecDeque},
    format,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    ffi::c_void,
    sync::atomic::{AtomicBool, Ordering},
};
use crate::{
    drm::{self, *},
    drm_sync::{next_drm_file_id, SyncObjTable},
    errno::*,
    fs::{self, Inode},
    sync::{Once, SpinLock},
};
use super::{
    dev,
    layout::*,
    modeset::{self, KapiTable},
};

fn fourcc_to_nvkms(fmt: u32) -> Option<u32> {
    Some(match fmt {
        AR24 => NVKMS_FORMAT_A8R8G8B8,
        XR24 => NVKMS_FORMAT_X8R8G8B8,
        AB30 => NVKMS_FORMAT_A2B10G10R10,
        XB30 => NVKMS_FORMAT_X2B10G10R10,
        AB24 => NVKMS_FORMAT_A8B8G8R8,
        XB24 => NVKMS_FORMAT_X8B8G8R8,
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
type FnFbDisabled = extern "C" fn(*mut c_void);

// ============================================================================
// GEM Objects (NVKMS vidmem/sysmem, UserMemory, SemSurf Fence Context)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum GemKind {
    NvKms,
    UserMemory,
    SemSurfFenceCtx,
}

#[derive(Clone)]
struct NvMode {
    raw_kapi: [u8; NVKMS_DPY_MODE_SIZE],
    drm_mode: [u8; MODE_INFO_SIZE],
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
    active: bool,
    mode_blob_id: u32,
    cur_mode: Option<NvMode>,
    fb_id: u32,
    /// Actual hardware scanout state currently programmed into NVKMS (including
    /// `fbdev` handoff), enabling zero-blank `fastset` page-flip transitions
    /// when a Wayland compositor commits the exact same display + mode.
    hw_active: bool,
    hw_dpys: Vec<u32>,
    hw_mode: Option<NvMode>,
    hw_has_fb: bool,
    /// Pending hardware flip completions: `(event_queue, user_data, submitted_ns)`.
    pending_flips: VecDeque<(Weak<EventQ>, u64, u64)>,
}

struct NvPlane {
    id: u32,
    head: u32,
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

struct NvKmsState {
    crtcs: Vec<NvCrtc>,
    planes: Vec<NvPlane>,
    connectors: Vec<NvConnector>,
    fbs: BTreeMap<u32, Arc<NvFb>>,
    blobs: BTreeMap<u32, Vec<u8>>,
    next_id: u32,
    in_formats_blob_id: u32,
}

struct FbdevState {
    dpy: u32,
    mode: NvMode,
    _mem: *mut c_void,
    surface: *mut c_void,
    va: u64,
    w: u32,
    h: u32,
    pitch: u32,
}
unsafe impl Send for FbdevState {}
unsafe impl Sync for FbdevState {}

struct NvDrmDev {
    gpu_id: u32,
    pci_bdf: String,
    kapi: &'static KapiTable,
    p_dev: *mut c_void,
    min_w: u32, max_w: u32,
    min_h: u32, max_h: u32,
    pitch_align: u32,
    has_vidmem: bool,
    generic_page_kind: u8,
    semsurf_stride: u64,
    auth: Auth,
    has_ownership: AtomicBool,
    fbdev: Option<FbdevState>,
    kms: SpinLock<NvKmsState>,
}
unsafe impl Send for NvDrmDev {}
unsafe impl Sync for NvDrmDev {}

impl NvDrmDev {
    /// Make NVKMS hand the display to this client (`grabOwnership`) and stop
    /// its own framebuffer console, once.
    fn grab_ownership(&self) {
        // Never call NVKMS KAPI while holding an IRQ-disabling SpinLock!
        if self.has_ownership.load(Ordering::Acquire) { return }
        let grab: FnGrabOwn = self.kapi.fn_ptr(NVKMS_KAPI_FN_GRAB_OWNERSHIP);
        let fb_dis: FnFbDisabled = self.kapi.fn_ptr(NVKMS_KAPI_FN_FB_DISABLED);
        if grab(self.p_dev) != 0 && !self.has_ownership.swap(true, Ordering::AcqRel) {
            fb_dis(self.p_dev);
        }
    }
    /// Give the display back to NVKMS (`releaseOwnership`) if we hold it and
    /// are not driving an active `fbdev` console (mirrors Linux `nvidia-drm-drv.c`).
    fn release_ownership(&self) {
        if self.fbdev.is_some() { return }
        if self.has_ownership.swap(false, Ordering::AcqRel) {
            let rel: FnRelOwn = self.kapi.fn_ptr(NVKMS_KAPI_FN_RELEASE_OWNERSHIP);
            rel(self.p_dev);
        }
    }
    /// Apply the clean `fbdev` console scanout surface on head 0.
    fn present_fbdev(&self) -> bool {
        let Some(fb) = self.fbdev.as_ref() else { return false };
        self.grab_ownership();
        let can_fastset = {
            let k = self.kms.lock();
            k.crtcs.iter().find(|c| c.head == 0).map(|c| {
                c.hw_active
                    && c.hw_dpys.as_slice() == [fb.dpy]
                    && c.hw_mode.as_ref().map(|m| m.raw_kapi == fb.mode.raw_kapi).unwrap_or(false)
            }).unwrap_or(false)
        };
        let submit = |mode_flags: u16| -> (bool, u32) {
            let mut req = vec![0u8; NVKMS_REQ_CFG_SIZE];
            let mut reply = vec![0u8; NVKMS_REPLY_CFG_SIZE];
            NVKMS_REQ_CFG_HEADS_MASK.set(&mut req, 1u32);
            let hc = &mut req[NVKMS_REQ_CFG_HEADS..][..NVKMS_HEAD_CFG_SIZE];
            NVKMS_HEAD_OLUT_SCALE.set(hc, NVKMS_OLUT_FP_NORM_SCALE_DEFAULT);
            NVKMS_HEAD_COLOR_FMT.set(hc, NV_KMS_REQUESTED_COLOR_FORMAT_UNKNOWN);
            NVKMS_HEAD_ACTIVE.set(hc, 1);
            NVKMS_HEAD_NUM_DPY.set(hc, 1);
            NVKMS_HEAD_DPY0.set(hc, fb.dpy);
            hc[NVKMS_HEAD_MODE..NVKMS_HEAD_MODE + NVKMS_DPY_MODE_SIZE].copy_from_slice(&fb.mode.raw_kapi);
            NVKMS_HEAD_CFG_FLAGS.set(hc, mode_flags);
            let lc = &mut hc[NVKMS_HEAD_LAYER0..];
            NVKMS_LAYER_CSC_M00.set(lc, 0x0001_0000);
            NVKMS_LAYER_CSC_M11.set(lc, 0x0001_0000);
            NVKMS_LAYER_CSC_M22.set(lc, 0x0001_0000);
            NVKMS_LAYER_SURFACE.set(lc, fb.surface);
            NVKMS_LAYER_MIN_PRESENT.set(lc, 1);
            NVKMS_LAYER_TEARING.set(lc, 0);
            NVKMS_LAYER_SRCX.set(lc, 0);
            NVKMS_LAYER_SRCY.set(lc, 0);
            NVKMS_LAYER_SRCW.set(lc, fb.w as u16);
            NVKMS_LAYER_SRCH.set(lc, fb.h as u16);
            NVKMS_LAYER_DSTX.set(lc, 0);
            NVKMS_LAYER_DSTY.set(lc, 0);
            NVKMS_LAYER_DSTW.set(lc, fb.w as u16);
            NVKMS_LAYER_DSTH.set(lc, fb.h as u16);
            NVKMS_LAYER_FLAGS.set(
                lc,
                NVKMS_LAYER_FLAG_SURFACE_CHANGED
                    | NVKMS_LAYER_FLAG_SRC_XY_CHANGED
                    | NVKMS_LAYER_FLAG_SRC_WH_CHANGED
                    | NVKMS_LAYER_FLAG_DST_XY_CHANGED
                    | NVKMS_LAYER_FLAG_DST_WH_CHANGED,
            );
            unsafe { core::arch::asm!("sfence") };
            let apply: FnApplyCfg = self.kapi.fn_ptr(NVKMS_KAPI_FN_APPLY_MODESET);
            let ok = apply(self.p_dev, req.as_ptr(), reply.as_mut_ptr(), 1) != 0;
            (ok, NVKMS_REPLY_FLIP_RESULT.get(&reply))
        };
        let full_flags = NVKMS_HEAD_FLAG_ACTIVE_CHANGED | NVKMS_HEAD_FLAG_DISPLAYS_CHANGED | NVKMS_HEAD_FLAG_MODE_CHANGED;
        let (mut ok, mut flip_res) = submit(if can_fastset { 0 } else { full_flags });
        if !ok && can_fastset {
            (ok, flip_res) = submit(full_flags);
        }
        if ok {
            let mut k = self.kms.lock();
            if let Some(cr) = k.crtcs.iter_mut().find(|c| c.head == 0) {
                cr.hw_active = true;
                cr.hw_dpys.clear();
                cr.hw_dpys.push(fb.dpy);
                cr.hw_mode = Some(fb.mode.clone());
                cr.hw_has_fb = true;
            }
        } else {
            crate::println!(
                "nvidia-drm: fbdev modeset FAILED dpy={:#x} mode={}x{}@{}Hz flipResult={}",
                fb.dpy, fb.w, fb.h, fb.mode.hz, flip_res
            );
        }
        ok
    }
    /// Restore the `fbdev` console scanout after a DRM master closes or drops master.
    fn restore_fbdev(&self) {
        if self.fbdev.is_none() { return }
        {
            let mut k = self.kms.lock();
            if let Some(cr) = k.crtcs.iter_mut().find(|c| c.head == 0) {
                cr.active = false;
                cr.fb_id = 0;
                cr.pending_flips.clear();
            }
        }
        let _ = self.present_fbdev();
    }
}

/// Allocate a linear XRGB8888 NVKMS scanout surface for `fbdev` console handoff
/// on the first connected display (mirrors Linux `nvidia-drm` `fbdev=Y`).
fn alloc_fbdev(
    kapi: &'static KapiTable,
    p_dev: *mut c_void,
    pitch_align: u32,
    has_vidmem: bool,
    connectors: &[NvConnector],
) -> Option<FbdevState> {
    let conn = connectors.iter().find(|c| c.connected && !c.modes.is_empty())?;
    let mode = conn.modes[0].clone();
    let w = mode.w;
    let h = mode.h;
    if w == 0 || h == 0 || w > 8192 || h > 4320 { return None }
    let pitch = (w * 4).next_multiple_of(pitch_align.max(256));
    let size = (pitch as u64 * h as u64).next_multiple_of(4096);

    let mut compressible: u8 = 0;
    let mut alloc_p = [0u8; NVKMS_ALLOC_MEM_SIZE];
    NVKMS_ALLOC_MEM_LAYOUT.set(&mut alloc_p, NVKMS_LAYOUT_PITCH);
    NVKMS_ALLOC_MEM_TYPE.set(&mut alloc_p, NVKMS_KAPI_ALLOCATION_TYPE_SCANOUT);
    NVKMS_ALLOC_MEM_BYTES.set(&mut alloc_p, size);
    NVKMS_ALLOC_MEM_NO_CACHE.set(&mut alloc_p, 1);
    NVKMS_ALLOC_MEM_VIDMEM.set(&mut alloc_p, has_vidmem as u8);
    NVKMS_ALLOC_MEM_COMPR.set_ptr(&mut alloc_p, &mut compressible);
    let alloc_fn: FnAllocMem = kapi.fn_ptr(NVKMS_KAPI_FN_ALLOC_MEM);
    let mem = alloc_fn(p_dev, alloc_p.as_mut_ptr());
    if mem.is_null() {
        crate::println!("nvidia-drm: fbdev allocateMemory({} MiB) failed", size >> 20);
        return None;
    }

    let mut sp = [0u8; NVKMS_CREATE_SURF_SIZE];
    NVKMS_CREATE_SURF_PLANE0_MEM.set(&mut sp, mem);
    NVKMS_CREATE_SURF_PLANE0_OFFSET.set(&mut sp, 0);
    NVKMS_CREATE_SURF_PLANE0_PITCH.set(&mut sp, pitch);
    NVKMS_CREATE_SURF_W.set(&mut sp, w);
    NVKMS_CREATE_SURF_H.set(&mut sp, h);
    NVKMS_CREATE_SURF_FMT.set(&mut sp, NVKMS_FORMAT_X8R8G8B8);
    NVKMS_CREATE_SURF_EXPLICIT.set(&mut sp, 1);
    NVKMS_CREATE_SURF_LAYOUT.set(&mut sp, NVKMS_LAYOUT_PITCH);
    let create_surf: FnCreateSurf = kapi.fn_ptr(NVKMS_KAPI_FN_CREATE_SURF);
    let surface = create_surf(p_dev, sp.as_mut_ptr());
    if surface.is_null() {
        let free_mem: FnFreeMem = kapi.fn_ptr(NVKMS_KAPI_FN_FREE_MEM);
        free_mem(p_dev, mem);
        crate::println!("nvidia-drm: fbdev createSurface({}x{}) failed", w, h);
        return None;
    }

    let is_vm: FnIsBoolMem = kapi.fn_ptr(NVKMS_KAPI_FN_IS_VIDMEM);
    let va = if is_vm(mem) != 0 {
        let gc6_inc: FnGc6 = kapi.fn_ptr(NVKMS_KAPI_FN_GC6_INC);
        let map_mem: FnMapMem = kapi.fn_ptr(NVKMS_KAPI_FN_MAP_MEM);
        let _ = gc6_inc(p_dev);
        let mut pa_ptr: *mut c_void = core::ptr::null_mut();
        if map_mem(p_dev, mem, NVKMS_KAPI_MAPPING_TYPE_USER, &mut pa_ptr) == 0 || pa_ptr.is_null() {
            let gc6_dec: FnGc6 = kapi.fn_ptr(NVKMS_KAPI_FN_GC6_DEC);
            let _ = gc6_dec(p_dev);
            let destroy_surf: FnDestroySurf = kapi.fn_ptr(NVKMS_KAPI_FN_DESTROY_SURF);
            let free_mem: FnFreeMem = kapi.fn_ptr(NVKMS_KAPI_FN_FREE_MEM);
            destroy_surf(p_dev, surface);
            free_mem(p_dev, mem);
            crate::println!("nvidia-drm: fbdev mapMemory(USER) failed");
            return None;
        }
        crate::mm::paging::ioremap(pa_ptr as u64, size, true)
    } else {
        let get_pages: FnGetMemPages = kapi.fn_ptr(NVKMS_KAPI_FN_GET_MEM_PAGES);
        let free_pages: FnFreeMemPages = kapi.fn_ptr(NVKMS_KAPI_FN_FREE_MEM_PAGES);
        let mut ptr: *mut u64 = core::ptr::null_mut();
        let mut count: u32 = 0;
        if get_pages(p_dev, mem, &mut ptr, &mut count) == 0 || ptr.is_null() || count == 0 {
            let destroy_surf: FnDestroySurf = kapi.fn_ptr(NVKMS_KAPI_FN_DESTROY_SURF);
            let free_mem: FnFreeMem = kapi.fn_ptr(NVKMS_KAPI_FN_FREE_MEM);
            destroy_surf(p_dev, surface);
            free_mem(p_dev, mem);
            return None;
        }
        let slice = unsafe { core::slice::from_raw_parts(ptr, count as usize) };
        let va = crate::mm::paging::vmap_pages(slice, crate::mm::paging::PWT);
        free_pages(ptr);
        va
    };
    if va == 0 {
        let destroy_surf: FnDestroySurf = kapi.fn_ptr(NVKMS_KAPI_FN_DESTROY_SURF);
        let free_mem: FnFreeMem = kapi.fn_ptr(NVKMS_KAPI_FN_FREE_MEM);
        destroy_surf(p_dev, surface);
        free_mem(p_dev, mem);
        return None;
    }

    // Pre-clear scanout surface to FBC_BG (#08050e) before initial modeset so
    // the monitor never displays uninitialized VRAM.
    let stride_px = (pitch as usize) / 4;
    let base = va as *mut u32;
    for y in 0..h as usize {
        let row = unsafe { core::slice::from_raw_parts_mut(base.add(y * stride_px), w as usize) };
        row.fill(0x0008_050e);
    }
    unsafe { core::arch::asm!("sfence") };

    Some(FbdevState { dpy: conn.dpy_handle, mode, _mem: mem, surface, va, w, h, pitch })
}

static NV_DRM_DEV: Once<NvDrmDev> = Once::new();

fn kapi_mode_to_drm(raw: &[u8; NVKMS_DPY_MODE_SIZE], preferred: bool) -> NvMode {
    let pclk_hz = NVKMS_DPY_MODE_PCLK.get(raw);
    let clock_khz = pclk_hz.saturating_add(500) / 1000;
    let hvis = NVKMS_DPY_MODE_HVIS.get(raw) as u16;
    let hss = NVKMS_DPY_MODE_HSYNC_S.get(raw) as u16;
    let hse = NVKMS_DPY_MODE_HSYNC_E.get(raw) as u16;
    let htot = NVKMS_DPY_MODE_HTOTAL.get(raw) as u16;
    let hskew = NVKMS_DPY_MODE_HSKEW.get(raw) as u16;
    let vvis = NVKMS_DPY_MODE_VVIS.get(raw) as u16;
    let vss = NVKMS_DPY_MODE_VSYNC_S.get(raw) as u16;
    let vse = NVKMS_DPY_MODE_VSYNC_E.get(raw) as u16;
    let vtot = NVKMS_DPY_MODE_VTOTAL.get(raw) as u16;
    let refresh_mhz = NVKMS_DPY_MODE_REFRESH.get(raw);
    let hz = if refresh_mhz > 1000 { (refresh_mhz + 500) / 1000 } else { refresh_mhz.max(60) };
    let kflags = NVKMS_DPY_MODE_FLAGS.get(raw);
    let mut drm_flags = 0u32;
    for (nv, drm) in MODE_FLAGS {
        if kflags & nv != 0 { drm_flags |= drm; }
    }
    let width_mm = NVKMS_DPY_MODE_WIDTH_MM.get(raw);
    let height_mm = NVKMS_DPY_MODE_HEIGHT_MM.get(raw);
    let out = mode_info(clock_khz, [hvis, hss, hse, htot, hskew], [vvis, vss, vse, vtot, 0], hz, drm_flags, preferred);
    NvMode { raw_kapi: *raw, drm_mode: out, w: hvis as u32, h: vvis as u32, hz, preferred, width_mm, height_mm }
}

/// `NvKmsKapiDisplayModeTimings::flags` bits and the `DRM_MODE_FLAG_*` each one is.
const MODE_FLAGS: [(u32, u32); 6] = [
    (NVKMS_MODE_FLAG_HSYNC_POS, 1 << 0),   // DRM_MODE_FLAG_PHSYNC
    (NVKMS_MODE_FLAG_HSYNC_NEG, 1 << 1),   // DRM_MODE_FLAG_NHSYNC
    (NVKMS_MODE_FLAG_VSYNC_POS, 1 << 2),   // DRM_MODE_FLAG_PVSYNC
    (NVKMS_MODE_FLAG_VSYNC_NEG, 1 << 3),   // DRM_MODE_FLAG_NVSYNC
    (NVKMS_MODE_FLAG_INTERLACED, 1 << 4),  // DRM_MODE_FLAG_INTERLACE
    (NVKMS_MODE_FLAG_DOUBLE_SCAN, 1 << 5), // DRM_MODE_FLAG_DBLSCAN
];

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
    for (nv, drm) in MODE_FLAGS {
        if dflags & drm != 0 { kflags |= nv; }
    }
    let mut raw = [0u8; NVKMS_DPY_MODE_SIZE];
    let hz = if vrefresh > 0 {
        vrefresh
    } else if htot > 0 && vtot > 0 {
        ((clock_khz as u64 * 1000) / (htot as u64 * vtot as u64)).max(1) as u32
    } else {
        60
    };
    NVKMS_DPY_MODE_REFRESH.set(&mut raw, hz * 1000);
    NVKMS_DPY_MODE_PCLK.set(&mut raw, clock_khz.saturating_mul(1000));
    NVKMS_DPY_MODE_HVIS.set(&mut raw, hvis);
    NVKMS_DPY_MODE_HSYNC_S.set(&mut raw, hss);
    NVKMS_DPY_MODE_HSYNC_E.set(&mut raw, hse);
    NVKMS_DPY_MODE_HTOTAL.set(&mut raw, htot);
    NVKMS_DPY_MODE_HSKEW.set(&mut raw, hskew);
    NVKMS_DPY_MODE_VVIS.set(&mut raw, vvis);
    NVKMS_DPY_MODE_VSYNC_S.set(&mut raw, vss);
    NVKMS_DPY_MODE_VSYNC_E.set(&mut raw, vse);
    NVKMS_DPY_MODE_VTOTAL.set(&mut raw, vtot);
    NVKMS_DPY_MODE_FLAGS.set(&mut raw, kflags);
    let mut drm_mode = [0u8; MODE_INFO_SIZE];
    drm_mode.copy_from_slice(&b[..MODE_INFO_SIZE]);
    NvMode { raw_kapi: raw, drm_mode, w: hvis, h: vvis, hz, preferred: false, width_mm: 0, height_mm: 0 }
}

fn match_drm_mode(all_modes: &[NvMode], b: &[u8]) -> Option<NvMode> {
    if b.len() < MODE_INFO_SIZE { return None }
    // Exact 68-byte drm_mode_modeinfo match first (clock + timings + flags)
    if let Some(m) = all_modes.iter().find(|m| m.drm_mode[..32] == b[..32]) {
        return Some(m.clone());
    }
    let (mw, mh, clk) = mode_size_clock(b);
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

/// Report a completed flip on `crtc_id` now. NVKMS gives no vblank count, so
/// the sequence counts 120 Hz frames since boot.
fn push_flip_event(q: &EventQ, crtc_id: u32, user_data: u64) {
    let now = crate::time::now();
    q.push_flip(crtc_id, user_data, now, (now / 8_333_333) as u32);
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
    let ev_type = unsafe { NVKMS_EVENT_TYPE.read(event) };
    if ev_type == NVKMS_EVENT_TYPE_FLIP_OCCURRED {
        let head = unsafe { NVKMS_EVENT_FLIP_HEAD.read(event) };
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

/// Open `/dev/dri/card0` or `/dev/dri/renderD128`.
fn open_nv_drm(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let Some(d) = NV_DRM_DEV.try_get() else { return Err(ENXIO) };
    let f = Arc::new(NvDrmFile {
        ino: fs::alloc_ino(),
        rdev,
        is_render: drm::is_render(rdev),
        unique_id: next_drm_file_id(),
        stereo_cap: AtomicBool::new(false),
        univ_planes_cap: AtomicBool::new(false),
        atomic_cap: AtomicBool::new(false),
        handles: Handles::new(),
        ev: EventQ::new(),
        syncobjs: SyncObjTable::new(),
    });
    if !f.is_render && d.auth.take_if_free(f.ino) {
        d.grab_ownership();
    }
    Ok(f)
}

// ============================================================================
// Initialization: attach `nvidia-drm` to GPU 0 via `NvKmsKapi`
// ============================================================================

pub fn init() {
    let Some(kapi) = modeset::kapi() else { return };
    let Some(gpu) = dev::gpu_by_index(0) else { return };
    let gid = dev::gpu_id(gpu);
    let bdf = format!("0000:{:02x}:{:02x}.{}", gpu.pci_bus, gpu.pci_dev, gpu.pci_func);

    let mut alloc_p = [0u8; NVKMS_ALLOC_DEV_SIZE];
    NVKMS_ALLOC_DEV_GPU_ID.set(&mut alloc_p, gid);
    NVKMS_ALLOC_DEV_CB.set(&mut alloc_p, nvkms_event_callback as extern "C" fn(*const u8) as *mut c_void);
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

    let num_heads = NVKMS_DEV_RES_NUM_HEADS.get(&res).clamp(1, NVKMS_KAPI_MAX_HEADS as u32);
    let min_w = NVKMS_DEV_RES_MIN_W.get(&res);
    let max_w = NVKMS_DEV_RES_MAX_W.get(&res);
    let min_h = NVKMS_DEV_RES_MIN_H.get(&res);
    let max_h = NVKMS_DEV_RES_MAX_H.get(&res);
    let pitch_align = NVKMS_DEV_RES_PITCH_ALIGN.get(&res).max(64);
    let has_vidmem = NVKMS_DEV_RES_HAS_VIDMEM.get(&res) != 0;
    let generic_page_kind = NVKMS_DEV_RES_PAGE_KIND.get(&res);
    let semsurf_stride = NVKMS_DEV_RES_SEMSURF_STRIDE.get(&res);

    let decl_ev: FnDeclareEv = kapi.fn_ptr(NVKMS_KAPI_FN_DECLARE_EVENT);
    let _ = decl_ev(
        p_dev,
        (1 << NVKMS_EVENT_TYPE_DPY_CHANGED)
            | (1 << NVKMS_EVENT_TYPE_DYNAMIC_DPY_CONNECTED)
            | (1 << NVKMS_EVENT_TYPE_FLIP_OCCURRED),
    );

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
            id: primary_plane_id, head: h,
            plane_type: 1,
            crtc_id: 0, fb_id: 0,
            src_x: 0, src_y: 0, src_w: 0, src_h: 0,
            crtc_x: 0, crtc_y: 0, crtc_w: 0, crtc_h: 0,
        });
        crtcs.push(NvCrtc {
            id: crtc_id, head: h,
            active: false, mode_blob_id: 0, cur_mode: None, fb_id: 0,
            hw_active: false, hw_dpys: Vec::new(), hw_mode: None, hw_has_fb: false,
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
        let conn_h = NVKMS_STATIC_DPY_CONN.get(&sinfo);
        let head_mask = NVKMS_STATIC_DPY_HEADMASK.get(&sinfo);

        let mut cinfo = vec![0u8; NVKMS_CONN_INFO_SIZE];
        let mut drm_conn_type = 11u32; // HDMI-A default
        if get_conn(p_dev, conn_h, cinfo.as_mut_ptr()) != 0 {
            // NvKmsConnectorType -> DRM_MODE_CONNECTOR_*
            drm_conn_type = match NVKMS_CONN_INFO_TYPE.get(&cinfo) {
                NVKMS_CONNECTOR_TYPE_DP | NVKMS_CONNECTOR_TYPE_USBC => 10, // DisplayPort
                NVKMS_CONNECTOR_TYPE_VGA => 1,
                NVKMS_CONNECTOR_TYPE_DVI_I => 2,
                NVKMS_CONNECTOR_TYPE_DVI_D => 3,
                NVKMS_CONNECTOR_TYPE_LVDS => 7,
                _ => 11, // HDMI-A
            };
        }
        let type_id = {
            let cnt = type_counts.entry(drm_conn_type).or_insert(0);
            *cnt += 1;
            *cnt
        };

        let mut dyn_p = vec![0u8; NVKMS_DYN_DPY_SIZE];
        NVKMS_DYN_DPY_HANDLE.set(&mut dyn_p, dpy);
        let connected = get_dyn(p_dev, dyn_p.as_mut_ptr()) != 0 && NVKMS_DYN_DPY_CONNECTED.get(&dyn_p) != 0;
        let mut edid_blob_id = 0u32;
        let mut edid_mm = (0u32, 0u32);
        let mut phys_mm = (0u32, 0u32);
        let mut modes = Vec::new();
        if connected {
            let edid_len = NVKMS_DYN_DPY_EDID_SIZE.get(&dyn_p) as usize;
            if edid_len > 0 && edid_len <= NVKMS_DYN_DPY_EDID_BUF_LEN {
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
            for (idx, m) in modes.iter_mut().enumerate() {
                m.preferred = idx == 0;
                set_mode_preferred(&mut m.drm_mode, m.preferred);
            }
            let (width_mm, height_mm) = modes.iter()
                .find(|m| m.width_mm > 0 && m.height_mm > 0)
                .map(|m| (m.width_mm, m.height_mm))
                .unwrap_or(edid_mm);
            if let Some(m0) = modes.first() {
                crate::println!("nvidia-drm: {}: dpy {:#x} CONNECTED ({} modes, top {}x{}@{}Hz pref={} phys={}x{}mm)", bdf, dpy, modes.len(), m0.w, m0.h, m0.hz, m0.preferred, width_mm, height_mm);
            }
            phys_mm = (width_mm, height_mm);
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
            width_mm: phys_mm.0,
            height_mm: phys_mm.1,
            modes,
            crtc_id: 0,
            dpms: 0,
        });
    }

    let any_connected = connectors.iter().any(|c| c.connected);
    let fbdev = if any_connected {
        alloc_fbdev(kapi, p_dev, pitch_align, has_vidmem, &connectors)
    } else {
        None
    };
    NV_DRM_DEV.set(NvDrmDev {
        gpu_id: gid,
        pci_bdf: bdf.clone(),
        kapi,
        p_dev,
        min_w, max_w, min_h, max_h,
        pitch_align,
        has_vidmem,
        generic_page_kind,
        semsurf_stride,
        auth: Auth::new(),
        has_ownership: AtomicBool::new(false),
        fbdev,
        kms: SpinLock::new(NvKmsState {
            crtcs, planes, connectors,
            fbs: BTreeMap::new(), blobs,
            next_id, in_formats_blob_id,
        }),
    });

    // Mirror Linux `nvidia-drm` `fbdev=Y`: perform an initial clean modeset on
    // the primary connected display and re-attach `fbcon` so live boot, userspace,
    // and panic output appear directly on the NVIDIA monitor (no stale UEFI GOP BAR1).
    let dev_ref = NV_DRM_DEV.get();
    if let Some(fb) = dev_ref.fbdev.as_ref() {
        if dev_ref.present_fbdev() {
            crate::fb::reattach("nvidia-drmdrmfb", fb.va, fb.w, fb.h, fb.pitch);
            crate::println!(
                "nvidia-drm: fb0: nvidia-drmdrmfb {}x{}@{}Hz pitch={} READY",
                fb.w, fb.h, fb.mode.hz, fb.pitch
            );
        }
    }

    // Register BOTH /dev/dri/card0 (taking over from simpledrm) AND /dev/dri/renderD128!
    drm::register_minor(0, open_nv_drm, Some(&bdf));
    drm::register_minor(128, open_nv_drm, Some(&bdf));
    if any_connected {
        // Power down any idle secondary Intel/AMD iGPU (e.g. UEFI GOP 1 on UHD 770) via
        // standard PCI PM D3hot so its stale boot sync signal drops and dual-cable monitors
        // with Auto Source Switch automatically flip to the active NVIDIA display output.
        for pci in crate::pci::devices() {
            if (pci.class >> 16) == 0x03 && (pci.vendor == 0x8086 || pci.vendor == 0x1002) {
                if let Some(pm) = pci.cap(0x01) {
                    // Detach UEFI GOP fbcon before cutting power/BAR decode on the iGPU
                    // so FBCON never writes PAT WC MMIO into a disabled BAR2.
                    crate::fb::detach();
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
