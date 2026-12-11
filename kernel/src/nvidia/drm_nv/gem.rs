//! NVIDIA DRM GEM objects (`NvGem`) and their `dma-buf` / mmap backing.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::drm::DmaBufOps;
use crate::drm_sync::DrmFence;
use crate::errno::*;
use crate::mm::frame;
use crate::mm::paging::PWT;
use crate::sync::SpinLock;
use super::super::layout::*;
use super::*;

pub(super) struct SemCbToken {
    pub(super) fence: Arc<DrmFence>,
    pub(super) fired: AtomicBool,
}

pub(super) struct NvGem {
    pub(super) id: u64,
    pub(super) kind: GemKind,
    pub(super) size: usize,
    /// `NvKmsKapiMemory*` (for `NvKms` / `DmaBuf`).
    pub(super) kapi_mem: *mut c_void,
    pub(super) is_vidmem: bool,
    /// Cached BAR1 physical base for vidmem mmap (`mapMemory(USER)`).
    pub(super) vidmem_pa: AtomicU64,
    /// Cached sysmem physical page addresses (`getMemoryPages` or `UserMemory`).
    pub(super) sys_pages: SpinLock<Vec<u64>>,
    pub(super) owns_user_pins: bool,
    /// Implicit sync fence attached via `SEMSURF_FENCE_ATTACH`.
    pub(super) resv_fence: SpinLock<Option<Arc<DrmFence>>>,
    /// For `SemSurfFenceCtx`: `(NvKmsKapiSemaphoreSurface*, index, pending callbacks)`.
    pub(super) semsurf: *mut c_void,
    pub(super) semsurf_index: u64,
    pub(super) semsurf_cbs: SpinLock<Vec<(u64, *mut c_void, Arc<SemCbToken>)>>,
}
unsafe impl Send for NvGem {}
unsafe impl Sync for NvGem {}

impl NvGem {
    fn new(kind: GemKind, size: usize) -> Self {
        static ID: AtomicU64 = AtomicU64::new(1);
        NvGem {
            id: ID.fetch_add(1, Ordering::Relaxed),
            kind,
            size,
            kapi_mem: core::ptr::null_mut(),
            is_vidmem: false,
            vidmem_pa: AtomicU64::new(0),
            sys_pages: SpinLock::new(Vec::new()),
            owns_user_pins: false,
            resv_fence: SpinLock::new(None),
            semsurf: core::ptr::null_mut(),
            semsurf_index: 0,
            semsurf_cbs: SpinLock::new(Vec::new()),
        }
    }
    /// NVKMS memory (`allocateMemory` / `importMemory`), which this GEM frees.
    pub(super) fn kapi(dev: &NvDrmDev, mem: *mut c_void, size: usize) -> Arc<Self> {
        let is_vm: FnIsBoolMem = dev.kapi.fn_ptr(NVKMS_KAPI_FN_IS_VIDMEM);
        let mut g = Self::new(GemKind::NvKms, size);
        g.kapi_mem = mem;
        g.is_vidmem = is_vm(mem) != 0;
        Arc::new(g)
    }
    /// Pinned user pages (physical addresses), which this GEM unpins.
    pub(super) fn user(pages: Vec<u64>, size: usize) -> Arc<Self> {
        let mut g = Self::new(GemKind::UserMemory, size);
        g.sys_pages = SpinLock::new(pages);
        g.owns_user_pins = true;
        Arc::new(g)
    }
    /// A semaphore-surface fence context (`importSemaphoreSurface`).
    pub(super) fn semsurf(semsurf: *mut c_void, index: u64) -> Arc<Self> {
        let mut g = Self::new(GemKind::SemSurfFenceCtx, 4096);
        g.semsurf = semsurf;
        g.semsurf_index = index;
        Arc::new(g)
    }
    /// Map the buffer's BAR1 aperture or look up its system pages now, in
    /// syscall context, so page faults on its mappings never call NVKMS.
    pub(super) fn premap(&self, dev: &NvDrmDev) {
        if self.is_vidmem { let _ = self.ensure_vidmem_pa(dev); } else { let _ = self.ensure_sys_pages(dev); }
    }
    pub(super) fn ensure_vidmem_pa(&self, dev: &NvDrmDev) -> Option<u64> {
        let cur = self.vidmem_pa.load(Ordering::Acquire);
        if cur != 0 { return Some(cur) }
        if self.kapi_mem.is_null() || !self.is_vidmem { return None }
        let mut pa_ptr: *mut c_void = core::ptr::null_mut();
        let gc6_inc: FnGc6 = dev.kapi.fn_ptr(NVKMS_KAPI_FN_GC6_INC);
        let gc6_dec: FnGc6 = dev.kapi.fn_ptr(NVKMS_KAPI_FN_GC6_DEC);
        let map_mem: FnMapMem = dev.kapi.fn_ptr(NVKMS_KAPI_FN_MAP_MEM);
        let unmap: FnUnmapMem = dev.kapi.fn_ptr(NVKMS_KAPI_FN_UNMAP_MEM);
        let _ = gc6_inc(dev.p_dev);
        if map_mem(dev.p_dev, self.kapi_mem, NVKMS_KAPI_MAPPING_TYPE_USER, &mut pa_ptr) != 0 && !pa_ptr.is_null() {
            let pa = pa_ptr as u64;
            match self.vidmem_pa.compare_exchange(0, pa, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => Some(pa),
                Err(existing) => {
                    // Lost race against concurrent mapper: release duplicate BAR1 + GC6 ref.
                    unmap(dev.p_dev, self.kapi_mem, NVKMS_KAPI_MAPPING_TYPE_USER, pa_ptr as *const c_void);
                    let _ = gc6_dec(dev.p_dev);
                    Some(existing)
                }
            }
        } else {
            let _ = gc6_dec(dev.p_dev);
            None
        }
    }
    pub(super) fn ensure_sys_pages(&self, dev: &NvDrmDev) -> bool {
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
        if NV_DRM_DEV.try_get().is_none() { return }
        if self.kind == GemKind::SemSurfFenceCtx && !self.semsurf.is_null() {
            // Defer NVKMS KAPI teardown onto nvkms_kthread so NvGem::drop never
            // sleeps or re-enters NVKMS_LOCK from an arbitrary Drop/lock context.
            let pending: Vec<(u64, usize, Arc<SemCbToken>)> = core::mem::take(&mut *self.semsurf_cbs.lock())
                .into_iter()
                .map(|(w, h, t)| (w, h as usize, t))
                .collect();
            let semsurf_addr = self.semsurf as usize;
            let semsurf_index = self.semsurf_index;
            self.semsurf = core::ptr::null_mut();
            super::super::modeset::nvkms_enqueue(move || {
                let Some(dev) = NV_DRM_DEV.try_get() else { return };
                let semsurf = semsurf_addr as *mut c_void;
                let unreg: FnUnregSemCb = dev.kapi.fn_ptr(NVKMS_KAPI_FN_UNREG_SEM_CB);
                for (wait_val, cb_addr, tok) in &pending {
                    let cb_handle = *cb_addr as *mut c_void;
                    if !tok.fired.load(Ordering::Acquire) && !cb_handle.is_null() {
                        if unreg(dev.p_dev, semsurf, semsurf_index, *wait_val, cb_handle) != 0 {
                            tok.fired.store(true, Ordering::Release);
                            drop(unsafe { Arc::from_raw(Arc::as_ptr(tok)) });
                        }
                    }
                }
                let free_ss: FnFreeSemSurf = dev.kapi.fn_ptr(NVKMS_KAPI_FN_FREE_SEMSURF);
                free_ss(dev.p_dev, semsurf);
                for (_, _, tok) in pending {
                    tok.fence.signal();
                }
            });
            return;
        }
        if self.owns_user_pins {
            let pages = self.sys_pages.lock();
            for &pa in pages.iter() { frame::put((pa >> 12) as usize); }
            return;
        }
        if !self.kapi_mem.is_null() {
            let pa = self.vidmem_pa.swap(0, Ordering::AcqRel);
            let kapi_mem_addr = self.kapi_mem as usize;
            self.kapi_mem = core::ptr::null_mut();
            super::super::modeset::nvkms_enqueue(move || {
                let Some(dev) = NV_DRM_DEV.try_get() else { return };
                let kapi_mem = kapi_mem_addr as *mut c_void;
                if pa != 0 {
                    let unmap: FnUnmapMem = dev.kapi.fn_ptr(NVKMS_KAPI_FN_UNMAP_MEM);
                    let gc6_dec: FnGc6 = dev.kapi.fn_ptr(NVKMS_KAPI_FN_GC6_DEC);
                    unmap(dev.p_dev, kapi_mem, NVKMS_KAPI_MAPPING_TYPE_USER, pa as *const c_void);
                    let _ = gc6_dec(dev.p_dev);
                }
                let free_mem: FnFreeMem = dev.kapi.fn_ptr(NVKMS_KAPI_FN_FREE_MEM);
                free_mem(dev.p_dev, kapi_mem);
            });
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
    fn set_fence(&self, fence: Arc<DrmFence>) {
        let old = self.resv_fence.lock().replace(fence);
        drop(old);
    }
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> { self }
}
