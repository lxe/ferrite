//! Complete RM OS layer for real Blackwell / RTX 5090 hardware bring-up:
//! - PCIe ECAM config access (`os_pci_*`), PCI GPU probe, MSI-X (9 vectors),
//!   `rm_init_private_state`, `rm_set_rm_firmware_requested`, `rm_init_adapter`,
//!   `rm_isr` + bottom-half kworker (`rm_isr_bh` / `rm_isr_bh_unlocked`).
//! - Contiguous & scatter-gather page allocator (`NvAlloc`: `nv_alloc_pages`,
//!   `nv_free_pages`, `nv_alias_pages`, `nv_alloc_kernel_mapping`,
//!   `nv_alloc_user_mapping`, `os_lock_user_pages`, `os_lookup_user_io_memory`,
//!   identity DMA helpers).
//! - VFS firmware loader (`nv_get_firmware` / `nv_put_firmware` loading
//!   `/lib/firmware/nvidia/620.73.04/{gsp_ga10x.bin,ucodes_ga10x.bin}`).
//! - Nano-second timers, 1 Hz RC watchdog timer, latched completion wait queues,
//!   and per-GPU / global kernel workqueues (`rm_execute_work_item`).
//! - Misc OS/ACPI/SMBIOS/capability/temp-file/logging imports.
#![allow(non_upper_case_globals)]
use alloc::{
    boxed::Box,
    collections::VecDeque,
    format,
    sync::Arc,
    vec,
    vec::Vec,
};
use core::{
    ffi::c_void,
    sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering},
};
use crate::{
    arch::cpu,
    fs::{self, IoBuf},
    mm::{
        frame, p2v,
        paging::{self, PCD, PWT},
        vm::Mm,
        PAGE_SIZE,
    },
    pci::{self, Dev as PciDev},
    sync::SpinLock,
    task::{kthread, wait::{wait_until, WaitQueue}},
    time::{self, TimerKey},
};
use super::{
    dev::{self, NvDevice},
    layout::*,
    os::*,
};

const NV_VENDOR: u16 = 0x10de;

unsafe extern "C" {
    fn rm_wait_for_bar_firewall(sp: *mut c_void, domain: u32, bus: u8, device: u8, function: u8, dev_id: u16, subsys_id: u16) -> u8;
    fn rm_is_supported_pci_device(pci_class: u8, pci_subclass: u8, vendor: u16, device: u16, subsys_vendor: u16, subsys_device: u16, print_legacy: u8) -> u8;
    fn rm_is_supported_device(sp: *mut c_void, nv: *mut c_void) -> NvStatus;
    fn rm_init_private_state(sp: *mut c_void, nv: *mut c_void) -> u8;
    fn rm_free_private_state(sp: *mut c_void, nv: *mut c_void);
    fn rm_set_rm_firmware_requested(sp: *mut c_void, nv: *mut c_void);
    fn rm_get_gpu_uuid_raw(sp: *mut c_void, nv: *mut c_void) -> *const u8;
    fn rm_is_msix_allowed(sp: *mut c_void, nv: *mut c_void) -> u8;
    fn rm_init_adapter(sp: *mut c_void, nv: *mut c_void) -> u8;
    fn rm_disable_adapter(sp: *mut c_void, nv: *mut c_void);
    fn rm_shutdown_adapter(sp: *mut c_void, nv: *mut c_void);
    fn rm_notify_gpu_addition(sp: *mut c_void, nv: *mut c_void);
    fn rm_init_event_locks(sp: *mut c_void, nv: *mut c_void) -> u8;
    fn rm_destroy_event_locks(sp: *mut c_void, nv: *mut c_void);

    fn rm_isr(sp: *mut c_void, nv: *mut c_void, need_bh: *mut u32) -> u8;
    fn rm_isr_bh(sp: *mut c_void, nv: *mut c_void);
    fn rm_isr_bh_unlocked(sp: *mut c_void, nv: *mut c_void);
    fn rm_gpu_handle_mmu_faults(sp: *mut c_void, nv: *mut c_void, fault_cnt: *mut u32) -> NvStatus;
    fn rm_run_rc_callback(sp: *mut c_void, nv: *mut c_void) -> NvStatus;
    fn rm_run_nano_timer_callback(sp: *mut c_void, nv: *mut c_void, tmr_event: *mut c_void) -> NvStatus;
    fn rm_execute_work_item(sp: *mut c_void, work_item: *mut c_void);
    pub fn rm_kernel_rmapi_op(sp: *mut c_void, ops_cmd: *mut c_void);
}

// ============================================================================
// 1. Page Allocations (`nv_alloc_t`), DMA & Kernel/User Mappings
// ============================================================================

/// Our OS-private `nv_alloc_t` stored in `*priv_data` by `nv_alloc_pages`,
/// `nv_alias_pages`, `nv_register_phys_pages`, and `nv_register_user_pages`.
pub struct NvAlloc {
    /// Physical addresses of every 4 KiB page.
    pub phys: Vec<u64>,
    /// Buddy allocation order if allocated as a single contiguous run (`Some(order)`).
    pub contig_order: Option<usize>,
    /// `NV_MEMORY_CACHED`, `NV_MEMORY_UNCACHED` or `NV_MEMORY_WRITECOMBINED`.
    pub cache_type: u32,
    pub contiguous: bool,
    /// True if `NvAlloc` owns and must free the underlying RAM frames.
    pub owns_pages: bool,
    /// Saved `os_lock_user_pages` array pointer + import_priv for `nv_register_user_pages`.
    pub user_pages_ptr: *mut c_void,
    pub import_priv: *mut c_void,
    pub refcount: AtomicI32,
}
unsafe impl Send for NvAlloc {}
unsafe impl Sync for NvAlloc {}

impl NvAlloc {
    pub fn cache_pte_flags(&self) -> u64 {
        match self.cache_type {
            NV_MEMORY_WRITECOMBINED => PWT,
            NV_MEMORY_UNCACHED => PCD | PWT,
            _ => 0,
        }
    }
    fn free_backing(&mut self) {
        if !self.owns_pages || self.phys.is_empty() { return }
        if let Some(order) = self.contig_order {
            let pfn0 = (self.phys[0] >> 12) as usize;
            frame::free_pages(pfn0, order);
        } else {
            for &pa in &self.phys {
                frame::put((pa >> 12) as usize);
            }
        }
        self.phys.clear();
        self.owns_pages = false;
    }
}

impl Drop for NvAlloc {
    fn drop(&mut self) {
        self.free_backing();
    }
}

#[inline]
fn order_for_pages(n: usize) -> usize {
    let mut o = 0usize;
    while (1usize << o) < n { o += 1; }
    o
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_alloc_pages(
    _nv: *mut c_void,
    page_count: u32,
    page_size: u64,
    contiguous: u8,
    cache_type: u32,
    zeroed: u8,
    _unencrypted: u8,
    _node_id: i32,
    pte_array: *mut u64,
    priv_data: *mut *mut c_void,
) -> NvStatus {
    let n = page_count as usize;
    if n == 0 || pte_array.is_null() || priv_data.is_null() { return NV_ERR_INVALID_ARGUMENT }
    if contiguous == 0 && page_size == 0 { return NV_ERR_INVALID_ARGUMENT }

    let mut phys = Vec::with_capacity(n);
    let contig_order;
    if contiguous != 0 {
        // Use `alloc_contig_individual` so every page in `0..n` gets its own
        // `refcount == 1` (preventing order-0 tail-page UAF/double-free when
        // userspace maps & unmaps pages `i >= 1`), and unused buddy tail pages
        // are immediately returned to the buddy allocator.
        let Some(pfn0) = frame::alloc_contig_individual(n) else { return NV_ERR_NO_MEMORY };
        let base_pa = (pfn0 as u64) << 12;
        if zeroed != 0 {
            unsafe { core::ptr::write_bytes(p2v(base_pa) as *mut u8, 0, n * PAGE_SIZE) };
        }
        for i in 0..n {
            phys.push(base_pa + (i as u64) * PAGE_SIZE as u64);
        }
        unsafe { *pte_array = base_pa };
        contig_order = None;
    } else {
        // Support compound chunking when page_size > 4096 (e.g. 64 KiB / 2 MiB)
        let chunk_pages = ((page_size as usize).max(PAGE_SIZE) / PAGE_SIZE).max(1);
        let mut remaining = n;
        while remaining > 0 {
            let take = remaining.min(chunk_pages);
            if take == 1 {
                let pfn = if zeroed != 0 { frame::alloc_zeroed() } else { frame::alloc_page() };
                let Some(pfn) = pfn else {
                    for pa in phys { frame::put((pa >> 12) as usize); }
                    return NV_ERR_NO_MEMORY;
                };
                phys.push((pfn as u64) << 12);
            } else {
                if let Some(pfn0) = frame::alloc_contig_individual(take) {
                    let base = (pfn0 as u64) << 12;
                    if zeroed != 0 {
                        unsafe { core::ptr::write_bytes(p2v(base) as *mut u8, 0, take * PAGE_SIZE) };
                    }
                    for i in 0..take {
                        phys.push(base + (i as u64) * PAGE_SIZE as u64);
                    }
                } else {
                    for _ in 0..take {
                        let pfn = if zeroed != 0 { frame::alloc_zeroed() } else { frame::alloc_page() };
                        let Some(pfn) = pfn else {
                            for pa in phys { frame::put((pa >> 12) as usize); }
                            return NV_ERR_NO_MEMORY;
                        };
                        phys.push((pfn as u64) << 12);
                    }
                }
            }
            remaining -= take;
        }
        for (i, &pa) in phys.iter().enumerate() {
            unsafe { *pte_array.add(i) = pa };
        }
        contig_order = None;
    }

    let alloc_obj = Box::new(NvAlloc {
        phys,
        contig_order,
        cache_type,
        contiguous: contiguous != 0,
        owns_pages: true,
        user_pages_ptr: core::ptr::null_mut(),
        import_priv: core::ptr::null_mut(),
        refcount: AtomicI32::new(1),
    });
    unsafe { *priv_data = Box::into_raw(alloc_obj) as *mut c_void };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_free_pages(
    _nv: *mut c_void,
    _page_count: u32,
    _contiguous: u8,
    _cache_type: u32,
    priv_data: *mut c_void,
) -> NvStatus {
    if priv_data.is_null() { return NV_OK }
    let at = unsafe { &*(priv_data as *const NvAlloc) };
    if at.refcount.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(unsafe { Box::from_raw(priv_data as *mut NvAlloc) });
    }
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_alias_pages(
    _nv: *mut c_void,
    page_cnt: u32,
    _page_size: u64,
    contiguous: u32,
    cache_type: u32,
    _guest_id: u64,
    pte_array: *mut u64,
    _carveout: u8,
    priv_data: *mut *mut c_void,
) -> NvStatus {
    let n = page_cnt as usize;
    if n == 0 || pte_array.is_null() || priv_data.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let mut phys = Vec::with_capacity(n);
    if contiguous != 0 {
        let base = unsafe { *pte_array };
        for i in 0..n { phys.push(base + (i as u64) * PAGE_SIZE as u64); }
    } else {
        for i in 0..n { phys.push(unsafe { *pte_array.add(i) }); }
    }
    let at = Box::new(NvAlloc {
        phys,
        contig_order: None,
        cache_type,
        contiguous: contiguous != 0,
        owns_pages: false,
        user_pages_ptr: core::ptr::null_mut(),
        import_priv: core::ptr::null_mut(),
        refcount: AtomicI32::new(1),
    });
    unsafe { *priv_data = Box::into_raw(at) as *mut c_void };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_inc_alloc_refcount(p_alloc: *mut c_void) {
    if !p_alloc.is_null() {
        unsafe { &*(p_alloc as *const NvAlloc) }.refcount.fetch_add(1, Ordering::AcqRel);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_dec_alloc_refcount(_nv: *mut c_void, p_alloc: *mut c_void) {
    if !p_alloc.is_null() {
        let at = unsafe { &*(p_alloc as *const NvAlloc) };
        if at.refcount.fetch_sub(1, Ordering::AcqRel) == 1 {
            drop(unsafe { Box::from_raw(p_alloc as *mut NvAlloc) });
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_alloc_kernel_mapping(
    _nv: *mut c_void,
    p_alloc: *mut c_void,
    page_index: u64,
    page_offset: u32,
    size: u64,
    p_private: *mut *mut c_void,
) -> *mut c_void {
    if p_alloc.is_null() || p_private.is_null() { return core::ptr::null_mut() }
    let at = unsafe { &*(p_alloc as *const NvAlloc) };
    let start = page_index as usize;
    let npages = ((size + page_offset as u64) as usize).div_ceil(PAGE_SIZE).max(1);
    if start + npages > at.phys.len() { return core::ptr::null_mut() }
    if npages == 1 && at.owns_pages && at.cache_type == NV_MEMORY_CACHED {
        unsafe { *p_private = core::ptr::null_mut() };
        return (p2v(at.phys[start]) + page_offset as u64) as *mut c_void;
    }
    let va = paging::vmap_pages(&at.phys[start..start + npages], at.cache_pte_flags());
    if va == 0 { return core::ptr::null_mut() }
    unsafe { *p_private = npages as *mut c_void };
    (va + page_offset as u64) as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_free_kernel_mapping(
    _nv: *mut c_void,
    _p_alloc: *mut c_void,
    address: *mut c_void,
    p_private: *mut c_void,
) {
    let npages = p_private as usize;
    if !address.is_null() && npages > 0 {
        paging::vunmap_pages(address as u64, npages);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_alloc_user_mapping(
    _nv: *mut c_void,
    p_alloc: *mut c_void,
    page_index: u64,
    page_offset: u32,
    _size: u64,
    _protect: u32,
    p_user_address: *mut u64,
    _pp_private: *mut *mut c_void,
) -> NvStatus {
    if p_alloc.is_null() || p_user_address.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let at = unsafe { &*(p_alloc as *const NvAlloc) };
    let idx = page_index as usize;
    if idx >= at.phys.len() { return NV_ERR_INVALID_ARGUMENT }
    unsafe {
        *p_user_address = at.phys[idx] + page_offset as u64;
    }
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_free_user_mapping(
    _nv: *mut c_void,
    _p_alloc: *mut c_void,
    _user_address: u64,
    _p_private: *mut c_void,
) {}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_register_phys_pages(
    _nv: *mut c_void,
    phys_addr: *mut u64,
    page_count: u64,
    cache_type: u32,
    priv_data: *mut *mut c_void,
) -> NvStatus {
    let n = page_count as usize;
    if phys_addr.is_null() || priv_data.is_null() || n == 0 { return NV_ERR_INVALID_ARGUMENT }
    let mut phys = Vec::with_capacity(n);
    for i in 0..n { phys.push(unsafe { *phys_addr.add(i) }); }
    let at = Box::new(NvAlloc {
        phys,
        contig_order: None,
        cache_type,
        contiguous: false,
        owns_pages: false,
        user_pages_ptr: core::ptr::null_mut(),
        import_priv: core::ptr::null_mut(),
        refcount: AtomicI32::new(1),
    });
    unsafe { *priv_data = Box::into_raw(at) as *mut c_void };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_unregister_phys_pages(_nv: *mut c_void, priv_data: *mut c_void) {
    if !priv_data.is_null() {
        drop(unsafe { Box::from_raw(priv_data as *mut NvAlloc) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_get_num_phys_pages(p_alloc: *mut c_void, p_num: *mut u32) -> NvStatus {
    if p_alloc.is_null() || p_num.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let at = unsafe { &*(p_alloc as *const NvAlloc) };
    unsafe { *p_num = at.phys.len() as u32 };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_get_phys_pages(p_alloc: *mut c_void, p_pages: *mut c_void, p_num: *mut u32) -> NvStatus {
    if p_alloc.is_null() || p_pages.is_null() || p_num.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let at = unsafe { &*(p_alloc as *const NvAlloc) };
    let cap = unsafe { *p_num } as usize;
    let n = cap.min(at.phys.len());
    let dst = p_pages as *mut u64;
    for i in 0..n {
        // Store physical address (matching our page token convention)
        unsafe { *dst.add(i) = at.phys[i] };
    }
    unsafe { *p_num = n as u32 };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_lock_user_pages(
    address: *mut c_void,
    page_count: u64,
    page_array: *mut *mut c_void,
    flags: u32,
) -> NvStatus {
    if page_array.is_null() || page_count == 0 { return NV_ERR_INVALID_ARGUMENT }
    let write = (flags & 1) != 0;
    let mm = crate::task::current().mm();
    let Ok(pfns) = mm.pin_user_pages(address as u64, page_count as usize, write) else {
        return NV_ERR_INVALID_ADDRESS;
    };
    let mut buf: *mut c_void = core::ptr::null_mut();
    let st = unsafe { os_alloc_mem(&mut buf, page_count * 8) };
    if st != NV_OK {
        Mm::unpin_user_pages(&pfns);
        return st;
    }
    let out = buf as *mut u64;
    for (i, pfn) in pfns.into_iter().enumerate() {
        unsafe { *out.add(i) = (pfn as u64) << 12 };
    }
    unsafe { *page_array = buf };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_unlock_user_pages(page_count: u64, page_array: *mut c_void, _flags: u32) -> NvStatus {
    if page_array.is_null() { return NV_OK }
    let arr = page_array as *const u64;
    for i in 0..(page_count as usize) {
        let pa = unsafe { *arr.add(i) };
        if pa != 0 { frame::put((pa >> 12) as usize); }
    }
    unsafe { os_free_mem(page_array) };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_register_user_pages(
    _nv: *mut c_void,
    page_count: u64,
    phys_addr: *mut u64,
    import_priv: *mut c_void,
    priv_data: *mut *mut c_void,
    _unencrypted: u8,
) -> NvStatus {
    if phys_addr.is_null() || priv_data.is_null() || page_count == 0 { return NV_ERR_INVALID_ARGUMENT }
    let user_pages = unsafe { *priv_data };
    if user_pages.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let n = page_count as usize;
    let src = user_pages as *const u64;
    let mut phys = Vec::with_capacity(n);
    for i in 0..n {
        let pa = unsafe { *src.add(i) };
        phys.push(pa);
        unsafe { *phys_addr.add(i) = pa };
    }
    let at = Box::new(NvAlloc {
        phys,
        contig_order: None,
        cache_type: NV_MEMORY_UNCACHED,
        contiguous: false,
        owns_pages: false,
        user_pages_ptr: user_pages,
        import_priv,
        refcount: AtomicI32::new(1),
    });
    unsafe { *priv_data = Box::into_raw(at) as *mut c_void };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_unregister_user_pages(
    _nv: *mut c_void,
    _page_count: u64,
    import_priv: *mut *mut c_void,
    priv_data: *mut *mut c_void,
) {
    if priv_data.is_null() { return }
    let p = unsafe { *priv_data };
    if p.is_null() { return }
    let at = unsafe { Box::from_raw(p as *mut NvAlloc) };
    unsafe {
        *priv_data = at.user_pages_ptr;
        if !import_priv.is_null() { *import_priv = at.import_priv; }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_lookup_user_io_memory(
    address: *mut c_void,
    page_count: u64,
    pte_array: *mut *mut u64,
) -> NvStatus {
    if pte_array.is_null() || page_count == 0 { return NV_ERR_INVALID_ARGUMENT }
    let mm = crate::task::current().mm();
    let Some((pa, rem)) = mm.lookup_user_io_memory(address as u64) else {
        return NV_ERR_INVALID_ADDRESS;
    };
    if rem < page_count * PAGE_SIZE as u64 { return NV_ERR_INVALID_ADDRESS }
    let mut buf: *mut c_void = core::ptr::null_mut();
    let st = unsafe { os_alloc_mem(&mut buf, page_count * 8) };
    if st != NV_OK { return st }
    let out = buf as *mut u64;
    let base = pa & !0xfff;
    for i in 0..(page_count as usize) {
        unsafe { *out.add(i) = base + (i as u64) * PAGE_SIZE as u64 };
    }
    unsafe { *pte_array = out };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_alloc_pages_node(_nid: i32, size: u32, _flags: u32, p_address: *mut u64) -> NvStatus {
    if p_address.is_null() || size == 0 { return NV_ERR_INVALID_ARGUMENT }
    let npages = (size as usize).div_ceil(PAGE_SIZE);
    let Some(pfn) = frame::alloc_contig_individual(npages) else { return NV_ERR_NO_MEMORY };
    unsafe { *p_address = (pfn as u64) << 12 };
    NV_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn os_get_page(address: u64) -> NvStatus {
    frame::get((address >> 12) as usize);
    NV_OK
}
#[unsafe(no_mangle)]
pub extern "C" fn os_put_page(address: u64) -> NvStatus {
    frame::put((address >> 12) as usize);
    NV_OK
}
#[unsafe(no_mangle)]
pub extern "C" fn os_get_page_refcount(address: u64) -> u32 {
    frame::refcount((address >> 12) as usize)
}
#[unsafe(no_mangle)]
pub extern "C" fn os_count_tail_pages(_address: u64) -> u32 { 1 }
#[unsafe(no_mangle)]
pub extern "C" fn os_map_device_paddr_range_protected(_phys: u64, _size: u64) -> *mut c_void { core::ptr::null_mut() }

// ---- DMA (identity bus == physical on x86-64 without IOMMU remapping) ----
#[repr(C)]
pub struct NvDmaDevice {
    pub addr_start: u64,
    pub addr_limit: u64,
    pub dev: *mut c_void,
}

#[unsafe(no_mangle)] pub extern "C" fn nv_requires_dma_remap(_nv: *mut c_void) -> u8 { 0 }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_set_dma_address_size(nv: *mut c_void, bits: u32) {
    if nv.is_null() { return }
    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    unsafe {
        NV_STATE_DMA_MASK.write(nv as *mut u8, mask);
        let ddev = NV_STATE_DMA_DEV.read_ptr::<NvDmaDevice>(nv as *const u8);
        if !ddev.is_null() { (*ddev).addr_limit = mask; }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_dma_map_alloc(
    _dma_dev: *mut c_void,
    page_count: u64,
    va_array: *mut u64,
    contig: u8,
    _ro: u8,
    priv_ptr: *mut *mut c_void,
) -> NvStatus {
    if !priv_ptr.is_null() {
        let p = unsafe { *priv_ptr };
        if !p.is_null() && !va_array.is_null() {
            let at = unsafe { &*(p as *const NvAlloc) };
            if contig != 0 {
                if !at.phys.is_empty() { unsafe { *va_array = at.phys[0] }; }
            } else {
                let n = (page_count as usize).min(at.phys.len());
                for i in 0..n { unsafe { *va_array.add(i) = at.phys[i] }; }
            }
        }
        unsafe { *priv_ptr = core::ptr::null_mut() };
    }
    NV_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_dma_unmap_alloc(_dma_dev: *mut c_void, _page_count: u64, _va_array: *mut u64, priv_ptr: *mut *mut c_void) -> NvStatus {
    if !priv_ptr.is_null() { unsafe { *priv_ptr = core::ptr::null_mut() }; }
    NV_OK
}
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_map_mmio(_dma_dev: *mut c_void, _page_count: u64, _va: *mut u64) -> NvStatus { NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_unmap_mmio(_dma_dev: *mut c_void, _page_count: u64, _va: u64) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_cache_invalidate(_dma_dev: *mut c_void, _priv: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_is_map_resource_usable(_dma_dev: *mut c_void) -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nv_flush_coherent_cpu_cache_range(_nv: *mut c_void, _va: u64, _size: u64) {}

// ============================================================================
// 2. PCIe Config Space Access (`os_pci_*`)
// ============================================================================

/// Encode BDF into a non-null opaque handle: `(bus << 8) | (dev << 3) | func | 0x10000`.
#[inline]
pub fn pack_pci_handle(bus: u8, dev: u8, func: u8) -> *mut c_void {
    (0x10000usize | ((bus as usize) << 8) | ((dev as usize) << 3) | (func as usize)) as *mut c_void
}
#[inline]
fn unpack_pci_handle(h: *mut c_void) -> Option<Arc<PciDev>> {
    let v = h as usize;
    if v & 0x10000 == 0 { return None }
    let bus = ((v >> 8) & 0xff) as u8;
    let dev = ((v >> 3) & 0x1f) as u8;
    let func = (v & 0x7) as u8;
    pci::find_bdf(bus, dev, func)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_pci_init_handle(
    domain: u32,
    bus: u8,
    slot: u8,
    function: u8,
    vendor: *mut u16,
    device: *mut u16,
) -> *mut c_void {
    if domain != 0 { return core::ptr::null_mut() }
    let Some(d) = pci::find_bdf(bus, slot, function) else { return core::ptr::null_mut() };
    unsafe {
        if !vendor.is_null() { *vendor = d.vendor; }
        if !device.is_null() { *device = d.device; }
    }
    pack_pci_handle(bus, slot, function)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_pci_read_byte(handle: *mut c_void, offset: u32, out: *mut u8) -> NvStatus {
    if offset >= 0x1000 || out.is_null() {
        if !out.is_null() { unsafe { *out = 0xff }; }
        return NV_ERR_NOT_SUPPORTED;
    }
    let Some(d) = unpack_pci_handle(handle) else { unsafe { *out = 0xff }; return NV_ERR_INVALID_ARGUMENT };
    unsafe { *out = d.r8(offset as u16) };
    NV_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_pci_read_word(handle: *mut c_void, offset: u32, out: *mut u16) -> NvStatus {
    if offset >= 0x1000 || out.is_null() {
        if !out.is_null() { unsafe { *out = 0xffff }; }
        return NV_ERR_NOT_SUPPORTED;
    }
    let Some(d) = unpack_pci_handle(handle) else { unsafe { *out = 0xffff }; return NV_ERR_INVALID_ARGUMENT };
    unsafe { *out = d.r16(offset as u16) };
    NV_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_pci_read_dword(handle: *mut c_void, offset: u32, out: *mut u32) -> NvStatus {
    if offset >= 0x1000 || out.is_null() {
        if !out.is_null() { unsafe { *out = 0xffff_ffff }; }
        return NV_ERR_NOT_SUPPORTED;
    }
    let Some(d) = unpack_pci_handle(handle) else { unsafe { *out = 0xffff_ffff }; return NV_ERR_INVALID_ARGUMENT };
    unsafe { *out = d.r32(offset as u16) };
    NV_OK
}
#[unsafe(no_mangle)]
pub extern "C" fn os_pci_write_byte(handle: *mut c_void, offset: u32, val: u8) -> NvStatus {
    if offset >= 0x1000 { return NV_ERR_NOT_SUPPORTED }
    let Some(d) = unpack_pci_handle(handle) else { return NV_ERR_INVALID_ARGUMENT };
    d.w8(offset as u16, val);
    NV_OK
}
#[unsafe(no_mangle)]
pub extern "C" fn os_pci_write_word(handle: *mut c_void, offset: u32, val: u16) -> NvStatus {
    if offset >= 0x1000 { return NV_ERR_NOT_SUPPORTED }
    let Some(d) = unpack_pci_handle(handle) else { return NV_ERR_INVALID_ARGUMENT };
    d.w16(offset as u16, val);
    NV_OK
}
#[unsafe(no_mangle)]
pub extern "C" fn os_pci_write_dword(handle: *mut c_void, offset: u32, val: u32) -> NvStatus {
    if offset >= 0x1000 { return NV_ERR_NOT_SUPPORTED }
    let Some(d) = unpack_pci_handle(handle) else { return NV_ERR_INVALID_ARGUMENT };
    d.w32(offset as u16, val);
    NV_OK
}
#[unsafe(no_mangle)] pub extern "C" fn os_pci_remove(_handle: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn os_enable_pci_req_atomics(_handle: *mut c_void, _ty: u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_is_bif_reset_supported(_nv: *mut c_void) -> u8 { 1 }

// ============================================================================
// 3. Firmware Loader (`nv_get_firmware` / `nv_put_firmware`)
// ============================================================================

struct LoadedFw {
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

// ============================================================================
// 4. Timers, Latched Completion Wait Queues & Workqueues
// ============================================================================

struct NanoTimer {
    nv: usize,
    tmr_event: usize,
    active: AtomicBool,
    key: SpinLock<Option<TimerKey>>,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_create_nano_timer(nv: *mut c_void, tmr_event: *mut c_void, out: *mut *mut c_void) {
    let t = Arc::new(NanoTimer {
        nv: nv as usize,
        tmr_event: tmr_event as usize,
        active: AtomicBool::new(false),
        key: SpinLock::new(None),
    });
    if !out.is_null() { unsafe { *out = Arc::into_raw(t) as *mut c_void }; }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_start_nano_timer(_nv: *mut c_void, handle: *mut c_void, time_ns: u64) {
    if handle.is_null() { return }
    let t = unsafe {
        Arc::increment_strong_count(handle as *const NanoTimer);
        Arc::from_raw(handle as *const NanoTimer)
    };
    if let Some(old) = t.key.lock().take() { time::cancel_timer(old); }
    t.active.store(true, Ordering::Release);
    let tc = t.clone();
    let deadline = time::now().saturating_add(time_ns);
    let k = time::add_timer(deadline, Box::new(move || {
        if !tc.active.swap(false, Ordering::AcqRel) { return }
        let nv = tc.nv;
        let ev = tc.tmr_event;
        kthread::enqueue(move || unsafe {
            let _ = rm_run_nano_timer_callback(core::ptr::null_mut(), nv as *mut c_void, ev as *mut c_void);
        });
    }));
    *t.key.lock() = Some(k);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_cancel_nano_timer(_nv: *mut c_void, handle: *mut c_void) {
    if handle.is_null() { return }
    let t = unsafe { &*(handle as *const NanoTimer) };
    t.active.store(false, Ordering::Release);
    if let Some(k) = t.key.lock().take() { time::cancel_timer(k); }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_destroy_nano_timer(nv: *mut c_void, handle: *mut c_void) {
    if handle.is_null() { return }
    unsafe { nv_cancel_nano_timer(nv, handle) };
    drop(unsafe { Arc::from_raw(handle as *const NanoTimer) });
}

// 1 Hz RC watchdog timer
fn arm_rc_timer(nv_addr: usize) {
    let deadline = time::now().saturating_add(1_000_000_000);
    let k = time::add_timer(deadline, Box::new(move || {
        kthread::enqueue(move || unsafe {
            let dev = NvDevice::from_nv(nv_addr as *const c_void);
            if !dev.rc_timer_running.load(Ordering::Acquire) { return }
            let st = rm_run_rc_callback(core::ptr::null_mut(), nv_addr as *mut c_void);
            if st == NV_OK && dev.rc_timer_running.load(Ordering::Acquire) {
                arm_rc_timer(nv_addr);
            }
        });
    }));
    let dev = unsafe { NvDevice::from_nv(nv_addr as *const c_void) };
    *dev.rc_timer_key.lock() = Some(k);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_start_rc_timer(nv: *mut c_void) -> i32 {
    if nv.is_null() { return -1 }
    let dev = unsafe { NvDevice::from_nv(nv) };
    if dev.rc_timer_running.swap(true, Ordering::AcqRel) { return -1 }
    unsafe { NV_STATE_RC_TIMER_ENABLED.write(nv as *mut u8, 1) };
    arm_rc_timer(nv as usize);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_stop_rc_timer(nv: *mut c_void) -> i32 {
    if nv.is_null() { return -1 }
    let dev = unsafe { NvDevice::from_nv(nv) };
    if !dev.rc_timer_running.swap(false, Ordering::AcqRel) { return -1 }
    unsafe { NV_STATE_RC_TIMER_ENABLED.write(nv as *mut u8, 0) };
    if let Some(k) = dev.rc_timer_key.lock().take() { time::cancel_timer(k); }
    0
}

// Latched completion wait queue (`struct completion` semantics!)
struct OsWaitQueue {
    done: AtomicBool,
    wq: WaitQueue,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_alloc_wait_queue(out: *mut *mut c_void) -> NvStatus {
    if out.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let q = Box::new(OsWaitQueue { done: AtomicBool::new(false), wq: WaitQueue::new() });
    unsafe { *out = Box::into_raw(q) as *mut c_void };
    NV_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_free_wait_queue(q: *mut c_void) {
    if !q.is_null() { drop(unsafe { Box::from_raw(q as *mut OsWaitQueue) }); }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_wait_uninterruptible(q: *mut c_void) {
    if q.is_null() { return }
    let q = unsafe { &*(q as *const OsWaitQueue) };
    while !q.done.load(Ordering::Acquire) {
        if may_sleep() {
            let _ = wait_until(&[&q.wq], None, || if q.done.load(Ordering::Acquire) { Some(()) } else { None });
        } else {
            cpu::pause();
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_wait_interruptible(q: *mut c_void) {
    unsafe { os_wait_uninterruptible(q) };
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_wake_up(q: *mut c_void) {
    if q.is_null() { return }
    let q = unsafe { &*(q as *const OsWaitQueue) };
    q.done.store(true, Ordering::Release);
    q.wq.wake_all();
}

// Dedicated kernel workqueue (`os_work_queue`)
pub struct NvWorkQueue {
    items: SpinLock<VecDeque<usize>>,
    wq: WaitQueue,
    flush_wq: WaitQueue,
    pending: AtomicUsize,
    unload_flush: AtomicBool,
}

impl NvWorkQueue {
    pub fn spawn(name: &'static str) -> &'static Self {
        let q: &'static Self = Box::leak(Box::new(Self {
            items: SpinLock::new(VecDeque::new()),
            wq: WaitQueue::new(),
            flush_wq: WaitQueue::new(),
            pending: AtomicUsize::new(0),
            unload_flush: AtomicBool::new(false),
        }));
        kthread::spawn(name, move || loop {
            if let Ok(item) = wait_until(&[&q.wq], None, || q.items.lock().pop_front()) {
                unsafe { rm_execute_work_item(core::ptr::null_mut(), item as *mut c_void) };
                if q.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                    q.flush_wq.wake_all();
                }
            }
        });
        q
    }
    pub fn enqueue(&self, item: *mut c_void) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        self.items.lock().push_back(item as usize);
        self.wq.wake_one();
    }
    pub fn flush(&self, is_unload: bool) -> NvStatus {
        if !may_sleep() { return NV_ERR_ILLEGAL_ACTION }
        self.unload_flush.store(is_unload, Ordering::Release);
        while self.pending.load(Ordering::Acquire) > 0 {
            let _ = wait_until(&[&self.flush_wq], None, || {
                if self.pending.load(Ordering::Acquire) == 0 { Some(()) } else { None }
            });
        }
        self.unload_flush.store(false, Ordering::Release);
        NV_OK
    }
}

static GLOBAL_WQ: SpinLock<Option<&'static NvWorkQueue>> = SpinLock::new(None);
fn global_wq() -> &'static NvWorkQueue {
    let mut g = GLOBAL_WQ.lock();
    if let Some(q) = *g { return q }
    let q = NvWorkQueue::spawn("nv_kworker");
    *g = Some(q);
    q
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_queue_work_item(queue: *mut c_void, data: *mut c_void) -> NvStatus {
    let q = if queue.is_null() { global_wq() } else { unsafe { &*(queue as *const NvWorkQueue) } };
    q.enqueue(data);
    NV_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_flush_work_queue(queue: *mut c_void, is_unload: u8) -> NvStatus {
    let q = if queue.is_null() { global_wq() } else { unsafe { &*(queue as *const NvWorkQueue) } };
    q.flush(is_unload != 0)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_is_queue_flush_ongoing(queue: *mut c_void) -> u8 {
    let q = if queue.is_null() { global_wq() } else { unsafe { &*(queue as *const NvWorkQueue) } };
    q.unload_flush.load(Ordering::Acquire) as u8
}

// ============================================================================
// 5. Misc / Capabilities / Temp Files / ACPI / SMBIOS / IRQ / Logging
// ============================================================================

#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_create_dir_entry(_p: *mut c_void, _n: *const u8, _m: i32) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_create_file_entry(_p: *mut c_void, _n: *const u8, _m: i32) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_destroy_entry(_c: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_validate_and_dup_fd(_c: *const c_void, _fd: i32) -> i32 { -1 }
#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_close_fd(_fd: i32) {}

struct TempBufFile { data: SpinLock<Vec<u8>> }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_allocate_temporary_file(pp_file: *mut *mut c_void, size: u64) -> NvStatus {
    if pp_file.is_null() || size > 512 * 1024 * 1024 { return NV_ERR_NOT_SUPPORTED }
    let f = Box::new(TempBufFile { data: SpinLock::new(vec![0u8; size as usize]) });
    unsafe { *pp_file = Box::into_raw(f) as *mut c_void };
    NV_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_close_file(p_file: *mut c_void) {
    if !p_file.is_null() { drop(unsafe { Box::from_raw(p_file as *mut TempBufFile) }); }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_write_file(p_file: *mut c_void, buf: *mut u8, size: u64, offset: u64) -> NvStatus {
    if p_file.is_null() || buf.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let f = unsafe { &*(p_file as *const TempBufFile) };
    let mut d = f.data.lock();
    let end = (offset as usize).saturating_add(size as usize);
    if end > d.len() { d.resize(end, 0); }
    unsafe { core::ptr::copy_nonoverlapping(buf, d.as_mut_ptr().add(offset as usize), size as usize) };
    NV_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_read_file(p_file: *mut c_void, buf: *mut u8, size: u64, offset: u64) -> NvStatus {
    if p_file.is_null() || buf.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let f = unsafe { &*(p_file as *const TempBufFile) };
    let d = f.data.lock();
    let end = (offset as usize).saturating_add(size as usize);
    if end > d.len() { return NV_ERR_INVALID_ARGUMENT }
    unsafe { core::ptr::copy_nonoverlapping(d.as_ptr().add(offset as usize), buf, size as usize) };
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_get_acpi_rsdp_from_uefi(out: *mut u32) -> NvStatus {
    if out.is_null() { return NV_ERR_INVALID_STATE }
    unsafe { *out = 0 };
    NV_ERR_NOT_SUPPORTED
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_get_smbios_header(out: *mut u64) -> NvStatus {
    if !out.is_null() { unsafe { *out = 0 }; }
    NV_ERR_NOT_SUPPORTED
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_acpi_methods_init(handles: *mut u32) {
    if !handles.is_null() { unsafe { *handles = 0 }; }
}
#[unsafe(no_mangle)] pub extern "C" fn nv_acpi_methods_uninit() {}
#[unsafe(no_mangle)]
pub extern "C" fn nv_acpi_dsm_method(
    _nv: *mut c_void, _guid: *mut u8, _rev: u32, _nvpcf: u8, _subfn: u32,
    _in_p: *mut c_void, _in_sz: u16, _out_st: *mut u32, _out_p: *mut c_void, _out_sz: *mut u16,
) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_acpi_get_powersource(ac_plugged: *mut u32) -> NvStatus {
    if !ac_plugged.is_null() { unsafe { *ac_plugged = 1 }; }
    NV_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_get_screen_info(
    nv: *mut c_void,
    phys: *mut u64, width: *mut u32, height: *mut u32, depth: *mut u32, pitch: *mut u32, size: *mut u64,
) {
    unsafe {
        if !phys.is_null() { *phys = 0; }
        if !width.is_null() { *width = 0; }
        if !height.is_null() { *height = 0; }
        if !depth.is_null() { *depth = 0; }
        if !pitch.is_null() { *pitch = 0; }
        if !size.is_null() { *size = 0; }
    }
    let _ = nv;
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_get_device_memory_config(
    _nv: *mut c_void, _a: *mut u64, _b: *mut u64, _c: *mut u64, _d: *mut u64, _e: *mut u32, _f: *mut i32,
) -> NvStatus { NV_ERR_NOT_SUPPORTED }

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_is_gpu_accessible(nv: *mut c_void) -> u8 {
    if nv.is_null() { return 0 }
    let dev = unsafe { NvDevice::from_nv(nv) };
    (!dev.removed.load(Ordering::Acquire)) as u8
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_get_adapter_state(domain: u32, bus: u8, slot: u8) -> *mut c_void {
    if domain != 0 { return core::ptr::null_mut() }
    dev::find_gpu_by_bdf(bus, slot)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_match_gpu_os_info(nv: *mut c_void, os_info: *mut c_void) -> u8 {
    dev::match_gpu_os_info(nv, os_info) as u8
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_set_safe_to_mmap_locked(nv: *mut c_void, safe: u8) {
    if !nv.is_null() { unsafe { NvDevice::from_nv(nv) }.safe_to_mmap.store(safe != 0, Ordering::Release); }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_get_all_mappings_revoked_locked(nv: *mut c_void) -> u8 {
    if nv.is_null() { return 1 }
    unsafe { NvDevice::from_nv(nv) }.all_mappings_revoked.load(Ordering::Acquire) as u8
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_revoke_gpu_mappings(nv: *mut c_void) -> NvStatus {
    if nv.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let d = unsafe { NvDevice::from_nv(nv) };
    if d.is_ctl() { return NV_ERR_NOT_SUPPORTED }
    d.all_mappings_revoked.store(true, Ordering::Release);
    NV_OK
}
#[unsafe(no_mangle)] pub extern "C" fn nv_get_current_irq_type(_nv: *mut c_void) -> u32 { 6 }
#[unsafe(no_mangle)] pub extern "C" fn nv_get_current_irq_priv_data(_nv: *mut c_void, _p: *mut u32) -> NvStatus { NV_ERR_GENERIC }
#[unsafe(no_mangle)] pub extern "C" fn nv_schedule_uvm_isr(_nv: *mut c_void) {}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_dev_vprintf(nv: *mut c_void, _level: u32, fmt: *const u8, mut args: core::ffi::VaList) -> i32 {
    if nv.is_null() || fmt.is_null() { return 0 }
    let d = unsafe { NvDevice::from_nv(nv) };
    crate::print!("nvidia 0000:{:02x}:{:02x}.{}: ", d.pci_bus, d.pci_dev, d.pci_func);
    print_c(fmt, &mut args);
    1
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_log_error(nv: *mut c_void, err_num: u32, fmt: *const u8, mut args: core::ffi::VaList) -> NvStatus {
    if !nv.is_null() {
        let d = unsafe { NvDevice::from_nv(nv) };
        crate::print!("NVRM: Xid (PCI:0000:{:02x}:{:02x}): {}, ", d.pci_bus, d.pci_dev, err_num);
    } else {
        crate::print!("NVRM: Xid {}: ", err_num);
    }
    if !fmt.is_null() { print_c(fmt, &mut args); }
    NV_OK
}
#[unsafe(no_mangle)] pub extern "C" fn nv_emit_tracepoint_gpu_op_event(_nv: *mut c_void, _ev: *const c_void) -> NvStatus { NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn nv_grdma_pci_topology_supported(_nv: *mut c_void, _peer: *mut c_void) -> u8 { 1 }
#[unsafe(no_mangle)] pub extern "C" fn nv_get_updated_emu_seg(_start: *mut u32, _end: *mut u32) {}
#[unsafe(no_mangle)] pub extern "C" fn os_device_vm_present() -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_get_reclaimable_memory_usage() -> u64 { 0 }

// ---- Blackwell DVSEC3 PDI, ACPI/PM/I2C/CXL/Crashlog/NUMA/Cgroup/UVM/DMA safe dGPU implementations ----
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_pci_read_gpu_pdi_from_dvsec(nv: *mut c_void, pdi: *mut u64) -> NvStatus {
    if nv.is_null() || pdi.is_null() { return NV_ERR_INVALID_ARGUMENT }
    let handle = unsafe { NV_STATE_HANDLE.read(nv as *const u8) };
    let Some(d) = unpack_pci_handle(handle) else { return NV_ERR_INVALID_ARGUMENT };
    // Walk PCIe extended capabilities (0x100..0x1000) looking for DVSEC (0x23) with
    // NVIDIA vendor ID (0x10de) and Designated ID 3 (GPU PDI, cap len >= 0x14).
    let mut off = 0x100u16;
    for _ in 0..64 {
        if off == 0 || off > 0xffc || (off & 3) != 0 { break }
        let hdr0 = d.r32(off);
        if hdr0 == 0 || hdr0 == 0xffff_ffff { break }
        if (hdr0 & 0xffff) == 0x23 && off <= 0x1000 - 0x14 {
            let hdr1 = d.r32(off + 4);
            let hdr2 = d.r32(off + 8);
            let vendor = (hdr1 & 0xffff) as u16;
            let len = (hdr1 >> 20) & 0xfff;
            let desig = (hdr2 & 0xffff) as u16;
            if vendor == NV_VENDOR && desig == 0x3 && len >= 0x14 {
                let lo = d.r32(off + 0xc) as u64;
                let hi = d.r32(off + 0x10) as u64;
                let val = (hi << 32) | lo;
                if val == 0 || val == u64::MAX { return NV_ERR_NOT_SUPPORTED }
                unsafe { *pdi = val };
                return NV_OK;
            }
        }
        off = ((hdr0 >> 20) & 0xffc) as u16;
    }
    NV_ERR_NOT_SUPPORTED
}
#[unsafe(no_mangle)] pub extern "C" fn nv_pci_cxl_set_caching(_nv: *mut c_void, _en: u8) {}

// ACPI optional methods (desktop dGPU: safely unsupported, matching Linux !CONFIG_ACPI stubs)
#[unsafe(no_mangle)] pub extern "C" fn nv_acpi_d3cold_dsm_for_upstream_port(_nv: *mut c_void, _g: *mut u8, _r: u32, _s: u32, _o: *mut u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_acpi_ddc_method(_nv: *mut c_void, _p: *mut c_void, _l: *mut u32, _b: u8) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_acpi_dod_method(_nv: *mut c_void, _p: *mut u32, _l: *mut u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_acpi_mux_method(_nv: *mut c_void, _p: *mut u32, _m: u32, _n: *const u8) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_acpi_rom_method(_nv: *mut c_void, _p: *mut u32, _l: *mut u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }

// Dynamic power / runtime PM (desktop dGPU stays always powered on)
#[unsafe(no_mangle)] pub extern "C" fn nv_dynamic_power_available(_nv: *mut c_void) -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nv_allow_runtime_suspend(_nv: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_disallow_runtime_suspend(_nv: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_indicate_idle(_nv: *mut c_void) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_indicate_not_idle(_nv: *mut c_void) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_idle_holdoff(_nv: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_audio_dynamic_power(_nv: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_s2idle_pm_configured() -> u8 { 0 }

// I2C Linux adapter bridge (matching Linux !CONFIG_I2C stubs in nv-i2c.c)
#[unsafe(no_mangle)] pub extern "C" fn nv_i2c_add_adapter(_nv: *mut c_void, _port: u32) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn nv_i2c_del_adapter(_nv: *mut c_void, _data: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_i2c_transfer(_nv: *mut c_void, _p: u32, _a: u8, _m: *mut c_void, _n: i32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_i2c_unregister_clients(_nv: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_i2c_bus_status(_nv: *mut c_void, _p: u32, _scl: *mut i32, _sda: *mut i32) -> NvStatus { NV_ERR_NOT_SUPPORTED }

// Crashlog / Tegra / IMEX / TDISP / NUMA / Attestation / Cgroups / IOMMU / UVM / Peer-DMA
#[unsafe(no_mangle)] pub extern "C" fn os_add_record_for_crashLog(_buf: *mut c_void, _sz: u32) {}
#[unsafe(no_mangle)] pub extern "C" fn os_delete_record_for_crashLog(_buf: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn os_get_tegra_platform(_p: *mut u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_tegra_igpu_perf_boost(_nv: *mut c_void, _en: u8, _d: u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_imex_channel_count() -> i32 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn os_imex_channel_get(_id: u64) -> i32 { -1 }
#[unsafe(no_mangle)] pub extern "C" fn os_is_tdisp_tdi_run_state(_nv: *mut c_void) -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn os_numa_memblock_size(_sz: *mut u64) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_get_numa_node_memory_usage(_n: i32, _f: *mut u64, _t: *mut u64) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_numa_add_gpu_memory(_nv: *mut c_void, _a: u64, _s: u64, _i: *mut u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_numa_remove_gpu_memory(_nv: *mut c_void, _a: u64, _s: u64, _i: u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_offline_page_at_address(_a: u64) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_read_device_certificate(_nv: *mut c_void, _i: u32, _b: *mut u8, _s: *mut u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_read_device_cert_digests(_nv: *mut c_void, _n: *mut u32, _d: *mut u8) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_iommu_sva_bind(_nv: *mut c_void, _m: *mut c_void, _p: *mut u32) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn os_iommu_sva_unbind(_h: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn os_call_vgpu_vfio(_nv: *mut c_void, _c: *mut c_void, _t: u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_inject_vgx_msi(_d: u16, _b: u8, _s: u8, _f: u8) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_cgroup_for_pid(_p: u32) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn os_cgroup_get(_c: *mut c_void) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn os_cgroup_get_from_fd(_fd: i32) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn os_cgroup_parent(_c: *mut c_void) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn os_cgroup_put(_c: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn os_dmem_cgroup_pool_state_put(_p: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn os_dmem_cgroup_register_region(_nv: *mut c_void, _n: *const u8, _s: u64, _o: *mut *mut c_void) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_dmem_cgroup_unregister_region(_r: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn os_dmem_cgroup_try_charge(_r: *mut c_void, _s: u64, _o: *mut *mut c_void) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn os_dmem_cgroup_uncharge(_p: *mut c_void, _s: u64) {}
#[unsafe(no_mangle)] pub extern "C" fn os_dmem_cgroup_state_evict_valuable(_r: *mut c_void, _s: *mut c_void, _o: u8, _h: *mut u8) -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nv_acquire_fabric_mgmt_cap(_fd: i32, _dup: *mut i32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_uvm_suspend() -> NvStatus { NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn nv_uvm_resume() -> NvStatus { NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn nv_schedule_uvm_drain_p2p(_u: *mut u8) -> NvStatus { NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn nv_schedule_uvm_resume_p2p(_u: *mut u8) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_get_dev_pagemap(_a: u64) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_put_dev_pagemap(_p: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_import_dma_buf(_d: *mut c_void, _b: *mut c_void, _l: *mut u64, _s: *mut *mut c_void, _p: *mut *mut c_void) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_release_dma_buf(_d: *mut c_void, _p: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_import_from_fd(_d: *mut c_void, _fd: i32, _l: *mut u64, _s: *mut *mut c_void, _p: *mut *mut c_void) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_import_sgt(_d: *mut c_void, _s: *mut c_void, _g: *mut c_void) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_release_sgt(_s: *mut c_void, _g: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_map_peer(_d: *mut c_void, _p: *mut c_void, _b: u8, _n: u64, _v: *mut u64) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_unmap_peer(_d: *mut c_void, _n: u64, _v: u64) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_register_sgt(_nv: *mut c_void, _p: *mut u64, _n: u64, _c: u32, _o: *mut *mut c_void, _s: *mut c_void, _g: *mut c_void, _i: u8) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_unregister_sgt(_nv: *mut c_void, _s: *mut *mut c_void, _g: *mut *mut c_void, _p: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_register_peer_io_mem(_nv: *mut c_void, _p: *mut u64, _n: u64, _o: *mut *mut c_void) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_unregister_peer_io_mem(_nv: *mut c_void, _p: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_init_sysmem_window_for_fabric_access(_d: *mut c_void, _a: u64, _l: u64) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_dma_destroy_sysmem_window_for_fabric_access(_d: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn nv_get_carveout_info(_nv: *mut c_void, _a: *mut u64, _s: *mut u64) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_get_egm_info(_nv: *mut c_void, _a: *mut u64, _s: *mut u64, _n: *mut i32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_get_disp_smmu_stream_ids(_nv: *mut c_void, _i: *mut u32, _c: *mut u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_get_num_dpaux_instances(_nv: *mut c_void, _c: *mut u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_get_syncpoint_aperture(_i: u32, _a: *mut u64, _s: *mut u64, _o: *mut u32) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_tegra_get_rm_interface_type(_nv: *mut c_void) -> u32 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nv_pci_tegra_pm_init(_nv: *mut c_void) -> NvStatus { NV_ERR_NOT_SUPPORTED }
#[unsafe(no_mangle)] pub extern "C" fn nv_pci_tegra_pm_deinit(_nv: *mut c_void) {}

// ============================================================================
// 6. PCI GPU Probe, MSI-X Interrupts & Adapter Bring-up
// ============================================================================

/// Top-half MSI-X/MSI interrupt handler for one NVIDIA GPU.
/// Serialized by `d.msix_isr_lock` across CPU cores (matching Linux `nvidia_isr_msix` in `nv.c:3059`).
fn gpu_irq_handler(_vec: u8, ctx: usize) {
    let nv_ptr = ctx as *mut c_void;
    let d = unsafe { NvDevice::from_nv(nv_ptr) };
    let (need_bh, fault_cnt) = {
        let _guard = d.msix_isr_lock.lock();
        let mut fault_cnt: u32 = 0;
        let _ = unsafe { rm_gpu_handle_mmu_faults(core::ptr::null_mut(), nv_ptr, &mut fault_cnt) };
        let mut need_bh: u32 = 0;
        let _handled = unsafe { rm_isr(core::ptr::null_mut(), nv_ptr, &mut need_bh) };
        (need_bh, fault_cnt)
    };
    if need_bh != 0 {
        d.bh_pending.store(true, Ordering::Release);
        d.bh_wq.wake_one();
    } else if fault_cnt != 0 {
        d.bh_unlocked_pending.store(true, Ordering::Release);
        d.bh_wq.wake_one();
    }
}

/// Spawn dedicated bottom-half thread for `rm_isr_bh` / `rm_isr_bh_unlocked`.
fn spawn_irq_bh_thread(d: &'static NvDevice) {
    let nv_addr = d.nv_ptr() as usize;
    kthread::spawn("nv_irq_bh", move || loop {
        let _ = wait_until(&[&d.bh_wq], None, || {
            if d.bh_pending.load(Ordering::Acquire) || d.bh_unlocked_pending.load(Ordering::Acquire) {
                Some(())
            } else {
                None
            }
        });
        if d.bh_pending.swap(false, Ordering::AcqRel) {
            unsafe { rm_isr_bh(core::ptr::null_mut(), nv_addr as *mut c_void) };
        }
        if d.bh_unlocked_pending.swap(false, Ordering::AcqRel) {
            unsafe { rm_isr_bh_unlocked(core::ptr::null_mut(), nv_addr as *mut c_void) };
        }
    });
}

/// Probe all PCI NVIDIA display controllers and initialize them with `nv-kernel.o`.
/// Opt-out via `nvidia.noprobe`; runs automatically whenever a real NVIDIA GPU is
/// present (or skipped cleanly in QEMU where zero NVIDIA PCI devices exist).
pub fn probe_gpus() {
    if crate::cmdline().split(' ').any(|a| a == "nvidia.noprobe") {
        crate::println!("nvidia: probe skipped by cmdline nvidia.noprobe");
        return;
    }
    let mut minor = 0u32;
    for pci in pci::devices() {
        if pci.vendor != NV_VENDOR || ((pci.class >> 16) & 0xff) != 0x03 { continue }
        let pci_class = ((pci.class >> 16) & 0xff) as u8;
        let pci_subclass = ((pci.class >> 8) & 0xff) as u8;
        crate::println!(
            "nvidia: probing {} {:04x}:{:04x} (subsys {:04x}:{:04x}) BAR0={:#x}({}M) BAR1={:#x}({}M)",
            pci.name(), pci.vendor, pci.device, pci.sub_vendor, pci.sub_device,
            pci.bars[0].addr, pci.bars[0].size >> 20, pci.bars[1].addr, pci.bars[1].size >> 20
        );

        let fw_ok = unsafe {
            rm_wait_for_bar_firewall(
                core::ptr::null_mut(), 0, pci.bus, pci.dev, pci.func, pci.device, pci.sub_device,
            )
        };
        if fw_ok == 0 {
            crate::println!("nvidia: {}: BAR firewall wait failed", pci.name());
            continue;
        }
        let sup = unsafe {
            rm_is_supported_pci_device(
                pci_class, pci_subclass, pci.vendor, pci.device, pci.sub_vendor, pci.sub_device, 0,
            )
        };
        if sup == 0 {
            crate::println!("nvidia: {}: unsupported PCI device", pci.name());
            continue;
        }

        let is_boot_vga = pci::boot_vga().as_deref() == Some(pci.name().as_str());
        pci.enable();

        let d = NvDevice::new_gpu(minor, pci.bus, pci.dev, pci.func);
        let nv = d.nv_ptr();

        // Populate nv_state_t fields required before rm_init_private_state
        unsafe {
            // cached_gpu_info.vbios_version = "??.??.??.??.??\0"
            const VB: &[u8] = b"??.??.??.??.??\0";
            const _: () = assert!(VB.len() <= NV_STATE_VBIOS_VERSION_LEN);
            core::ptr::copy_nonoverlapping(VB.as_ptr(), nv.add(NV_STATE_VBIOS_VERSION), VB.len());

            // pci_info
            let pi = nv.add(NV_STATE_PCI_INFO);
            NV_PCI_INFO_DOMAIN.write(pi, 0);
            NV_PCI_INFO_BUS.write(pi, pci.bus);
            NV_PCI_INFO_SLOT.write(pi, pci.dev);
            NV_PCI_INFO_FUNCTION.write(pi, pci.func);
            NV_PCI_INFO_VENDOR_ID.write(pi, pci.vendor);
            NV_PCI_INFO_DEVICE_ID.write(pi, pci.device);
            NV_STATE_SUBSYSTEM_ID.write(nv, pci.sub_device);
            NV_STATE_SUBSYSTEM_VENDOR.write(nv, pci.sub_vendor);
            NV_STATE_HANDLE.write(nv, pack_pci_handle(pci.bus, pci.dev, pci.func));
            NV_STATE_DMA_DEV.write_ptr(nv, d.dma_dev_ptr());
            NV_STATE_DMA_MASK.write(nv, 0xffff_ffff);
            NV_STATE_CPU_NUMA_NODE_ID.write(nv, -1);
            NV_STATE_PRIMARY_VGA.write(nv, is_boot_vga as u8);

            // Collect memory BARs into nv->bars[0..3] (REGS=0, FB=1, IMEM=2)
            let mut mmio_idx = 0usize;
            for (bar_slot, b) in pci.bars.iter().enumerate() {
                if !b.mmio || b.addr == 0 || b.size == 0 || mmio_idx >= NV_GPU_NUM_BARS { continue }
                let ap = nv.add(NV_STATE_BARS + mmio_idx * NV_APERTURE_SIZE);
                NV_APERTURE_CPU_ADDRESS.write(ap, b.addr);
                NV_APERTURE_LEN.write(ap, b.size);
                NV_APERTURE_OFFSET.write(ap, 0x10 + (bar_slot as u32) * 4); // PCI_BASE_ADDRESS_<bar_slot>
                mmio_idx += 1;
            }
            let regs_ap = nv.add(NV_STATE_BARS + NV_GPU_BAR_INDEX_REGS * NV_APERTURE_SIZE);
            let fb_ap = nv.add(NV_STATE_BARS + NV_GPU_BAR_INDEX_FB * NV_APERTURE_SIZE);
            NV_STATE_REGS.write_ptr(nv, regs_ap);
            NV_STATE_FB.write_ptr(nv, fb_ap);
        }

        if unsafe { rm_init_event_locks(core::ptr::null_mut(), nv as *mut c_void) } == 0 {
            crate::println!("nvidia: {}: rm_init_event_locks failed", pci.name());
            continue;
        }
        let st = unsafe { rm_is_supported_device(core::ptr::null_mut(), nv as *mut c_void) };
        if st != NV_OK {
            crate::println!("nvidia: {}: rm_is_supported_device -> {:#x}", pci.name(), st);
            unsafe { rm_destroy_event_locks(core::ptr::null_mut(), nv as *mut c_void) };
            continue;
        }
        if unsafe { rm_init_private_state(core::ptr::null_mut(), nv as *mut c_void) } == 0 {
            crate::println!("nvidia: {}: rm_init_private_state failed", pci.name());
            unsafe { rm_destroy_event_locks(core::ptr::null_mut(), nv as *mut c_void) };
            continue;
        }

        // CRITICAL for Blackwell/GSP: request GSP-RM firmware loading!
        unsafe { rm_set_rm_firmware_requested(core::ptr::null_mut(), nv as *mut c_void) };

        // Start per-GPU workqueue and bottom-half ISR worker
        let wq = NvWorkQueue::spawn("nv_gpu_wq");
        unsafe { NV_STATE_QUEUE.write_ptr(nv, wq) };
        spawn_irq_bh_thread(d);

        // Configure MSI-X (up to 9 vectors) or MSI fallback
        let nv_ctx = nv as usize;
        let allow_msix = unsafe { rm_is_msix_allowed(core::ptr::null_mut(), nv as *mut c_void) } != 0;
        let tbl_sz = pci.msix_table_size();
        let mut irq_ok = false;
        if allow_msix && tbl_sz > 0 {
            let want = tbl_sz.min(9);
            let mut vecs = Vec::with_capacity(want);
            for _ in 0..want {
                if let Some(v) = crate::irq::alloc_msi_ctx(gpu_irq_handler, nv_ctx) {
                    vecs.push(v);
                } else {
                    break;
                }
            }
            if !vecs.is_empty() && pci.enable_msix(&vecs) {
                d.flags().fetch_or(NV_FLAG_USES_MSIX, Ordering::AcqRel);
                unsafe { NV_STATE_INTERRUPT_LINE.write(nv, vecs[0] as u32) };
                crate::println!("nvidia: {}: enabled {} MSI-X vector(s) ({}..={})", pci.name(), vecs.len(), vecs[0], vecs[vecs.len() - 1]);
                irq_ok = true;
            } else {
                for v in vecs { crate::irq::free_msi(v); }
            }
        }
        if !irq_ok {
            if let Some(v) = crate::irq::alloc_msi_ctx(gpu_irq_handler, nv_ctx) {
                if pci.enable_msi(v) {
                    d.flags().fetch_or(NV_FLAG_USES_MSI, Ordering::AcqRel);
                    unsafe { NV_STATE_INTERRUPT_LINE.write(nv, v as u32) };
                    crate::println!("nvidia: {}: enabled MSI vector {}", pci.name(), v);
                    irq_ok = true;
                } else {
                    crate::irq::free_msi(v);
                }
            }
        }
        if !irq_ok {
            crate::println!("nvidia: {}: WARNING: no MSI-X/MSI vectors allocated", pci.name());
        }

        let req_fw = unsafe { NV_STATE_REQUEST_FIRMWARE.read(nv) };
        let flags_now = d.flags().load(Ordering::Acquire);
        crate::println!(
            "nvidia: {}: calling rm_init_adapter (GSP-RM boot, request_fw={}, flags={:#x})...",
            pci.name(), req_fw, flags_now
        );
        dev::add_gpu_early(d);
        // Clear & detach UEFI GOP firmware framebuffer right before rm_init_adapter so
        // BAR1 isn't touched once GSP-RM reclaims VRAM.
        if is_boot_vga {
            crate::println!("nvidia: {}: detaching firmware framebuffer before rm_init_adapter", pci.name());
            crate::fb::detach();
        }
        let ok = unsafe { rm_init_adapter(core::ptr::null_mut(), nv as *mut c_void) };
        crate::persist_log(
            b"/var/log/ferrite-nvidia.log",
            if ok != 0 { "\n[checkpoint] rm_init_adapter OK\n" } else { "\n[checkpoint] rm_init_adapter FAILED\n" },
        );
        if ok == 0 {
            crate::println!("nvidia: {}: rm_init_adapter FAILED", pci.name());
            dev::remove_gpu(d);
            unsafe {
                rm_disable_adapter(core::ptr::null_mut(), nv as *mut c_void);
                rm_shutdown_adapter(core::ptr::null_mut(), nv as *mut c_void);
                rm_destroy_event_locks(core::ptr::null_mut(), nv as *mut c_void);
                rm_free_private_state(core::ptr::null_mut(), nv as *mut c_void);
            }
            continue;
        }

        let _ = unsafe { rm_get_gpu_uuid_raw(core::ptr::null_mut(), nv as *mut c_void) };
        d.flags().fetch_or(NV_FLAG_INITIALIZED, Ordering::AcqRel);
        dev::publish_gpu(d);
        unsafe { rm_notify_gpu_addition(core::ptr::null_mut(), nv as *mut c_void) };
        crate::println!(
            "nvidia: {}: /dev/nvidia{} READY (gpu_id={:#x})",
            pci.name(), minor, dev::gpu_id(d)
        );
        minor += 1;
    }
}
