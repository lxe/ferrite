//! NVIDIA's RM core (`nv-kernel.o`) and NVKMS display engine (`nv-modeset-kernel.o`)
//! from NVIDIA's 620.73.04 open GPU kernel modules hosted directly in Ferrite.
//!
//! - `os`: core RM OS interface (alloc, locks, printf, timers, MMIO, usercopy).
//! - `gpu`: PCI probe, `rm_init_adapter`, MSI-X interrupts, `os_pci_*`.
//! - `mem`: `nv_alloc_t` page allocations, kernel/user mappings, DMA.
//! - `sched`: nano timers, RC watchdog, wait queues, workqueues.
//! - `firmware`: GSP firmware loader; `platform`: temp files, logging, and
//!   the ACPI/PM/NUMA/cgroup hooks a desktop dGPU answers "unsupported".
//! - `dev`: `/dev/nvidiactl`, `/dev/nvidiaN`, `/dev/nvidia-uvm`, per-file mmap
//!   contexts, and GPU registry.
//! - `modeset`: all 61 `nvkms_*` OS callbacks, `/dev/nvidia-modeset` (`195:254`),
//!   `nvKmsModuleLoad()`, and `NvKmsKapiFunctionsTable`.
//! - `drm_nv`: `nvidia-drm` KMS + Atomic + GEM + `dma-buf` + `syncobj` driver
//!   driving `/dev/dri/card0` & `/dev/dri/renderD128` via `nvKmsKapi`.
use alloc::sync::Arc;
use core::ffi::c_void;
use crate::sync::Once;

pub mod os;
pub mod glue;
pub mod params;
pub mod dev;
pub mod mem;
pub mod gpu;
pub mod firmware;
pub mod sched;
pub mod platform;
pub mod modeset;
pub mod drm_nv;

/// NVIDIA's struct layouts, constants and version, generated from its headers by layout.c.
pub mod layout;

// Retpoline & return thunks nv-kernel.o and nv-modeset-kernel.o were compiled
// against. Raptor Lake has eIBRS, so plain jmp/ret is what Linux patches to.
core::arch::global_asm!(r#"
.text
.irp reg, rax, rbx, rcx, rdx, rsi, rdi, rbp, r8, r9, r10, r11, r12, r13, r14, r15
.globl __x86_indirect_thunk_\reg
__x86_indirect_thunk_\reg:
    jmp *%\reg
.endr
.globl __x86_return_thunk
__x86_return_thunk:
    ret
"#, options(att_syntax));

#[unsafe(no_mangle)]
extern "C" fn nv_missing(name: *const u8) -> ! {
    let mut n = 0;
    while unsafe { *name.add(n) } != 0 { n += 1; }
    let s = core::str::from_utf8(unsafe { core::slice::from_raw_parts(name, n) }).unwrap_or("?");
    let msg = alloc::format!("\n[NV_MISSING] unimplemented RM/NVKMS import: {s}\n");
    crate::persist_log(b"/var/log/ferrite-panic.log", &msg);
    panic!("nvidia: RM/NVKMS core called unimplemented import {s}");
}

unsafe extern "C" {
    fn rm_init_rm(sp: *mut c_void) -> u8;
    static pNVRM_ID: *const u8;
}

static GPUS_PROC_DIR: Once<Arc<dyn crate::fs::Inode>> = Once::new();

pub fn init() {
    crate::klog::stage(4, 5, &alloc::format!("GPU & DISPLAY (NVIDIA {} GSP-RM + NVKMS)", layout::NV_VERSION));
    crate::println!("nvidia: initializing RM/NVKMS in kthread (irq={}, tid={})", crate::arch::cpu::irq_enabled(), crate::task::current().tid);
    let ok = unsafe { rm_init_rm(core::ptr::null_mut()) };
    crate::println!("nvidia: rm_init_rm -> {}", ok != 0);
    if ok == 0 {
        crate::persist_log(b"/var/log/ferrite-nvidia.log", "\n[checkpoint] rm_init_rm FAILED\n");
        return;
    }
    dev::TRACE.store(crate::cmdline().split(' ').any(|a| a == "nvtrace"), core::sync::atomic::Ordering::Relaxed);
    dev::init();
    procfs();
    sysfs();
    gpu::probe_gpus();
    modeset::init();
    drm_nv::init();
    crate::persist_log(b"/var/log/ferrite-nvidia.log", "\n[checkpoint] nvidia::init complete\n");
}

fn cstr(p: *const u8) -> &'static str {
    let mut n = 0;
    while unsafe { *p.add(n) } != 0 { n += 1; }
    core::str::from_utf8(unsafe { core::slice::from_raw_parts(p, n) }).unwrap_or("?")
}

fn put(dir: &Arc<dyn crate::fs::Inode>, name: &[u8], data: &[u8]) {
    if let Ok(f) = dir.create(name, crate::fs::S_IFREG | 0o444, 0) {
        let _ = f.write_at(0, &crate::fs::IoSrc::K(data), None);
    }
}

/// Populate `/proc/driver/nvidia/gpus/0000:bb:dd.f/information` when a GPU initializes.
pub fn register_gpu_proc(d: &dev::NvDevice) {
    let Some(gpus_dir) = GPUS_PROC_DIR.try_get() else { return };
    let bdf = alloc::format!("0000:{:02x}:{:02x}.{}", d.pci_bus, d.pci_dev, d.pci_func);
    let Ok(gdir) = gpus_dir.create(bdf.as_bytes(), crate::fs::S_IFDIR | 0o555, 0) else { return };
    let info = alloc::format!(
        "Model: \t\t NVIDIA GPU\nIRQ:   \t\t 0\nGPU UUID: \t GPU-00000000-0000-0000-0000-000000000000\nBus Location: \t {}\nDevice Minor: \t {}\n",
        bdf, d.minor
    );
    put(&gdir, b"information", info.as_bytes());
}

/// `/proc/driver/nvidia/{params,version,gpus/}`.
fn procfs() {
    use crate::fs::{Inode, S_IFDIR};
    let driver: Arc<dyn Inode> = crate::fs::tmpfs::TmpDir::new_root_mode(0o555);
    let Ok(nv) = driver.create(b"nvidia", S_IFDIR | 0o555, 0) else { return };
    put(&nv, b"params", params::proc_params().as_bytes());
    let version = alloc::format!("NVRM version: {}\nGCC version:  ferrite (rustc)\n", cstr(unsafe { pNVRM_ID }));
    put(&nv, b"version", version.as_bytes());
    if let Ok(gdir) = nv.create(b"gpus", S_IFDIR | 0o555, 0) {
        GPUS_PROC_DIR.set(gdir);
    }
    crate::fs::proc::register_root_entry("driver", driver);
}

/// `/sys/module/{nvidia,nvidia_modeset,nvidia_drm,nvidia_uvm}/initstate`.
fn sysfs() {
    use crate::fs::S_IFDIR;
    let Ok(module) = crate::sysfs::root().lookup(b"module") else { return };
    for m in [&b"nvidia"[..], b"nvidia_modeset", b"nvidia_drm", b"nvidia_uvm"] {
        if let Ok(d) = module.create(m, S_IFDIR | 0o755, 0) {
            put(&d, b"initstate", b"live\n");
            if m == b"nvidia" {
                put(&d, b"version", alloc::format!("{}\n", layout::NV_VERSION).as_bytes());
            }
            if m == b"nvidia_drm" {
                if let Ok(p) = d.create(b"parameters", S_IFDIR | 0o755, 0) {
                    put(&p, b"modeset", b"Y\n");
                    put(&p, b"fbdev", b"Y\n");
                }
            }
        }
    }
}
