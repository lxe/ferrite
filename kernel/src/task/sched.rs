//! SMP scheduler with per-CPU run queues, work-stealing, hybrid P/E-core ITMT
//! placement, `TIF_POLLING_NRFLAG` / `MWAIT` IPI-less idle wakeups, zero-atomic
//! UP fast path, EEVDF `RUN_TO_PARITY`, and tickless per-CPU preemption slices.
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::arch::{cpu, gdt, smp};
use crate::sync::{CachePadded, SpinLock};
use super::{State, Task, ON_CPU_OFF, ON_CPU_ON, ON_CPU_WAKE_PENDING};

pub const SLICE_NS: u64 = 4_000_000;
/// Linux CFS-style wakeup preemption granularity: avoid bouncing a streaming
/// sender off the CPU on every single write; ping-pong workloads still switch
/// immediately when the waker blocks.
pub const WAKEUP_GRAN_NS: u64 = 1_000_000;
/// Minimum runtime after a task is picked before wakeup preemption fires
/// (Linux EEVDF `RUN_TO_PARITY`); ping-pong wakers still switch immediately on block.
pub const MIN_RUN_NS: u64 = 750_000;
/// Adaptive guest `cpuidle-haltpoll` parameters (Linux `haltpoll` governor):
/// grow up to 200 us on UP (50 us on SMP) during rapid IRQ/RX/futex wakeups
/// to avoid KVM `HLT` + APIC ICR VM-exits, and decay to 0 when genuinely idle.
const HALT_POLL_START_UP_NS: u64 = 10_000;
const HALT_POLL_MAX_UP_NS: u64 = 200_000;
const HALT_POLL_START_SMP_NS: u64 = 4_000;
const HALT_POLL_MAX_SMP_NS: u64 = 50_000;

struct RunQueue { q: VecDeque<Arc<Task>> }
static RQS: [CachePadded<SpinLock<RunQueue>>; smp::MAX_CPUS] =
    [const { CachePadded::new(SpinLock::new(RunQueue { q: VecDeque::new() })) }; smp::MAX_CPUS];
/// Bitmask of CPUs whose local run queue currently has >= 1 runnable task.
static RQ_NONEMPTY: AtomicU64 = AtomicU64::new(0);
static MIN_VRUNTIME: AtomicU64 = AtomicU64::new(0);
/// Bitmask of CPUs currently idle (polling or halted) in `idle_loop()`.
static IDLE_CPUS: AtomicU64 = AtomicU64::new(0);
/// Bitmask of idle CPUs actively polling `PerCpu::need_resched` (or in `MWAIT`):
/// wakers write `need_resched = true` and skip the expensive APIC ICR IPI!
static POLLING_CPUS: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
pub fn is_fpu_owner(t: &Task) -> bool {
    core::ptr::eq(gdt::percpu().fpu_owner as *const Task, t as *const Task)
}
#[inline(always)]
pub fn is_base_owner(t: &Task) -> bool {
    core::ptr::eq(gdt::percpu().base_owner as *const Task, t as *const Task)
}
#[inline(always)]
pub fn set_base_owner_noirq(t: &Task) {
    gdt::percpu().base_owner = t as *const Task as u64;
}

/// Disassociate a dying task from live CPU FPU/FS/GS ownership before drop.
pub fn release_cpu_state(t: &Task) {
    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    let p = t as *const Task as u64;
    if pc.fpu_owner == p { pc.fpu_owner = 0; }
    if pc.base_owner == p { pc.base_owner = 0; }
    cpu::irq_restore(irq);
}

/// Deferred FPU restore on return to user mode (IRQs must be disabled).
pub fn load_fpu_noirq(t: &Task) {
    let pc = gdt::percpu();
    let tp = t as *const Task;
    unsafe {
        let owner = pc.fpu_owner as *const Task;
        if !core::ptr::eq(owner, tp) {
            if !owner.is_null() {
                core::arch::asm!("xsaveopt64 [{}]", in(reg) (*owner).fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
            }
            core::arch::asm!("xrstor64 [{}]", in(reg) t.fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
            pc.fpu_owner = tp as u64;
        }
    }
    t.clear_need_fpu();
}

#[cold]
#[inline(never)]
unsafe fn evict_and_claim_fpu(t: &Task, src: *const super::FpuArea) {
    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    let tp = t as *const Task;
    unsafe {
        let owner = pc.fpu_owner as *const Task;
        if !core::ptr::eq(owner, tp) && !owner.is_null() {
            core::arch::asm!("xsaveopt64 [{}]", in(reg) (*owner).fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
        }
        core::arch::asm!("xrstor64 [{}]", in(reg) src, in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
        pc.fpu_owner = tp as u64;
    }
    if t.need_fpu_load() { t.clear_need_fpu(); }
    cpu::irq_restore(irq);
}

/// Load `src` into live FPU registers and make `t` the FPU owner (saving the
/// previous owner first if another task owned the FPU).
#[inline(always)]
pub fn claim_fpu_from(t: &Task, src: *const super::FpuArea) {
    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    let tp = t as *const Task;
    unsafe {
        let owner = pc.fpu_owner as *const Task;
        if !core::ptr::eq(owner, tp) && !owner.is_null() {
            cpu::irq_restore(irq);
            evict_and_claim_fpu(t, src);
            return;
        }
        core::arch::asm!("xrstor64 [{}]", in(reg) src, in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
        pc.fpu_owner = tp as u64;
        if t.need_fpu_load() { t.clear_need_fpu(); }
    }
    cpu::irq_restore(irq);
}

/// Switch user FS_BASE/GS_BASE to `next` (IRQs disabled, `next != idle`).
/// Skips all work on `A -> IDLE -> A` (UP), and skips `swapgs; wrgsbase; swapgs`
/// whenever `next.gs_base == live_gs` (true for ~99.99% of Linux tasks).
#[inline]
fn switch_bases_noirq(next: &Task) {
    let pc = gdt::percpu();
    let np = next as *const Task;
    unsafe {
        let owner = pc.base_owner as *const Task;
        if core::ptr::eq(owner, np) { return }
        let (next_fs, next_gs) = (next.fs_base.load(Ordering::Relaxed), next.gs_base.load(Ordering::Relaxed));
        if !owner.is_null() {
            let (live_fs, live_gs): (u64, u64);
            core::arch::asm!("rdfsbase {f}", "swapgs", "rdgsbase {g}", "swapgs", f = out(reg) live_fs, g = out(reg) live_gs, options(nostack, nomem));
            (*owner).fs_base.store(live_fs, Ordering::Relaxed);
            (*owner).gs_base.store(live_gs, Ordering::Relaxed);
            if next_fs != live_fs {
                core::arch::asm!("wrfsbase {f}", f = in(reg) next_fs, options(nostack, nomem));
            }
            if next_gs != live_gs {
                core::arch::asm!("swapgs", "wrgsbase {g}", "swapgs", g = in(reg) next_gs, options(nostack, nomem));
            }
        } else {
            core::arch::asm!("wrfsbase {f}", "swapgs", "wrgsbase {g}", "swapgs", f = in(reg) next_fs, g = in(reg) next_gs, options(nostack, nomem));
        }
        pc.base_owner = np as u64;
    }
}

#[inline(always)] pub fn set_need_resched() { gdt::percpu().need_resched.store(true, Ordering::Relaxed); }
#[inline(always)] pub fn need_resched() -> bool { gdt::need_resched() }
#[inline(always)] pub fn min_vruntime() -> u64 { MIN_VRUNTIME.load(Ordering::Relaxed) }

/// Wake remote CPU `target`: sets `target`'s `PerCpu::need_resched` first (wakes
/// `POLLING_CPUS` / `MWAIT` CPUs in ~20 ns with ZERO IPI), falling back to an
/// x2APIC `RESCHED_VEC` IPI only if `target` is not actively polling (Dekker).
#[inline]
fn kick_cpu(target: usize) {
    let tbit = 1u64 << target;
    unsafe { (*smp::percpu_of(target)).need_resched.store(true, Ordering::SeqCst); }
    if (POLLING_CPUS.load(Ordering::SeqCst) & tbit) == 0 {
        crate::irq::send_ipi(smp::apic_id_of(target), crate::irq::RESCHED_VEC);
    }
}

/// Choose target CPU for a waking or migrated task in Intel ITMT order:
/// 1) cache-warm `last_cpu` if idle and P-core (or uniform);
/// 2) any idle P-core (on hybrid P/E CPUs);
/// 3) any idle allowed CPU (E-core or uniform);
/// 4) `my_cpu` if allowed (zero remote RQ lock bounce), else `last_cpu` / first allowed.
#[inline]
fn pick_target_cpu(t: &Task, my_cpu: usize) -> (usize, bool) {
    let online = smp::online_mask();
    let aff = t.cpu_affinity.load(Ordering::Relaxed) & online;
    let aff = if aff == 0 { online } else { aff };
    let last = t.last_cpu.load(Ordering::Relaxed) as usize;
    let idle = IDLE_CPUS.load(Ordering::Acquire) & aff;
    if idle != 0 {
        let p_mask = smp::p_core_mask();
        let idle_p = idle & p_mask;
        let pool = if idle_p != 0 { idle_p } else { idle };
        let target = if last < smp::MAX_CPUS && (pool & (1u64 << last)) != 0 {
            last
        } else if (pool & (1u64 << my_cpu)) != 0 {
            my_cpu
        } else {
            pool.trailing_zeros() as usize
        };
        IDLE_CPUS.fetch_and(!(1u64 << target), Ordering::AcqRel);
        return (target, true);
    }
    if (aff & (1u64 << my_cpu)) != 0 {
        (my_cpu, false)
    } else if last < smp::MAX_CPUS && (aff & (1u64 << last)) != 0 {
        (last, false)
    } else {
        (aff.trailing_zeros() as usize, false)
    }
}

/// Push `t` onto `RQS[target]` and update `RQ_NONEMPTY`. Returns new queue length.
#[inline]
fn rq_push(target: usize, t: Arc<Task>) -> usize {
    let mut rq = RQS[target].0.lock();
    rq.q.push_back(t);
    let len = rq.q.len();
    if len == 1 {
        RQ_NONEMPTY.fetch_or(1u64 << target, Ordering::Release);
    }
    len
}

/// Pop best vruntime task allowed on `my_bit` from `rq`.
#[inline]
fn rq_pop_best(rq: &mut RunQueue, my_bit: u64) -> Option<Arc<Task>> {
    if rq.q.is_empty() { return None }
    if rq.q.len() == 1 {
        return if (rq.q[0].cpu_affinity.load(Ordering::Relaxed) & my_bit) != 0 {
            rq.q.pop_front()
        } else {
            None
        };
    }
    let mut best_idx: Option<usize> = None;
    let mut best_vr = u64::MAX;
    for (i, t) in rq.q.iter().enumerate() {
        if (t.cpu_affinity.load(Ordering::Relaxed) & my_bit) == 0 { continue }
        let vr = t.vruntime.load(Ordering::Relaxed);
        if best_idx.is_none() || vr < best_vr {
            best_vr = vr;
            best_idx = Some(i);
        }
    }
    best_idx.and_then(|i| rq.q.remove(i))
}

/// Non-blocking work-stealing from busy peer CPUs (uses `try_lock`, zero deadlock).
#[inline]
fn try_steal(my_cpu: usize) -> Option<Arc<Task>> {
    let ncpus = smp::online_cpus() as usize;
    if ncpus <= 1 { return None }
    let my_bit = 1u64 << my_cpu;
    let mask = RQ_NONEMPTY.load(Ordering::Acquire) & !my_bit;
    if mask == 0 { return None }
    for step in 1..ncpus {
        let v = (my_cpu + step) % ncpus;
        if (mask & (1u64 << v)) == 0 { continue }
        if let Some(mut vrq) = RQS[v].0.try_lock() {
            if let Some(t) = rq_pop_best(&mut vrq, my_bit) {
                if vrq.q.is_empty() {
                    RQ_NONEMPTY.fetch_and(!(1u64 << v), Ordering::Release);
                }
                return Some(t);
            }
        }
    }
    None
}

/// If `t` is currently running on another CPU, interrupt it with `KICK_VEC` so
/// it notices pending signals immediately instead of spinning until its slice ends.
#[inline]
pub fn kick_task_signal(t: &Task) {
    if smp::online_cpus() <= 1 { return }
    let cpu = t.running_cpu.load(Ordering::Acquire);
    if cpu >= 0 && cpu as u32 != gdt::cpu_id() {
        crate::irq::send_ipi(smp::apic_id_of(cpu as usize), crate::irq::KICK_VEC);
    }
}

global_asm!(r#"
.text
.global switch_stack
switch_stack:
    push %rbp
    push %rbx
    push %r12
    push %r13
    push %r14
    push %r15
    mov %rsp, (%rdi)
    mov %rsi, %rsp
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %rbx
    pop %rbp
    ret
.global task_entry
task_entry:
    mov %rsp, %rdi
    call finish_task_entry
    cli
    jmp trap_return
.global kthread_trampoline
kthread_trampoline:
    call finish_kthread_entry
    mov %rbx, %rdi
    jmp *%r12
"#, options(att_syntax));
unsafe extern "C" { fn switch_stack(save: *mut u64, next: u64); pub fn task_entry(); pub fn kthread_trampoline(); }

pub fn init_idle(idle: Arc<Task>) {
    unsafe {
        let pc = gdt::percpu();
        let p = Arc::into_raw(idle);
        pc.idle = p as u64;
        Arc::increment_strong_count(p);
        pc.current = p as u64;
    }
}

/// Create per-CPU idle tasks for all APs and release them into `idle_loop()`.
pub fn start_aps(
    idle_proc: Arc<super::process::Process>,
    idle_fs: Arc<SpinLock<super::FsCtx>>,
    kmm: Arc<crate::mm::vm::Mm>,
) {
    let n = smp::online_cpus() as usize;
    if n <= 1 { return }
    let empty_fdt = Arc::new(crate::sync::LazyBrRwLock::new(crate::fs::FdTable::new()));
    for cpu_id in 1..n {
        let ap_idle = Task::new(0, idle_proc.clone(), kmm.clone(), empty_fdt.clone(), idle_fs.clone());
        ap_idle.set_state(State::Running);
        let p = Arc::into_raw(ap_idle);
        unsafe {
            Arc::increment_strong_count(p);
            let pc = &mut *smp::percpu_of(cpu_id);
            pc.idle = p as u64;
            pc.current = p as u64;
        }
    }
    smp::release_aps();
}

/// Make a sleeping or new task runnable. Uses a zero-extra-atomic UP fast path
/// when `online_cpus() == 1`, and lock-free `cas_state` + `on_cpu` + per-CPU RQ
/// placement on SMP.
pub fn wake(t: &Arc<Task>) {
    let _s = crate::prof::span(crate::prof::P::Wake);
    if smp::online_cpus() <= 1 {
        let mut rq = RQS[0].0.lock();
        let s = t.state();
        if s != State::Sleeping && s != State::New { return }
        let cur = super::current();
        if core::ptr::eq(&**t, cur) {
            t.set_state(State::Running);
            return;
        }
        let pc = gdt::percpu();
        let cur_is_idle = core::ptr::eq(cur, pc.idle as *const Task);
        let now = crate::time::now();
        let cur_vr = if cur_is_idle {
            MIN_VRUNTIME.load(Ordering::Relaxed)
        } else {
            cur.vruntime.load(Ordering::Relaxed)
                .saturating_add(now.saturating_sub(cur.last_sched_in.load(Ordering::Relaxed)))
        };
        let vr = if s == State::New {
            cur_vr
        } else {
            let floor = MIN_VRUNTIME.load(Ordering::Relaxed).saturating_sub(SLICE_NS);
            t.vruntime.load(Ordering::Relaxed).max(floor)
        };
        t.vruntime.store(vr, Ordering::Relaxed);
        t.set_state(State::Runnable);
        rq.q.push_back(t.clone());
        let qlen = rq.q.len();
        let ran = now.saturating_sub(cur.last_sched_in.load(Ordering::Relaxed));
        let wants = s == State::Sleeping && vr.saturating_add(WAKEUP_GRAN_NS) < cur_vr;
        if cur_is_idle || (wants && ran >= MIN_RUN_NS) {
            set_need_resched();
        } else if wants {
            crate::time::set_slice_end(now + (MIN_RUN_NS - ran));
        } else if qlen == 1 {
            crate::time::set_slice_end(now + SLICE_NS);
        }
        return;
    }

    // SMP path: atomically verify BOTH `state` and `on_cpu` in a single CAS on
    // `sched_state` so we can NEVER enqueue a task whose `on_cpu != ON_CPU_OFF`.
    let s = loop {
        let raw = t.sched_state.load(Ordering::Acquire);
        let (st, oc) = super::unpack_sched(raw);
        if st != State::Sleeping && st != State::New { return }
        if oc == ON_CPU_WAKE_PENDING { return }
        if oc == ON_CPU_ON {
            if t.sched_state.compare_exchange(
                raw,
                super::pack_sched(st, ON_CPU_WAKE_PENDING),
                Ordering::AcqRel,
                Ordering::Acquire,
            ).is_ok() {
                return;
            }
            continue;
        }
        if t.sched_state.compare_exchange(
            raw,
            super::pack_sched(State::Runnable, ON_CPU_OFF),
            Ordering::AcqRel,
            Ordering::Acquire,
        ).is_ok() {
            break st;
        }
    };

    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    let my_cpu = pc.cpu_id as usize;
    let cur = super::current();
    let cur_is_idle = core::ptr::eq(cur, pc.idle as *const Task);
    let now = crate::time::now();
    let cur_vr = if cur_is_idle {
        MIN_VRUNTIME.load(Ordering::Relaxed)
    } else {
        cur.vruntime.load(Ordering::Relaxed)
            .saturating_add(now.saturating_sub(cur.last_sched_in.load(Ordering::Relaxed)))
    };
    let vr = if s == State::New {
        cur_vr
    } else {
        let floor = MIN_VRUNTIME.load(Ordering::Relaxed).saturating_sub(SLICE_NS);
        t.vruntime.load(Ordering::Relaxed).max(floor)
    };
    t.vruntime.store(vr, Ordering::Relaxed);

    let (target, was_idle) = pick_target_cpu(t, my_cpu);
    let qlen = rq_push(target, t.clone());
    if target != my_cpu {
        if was_idle || qlen == 1 {
            kick_cpu(target);
        }
    } else {
        let ran = now.saturating_sub(cur.last_sched_in.load(Ordering::Relaxed));
        let wants = s == State::Sleeping && vr.saturating_add(WAKEUP_GRAN_NS) < cur_vr;
        if cur_is_idle || (wants && ran >= MIN_RUN_NS) {
            set_need_resched();
        } else if wants {
            crate::time::set_slice_end(now + (MIN_RUN_NS - ran));
        } else if qlen == 1 {
            crate::time::set_slice_end(now + SLICE_NS);
        }
    }
    cpu::irq_restore(irq);
}

#[unsafe(no_mangle)]
extern "C" fn finish_switch() {
    let pc = gdt::percpu();
    let p = pc.prev_drop as *const Task;
    pc.prev_drop = 0;
    if p.is_null() { return }
    let prev = unsafe { Arc::from_raw(p) };
    if core::ptr::eq(p, pc.idle as *const Task) {
        drop(prev);
        return;
    }
    if smp::online_cpus() <= 1 {
        if prev.state() == State::Runnable {
            let mut rq = RQS[0].0.lock();
            rq.q.push_back(prev);
            drop(rq);
            if core::ptr::eq(pc.current as *const Task, pc.idle as *const Task) {
                set_need_resched();
            } else {
                crate::time::set_slice_end(crate::time::now() + SLICE_NS);
            }
        }
        return;
    }
    // SMP: `prev` is NEVER enqueued onto any RQ until we are off `prev`'s stack
    // and `prev.on_cpu` has transitioned to `ON_CPU_OFF`. This prevents ABBA
    // deadlocks where two CPUs each hold `prev.on_cpu == ON_CPU_ON` while
    // spinning for the other's `on_cpu == ON_CPU_OFF`.
    prev.running_cpu.store(-1, Ordering::Relaxed);
    let (requeue, from_wake) = loop {
        let raw = prev.sched_state.load(Ordering::Acquire);
        let (st, oc) = super::unpack_sched(raw);
        if st == State::Runnable {
            if prev.sched_state.compare_exchange_weak(
                raw,
                super::pack_sched(State::Runnable, ON_CPU_OFF),
                Ordering::AcqRel,
                Ordering::Acquire,
            ).is_ok() {
                break (true, false);
            }
        } else if st == State::Dead {
            if prev.sched_state.compare_exchange_weak(
                raw,
                super::pack_sched(State::Dead, ON_CPU_OFF),
                Ordering::AcqRel,
                Ordering::Acquire,
            ).is_ok() {
                break (false, false);
            }
        } else if oc == ON_CPU_WAKE_PENDING {
            // ON_CPU_WAKE_PENDING raced after schedule() checked sched_state.
            // Atomically promote (Sleeping, WAKE_PENDING) -> (Runnable, ON_CPU_OFF)
            // so no concurrent wake() can observe (Sleeping, ON_CPU_OFF) and double-enqueue.
            if prev.sched_state.compare_exchange_weak(
                raw,
                super::pack_sched(State::Runnable, ON_CPU_OFF),
                Ordering::AcqRel,
                Ordering::Acquire,
            ).is_ok() {
                break (true, true);
            }
        } else {
            if prev.sched_state.compare_exchange_weak(
                raw,
                super::pack_sched(st, ON_CPU_OFF),
                Ordering::AcqRel,
                Ordering::Acquire,
            ).is_ok() {
                break (false, false);
            }
        }
    };
    if requeue {
        if from_wake {
            let floor = MIN_VRUNTIME.load(Ordering::Relaxed).saturating_sub(SLICE_NS);
            let vr = prev.vruntime.load(Ordering::Relaxed).max(floor);
            prev.vruntime.store(vr, Ordering::Relaxed);
        }
        let my_cpu = pc.cpu_id as usize;
        let (target, _) = pick_target_cpu(&prev, my_cpu);
        rq_push(target, prev);
        if target != my_cpu {
            kick_cpu(target);
        } else if core::ptr::eq(pc.current as *const Task, pc.idle as *const Task) {
            set_need_resched();
        } else {
            crate::time::set_slice_end(crate::time::now() + SLICE_NS);
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn finish_task_entry(f: &mut crate::arch::trap::TrapFrame) {
    finish_switch();
    super::exit_to_user_fast(f, false, false);
}

#[unsafe(no_mangle)]
extern "C" fn finish_kthread_entry() {
    finish_switch();
    cpu::irq_enable();
}

pub fn schedule() {
    let t_in = crate::prof::tsc();
    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    pc.need_resched.store(false, Ordering::Relaxed);
    let now_ns = crate::time::now();
    let is_smp = smp::online_cpus() > 1;
    let my_cpu = pc.cpu_id as usize;
    let my_bit = 1u64 << my_cpu;
    let prev_ptr = pc.current as *const Task;
    let prev = unsafe { &*prev_ptr };
    let idle = pc.idle as *const Task;
    let prev_is_idle = core::ptr::eq(prev_ptr, idle);

    let mut prev_runnable = false;
    let mut prev_allowed = true;
    let mut prev_vr = u64::MAX;
    if !prev_is_idle {
        let last = prev.last_sched_in.load(Ordering::Relaxed);
        let dt = now_ns.saturating_sub(last);
        prev.utime_ns.fetch_add(dt, Ordering::Relaxed);
        prev_vr = prev.vruntime.fetch_add(dt, Ordering::Relaxed).saturating_add(dt);
        prev.last_sched_in.store(now_ns, Ordering::Relaxed);
        let (st, was_woken) = if is_smp {
            let mut raw = prev.sched_state.load(Ordering::Acquire);
            loop {
                let (st, oc) = super::unpack_sched(raw);
                if oc == ON_CPU_WAKE_PENDING {
                    match prev.sched_state.compare_exchange_weak(
                        raw,
                        super::pack_sched(st, ON_CPU_ON),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break (st, true),
                        Err(v) => raw = v,
                    }
                } else {
                    break (st, false);
                }
            }
        } else {
            (prev.state(), false)
        };
        if (was_woken || st == State::Running) && st != State::Dead {
            prev_runnable = true;
            prev_allowed = !is_smp || (prev.cpu_affinity.load(Ordering::Relaxed) & my_bit) != 0;
        }
    }

    let mut rq = RQS[my_cpu].0.lock();
    let picked = if prev_runnable && prev_allowed {
        // Keep `prev` unless an allowed task in our local RQ has vruntime <= prev_vr.
        let mut best_idx: Option<usize> = None;
        let mut best_vr = prev_vr;
        for (i, t) in rq.q.iter().enumerate() {
            if is_smp && (t.cpu_affinity.load(Ordering::Relaxed) & my_bit) == 0 { continue }
            let vr = t.vruntime.load(Ordering::Relaxed);
            if best_idx.is_none() {
                if vr <= best_vr { best_vr = vr; best_idx = Some(i); }
            } else if vr < best_vr {
                best_vr = vr; best_idx = Some(i);
            }
        }
        best_idx.and_then(|i| rq.q.remove(i))
    } else if !is_smp {
        if rq.q.len() <= 1 {
            rq.q.pop_front()
        } else {
            let mut best_idx = 0;
            let mut best_vr = rq.q[0].vruntime.load(Ordering::Relaxed);
            for i in 1..rq.q.len() {
                let vr = rq.q[i].vruntime.load(Ordering::Relaxed);
                if vr < best_vr { best_vr = vr; best_idx = i; }
            }
            rq.q.remove(best_idx)
        }
    } else {
        rq_pop_best(&mut rq, my_bit)
    };
    let more = !rq.q.is_empty();
    if is_smp && !more {
        RQ_NONEMPTY.fetch_and(!my_bit, Ordering::Release);
    }
    if let Some(ref n) = picked {
        let mut mv = n.vruntime.load(Ordering::Relaxed);
        if prev_runnable { mv = mv.min(prev_vr); }
        for t in rq.q.iter() { mv = mv.min(t.vruntime.load(Ordering::Relaxed)); }
        let old_mv = MIN_VRUNTIME.load(Ordering::Relaxed);
        if mv > old_mv { MIN_VRUNTIME.store(mv, Ordering::Relaxed); }
    } else if prev_runnable && prev_allowed {
        let mut mv = prev_vr;
        for t in rq.q.iter() { mv = mv.min(t.vruntime.load(Ordering::Relaxed)); }
        let old_mv = MIN_VRUNTIME.load(Ordering::Relaxed);
        if mv > old_mv { MIN_VRUNTIME.store(mv, Ordering::Relaxed); }
    }
    drop(rq);

    // Fast path: keep running `prev` without switching stacks or touching RQS.
    if picked.is_none() && prev_runnable && prev_allowed {
        prev.finish_wait();
        crate::time::set_slice_end(if more { now_ns + SLICE_NS } else { u64::MAX });
        if more && is_smp {
            let idle_peers = IDLE_CPUS.load(Ordering::Acquire) & !my_bit;
            if idle_peers != 0 {
                let p_peers = idle_peers & smp::p_core_mask();
                let target = (if p_peers != 0 { p_peers } else { idle_peers }).trailing_zeros() as usize;
                IDLE_CPUS.fetch_and(!(1u64 << target), Ordering::AcqRel);
                kick_cpu(target);
            }
        }
        cpu::irq_restore(irq);
        return;
    }

    let next: Arc<Task> = match picked {
        Some(n) => n,
        None => if is_smp {
            match try_steal(my_cpu) {
                Some(n) => n,
                None => unsafe { Arc::increment_strong_count(idle); Arc::from_raw(idle) },
            }
        } else {
            unsafe { Arc::increment_strong_count(idle); Arc::from_raw(idle) }
        },
    };

    let next_is_idle = core::ptr::eq(Arc::as_ptr(&next), idle);
    crate::time::set_slice_end(if (more || prev_runnable) && !next_is_idle { now_ns + SLICE_NS } else { u64::MAX });

    if core::ptr::eq(Arc::as_ptr(&next), prev_ptr) {
        if !next_is_idle { next.finish_wait(); }
        drop(next);
        cpu::irq_restore(irq);
        return;
    }

    // Mark `prev` Runnable so `finish_switch()` requeues it AFTER we switch
    // off `prev`'s stack and clear `prev.on_cpu`!
    if prev_runnable {
        prev.set_state(State::Runnable);
    }

    // If our local queue still has another runnable task and there is an idle
    // peer CPU, nudge it to steal work immediately.
    if more && is_smp {
        let idle_peers = IDLE_CPUS.load(Ordering::Acquire) & !my_bit;
        if idle_peers != 0 {
            let p_peers = idle_peers & smp::p_core_mask();
            let target = (if p_peers != 0 { p_peers } else { idle_peers }).trailing_zeros() as usize;
            IDLE_CPUS.fetch_and(!(1u64 << target), Ordering::AcqRel);
            kick_cpu(target);
        }
    }

    // On SMP, flush `prev`'s live FPU and FS/GS bases to RAM BEFORE releasing
    // `prev.on_cpu` in `finish_switch`, so another CPU can safely resume `prev`.
    if is_smp && !prev_is_idle && prev.state() != State::Dead {
        unsafe {
            if core::ptr::eq(pc.fpu_owner as *const Task, prev_ptr) {
                core::arch::asm!("xsaveopt64 [{}]", in(reg) prev.fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
                pc.fpu_owner = 0;
            }
            if core::ptr::eq(pc.base_owner as *const Task, prev_ptr) {
                let (live_fs, live_gs): (u64, u64);
                core::arch::asm!("rdfsbase {f}", "swapgs", "rdgsbase {g}", "swapgs", f = out(reg) live_fs, g = out(reg) live_gs, options(nostack, nomem));
                prev.fs_base.store(live_fs, Ordering::Relaxed);
                prev.gs_base.store(live_gs, Ordering::Relaxed);
                pc.base_owner = 0;
            }
        }
    }

    let next_ptr = Arc::into_raw(next);
    let n = unsafe { &*next_ptr };
    if !next_is_idle {
        if is_smp {
            loop {
                let raw = n.sched_state.load(Ordering::Acquire);
                let (_st, oc) = super::unpack_sched(raw);
                if oc == ON_CPU_OFF {
                    if n.sched_state.compare_exchange_weak(
                        raw,
                        super::pack_sched(State::Running, ON_CPU_ON),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ).is_ok() {
                        break;
                    }
                    continue;
                }
                cpu::pause();
            }
            n.running_cpu.store(my_cpu as i32, Ordering::Release);
            n.last_cpu.store(my_cpu as u32, Ordering::Relaxed);
        } else {
            n.set_state(State::Running);
        }
        n.last_sched_in.store(now_ns, Ordering::Relaxed);
        crate::mm::vm::switch_mm_noirq(n.mm_ref());
        switch_bases_noirq(n);
        if !core::ptr::eq(pc.fpu_owner as *const Task, next_ptr) {
            n.set_need_fpu();
        }
    } else if is_smp || prev.state() == State::Dead {
        // On SMP, detach from `prev`'s Mm so idle CPUs skip TLB shootdowns.
        // On UP with a live sleeping `prev`, keep lazy-TLB loaded across idle
        // so `netperf -> idle -> netperf` avoids two serializing CR3 writes!
        crate::mm::vm::switch_to_kernel_mm();
    }

    gdt::set_kernel_stack(n.kstack_top());
    let next_is_idle = core::ptr::eq(next_ptr, pc.idle as *const Task);
    let next_is_user = !next_is_idle && n.proc.pid != 0;
    crate::time::acct_switch(next_is_idle, next_is_user, now_ns);
    pc.current = next_ptr as u64;
    unsafe {
        pc.prev_drop = prev_ptr as u64;
        let t = crate::prof::tsc();
        crate::prof::add(crate::prof::P::SchedPre, t - t_in);
        crate::prof::SWITCH_AT.store(t, Ordering::Relaxed);
        switch_stack(prev.ctx_rsp.get(), *n.ctx_rsp.get());
    }
    finish_switch();
    cpu::irq_restore(irq);
    if crate::prof::ON { crate::prof::add(crate::prof::P::SchedPost, crate::prof::tsc() - crate::prof::SWITCH_AT.load(Ordering::Relaxed)); }
}

/// Adjust per-CPU adaptive `halt_poll_ns` after waking from an actual `hlt`
/// (exact Linux `drivers/cpuidle/governors/haltpoll.c` grow/shrink rule).
#[inline]
fn adjust_halt_poll(poll_ns: u64, total_ns: u64, start_ns: u64, max_ns: u64) -> u64 {
    if total_ns < max_ns {
        if poll_ns < start_ns { start_ns } else { (poll_ns * 2).min(max_ns) }
    } else if poll_ns <= start_ns {
        0
    } else {
        poll_ns / 2
    }
}

/// Idle loop for BSP and every AP.
/// Uses Linux-style adaptive guest `cpuidle-haltpoll` on both UP (up to 200 us)
/// and SMP (up to 50 us + `TIF_POLLING_NRFLAG` / bare-metal `MONITOR`/`MWAIT`),
/// eliminating KVM `HLT` and APIC ICR VM-exits during active network / IPC
/// traffic while decaying cleanly to 0 ns (`sti; hlt`) when quiet.
pub fn idle_loop() -> ! {
    let my_cpu = gdt::cpu_id() as usize;
    let my_bit = 1u64 << my_cpu;
    let mut poll_ns: u64 = if smp::online_cpus() > 1 { HALT_POLL_START_SMP_NS } else { 0 };
    loop {
        if my_cpu == 0 { crate::poll_deferred_init(); }
        if my_cpu == 0 && crate::inet::pending() { cpu::irq_enable(); crate::inet::softirq(); }
        cpu::irq_disable();
        if my_cpu == 0 && crate::inet::pending() { cpu::irq_enable(); continue }
        let pc = gdt::percpu();

        if smp::online_cpus() <= 1 {
            if !RQS[0].0.lock().q.is_empty() {
                crate::time::acct_exit_idle();
                cpu::irq_enable();
                schedule();
                continue;
            }
            let t_start = crate::time::now();
            crate::time::acct_enter_idle();
            if poll_ns > 0 {
                cpu::irq_enable();
                let deadline = t_start.saturating_add(poll_ns);
                let mut woke = false;
                loop {
                    if crate::inet::pending() || pc.need_resched.load(Ordering::Acquire) {
                        woke = true;
                        break;
                    }
                    if crate::time::now() >= deadline { break }
                    cpu::pause();
                }
                if woke {
                    crate::time::acct_exit_idle();
                    if crate::inet::pending() { crate::inet::softirq(); }
                    schedule();
                    continue;
                }
                cpu::irq_disable();
                if crate::inet::pending() {
                    crate::time::acct_exit_idle();
                    cpu::irq_enable();
                    continue;
                }
            }
            if RQS[0].0.lock().q.is_empty() && !pc.need_resched.load(Ordering::Relaxed) {
                unsafe { core::arch::asm!("sti; hlt", options(nomem, nostack)) };
                let total_ns = crate::time::now().saturating_sub(t_start);
                poll_ns = adjust_halt_poll(poll_ns, total_ns, HALT_POLL_START_UP_NS, HALT_POLL_MAX_UP_NS);
            } else {
                crate::time::acct_exit_idle();
                cpu::irq_enable();
                schedule();
            }
            continue;
        }

        if !RQS[my_cpu].0.lock().q.is_empty() {
            crate::time::acct_exit_idle();
            crate::time::watchdog_exit_idle();
            IDLE_CPUS.fetch_and(!my_bit, Ordering::AcqRel);
            cpu::irq_enable();
            schedule();
            continue;
        }
        if let Some(stolen) = try_steal(my_cpu) {
            crate::time::acct_exit_idle();
            crate::time::watchdog_exit_idle();
            IDLE_CPUS.fetch_and(!my_bit, Ordering::AcqRel);
            rq_push(my_cpu, stolen);
            cpu::irq_enable();
            schedule();
            continue;
        }

        let t_start = crate::time::now();
        crate::time::acct_enter_idle();
        crate::time::watchdog_enter_idle();
        IDLE_CPUS.fetch_or(my_bit, Ordering::SeqCst);

        let mut woke = false;
        if smp::has_mwait() {
            POLLING_CPUS.fetch_or(my_bit, Ordering::SeqCst);
            cpu::irq_enable();
            let addr = &pc.need_resched as *const core::sync::atomic::AtomicBool as usize;
            unsafe { core::arch::asm!("monitor", in("rax") addr, in("rcx") 0u64, in("rdx") 0u64, options(nostack)) };
            if !pc.need_resched.load(Ordering::Acquire)
                && (RQ_NONEMPTY.load(Ordering::Acquire) & my_bit) == 0
                && !(my_cpu == 0 && crate::inet::pending())
            {
                unsafe { core::arch::asm!("mwait", in("rax") 0u64, in("rcx") 0u64, options(nostack)) };
            }
            woke = pc.need_resched.load(Ordering::Acquire)
                || (RQ_NONEMPTY.load(Ordering::Acquire) & my_bit) != 0
                || (my_cpu == 0 && crate::inet::pending());
            cpu::irq_disable();
            POLLING_CPUS.fetch_and(!my_bit, Ordering::SeqCst);
        } else if poll_ns > 0 {
            POLLING_CPUS.fetch_or(my_bit, Ordering::SeqCst);
            cpu::irq_enable();
            let deadline = t_start.saturating_add(poll_ns);
            loop {
                if pc.need_resched.load(Ordering::Acquire)
                    || (RQ_NONEMPTY.load(Ordering::Acquire) & my_bit) != 0
                    || (my_cpu == 0 && crate::inet::pending())
                {
                    woke = true;
                    break;
                }
                if crate::time::now() >= deadline { break }
                cpu::pause();
            }
            cpu::irq_disable();
            POLLING_CPUS.fetch_and(!my_bit, Ordering::SeqCst);
        }

        if woke || (my_cpu == 0 && crate::inet::pending()) {
            crate::time::acct_exit_idle();
            crate::time::watchdog_exit_idle();
            IDLE_CPUS.fetch_and(!my_bit, Ordering::AcqRel);
            cpu::irq_enable();
            if my_cpu == 0 && crate::inet::pending() { crate::inet::softirq(); }
            schedule();
            continue;
        }
        // Dekker re-check after clearing POLLING_CPUS before halting.
        let empty = {
            let rq = RQS[my_cpu].0.lock();
            rq.q.is_empty() && !pc.need_resched.load(Ordering::SeqCst)
        };
        if empty {
            unsafe { core::arch::asm!("sti; hlt", options(nomem, nostack)) };
            IDLE_CPUS.fetch_and(!my_bit, Ordering::AcqRel);
            if !smp::has_mwait() {
                let total_ns = crate::time::now().saturating_sub(t_start);
                poll_ns = adjust_halt_poll(poll_ns, total_ns, HALT_POLL_START_SMP_NS, HALT_POLL_MAX_SMP_NS);
            }
        } else {
            crate::time::acct_exit_idle();
            crate::time::watchdog_exit_idle();
            IDLE_CPUS.fetch_and(!my_bit, Ordering::AcqRel);
            cpu::irq_enable();
            schedule();
        }
    }
}

pub fn nr_running() -> usize {
    let n = (smp::online_cpus() as usize).min(smp::MAX_CPUS);
    let mut sum = 0;
    for c in 0..n { sum += RQS[c].0.lock().q.len(); }
    sum
}

/// Number of runnable + currently-executing non-idle tasks (for `/proc/loadavg` and `procs_running`).
pub fn nr_active() -> usize {
    let n = (smp::online_cpus() as usize).min(smp::MAX_CPUS);
    let queued = nr_running();
    let idle_mask = IDLE_CPUS.load(Ordering::Relaxed);
    let busy_cpus = (0..n).filter(|&c| (idle_mask & (1u64 << c)) == 0).count();
    queued + busy_cpus
}
