//! IRQ-safe and plain spinlocks, with debug-build deadlock detection and
//! IRQ-context enforcement (SMP Stage 0).
use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering};
use crate::arch::cpu;

const UNHELD: u32 = u32::MAX;
const EARLY_SPIN_LIMIT: u32 = 200_000_000;
/// Wall-clock spin threshold before assuming a spinlock deadlock (5 seconds).
const DEADLOCK_TIMEOUT_MS: u64 = 5_000;

#[cold]
#[inline(never)]
fn deadlock_panic(kind: &'static str, holder: u32, lock_addr: usize) -> ! {
    let me = crate::arch::gdt::cpu_id_safe();
    panic!("{} deadlock on CPU {} (held by CPU {}, lock={:#x})", kind, me, holder, lock_addr);
}

#[inline]
fn check_spin_timeout(kind: &'static str, holder: u32, lock_addr: usize, spins: &mut u32, start_tsc: &mut u64) {
    *spins = spins.wrapping_add(1);
    if (*spins & 0x3ff) != 0 { return }
    if crate::arch::smp::is_panicking() { return }
    let khz = crate::time::tsc_khz();
    if khz > 0 {
        let now = cpu::rdtsc();
        if *start_tsc == 0 {
            *start_tsc = now;
        } else if now.saturating_sub(*start_tsc) > khz.saturating_mul(DEADLOCK_TIMEOUT_MS) {
            deadlock_panic(kind, holder, lock_addr);
        }
    } else if *spins >= EARLY_SPIN_LIMIT {
        deadlock_panic(kind, holder, lock_addr);
    }
}

#[cfg(debug_assertions)]
#[cold]
#[inline(never)]
fn irq_lock_panic() -> ! {
    panic!("RawSpinLock acquired in IRQ context on CPU {}", crate::arch::gdt::cpu_id_safe());
}

pub struct SpinLock<T: ?Sized> {
    locked: AtomicBool,
    holder: AtomicU32,
    data: UnsafeCell<T>,
}
unsafe impl<T: ?Sized + Send> Sync for SpinLock<T> {}
unsafe impl<T: ?Sized + Send> Send for SpinLock<T> {}

pub struct SpinGuard<'a, T: ?Sized> {
    lock: &'a SpinLock<T>,
    irq: bool,
}

impl<T> SpinLock<T> {
    pub const fn new(v: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            holder: AtomicU32::new(UNHELD),
            data: UnsafeCell::new(v),
        }
    }
    pub fn into_inner(self) -> T { self.data.into_inner() }
}
impl<T: ?Sized> SpinLock<T> {
    #[inline]
    pub fn lock(&self) -> SpinGuard<'_, T> {
        let irq = cpu::irq_save();
        if self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            let mut spins = 0u32;
            let mut start_tsc = 0u64;
            let addr = self as *const Self as *const () as usize;
            while self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                while self.locked.load(Ordering::Relaxed) {
                    cpu::pause();
                    check_spin_timeout("SpinLock", self.holder.load(Ordering::Relaxed), addr, &mut spins, &mut start_tsc);
                }
            }
        }
        self.holder.store(crate::arch::gdt::cpu_id_safe(), Ordering::Relaxed);
        SpinGuard { lock: self, irq }
    }
    #[inline]
    pub fn try_lock(&self) -> Option<SpinGuard<'_, T>> {
        let irq = cpu::irq_save();
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            self.holder.store(crate::arch::gdt::cpu_id_safe(), Ordering::Relaxed);
            Some(SpinGuard { lock: self, irq })
        } else { cpu::irq_restore(irq); None }
    }
    /// Caller guarantees exclusive access (e.g. panic path).
    pub unsafe fn force_unlock(&self) {
        self.holder.store(UNHELD, Ordering::Relaxed);
        self.locked.store(false, Ordering::Release);
    }
    pub fn get_mut(&mut self) -> &mut T { self.data.get_mut() }
    #[inline] pub fn data_ptr(&self) -> *mut T { self.data.get() }
}
impl<T: ?Sized> Deref for SpinGuard<'_, T> { type Target = T; fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T: ?Sized> DerefMut for SpinGuard<'_, T> { fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } } }
impl<T: ?Sized> Drop for SpinGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.holder.store(UNHELD, Ordering::Relaxed);
        self.lock.locked.store(false, Ordering::Release);
        cpu::irq_restore(self.irq);
    }
}

/// Plain spinlock (no IRQ disable). Use ONLY for locks never acquired from
/// hardware IRQ handlers (VFS, VM, etc.). Safe on UP (non-preemptible kernel)
/// and SMP; saves ~40 cycles/lock of `pushfq; cli; sti` on the syscall hot path.
/// Deadlock detection with holder CPU id is active in both debug and release builds.
pub struct RawSpinLock<T: ?Sized> {
    locked: AtomicBool,
    holder: AtomicU32,
    data: UnsafeCell<T>,
}
unsafe impl<T: ?Sized + Send> Sync for RawSpinLock<T> {}
unsafe impl<T: ?Sized + Send> Send for RawSpinLock<T> {}

pub struct RawSpinGuard<'a, T: ?Sized> {
    lock: &'a RawSpinLock<T>,
}

impl<T> RawSpinLock<T> {
    pub const fn new(v: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            holder: AtomicU32::new(UNHELD),
            data: UnsafeCell::new(v),
        }
    }
    pub fn into_inner(self) -> T { self.data.into_inner() }
}
impl<T: ?Sized> RawSpinLock<T> {
    #[inline]
    pub fn lock(&self) -> RawSpinGuard<'_, T> {
        #[cfg(debug_assertions)]
        if crate::arch::gdt::in_irq() { irq_lock_panic(); }
        if self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            let mut spins = 0u32;
            let mut start_tsc = 0u64;
            let addr = self as *const Self as *const () as usize;
            while self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                while self.locked.load(Ordering::Relaxed) {
                    cpu::pause();
                    check_spin_timeout("RawSpinLock", self.holder.load(Ordering::Relaxed), addr, &mut spins, &mut start_tsc);
                }
            }
        }
        self.holder.store(crate::arch::gdt::cpu_id_safe(), Ordering::Relaxed);
        RawSpinGuard { lock: self }
    }
    pub fn get_mut(&mut self) -> &mut T { self.data.get_mut() }
    #[inline] pub fn data_ptr(&self) -> *mut T { self.data.get() }
}
impl<T: ?Sized> Deref for RawSpinGuard<'_, T> { type Target = T; fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T: ?Sized> DerefMut for RawSpinGuard<'_, T> { fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } } }
impl<T: ?Sized> Drop for RawSpinGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.holder.store(UNHELD, Ordering::Relaxed);
        self.lock.locked.store(false, Ordering::Release);
    }
}

/// Cache-line padded wrapper to prevent false sharing across CPU cores.
#[repr(C, align(64))]
pub struct CachePadded<T>(pub T);
impl<T> CachePadded<T> {
    pub const fn new(v: T) -> Self { Self(v) }
}
impl<T> Deref for CachePadded<T> {
    type Target = T;
    #[inline(always)] fn deref(&self) -> &T { &self.0 }
}
impl<T> DerefMut for CachePadded<T> {
    #[inline(always)] fn deref_mut(&mut self) -> &mut T { &mut self.0 }
}

/// Non-IRQ reader-writer spinlock (for per-inode locks like `TmpFile::data` /
/// `TmpFile::meta` where concurrent readers should not serialize).
pub struct RawRwLock<T: ?Sized> {
    /// >= 0: active reader count; -1: held exclusively by a writer.
    state: AtomicI32,
    writer: AtomicU32,
    data: UnsafeCell<T>,
}
unsafe impl<T: ?Sized + Send + Sync> Sync for RawRwLock<T> {}
unsafe impl<T: ?Sized + Send> Send for RawRwLock<T> {}

pub struct RawRwReadGuard<'a, T: ?Sized> { lock: &'a RawRwLock<T> }
pub struct RawRwWriteGuard<'a, T: ?Sized> { lock: &'a RawRwLock<T> }

impl<T> RawRwLock<T> {
    pub const fn new(v: T) -> Self {
        Self { state: AtomicI32::new(0), writer: AtomicU32::new(UNHELD), data: UnsafeCell::new(v) }
    }
    pub fn get_mut(&mut self) -> &mut T { self.data.get_mut() }
}
impl<T: ?Sized> RawRwLock<T> {
    #[inline]
    pub fn read(&self) -> RawRwReadGuard<'_, T> {
        #[cfg(debug_assertions)]
        if crate::arch::gdt::in_irq() { irq_lock_panic(); }
        let s = self.state.load(Ordering::Relaxed);
        if s >= 0 && self.state.compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            return RawRwReadGuard { lock: self };
        }
        let mut spins = 0u32;
        let mut start_tsc = 0u64;
        let addr = self as *const Self as *const () as usize;
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if s >= 0 && self.state.compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                return RawRwReadGuard { lock: self };
            }
            cpu::pause();
            check_spin_timeout("RawRwLock::read", self.writer.load(Ordering::Relaxed), addr, &mut spins, &mut start_tsc);
        }
    }
    #[inline]
    pub fn write(&self) -> RawRwWriteGuard<'_, T> {
        #[cfg(debug_assertions)]
        if crate::arch::gdt::in_irq() { irq_lock_panic(); }
        if self.state.compare_exchange_weak(0, -1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            self.writer.store(crate::arch::gdt::cpu_id_safe(), Ordering::Relaxed);
            return RawRwWriteGuard { lock: self };
        }
        let mut spins = 0u32;
        let mut start_tsc = 0u64;
        let addr = self as *const Self as *const () as usize;
        loop {
            if self.state.compare_exchange_weak(0, -1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                self.writer.store(crate::arch::gdt::cpu_id_safe(), Ordering::Relaxed);
                return RawRwWriteGuard { lock: self };
            }
            while self.state.load(Ordering::Relaxed) != 0 {
                cpu::pause();
                check_spin_timeout("RawRwLock::write", self.writer.load(Ordering::Relaxed), addr, &mut spins, &mut start_tsc);
            }
        }
    }
}
impl<T: ?Sized> Deref for RawRwReadGuard<'_, T> { type Target = T; #[inline] fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T: ?Sized> Drop for RawRwReadGuard<'_, T> {
    #[inline] fn drop(&mut self) { self.lock.state.fetch_sub(1, Ordering::Release); }
}
impl<T: ?Sized> Deref for RawRwWriteGuard<'_, T> { type Target = T; #[inline] fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T: ?Sized> DerefMut for RawRwWriteGuard<'_, T> { #[inline] fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } } }
impl<T: ?Sized> Drop for RawRwWriteGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.writer.store(UNHELD, Ordering::Relaxed);
        self.lock.state.store(0, Ordering::Release);
    }
}

/// Per-CPU read-biased non-IRQ rwlock (Linux `brlock` / `percpu_rwsem` pattern).
/// Each CPU increments only its own cache-line-padded counter on `read()`, so
/// concurrent readers across N cores cause ZERO cross-CPU cache-line bouncing!
/// `BrReadGuard` records the CPU slot it incremented so migration is 100% safe.
pub const BRLOCK_SLOTS: usize = 64;
pub struct BrLock {
    writer: CachePadded<AtomicU32>,
    readers: [CachePadded<AtomicU32>; BRLOCK_SLOTS],
}
pub struct BrReadGuard<'a> { lock: &'a BrLock, slot: usize }
pub struct BrWriteGuard<'a> { lock: &'a BrLock }

impl BrLock {
    pub const fn new() -> Self {
        Self {
            writer: CachePadded::new(AtomicU32::new(0)),
            readers: [const { CachePadded::new(AtomicU32::new(0)) }; BRLOCK_SLOTS],
        }
    }
    #[inline]
    pub fn read(&self) -> BrReadGuard<'_> {
        #[cfg(debug_assertions)]
        if crate::arch::gdt::in_irq() { irq_lock_panic(); }
        let slot = (crate::arch::gdt::cpu_id_safe() as usize) & (BRLOCK_SLOTS - 1);
        let mut spins = 0u32;
        let mut start_tsc = 0u64;
        let addr = self as *const Self as usize;
        loop {
            while self.writer.0.load(Ordering::Acquire) != 0 {
                cpu::pause();
                check_spin_timeout("BrLock::read", UNHELD, addr, &mut spins, &mut start_tsc);
            }
            self.readers[slot].0.fetch_add(1, Ordering::SeqCst);
            if self.writer.0.load(Ordering::SeqCst) == 0 {
                return BrReadGuard { lock: self, slot };
            }
            self.readers[slot].0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    #[inline]
    pub fn write(&self) -> BrWriteGuard<'_> {
        #[cfg(debug_assertions)]
        if crate::arch::gdt::in_irq() { irq_lock_panic(); }
        let mut spins = 0u32;
        let mut start_tsc = 0u64;
        let addr = self as *const Self as usize;
        while self.writer.0.compare_exchange_weak(0, 1, Ordering::SeqCst, Ordering::Relaxed).is_err() {
            while self.writer.0.load(Ordering::Relaxed) != 0 {
                cpu::pause();
                check_spin_timeout("BrLock::write", UNHELD, addr, &mut spins, &mut start_tsc);
            }
        }
        let n = (crate::arch::smp::online_cpus() as usize).min(BRLOCK_SLOTS);
        for c in 0..n {
            while self.readers[c].0.load(Ordering::SeqCst) != 0 {
                cpu::pause();
                check_spin_timeout("BrLock::write_drain", c as u32, addr, &mut spins, &mut start_tsc);
            }
        }
        BrWriteGuard { lock: self }
    }
}
impl Drop for BrReadGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.readers[self.slot].0.fetch_sub(1, Ordering::Release);
    }
}
impl Drop for BrWriteGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.writer.0.store(0, Ordering::Release);
    }
}

/// Per-object read-biased non-IRQ rwlock with lazily allocated 16-slot
/// cache-line-padded per-CPU reader counters (used for `FdTable`):
/// - Single-threaded processes pay 0 extra heap bytes (`slots == null`).
/// - Multi-threaded processes (`CLONE_FILES`) call `enable_percpu()` once so
///   concurrent `pread`/`read`/`write` across up to 16 CPUs cause ZERO
///   cache-line bouncing on the `FdTable` lock.
pub const LAZY_BR_SLOTS: usize = 16;
pub struct LazyBrRwLock<T> {
    writer: AtomicU32,
    fallback_readers: AtomicU32,
    slots: AtomicPtr<[CachePadded<AtomicU32>; LAZY_BR_SLOTS]>,
    data: UnsafeCell<T>,
}
unsafe impl<T: Send + Sync> Sync for LazyBrRwLock<T> {}
unsafe impl<T: Send> Send for LazyBrRwLock<T> {}

pub struct LazyBrReadGuard<'a, T> {
    lock: &'a LazyBrRwLock<T>,
    counter: *const AtomicU32,
}
pub struct LazyBrWriteGuard<'a, T> {
    lock: &'a LazyBrRwLock<T>,
}

impl<T> LazyBrRwLock<T> {
    pub const fn new(v: T) -> Self {
        Self {
            writer: AtomicU32::new(0),
            fallback_readers: AtomicU32::new(0),
            slots: AtomicPtr::new(core::ptr::null_mut()),
            data: UnsafeCell::new(v),
        }
    }
    /// Lazily install per-CPU cache-line-padded reader slots (called on `CLONE_FILES`).
    pub fn enable_percpu(&self) {
        if !self.slots.load(Ordering::Acquire).is_null() { return }
        let boxed = Box::new([const { CachePadded::new(AtomicU32::new(0)) }; LAZY_BR_SLOTS]);
        let ptr = Box::into_raw(boxed);
        if self.slots.compare_exchange(core::ptr::null_mut(), ptr, Ordering::AcqRel, Ordering::Acquire).is_err() {
            unsafe { drop(Box::from_raw(ptr)); }
        }
    }
    #[inline]
    pub fn read(&self) -> LazyBrReadGuard<'_, T> {
        #[cfg(debug_assertions)]
        if crate::arch::gdt::in_irq() { irq_lock_panic(); }
        let sp = self.slots.load(Ordering::Acquire);
        let counter: *const AtomicU32 = if !sp.is_null() {
            let slot = (crate::arch::gdt::cpu_id_safe() as usize) & (LAZY_BR_SLOTS - 1);
            unsafe { &(*sp)[slot].0 as *const AtomicU32 }
        } else {
            &self.fallback_readers as *const AtomicU32
        };
        let mut spins = 0u32;
        let mut start_tsc = 0u64;
        let addr = self as *const Self as usize;
        loop {
            while self.writer.load(Ordering::Acquire) != 0 {
                cpu::pause();
                check_spin_timeout("LazyBrRwLock::read", UNHELD, addr, &mut spins, &mut start_tsc);
            }
            unsafe { (*counter).fetch_add(1, Ordering::SeqCst) };
            if self.writer.load(Ordering::SeqCst) == 0 {
                return LazyBrReadGuard { lock: self, counter };
            }
            unsafe { (*counter).fetch_sub(1, Ordering::SeqCst) };
        }
    }
    #[inline]
    pub fn lock(&self) -> LazyBrWriteGuard<'_, T> {
        #[cfg(debug_assertions)]
        if crate::arch::gdt::in_irq() { irq_lock_panic(); }
        let mut spins = 0u32;
        let mut start_tsc = 0u64;
        let addr = self as *const Self as usize;
        while self.writer.compare_exchange_weak(0, 1, Ordering::SeqCst, Ordering::Relaxed).is_err() {
            while self.writer.load(Ordering::Relaxed) != 0 {
                cpu::pause();
                check_spin_timeout("LazyBrRwLock::write", UNHELD, addr, &mut spins, &mut start_tsc);
            }
        }
        while self.fallback_readers.load(Ordering::SeqCst) != 0 {
            cpu::pause();
            check_spin_timeout("LazyBrRwLock::write_drain", UNHELD, addr, &mut spins, &mut start_tsc);
        }
        let sp = self.slots.load(Ordering::SeqCst);
        if !sp.is_null() {
            let n = (crate::arch::smp::online_cpus() as usize).min(LAZY_BR_SLOTS);
            for c in 0..n {
                while unsafe { (*sp)[c].0.load(Ordering::SeqCst) } != 0 {
                    cpu::pause();
                    check_spin_timeout("LazyBrRwLock::write_slot", c as u32, addr, &mut spins, &mut start_tsc);
                }
            }
        }
        LazyBrWriteGuard { lock: self }
    }
    #[inline] pub fn write(&self) -> LazyBrWriteGuard<'_, T> { self.lock() }
    #[inline] pub fn get_mut(&mut self) -> &mut T { self.data.get_mut() }
    #[inline] pub fn data_ptr(&self) -> *mut T { self.data.get() }
}
impl<T> Drop for LazyBrRwLock<T> {
    fn drop(&mut self) {
        let sp = *self.slots.get_mut();
        if !sp.is_null() {
            unsafe { drop(Box::from_raw(sp)); }
        }
    }
}
impl<T> Deref for LazyBrReadGuard<'_, T> { type Target = T; #[inline] fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T> Drop for LazyBrReadGuard<'_, T> {
    #[inline] fn drop(&mut self) { unsafe { (*self.counter).fetch_sub(1, Ordering::Release) }; }
}
impl<T> Deref for LazyBrWriteGuard<'_, T> { type Target = T; #[inline] fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T> DerefMut for LazyBrWriteGuard<'_, T> { #[inline] fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } } }
impl<T> Drop for LazyBrWriteGuard<'_, T> {
    #[inline] fn drop(&mut self) { self.lock.writer.store(0, Ordering::Release); }
}

/// Sleeping mutex for locks held across blocking I/O (e.g. ext4 metadata & JBD2
/// commits over NVMe). Never disables interrupts: waiters sleep on a `WaitQueue`
/// instead of spinning with `cli`, keeping CPU 0 responsive to NVMe/NIC/timer
/// IRQs and preventing SMP spinlock starvation. Falls back to spinning before
/// the scheduler is up or when called with IRQs disabled (e.g. panic/shutdown).
pub struct SleepMutex<T: ?Sized> {
    locked: AtomicBool,
    wq: crate::task::wait::WaitQueue,
    data: UnsafeCell<T>,
}
unsafe impl<T: ?Sized + Send> Sync for SleepMutex<T> {}
unsafe impl<T: ?Sized + Send> Send for SleepMutex<T> {}

pub struct SleepMutexGuard<'a, T: ?Sized> {
    lock: &'a SleepMutex<T>,
}

impl<T> SleepMutex<T> {
    pub const fn new(v: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            wq: crate::task::wait::WaitQueue::new(),
            data: UnsafeCell::new(v),
        }
    }
}
impl<T: ?Sized> SleepMutex<T> {
    #[inline]
    pub fn try_lock(&self) -> Option<SleepMutexGuard<'_, T>> {
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            Some(SleepMutexGuard { lock: self })
        } else {
            None
        }
    }
    #[inline]
    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Acquire)
    }
    #[inline]
    pub fn lock(&self) -> SleepMutexGuard<'_, T> {
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            return SleepMutexGuard { lock: self };
        }
        let can_sleep = crate::arch::gdt::percpu().current != 0 && cpu::irqs_enabled();
        loop {
            if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                return SleepMutexGuard { lock: self };
            }
            if can_sleep {
                crate::task::wait::wait_uninterruptible(&[&self.wq], || {
                    self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok()
                });
                return SleepMutexGuard { lock: self };
            } else {
                cpu::pause();
            }
        }
    }
}
impl<T: ?Sized> Deref for SleepMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } }
}
impl<T: ?Sized> DerefMut for SleepMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } }
}
impl<T: ?Sized> Drop for SleepMutexGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        self.lock.wq.wake_all();
    }
}

/// Write-once cell for boot-time globals.
pub struct Once<T> { v: UnsafeCell<Option<T>> }
unsafe impl<T: Send + Sync> Sync for Once<T> {}
impl<T> Once<T> {
    pub const fn new() -> Self { Self { v: UnsafeCell::new(None) } }
    pub fn set(&self, v: T) { unsafe { *self.v.get() = Some(v) } }
    #[inline] pub fn get(&self) -> &T { unsafe { (*self.v.get()).as_ref().unwrap_unchecked() } }
    pub fn try_get(&self) -> Option<&T> { unsafe { (*self.v.get()).as_ref() } }
}
