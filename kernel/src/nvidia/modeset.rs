//! Host NVIDIA's `nv-modeset-kernel.o` (620.73.04):
//! - Implements all 61 `nvkms_*` OS-interface symbols.
//! - Calls `nvKmsModuleLoad()` and exposes `/dev/nvidia-modeset` (`195:254`,
//!   ioctl `_IOWR('m', 0, NvKmsIoctlParams)` = `0xc0106d00`, `poll()` -> `POLLPRI|POLLIN`).
//! - Provides `kapi()` returning the live `NvKmsKapiFunctionsTable` for `drm_nv.rs`
//!   so `nvidia-drm` drives real Blackwell NVDisplay 5.0 (HDMI 2.1 FRL + DSC).
#![allow(non_upper_case_globals)]
use alloc::{
    alloc::{alloc, alloc_zeroed, dealloc, Layout},
    boxed::Box,
    collections::VecDeque,
    sync::Arc,
};
use core::{
    any::Any,
    ffi::c_void,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering},
};
use crate::{
    arch::cpu,
    errno::*,
    fs::{alloc_ino, File, Inode, Stat, POLLIN, POLLPRI, S_IFCHR},
    mm::uaccess,
    sync::{Once, SpinLock},
    task::{kthread, wait::{wait_uninterruptible, WaitQueue}},
    time::{self, TimerKey},
};
use super::{
    dev::{self, NV_MAJOR},
    layout::*,
    os::{self, may_sleep, snprintf_into, strlen},
};

unsafe extern "C" {
    fn rm_kernel_rmapi_op(sp: *mut c_void, ops_cmd: *mut c_void);
    fn nvKmsModuleLoad() -> u8;
    fn nvKmsOpen(pid: u32, client_type: u32, p_open_kernel: *mut c_void) -> *mut c_void;
    fn nvKmsClose(p_open_void: *mut c_void);
    fn nvKmsIoctl(p_open_void: *mut c_void, cmd: u32, params_addr: u64, param_size: usize) -> u8;
    fn nvKmsKapiGetFunctionsTableInternal(funcs_table: *mut u8) -> u8;
    fn nvKmsKapiHandleEventQueueChange(device: *mut c_void);
}

// ============================================================================
// Global NVKMS locking (`nvkms_pm_lock` -> `nvkms_lock`, never reversed!)
// ============================================================================

struct NvkmsLock {
    held: SpinLock<bool>,
    wq: WaitQueue,
}
impl NvkmsLock {
    const fn new() -> Self { Self { held: SpinLock::new(false), wq: WaitQueue::new() } }
    fn lock(&self) {
        loop {
            {
                let mut h = self.held.lock();
                if !*h { *h = true; return }
            }
            if may_sleep() {
                // Must be uninterruptible (matches Linux `down(&nvkms_lock)`):
                // returning early on a pending signal would enter NVKMS unlocked.
                wait_uninterruptible(&[&self.wq], || {
                    let mut h = self.held.lock();
                    if !*h { *h = true; Some(()) } else { None }
                });
                return;
            } else {
                cpu::pause();
            }
        }
    }
    fn unlock(&self) {
        *self.held.lock() = false;
        self.wq.wake_one();
    }
}

/// Reader-writer sleeping lock matching Linux `struct rw_semaphore` for `nvkms_pm_lock`.
/// All normal open/close/ioctl/KAPI callers take a shared read lock so nested
/// `nvkms_lock_pm_from_kapi()` -> `nvkms_ioctl_from_kapi_try_pmlock()` never deadlocks.
struct NvkmsRwLock {
    /// >= 0: active reader count; -1: writer active.
    state: SpinLock<i32>,
    wq: WaitQueue,
}
impl NvkmsRwLock {
    const fn new() -> Self { Self { state: SpinLock::new(0), wq: WaitQueue::new() } }
    fn read_lock(&self) {
        loop {
            {
                let mut s = self.state.lock();
                if *s >= 0 { *s += 1; return }
            }
            if may_sleep() {
                // Uninterruptible (matches Linux `down_read(&nvkms_pm_lock)`).
                wait_uninterruptible(&[&self.wq], || {
                    let mut s = self.state.lock();
                    if *s >= 0 { *s += 1; Some(()) } else { None }
                });
                return;
            } else {
                cpu::pause();
            }
        }
    }
    fn try_read_lock(&self) -> bool {
        let mut s = self.state.lock();
        if *s >= 0 { *s += 1; true } else { false }
    }
    fn read_unlock(&self) {
        let wake = {
            let mut s = self.state.lock();
            *s -= 1;
            *s == 0
        };
        if wake { self.wq.wake_all(); }
    }
}

static NVKMS_PM_LOCK: NvkmsRwLock = NvkmsRwLock::new();
static NVKMS_LOCK: NvkmsLock = NvkmsLock::new();
static NVKMS_READY: AtomicBool = AtomicBool::new(false);

/// Dedicated NVKMS kthread queue (mirrors Linux `nvkms_kthread_q` in
/// `nvidia-modeset-linux.c`): isolates NVKMS timers and KAPI event callbacks
/// from RM timers and general `kworker` jobs so waiting for `NVKMS_LOCK` can
/// never head-of-line deadlock an RM callback running inside `NVKMS_LOCK`.
type NvkmsJob = Box<dyn FnOnce() + Send + 'static>;
static NVKMS_WQ: SpinLock<VecDeque<NvkmsJob>> = SpinLock::new(VecDeque::new());
static NVKMS_WQ_WAIT: WaitQueue = WaitQueue::new();
static NVKMS_WQ_STARTED: AtomicBool = AtomicBool::new(false);

pub(super) fn nvkms_enqueue<F: FnOnce() + Send + 'static>(f: F) {
    if !NVKMS_WQ_STARTED.swap(true, Ordering::AcqRel) {
        kthread::spawn("nvkms_kthread", || loop {
            let job = wait_uninterruptible(&[&NVKMS_WQ_WAIT], || NVKMS_WQ.lock().pop_front());
            job();
        });
    }
    NVKMS_WQ.lock().push_back(Box::new(f));
    NVKMS_WQ_WAIT.wake_one();
}

/// Raw `NvKmsKapiFunctionsTable` populated once by `nvKmsKapiGetFunctionsTableInternal`.
#[repr(C, align(8))]
pub struct KapiTable {
    pub raw: [u8; NVKMS_KAPI_FUNCS_SIZE],
}
unsafe impl Send for KapiTable {}
unsafe impl Sync for KapiTable {}

impl KapiTable {
    #[inline]
    /// The function pointer in slot `f`, as the KAPI signature `F` (an
    /// `extern "C" fn` type, so the same size as the slot).
    pub fn fn_ptr<F: Copy>(&self, f: Field<*mut c_void>) -> F {
        const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
        unsafe { core::ptr::read_unaligned(f.ptr(self.raw.as_ptr()) as *const F) }
    }
}

static KAPI_TABLE: Once<KapiTable> = Once::new();

pub fn kapi() -> Option<&'static KapiTable> {
    KAPI_TABLE.try_get()
}

/// Initialize `nv-modeset-kernel.o` (`nvKmsModuleLoad`) and retrieve `NvKmsKapiFunctionsTable`.
pub fn init() {
    NVKMS_PM_LOCK.read_lock();
    NVKMS_LOCK.lock();
    let ok = unsafe { nvKmsModuleLoad() };
    NVKMS_LOCK.unlock();
    NVKMS_PM_LOCK.read_unlock();
    crate::println!("nvidia-modeset: nvKmsModuleLoad -> {}", ok != 0);
    if ok == 0 { return }

    let mut tbl = KapiTable { raw: [0u8; NVKMS_KAPI_FUNCS_SIZE] };
    unsafe {
        NVKMS_KAPI_FN_VERSION.write_ptr(tbl.raw.as_mut_ptr(), NV_VERSION_CSTR.as_ptr());
    }
    let got = unsafe { nvKmsKapiGetFunctionsTableInternal(tbl.raw.as_mut_ptr()) };
    if got != 0 {
        KAPI_TABLE.set(tbl);
        NVKMS_READY.store(true, Ordering::Release);
        crate::println!("nvidia-modeset: NvKmsKapiFunctionsTable ready ({NV_VERSION})");
    } else {
        crate::println!("nvidia-modeset: nvKmsKapiGetFunctionsTableInternal FAILED");
    }
}

// ============================================================================
// Per-open state for `/dev/nvidia-modeset` (user) and KAPI (kernel)
// ============================================================================

struct PerOpen {
    client_type: u32,
    /// `pOpenVoid` returned by `nvKmsOpen`.
    data: AtomicPtr<c_void>,
    /// For `KERNEL_SPACE`: `struct NvKmsKapiDevice*`.
    kapi_device: AtomicPtr<c_void>,
    /// For `USER_SPACE`: poll readiness.
    events_available: AtomicBool,
    wq: WaitQueue,
}

/// User-space `/dev/nvidia-modeset` file inode.
pub struct NvModesetFile {
    ino: u64,
    rdev: u64,
    popen: Box<PerOpen>,
}
unsafe impl Send for NvModesetFile {}
unsafe impl Sync for NvModesetFile {}

pub fn open_modeset(rdev: u64) -> KResult<Arc<dyn Inode>> {
    if !NVKMS_READY.load(Ordering::Acquire) { return Err(ENODEV) }
    let mut popen = Box::new(PerOpen {
        client_type: NVKMS_CLIENT_USER_SPACE,
        data: AtomicPtr::new(core::ptr::null_mut()),
        kapi_device: AtomicPtr::new(core::ptr::null_mut()),
        events_available: AtomicBool::new(false),
        wq: WaitQueue::new(),
    });
    let raw_popen = (&mut *popen) as *mut PerOpen as *mut c_void;
    let pid = crate::task::current().pid() as u32;
    NVKMS_PM_LOCK.read_lock();
    NVKMS_LOCK.lock();
    let data = unsafe { nvKmsOpen(pid, NVKMS_CLIENT_USER_SPACE, raw_popen) };
    NVKMS_LOCK.unlock();
    NVKMS_PM_LOCK.read_unlock();
    if data.is_null() { return Err(EIO) }
    popen.data.store(data, Ordering::Release);
    Ok(Arc::new(NvModesetFile { ino: alloc_ino(), rdev, popen }))
}

impl Drop for NvModesetFile {
    fn drop(&mut self) {
        let data = self.popen.data.swap(core::ptr::null_mut(), Ordering::AcqRel);
        if !data.is_null() {
            NVKMS_PM_LOCK.read_lock();
            NVKMS_LOCK.lock();
            unsafe { nvKmsClose(data) };
            NVKMS_LOCK.unlock();
            NVKMS_PM_LOCK.read_unlock();
        }
    }
}

impl Inode for NvModesetFile {
    fn stat(&self) -> Stat {
        Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if cmd != NVKMS_IOCTL_IOWR { return Err(ENOTTY) }
        // struct NvKmsIoctlParams { NvU32 cmd; NvU32 size; NvU64 address; }
        let mut hdr = [0u8; 16];
        uaccess::copy_from_user(&mut hdr, arg)?;
        let nvkms_cmd = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let nvkms_size = u32::from_ne_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        let nvkms_addr = u64::from_ne_bytes([hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15]]);
        let data = self.popen.data.load(Ordering::Acquire);
        if data.is_null() { return Err(EIO) }
        NVKMS_PM_LOCK.read_lock();
        NVKMS_LOCK.lock();
        let ok = unsafe { nvKmsIoctl(data, nvkms_cmd, nvkms_addr, nvkms_size) };
        NVKMS_LOCK.unlock();
        NVKMS_PM_LOCK.read_unlock();
        if ok != 0 { Ok(0) } else { Err(EINVAL) }
    }
    fn poll(&self, _f: &File) -> u32 {
        if self.popen.events_available.load(Ordering::Acquire) { POLLPRI | POLLIN } else { 0 }
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.popen.wq) }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(EINVAL) }
    fn as_any(&self) -> &dyn Any { self }
}

// ============================================================================
// All 61 `nvkms_*` OS-interface symbols imported by `nv-modeset-kernel.o`
// ============================================================================

// ---- 1. Config / feature / extcon getters (16) ----
#[unsafe(no_mangle)] pub extern "C" fn nvkms_test_fail_alloc_core_channel(_m: u32) -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_force_frl_rate() -> u32 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_conceal_vrr_caps() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_enhanced_pcon_support() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_output_rounding_fix() -> u8 { 1 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_disable_hdmi_frl() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_disable_vrr_memclk_switch() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_hdmi_deepcolor() -> u8 { 1 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_max_output_color_bpc() -> u32 { 10 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_opportunistic_display_sync() -> u8 { 1 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_debug_force_color_space() -> u32 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_enable_overlay_layers() -> u8 { 1 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_opportunistic_flip_sync() -> u8 { 1 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_debug_logging() -> u8 { 1 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_extcon_report_hdmi(_state: u8) {}
#[unsafe(no_mangle)] pub extern "C" fn nvkms_extcon_report_hdmi_audio(_state: u8) {}

// ---- 2. Memory, strings, formatting, logging, time, usercopy (17) ----
const HDR: usize = 16;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_alloc(size: usize, zero: u8) -> *mut c_void {
    let total = size.max(1) + HDR;
    let Ok(layout) = Layout::from_size_align(total, 16) else { return core::ptr::null_mut() };
    let p = if zero != 0 { unsafe { alloc_zeroed(layout) } } else { unsafe { alloc(layout) } };
    if p.is_null() { return core::ptr::null_mut() }
    unsafe { *(p as *mut usize) = total; p.add(HDR) as *mut c_void }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_free(ptr: *mut c_void, _size: usize) {
    if ptr.is_null() { return }
    unsafe {
        let base = (ptr as *mut u8).sub(HDR);
        let total = *(base as *const usize);
        dealloc(base, Layout::from_size_align_unchecked(total, 16));
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_memset(ptr: *mut c_void, c: u8, size: usize) -> *mut c_void {
    if !ptr.is_null() && size > 0 { unsafe { core::ptr::write_bytes(ptr as *mut u8, c, size) }; }
    ptr
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    if !dst.is_null() && !src.is_null() && n > 0 { unsafe { core::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, n) }; }
    dst
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_memmove(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    if !dst.is_null() && !src.is_null() && n > 0 { unsafe { core::ptr::copy(src as *const u8, dst as *mut u8, n) }; }
    dst
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    for i in 0..n {
        let (x, y) = unsafe { (*a.add(i), *b.add(i)) };
        if x != y { return x as i32 - y as i32 }
    }
    0
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_strlen(s: *const u8) -> usize {
    if s.is_null() { 0 } else { unsafe { strlen(s) } }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_strcmp(a: *const u8, b: *const u8) -> i32 {
    let mut i = 0usize;
    loop {
        let (x, y) = unsafe { (*a.add(i), *b.add(i)) };
        if x != y || x == 0 { return x as i32 - y as i32 }
        i += 1;
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_snprintf(buf: *mut u8, size: usize, fmt: *const u8, mut args: ...) -> i32 {
    unsafe { snprintf_into(buf, size.min(u32::MAX as usize) as u32, fmt, &mut args) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_vsnprintf(buf: *mut u8, size: usize, fmt: *const u8, mut args: core::ffi::VaList) -> i32 {
    unsafe { snprintf_into(buf, size.min(u32::MAX as usize) as u32, fmt, &mut args) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_log(level: i32, gpu_prefix: *const u8, msg: *const u8) {
    let lvl = match level { 0 => "INFO", 1 => "WARN", _ => "ERROR" };
    let pfx = if gpu_prefix.is_null() { "" } else {
        let b = unsafe { core::slice::from_raw_parts(gpu_prefix, strlen(gpu_prefix)) };
        core::str::from_utf8(b).unwrap_or("")
    };
    let m = if msg.is_null() { "" } else {
        let b = unsafe { core::slice::from_raw_parts(msg, strlen(msg)) };
        core::str::from_utf8(b).unwrap_or("")
    };
    crate::println!("nvidia-modeset: {}: {}{}", lvl, pfx, m);
}
#[unsafe(no_mangle)]
pub extern "C" fn nvkms_usleep(usec: u64) {
    let end = time::now().saturating_add(usec.saturating_mul(1000));
    if usec >= 1000 && may_sleep() {
        let _ = crate::task::wait::sleep_until(end);
    } else {
        while time::now() < end { cpu::pause(); }
    }
}
#[unsafe(no_mangle)] pub extern "C" fn nvkms_get_usec() -> u64 { time::now() / 1000 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_yield() { if may_sleep() { crate::task::sched::schedule(); } else { cpu::pause(); } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_copyin(kptr: *mut c_void, uaddr: u64, n: usize) -> i32 {
    if kptr.is_null() { return -EINVAL.0 }
    if n == 0 { return 0 }
    let dst = unsafe { core::slice::from_raw_parts_mut(kptr as *mut u8, n) };
    if uaccess::copy_from_user(dst, uaddr).is_ok() { 0 } else { -EFAULT.0 }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_copyout(uaddr: u64, kptr: *const c_void, n: usize) -> i32 {
    if kptr.is_null() { return -EINVAL.0 }
    if n == 0 { return 0 }
    let src = unsafe { core::slice::from_raw_parts(kptr as *const u8, n) };
    if uaccess::copy_to_user(uaddr, src).is_ok() { 0 } else { -EFAULT.0 }
}

// ---- 3. Ref-pointers & timers (7) ----
struct RefPtr {
    refcnt: AtomicUsize,
    ptr: AtomicPtr<c_void>,
}

#[unsafe(no_mangle)]
pub extern "C" fn nvkms_alloc_ref_ptr(ptr: *mut c_void) -> *mut c_void {
    Box::into_raw(Box::new(RefPtr { refcnt: AtomicUsize::new(1), ptr: AtomicPtr::new(ptr) })) as *mut c_void
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_free_ref_ptr(rp: *mut c_void) {
    if rp.is_null() { return }
    let r = unsafe { &*(rp as *const RefPtr) };
    r.ptr.store(core::ptr::null_mut(), Ordering::Release);
    if r.refcnt.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(unsafe { Box::from_raw(rp as *mut RefPtr) });
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_inc_ref(rp: *mut c_void) {
    if !rp.is_null() { unsafe { &*(rp as *const RefPtr) }.refcnt.fetch_add(1, Ordering::AcqRel); }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_dec_ref(rp: *mut c_void) -> *mut c_void {
    if rp.is_null() { return core::ptr::null_mut() }
    let r = unsafe { &*(rp as *const RefPtr) };
    let p = r.ptr.load(Ordering::Acquire);
    if r.refcnt.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(unsafe { Box::from_raw(rp as *mut RefPtr) });
    }
    p
}

type NvkmsTimerProc = extern "C" fn(*mut c_void, u32);
struct NvkmsTimer {
    canceled: AtomicBool,
    key: SpinLock<Option<TimerKey>>,
}

#[unsafe(no_mangle)]
pub extern "C" fn nvkms_alloc_timer(proc: NvkmsTimerProc, data_ptr: *mut c_void, data_u32: u32, usec: u64) -> *mut c_void {
    let t = Arc::new(NvkmsTimer { canceled: AtomicBool::new(false), key: SpinLock::new(None) });
    let tc = t.clone();
    let d_addr = data_ptr as usize;
    let deadline = time::now().saturating_add(usec.saturating_mul(1000));
    let k = time::add_timer(deadline, Box::new(move || {
        if tc.canceled.load(Ordering::Acquire) { return }
        nvkms_enqueue(move || {
            NVKMS_PM_LOCK.read_lock();
            NVKMS_LOCK.lock();
            if !tc.canceled.load(Ordering::Acquire) {
                proc(d_addr as *mut c_void, data_u32);
            }
            NVKMS_LOCK.unlock();
            NVKMS_PM_LOCK.read_unlock();
        });
    }));
    *t.key.lock() = Some(k);
    Arc::into_raw(t) as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_alloc_timer_with_ref_ptr(
    proc: NvkmsTimerProc,
    ref_ptr: *mut c_void,
    data_u32: u32,
    usec: u64,
) -> u8 {
    unsafe { nvkms_inc_ref(ref_ptr) };
    let rp_addr = ref_ptr as usize;
    let deadline = time::now().saturating_add(usec.saturating_mul(1000));
    let _ = time::add_timer(deadline, Box::new(move || {
        nvkms_enqueue(move || {
            NVKMS_PM_LOCK.read_lock();
            NVKMS_LOCK.lock();
            let ptr = unsafe { nvkms_dec_ref(rp_addr as *mut c_void) };
            if !ptr.is_null() {
                proc(ptr, data_u32);
            }
            NVKMS_LOCK.unlock();
            NVKMS_PM_LOCK.read_unlock();
        });
    }));
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_free_timer(handle: *mut c_void) {
    if handle.is_null() { return }
    let t = unsafe { Arc::from_raw(handle as *const NvkmsTimer) };
    t.canceled.store(true, Ordering::Release);
    let old = t.key.lock().take();
    if let Some(k) = old { time::cancel_timer(k); }
}

// ---- 4. Semaphores (4) ----
#[unsafe(no_mangle)] pub extern "C" fn nvkms_sema_alloc() -> *mut c_void { os::os_alloc_semaphore(1) }
#[unsafe(no_mangle)] pub unsafe extern "C" fn nvkms_sema_free(s: *mut c_void) { if !s.is_null() { unsafe { os::os_free_semaphore(s) }; } }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_sema_down(s: *mut c_void) { if !s.is_null() { let _ = os::os_acquire_semaphore(s); } }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_sema_up(s: *mut c_void) { if !s.is_null() { let _ = os::os_release_semaphore(s); } }

// ---- 5. RM / GPU bridge, chardev, syncpt, backlight, events (11) ----
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_call_rm(ops: *mut c_void) {
    unsafe { rm_kernel_rmapi_op(core::ptr::null_mut(), ops) };
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_enumerate_gpus(gpu_info: *mut u8) -> u32 {
    unsafe { dev::enumerate_gpus_for_nvkms(gpu_info) }
}
#[unsafe(no_mangle)]
pub extern "C" fn nvkms_open_gpu(gpu_id: u32, _reset_aware: u8) -> u8 {
    dev::open_gpu_by_id(gpu_id) as u8
}
#[unsafe(no_mangle)]
pub extern "C" fn nvkms_close_gpu(gpu_id: u32, _reset_aware: u8) {
    dev::close_gpu_by_id(gpu_id);
}
#[unsafe(no_mangle)] pub extern "C" fn nvkms_allow_write_combining() -> u8 { 1 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_kernel_supports_syncpts() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_syncpt_op(_op: u32, _params: *mut c_void) -> u8 { 0 }
#[unsafe(no_mangle)]
pub extern "C" fn nvkms_fd_is_nvidia_chardev(fd: i32) -> u8 {
    let Ok(f) = crate::syscall::fs::file(fd) else { return 0 };
    let st = f.inode.stat();
    let is_nv = (((st.mode & crate::fs::S_IFMT) == S_IFCHR) && ((st.rdev >> 8) == NV_MAJOR)) as u8;
    // Defer Arc<File> drop (Linux delayed_fput) so closing a racing last ref
    // never re-enters NVKMS_LOCK from inside nvKmsIoctl.
    if crate::task::kthread::ready() {
        crate::task::kthread::enqueue(move || drop(f));
    }
    is_nv
}
#[unsafe(no_mangle)]
pub extern "C" fn nvkms_get_per_open_data(fd: i32) -> *mut c_void {
    let Ok(f) = crate::syscall::fs::file(fd) else { return core::ptr::null_mut() };
    let ptr = f.inode.as_any().downcast_ref::<NvModesetFile>()
        .map(|mf| mf.popen.data.load(Ordering::Acquire))
        .unwrap_or(core::ptr::null_mut());
    if crate::task::kthread::ready() {
        crate::task::kthread::enqueue(move || drop(f));
    }
    ptr
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_event_queue_changed(p_open_kernel: *mut c_void, events_available: u8) {
    if p_open_kernel.is_null() { return }
    let popen = unsafe { &*(p_open_kernel as *const PerOpen) };
    if popen.client_type == NVKMS_CLIENT_USER_SPACE {
        popen.events_available.store(events_available != 0, Ordering::Release);
        if events_available != 0 { popen.wq.wake_all(); }
    } else if events_available != 0 {
        let dev = popen.kapi_device.load(Ordering::Acquire) as usize;
        if dev != 0 {
            nvkms_enqueue(move || unsafe {
                nvKmsKapiHandleEventQueueChange(dev as *mut c_void);
            });
        }
    }
}
#[unsafe(no_mangle)] pub extern "C" fn nvkms_register_backlight(_g: u32, _d: u32, _p: *mut c_void, _b: u32) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_unregister_backlight(_bd: *mut c_void) {}

// ---- 6. KAPI-to-core bridge (6) ----
#[unsafe(no_mangle)]
pub extern "C" fn nvkms_open_from_kapi(device: *mut c_void) -> *mut c_void {
    let popen = Box::into_raw(Box::new(PerOpen {
        client_type: NVKMS_CLIENT_KERNEL_SPACE,
        data: AtomicPtr::new(core::ptr::null_mut()),
        kapi_device: AtomicPtr::new(device),
        events_available: AtomicBool::new(false),
        wq: WaitQueue::new(),
    }));
    NVKMS_PM_LOCK.read_lock();
    NVKMS_LOCK.lock();
    let data = unsafe { nvKmsOpen(0, NVKMS_CLIENT_KERNEL_SPACE, popen as *mut c_void) };
    NVKMS_LOCK.unlock();
    NVKMS_PM_LOCK.read_unlock();
    if data.is_null() {
        drop(unsafe { Box::from_raw(popen) });
        return core::ptr::null_mut();
    }
    unsafe { (*popen).data.store(data, Ordering::Release) };
    popen as *mut c_void
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_close_from_kapi(p: *mut c_void) {
    if p.is_null() { return }
    let popen = unsafe { Box::from_raw(p as *mut PerOpen) };
    let data = popen.data.swap(core::ptr::null_mut(), Ordering::AcqRel);
    if !data.is_null() {
        NVKMS_PM_LOCK.read_lock();
        NVKMS_LOCK.lock();
        unsafe { nvKmsClose(data) };
        NVKMS_LOCK.unlock();
        NVKMS_PM_LOCK.read_unlock();
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_ioctl_from_kapi(p: *mut c_void, cmd: u32, params: *mut c_void, size: usize) -> u8 {
    if p.is_null() { return 0 }
    let popen = unsafe { &*(p as *const PerOpen) };
    let data = popen.data.load(Ordering::Acquire);
    if data.is_null() { return 0 }
    NVKMS_PM_LOCK.read_lock();
    NVKMS_LOCK.lock();
    let ok = unsafe { nvKmsIoctl(data, cmd, params as u64, size) };
    NVKMS_LOCK.unlock();
    NVKMS_PM_LOCK.read_unlock();
    ok
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nvkms_ioctl_from_kapi_try_pmlock(p: *mut c_void, cmd: u32, params: *mut c_void, size: usize) -> u8 {
    if p.is_null() { return 0 }
    let popen = unsafe { &*(p as *const PerOpen) };
    let data = popen.data.load(Ordering::Acquire);
    if data.is_null() { return 0 }
    if !NVKMS_PM_LOCK.try_read_lock() { return 0 }
    NVKMS_LOCK.lock();
    let ok = unsafe { nvKmsIoctl(data, cmd, params as u64, size) };
    NVKMS_LOCK.unlock();
    NVKMS_PM_LOCK.read_unlock();
    ok
}
#[unsafe(no_mangle)] pub extern "C" fn nvkms_lock_pm_from_kapi() { NVKMS_PM_LOCK.read_lock(); }
#[unsafe(no_mangle)] pub extern "C" fn nvkms_unlock_pm_from_kapi() { NVKMS_PM_LOCK.read_unlock(); }
