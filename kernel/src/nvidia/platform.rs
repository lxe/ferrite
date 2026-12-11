//! RM's remaining OS hooks: in-memory temporary files, device logging, and
//! the ACPI, SMBIOS, power-management, I2C, NUMA, cgroup, Tegra and peer-DMA
//! entry points a desktop dGPU without those features answers "unsupported".
use alloc::{
    boxed::Box,
    vec,
    vec::Vec,
};
use core::ffi::c_void;
use crate::sync::SleepMutex;
use super::{
    dev::NvDevice,
    layout::*,
    os::*,
};


#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_create_dir_entry(_p: *mut c_void, _n: *const u8, _m: i32) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_create_file_entry(_p: *mut c_void, _n: *const u8, _m: i32) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_destroy_entry(_c: *mut c_void) {}
#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_validate_and_dup_fd(_c: *const c_void, _fd: i32) -> i32 { -1 }
#[unsafe(no_mangle)] pub extern "C" fn os_nv_cap_close_fd(_fd: i32) {}

struct TempBufFile { data: SleepMutex<Vec<u8>> }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_allocate_temporary_file(pp_file: *mut *mut c_void, size: u64) -> NvStatus {
    if pp_file.is_null() || size > 512 * 1024 * 1024 { return NV_ERR_NOT_SUPPORTED }
    let f = Box::new(TempBufFile { data: SleepMutex::new(vec![0u8; size as usize]) });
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
    // Mirror Linux `nv.c:nv_get_screen_info` (`NV_IS_CONSOLE_MAPPED`): report the
    // UEFI GOP `efifb` geometry when it resides inside this GPU's BAR1 aperture so
    // GSP-RM reserves that scanout region instead of scribbling over live VRAM.
    if nv.is_null() { return }
    let Some((fb_pa, fb_w, fb_h, fb_pitch, fb_sz)) = crate::fb::efi_info() else { return };
    let (bar1_base, bar1_len) = unsafe {
        let fb_ap = (nv as *const u8).add(NV_STATE_BARS + NV_GPU_BAR_INDEX_FB * NV_APERTURE_SIZE);
        (NV_APERTURE_CPU_ADDRESS.read(fb_ap), NV_APERTURE_LEN.read(fb_ap))
    };
    let fb_end = fb_pa.saturating_add(fb_sz as u64);
    let bar1_end = bar1_base.saturating_add(bar1_len);
    if bar1_len > 0 && fb_pa >= bar1_base && fb_end <= bar1_end {
        unsafe {
            if !phys.is_null() { *phys = fb_pa; }
            if !width.is_null() { *width = fb_w; }
            if !height.is_null() { *height = fb_h; }
            if !depth.is_null() { *depth = 32; }
            if !pitch.is_null() { *pitch = fb_pitch; }
            if !size.is_null() { *size = fb_sz as u64; }
        }
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_get_device_memory_config(
    _nv: *mut c_void, _a: *mut u64, _b: *mut u64, _c: *mut u64, _d: *mut u64, _e: *mut u32, _f: *mut i32,
) -> NvStatus { NV_ERR_NOT_SUPPORTED }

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
