//! Module parameters (NVreg_*): Linux's nv_parms table from nv-reg.h with
//! the same defaults, the registry seeding os_registry_init does with them
//! (os-registry.c), and the text of /proc/driver/nvidia/params
//! (nv_procfs_read_params in nv-procfs.c), which libcuda reads.
#![allow(non_upper_case_globals)]
use alloc::format;
use alloc::string::String;
use core::ffi::c_void;
use super::{layout::NV_OK, os::*};

/// (name, default). Order and names follow nv_parms[] in nv-reg.h.
/// Two ferrite choices differ from Linux's defaults: ModifyDeviceFiles is 0
/// because ferrite creates /dev/nvidia* itself (there is no nvidia-modprobe),
/// and PreserveVideoMemoryAllocations stays at its source default (2, auto).
const DEFAULTS: [(&str, u32); 41] = [
    ("ResmanDebugLevel\0", !0),
    ("RmLogonRC\0", 1),
    ("ModifyDeviceFiles\0", 0),
    ("DeviceFileUID\0", 0),
    ("DeviceFileGID\0", 0),
    ("DeviceFileMode\0", 0o666),
    ("InitializeSystemMemoryAllocations\0", 1),
    ("EnableMSI\0", 1),
    ("EnablePCIeGen3\0", 0),
    ("MemoryPoolSize\0", 0),
    ("KMallocHeapMaxSize\0", 0),
    ("VMallocHeapMaxSize\0", 0),
    ("IgnoreMMIOCheck\0", 0),
    ("EnableStreamMemOPs\0", 0),
    ("EnableNUMA\0", 0),
    ("NvLinkDisable\0", 0),
    ("RmProfilingAdminOnly\0", 1),
    ("PreserveVideoMemoryAllocations\0", 2),
    ("UseKernelSuspendNotifiers\0", 1),
    ("EnableS0ixPowerManagement\0", 0),
    ("S0ixPowerManagementVideoMemoryThreshold\0", 256),
    ("DynamicPowerManagement\0", 0),
    ("DynamicPowerManagementVideoMemoryThreshold\0", 200),
    ("TegraGpuPgMask\0", !0),
    ("RegisterPCIDriver\0", 1),
    ("EnablePCIeErrorRecovery\0", 1),
    ("EnablePCIERelaxedOrderingMode\0", 0),
    ("EnableResizableBar\0", 0),
    ("EnableGpuFirmware\0", 0x12),
    ("EnableGpuFirmwareLogs\0", 2),
    ("RmNvlinkBandwidthLinkCount\0", 0),
    ("EnableDbgBreakpoint\0", 0),
    ("OpenRmEnableUnsupportedGpus\0", 1),
    ("DmaRemapPeerMmio\0", 1),
    ("ImexChannelCount\0", 2048),
    ("CreateImexChannel0\0", 0),
    ("EnableSystemMemoryPools\0", 0x211),
    ("OsEnableCxlSupport\0", 0),
    ("EnableDebuggerInterface\0", 0),
    ("GpuInitOnProbe\0", 2),
    ("", 0),
];
const N: usize = DEFAULTS.len() - 1;

static mut VALUES: [u32; N] = {
    let mut v = [0u32; N];
    let mut i = 0;
    while i < N { v[i] = DEFAULTS[i].1; i += 1; }
    v
};

#[repr(C)] pub struct NvParm { name: *const u8, data: *mut u32 }
const _: () = assert!(
    size_of::<NvParm>() == super::layout::NV_PARM_SIZE
        && core::mem::offset_of!(NvParm, data) == super::layout::NV_PARM_DATA
);
unsafe impl Sync for NvParm {}

/// nv_parm_t nv_parms[]: the RM core walks it (rm_parse_option_string).
#[unsafe(no_mangle)]
pub static nv_parms: [NvParm; N + 1] = {
    const NONE: NvParm = NvParm { name: core::ptr::null(), data: core::ptr::null_mut() };
    let mut t = [NONE; N + 1];
    let mut i = 0;
    while i < N {
        t[i] = NvParm { name: DEFAULTS[i].0.as_ptr(), data: unsafe { (&raw mut VALUES as *mut u32).add(i) } };
        i += 1;
    }
    t
};

unsafe extern "C" {
    fn rm_write_registry_dword(sp: *mut c_void, nv: *mut c_void, name: *const u8, data: u32) -> NvStatus;
}

pub fn get(name: &str) -> u32 {
    DEFAULTS[..N].iter().position(|(n, _)| n.trim_end_matches('\0') == name)
        .map(|i| unsafe { (&raw const VALUES as *const u32).add(i).read_volatile() }).unwrap_or(0)
}

/// os_registry_init: seed the RM registry with every parameter, as Linux
/// does at module load. No RegistryDwords/RmMsg strings are set.
#[unsafe(no_mangle)]
pub extern "C" fn os_registry_init() -> NvStatus {
    for p in &nv_parms[..N] {
        unsafe { rm_write_registry_dword(core::ptr::null_mut(), core::ptr::null_mut(), p.name, *p.data) };
    }
    NV_OK
}

/// /proc/driver/nvidia/params, byte for byte in Linux's format.
pub fn proc_params() -> String {
    let mut s = String::new();
    for (i, (n, _)) in DEFAULTS[..N].iter().enumerate() {
        let v = unsafe { (&raw const VALUES as *const u32).add(i).read_volatile() };
        s += &format!("{}: {}\n", n.trim_end_matches('\0'), v);
    }
    s += &format!("CoherentGPUMemoryMode: \"{}\"\n", if get("EnableNUMA") == 1 { "numa" } else { "driver" });
    for k in ["RegistryDwords", "RegistryDwordsPerDevice", "RegistryBinaryFilePerDevice", "RmMsg", "GpuBlacklist", "TemporaryFilePath", "ExcludedGpus"] {
        s += &format!("{k}: \"\"\n");
    }
    s
}
