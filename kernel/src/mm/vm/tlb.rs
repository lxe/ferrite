//! Lock-free per-CPU SMP TLB shootdown, PCID generation tracking, CR3 switching,
//! and `membarrier` IPIs.
//!
//! Architecture (no global `SHOOTDOWN_LOCK`):
//! - Each logical CPU `i` owns an isolated cache-line-padded `ShootdownSlot`
//!   (`SD_SLOTS[i]`) and an incoming work bitmask (`CPU_SD_WORK[i]`).
//! - Initiator CPU `me` writes its shootdown descriptor into `SD_SLOTS[me]`,
//!   sets bit `me` in `CPU_SD_WORK[target]` for each target CPU, sends
//!   `TLB_SHOOTDOWN_VEC`, and waits for `SD_SLOTS[me].ack_mask == 0` with IRQs
//!   enabled so incoming shootdowns from other CPUs execute concurrently.
//! - Target CPU `t`'s `tlb_shootdown_ipi()` drains `CPU_SD_WORK[t]` lock-free
//!   and clears bit `t` in each initiator's `ack_mask`.
//! - Exhaustively model-checked in Loom (`tools/ferrite-model`:
//!   `per_cpu_lockfree_tlb_shootdown_mutual_initiators`).

use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use crate::arch::{cpu, gdt, smp};
use crate::sync::{CachePadded, RawSpinLock};
use crate::mm::paging::{self, ADDR_MASK};
use super::{Mm, TLB_SINGLE_PAGE_CEILING};

struct ShootdownSlot {
    /// Per-initiator slot guard (keeps IRQs enabled; zero cross-CPU contention).
    lock: RawSpinLock<()>,
    pml4: AtomicU64,
    pcid: AtomicU16,
    start: AtomicU64,
    end: AtomicU64,
    tgen: AtomicU64,
    /// Per-target idempotent ACK bitmask (`1 << target_cpu`).
    ack_mask: AtomicU64,
}

impl ShootdownSlot {
    const fn new() -> Self {
        Self {
            lock: RawSpinLock::new(()),
            pml4: AtomicU64::new(0),
            pcid: AtomicU16::new(0),
            start: AtomicU64::new(0),
            end: AtomicU64::new(0),
            tgen: AtomicU64::new(0),
            ack_mask: AtomicU64::new(0),
        }
    }
}

static SD_SLOTS: [CachePadded<ShootdownSlot>; smp::MAX_CPUS] =
    [const { CachePadded::new(ShootdownSlot::new()) }; smp::MAX_CPUS];

/// Per-target bitmask of initiator CPUs with pending shootdown descriptors in `SD_SLOTS`.
static CPU_SD_WORK: [CachePadded<AtomicU64>; smp::MAX_CPUS] =
    [const { CachePadded::new(AtomicU64::new(0)) }; smp::MAX_CPUS];

#[inline]
pub fn flush_all() {
    unsafe { cpu::write_cr3(cpu::read_cr3()) }
}

/// Handle `TLB_SHOOTDOWN_VEC` IPI (runs in IRQ context with IRQs disabled).
pub fn tlb_shootdown_ipi() {
    let my_cpu = gdt::cpu_id() as usize;
    let my_bit = 1u64 << my_cpu;
    let pc = gdt::percpu();
    loop {
        let mut work = CPU_SD_WORK[my_cpu].0.swap(0, Ordering::AcqRel);
        if work == 0 {
            break;
        }
        while work != 0 {
            let src = work.trailing_zeros() as usize;
            work &= work - 1;
            let slot = &SD_SLOTS[src].0;
            // Skip if already acknowledged on an earlier coalesced/retry IPI.
            if (slot.ack_mask.load(Ordering::Acquire) & my_bit) == 0 {
                continue;
            }
            let pml4 = slot.pml4.load(Ordering::Acquire);
            if pml4 != 0 && pc.active_mm != 0 {
                let cur_mm = unsafe { &*(pc.active_mm as *const Mm) };
                if cur_mm.pml4 == pml4 {
                    let start = slot.start.load(Ordering::Relaxed);
                    let end = slot.end.load(Ordering::Relaxed);
                    if end > start && (end - start) <= (TLB_SINGLE_PAGE_CEILING as u64) * 4096 {
                        let mut a = start;
                        while a < end {
                            unsafe { cpu::invlpg(a) };
                            a += 4096;
                        }
                    } else {
                        flush_all();
                    }
                    let pcid = slot.pcid.load(Ordering::Relaxed);
                    if pcid != 0 {
                        let tgen = slot.tgen.load(Ordering::Relaxed);
                        pc.pcid_gen[(pcid as usize) & 63] =
                            ((pcid as u64) << 48) | (tgen & 0x0000_ffff_ffff_ffff);
                    }
                }
            }
            slot.ack_mask.fetch_and(!my_bit, Ordering::AcqRel);
        }
    }
}

#[inline]
fn publish_work_mask(src_bit: u64, mut targets: u64) {
    while targets != 0 {
        let t = targets.trailing_zeros() as usize;
        targets &= targets - 1;
        CPU_SD_WORK[t].0.fetch_or(src_bit, Ordering::SeqCst);
    }
}

#[inline]
fn wait_slot_pending(kind: &'static str, me: usize, targets: u64) {
    let slot = &SD_SLOTS[me].0;
    let me_bit = 1u64 << me;
    let mut spins = 0u32;
    let mut start_tsc = 0u64;
    let mut retried = false;
    loop {
        let rem = slot.ack_mask.load(Ordering::Acquire);
        if rem == 0 { return }
        cpu::pause();
        spins = spins.wrapping_add(1);
        if (spins & 0x3ff) == 0 && !smp::is_panicking() {
            let khz = crate::time::tsc_khz();
            if khz > 0 {
                let now = cpu::rdtsc();
                if start_tsc == 0 {
                    start_tsc = now;
                } else {
                    let elapsed = now.saturating_sub(start_tsc);
                    if !retried && elapsed > khz.saturating_mul(500) {
                        retried = true;
                        // Idempotent re-kick for any target CPU that missed/coalesced the IPI.
                        publish_work_mask(me_bit, rem);
                        crate::irq::send_ipi_mask(rem, crate::irq::TLB_SHOOTDOWN_VEC);
                    } else if elapsed > khz.saturating_mul(3_000) {
                        let stuck_cpu = rem.trailing_zeros() as usize;
                        crate::time::capture_cpu_nmi(stuck_cpu);
                        panic!(
                            "TLB shootdown ({}) timeout on CPU {}: targets={:#x} unacked={:#x} (first stuck CPU {})",
                            kind, me, targets, rem, stuck_cpu
                        );
                    }
                }
            }
        }
    }
}

/// Synchronize all target CPUs via serializing IPI (for `sys_membarrier`).
pub fn membarrier_sync(private_only: bool) {
    if smp::online_cpus() <= 1 { return }
    let me = gdt::cpu_id() as usize;
    let me_bit = 1u64 << me;
    let targets = if private_only {
        crate::task::current().mm_ref().active_cpus.load(Ordering::SeqCst) & !me_bit
    } else {
        smp::online_mask() & !me_bit
    };
    if targets == 0 { return }
    let slot = &SD_SLOTS[me].0;
    let _g = slot.lock.lock();
    let targets = if private_only {
        crate::task::current().mm_ref().active_cpus.load(Ordering::SeqCst) & !me_bit
    } else {
        smp::online_mask() & !me_bit
    };
    if targets == 0 { return }
    slot.pml4.store(0, Ordering::Release);
    slot.ack_mask.store(targets, Ordering::Release);
    publish_work_mask(me_bit, targets);
    crate::irq::send_ipi_mask(targets, crate::irq::TLB_SHOOTDOWN_VEC);
    wait_slot_pending("membarrier", me, targets);
}

/// Switch this CPU's CR3 and `active_cpus` bitmask to `next` (IRQs must be disabled).
#[inline]
pub fn switch_mm_noirq(next: &Mm) {
    let pc = gdt::percpu();
    let next_ptr = next as *const Mm as u64;
    if pc.active_mm == next_ptr { return }
    let is_smp = smp::online_cpus() > 1;
    if is_smp {
        let my_bit = 1u64 << pc.cpu_id;
        if pc.active_mm != 0 {
            unsafe { (&*(pc.active_mm as *const Mm)).active_cpus.fetch_and(!my_bit, Ordering::SeqCst); }
        }
        next.active_cpus.fetch_or(my_bit, Ordering::SeqCst);
    }
    pc.active_mm = next_ptr;
    let pcid = next.pcid;
    let tgen = next.tlb_gen.load(if is_smp { Ordering::SeqCst } else { Ordering::Relaxed });
    let want = ((pcid as u64) << 48) | (tgen & 0x0000_ffff_ffff_ffff);
    let slot = &mut pc.pcid_gen[(pcid as usize) & 63];
    if pcid != 0 && *slot == want {
        unsafe { cpu::write_cr3(next.cr3() | paging::CR3_NOFLUSH) };
    } else {
        unsafe { cpu::write_cr3(next.cr3()) };
        if pcid != 0 { *slot = want; }
    }
}

/// Detach this CPU from any user `Mm` and switch CR3 to `kernel_pml4`.
#[inline]
pub fn switch_to_kernel_mm() {
    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    if pc.active_mm != 0 {
        if smp::online_cpus() > 1 {
            let my_bit = 1u64 << pc.cpu_id;
            unsafe { (&*(pc.active_mm as *const Mm)).active_cpus.fetch_and(!my_bit, Ordering::SeqCst); }
        }
        pc.active_mm = 0;
    }
    let kcr3 = paging::kernel_pml4();
    if (cpu::read_cr3() & ADDR_MASK) != kcr3 {
        unsafe { cpu::write_cr3(kcr3 | paging::CR3_NOFLUSH) };
    }
    cpu::irq_restore(irq);
}

impl Mm {
    /// Bump `tlb_gen`, update local CPU's cached PCID gen, and shoot down remote
    /// CPUs currently running this `Mm`. Caller must have IRQs enabled (never hold
    /// an IRQ-disabling `SpinLock`).
    #[inline]
    pub(super) fn shootdown_others(&self, start: u64, end: u64) {
        if smp::online_cpus() <= 1 { return }
        let new_gen = self.tlb_gen.fetch_add(1, Ordering::SeqCst) + 1;
        // Update this CPU's PCID gen cache so switching back won't spuriously flush.
        if self.pcid != 0 {
            let irq = cpu::irq_save();
            let pc = gdt::percpu();
            if pc.active_mm == self as *const Mm as u64 {
                pc.pcid_gen[(self.pcid as usize) & 63] =
                    ((self.pcid as u64) << 48) | (new_gen & 0x0000_ffff_ffff_ffff);
            }
            cpu::irq_restore(irq);
        }
        let my_bit = 1u64 << gdt::cpu_id();
        if (self.active_cpus.load(Ordering::SeqCst) & !my_bit) == 0 { return }
        self.shootdown_others_slow(start, end, new_gen);
    }

    #[cold]
    #[inline(never)]
    fn shootdown_others_slow(&self, start: u64, end: u64, new_gen: u64) {
        let _ps = crate::prof::span(crate::prof::P::TlbShootdown);
        let me = gdt::cpu_id() as usize;
        let me_bit = 1u64 << me;
        let slot = &SD_SLOTS[me].0;
        let _g = slot.lock.lock();
        let targets = self.active_cpus.load(Ordering::SeqCst) & !me_bit;
        if targets == 0 { return }
        slot.pml4.store(self.pml4, Ordering::Relaxed);
        slot.pcid.store(self.pcid, Ordering::Relaxed);
        slot.start.store(start, Ordering::Relaxed);
        slot.end.store(end, Ordering::Relaxed);
        slot.tgen.store(new_gen, Ordering::Relaxed);
        slot.ack_mask.store(targets, Ordering::Release);
        publish_work_mask(me_bit, targets);
        crate::irq::send_ipi_mask(targets, crate::irq::TLB_SHOOTDOWN_VEC);
        wait_slot_pending("shootdown", me, targets);
    }
}
