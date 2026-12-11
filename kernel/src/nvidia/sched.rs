//! RM's timing and deferred-work hooks: nanosecond timers, the 1 Hz RC
//! watchdog, latched completion wait queues, and per-GPU and global
//! workqueues that run `rm_execute_work_item` on kernel threads.
use alloc::{
    boxed::Box,
    collections::VecDeque,
    sync::Arc,
};
use core::{
    ffi::c_void,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use crate::{
    arch::cpu,
    sync::SpinLock,
    task::{kthread, wait::{wait_uninterruptible, WaitQueue}},
    time::{self, TimerKey},
};
use super::{
    dev::NvDevice,
    layout::*,
    os::*,
};


unsafe extern "C" {
    fn rm_run_rc_callback(sp: *mut c_void, nv: *mut c_void) -> NvStatus;
    fn rm_run_nano_timer_callback(sp: *mut c_void, nv: *mut c_void, tmr_event: *mut c_void) -> NvStatus;
    fn rm_execute_work_item(sp: *mut c_void, work_item: *mut c_void);
}

/// Dedicated RM timer callback thread (isolated from `nvkms_kthread` and
/// general `kworker` so RM nano/RC timers can run even while `NVKMS_LOCK` is held).
type RmTimerJob = Box<dyn FnOnce() + Send + 'static>;
static RM_TIMER_WQ: SpinLock<VecDeque<RmTimerJob>> = SpinLock::new(VecDeque::new());
static RM_TIMER_WAIT: WaitQueue = WaitQueue::new();
static RM_TIMER_STARTED: AtomicBool = AtomicBool::new(false);

fn rm_timer_enqueue<F: FnOnce() + Send + 'static>(f: F) {
    if !RM_TIMER_STARTED.swap(true, Ordering::AcqRel) {
        kthread::spawn("nv_timer_wq", || loop {
            let job = wait_uninterruptible(&[&RM_TIMER_WAIT], || RM_TIMER_WQ.lock().pop_front());
            job();
        });
    }
    RM_TIMER_WQ.lock().push_back(Box::new(f));
    RM_TIMER_WAIT.wake_one();
}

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
    let old = t.key.lock().take();
    if let Some(old) = old { time::cancel_timer(old); }
    t.active.store(true, Ordering::Release);
    let tc = t.clone();
    let deadline = time::now().saturating_add(time_ns);
    let k = time::add_timer(deadline, Box::new(move || {
        if !tc.active.swap(false, Ordering::AcqRel) { return }
        let nv = tc.nv;
        let ev = tc.tmr_event;
        rm_timer_enqueue(move || unsafe {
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
    let old = t.key.lock().take();
    if let Some(k) = old { time::cancel_timer(k); }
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
        rm_timer_enqueue(move || unsafe {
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
    let old = dev.rc_timer_key.lock().take();
    if let Some(k) = old { time::cancel_timer(k); }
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
            wait_uninterruptible(&[&q.wq], || if q.done.load(Ordering::Acquire) { Some(()) } else { None });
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
            let item = wait_uninterruptible(&[&q.wq], || q.items.lock().pop_front());
            unsafe { rm_execute_work_item(core::ptr::null_mut(), item as *mut c_void) };
            if q.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                q.flush_wq.wake_all();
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
            wait_uninterruptible(&[&self.flush_wq], || {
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
