//! SMP TLB shootdown, PCID generation tracking, CR3 switching, and `membarrier` IPIs.

use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use crate::arch::{cpu, gdt, smp};
use crate::sync::RawSpinLock;
use crate::mm::paging::{self, ADDR_MASK};
use super::{Mm, TLB_SINGLE_PAGE_CEILING};

// `SHOOTDOWN_LOCK` is a `RawSpinLock` (IRQs stay enabled!) so two CPUs
// shooting down concurrently can still service each other's IPIs without deadlock.
static SHOOTDOWN_LOCK: RawSpinLock<()> = RawSpinLock::new(());
static SD_PML4: AtomicU64 = AtomicU64::new(0);
static SD_PCID: AtomicU16 = AtomicU16::new(0);
static SD_START: AtomicU64 = AtomicU64::new(0);
static SD_END: AtomicU64 = AtomicU64::new(0);
static SD_GEN: AtomicU64 = AtomicU64::new(0);
/// Per-CPU ACK bitmask for the active TLB shootdown / membarrier IPI.
/// Using a bitmask instead of a shared counter is idempotent (immune to
/// duplicate-IPI underflow) and pinpoints the exact un-acked CPU(s) on timeout.
static SD_PENDING_MASK: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn flush_all() {
    unsafe { cpu::write_cr3(cpu::read_cr3()) }
}

/// Handle `TLB_SHOOTDOWN_VEC` IPI (runs in IRQ context with IRQs disabled).
pub fn tlb_shootdown_ipi() {
    let pml4 = SD_PML4.load(Ordering::Acquire);
    if pml4 != 0 {
        let pc = gdt::percpu();
        if pc.active_mm != 0 {
            let cur_mm = unsafe { &*(pc.active_mm as *const Mm) };
            if cur_mm.pml4 == pml4 {
                let start = SD_START.load(Ordering::Relaxed);
                let end = SD_END.load(Ordering::Relaxed);
                if end > start && (end - start) <= (TLB_SINGLE_PAGE_CEILING as u64) * 4096 {
                    let mut a = start;
                    while a < end {
                        unsafe { cpu::invlpg(a) };
                        a += 4096;
                    }
                } else {
                    flush_all();
                }
                let pcid = SD_PCID.load(Ordering::Relaxed);
                if pcid != 0 {
                    let tgen = SD_GEN.load(Ordering::Relaxed);
                    pc.pcid_gen[(pcid as usize) & 63] =
                        ((pcid as u64) << 48) | (tgen & 0x0000_ffff_ffff_ffff);
                }
            }
        }
    }
    let my_bit = 1u64 << gdt::cpu_id();
    SD_PENDING_MASK.fetch_and(!my_bit, Ordering::AcqRel);
}

/// Synchronize all target CPUs via serializing IPI (for `sys_membarrier`).
pub fn membarrier_sync(private_only: bool) {
    if smp::online_cpus() <= 1 { return }
    let my_bit = 1u64 << gdt::cpu_id();
    let targets = if private_only {
        crate::task::current().mm_ref().active_cpus.load(Ordering::SeqCst) & !my_bit
    } else {
        smp::online_mask() & !my_bit
    };
    if targets == 0 { return }
    let _g = SHOOTDOWN_LOCK.lock();
    let targets = if private_only {
        crate::task::current().mm_ref().active_cpus.load(Ordering::SeqCst) & !my_bit
    } else {
        smp::online_mask() & !my_bit
    };
    if targets == 0 { return }
    SD_PML4.store(0, Ordering::Release);
    SD_PENDING_MASK.store(targets, Ordering::SeqCst);
    crate::irq::send_ipi_mask(targets, crate::irq::TLB_SHOOTDOWN_VEC);
    wait_sd_pending("membarrier", targets);
}

#[inline]
fn wait_sd_pending(kind: &'static str, targets: u64) {
    let mut spins = 0u32;
    let mut start_tsc = 0u64;
    let mut retried = false;
    loop {
        let rem = SD_PENDING_MASK.load(Ordering::Acquire);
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
                        crate::irq::send_ipi_mask(rem, crate::irq::TLB_SHOOTDOWN_VEC);
                    } else if elapsed > khz.saturating_mul(3_000) {
                        // Fire before SpinLock's 5s timeout and NMI-capture the stuck target CPU.
                        let stuck_cpu = rem.trailing_zeros() as usize;
                        crate::time::capture_cpu_nmi(stuck_cpu);
                        panic!(
                            "TLB shootdown ({}) timeout on CPU {}: targets={:#x} unacked={:#x} (first stuck CPU {})",
                            kind, gdt::cpu_id_safe(), targets, rem, stuck_cpu
                        );
                    }
                }
            }
        }
    }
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
        let _g = SHOOTDOWN_LOCK.lock();
        let my_bit = 1u64 << gdt::cpu_id();
        let targets = self.active_cpus.load(Ordering::SeqCst) & !my_bit;
        if targets == 0 { return }
        SD_PML4.store(self.pml4, Ordering::Relaxed);
        SD_PCID.store(self.pcid, Ordering::Relaxed);
        SD_START.store(start, Ordering::Relaxed);
        SD_END.store(end, Ordering::Relaxed);
        SD_GEN.store(new_gen, Ordering::Relaxed);
        SD_PENDING_MASK.store(targets, Ordering::SeqCst);
        crate::irq::send_ipi_mask(targets, crate::irq::TLB_SHOOTDOWN_VEC);
        wait_sd_pending("shootdown", targets);
    }
}
