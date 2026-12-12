//! NVIDIA DRM file descriptor (`NvDrmFile`): KMS, Atomic, GEM, PRIME, and SyncObj ioctls.
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::drm::{self, BufMap, DmaBuf};
use crate::drm_sync::{DrmFence, SyncFile};
use crate::errno::*;
use crate::fs::{self, File, Inode, IoBuf, Stat, S_IFCHR};
use crate::mm::uaccess;
use crate::task::wait::WaitQueue;
use super::super::layout::*;
use super::gem::{NvGem, SemCbToken};
use super::*;

pub(super) struct NvDrmFile {
    pub(super) ino: u64,
    pub(super) rdev: u64,
    pub(super) is_render: bool,
    pub(super) unique_id: u64,
    pub(super) stereo_cap: AtomicBool,
    pub(super) univ_planes_cap: AtomicBool,
    pub(super) atomic_cap: AtomicBool,
    pub(super) handles: Handles<NvGem>,
    pub(super) ev: Arc<EventQ>,
    pub(super) syncobjs: SyncObjTable,
}

/// `allocateMemory` with these `NvKmsKapiAllocateMemoryParams`; null on failure.
/// NVKMS writes whether it made the buffer compressible into `compressible`.
fn alloc_mem(d: &NvDrmDev, layout: u32, ty: u32, size: u64, no_cache: bool, vidmem: bool, compressible: &mut u8) -> *mut c_void {
    let mut params = [0u8; NVKMS_ALLOC_MEM_SIZE];
    NVKMS_ALLOC_MEM_LAYOUT.set(&mut params, layout);
    NVKMS_ALLOC_MEM_TYPE.set(&mut params, ty);
    NVKMS_ALLOC_MEM_BYTES.set(&mut params, size);
    NVKMS_ALLOC_MEM_NO_CACHE.set(&mut params, no_cache as u8);
    NVKMS_ALLOC_MEM_VIDMEM.set(&mut params, vidmem as u8);
    NVKMS_ALLOC_MEM_COMPR.set_ptr(&mut params, compressible);
    let alloc: FnAllocMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_ALLOC_MEM);
    alloc(d.p_dev, params.as_mut_ptr())
}

impl NvDrmFile {
    fn dev() -> &'static NvDrmDev { NV_DRM_DEV.get() }
    fn is_master(&self) -> bool { !self.is_render && Self::dev().auth.is_master(self.ino) }
    fn gem(&self, h: u32) -> KResult<Arc<NvGem>> { self.handles.get(h) }
    fn add_gem(&self, g: Arc<NvGem>) -> u32 { self.handles.add(g) }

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
            NVKMS_KAPI_REG_WAITER_SUCCESS => {
                let mut cbs = ctx_gem.semsurf_cbs.lock();
                cbs.retain(|(_, _, t)| !t.fired.load(Ordering::Acquire));
                if !tok.fired.load(Ordering::Acquire) {
                    cbs.push((wait_value, cb_handle, tok));
                }
                Ok(fence)
            }
            NVKMS_KAPI_REG_WAITER_ALREADY_SIGNALLED => {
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

    /// Handle all `DRM_IOCTL_NVIDIA_*` driver-private ioctls (`0x40..=0x5f`).
    /// Struct fields come from `nv_drm_common_ioctl.h` via layout.c.
    fn nvidia_ioctl(&self, nr: u32, b: &mut [u8]) -> KResult<i64> {
        let d = Self::dev();
        match nr {
            DRM_NVIDIA_GEM_IMPORT_NVKMS_MEMORY => {
                let mem_size = GEM_IMPORT_NVKMS_MEM_SIZE.get(b);
                let params_ptr = GEM_IMPORT_NVKMS_PARAMS_PTR.get(b);
                let params_sz = GEM_IMPORT_NVKMS_PARAMS_SIZE.get(b);
                let imp: FnImportMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_IMPORT_MEM);
                let mem = imp(d.p_dev, mem_size, params_ptr, params_sz);
                if mem.is_null() { return Err(EINVAL) }
                GEM_IMPORT_NVKMS_HANDLE.set(b, self.add_gem(NvGem::kapi(d, mem, mem_size as usize)));
            }
            DRM_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY => {
                let size = GEM_IMPORT_USER_SIZE.get(b);
                let addr = GEM_IMPORT_USER_ADDRESS.get(b);
                if size == 0 || (addr & 0xfff) != 0 || (size & 0xfff) != 0 { return Err(EINVAL) }
                let npages = (size / 4096) as usize;
                let pfns = crate::task::current().mm().pin_user_pages(addr, npages, true)?;
                let phys: Vec<u64> = pfns.into_iter().map(|p| (p as u64) << 12).collect();
                GEM_IMPORT_USER_HANDLE.set(b, self.add_gem(NvGem::user(phys, size as usize)));
            }
            DRM_NVIDIA_GET_DEV_INFO => {
                DEV_INFO_GPU_ID.set(b, d.gpu_id);
                DEV_INFO_MIG_DEVICE.set(b, 0);
                DEV_INFO_PRIMARY_INDEX.set(b, 0);
                DEV_INFO_SUPPORTS_ALLOC.set(b, 1);
                DEV_INFO_GENERIC_PAGE_KIND.set(b, d.generic_page_kind as u32);
                DEV_INFO_PAGE_KIND_GENERATION.set(b, if d.generic_page_kind == 0x06 { 2 } else { 0 });
                DEV_INFO_SECTOR_LAYOUT.set(b, 1);
                DEV_INFO_SUPPORTS_SYNC_FD.set(b, 1);
                DEV_INFO_SUPPORTS_SEMSURF.set(b, (d.semsurf_stride != 0) as u32);
            }
            DRM_NVIDIA_FENCE_SUPPORTED | DRM_NVIDIA_DMABUF_SUPPORTED => {} // -> 0
            DRM_NVIDIA_GET_CLIENT_CAPABILITY => {
                if self.is_render { return Err(EACCES) }
                let v = match CLIENT_CAP_CAPABILITY.get(b) {
                    1 => self.stereo_cap.load(Ordering::Relaxed) as u64,
                    2 => self.univ_planes_cap.load(Ordering::Relaxed) as u64,
                    3 => self.atomic_cap.load(Ordering::Relaxed) as u64,
                    _ => return Err(EINVAL),
                };
                CLIENT_CAP_VALUE.set(b, v);
            }
            DRM_NVIDIA_GEM_EXPORT_NVKMS_MEMORY | DRM_NVIDIA_GEM_EXPORT_DMABUF_MEMORY => {
                const _: () = assert!(
                    GEM_EXPORT_NVKMS_HANDLE.off == GEM_EXPORT_DMABUF_HANDLE.off
                        && GEM_EXPORT_NVKMS_PAD.off == GEM_EXPORT_DMABUF_PAD.off
                        && GEM_EXPORT_NVKMS_PARAMS_PTR.off == GEM_EXPORT_DMABUF_PARAMS_PTR.off
                        && GEM_EXPORT_NVKMS_PARAMS_SIZE.off == GEM_EXPORT_DMABUF_PARAMS_SIZE.off
                );
                if GEM_EXPORT_NVKMS_PAD.get(b) != 0 { return Err(EINVAL) }
                let gem = self.gem(GEM_EXPORT_NVKMS_HANDLE.get(b))?;
                if gem.kapi_mem.is_null() { return Err(EINVAL) }
                let exp: FnExportMem = d.kapi.fn_ptr(NVKMS_KAPI_FN_EXPORT_MEM);
                if exp(d.p_dev, gem.kapi_mem, GEM_EXPORT_NVKMS_PARAMS_PTR.get(b), GEM_EXPORT_NVKMS_PARAMS_SIZE.get(b)) == 0 {
                    return Err(EINVAL);
                }
            }
            DRM_NVIDIA_GEM_MAP_OFFSET => {
                if GEM_MAP_OFFSET_PAD.get(b) != 0 { return Err(EINVAL) }
                let gem = self.gem(GEM_MAP_OFFSET_HANDLE.get(b))?;
                GEM_MAP_OFFSET_OFFSET.set(b, drm::map_offset(gem.id));
            }
            DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY => {
                let block_linear = GEM_ALLOC_BLOCK_LINEAR.get(b);
                let mut compressible = GEM_ALLOC_COMPRESSIBLE.get(b);
                let mem_size = GEM_ALLOC_MEMORY_SIZE.get(b);
                let flags = GEM_ALLOC_FLAGS.get(b);
                if GEM_ALLOC_PAD0.get(b) != 0 || GEM_ALLOC_PAD1.get(b) != 0 || mem_size == 0 { return Err(EINVAL) }
                let no_scanout = (flags & NV_GEM_ALLOC_NO_SCANOUT) != 0;
                let layout = if block_linear != 0 { NVKMS_LAYOUT_BLOCK_LINEAR } else { NVKMS_LAYOUT_PITCH };
                let ty = if no_scanout { NVKMS_KAPI_ALLOCATION_TYPE_OFFSCREEN } else { NVKMS_KAPI_ALLOCATION_TYPE_SCANOUT };
                let mut mem = alloc_mem(d, layout, ty, mem_size, false, d.has_vidmem, &mut compressible);
                if mem.is_null() && no_scanout && d.has_vidmem {
                    // offscreen buffers may fall back to system memory
                    mem = alloc_mem(d, layout, ty, mem_size, false, false, &mut compressible);
                }
                if mem.is_null() { return Err(ENOMEM) }
                GEM_ALLOC_HANDLE.set(b, self.add_gem(NvGem::kapi(d, mem, mem_size as usize)));
                GEM_ALLOC_COMPRESSIBLE.set(b, compressible);
            }
            DRM_NVIDIA_GEM_IDENTIFY_OBJECT => {
                let ty = match self.gem(GEM_IDENTIFY_HANDLE.get(b)) {
                    Ok(g) => match g.kind {
                        GemKind::NvKms => NV_GEM_OBJECT_NVKMS,
                        GemKind::UserMemory => NV_GEM_OBJECT_USERMEMORY,
                        GemKind::SemSurfFenceCtx => NV_GEM_OBJECT_UNKNOWN,
                    },
                    Err(_) => NV_GEM_OBJECT_UNKNOWN,
                };
                GEM_IDENTIFY_OBJECT_TYPE.set(b, ty);
            }
            DRM_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID => {
                let cid = DPY_FOR_CONN_CONNECTOR_ID.get(b);
                let k = d.kms.lock();
                let dpy = k.connectors.iter().find(|c| c.id == cid).map(|c| c.dpy_handle).ok_or(ENOENT)?;
                DPY_FOR_CONN_DPY_ID.set(b, dpy);
            }
            DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID => {
                let dpy = CONN_FOR_DPY_DPY_ID.get(b);
                let k = d.kms.lock();
                let cid = k.connectors.iter().find(|c| c.dpy_handle == dpy).map(|c| c.id).ok_or(ENOENT)?;
                CONN_FOR_DPY_CONNECTOR_ID.set(b, cid);
            }
            DRM_NVIDIA_GRANT_PERMISSIONS => {
                if !self.is_master() { return Err(EACCES) }
                let (fd, dpy) = (GRANT_PERMS_FD.get(b), GRANT_PERMS_DPY_ID.get(b));
                let ok = match GRANT_PERMS_TYPE.get(b) {
                    NV_DRM_PERMISSIONS_TYPE_MODESET => {
                        let f: FnGrantPerms = d.kapi.fn_ptr(NVKMS_KAPI_FN_GRANT_PERMS);
                        f(fd, d.p_dev, 0, dpy)
                    }
                    NV_DRM_PERMISSIONS_TYPE_SUB_OWNER => {
                        let f: FnGrantSub = d.kapi.fn_ptr(NVKMS_KAPI_FN_GRANT_SUB_OWNER);
                        f(fd, d.p_dev)
                    }
                    _ => return Err(EINVAL),
                };
                if ok == 0 { return Err(EINVAL) }
            }
            DRM_NVIDIA_REVOKE_PERMISSIONS => {
                if !self.is_master() { return Err(EACCES) }
                let dpy = REVOKE_PERMS_DPY_ID.get(b);
                let ok = match REVOKE_PERMS_TYPE.get(b) {
                    NV_DRM_PERMISSIONS_TYPE_MODESET => {
                        let f: FnRevokePerms = d.kapi.fn_ptr(NVKMS_KAPI_FN_REVOKE_PERMS);
                        f(d.p_dev, 0, dpy)
                    }
                    NV_DRM_PERMISSIONS_TYPE_SUB_OWNER => {
                        let f: FnRevokeSub = d.kapi.fn_ptr(NVKMS_KAPI_FN_REVOKE_SUB_OWNER);
                        f(d.p_dev)
                    }
                    _ => return Err(EINVAL),
                };
                if ok == 0 { return Err(EINVAL) }
            }
            DRM_NVIDIA_SEMSURF_FENCE_CTX_CREATE => {
                let index = SEMSURF_CTX_INDEX.get(b);
                let ptr = SEMSURF_CTX_PARAMS_PTR.get(b);
                let sz = SEMSURF_CTX_PARAMS_SIZE.get(b);
                let imp: FnImportSemSurf = d.kapi.fn_ptr(NVKMS_KAPI_FN_IMPORT_SEMSURF);
                let mut sem_map: *mut c_void = core::ptr::null_mut();
                let mut max_map: *mut c_void = core::ptr::null_mut();
                let ss = imp(d.p_dev, ptr, sz, &mut sem_map, &mut max_map);
                if ss.is_null() { return Err(EINVAL) }
                SEMSURF_CTX_HANDLE.set(b, self.add_gem(NvGem::semsurf(ss, index)));
            }
            DRM_NVIDIA_SEMSURF_FENCE_CREATE => {
                let ctx = self.gem(SEMSURF_CREATE_CTX_HANDLE.get(b))?;
                let wait_val = SEMSURF_CREATE_WAIT_VALUE.get(b);
                let fence = self.create_semsurf_fence(&ctx, wait_val)?;
                let fd = SyncFile::create_fd(fence, true)?;
                SEMSURF_CREATE_FD.set(b, fd);
            }
            DRM_NVIDIA_SEMSURF_FENCE_WAIT => {
                let ctx = self.gem(SEMSURF_WAIT_CTX_HANDLE.get(b))?;
                let fd = SEMSURF_WAIT_FD.get(b);
                let pre = SEMSURF_WAIT_PRE_VALUE.get(b);
                let post = SEMSURF_WAIT_POST_VALUE.get(b);
                if pre >= post || ctx.semsurf.is_null() { return Err(EINVAL) }
                let fence = SyncFile::from_fd(fd)?;
                // Hold Arc<NvGem> to prevent UAF and defer NVKMS KAPI registration onto
                // kworker so it never runs re-entrantly inside an RM callback lockchain.
                let ctx_keep = ctx.clone();
                let idx = ctx.semsurf_index;
                fence.add_callback(move || {
                    modeset::nvkms_enqueue(move || {
                        if let Some(d) = NV_DRM_DEV.try_get() {
                            if !ctx_keep.semsurf.is_null() {
                                let reg: FnRegSemCb = d.kapi.fn_ptr(NVKMS_KAPI_FN_REG_SEM_CB);
                                let mut h: *mut c_void = core::ptr::null_mut();
                                let _ = reg(d.p_dev, ctx_keep.semsurf, None, core::ptr::null_mut(), idx, pre, post, &mut h);
                            }
                        }
                    });
                });
            }
            DRM_NVIDIA_SEMSURF_FENCE_ATTACH => {
                let target = self.gem(SEMSURF_ATTACH_HANDLE.get(b))?;
                let ctx = self.gem(SEMSURF_ATTACH_CTX_HANDLE.get(b))?;
                let wait_val = SEMSURF_ATTACH_WAIT_VALUE.get(b);
                let fence = self.create_semsurf_fence(&ctx, wait_val)?;
                let old = target.resv_fence.lock().replace(fence);
                drop(old);
            }
            DRM_NVIDIA_GET_DRM_FILE_UNIQUE_ID => {
                FILE_UNIQUE_ID.set(b, self.unique_id);
            }
            DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT => {
                let ctx = self.gem(SEMSURF_EXPORT_CTX_HANDLE.get(b))?;
                let so = self.syncobjs.get(SEMSURF_EXPORT_SYNCOBJ.get(b))?;
                let wait_val = SEMSURF_EXPORT_WAIT_VALUE.get(b);
                let pt = SEMSURF_EXPORT_POINT.get(b);
                let fence = self.create_semsurf_fence(&ctx, wait_val)?;
                so.add_point(pt, fence);
            }
            DRM_NVIDIA_SYNCOBJ_GET_SYNCFD => {
                let so = self.syncobjs.get(SYNCOBJ_SYNCFD_HANDLE.get(b))?;
                let pt = SYNCOBJ_SYNCFD_POINT.get(b);
                let fence = so.find_fence(pt).ok_or(ENOENT)?;
                let fd = SyncFile::create_fd(fence, true)?;
                SYNCOBJ_SYNCFD_FD.set(b, fd);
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
            NVKMS_CREATE_SURF_PLANE0_MEM.set(&mut sp, gem.kapi_mem);
            NVKMS_CREATE_SURF_PLANE0_OFFSET.set(&mut sp, offset);
            NVKMS_CREATE_SURF_PLANE0_PITCH.set(&mut sp, pitch);
            NVKMS_CREATE_SURF_W.set(&mut sp, w);
            NVKMS_CREATE_SURF_H.set(&mut sp, h);
            NVKMS_CREATE_SURF_FMT.set(&mut sp, nvkms_fmt);
            if has_mod {
                // Reject DRM_FORMAT_MOD_INVALID (0x00ff_ffff_ffff_ffff)
                if modifier == 0x00ff_ffff_ffff_ffff { return Err(EINVAL) }
                NVKMS_CREATE_SURF_EXPLICIT.set(&mut sp, 1);
                if modifier == 0 {
                    NVKMS_CREATE_SURF_LAYOUT.set(&mut sp, NVKMS_LAYOUT_PITCH);
                } else {
                    // Require NVIDIA vendor (0x03<<56), 2D block-linear (0x10),
                    // and uncompressed (compression bits [25:23] == 0).
                    if (modifier >> 56) != 0x03 || (modifier & 0x10) == 0 || ((modifier >> 23) & 0x7) != 0 {
                        return Err(EINVAL);
                    }
                    NVKMS_CREATE_SURF_LAYOUT.set(&mut sp, NVKMS_LAYOUT_BLOCK_LINEAR);
                    NVKMS_CREATE_SURF_LOG2Y.set(&mut sp, (modifier & 0xf) as u8);
                }
            }
            let create: FnCreateSurf = d.kapi.fn_ptr(NVKMS_KAPI_FN_CREATE_SURF);
            surface = create(d.p_dev, sp.as_mut_ptr());
            if surface.is_null() && gem.is_vidmem { return Err(EINVAL) }
        }
        let mut k = d.kms.lock();
        k.next_id += 1;
        let id = k.next_id;
        k.fbs.insert(id, Arc::new(NvFb { id, owner: self.ino, gem, surface, w, h, pitch }));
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
        mode_flags: u16,
        hw_flip_event: bool,
        want_event: Option<u64>,
        test_only: bool,
    ) -> KResult<()> {
        let d = Self::dev();
        d.grab_ownership();
        if active && !test_only {
            crate::fb::fbcon_set_text(false);
        }
        let mut req = vec![0u8; NVKMS_REQ_CFG_SIZE];
        let mut reply = vec![0u8; NVKMS_REPLY_CFG_SIZE];
        NVKMS_REQ_CFG_HEADS_MASK.set(&mut req, 1u32 << head);

        // This head's NvKmsKapiHeadRequestedConfig.
        let hc = &mut req[NVKMS_REQ_CFG_HEADS + (head as usize) * NVKMS_HEAD_CFG_SIZE..][..NVKMS_HEAD_CFG_SIZE];
        // Per nvidia-drm-crtc.c / nvidia-drm-connector.c / nvkms-kapi.c, olutFpNormScale
        // and colorFormat MUST start at these defaults.
        NVKMS_HEAD_OLUT_SCALE.set(hc, NVKMS_OLUT_FP_NORM_SCALE_DEFAULT);
        NVKMS_HEAD_COLOR_FMT.set(hc, NV_KMS_REQUESTED_COLOR_FORMAT_UNKNOWN);
        NVKMS_HEAD_ACTIVE.set(hc, active as u8);
        if active {
            let ndpy = displays.len().min(NVKMS_KAPI_MAX_CLONE_DISPLAYS);
            NVKMS_HEAD_NUM_DPY.set(hc, ndpy as u32);
            for (i, &dpy) in displays.iter().take(ndpy).enumerate() {
                NVKMS_HEAD_DPY0.at(i * size_of::<u32>()).set(hc, dpy);
            }
            if let Some(m) = mode {
                hc[NVKMS_HEAD_MODE..NVKMS_HEAD_MODE + NVKMS_DPY_MODE_SIZE].copy_from_slice(&m.raw_kapi);
            }
        }
        NVKMS_HEAD_CFG_FLAGS.set(hc, mode_flags);

        // Primary layer (layer 0) MUST carry NVKMS_IDENTITY_CSC_MATRIX (1.0 in S15.16 on the
        // 3x4 diagonal) or KmsSetMode programs an all-zero CSC matrix: a 100% black screen.
        let lc = &mut hc[NVKMS_HEAD_LAYER0..];
        NVKMS_LAYER_CSC_M00.set(lc, 0x0001_0000);
        NVKMS_LAYER_CSC_M11.set(lc, 0x0001_0000);
        NVKMS_LAYER_CSC_M22.set(lc, 0x0001_0000);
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
            NVKMS_LAYER_SURFACE.set(lc, fb.surface);
            NVKMS_LAYER_MIN_PRESENT.set(lc, 1);
            NVKMS_LAYER_TEARING.set(lc, 0);
            NVKMS_LAYER_SRCX.set(lc, sx);
            NVKMS_LAYER_SRCY.set(lc, sy);
            NVKMS_LAYER_SRCW.set(lc, if sw == 0 { fb.w as u16 } else { sw });
            NVKMS_LAYER_SRCH.set(lc, if sh == 0 { fb.h as u16 } else { sh });
            NVKMS_LAYER_DSTX.set(lc, dx);
            NVKMS_LAYER_DSTY.set(lc, dy);
            NVKMS_LAYER_DSTW.set(lc, if dw == 0 { mode.map(|m| m.w as u16).unwrap_or(fb.w as u16) } else { dw });
            NVKMS_LAYER_DSTH.set(lc, if dh == 0 { mode.map(|m| m.h as u16).unwrap_or(fb.h as u16) } else { dh });
            NVKMS_LAYER_FLAGS.set(
                lc,
                NVKMS_LAYER_FLAG_SURFACE_CHANGED
                    | NVKMS_LAYER_FLAG_SRC_XY_CHANGED
                    | NVKMS_LAYER_FLAG_SRC_WH_CHANGED
                    | NVKMS_LAYER_FLAG_DST_XY_CHANGED
                    | NVKMS_LAYER_FLAG_DST_WH_CHANGED,
            );
        } else if active {
            // Blanking an active CRTC (FB_ID=0 with mode_flags==0): mark surfaceChanged with surface=NULL
            NVKMS_LAYER_FLAGS.set(lc, NVKMS_LAYER_FLAG_SURFACE_CHANGED);
        }

        // Wait for any explicit/implicit GPU rendering fence before scanout flip.
        // Cap the synchronous compositor wait to 150 ms so a stalled/dying client
        // cannot freeze labwc/Wayland for seconds, and log timeouts for visibility.
        if !test_only {
            let eff_fence = in_fence.or_else(|| fb.and_then(|f| f.gem.resv_fence.lock().clone()));
            if let Some(f) = eff_fence {
                if !f.is_signaled() {
                    const FENCE_WAIT_NS: u64 = 150_000_000;
                    if let Ok(false) = f.wait(Some(crate::time::now().saturating_add(FENCE_WAIT_NS))) {
                        static LAST_FENCE_WARN_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
                        let now = crate::time::now();
                        let prev = LAST_FENCE_WARN_NS.load(Ordering::Relaxed);
                        if now.saturating_sub(prev) >= 1_000_000_000
                            && LAST_FENCE_WARN_NS.compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
                        {
                            crate::println!(
                                "nvidia-drm: fence wait timeout on crtc {} (>{} ms), proceeding with flip",
                                crtc_id, FENCE_WAIT_NS / 1_000_000
                            );
                        }
                    }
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
            let flip_res = NVKMS_REPLY_FLIP_RESULT.get(&reply);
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
            // A flip still in progress -> EBUSY so wlroots retries cleanly
            return Err(if flip_res == NV_KMS_FLIP_RESULT_IN_PROGRESS { EBUSY } else { EINVAL });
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
                let (head, dpys, mode, fb, hw_same) = {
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
                    let hw_same = cr.hw_active && mode_valid
                        && cr.hw_dpys == dpys
                        && match (&cr.hw_mode, &req_mode) {
                            (Some(a), Some(b)) => a.raw_kapi == b.raw_kapi,
                            _ => false,
                        };
                    cr.active = mode_valid;
                    cr.cur_mode = req_mode.clone();
                    cr.fb_id = fb.as_ref().map(|f| f.id).unwrap_or(0);
                    cr.hw_active = mode_valid;
                    cr.hw_dpys = if mode_valid { dpys.clone() } else { Vec::new() };
                    cr.hw_mode = if mode_valid { req_mode.clone() } else { None };
                    cr.hw_has_fb = mode_valid && fb.is_some();
                    (cr.head, dpys, req_mode, fb, hw_same)
                };
                let flags = if hw_same { 0 } else { 0x07 };
                if let Err(e) = self.apply_head_commit(cid, head, mode_valid, &dpys, mode.as_ref(), fb.as_ref(), None, None, flags, false, None, false) {
                    if hw_same && e == EINVAL {
                        self.apply_head_commit(cid, head, mode_valid, &dpys, mode.as_ref(), fb.as_ref(), None, None, 0x07, false, None, false)?;
                    } else {
                        return Err(e);
                    }
                }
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
                    let raw: Vec<u8> = modes.iter().flat_map(|m| m.drm_mode).collect();
                    uaccess::copy_to_user(g64(b, 8), &raw)?;
                }
                p32(b, 32, modes.len() as u32);
                put_props(b, 16, 24, 36, &props)?;
                p32(b, 44, active_enc);
                p32(b, 52, conn_type);
                p32(b, 56, conn_type_id);
                p32(b, 60, if connected { 1 } else { 2 });
                p32(b, 64, mm_w); p32(b, 68, mm_h);
                p32(b, 72, 0); // DRM_MODE_SUBPIXEL_UNKNOWN (matches Linux nvidia-drm; avoids RGB LCD fringing under fractional scale)
            }
            0xAA => get_property(b, &PROPS)?, // GETPROPERTY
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
                let mut compressible: u8 = 0;
                let mem = alloc_mem(d, NVKMS_LAYOUT_PITCH, NVKMS_KAPI_ALLOCATION_TYPE_SCANOUT, size, true, d.has_vidmem, &mut compressible);
                if mem.is_null() { return Err(ENOMEM) }
                p32(b, 16, self.add_gem(NvGem::kapi(d, mem, size as usize)));
                p32(b, 20, pitch);
                p64(b, 24, size);
            }
            0xB3 => p64(b, 8, drm::map_offset(self.gem(g32(b, 0))?.id)), // MAP_DUMB
            // Handles::close drops the NvGem (unmapMemory/freeMemory KAPI) outside its lock.
            0xB4 | 0x09 => self.handles.close(g32(b, 0))?, // DESTROY_DUMB / GEM_CLOSE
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
            0xB9 => put_props(b, 0, 8, 16, &self.obj_props(g32(b, 20))?)?, // OBJ_GETPROPERTIES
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
                    total_props += g32(c, 0) as usize;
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
                struct PropCrtc {
                    id: u32,
                    head: u32,
                    active: bool,
                    mode_blob_id: u32,
                    cur_mode: Option<NvMode>,
                    fb_id: u32,
                    hw_active: bool,
                    hw_dpys: Vec<u32>,
                    hw_mode: Option<NvMode>,
                    hw_has_fb: bool,
                }
                #[derive(Clone)]
                struct PropPlane { id: u32, head: u32, plane_type: u64, crtc_id: u32, fb_id: u32, src_x: u64, src_y: u64, src_w: u64, src_h: u64, crtc_x: i32, crtc_y: i32, crtc_w: u32, crtc_h: u32 }
                #[derive(Clone)]
                struct PropConn { id: u32, dpy_handle: u32, connected: bool, crtc_id: u32 }

                let (orig_crtcs, mut prop_crtcs, mut prop_planes, mut prop_conns, fbs_snap, blobs_snap, all_modes) = {
                    let k = d.kms.lock();
                    let crtcs: Vec<PropCrtc> = k.crtcs.iter().map(|c| PropCrtc {
                        id: c.id, head: c.head, active: c.active, mode_blob_id: c.mode_blob_id,
                        cur_mode: c.cur_mode.clone(), fb_id: c.fb_id,
                        hw_active: c.hw_active, hw_dpys: c.hw_dpys.clone(),
                        hw_mode: c.hw_mode.clone(), hw_has_fb: c.hw_has_fb,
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
                    (crtcs.clone(), crtcs, planes, conns, k.fbs.clone(), k.blobs.clone(), modes)
                };

                let mut cursor = 0usize;
                for i in 0..count_objs {
                    let oid = g32(&obj_ids, i * 4);
                    let n = g32(&prop_cnts, i * 4) as usize;
                    for j in 0..n {
                        let pid = g32(&prop_ids, (cursor + j) * 4);
                        let val = g64(&prop_vals, (cursor + j) * 8);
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
                    let cr = prop_crtcs.iter().find(|c| c.head == head).ok_or(ENOENT)?.clone();
                    let old_cr = orig_crtcs.iter().find(|c| c.head == head).ok_or(ENOENT)?;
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
                    let hw_mode_matches = match (&old_cr.hw_mode, &cr.cur_mode) {
                        (Some(a), Some(b)) => a.raw_kapi == b.raw_kapi,
                        (None, None) => true,
                        _ => false,
                    };
                    // Seamless fastset: if NVKMS already has this head scanning out the
                    // identical display(s) and hardware timing (e.g. from boot `fbdev`),
                    // strip ACTIVE/DISPLAYS/MODE_CHANGED to a pure `SURFACE_CHANGED` flip
                    // so the monitor never blanks or re-trains HDMI 2.1 DSC / audio!
                    let fastset = old_cr.hw_active
                        && cr.active
                        && !dpys.is_empty()
                        && dpys == old_cr.hw_dpys
                        && hw_mode_matches;
                    let mut mode_flags = 0u16;
                    if !fastset {
                        if cr.active != old_cr.hw_active { mode_flags |= NVKMS_HEAD_FLAG_ACTIVE_CHANGED; }
                        if dpys != old_cr.hw_dpys || (allow_modeset && cr.active != old_cr.hw_active) {
                            mode_flags |= NVKMS_HEAD_FLAG_DISPLAYS_CHANGED;
                        }
                        if !hw_mode_matches || (allow_modeset && cr.active && !old_cr.hw_active) {
                            mode_flags |= NVKMS_HEAD_FLAG_MODE_CHANGED;
                        }
                    }
                    let hw_ev = old_cr.hw_active && old_cr.hw_has_fb && cr.active;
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
                    let res = self.apply_head_commit(cr.id, head, cr.active, &dpys, cr.cur_mode.as_ref(), fb.as_ref(), rect, in_fence.clone(), mode_flags, hw_ev, want_ev, test_only);
                    if let Err(e) = res {
                        if fastset && e == EINVAL {
                            let full_flags = NVKMS_HEAD_FLAG_ACTIVE_CHANGED | NVKMS_HEAD_FLAG_DISPLAYS_CHANGED | NVKMS_HEAD_FLAG_MODE_CHANGED;
                            self.apply_head_commit(cr.id, head, cr.active, &dpys, cr.cur_mode.as_ref(), fb.as_ref(), rect, in_fence.clone(), full_flags, false, want_ev, test_only)?;
                        } else {
                            return Err(e);
                        }
                    }
                    // Record updated hardware state for this head in `prop_crtcs`
                    if let Some(pcr) = prop_crtcs.iter_mut().find(|c| c.id == cr.id) {
                        pcr.hw_active = cr.active;
                        pcr.hw_dpys = if cr.active { dpys } else { Vec::new() };
                        pcr.hw_mode = if cr.active { cr.cur_mode.clone() } else { None };
                        pcr.hw_has_fb = cr.active && fb.is_some();
                    }
                }
                if !test_only {
                    let mut k = d.kms.lock();
                    for pc in prop_crtcs {
                        if let Some(cr) = k.crtcs.iter_mut().find(|c| c.id == pc.id) {
                            cr.active = pc.active;
                            cr.mode_blob_id = pc.mode_blob_id;
                            cr.cur_mode = pc.cur_mode;
                            cr.fb_id = pc.fb_id;
                            cr.hw_active = pc.hw_active;
                            cr.hw_dpys = pc.hw_dpys;
                            cr.hw_mode = pc.hw_mode;
                            cr.hw_has_fb = pc.hw_has_fb;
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
        // Always clean up this file's FBs and auth magic, even if DROP_MASTER
        // already gave up master. Drop Arc<NvFb> and release NVKMS ownership
        // OUTSIDE the `d.kms` SpinLock!
        let removed_fbs: Vec<Arc<NvFb>> = {
            let mut k = d.kms.lock();
            k.fbs.extract_if(.., |_, f| f.owner == self.ino).map(|(_, fb)| fb).collect()
        };
        drop(removed_fbs);
        if d.auth.close(self.ino) {
            // the compositor is gone: restore fbdev scanout (if active) and hand the console back
            if d.fbdev.is_some() {
                d.restore_fbdev();
            } else {
                d.release_ownership();
            }
            crate::fb::fbcon_set_text(true);
        }
    }
}

impl Inode for NvDrmFile {
    fn stat(&self) -> Stat { drm::chr_stat(self.ino, self.rdev) }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> { self.ev.read(buf, file) }
    fn poll(&self, _f: &File) -> u32 { self.ev.poll() }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(self.ev.wait_queue()) }
    fn mmap_object(&self, off: u64, len: u64, _prot: u32) -> Option<KResult<Arc<dyn Inode>>> {
        let gem = self.handles.find(|g| drm::map_offset(g.id) == off & !0xffff_ffff);
        Some(match gem {
            Some(g) => {
                // Pre-map vidmem BAR1 / sysmem pages here (in syscall context with IRQs enabled)
                // instead of inside page fault handlers.
                g.premap(Self::dev());
                let id = g.id;
                BufMap::new(g, id, off, len, self.ino, self.rdev)
            }
            None => Err(EINVAL),
        })
    }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(ENXIO) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        let d = Self::dev();
        drm::ioctl(cmd, arg, |nr, b| match nr {
            0x00 => { version(b, (0, 0, 0), "nvidia-drm", "20160202", "NVIDIA DRM driver")?; Ok(0) }
            0x01 => { unique(b, &format!("pci:{}", d.pci_bdf))?; Ok(0) }
            0x02 => { p32(b, 0, d.auth.magic(self.ino)); Ok(0) } // GET_MAGIC
            0x11 => { // AUTH_MAGIC
                if !self.is_master() { return Err(EACCES) }
                d.auth.auth(g32(b, 0))?;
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
                d.auth.set_master(self.ino)?;
                d.grab_ownership();
                Ok(0)
            }
            0x1f => { // DROP_MASTER
                if self.is_render { return Err(EACCES) }
                d.auth.drop_master(self.ino)?;
                if d.fbdev.is_some() {
                    d.restore_fbdev();
                    crate::fb::fbcon_set_text(true);
                } else {
                    d.release_ownership();
                }
                Ok(0)
            }
            0x2d => { // PRIME_HANDLE_TO_FD
                let gem = self.gem(g32(b, 0))?;
                // Pre-map now so mmap(dmabuf_fd) never invokes NVKMS KAPI inside a
                // page fault handler under mm.inner.
                gem.premap(d);
                let fd = DmaBuf::create_fd(gem, g32(b, 4) & fs::O_CLOEXEC != 0)?;
                p32(b, 8, fd as u32);
                Ok(0)
            }
            0x2e => { // PRIME_FD_TO_HANDLE: share the exact Arc<NvGem> (preserving live kapi_mem + fences!)
                p32(b, 0, self.add_gem(DmaBuf::import::<NvGem>(g32(b, 8) as i32)?));
                Ok(0)
            }
            0x40..=0x5f => self.nvidia_ioctl(nr, b),
            0xBF..=0xC5 | 0xCA..=0xCD => self.syncobjs.ioctl(nr, b),
            0xC6..=0xC9 | 0xCF => Err(EOPNOTSUPP), // MODE_*_LEASE / SYNCOBJ_EVENTFD
            _ => self.mode_ioctl(nr, b),
        })
    }
    fn as_any(&self) -> &dyn Any { self }
}

