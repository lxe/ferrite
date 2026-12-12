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
    if holder != me && holder < crate::arch::smp::online_cpus() {
        crate::time::capture_cpu_nmi(holder as usize);
    }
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

#[cfg(debug_assertions)]
#[inline(always)]
fn check_not_in_irq() {
    if crate::arch::gdt::in_irq() && !crate::arch::smp::is_panicking() {
        irq_lock_panic();
    }
}

#[cfg(feature = "lockdep")]
static IN_EARLY_INIT: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub fn set_early_init(v: bool) {
    #[cfg(feature = "lockdep")]
    IN_EARLY_INIT.store(v, Ordering::Release);
    #[cfg(not(feature = "lockdep"))]
    let _ = v;
}

/// Assert that the current context is allowed to sleep (no spinlocks/rwlocks
/// held, IRQs enabled, not in hardware IRQ context). Compiles to 0 instructions
/// unless `--features lockdep` is enabled.
#[inline(always)]
pub fn might_sleep(ctx: &'static str) {
    #[cfg(feature = "lockdep")]
    lockdep::check_can_sleep(ctx, "sleep");
    #[cfg(not(feature = "lockdep"))]
    let _ = ctx;
}

/// Assert that the current context is allowed to take a blocking user page
/// fault (no spinlocks/rwlocks held, IRQs enabled, not in IRQ context).
/// Compiles to 0 instructions unless `--features lockdep` is enabled.
#[inline(always)]
pub fn might_fault(ctx: &'static str) {
    #[cfg(feature = "lockdep")]
    lockdep::check_can_sleep(ctx, "page fault");
    #[cfg(not(feature = "lockdep"))]
    let _ = ctx;
}

#[cfg(feature = "lockdep")]
mod lockdep {
    use core::cell::UnsafeCell;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use crate::arch::{cpu, gdt, smp};

    const MAX_CLASSES: usize = 128;
    const CLASS_UNTRACKED: u8 = 0x7f;
    const READ_BIT: u8 = 0x80;
    const CLASS_MASK: u8 = 0x7f;

    struct GraphInner {
        names: [&'static str; MAX_CLASSES],
        /// Directed lock-order adjacency bitmask: bit `b` set in `edges[a]` means
        /// a lock of class `a` was held while acquiring a lock of class `b`.
        edges: [u128; MAX_CLASSES],
    }

    struct Graph {
        lock: AtomicBool,
        count: AtomicUsize,
        inner: UnsafeCell<GraphInner>,
    }
    unsafe impl Sync for Graph {}

    static GRAPH: Graph = Graph {
        lock: AtomicBool::new(false),
        count: AtomicUsize::new(0),
        inner: UnsafeCell::new(GraphInner {
            names: [""; MAX_CLASSES],
            edges: [0u128; MAX_CLASSES],
        }),
    };

    #[inline]
    fn graph_lock() {
        while GRAPH.lock.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            cpu::pause();
        }
    }

    #[inline]
    fn graph_unlock() {
        GRAPH.lock.store(false, Ordering::Release);
    }

    /// Skip low-level infrastructure locks (allocator, serial, klog, wait queues)
    /// and generic primitives where unrelated subsystems share the same inner type.
    fn is_tracked_class(name: &'static str) -> bool {
        if !name.contains("ferrite::") { return false }
        if name.contains("klog")
            || name.contains("serial")
            || name.contains("fbcon")
            || name.contains("console")
            || name.contains("alloc")
            || name.contains("heap")
            || name.contains("frame")
            || name.contains("WaitQueue")
            || name.contains("Waiter")
            || name.contains("Slab")
        {
            return false;
        }
        true
    }

    fn class_id_for(name: &'static str) -> u8 {
        if !is_tracked_class(name) { return CLASS_UNTRACKED }
        graph_lock();
        let id = unsafe {
            let inner = &mut *GRAPH.inner.get();
            let n = GRAPH.count.load(Ordering::Relaxed);
            let mut found = None;
            for i in 0..n {
                if inner.names[i] == name {
                    found = Some(i as u8);
                    break;
                }
            }
            if let Some(i) = found {
                i
            } else if n < MAX_CLASSES - 1 {
                inner.names[n] = name;
                GRAPH.count.store(n + 1, Ordering::Relaxed);
                n as u8
            } else {
                CLASS_UNTRACKED
            }
        };
        graph_unlock();
        id
    }

    /// Returns true if `target` is reachable from `start` in `GRAPH.edges`.
    fn reachable(inner: &GraphInner, start: usize, target: usize) -> bool {
        let mut visited: u128 = 1u128 << start;
        let mut frontier: u128 = inner.edges[start];
        while frontier != 0 {
            if (frontier & (1u128 << target)) != 0 {
                return true;
            }
            let next_bit = frontier.trailing_zeros() as usize;
            frontier &= !(1u128 << next_bit);
            if (visited & (1u128 << next_bit)) == 0 {
                visited |= 1u128 << next_bit;
                frontier |= inner.edges[next_bit] & !visited;
            }
        }
        false
    }

    #[cold]
    #[inline(never)]
    pub fn check_can_sleep(ctx: &'static str, action: &'static str) {
        if !gdt::gs_ready() || smp::is_panicking() || gdt::current_ptr() == 0 || super::IN_EARLY_INIT.load(Ordering::Acquire) {
            return;
        }
        let pc = gdt::percpu();
        let depth = pc.atomic_depth.load(Ordering::Relaxed);
        let irqs = cpu::irqs_enabled();
        let in_irq = gdt::in_irq();
        if depth > 0 || !irqs || in_irq {
            let held_class = if pc.lock_depth > 0 {
                let c = pc.lock_stack[(pc.lock_depth - 1) as usize].0 & CLASS_MASK;
                if (c as usize) < MAX_CLASSES - 1 {
                    unsafe { (*GRAPH.inner.get()).names[c as usize] }
                } else {
                    "<untracked>"
                }
            } else {
                "<none>"
            };
            panic!(
                "lockdep: {} attempted in atomic context at {} on CPU {} (atomic_depth={}, irqs={}, in_irq={}, top_lock={})",
                action, ctx, gdt::cpu_id_safe(), depth, irqs, in_irq, held_class
            );
        }
    }

    #[inline]
    pub fn atomic_enter() {
        if gdt::gs_ready() {
            gdt::percpu().atomic_depth.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn atomic_exit() {
        if gdt::gs_ready() {
            gdt::percpu().atomic_depth.fetch_sub(1, Ordering::Relaxed);
        }
    }

    pub fn lock_enter(name: &'static str, addr: usize, is_read: bool) {
        if !gdt::gs_ready() { return }
        let irq = cpu::irq_save();
        let pc = gdt::percpu();
        pc.atomic_depth.fetch_add(1, Ordering::Relaxed);
        if smp::is_panicking() {
            cpu::irq_restore(irq);
            return;
        }
        let cid = class_id_for(name);
        let depth = pc.lock_depth as usize;
        // 1. Detect immediate same-address self-deadlock before we spin forever.
        for i in 0..depth {
            let (entry_tag, entry_addr) = pc.lock_stack[i];
            if entry_addr == addr {
                let prev_read = (entry_tag & READ_BIT) != 0;
                if !(is_read && prev_read) {
                    cpu::irq_restore(irq);
                    panic!(
                        "lockdep: recursive self-deadlock on {} (addr={:#x}, read={}, prev_read={}) on CPU {}",
                        name, addr, is_read, prev_read, gdt::cpu_id_safe()
                    );
                }
            }
        }
        // 2. Check & record directed edges (held_class -> cid) in lock order DAG.
        // Only record edges in task context (outside hardware IRQs, which run
        // asynchronously on top of arbitrary non-IRQ locks).
        if cid != CLASS_UNTRACKED && !gdt::in_irq() && depth > 0 {
            let mut inversion: Option<&'static str> = None;
            graph_lock();
            unsafe {
                let inner = &mut *GRAPH.inner.get();
                for i in 0..depth {
                    let prev_cid = pc.lock_stack[i].0 & CLASS_MASK;
                    if prev_cid == CLASS_UNTRACKED || prev_cid == cid { continue }
                    let edge_bit = 1u128 << (cid as usize);
                    if (inner.edges[prev_cid as usize] & edge_bit) == 0 {
                        if reachable(inner, cid as usize, prev_cid as usize) {
                            inversion = Some(inner.names[prev_cid as usize]);
                            break;
                        }
                        inner.edges[prev_cid as usize] |= edge_bit;
                    }
                }
            }
            graph_unlock();
            if let Some(prev_name) = inversion {
                cpu::irq_restore(irq);
                panic!(
                    "lockdep: AB-BA lock order inversion on CPU {}: acquiring {} while holding {} (reverse order already observed!)",
                    gdt::cpu_id_safe(), name, prev_name
                );
            }
        }
        if depth < pc.lock_stack.len() {
            let tag = cid | if is_read { READ_BIT } else { 0 };
            pc.lock_stack[depth] = (tag, addr);
            pc.lock_depth = (depth + 1) as u8;
        }
        cpu::irq_restore(irq);
    }

    pub fn lock_exit(addr: usize) {
        if !gdt::gs_ready() { return }
        let irq = cpu::irq_save();
        let pc = gdt::percpu();
        pc.atomic_depth.fetch_sub(1, Ordering::Relaxed);
        let depth = pc.lock_depth as usize;
        // Search from top of stack so out-of-order drops stay balanced.
        for i in (0..depth).rev() {
            if pc.lock_stack[i].1 == addr {
                for j in i..depth - 1 {
                    pc.lock_stack[j] = pc.lock_stack[j + 1];
                }
                pc.lock_depth = (depth - 1) as u8;
                break;
            }
        }
        cpu::irq_restore(irq);
    }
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
        #[cfg(feature = "lockdep")]
        lockdep::lock_enter(core::any::type_name::<T>(), self as *const Self as *const () as usize, false);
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
            #[cfg(feature = "lockdep")]
            lockdep::lock_enter(core::any::type_name::<T>(), self as *const Self as *const () as usize, false);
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
        #[cfg(feature = "lockdep")]
        lockdep::lock_exit(self.lock as *const SpinLock<T> as *const () as usize);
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
        check_not_in_irq();
        #[cfg(feature = "lockdep")]
        lockdep::lock_enter(core::any::type_name::<T>(), self as *const Self as *const () as usize, false);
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
        #[cfg(feature = "lockdep")]
        lockdep::lock_exit(self.lock as *const RawSpinLock<T> as *const () as usize);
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
        check_not_in_irq();
        #[cfg(feature = "lockdep")]
        lockdep::lock_enter(core::any::type_name::<T>(), self as *const Self as *const () as usize, true);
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
        check_not_in_irq();
        #[cfg(feature = "lockdep")]
        lockdep::lock_enter(core::any::type_name::<T>(), self as *const Self as *const () as usize, false);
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
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "lockdep")]
        lockdep::lock_exit(self.lock as *const RawRwLock<T> as *const () as usize);
        self.lock.state.fetch_sub(1, Ordering::Release);
    }
}
impl<T: ?Sized> Deref for RawRwWriteGuard<'_, T> { type Target = T; #[inline] fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T: ?Sized> DerefMut for RawRwWriteGuard<'_, T> { #[inline] fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } } }
impl<T: ?Sized> Drop for RawRwWriteGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "lockdep")]
        lockdep::lock_exit(self.lock as *const RawRwLock<T> as *const () as usize);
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
        check_not_in_irq();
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
                #[cfg(feature = "lockdep")]
                lockdep::atomic_enter();
                return BrReadGuard { lock: self, slot };
            }
            self.readers[slot].0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    #[inline]
    pub fn write(&self) -> BrWriteGuard<'_> {
        #[cfg(debug_assertions)]
        check_not_in_irq();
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
        #[cfg(feature = "lockdep")]
        lockdep::atomic_enter();
        BrWriteGuard { lock: self }
    }
}
impl Drop for BrReadGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "lockdep")]
        lockdep::atomic_exit();
        self.lock.readers[self.slot].0.fetch_sub(1, Ordering::Release);
    }
}
impl Drop for BrWriteGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "lockdep")]
        lockdep::atomic_exit();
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
        check_not_in_irq();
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
                #[cfg(feature = "lockdep")]
                lockdep::atomic_enter();
                return LazyBrReadGuard { lock: self, counter };
            }
            unsafe { (*counter).fetch_sub(1, Ordering::SeqCst) };
        }
    }
    #[inline]
    pub fn lock(&self) -> LazyBrWriteGuard<'_, T> {
        #[cfg(debug_assertions)]
        check_not_in_irq();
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
        #[cfg(feature = "lockdep")]
        lockdep::atomic_enter();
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
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "lockdep")]
        lockdep::atomic_exit();
        unsafe { (*self.counter).fetch_sub(1, Ordering::Release) };
    }
}
impl<T> Deref for LazyBrWriteGuard<'_, T> { type Target = T; #[inline] fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T> DerefMut for LazyBrWriteGuard<'_, T> { #[inline] fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } } }
impl<T> Drop for LazyBrWriteGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "lockdep")]
        lockdep::atomic_exit();
        self.lock.writer.store(0, Ordering::Release);
    }
}

/// Sleeping mutex for locks held across blocking I/O (e.g. ext4 metadata & JBD2
/// commits over NVMe). Never disables interrupts: waiters sleep on a `WaitQueue`
/// instead of spinning with `cli`, keeping CPU 0 responsive to NVMe/NIC/timer
/// IRQs and preventing SMP spinlock starvation. Falls back to spinning before
/// the scheduler is up or when called with IRQs disabled (e.g. panic/shutdown).
pub struct SleepMutex<T: ?Sized> {
    locked: AtomicBool,
    waiters: AtomicU32,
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
            waiters: AtomicU32::new(0),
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
        might_sleep("SleepMutex::lock");
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            return SleepMutexGuard { lock: self };
        }
        let can_sleep = crate::arch::gdt::percpu().current != 0 && cpu::irqs_enabled();
        loop {
            if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                return SleepMutexGuard { lock: self };
            }
            if can_sleep {
                self.waiters.fetch_add(1, Ordering::SeqCst);
                crate::task::wait::wait_uninterruptible(&[&self.wq], || {
                    self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok()
                });
                self.waiters.fetch_sub(1, Ordering::Release);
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
    #[inline]
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::SeqCst);
        if self.lock.waiters.load(Ordering::SeqCst) != 0 {
            self.lock.wq.wake_all();
        }
    }
}

/// Sleeping reader-writer lock (Linux `rw_semaphore` semantics) for broad
/// task-context boundaries such as `Mm::inner` (`mmap_lock`).
///
/// - Uncontended `read()` / `write()` take a single atomic CAS (0 ns penalty vs `RawRwLock`).
/// - Contended callers sleep on `WaitQueue` with IRQs enabled instead of spinning,
///   with writer preference (`waiting_writers`) so writers never starve under reader storms.
/// - Exhaustively model-checked in Loom (`tools/ferrite-model`: `sleep_rwlock_reader_writer_exclusion_and_no_lost_wakeup`).
pub struct SleepRwLock<T: ?Sized> {
    /// `0` = unlocked, `1..WRITER` = active readers, `WRITER` (`u32::MAX`) = writer held.
    state: AtomicU32,
    waiting_writers: AtomicU32,
    waiters: AtomicU32,
    wq: crate::task::wait::WaitQueue,
    data: UnsafeCell<T>,
}
unsafe impl<T: ?Sized + Send + Sync> Sync for SleepRwLock<T> {}
unsafe impl<T: ?Sized + Send> Send for SleepRwLock<T> {}

pub struct SleepRwReadGuard<'a, T: ?Sized> {
    lock: &'a SleepRwLock<T>,
}
pub struct SleepRwWriteGuard<'a, T: ?Sized> {
    lock: &'a SleepRwLock<T>,
}

const RW_WRITER: u32 = u32::MAX;
/// Brief adaptive optimistic spin before sleeping (mirrors Linux `rwsem`
/// optimistic spinning): short ~1 us VMA/fault critical sections avoid a full
/// scheduler sleep/wake roundtrip while long I/O holders still sleep cleanly.
const RW_OPT_SPINS: u32 = 128;

impl<T> SleepRwLock<T> {
    pub const fn new(v: T) -> Self {
        Self {
            state: AtomicU32::new(0),
            waiting_writers: AtomicU32::new(0),
            waiters: AtomicU32::new(0),
            wq: crate::task::wait::WaitQueue::new(),
            data: UnsafeCell::new(v),
        }
    }
}

impl<T: ?Sized> SleepRwLock<T> {
    #[inline]
    fn try_read_acquire(&self) -> bool {
        let s = self.state.load(Ordering::Acquire);
        s < RW_WRITER - 1
            && self.waiting_writers.load(Ordering::Acquire) == 0
            && self.state.compare_exchange(s, s + 1, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }

    #[inline]
    pub fn read(&self) -> SleepRwReadGuard<'_, T> {
        might_sleep("SleepRwLock::read");
        if self.try_read_acquire() {
            return SleepRwReadGuard { lock: self };
        }
        let can_sleep = crate::arch::gdt::percpu().current != 0 && cpu::irqs_enabled();
        loop {
            for _ in 0..RW_OPT_SPINS {
                cpu::pause();
                if self.try_read_acquire() {
                    return SleepRwReadGuard { lock: self };
                }
            }
            if can_sleep {
                self.waiters.fetch_add(1, Ordering::SeqCst);
                crate::task::wait::wait_uninterruptible(&[&self.wq], || {
                    self.try_read_acquire().then_some(())
                });
                self.waiters.fetch_sub(1, Ordering::Release);
                return SleepRwReadGuard { lock: self };
            }
        }
    }

    #[inline]
    pub fn write(&self) -> SleepRwWriteGuard<'_, T> {
        might_sleep("SleepRwLock::write");
        if self.state.compare_exchange(0, RW_WRITER, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            return SleepRwWriteGuard { lock: self };
        }
        let can_sleep = crate::arch::gdt::percpu().current != 0 && cpu::irqs_enabled();
        loop {
            for _ in 0..RW_OPT_SPINS {
                cpu::pause();
                if self.state.compare_exchange(0, RW_WRITER, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    return SleepRwWriteGuard { lock: self };
                }
            }
            if can_sleep {
                self.waiting_writers.fetch_add(1, Ordering::SeqCst);
                self.waiters.fetch_add(1, Ordering::SeqCst);
                crate::task::wait::wait_uninterruptible(&[&self.wq], || {
                    self.state.compare_exchange(0, RW_WRITER, Ordering::Acquire, Ordering::Relaxed).ok()
                });
                self.waiting_writers.fetch_sub(1, Ordering::SeqCst);
                self.waiters.fetch_sub(1, Ordering::Release);
                return SleepRwWriteGuard { lock: self };
            }
        }
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }
}

impl<T: ?Sized> Deref for SleepRwReadGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } }
}
impl<T: ?Sized> Drop for SleepRwReadGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        let prev = self.lock.state.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 && self.lock.waiters.load(Ordering::SeqCst) != 0 {
            self.lock.wq.wake_all();
        }
    }
}

impl<T: ?Sized> Deref for SleepRwWriteGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } }
}
impl<T: ?Sized> DerefMut for SleepRwWriteGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } }
}
impl<T: ?Sized> Drop for SleepRwWriteGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.state.store(0, Ordering::SeqCst);
        if self.lock.waiters.load(Ordering::SeqCst) != 0 {
            self.lock.wq.wake_all();
        }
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

/// Zero-sized compile-time lock-ordering hierarchy (Fuchsia Netstack3 pattern).
///
/// Total order enforced strictly by Rust's type system & borrow checker with
/// 0 bytes of runtime memory and 0 instructions in release builds:
/// `Unlocked < MmLevel < FsLevel < FutexLevel < NetLevel < TimerLevel < SchedLevel`
///
/// Locking an `OrderedSpinLock<L, T>` mutably borrows a `&mut LockToken<Cur>`
/// (where `Cur: LockBefore<L>`) and yields `(SpinGuard<'a, T>, LockToken<L>)`.
/// Because the higher-level token is mutably borrowed until the guard drops,
/// acquiring any lock at level `<= L` while holding `L` is a compile error.
pub mod lock_order {
    use core::marker::PhantomData;
    use super::{RawSpinGuard, RawSpinLock, SpinGuard, SpinLock};

    pub struct Unlocked;
    pub struct MmLevel;
    pub struct FsLevel;
    pub struct FutexLevel;
    pub struct NetLevel;
    pub struct TimerLevel;
    pub struct SchedLevel;

    /// Marker trait indicating lock level `Self` strictly precedes `Target`.
    pub trait LockBefore<Target> {}

    macro_rules! impl_lock_before {
        ($a:ty => $($b:ty),+ $(,)?) => {
            $(impl LockBefore<$b> for $a {})+
        };
    }

    impl_lock_before!(Unlocked   => MmLevel, FsLevel, FutexLevel, NetLevel, TimerLevel, SchedLevel);
    impl_lock_before!(MmLevel    => FsLevel, FutexLevel, NetLevel, TimerLevel, SchedLevel);
    impl_lock_before!(FsLevel    => FutexLevel, NetLevel, TimerLevel, SchedLevel);
    impl_lock_before!(FutexLevel => NetLevel, TimerLevel, SchedLevel);
    impl_lock_before!(NetLevel   => TimerLevel, SchedLevel);
    impl_lock_before!(TimerLevel => SchedLevel);

    /// Zero-sized capability token proving all currently held ordered locks
    /// have rank `<= L`.
    pub struct LockToken<L>(PhantomData<L>);

    impl LockToken<Unlocked> {
        /// Create a root token when no ordered locks are currently held.
        #[inline(always)]
        pub fn unlocked() -> Self {
            Self(PhantomData)
        }
    }

    impl<L> LockToken<L> {
        /// Explicitly construct a token at level `L` when entering from a caller
        /// already holding an unstructured lock at rank `L` (e.g. `NET`).
        #[inline(always)]
        pub const fn at_level() -> Self {
            Self(PhantomData)
        }
    }

    /// `SpinLock<T>` bound to compile-time hierarchy level `L`.
    pub struct OrderedSpinLock<L, T: ?Sized> {
        _level: PhantomData<L>,
        inner: SpinLock<T>,
    }
    unsafe impl<L, T: ?Sized + Send> Sync for OrderedSpinLock<L, T> {}
    unsafe impl<L, T: ?Sized + Send> Send for OrderedSpinLock<L, T> {}

    impl<L, T> OrderedSpinLock<L, T> {
        pub const fn new(v: T) -> Self {
            Self { _level: PhantomData, inner: SpinLock::new(v) }
        }
    }

    impl<L, T: ?Sized> OrderedSpinLock<L, T> {
        #[inline(always)]
        pub fn lock<'a, Cur: LockBefore<L>>(&'a self, _tok: &'a mut LockToken<Cur>) -> (SpinGuard<'a, T>, LockToken<L>) {
            (self.inner.lock(), LockToken(PhantomData))
        }
        #[inline(always)]
        pub fn try_lock<'a, Cur: LockBefore<L>>(&'a self, _tok: &'a mut LockToken<Cur>) -> Option<(SpinGuard<'a, T>, LockToken<L>)> {
            self.inner.try_lock().map(|g| (g, LockToken(PhantomData)))
        }
    }

    /// `RawSpinLock<T>` bound to compile-time hierarchy level `L`.
    pub struct OrderedRawSpinLock<L, T: ?Sized> {
        _level: PhantomData<L>,
        inner: RawSpinLock<T>,
    }
    unsafe impl<L, T: ?Sized + Send> Sync for OrderedRawSpinLock<L, T> {}
    unsafe impl<L, T: ?Sized + Send> Send for OrderedRawSpinLock<L, T> {}

    impl<L, T> OrderedRawSpinLock<L, T> {
        pub const fn new(v: T) -> Self {
            Self { _level: PhantomData, inner: RawSpinLock::new(v) }
        }
    }

    impl<L, T: ?Sized> OrderedRawSpinLock<L, T> {
        #[inline(always)]
        pub fn lock<'a, Cur: LockBefore<L>>(&'a self, _tok: &'a mut LockToken<Cur>) -> (RawSpinGuard<'a, T>, LockToken<L>) {
            (self.inner.lock(), LockToken(PhantomData))
        }
    }
}
