//! NVIDIA GPU bring-up: PCI probe, `nv_state_t` setup, `rm_init_adapter`,
//! MSI-X/MSI interrupts with the `rm_isr` top half and `rm_isr_bh` worker,
//! RM's PCI config-space hooks (`os_pci_*`), the DVSEC PDI read, and the
//! adapter-state queries RM makes about a probed GPU.
use alloc::{
    sync::Arc,
    vec::Vec,
};
use core::{
    ffi::c_void,
    sync::atomic::Ordering,
};
use crate::{
    pci::{self, Dev as PciDev},
    task::{kthread, wait::wait_uninterruptible},
};
use super::{
    dev::{self, NvDevice},
    layout::*,
    os::*,
    sched::NvWorkQueue,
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
}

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
        wait_uninterruptible(&[&d.bh_wq], || {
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
