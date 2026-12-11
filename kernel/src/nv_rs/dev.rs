//! `/dev/nvidiactl`, `/dev/nvidiaN` and `/dev/nvidia-uvm` over nv-rs-core, plus
//! `/proc/driver/nvidia` and `/sys/module/{nvidia,nvidia_uvm}/initstate`.
//!
//! The OS side only copies blocks in and out of user memory; every decision is
//! nv-rs-core's: escape routing and size checks (`rmapi::escape::route`),
//! `NV_ESC_CHECK_VERSION_STR` and the other OS escapes (`rmapi::client`,
//! `rmapi::system`), RM alloc/control/free framing (`transport::dispatch`), the
//! per-file client namespace (`rm::PerFileRm`) and the UVM file state machine
//! (`uvm::va_space::KernelFile`).
//!
//! What sits behind them today is nv-rs-core's `NoHardware` resource backend:
//! RM clients work, GPU classes answer NV_ERR_NOT_SUPPORTED, as nvdriver does
//! with no GPU bound. Forwarding GPU objects to a running GSP-RM needs the
//! `GSP_RM_ALLOC`/`GSP_RM_CONTROL` routing of nvdriver's Linux glue
//! (kernel/gsp_route.rs), which nv-rs-core does not export.
use alloc::{boxed::Box, format, string::String, sync::Arc, vec, vec::Vec};
use core::any::Any;
use nv_rs_abi::{IoctlXfer, NvStatus, PciInfo, Wire};
use nv_rs_core::rm::{NoHardware, PerFileRm};
use nv_rs_core::rmapi::{client, escape, system};
use nv_rs_core::uvm::gpu_ops::Unavailable;
use nv_rs_core::uvm::ioctl::{route_of, MappingAttributes};
use nv_rs_core::uvm::va_space::{Backend, ChannelInfo, ChannelResource, ChannelStop, Environment, GpuProperties, KernelFile, Protection, RmUserObject};
use crate::errno::*;
use crate::fs::{alloc_ino, File, Inode, Stat, S_IFCHR, S_IFDIR};
use crate::mm::uaccess::{copy_from_user, copy_to_user};
use crate::sync::SpinLock;

const NV_MAJOR: u64 = 195;
const NV_CTL_MINOR: u64 = 255;
/// nvidia-uvm takes a dynamic major on Linux; this is the one ferrite's existing
/// `--features nvidia` layer uses.
const UVM_MAJOR: u64 = 237;
const NV_IOCTL_XFER_CMD: u32 = 211;
const NV_MAX_DEVICES: usize = 32;

/// A GPU whose GSP-RM is up (`gsp::Gsp` over real BAR0 or the mock).
pub trait Gpu: Send {
    fn drain_logs(&mut self);
    fn summary(&self) -> String;
}
impl<I: nv_rs_core::gpu::registers::RegisterIo + Send> Gpu for super::gsp::Gsp<I> {
    fn drain_logs(&mut self) { super::gsp::Gsp::drain_logs(self) }
    fn summary(&self) -> String { format!("Model:\t\t {:?} ({:#x}:{:#x})\nFB Memory:\t {} MiB\nGSP-RM:\t\t {}\n", self.profile.family, self.profile.boot42_arch, self.profile.boot42_impl, self.fb_mib, super::gsp::RELEASE.fw_version()) }
}

static GPUS: SpinLock<Vec<Box<dyn Gpu>>> = SpinLock::new(Vec::new());
/// The LIBOS log words drained so far (`/proc/driver/nvidia/libos`), newest last.
static LIBOS: SpinLock<Vec<(&'static [u8], u64)>> = SpinLock::new(Vec::new());
const LIBOS_KEEP: usize = 16384;

pub fn add_gpu(g: Option<Box<dyn Gpu>>) { if let Some(g) = g { GPUS.lock().push(g) } }

pub fn log_words(ring: &'static [u8], words: &[u64]) {
    let mut l = LIBOS.lock();
    l.extend(words.iter().map(|&w| (ring, w)));
    let n = l.len();
    if n > LIBOS_KEEP { l.drain(..n - LIBOS_KEEP); }
}

/// The ROOT client plus whatever objects one open file allocates.
type Rm = PerFileRm<256, NoHardware>;

struct NvFile { ino: u64, rdev: u64, rm: SpinLock<Box<Rm>>, sys_params: SpinLock<u64> }

impl NvFile {
    fn control(&self) -> bool { self.rdev & 0xff == NV_CTL_MINOR }

    /// One escape with its `size`-byte block at user address `arg`.
    fn escape(&self, nr: u32, size: usize, arg: u64) -> KResult<i64> {
        let mut top = vec![0u8; size];
        copy_from_user(&mut top, arg)?;
        let rc = match nr {
            NV_IOCTL_XFER_CMD => {
                let x = IoctlXfer::decode(&top).map_err(|_| EINVAL)?;
                if x.cmd == NV_IOCTL_XFER_CMD { return Err(EINVAL) }
                return self.escape(x.cmd, x.size as usize, x.ptr);
            }
            system::ESC_CHECK_VERSION_STR if self.control() => client::global_version_store().perform_version_check(&mut top, None, |_| true),
            system::ESC_CARD_INFO => self.card_info(&mut top),
            system::ESC_SYS_PARAMS => system::sys_params(&mut self.sys_params.lock(), &top),
            system::ESC_WAIT_OPEN_COMPLETE => system::wait_open_complete(&mut top),
            system::ESC_ATTACH_GPUS_TO_FD => 0,
            escape::RM_ALLOC | escape::RM_CONTROL | escape::RM_FREE => self.rm(nr, &mut top)?,
            // the other RM escapes (memory, mapping, events, ...) are not ported
            _ => return Err(EINVAL),
        };
        if rc < 0 { return Err(Errno(-rc)) }
        copy_to_user(arg, &top)?;
        Ok(rc as i64)
    }

    /// `NV_ESC_RM_ALLOC`/`CONTROL`/`FREE`: the nested parameter block in and out around `transport::dispatch`.
    fn rm(&self, nr: u32, top: &mut [u8]) -> KResult<i32> {
        let class = top.get(12..16).and_then(|s| <[u8; 4]>::try_from(s).ok()).map(u32::from_le_bytes).unwrap_or(0);
        if let escape::Route::Fail(_) = escape::route(nr, top.len(), self.control(), class) { return Err(EINVAL) }
        let (ptr, len) = match nr {
            escape::RM_CONTROL => {
                let c = nv_rs_abi::RmControl::decode(top).map_err(|_| EINVAL)?;
                (c.params, c.params_size as usize)
            }
            escape::RM_ALLOC => {
                let a = nv_rs_core::transport::decode_alloc(top).map_err(|_| EINVAL)?;
                let class = if matches!(a.class, 0 | 1 | 0x41) { 0x41 } else { a.class };
                (a.params, nv_rs_core::resources::parameter_size(class, a.params != 0).unwrap_or(0) as usize)
            }
            _ => (0, 0),
        };
        // the largest parameter block nv-rs-core plans a copy for
        if len > nv_rs_core::rmapi::node::MAX_PARAMS { return Err(EINVAL) }
        let mut nested = vec![0u8; if ptr != 0 { len } else { 0 }];
        if !nested.is_empty() { copy_from_user(&mut nested, ptr)?; }
        let request = 0xc000_0000 | (top.len() as u32) << 16 | 0x46 << 8 | nr;
        let nest = (nr != escape::RM_FREE).then_some(&mut nested[..]);
        nv_rs_core::transport::dispatch(request, top, nest, &mut **self.rm.lock()).map_err(|_| EINVAL)?;
        if !nested.is_empty() { copy_to_user(ptr, &nested)?; }
        Ok(0)
    }

    /// `NV_ESC_CARD_INFO`: one `nv_ioctl_card_info_t` per GPU the probe found.
    fn card_info(&self, out: &mut [u8]) -> i32 {
        let n = out.len() / nv_rs_abi::CardInfo::SIZE;
        if out.len() % nv_rs_abi::CardInfo::SIZE != 0 || n > NV_MAX_DEVICES { return -(EINVAL.0) }
        out.fill(0);
        let gpus = super::GPUS.lock();
        for (minor, (g, slot)) in gpus.iter().zip(out.chunks_mut(nv_rs_abi::CardInfo::SIZE)).enumerate() {
            let pci = crate::pci::devices().iter().find(|d| (d.bus, d.dev, d.func) == (g.bus, g.dev, g.func));
            let card = nv_rs_abi::CardInfo {
                valid: 1,
                pci_info: PciInfo { domain: 0, bus: g.bus, slot: g.dev, function: g.func, vendor_id: 0x10de, device_id: g.device_id },
                gpu_id: (g.bus as u32) << 8 | (g.dev as u32) << 3 | g.func as u32,
                interrupt_line: 0,
                reg_address: pci.map_or(0, |p| p.bars[0].addr), reg_size: pci.map_or(0, |p| p.bars[0].size),
                fb_address: pci.map_or(0, |p| p.bars[1].addr), fb_size: pci.map_or(0, |p| p.bars[1].size),
                minor_number: minor as u32, dev_name: [0; 10],
            };
            let _ = card.encode(slot);
        }
        0
    }
}

impl Drop for NvFile {
    fn drop(&mut self) { let _ = self.rm.lock().close(); }
}

impl Inode for NvFile {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    /// `_IOWR('F', nr, size)`: the escape number and the size of its block.
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if (cmd >> 8) & 0xff != 0x46 { return Err(ENOTTY) }
        self.escape(cmd & 0xff, ((cmd >> 16) & 0x3fff) as usize, arg)
    }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(EINVAL) }
    fn as_any(&self) -> &dyn Any { self }
}

/// The UVM provider while no GPU memory management is ported: registering a GPU
/// fails with NV_ERR_NOT_SUPPORTED, so nothing below it is ever reached.
struct NoGpu;
const NO_GPU: Unavailable = Unavailable("ferrite: no UVM GPU backend");
impl Backend for NoGpu {
    fn retain_gpu(&mut self, _: &[u8; 16], _: &RmUserObject) -> Result<Result<GpuProperties, NvStatus>, Unavailable> { Ok(Err(NvStatus::NOT_SUPPORTED)) }
    fn release_gpu(&mut self, _: u8) -> Result<(), Unavailable> { Err(NO_GPU) }
    fn create_gpu_va_space(&mut self, _: u8, _: &RmUserObject) -> Result<Result<u64, NvStatus>, Unavailable> { Err(NO_GPU) }
    fn set_page_directory(&mut self, _: u64) -> Result<NvStatus, Unavailable> { Err(NO_GPU) }
    fn destroy_gpu_va_space(&mut self, _: u64) -> Result<(), Unavailable> { Err(NO_GPU) }
    fn hold_gpu_va_space(&mut self, _: u64) -> Result<(), Unavailable> { Err(NO_GPU) }
    fn keep_gpu_va_space(&mut self, _: u64) -> Result<(), Unavailable> { Err(NO_GPU) }
    fn map_external(&mut self, _: u64, _: &RmUserObject, _: u64, _: u64, _: u64, _: &MappingAttributes) -> Result<NvStatus, Unavailable> { Err(NO_GPU) }
    fn unmap_external(&mut self, _: u64, _: u64, _: u64) -> Result<(), Unavailable> { Err(NO_GPU) }
    fn retain_channel(&mut self, _: u64, _: &RmUserObject) -> Result<Result<ChannelInfo, NvStatus>, Unavailable> { Err(NO_GPU) }
    fn map_channel_resource(&mut self, _: u64, _: &ChannelResource, _: u64) -> Result<NvStatus, Unavailable> { Err(NO_GPU) }
    fn unmap_channel_resource(&mut self, _: u64, _: u64, _: u64) -> Result<(), Unavailable> { Err(NO_GPU) }
    fn bind_channel(&mut self, _: u64, _: &[(u32, u64)]) -> Result<NvStatus, Unavailable> { Err(NO_GPU) }
    fn stop_channel(&mut self, _: u64, _: bool) -> Result<ChannelStop, Unavailable> { Err(NO_GPU) }
    fn release_channel(&mut self, _: u64) -> Result<(), Unavailable> { Err(NO_GPU) }
    fn semaphore_pool_alloc(&mut self, _: u64, _: u64) -> Result<NvStatus, Unavailable> { Err(NO_GPU) }
    fn semaphore_pool_map_kernel(&mut self, _: u64, _: u8) -> Result<NvStatus, Unavailable> { Err(NO_GPU) }
    fn semaphore_pool_map_user(&mut self, _: u64, _: u64, _: Protection, _: bool) -> Result<NvStatus, Unavailable> { Err(NO_GPU) }
    fn semaphore_pool_unmap_user(&mut self, _: u64, _: u64) -> Result<(), Unavailable> { Err(NO_GPU) }
    fn semaphore_pool_map_cpu(&mut self, _: u64) -> Result<NvStatus, Unavailable> { Err(NO_GPU) }
    fn semaphore_pool_free(&mut self, _: u64) -> Result<(), Unavailable> { Err(NO_GPU) }
    fn map_sked_reflected(&mut self, _: u64, _: u64, _: u64) -> Result<NvStatus, Unavailable> { Err(NO_GPU) }
    fn unmap_sked_reflected(&mut self, _: u64, _: u64, _: u64) -> Result<(), Unavailable> { Err(NO_GPU) }
}

type Uvm = KernelFile<64, 16>;
struct UvmFile { ino: u64, rdev: u64, file: SpinLock<Box<Uvm>> }

impl Inode for UvmFile {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    /// `uvm_ioctl`: the block of `route_of(cmd).size` bytes in, the handler, the block out.
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        let size = route_of(cmd).map_or(0, |r| r.size);
        let mut block = vec![0u8; size];
        if size != 0 { copy_from_user(&mut block, arg)?; }
        let env = Environment::PROPRIETARY_BUILD;
        let rc = self.file.lock().ioctl(&env, &mut NoGpu, cmd, &mut block, false, None).map_err(|_| EIO)?;
        if size != 0 { copy_to_user(arg, &block)?; }
        if rc < 0 { Err(Errno(-rc)) } else { Ok(rc as i64) }
    }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(EINVAL) }
    fn as_any(&self) -> &dyn Any { self }
}

fn open_nv(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let minor = (rdev & 0xff) as usize;
    if minor as u64 != NV_CTL_MINOR && minor >= super::GPUS.lock().len() { return Err(ENODEV) }
    Ok(Arc::new(NvFile { ino: alloc_ino(), rdev, rm: SpinLock::new(Box::new(Rm::new())), sys_params: SpinLock::new(0) }))
}

fn open_uvm(rdev: u64) -> KResult<Arc<dyn Inode>> {
    if rdev & 0xff > 1 { return Err(ENXIO) }
    Ok(Arc::new(UvmFile { ino: alloc_ino(), rdev, file: SpinLock::new(Box::new(Uvm::new())) }))
}

fn put(dir: &Arc<dyn Inode>, name: &'static str, f: impl Fn() -> Vec<u8> + Send + Sync + 'static) {
    if let Some(t) = dir.as_any().downcast_ref::<crate::fs::tmpfs::TmpDir>() {
        t.insert(name.as_bytes(), crate::fs::proc::ProcFile::new(0o444, Box::new(move || Ok(f()))));
    }
}

pub fn init() {
    use crate::fs::dev::{mkdev, mknod, register_chrdev};
    register_chrdev(NV_MAJOR, "nvidia", open_nv);
    register_chrdev(UVM_MAJOR, "nvidia-uvm", open_uvm);
    let _ = mknod(b"nvidiactl", S_IFCHR | 0o666, mkdev(NV_MAJOR, NV_CTL_MINOR));
    for i in 0..super::GPUS.lock().len() {
        let _ = mknod(format!("nvidia{i}").as_bytes(), S_IFCHR | 0o666, mkdev(NV_MAJOR, i as u64));
    }
    let _ = mknod(b"nvidia-uvm", S_IFCHR | 0o666, mkdev(UVM_MAJOR, 0));
    let _ = mknod(b"nvidia-uvm-tools", S_IFCHR | 0o666, mkdev(UVM_MAJOR, 1));

    // /proc/driver/nvidia/{version,gpus/<bdf>/information,libos}
    let driver: Arc<dyn Inode> = crate::fs::tmpfs::TmpDir::new_root_mode(0o555);
    let Ok(nv) = driver.create(b"nvidia", S_IFDIR | 0o555, 0) else { return };
    let version = format!("NVRM version: nvdriver nv-rs-core (ferrite), RM API {}\nGCC version:  ferrite (rustc)\n", core::str::from_utf8(nv_rs_abi::DRIVER_VERSION).unwrap_or("?"));
    put(&nv, "version", move || version.clone().into_bytes());
    put(&nv, "libos", || {
        GPUS.lock().iter_mut().for_each(|g| g.drain_logs());
        LIBOS.lock().iter().map(|(r, w)| format!("{} {:016x}\n", core::str::from_utf8(r).unwrap_or("?"), w)).collect::<String>().into_bytes()
    });
    if let Ok(gpus) = nv.create(b"gpus", S_IFDIR | 0o555, 0) {
        for (i, g) in super::GPUS.lock().iter().enumerate() {
            let name = format!("0000:{:02x}:{:02x}.{}", g.bus, g.dev, g.func);
            let Ok(d) = gpus.create(name.as_bytes(), S_IFDIR | 0o555, 0) else { continue };
            let base = format!("Bus Location:\t {name}\nDevice Minor:\t {i}\nArchitecture:\t {:#x}\nVideo BIOS:\t ??.??.??.??.??\nGPU UUID:\t GPU-00000000-0000-0000-0000-000000000000\n", g.arch);
            put(&d, "information", move || {
                let mut s = base.clone();
                if let Some(gpu) = GPUS.lock().get(i) { s += &gpu.summary() }
                s.into_bytes()
            });
        }
    }
    crate::fs::proc::register_root_entry("driver", driver);

    // /sys/module/{nvidia,nvidia_uvm}/initstate: libcuda checks both
    if let Ok(module) = crate::sysfs::root().lookup(b"module") {
        for m in [&b"nvidia"[..], b"nvidia_uvm"] {
            if let Ok(d) = module.create(m, S_IFDIR | 0o755, 0) { put(&d, "initstate", || b"live\n".to_vec()) }
        }
    }
    crate::println!("nv_rs: /dev/nvidiactl, {} GPU node(s), /dev/nvidia-uvm (nv-rs-core transport + UVM)", super::GPUS.lock().len());
}
