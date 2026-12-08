//! RM's memory OS hooks: `nv_alloc_t` page allocations (contiguous and
//! scatter-gather), aliases, kernel and user mappings, user page pinning
//! (`os_lock_user_pages`, `nv_register_user_pages`), and identity DMA mapping
//! (bus address == physical address on x86-64 without IOMMU remapping).
use alloc::{
    boxed::Box,
    vec::Vec,
};
use core::{
    ffi::c_void,
    sync::atomic::{AtomicI32, Ordering},
};
use crate::mm::{frame, p2v, paging::{self, PCD, PWT}, vm::Mm, PAGE_SIZE};
use super::{
    layout::*,
    os::*,
};


/// Our OS-private `nv_alloc_t` stored in `*priv_data` by `nv_alloc_pages`,
/// `nv_alias_pages`, `nv_register_phys_pages`, and `nv_register_user_pages`.
pub struct NvAlloc {
    /// Physical addresses of every 4 KiB page.
    pub phys: Vec<u64>,
    /// Buddy allocation order if allocated as a single contiguous run (`Some(order)`).
    pub contig_order: Option<usize>,
    /// `NV_MEMORY_CACHED`, `NV_MEMORY_UNCACHED` or `NV_MEMORY_WRITECOMBINED`.
    pub cache_type: u32,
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
