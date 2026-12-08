//! `"nvidia-drm"` KMS + Atomic + GEM + `dma-buf` + `syncobj` driver over
//! NVIDIA's `nv-modeset-kernel.o` (`NvKmsKapiFunctionsTable`), exposing
//! `/dev/dri/card0` (minor 0) and `/dev/dri/renderD128` (minor 128) for full
//! RTX 5090 hardware-accelerated Wayland (`wlroots`/Sway), GBM (`nvidia-drm_gbm`),
//! EGL (`libEGL_nvidia`), Vulkan (`nvidia_icd.json`), and Chromium/Helium!
#![allow(non_upper_case_globals)]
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
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use crate::{
    drm::{self, SharedDmaBuf},
    drm_sync::{next_drm_file_id, SyncObjTable},
    errno::*,
    fs::{self, Inode},
    mm::uaccess,
    sync::{Once, SpinLock},
    task::wait::WaitQueue,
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
