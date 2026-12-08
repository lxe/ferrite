//! NVIDIA DRM file descriptor (`NvDrmFile`): KMS, Atomic, GEM, PRIME, and SyncObj ioctls.
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::drm_sync::{DrmFence, SyncFile};
use crate::errno::*;
use crate::fs::{self, File, Inode, IoBuf, Stat, POLLIN, POLLRDNORM, S_IFCHR};
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};
use super::super::layout::*;
use super::gem::{NvGem, NvGemMap, SemCbToken};
use super::*;

pub(super) struct NvDrmFile {
    pub(super) ino: u64,
    pub(super) rdev: u64,
    pub(super) is_render: bool,
    pub(super) unique_id: u64,
    pub(super) stereo_cap: AtomicBool,
    pub(super) univ_planes_cap: AtomicBool,
    pub(super) atomic_cap: AtomicBool,
    pub(super) handles: SpinLock<BTreeMap<u32, Arc<NvGem>>>,
    pub(super) next_handle: AtomicU32,
    pub(super) ev: Arc<EventQ>,
    pub(super) syncobjs: SyncObjTable,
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

    pub(super) fn ensure_ownership(&self) {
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
        if active && !test_only {
            crate::fb::fbcon_set_text(false);
        }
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
            crate::fb::fbcon_set_text(true);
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

