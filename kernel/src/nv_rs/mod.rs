//! NVIDIA GPUs through nvdriver's clean-room Rust core (github.com/nvdriver/nvdriver,
//! MIT): Ferrite's OS adapter. See docs/research/nvidia/nvdriver-architecture.md.
//!
//! Always built: a read-only probe of every NVIDIA display controller's BAR0
//! (`PMC_BOOT_0/42`, VRAM size, Blackwell FSP boot status) that touches neither
//! the display nor the GOP framebuffer.
//!
//! With `--features nvdriver` (nv-rs-abi + nv-rs-core, compiled by build.rs):
//! - `Bar0Io` implements `nv_rs_core::gpu::registers::RegisterIo`;
//! - `gsp`: GB20x (RTX 50) bring-up: FSP chain of trust -> GSP-FMC -> WPR2 ->
//!   GSP-RM, its RPC queues, and the LIBOS log rings;
//! - `dev`: `/dev/nvidiactl`, `/dev/nvidiaN`, `/dev/nvidia-uvm` through
//!   `nv_rs_core::{rmapi::escape, transport, rm, uvm}`, plus `/proc/driver/nvidia`
//!   and `/sys/module/{nvidia,nvidia_uvm}/initstate`;
//! - `mock`: a software GB202 behind `RegisterIo` (cmdline `nv_rs.mock`) that
//!   plays the FSP, GSP-FMC and GSP-RM sides, for QEMU (scripts/nvdriver-smoke.sh).
//!
//! Booting a real GPU is opt-in (cmdline `nv_rs.boot`): once GSP-RM owns the GPU
//! the firmware's GOP framebuffer on it is gone.
use alloc::vec::Vec;
use crate::pci::Dev;
use crate::sync::SpinLock;

#[cfg(feature = "nvdriver")]
mod dev;
#[cfg(feature = "nvdriver")]
mod dma;
#[cfg(feature = "nvdriver")]
mod gsp;
#[cfg(feature = "nvdriver")]
mod mock;

const NV_VENDOR: u16 = 0x10de;
// Published architectural offsets (open-gpu-kernel-modules, nvdriver; MIT)
const NV_PMC_BOOT_0: u32 = 0x0000_0000;
const NV_PMC_BOOT_42: u32 = 0x0000_0a00;
const NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE: u32 = 0x0010_0ce0;
/// `NV_USABLE_FB_SIZE_IN_MB` (Ampere and later).
const NV_USABLE_FB_SIZE_IN_MB: u32 = 0x0011_83a4;
const NV_THERM_I2CS_SCRATCH_FSP_BOOT_COMPLETE: u32 = 0x00ad_00bc;

/// The 16 MiB BAR0 register aperture of one NVIDIA GPU, mapped uncached.
pub struct Bar0Io { base: u64, size: u64 }

impl Bar0Io {
    pub fn map(pci: &Dev) -> Option<Self> {
        let b0 = &pci.bars[0];
        if !b0.mmio || b0.addr == 0 || b0.size < 0x0100_0000 { return None }
        let size = 0x0100_0000;
        Some(Self { base: pci.map_bar(0, 0, size), size })
    }
    fn ok(&self, off: u32) -> bool { off & 3 == 0 && off as u64 + 4 <= self.size }
    pub fn rd(&self, off: u32) -> Option<u32> {
        self.ok(off).then(|| unsafe { core::ptr::read_volatile((self.base + off as u64) as *const u32) })
    }
    pub fn wr(&self, off: u32, v: u32) -> bool {
        self.ok(off) && { unsafe { core::ptr::write_volatile((self.base + off as u64) as *mut u32, v) }; true }
    }
}

/// x86-64 PCIe DMA is cache coherent, so `publish_cmdq`/`refresh_msgq` stay no-ops.
#[cfg(feature = "nvdriver")]
impl nv_rs_core::gpu::registers::RegisterIo for Bar0Io {
    fn read32(&mut self, off: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        // a GPU that fell off the bus reads all ones (NV_ERR_GPU_IS_LOST)
        match self.rd(off) { Some(u32::MAX) | None => Err(nv_rs_abi::NvStatus(0x0f)), Some(v) => Ok(v) }
    }
    fn write32(&mut self, off: u32, v: u32) -> Result<(), nv_rs_abi::NvStatus> {
        if self.wr(off, v) { Ok(()) } else { Err(nv_rs_abi::NvStatus::INVALID_ARGUMENT) }
    }
}

#[derive(Clone, Copy)]
pub struct GpuInfo {
    pub bus: u8, pub dev: u8, pub func: u8,
    pub device_id: u16,
    pub boot0: u32, pub boot42: u32,
    pub arch: u8, pub impl_id: u8,
    pub vram_mib: u64,
    pub fsp_boot_complete: u32,
}

static GPUS: SpinLock<Vec<GpuInfo>> = SpinLock::new(Vec::new());

fn arch_name(arch: u8) -> &'static str {
    match arch {
        0x14 => "Volta", 0x16 => "Turing", 0x17 => "Ampere", 0x18 => "Hopper",
        0x19 => "Ada", 0x1a | 0x1b => "Blackwell", 0x1c => "Rubin", _ => "Unknown",
    }
}

/// VRAM in MiB: `NV_USABLE_FB_SIZE_IN_MB` from Ampere on, else the
/// `LOCAL_MEMORY_RANGE` magnitude/scale (with the ECC 15/16 factor).
fn vram_mib(io: &Bar0Io, arch: u8) -> u64 {
    let valid = |v: &u32| *v != 0 && *v != u32::MAX && v >> 20 != 0xbad;
    if arch >= 0x17 {
        if let Some(mb) = io.rd(NV_USABLE_FB_SIZE_IN_MB).filter(valid) { return mb as u64 }
    }
    let Some(r) = io.rd(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE).filter(valid) else { return 0 };
    let mib = (((r >> 4) & 0x3f) as u64) << (r & 0xf);
    if r & (1 << 30) != 0 { mib / 16 * 15 } else { mib }
}

pub fn probe() {
    for pci in crate::pci::devices() {
        if pci.vendor != NV_VENDOR || (pci.class >> 16) & 0xff != 0x03 { continue }
        let Some(io) = Bar0Io::map(pci) else { continue };
        let boot0 = io.rd(NV_PMC_BOOT_0).unwrap_or(0);
        if boot0 == 0 || boot0 == u32::MAX { continue }
        let boot42 = io.rd(NV_PMC_BOOT_42).unwrap_or(0);
        let arch = ((boot42 >> 24) & 0x3f) as u8;
        let impl_id = ((boot42 >> 20) & 0x0f) as u8;
        let fsp_boot_complete = if arch >= 0x1b { io.rd(NV_THERM_I2CS_SCRATCH_FSP_BOOT_COMPLETE).unwrap_or(0) } else { 0 };
        let info = GpuInfo {
            bus: pci.bus, dev: pci.dev, func: pci.func, device_id: pci.device,
            boot0, boot42, arch, impl_id, vram_mib: vram_mib(&io, arch), fsp_boot_complete,
        };
        GPUS.lock().push(info);
        crate::println!(
            "nv_rs: {} {:04x}:{:04x} {} (arch={:#x} impl={:#x} boot42={:#x}) vram={} MiB fsp_status={:#x} bar1={:#x} ({} MiB)",
            pci.name(), pci.vendor, pci.device, arch_name(arch), arch, impl_id, boot42,
            info.vram_mib, fsp_boot_complete, pci.bars[1].addr, pci.bars[1].size >> 20
        );
    }
}

/// After the root filesystem is mounted (firmware comes from /lib/firmware):
/// boot GPUs if asked, then create the device nodes and /proc, /sys entries.
#[cfg(feature = "nvdriver")]
pub fn init() {
    let arg = |a: &str| crate::cmdline().split(' ').any(|x| x == a);
    if arg("nv_rs.mock") {
        dev::add_gpu(mock::run());
    } else if arg("nv_rs.boot") {
        for pci in crate::pci::devices() {
            if pci.vendor != NV_VENDOR || (pci.class >> 16) & 0xff != 0x03 { continue }
            let Some(io) = Bar0Io::map(pci) else { continue };
            pci.enable();
            if crate::pci::boot_vga().as_deref() == Some(pci.name().as_str()) {
                crate::println!("nv_rs: {}: the firmware framebuffer goes away now; the rest of this log is in /proc/kmsg", pci.name());
                crate::fb::detach();
            }
            match gsp::Gsp::boot(io, &gsp::PciFacts::of(pci)) {
                Ok(g) => dev::add_gpu(Some(alloc::boxed::Box::new(g))),
                Err(e) => crate::println!("nv_rs: {}: GSP boot failed: {:?}", pci.name(), e),
            }
        }
    }
    dev::init();
}
