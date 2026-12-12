//! Time: invariant TSC clocksource, CMOS wall clock at boot, tickless timers.
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::arch::cpu::{self, rdtsc};

static TSC_KHZ: AtomicU64 = AtomicU64::new(0);
static TSC0: AtomicU64 = AtomicU64::new(0);
static MULT: AtomicU64 = AtomicU64::new(0); // ns = (tsc * MULT) >> 32
static BOOT_EPOCH_NS: AtomicU64 = AtomicU64::new(0);
static REALTIME_ADJ: AtomicU64 = AtomicU64::new(0); // added on settimeofday (wrapping)

pub fn tsc_khz() -> u64 { TSC_KHZ.load(Ordering::Relaxed) }

fn calibrate() -> u64 {
    // 1. hypervisor timing leaf (KVM/QEMU with invtsc)
    let (max_hv, ..) = cpu::cpuid(0x4000_0000, 0);
    let (_, _, c1, _) = cpu::cpuid(1, 0);
    if c1 & (1 << 31) != 0 && max_hv >= 0x4000_0010 {
        let (khz, ..) = cpu::cpuid(0x4000_0010, 0);
        if khz != 0 { return khz as u64; }
    }
    // 2. CPUID 0x15 crystal ratio (Raptor Lake i7-13700: 38.4 MHz * 110 / 2 = 2112 MHz)
    let (max, ..) = cpu::cpuid(0, 0);
    if max >= 0x15 {
        let (den, num, hz, _) = cpu::cpuid(0x15, 0);
        if den != 0 && num != 0 && hz != 0 { return hz as u64 * num as u64 / den as u64 / 1000; }
    }
    if max >= 0x16 {
        let (base_mhz, ..) = cpu::cpuid(0x16, 0);
        if (base_mhz & 0xffff) != 0 { return (base_mhz & 0xffff) as u64 * 1000; }
    }
    // 3. PIT channel 2, 10 ms
    unsafe {
        let p61 = cpu::inb(0x61);
        cpu::outb(0x61, (p61 & !2) | 1);
        cpu::outb(0x43, 0b1011_0000);
        let count: u16 = 11932;
        cpu::outb(0x42, count as u8);
        cpu::outb(0x42, (count >> 8) as u8);
        let t0 = rdtsc();
        while cpu::inb(0x61) & 0x20 == 0 {}
        let t1 = rdtsc();
        cpu::outb(0x61, p61);
        (t1 - t0) / 10
    }
}

fn cmos(reg: u8) -> u8 { unsafe { cpu::outb(0x70, reg); cpu::inb(0x71) } }
fn read_rtc() -> u64 {
    while cmos(0x0a) & 0x80 != 0 {}
    let b = cmos(0x0b);
    let bcd = |v: u8| if b & 4 == 0 { (v & 0xf) + (v >> 4) * 10 } else { v };
    let s = bcd(cmos(0)) as u64;
    let m = bcd(cmos(2)) as u64;
    let h = bcd(cmos(4) & 0x7f) as u64;
    let d = bcd(cmos(7)) as u64;
    let mo = bcd(cmos(8)) as u64;
    let y = bcd(cmos(9)) as u64 + 2000;
    // days from civil (Howard Hinnant)
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2 / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days * 86400 + h * 3600 + m * 60 + s
}

pub fn init() {
    let khz = calibrate();
    TSC_KHZ.store(khz, Ordering::Relaxed);
    MULT.store(((1_000_000u128 << 32) / khz as u128) as u64, Ordering::Relaxed);
    TSC0.store(rdtsc(), Ordering::Relaxed);
    BOOT_EPOCH_NS.store(read_rtc() * 1_000_000_000, Ordering::Relaxed);
}

#[inline]
pub fn tsc_to_ns(t: u64) -> u64 { ((t as u128 * MULT.load(Ordering::Relaxed) as u128) >> 32) as u64 }
#[inline]
pub fn ns_to_tsc(ns: u64) -> u64 {
    let ticks = (ns as u128 * tsc_khz() as u128) / 1_000_000;
    if ticks > u64::MAX as u128 { u64::MAX } else { ticks as u64 }
}
/// Nanoseconds since boot.
#[inline]
pub fn now() -> u64 { tsc_to_ns(rdtsc() - TSC0.load(Ordering::Relaxed)) }
pub fn realtime() -> u64 {
    BOOT_EPOCH_NS.load(Ordering::Relaxed).wrapping_add(REALTIME_ADJ.load(Ordering::Relaxed)).wrapping_add(now())
}
pub fn set_realtime(ns: u64) {
    REALTIME_ADJ.store(ns.wrapping_sub(BOOT_EPOCH_NS.load(Ordering::Relaxed)).wrapping_sub(now()), Ordering::Relaxed);
    crate::vdso::update();
}
pub fn tsc0() -> u64 { TSC0.load(Ordering::Relaxed) }
pub fn mult() -> u64 { MULT.load(Ordering::Relaxed) }
pub fn boot_epoch_ns() -> u64 { BOOT_EPOCH_NS.load(Ordering::Relaxed).wrapping_add(REALTIME_ADJ.load(Ordering::Relaxed)) }

// ---- timers (global timer wheel on CPU 0, per-CPU preemption slices on every CPU) ----

use crate::sync::lock_order::{LockBefore, LockToken, NetLevel, OrderedSpinLock, TimerLevel};

pub type TimerKey = (u64, u64);
struct Timers { map: BTreeMap<TimerKey, Box<dyn FnOnce() + Send>>, seq: u64, net: u64 }
static TIMERS: OrderedSpinLock<TimerLevel, Timers> = OrderedSpinLock::new(Timers { map: BTreeMap::new(), seq: 0, net: u64::MAX });
static GLOBAL_NEXT: AtomicU64 = AtomicU64::new(u64::MAX);

fn update_global_next(t: &Timers) {
    let next = t.map.keys().next().map(|k| k.0).unwrap_or(u64::MAX).min(t.net);
    let prev = GLOBAL_NEXT.swap(next, Ordering::AcqRel);
    if next < prev {
        if crate::arch::gdt::cpu_id() == 0 {
            reprogram_local();
        } else {
            // Wake CPU 0 so it arms its local LAPIC for this earlier global timer.
            crate::irq::send_ipi(crate::arch::smp::apic_id_of(0), crate::irq::TIMER_VEC);
        }
    }
}

pub fn add_timer(deadline_ns: u64, f: Box<dyn FnOnce() + Send>) -> TimerKey {
    let mut tok = LockToken::unlocked();
    let (mut t, _tok) = TIMERS.lock(&mut tok);
    t.seq += 1;
    let k = (deadline_ns, t.seq);
    t.map.insert(k, f);
    update_global_next(&t);
    k
}
pub fn cancel_timer(k: TimerKey) -> bool {
    let mut tok = LockToken::unlocked();
    let (mut t, _tok) = TIMERS.lock(&mut tok);
    t.map.remove(&k).is_some()
}

/// The network stack's next timer (one persistent deadline, u64::MAX = none).
/// Compile-time proven `NetLevel < TimerLevel`: `TIMERS` may be acquired while
/// holding `NET`, never vice versa.
pub fn set_net_deadline_with<L: LockBefore<TimerLevel>>(tok: &mut LockToken<L>, ns: u64) {
    let (mut t, _tok) = TIMERS.lock(tok);
    t.net = ns;
    update_global_next(&t);
}
pub fn set_net_deadline(ns: u64) {
    let mut net_tok = LockToken::<NetLevel>::at_level();
    set_net_deadline_with(&mut net_tok, ns);
}

/// Preemption slice on the current CPU: request a tick at `ns` (u64::MAX = none).
#[inline]
pub fn set_slice_end(ns: u64) {
    let pc = crate::arch::gdt::percpu();
    let armed = pc.timer_armed.load(Ordering::Relaxed);
    if ns == u64::MAX && pc.slice_end.load(Ordering::Relaxed) == u64::MAX {
        // When running a sole task (`slice_end == u64::MAX`), ensure the 2s
        // per-CPU watchdog heartbeat timer is armed if currently disarmed.
        if armed == u64::MAX
            && WATCHDOG_ENABLED.load(Ordering::Relaxed)
            && (pc.cpu_id <= 1 || pc.watchdog_ns.load(Ordering::Relaxed) != 0)
        {
            reprogram_local();
        }
        return;
    }
    pc.slice_end.store(ns, Ordering::Relaxed);
    if ns < armed || (armed == u64::MAX && WATCHDOG_ENABLED.load(Ordering::Relaxed)) {
        reprogram_local();
    }
}

// ---- cross-CPU hard-lockup NMI watchdog ----

const WATCHDOG_TICK_NS: u64 = 2_000_000_000;     // 2 s max LAPIC interval on watchers & busy CPUs
const WATCHDOG_TIMEOUT_NS: u64 = 12_000_000_000; // 12 s without timer tick -> hard lockup
const WATCHDOG_BT_DEPTH: usize = 12;

static WATCHDOG_ENABLED: AtomicBool = AtomicBool::new(false);
static WATCHDOG_TARGET_CPU: AtomicU32 = AtomicU32::new(u32::MAX);
static WATCHDOG_DONE: AtomicBool = AtomicBool::new(false);
static WATCHDOG_RIP: AtomicU64 = AtomicU64::new(0);
static WATCHDOG_RSP: AtomicU64 = AtomicU64::new(0);
static WATCHDOG_RBP: AtomicU64 = AtomicU64::new(0);
static WATCHDOG_RFLAGS: AtomicU64 = AtomicU64::new(0);
static WATCHDOG_BT: [AtomicU64; WATCHDOG_BT_DEPTH] = [const { AtomicU64::new(0) }; WATCHDOG_BT_DEPTH];
/// Per-CPU strike-1 timestamp: requires 2 consecutive watchdog intervals with
/// the same stale `watchdog_ns` (plus a diagnostic `TIMER_VEC` nudge on strike 1)
/// before declaring a fatal HARD LOCKUP, preventing single-tick glitches from
/// crashing a healthy desktop while still catching genuine IRQ-off deadlocks.
static WATCHDOG_STRIKES: [AtomicU64; crate::arch::smp::MAX_CPUS] = [const { AtomicU64::new(0) }; crate::arch::smp::MAX_CPUS];

/// Arm the cross-CPU hard-lockup watchdog once SMP APs are running.
///
/// Ownership invariant: after `enable_watchdog()`, each logical CPU `c` is the
/// sole writer of `percpu(c).watchdog_ns`:
/// - `0` means CPU `c >= 2` is parked in `idle_loop()` (watchdog disarmed).
/// - `> 0` means CPU `c` is active (or is a permanent watcher `c <= 1`) and
///   last proved liveness at that monotonic nanosecond timestamp.
///
/// Decoupling the watchdog from `sched::IDLE_CPUS` eliminates false hard-lockup
/// panics when a remote waker eagerly clears `IDLE_CPUS` before a long-idle
/// core (e.g. an E-core parked in `mwait`) has woken up and refreshed its clock.
pub fn enable_watchdog() {
    let t = now().max(1);
    let n = crate::arch::smp::online_cpus() as usize;
    // Arm the two permanent mutual watcher CPUs (0 and 1); CPUs 2..n start
    // parked in `idle_loop()` with `watchdog_ns == 0` and self-arm upon wakeup.
    for c in 0..n.min(2) {
        let p = crate::arch::smp::percpu_of(c);
        if !p.is_null() {
            unsafe { (*p).watchdog_ns.store(t, Ordering::Release); }
        }
    }
    WATCHDOG_ENABLED.store(true, Ordering::Release);
    reprogram_local();
    // Kick CPU 1 once so its 2 s watchdog timer is armed and can detect a CPU 0 hard lockup.
    if n > 1 {
        crate::irq::send_ipi(crate::arch::smp::apic_id_of(1), crate::irq::TIMER_VEC);
    }
}

/// Disarm this CPU's watchdog right before parking in `idle_loop()` (IRQs disabled).
/// Permanent watchers (CPUs 0 and 1) stay armed and keep ticking every 2 s.
#[inline]
pub fn watchdog_enter_idle() {
    let pc = crate::arch::gdt::percpu();
    if pc.cpu_id >= 2 {
        pc.watchdog_ns.store(0, Ordering::Release);
    }
}

/// Arm this CPU's watchdog with a fresh timestamp and ensure its 2 s LAPIC
/// heartbeat timer is programmed before leaving `idle_loop()` to run tasks.
#[inline]
pub fn watchdog_exit_idle() {
    let pc = crate::arch::gdt::percpu();
    if pc.cpu_id >= 2 && WATCHDOG_ENABLED.load(Ordering::Relaxed) {
        pc.watchdog_ns.store(now().max(1), Ordering::Release);
        if pc.timer_armed.load(Ordering::Relaxed) == u64::MAX {
            reprogram_local();
        }
    }
}

/// Temporarily arm the watchdog while servicing an IRQ on an otherwise-idle
/// CPU (`c >= 2`) so a hard lockup inside an interrupt handler is still caught.
/// Returns `true` if `watchdog_irq_exit` must disarm it again on return.
#[inline]
pub fn watchdog_irq_enter() -> bool {
    if !WATCHDOG_ENABLED.load(Ordering::Relaxed) { return false }
    let pc = crate::arch::gdt::percpu();
    if pc.cpu_id >= 2 && pc.watchdog_ns.load(Ordering::Relaxed) == 0 {
        pc.watchdog_ns.store(now().max(1), Ordering::Release);
        return true;
    }
    false
}

/// Restore the disarmed idle watchdog state after an IRQ on an idle CPU finishes.
#[inline]
pub fn watchdog_irq_exit(was_idle: bool) {
    if was_idle {
        let pc = crate::arch::gdt::percpu();
        pc.watchdog_ns.store(0, Ordering::Release);
    }
}

/// Called from `#NMI` (IST2) on a CPU targeted by the hard-lockup watchdog.
/// Captures the stuck register frame and frame-pointer backtrace lock-free,
/// then halts this CPU while the detector CPU panics and reboots.
pub fn handle_watchdog_nmi(f: &crate::arch::trap::TrapFrame) -> bool {
    let target = WATCHDOG_TARGET_CPU.load(Ordering::Acquire);
    if target == u32::MAX || target != crate::arch::gdt::cpu_id_safe() {
        return false;
    }
    WATCHDOG_RIP.store(f.rip, Ordering::Relaxed);
    WATCHDOG_RSP.store(f.rsp, Ordering::Relaxed);
    WATCHDOG_RBP.store(f.rbp, Ordering::Relaxed);
    WATCHDOG_RFLAGS.store(f.rflags, Ordering::Relaxed);
    let mut bp = f.rbp;
    for slot in &WATCHDOG_BT {
        if bp < crate::mm::PHYS_OFFSET || (bp & 7) != 0 {
            slot.store(0, Ordering::Relaxed);
            break;
        }
        let ret = unsafe { *((bp + 8) as *const u64) };
        let next = unsafe { *(bp as *const u64) };
        slot.store(ret, Ordering::Relaxed);
        if next <= bp || next - bp > 0x10000 { break }
        bp = next;
    }
    WATCHDOG_DONE.store(true, Ordering::Release);
    true
}

/// Print any NMI watchdog capture during `panic()`.
pub fn print_watchdog_snapshot() {
    let target = WATCHDOG_TARGET_CPU.load(Ordering::Acquire);
    if target == u32::MAX || !WATCHDOG_DONE.load(Ordering::Acquire) { return }
    crate::println!(
        "watchdog NMI capture (CPU {}): rip={:#x} rsp={:#x} rbp={:#x} rflags={:#x}",
        target,
        WATCHDOG_RIP.load(Ordering::Relaxed),
        WATCHDOG_RSP.load(Ordering::Relaxed),
        WATCHDOG_RBP.load(Ordering::Relaxed),
        WATCHDOG_RFLAGS.load(Ordering::Relaxed),
    );
    for (i, slot) in WATCHDOG_BT.iter().enumerate() {
        let rip = slot.load(Ordering::Relaxed);
        if rip == 0 { break }
        crate::println!("  nmi #{}: {:#x}", i, rip);
    }
}

/// Send a diagnostic NMI to `cpu` and wait up to 100 ms for it to capture its
/// RIP/RSP/RBP/RFLAGS and 12-frame backtrace (printed automatically on panic).
pub fn capture_cpu_nmi(cpu: usize) {
    if cpu >= crate::arch::smp::online_cpus() as usize { return }
    if WATCHDOG_TARGET_CPU.compare_exchange(u32::MAX, cpu as u32, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
        WATCHDOG_DONE.store(false, Ordering::Release);
        crate::irq::send_nmi(crate::arch::smp::apic_id_of(cpu));
        let wait_end = now().saturating_add(100_000_000);
        while !WATCHDOG_DONE.load(Ordering::Acquire) && now() < wait_end {
            cpu::pause();
        }
    }
}

fn watchdog_check(now_ns: u64, my_cpu: usize) {
    if !WATCHDOG_ENABLED.load(Ordering::Relaxed) || crate::arch::smp::is_panicking() { return }
    let n = crate::arch::smp::online_cpus() as usize;
    if n <= 1 { return }
    for c in 0..n {
        if c == my_cpu { continue }
        let p = crate::arch::smp::percpu_of(c);
        if p.is_null() { continue }
        let last = unsafe { (*p).watchdog_ns.load(Ordering::Acquire) };
        if last == 0 {
            if WATCHDOG_STRIKES[c].load(Ordering::Relaxed) != 0 {
                WATCHDOG_STRIKES[c].store(0, Ordering::Relaxed);
            }
            continue;
        }
        let age = now_ns.saturating_sub(last);
        if age > WATCHDOG_TIMEOUT_NS {
            // Re-read once to rule out a concurrent disarm-to-idle or refresh.
            let last2 = unsafe { (*p).watchdog_ns.load(Ordering::Acquire) };
            if last2 == 0 || now_ns.saturating_sub(last2) <= WATCHDOG_TIMEOUT_NS {
                WATCHDOG_STRIKES[c].store(0, Ordering::Relaxed);
                continue;
            }
            // Strike 1: nudge with TIMER_VEC so a missed LAPIC deadline self-heals
            // and wait one more watchdog tick before panicking.
            if WATCHDOG_STRIKES[c].load(Ordering::Relaxed) != last2 {
                WATCHDOG_STRIKES[c].store(last2, Ordering::Relaxed);
                crate::println!(
                    "ferrite: watchdog: CPU {} stalled {} ms (strike 1/2), nudging",
                    c, age / 1_000_000
                );
                crate::irq::send_ipi(crate::arch::smp::apic_id_of(c), crate::irq::TIMER_VEC);
                continue;
            }
            if WATCHDOG_TARGET_CPU.compare_exchange(u32::MAX, c as u32, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                WATCHDOG_DONE.store(false, Ordering::Release);
                crate::irq::send_nmi(crate::arch::smp::apic_id_of(c));
                let wait_end = now().saturating_add(100_000_000);
                while !WATCHDOG_DONE.load(Ordering::Acquire) && now() < wait_end {
                    cpu::pause();
                }
                let rip = WATCHDOG_RIP.load(Ordering::Relaxed);
                let rsp = WATCHDOG_RSP.load(Ordering::Relaxed);
                let rbp = WATCHDOG_RBP.load(Ordering::Relaxed);
                panic!(
                    "HARD LOCKUP: CPU {} unresponsive for {} ms (rip={:#x} rsp={:#x} rbp={:#x})",
                    c, age / 1_000_000, rip, rsp, rbp
                );
            }
            return;
        } else if WATCHDOG_STRIKES[c].load(Ordering::Relaxed) != 0 {
            WATCHDOG_STRIKES[c].store(0, Ordering::Relaxed);
        }
    }
}

/// Program this CPU's local LAPIC TSC-deadline timer only when an earlier expiry
/// is needed. A later or absent deadline leaves the armed one in place: the
/// resulting early interrupt is harmless and far cheaper than an MSR write (a VM
/// exit under KVM) on every context switch.
fn reprogram_local() {
    reprogram_local_inner(false);
}

fn reprogram_local_inner(from_idle_irq: bool) {
    let irq = cpu::irq_save();
    let pc = crate::arch::gdt::percpu();
    let mut next = pc.slice_end.load(Ordering::Relaxed);
    if pc.cpu_id == 0 {
        next = next.min(GLOBAL_NEXT.load(Ordering::Acquire));
    }
    if WATCHDOG_ENABLED.load(Ordering::Relaxed) {
        let cid = pc.cpu_id as usize;
        let need_wd = cid == 0
            || (cid == 1 && crate::arch::smp::online_cpus() > 1)
            || (!from_idle_irq && pc.watchdog_ns.load(Ordering::Relaxed) != 0);
        if need_wd {
            next = next.min(now().saturating_add(WATCHDOG_TICK_NS));
        }
    }
    if next < pc.timer_armed.load(Ordering::Relaxed) {
        pc.timer_armed.store(next, Ordering::Relaxed);
        let tsc = TSC0.load(Ordering::Relaxed).saturating_add(ns_to_tsc(next));
        // Deadlines beyond the 64-bit TSC horizon (e.g. TIME_T_MAX clock_change_fd)
        // must not wrap below rdtsc() and trigger an infinite LAPIC timer IRQ storm.
        if tsc < u64::MAX {
            crate::irq::set_deadline(tsc.max(1));
        }
    }
    cpu::irq_restore(irq);
}

/// CPU accounting states stored in `PerCpu::acct_state`.
pub const ACCT_IDLE: u32 = 0;
pub const ACCT_SYS: u32 = 1;
pub const ACCT_USER: u32 = 2;

// Linux fixed-point loadavg (11 fractional bits: FIXED_1 = 2048, sampled every 5s)
const LOAD_FIXED_1: u64 = 1 << 11;
const LOAD_EXP_1: u64 = 1884;  // 1/exp(5s/1m)
const LOAD_EXP_5: u64 = 2014;  // 1/exp(5s/5m)
const LOAD_EXP_15: u64 = 2037; // 1/exp(5s/15m)
static LOAD_AVG: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static LAST_LOAD_NS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn charge_acct(pc: &crate::arch::gdt::PerCpu, now_ns: u64, state: u32) -> u64 {
    let prev = pc.acct_last_ns.swap(now_ns, Ordering::Relaxed);
    if prev == 0 || now_ns <= prev {
        return 0;
    }
    let dt = now_ns - prev;
    match state {
        ACCT_IDLE => { pc.acct_idle_ns.fetch_add(dt, Ordering::Relaxed); }
        ACCT_USER => { pc.acct_user_ns.fetch_add(dt, Ordering::Relaxed); }
        _ => { pc.acct_sys_ns.fetch_add(dt, Ordering::Relaxed); }
    }
    dt
}

#[inline]
pub fn acct_enter_idle() {
    let now_ns = now();
    let pc = crate::arch::gdt::percpu();
    let prev_state = pc.acct_state.swap(ACCT_IDLE, Ordering::Relaxed);
    charge_acct(pc, now_ns, prev_state);
}

#[inline]
pub fn acct_exit_idle() {
    let now_ns = now();
    let pc = crate::arch::gdt::percpu();
    let prev_state = pc.acct_state.swap(ACCT_SYS, Ordering::Relaxed);
    charge_acct(pc, now_ns, prev_state);
}

/// Account elapsed runtime on context switch and transition to next task's state.
/// Note: per-task `utime_ns` is owned exclusively by `sched::schedule` (in sync
/// with `last_sched_in` for `CLOCK_THREAD_CPUTIME_ID`), so `acct_switch` only
/// updates per-CPU `/proc/stat` counters.
#[inline]
pub fn acct_switch(next_is_idle: bool, next_is_user: bool, now_ns: u64) {
    let pc = crate::arch::gdt::percpu();
    pc.acct_ctxt.fetch_add(1, Ordering::Relaxed);
    let next_state = if next_is_idle { ACCT_IDLE } else if next_is_user { ACCT_USER } else { ACCT_SYS };
    let prev_state = pc.acct_state.swap(next_state, Ordering::Relaxed);
    let _ = charge_acct(pc, now_ns, prev_state);
}

/// Snapshot `(user_ns, sys_ns, idle_ns, irq_ns, ctxt, intr)` for CPU `c`,
/// folding in any live in-flight delta since `acct_last_ns`.
pub fn cpu_acct_snapshot(c: usize, now_ns: u64) -> (u64, u64, u64, u64, u64, u64) {
    let p = crate::arch::smp::percpu_of(c);
    let pc: &crate::arch::gdt::PerCpu = if !p.is_null() {
        unsafe { &*p }
    } else if c == 0 {
        crate::arch::gdt::percpu()
    } else {
        return (0, 0, now_ns, 0, 0, 0);
    };
    let mut u = pc.acct_user_ns.load(Ordering::Relaxed);
    let mut s = pc.acct_sys_ns.load(Ordering::Relaxed);
    let mut i = pc.acct_idle_ns.load(Ordering::Relaxed);
    let q = pc.acct_irq_ns.load(Ordering::Relaxed);
    let ctxt = pc.acct_ctxt.load(Ordering::Relaxed);
    let intr = pc.acct_intr.load(Ordering::Relaxed);
    let last = pc.acct_last_ns.load(Ordering::Relaxed);
    let st = pc.acct_state.load(Ordering::Relaxed);
    let live = if last == 0 {
        now_ns.saturating_sub(u + s + i + q)
    } else {
        now_ns.saturating_sub(last)
    };
    match st {
        ACCT_IDLE => i += live,
        ACCT_USER => u += live,
        _ => s += live,
    }
    (u, s, i, q, ctxt, intr)
}

/// Return current `(1m, 5m, 15m)` load averages scaled by 100 (for `X.YY` formatting).
pub fn loadavg_centi() -> (u64, u64, u64) {
    let to_centi = |v: u64| ((v * 100) + (LOAD_FIXED_1 / 2)) >> 11;
    (
        to_centi(LOAD_AVG[0].load(Ordering::Relaxed)),
        to_centi(LOAD_AVG[1].load(Ordering::Relaxed)),
        to_centi(LOAD_AVG[2].load(Ordering::Relaxed)),
    )
}

fn update_loadavg(now_ns: u64) {
    let last = LAST_LOAD_NS.load(Ordering::Relaxed);
    if now_ns.saturating_sub(last) < 5_000_000_000 {
        return;
    }
    if LAST_LOAD_NS
        .compare_exchange(last, now_ns, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let active = (crate::task::sched::nr_active() as u64) * LOAD_FIXED_1;
    let calc = |prev: u64, exp: u64| -> u64 {
        let v = prev * exp + active * (LOAD_FIXED_1 - exp);
        (v + (LOAD_FIXED_1 / 2)) >> 11
    };
    LOAD_AVG[0].store(calc(LOAD_AVG[0].load(Ordering::Relaxed), LOAD_EXP_1), Ordering::Relaxed);
    LOAD_AVG[1].store(calc(LOAD_AVG[1].load(Ordering::Relaxed), LOAD_EXP_5), Ordering::Relaxed);
    LOAD_AVG[2].store(calc(LOAD_AVG[2].load(Ordering::Relaxed), LOAD_EXP_15), Ordering::Relaxed);
}

pub fn timer_irq(from_idle: bool, from_user: bool) {
    let now = now();
    let pc = crate::arch::gdt::percpu();
    pc.timer_armed.store(u64::MAX, Ordering::Relaxed);
    if !from_idle {
        pc.watchdog_ns.store(now.max(1), Ordering::Release);
    }
    // Sample per-CPU thermal sensor (throttled to 500ms; no-op when unsupported)
    crate::hwmon::sample_this_cpu(now);
    // Tickless CPU accounting update: attribute elapsed time to idle/user/sys
    let cur_state = if from_idle || pc.current == pc.idle {
        ACCT_IDLE
    } else if from_user {
        ACCT_USER
    } else {
        ACCT_SYS
    };
    pc.acct_state.store(cur_state, Ordering::Relaxed);
    let dt = charge_acct(pc, now, cur_state);
    if dt > 0 && cur_state == ACCT_SYS && pc.current != 0 && pc.current != pc.idle {
        let cur = unsafe { &*(pc.current as *const crate::task::Task) };
        if cur.tid != 0 {
            cur.stime_ns.fetch_add(dt, Ordering::Relaxed);
        }
    }
    if pc.cpu_id == 0 {
        update_loadavg(now);
        crate::vdso::tick(now);
        loop {
            let f = {
                let mut tok = LockToken::unlocked();
                let (mut t, _tok) = TIMERS.lock(&mut tok);
                match t.map.first_key_value() {
                    Some((k, _)) if k.0 <= now => { let k = *k; t.map.remove(&k) }
                    _ => None,
                }
            };
            match f { Some(f) => f(), None => break }
        }
        let wake_net = {
            let mut tok = LockToken::unlocked();
            let (mut t, _tok) = TIMERS.lock(&mut tok);
            let w = if t.net <= now { t.net = u64::MAX; true } else { false };
            let next_global = t.map.keys().next().map(|k| k.0).unwrap_or(u64::MAX).min(t.net);
            GLOBAL_NEXT.store(next_global, Ordering::Release);
            w
        };
        if wake_net { crate::inet::wake(); }
    }
    if pc.cpu_id <= 1 {
        watchdog_check(now, pc.cpu_id as usize);
    }
    if pc.slice_end.load(Ordering::Relaxed) <= now {
        pc.slice_end.store(u64::MAX, Ordering::Relaxed);
        crate::task::sched::set_need_resched();
    }
    reprogram_local_inner(from_idle);
}

/// Render a Linux-compatible `/proc/timer_list` snapshot (`Timer List Version`,
/// `now at <ns> nsecs`, per-CPU LAPIC deadlines, and active global timers).
pub fn timer_list_snapshot() -> alloc::vec::Vec<u8> {
    use core::fmt::Write as _;
    let now_ns = now();
    let (keys, net_dl) = {
        let mut tok = LockToken::unlocked();
        let (t, _tok) = TIMERS.lock(&mut tok);
        let keys: alloc::vec::Vec<TimerKey> = t.map.keys().copied().collect();
        (keys, t.net)
    };
    let ncpus = crate::arch::smp::online_cpus() as usize;
    let mut s = alloc::string::String::new();
    let _ = writeln!(s, "Timer List Version: v0.11");
    let _ = writeln!(s, "HRTIMER_MAX_CLOCK_BASES: 8");
    let _ = writeln!(s, "now at {} nsecs", now_ns);
    for c in 0..ncpus {
        let p = crate::arch::smp::percpu_of(c);
        let (armed, slice_end) = if !p.is_null() {
            let pc = unsafe { &*p };
            (pc.timer_armed.load(Ordering::Relaxed), pc.slice_end.load(Ordering::Relaxed))
        } else if c == 0 {
            let pc = crate::arch::gdt::percpu();
            (pc.timer_armed.load(Ordering::Relaxed), pc.slice_end.load(Ordering::Relaxed))
        } else {
            (u64::MAX, u64::MAX)
        };
        let _ = writeln!(s, "\ncpu: {}", c);
        let _ = writeln!(s, " clock 0:");
        let _ = writeln!(s, "  .base:       0000000000000000");
        let _ = writeln!(s, "  .index:      0");
        let _ = writeln!(s, "  .resolution: 1 nsecs");
        let _ = writeln!(s, "  .offset:     0 nsecs");
        let _ = writeln!(s, "active timers:");
        let mut idx = 0usize;
        if c == 0 {
            for &(dl, seq) in &keys {
                let rel = dl.saturating_sub(now_ns);
                let _ = writeln!(s, " #{}: <{:016x}>, ferrite_timer, S:01", idx, seq);
                let _ = writeln!(s, " # expires at {}-{} nsecs [in {} to {} nsecs]", dl, dl, rel, rel);
                idx += 1;
            }
            if net_dl != u64::MAX {
                let rel = net_dl.saturating_sub(now_ns);
                let _ = writeln!(s, " #{}: <0000000000000000>, inet_timer, S:01", idx);
                let _ = writeln!(s, " # expires at {}-{} nsecs [in {} to {} nsecs]", net_dl, net_dl, rel, rel);
                idx += 1;
            }
        }
        if slice_end != u64::MAX {
            let rel = slice_end.saturating_sub(now_ns);
            let _ = writeln!(s, " #{}: <{:016x}>, sched_slice, S:01", idx, c);
            let _ = writeln!(s, " # expires at {}-{} nsecs [in {} to {} nsecs]", slice_end, slice_end, rel, rel);
        }
        let exp = if armed == u64::MAX { i64::MAX as u64 } else { armed };
        let _ = writeln!(s, "  .expires_next   : {} nsecs", exp);
        let _ = writeln!(s, "  .hres_active    : 1");
    }
    s.into_bytes()
}
