//! User address spaces: VMAs, demand paging, copy-on-write, fork, teardown.
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use crate::arch::{cpu, gdt, smp};
use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::fs::Inode;
use crate::sync::{RawRwLock, RawSpinLock};
use super::paging::{self, table, A, ADDR_MASK, D, NX, P, PCD, PS, PWT, U, W};
use super::{frame, page_ptr, PAGE_SIZE, USER_END};

pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const PROT_EXEC: u32 = 4;
pub const MAP_SHARED: u32 = 0x01;
pub const MAP_PRIVATE: u32 = 0x02;
pub const MAP_FIXED: u32 = 0x10;
pub const MAP_ANONYMOUS: u32 = 0x20;
pub const MAP_32BIT: u32 = 0x40;
pub const MAP_GROWSDOWN: u32 = 0x100;
pub const MAP_NORESERVE: u32 = 0x4000;
pub const MAP_POPULATE: u32 = 0x8000;
pub const MAP_FIXED_NOREPLACE: u32 = 0x100000;
/// Internal VMA flag: disable automatic 2 MiB THP promotion (set by `MADV_NOHUGEPAGE`
/// or sub-2 MiB `MADV_DONTNEED` so allocator arenas like jemalloc avoid THP split storms).
const VMA_NOHUGEPAGE: u32 = 1 << 30;
/// Single-page `invlpg` threshold before falling back to full TLB reload (matches Linux's 33).
const TLB_SINGLE_PAGE_CEILING: usize = 32;

/// PTE software bit: page is mapped but PROT_NONE (P cleared, frame kept).
const SW_PROTNONE: u64 = 1 << 9;
/// PTE software bit: device MMIO mapping (e.g. `/dev/fb0`, PCI BARs) — not
/// tracked in RAM buddy `frame::refcount` (never call `frame::get/put`).
const SW_MMIO: u64 = 1 << 10;

#[derive(Clone)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub prot: u32,
    pub flags: u32,
    pub file: Option<Arc<dyn Inode>>,
    pub pgoff: u64, // file offset of `start`, in pages
    pub name: VmaName,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VmaName { None, Heap, Stack, Vdso, Vvar }

impl Vma {
    fn shared(&self) -> bool { self.flags & MAP_SHARED != 0 }
}

pub struct MmInner {
    pub vmas: BTreeMap<u64, Vma>,
    pub brk_start: u64,
    pub brk: u64,
    pub mmap_base: u64,
    pub free_hint: u64,
    pub exe: Option<Arc<dyn Inode>>,
    pub exe_path: Vec<u8>,
    pub arg: (u64, u64),
    pub env: (u64, u64),
}

pub struct Mm {
    pub pml4: u64,
    pub pcid: u16,
    /// Bitmask of CPUs currently executing with this `Mm` loaded in CR3.
    pub active_cpus: AtomicU64,
    /// Monotonic TLB invalidation generation (unique base per `Mm`, incremented on
    /// every flush so stale PCIDs on remote CPUs flush automatically on CR3 load).
    pub tlb_gen: AtomicU64,
    pub inner: RawRwLock<MmInner>,
}

static NEXT_MM_GEN: AtomicU64 = AtomicU64::new(1);

// ---- SMP TLB shootdown & membarrier IPI protocol ----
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
                    pc.pcid_gen[(pcid as usize) & 63] = ((pcid as u64) << 48) | (tgen & 0x0000_ffff_ffff_ffff);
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

static ZERO_PFN: crate::sync::Once<usize> = crate::sync::Once::new();
pub fn init() {
    let Some(pfn) = frame::alloc_zeroed() else { panic!("vm::init: zero page alloc failed") };
    ZERO_PFN.set(pfn);
}
fn zero_pfn() -> usize { *ZERO_PFN.get() }

#[inline]
fn pte_flags(prot: u32, writable: bool) -> u64 {
    let mut f = P | U | A;
    if writable && prot & PROT_WRITE != 0 { f |= W | D; }
    if prot & PROT_EXEC == 0 { f |= NX; }
    if prot == 0 { f = SW_PROTNONE | NX; }
    f
}

impl Mm {
    pub fn new() -> KResult<Arc<Mm>> {
        let pml4 = paging::new_user_pml4().ok_or(ENOMEM)?;
        let base_gen = NEXT_MM_GEN.fetch_add(1, Ordering::Relaxed) << 24;
        Ok(Arc::new(Mm {
            pml4,
            pcid: paging::alloc_pcid(),
            active_cpus: AtomicU64::new(0),
            tlb_gen: AtomicU64::new(base_gen),
            inner: RawRwLock::new(MmInner {
                vmas: BTreeMap::new(), brk_start: 0, brk: 0, mmap_base: 0x7f00_0000_0000,
                free_hint: 0x7f00_0000_0000,
                exe: None, exe_path: Vec::new(), arg: (0, 0), env: (0, 0),
            }),
        }))
    }

    /// CR3 value for this address space (PCID-tagged).
    #[inline] pub fn cr3(&self) -> u64 { self.pml4 | self.pcid as u64 }
    pub fn activate(&self) {
        let irq = cpu::irq_save();
        switch_mm_noirq(self);
        cpu::irq_restore(irq);
    }

    /// Bump `tlb_gen`, update local CPU's cached PCID gen, and shoot down remote
    /// CPUs currently running this `Mm`. Caller must have IRQs enabled (never hold
    /// an IRQ-disabling `SpinLock`).
    #[inline]
    fn shootdown_others(&self, start: u64, end: u64) {
        if smp::online_cpus() <= 1 { return }
        let new_gen = self.tlb_gen.fetch_add(1, Ordering::SeqCst) + 1;
        // Update this CPU's PCID gen cache so switching back won't spuriously flush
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

    /// Copy-on-write duplicate for fork.
    pub fn fork(&self) -> KResult<Arc<Mm>> {
        let child = Mm::new()?;
        let inner = self.inner.write();
        {
            let mut ci = child.inner.write();
            ci.vmas = inner.vmas.clone();
            ci.brk_start = inner.brk_start;
            ci.brk = inner.brk;
            ci.mmap_base = inner.mmap_base;
            ci.free_hint = inner.free_hint;
            ci.exe = inner.exe.clone();
            if let Some(ref e) = ci.exe {
                if let Some(tf) = e.as_any().downcast_ref::<crate::fs::tmpfs::TmpFile>() { let _ = tf.deny_write(); }
            }
            ci.exe_path = inner.exe_path.clone();
            ci.arg = inner.arg;
            ci.env = inner.env;
        }
        let src = table(self.pml4);
        let dst = table(child.pml4);
        for i in 0..256 {
            if src[i] & P == 0 { continue }
            dst[i] = copy_level(src[i] & ADDR_MASK, 3, (i as u64) << 39, &inner.vmas)? | (src[i] & !ADDR_MASK);
        }
        flush_all();
        self.shootdown_others(0, USER_END);
        drop(inner);
        Ok(child)
    }

    pub fn find(&self, inner: &MmInner, addr: u64) -> Option<Vma> {
        find_vma(&inner.vmas, addr).cloned()
    }

    /// Choose an address for a new mapping of `len` bytes (top-down).
    /// Checks `free_hint` first in O(log N) (like Linux `free_area_cache`),
    /// avoiding O(N) VMA scans when hundreds of mappings exist.
    /// Large mappings (>= 2 MiB) prefer 2 MiB alignment for THP coverage.
    fn get_unmapped(inner: &MmInner, len: u64, hint: u64) -> KResult<u64> {
        if hint != 0 && hint + len <= USER_END && is_free(&inner.vmas, hint, hint + len) { return Ok(hint) }
        // O(log N) fast path: check immediately below `free_hint`
        let fh = inner.free_hint.min(inner.mmap_base);
        if fh >= len + 0x10000 {
            let cand = if len >= HUGE { (fh - len) & !(HUGE - 1) } else { fh - len };
            if cand >= 0x10000 && is_free(&inner.vmas, cand, cand + len) {
                return Ok(cand);
            }
        }
        if len >= HUGE {
            let mut top = inner.mmap_base;
            for (_, v) in inner.vmas.range(..inner.mmap_base).rev() {
                if v.end <= top && top >= len {
                    let cand = (top - len) & !(HUGE - 1);
                    if cand >= v.end { return Ok(cand) }
                }
                top = top.min(v.start);
            }
            if top >= len + 0x10000 {
                let cand = (top - len) & !(HUGE - 1);
                if cand >= 0x10000 { return Ok(cand) }
            }
        }
        let mut top = inner.mmap_base;
        // walk VMAs downward from mmap_base
        for (_, v) in inner.vmas.range(..inner.mmap_base).rev() {
            if v.end <= top && top - v.end >= len { return Ok(top - len) }
            top = top.min(v.start);
        }
        if top >= len + 0x10000 { return Ok(top - len) }
        Err(ENOMEM)
    }

    /// Linux x86-64 `MAP_32BIT` allocator (used by `libnvidia-glcore` JIT stubs):
    /// allocates strictly below 2 GiB (`0x8000_0000`), preferring `[0x4000_0000, 0x8000_0000)`.
    fn get_unmapped_32bit(inner: &MmInner, len: u64, hint: u64) -> KResult<u64> {
        const LIMIT_32: u64 = 0x8000_0000;
        if len >= LIMIT_32 { return Err(ENOMEM) }
        if hint >= 0x10000 && hint.checked_add(len).is_some_and(|e| e <= LIMIT_32)
            && is_free(&inner.vmas, hint, hint + len)
        {
            return Ok(hint);
        }
        let mut top = LIMIT_32.min(inner.mmap_base);
        for (_, v) in inner.vmas.range(..top).rev() {
            if v.end <= top && top - v.end >= len {
                let cand = top - len;
                if cand >= 0x10000 { return Ok(cand) }
            }
            top = top.min(v.start);
        }
        if top >= len + 0x10000 { return Ok(top - len) }
        Err(ENOMEM)
    }

    fn collect_dirty_in_range(pml4: u64, inner: &MmInner, start: u64, end: u64) -> Vec<(Arc<dyn Inode>, Vec<(u64, usize)>)> {
        let mut out = Vec::new();
        // Scan VMAs overlapping [start, end)
        let mut iter_start = start;
        if let Some((&k, v)) = inner.vmas.range(..start).next_back() {
            if v.end > start { iter_start = k; }
        }
        for (_, v) in inner.vmas.range(iter_start..end) {
            if v.start >= end { break }
            if !v.shared() || (v.prot & PROT_WRITE) == 0 { continue }
            let Some(ref f) = v.file else { continue };
            let lo = start.max(v.start);
            let hi = end.min(v.end);
            if lo >= hi { continue }
            let mut pages = Vec::new();
            let mut a = lo;
            while a < hi {
                let l4 = table(pml4)[((a >> 39) & 511) as usize];
                if l4 & P == 0 { a = ((a >> 39) + 1) << 39; continue }
                let l3 = table(l4 & ADDR_MASK)[((a >> 30) & 511) as usize];
                if l3 & P == 0 { a = ((a >> 30) + 1) << 30; continue }
                let pd = table(l3 & ADDR_MASK)[((a >> 21) & 511) as usize];
                if pd & P == 0 || pd & PS != 0 { a = ((a >> 21) + 1) << 21; continue }
                let pt = table(pd & ADDR_MASK);
                let pt_end = (((a >> 21) + 1) << 21).min(hi);
                while a < pt_end {
                    let slot = &mut pt[((a >> 12) & 511) as usize];
                    let e = *slot;
                    if (e & P) != 0 && (e & SW_MMIO) == 0 && (e & D) != 0 {
                        *slot = e & !D;
                        let pfn = ((e & ADDR_MASK) >> 12) as usize;
                        frame::get(pfn);
                        pages.push((v.pgoff + (a - v.start) / 4096, pfn));
                    }
                    a += 4096;
                }
            }
            if !pages.is_empty() {
                out.push((f.clone(), pages));
            }
        }
        out
    }

    fn flush_dirty(dirty: Vec<(Arc<dyn Inode>, Vec<(u64, usize)>)>) -> KResult<()> {
        let mut first_err = None;
        for (inode, pages) in dirty {
            if let Err(e) = inode.writeback_pages(&pages) {
                if first_err.is_none() { first_err = Some(e); }
            }
            for (_, pfn) in pages {
                frame::put(pfn);
            }
        }
        match first_err { Some(e) => Err(e), None => Ok(()) }
    }

    pub fn msync(&self, addr: u64, len: u64) -> KResult<()> {
        if addr & 4095 != 0 || addr >= USER_END { return Err(EINVAL) }
        if len == 0 { return Ok(()) }
        let len = len.checked_add(4095).ok_or(ENOMEM)? & !4095;
        let end = addr.checked_add(len).ok_or(ENOMEM)?.min(USER_END);
        let dirty = {
            let inner = self.inner.write();
            Self::collect_dirty_in_range(self.pml4, &inner, addr, end)
        };
        if !dirty.is_empty() {
            flush_all();
            Self::flush_dirty(dirty)?;
        }
        Ok(())
    }

    pub fn mmap(&self, addr: u64, len: u64, prot: u32, flags: u32, file: Option<Arc<dyn Inode>>, off: u64, name: VmaName) -> KResult<u64> {
        if len == 0 { return Err(EINVAL) }
        let len = (len + 4095) & !4095;
        let mut dirty = Vec::new();
        let mut removed_vmas = Vec::new();
        let start = {
            let mut inner = self.inner.write();
            let start = if flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0 {
                if addr & 4095 != 0 || addr + len > USER_END { return Err(EINVAL) }
                if flags & MAP_FIXED_NOREPLACE != 0 && !is_free(&inner.vmas, addr, addr + len) { return Err(EEXIST) }
                dirty = Self::collect_dirty_in_range(self.pml4, &inner, addr, addr + len);
                self.unmap_locked(&mut inner, addr, len, &mut removed_vmas);
                addr
            } else if flags & MAP_32BIT != 0 {
                Self::get_unmapped_32bit(&inner, len, addr & !4095)?
            } else {
                let s = Self::get_unmapped(&inner, len, addr & !4095)?;
                if s < inner.mmap_base { inner.free_hint = s; }
                s
            };
            let vma = Vma { start, end: start + len, prot, flags: flags & (MAP_SHARED | MAP_PRIVATE | MAP_GROWSDOWN), file, pgoff: off / 4096, name };
            inner.vmas.insert(start, vma);
            start
        };
        // Drop unmapped VMAs (and any last Arc<dyn Inode> / DmaBuf / NvGem refs)
        // strictly OUTSIDE `self.inner.write()` so Drop never sleeps under Mm lock.
        drop(removed_vmas);
        if flags & MAP_POPULATE != 0 {
            for a in (start..start + len).step_by(PAGE_SIZE) { let _ = self.fault(a, false, false); }
        }
        if !dirty.is_empty() { let _ = Self::flush_dirty(dirty); }
        Ok(start)
    }

    pub fn munmap(&self, addr: u64, len: u64) -> KResult<()> {
        if addr & 4095 != 0 || len == 0 || addr >= USER_END { return Err(EINVAL) }
        let len = len.checked_add(4095).ok_or(EINVAL)? & !4095;
        if len > USER_END - addr { return Err(EINVAL) }
        let mut removed_vmas = Vec::new();
        let dirty = {
            let mut inner = self.inner.write();
            let d = Self::collect_dirty_in_range(self.pml4, &inner, addr, addr + len);
            self.unmap_locked(&mut inner, addr, len, &mut removed_vmas);
            d
        };
        drop(removed_vmas);
        if !dirty.is_empty() { let _ = Self::flush_dirty(dirty); }
        Ok(())
    }

    /// Split VMAs at `a` (so a VMA starts exactly at `a` if one spans it).
    fn split_at(inner: &mut MmInner, a: u64) {
        let right = {
            let Some((&s, v)) = inner.vmas.range_mut(..a).next_back() else { return };
            if v.end <= a { return }
            let mut right = v.clone();
            right.pgoff += (a - s) / 4096;
            right.start = a;
            v.end = a;
            right
        };
        inner.vmas.insert(a, right);
    }

    fn unmap_locked(&self, inner: &mut MmInner, start: u64, len: u64, removed: &mut Vec<Vma>) {
        let end = start + len;
        if end <= inner.mmap_base && end > inner.free_hint {
            inner.free_hint = end;
        }
        // Fast path: exact single-VMA unmap (common case for munmap) — zero split.
        if let Some(v) = inner.vmas.get(&start) {
            if v.end == end {
                if let Some(old) = inner.vmas.remove(&start) {
                    if old.file.is_some() { removed.push(old); }
                }
                self.zap_range(start, end);
                return;
            }
        }
        Self::split_at(inner, start);
        Self::split_at(inner, end);
        while let Some((&k, _)) = inner.vmas.range(start..end).next() {
            if let Some(old) = inner.vmas.remove(&k) {
                if old.file.is_some() { removed.push(old); }
            }
        }
        self.zap_range(start, end);
    }

    pub fn mprotect(&self, start: u64, len: u64, prot: u32) -> KResult<()> {
        if start & 4095 != 0 || start >= USER_END { return Err(EINVAL) }
        if len == 0 { return Ok(()) }
        let len = len.checked_add(4095).ok_or(ENOMEM)? & !4095;
        if len > USER_END - start { return Err(ENOMEM) }
        let end = start + len;
        let mut inner = self.inner.write();
        // must be fully mapped
        let mut a = start;
        while a < end {
            match find_vma(&inner.vmas, a) { Some(v) => a = v.end, None => return Err(ENOMEM) }
        }
        Self::split_at(&mut inner, start);
        Self::split_at(&mut inner, end);
        for (_, v) in inner.vmas.range_mut(start..end) { v.prot = prot; }
        // fix up existing PTEs (skipping unmapped upper tables; invlpg for <= 4 pages, single flush_all otherwise)
        let mut a = start;
        let use_invlpg = (end - start) <= 4 * 4096;
        let mut modified = false;
        while a < end {
            let l4 = table(self.pml4)[((a >> 39) & 511) as usize];
            if l4 & P == 0 { a = ((a >> 39) + 1) << 39; continue }
            let l3 = table(l4 & ADDR_MASK)[((a >> 30) & 511) as usize];
            if l3 & P == 0 { a = ((a >> 30) + 1) << 30; continue }
            let pd = &mut table(l3 & ADDR_MASK)[((a >> 21) & 511) as usize];
            if *pd & P == 0 { a = ((a >> 21) + 1) << 21; continue }
            if *pd & PS != 0 {
                if paging::split_huge(pd).is_none() { a += 4096; continue }
            }
            let pt = table(*pd & ADDR_MASK);
            let i = ((a >> 12) & 511) as usize;
            let e = pt[i];
            if e & (P | SW_PROTNONE) != 0 {
                let pa = e & ADDR_MASK;
                let keep_w = e & W != 0 && prot & PROT_WRITE != 0;
                let mmio_bits = e & (SW_MMIO | PWT | PCD);
                pt[i] = pa | pte_flags(prot, keep_w) | mmio_bits;
                if use_invlpg { unsafe { cpu::invlpg(a) }; }
                modified = true;
            }
            a += 4096;
        }
        if modified {
            if !use_invlpg { flush_all(); }
            self.shootdown_others(start, end);
        }
        Ok(())
    }

    pub fn brk(&self, new: u64) -> u64 {
        let mut inner = self.inner.write();
        let cur = inner.brk;
        if new == 0 || new < inner.brk_start { return cur }
        let old_end = (cur + 4095) & !4095;
        let new_end = (new + 4095) & !4095;
        if new_end > old_end {
            if !is_free(&inner.vmas, old_end, new_end) { return cur }
            // extend the heap VMA (or create it)
            let extended = if let Some(v) = inner.vmas.values_mut().find(|v| v.name == VmaName::Heap && v.end == old_end) {
                v.end = new_end;
                true
            } else {
                false
            };
            if !extended {
                inner.vmas.insert(old_end, Vma { start: old_end, end: new_end, prot: PROT_READ | PROT_WRITE, flags: MAP_PRIVATE, file: None, pgoff: 0, name: VmaName::Heap });
            }
        } else if new_end < old_end {
            let mut removed_vmas = Vec::new();
            self.unmap_locked(&mut inner, new_end, old_end - new_end, &mut removed_vmas);
            inner.brk = new;
            drop(inner);
            drop(removed_vmas);
            return new;
        }
        inner.brk = new;
        new
    }

    /// Handle a fault at `addr`. Returns Err(EFAULT) if it is a real SIGSEGV.
    /// On SMP, allocates & zeroes 2 MiB THP / 4 KiB anon pages and copies COW
    /// pages OUTSIDE `Mm::inner` so multiple threads in the same address space
    /// zero/copy memory in parallel instead of serializing behind `Mm::inner`.
    /// Walk (or lock-freely allocate via `compare_exchange`) intermediate L3/L2/L1
    /// page tables for `page` while holding only shared `self.inner.read()`.
    /// Safe because all page-table teardown/splitting paths (`munmap`, `mprotect`,
    /// `fork`, `Mm::drop`, THP-split `dontneed`) take `inner.write()`.
    #[inline]
    fn ensure_l1_shared(&self, page: u64) -> Option<&'static mut [u64]> {
        let mut cur_pa = self.pml4;
        for level in [3u32, 2, 1] {
            let t = table(cur_pa);
            let idx = ((page >> (12 + 9 * level)) & 511) as usize;
            let slot = unsafe { &*(t.as_ptr().add(idx) as *const AtomicU64) };
            let mut e = slot.load(Ordering::Acquire);
            if e & P == 0 {
                let np = frame::alloc_zeroed()?;
                let entry = ((np as u64) << 12) | P | W | U;
                match slot.compare_exchange(0, entry, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => e = entry,
                    Err(existing) => {
                        frame::free_pages(np, 0);
                        e = existing;
                    }
                }
            }
            if e & P == 0 || e & PS != 0 { return None }
            cur_pa = e & ADDR_MASK;
        }
        Some(table(cur_pa))
    }

    /// Atomically install `new_pte` into an empty leaf PTE slot while holding only
    /// shared `self.inner.read()`.
    #[inline]
    fn try_install_pte_shared(&self, page: u64, new_pte: u64) -> bool {
        let Some(pt) = self.ensure_l1_shared(page) else { return false };
        let slot = unsafe { &*(pt.as_ptr().add(((page >> 12) & 511) as usize) as *const AtomicU64) };
        slot.compare_exchange(0, new_pte, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    }

    /// Install a batch of already-referenced file page-cache frames `[win_start ..]`
    /// into a single L1 page table under shared `self.inner.read()`.
    /// `win_start` and `win_start + pfns.len()*4096` must lie in the same 2 MiB L1
    /// page table. Releases any frame whose PTE slot was already populated (or all
    /// frames on failure). Returns `true` if `fault_slot` is now mapped (`P` set).
    #[inline]
    fn install_file_pages_shared(
        &self,
        win_start: u64,
        pfns: &[usize],
        fault_slot: usize,
        pte_fl: u64,
    ) -> bool {
        let Some(pt) = self.ensure_l1_shared(win_start) else {
            for &pfn in pfns {
                if pfn != 0 { frame::put(pfn); }
            }
            return false;
        };
        let base_idx = ((win_start >> 12) & 511) as usize;
        let mut fault_ok = false;
        let mut extra = 0u64;
        for (i, &pfn) in pfns.iter().enumerate() {
            if pfn == 0 { continue; }
            let slot = unsafe { &*(pt.as_ptr().add(base_idx + i) as *const AtomicU64) };
            let new_pte = ((pfn as u64) << 12) | pte_fl;
            match slot.compare_exchange(0, new_pte, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => {
                    if i == fault_slot { fault_ok = true; } else { extra += 1; }
                }
                Err(existing) => {
                    frame::put(pfn);
                    if i == fault_slot && (existing & P) != 0 {
                        fault_ok = true;
                    }
                }
            }
        }
        if extra > 0 {
            crate::prof::add(crate::prof::P::FaultAround, extra);
        }
        fault_ok
    }

    pub fn fault(&self, addr: u64, write: bool, exec: bool) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::PageFault);
        let mut prefetched: Option<(Arc<dyn Inode>, u64, usize)> = None;
        loop {
            if prefetched.is_none() {
                if let Some(res) = self.fault_prepare(addr, write, exec) {
                    return res;
                }
            }
            let need_file = {
                let mut inner = self.inner.write();
                match self.fault_locked_nosleep(&mut inner, addr, write, exec, &mut prefetched) {
                    Ok(nf) => nf,
                    Err(e) => {
                        if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
                        return Err(e);
                    }
                }
            };
            match need_file {
                None => {
                    if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
                    return Ok(());
                }
                Some((file, idx)) => {
                    if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
                    // Populate page OUTSIDE Mm::inner.write() so sleeping NVMe/ext4 I/O
                    // never stalls concurrent page faults on this Mm.
                    let fp = file.get_page(idx)?;
                    prefetched = Some((file, idx, fp));
                }
            }
        }
    }

    /// Speculatively prepare a faulting page OUTSIDE `Mm::inner` (file I/O may sleep,
    /// and page allocation/zeroing/copying scales across CPUs without holding the write
    /// lock), then re-verify under `Mm::inner.write()` and install in a single pass.
    /// Returns `Some(KResult)` if handled, or `None` to fall back to `fault_locked`.
    #[inline(never)]
    fn fault_prepare(&self, addr: u64, write: bool, exec: bool) -> Option<KResult<()>> {
        let page = addr & !4095;
        let is_smp = smp::online_cpus() > 1;
        enum Prep {
            Huge(u64),
            Cow(u64, usize),
            File { file: Arc<dyn Inode>, idx: u64, priv_copy: bool },
        }
        let prep = {
            let r = self.inner.read();
            let vma = find_vma(&r.vmas, addr)?;
            if write && vma.prot & PROT_WRITE == 0 { return Some(Err(EACCES)) }
            if exec && vma.prot & PROT_EXEC == 0 { return Some(Err(EACCES)) }
            if vma.prot == 0 { return Some(Err(EACCES)) }
            let huge_cand = if is_smp && write && vma.file.is_none() && !vma.shared() && vma.flags & (MAP_GROWSDOWN | VMA_NOHUGEPAGE) == 0 {
                let h = page & !(HUGE - 1);
                if h >= vma.start && h + HUGE <= vma.end {
                    let pde_empty = paging::pde(self.pml4, h, false).map(|p| *p == 0).unwrap_or(true);
                    if pde_empty { Some(Prep::Huge(h)) } else { None }
                } else { None }
            } else { None };
            if let Some(p) = huge_cand {
                Some(p)
            } else {
                // Read-only PTE probe: never call `paging::walk` under `.read()`
                // because `walk()` splits huge PDEs!
                let pte_val = match paging::pde(self.pml4, page, false) {
                    Some(pde) => {
                        let d = *pde;
                        if d & P == 0 {
                            0
                        } else if d & PS != 0 {
                            return None; // huge page present -> handle under `.write()`
                        } else {
                            table(d & ADDR_MASK)[((page >> 12) & 511) as usize]
                        }
                    }
                    None => 0,
                };
                if pte_val & P != 0 {
                    if is_smp && write && pte_val & W == 0 && !vma.shared() {
                        let old_pfn = ((pte_val & ADDR_MASK) >> 12) as usize;
                        if old_pfn == zero_pfn() || frame::refcount(old_pfn) > 1 {
                            frame::get(old_pfn);
                            Some(Prep::Cow(pte_val, old_pfn))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else if let Some(ref f) = vma.file {
                    let idx = vma.pgoff + (page - vma.start) / 4096;
                    // Fast lock-retaining path for warm RAM page-cache hits (ext4, tmpfs):
                    // avoids dropping Mm::inner.read(), cloning Arc<dyn Inode>, and re-walking
                    // the VMA tree, and performs Linux-style 64 KiB read/exec fault-around in
                    // the same L1 page table.
                    const FAULT_AROUND_PAGES: usize = 16;
                    const FAULT_AROUND_BYTES: u64 = (FAULT_AROUND_PAGES as u64) * 4096;
                    if !write {
                        let aligned = page & !(FAULT_AROUND_BYTES - 1);
                        let win_start = aligned.max(vma.start);
                        let win_end = (aligned + FAULT_AROUND_BYTES).min(vma.end);
                        let win_pages = ((win_end - win_start) / 4096) as usize;
                        let fault_slot = ((page - win_start) / 4096) as usize;
                        let win_idx = vma.pgoff + (win_start - vma.start) / 4096;
                        let mut pfns = [0usize; FAULT_AROUND_PAGES];
                        if f.get_cached_pages(win_idx, fault_slot, &mut pfns[..win_pages]) > 0 {
                            let pte_fl = if vma.shared() {
                                pte_flags(vma.prot, true) & !D
                            } else {
                                pte_flags(vma.prot, false)
                            };
                            if self.install_file_pages_shared(win_start, &pfns[..win_pages], fault_slot, pte_fl) {
                                return Some(Ok(()));
                            }
                        }
                    } else if vma.shared() {
                        // Single-page warm cache hit for shared writable mappings (no neighbor dirtying).
                        let mut one = [0usize; 1];
                        if f.get_cached_pages(idx, 0, &mut one) > 0 {
                            let pte_fl = pte_flags(vma.prot, true) | D;
                            if self.install_file_pages_shared(page, &one, 0, pte_fl) {
                                return Some(Ok(()));
                            }
                        }
                    }
                    if f.mmio_page(idx).is_some() {
                        None
                    } else {
                        Some(Prep::File { file: f.clone(), idx, priv_copy: write && !vma.shared() })
                    }
                } else if is_smp && (write || vma.shared()) {
                    // Single-acquire SMP fast path: allocate + install 4 KiB anonymous page
                    // under the ALREADY-HELD `self.inner.read()` (halves Mm::inner atomic RMWs
                    // and installs missing L3/L2/L1 tables lock-freely with zero write lock!).
                    let Some(np) = frame::alloc_zeroed() else { return Some(Err(ENOMEM)) };
                    let new = ((np as u64) << 12) | pte_flags(vma.prot, true);
                    if self.try_install_pte_shared(page, new) {
                        return Some(Ok(()));
                    }
                    frame::put(np);
                    None
                } else {
                    None
                }
            }
        }?;

        match prep {
            Prep::File { file, idx, priv_copy } => {
                let fp = match file.get_page(idx) {
                    Ok(p) => p,
                    Err(e) => return Some(Err(e)),
                };
                let prepared = if priv_copy {
                    match frame::alloc_page() {
                        Some(np) => {
                            unsafe { core::ptr::copy_nonoverlapping(page_ptr(fp), page_ptr(np), PAGE_SIZE) };
                            frame::put(fp);
                            (np, true)
                        }
                        None => { frame::put(fp); return Some(Err(ENOMEM)) }
                    }
                } else {
                    (fp, false)
                };
                // Fast SMP path: install leaf PTE atomically under shared `inner.read()` when
                // the L1 page table already exists (zero write-lock contention across threads).
                {
                    let r = self.inner.read();
                    if let Some(vma) = find_vma(&r.vmas, addr) {
                        let same_file = vma.file.as_ref().map(|vf| Arc::ptr_eq(vf, &file)).unwrap_or(false);
                        let same_idx = same_file && (vma.pgoff + (page - vma.start) / 4096) == idx;
                        let same_priv = write && !vma.shared();
                        if same_idx && same_priv == prepared.1 && vma.prot != 0
                            && (!write || vma.prot & PROT_WRITE != 0)
                            && (!exec || vma.prot & PROT_EXEC != 0)
                        {
                            let cache = file.page_cache(idx);
                            let new = if vma.shared() {
                                let mut fl = (pte_flags(vma.prot, true) & !D) | cache;
                                if write { fl |= D; }
                                ((prepared.0 as u64) << 12) | fl
                            } else if prepared.1 {
                                ((prepared.0 as u64) << 12) | pte_flags(vma.prot, true) | cache
                            } else {
                                ((prepared.0 as u64) << 12) | pte_flags(vma.prot, false) | cache
                            };
                            if self.try_install_pte_shared(page, new) {
                                // Cold read/exec fault just ran ext4 256 KiB readahead into page cache:
                                // opportunistically map cached neighbors in the same 64 KiB window.
                                if !write && cache == 0 {
                                    const FAULT_AROUND_PAGES: usize = 16;
                                    const FAULT_AROUND_BYTES: u64 = (FAULT_AROUND_PAGES as u64) * 4096;
                                    let aligned = page & !(FAULT_AROUND_BYTES - 1);
                                    let win_start = aligned.max(vma.start);
                                    let win_end = (aligned + FAULT_AROUND_BYTES).min(vma.end);
                                    let win_pages = ((win_end - win_start) / 4096) as usize;
                                    if win_pages > 1 {
                                        let fault_slot = ((page - win_start) / 4096) as usize;
                                        let win_idx = vma.pgoff + (win_start - vma.start) / 4096;
                                        let mut pfns = [0usize; FAULT_AROUND_PAGES];
                                        if file.get_cached_pages(win_idx, fault_slot, &mut pfns[..win_pages]) > 1 {
                                            if pfns[fault_slot] != 0 {
                                                frame::put(pfns[fault_slot]);
                                                pfns[fault_slot] = 0;
                                            }
                                            let pte_fl = if vma.shared() {
                                                pte_flags(vma.prot, true) & !D
                                            } else {
                                                pte_flags(vma.prot, false)
                                            };
                                            let _ = self.install_file_pages_shared(win_start, &pfns[..win_pages], fault_slot, pte_fl);
                                        } else {
                                            for &p in &pfns[..win_pages] {
                                                if p != 0 { frame::put(p); }
                                            }
                                        }
                                    }
                                }
                                return Some(Ok(()));
                            }
                        }
                    }
                }
                let w = self.inner.write();
                if let Some(vma) = find_vma(&w.vmas, addr) {
                    let same_file = vma.file.as_ref().map(|vf| Arc::ptr_eq(vf, &file)).unwrap_or(false);
                    let same_idx = same_file && (vma.pgoff + (page - vma.start) / 4096) == idx;
                    let same_priv = write && !vma.shared();
                    if same_idx && same_priv == prepared.1 && vma.prot != 0
                        && (!write || vma.prot & PROT_WRITE != 0)
                        && (!exec || vma.prot & PROT_EXEC != 0)
                    {
                        if let Some(pte) = paging::walk(self.pml4, page, true) {
                            if *pte & P == 0 {
                                let cache = file.page_cache(idx);
                                let new = if vma.shared() {
                                    let mut fl = (pte_flags(vma.prot, true) & !D) | cache;
                                    if write { fl |= D; }
                                    ((prepared.0 as u64) << 12) | fl
                                } else if prepared.1 {
                                    ((prepared.0 as u64) << 12) | pte_flags(vma.prot, true) | cache
                                } else {
                                    ((prepared.0 as u64) << 12) | pte_flags(vma.prot, false) | cache
                                };
                                *pte = new;
                                return Some(Ok(()));
                            }
                        }
                    }
                }
                drop(w);
                frame::put(prepared.0);
                None
            }
            Prep::Huge(h) => {
                let pfn = frame::alloc_huge_at((addr - h) as usize)?;
                let w = self.inner.write();
                if let Some(vma) = find_vma(&w.vmas, addr) {
                    if write && vma.prot & PROT_WRITE != 0 && vma.file.is_none() && !vma.shared()
                        && vma.flags & MAP_GROWSDOWN == 0 && h >= vma.start && h + HUGE <= vma.end
                    {
                        if let Some(pde) = paging::pde(self.pml4, h, true) {
                            if *pde == 0 {
                                *pde = ((pfn as u64) << 12) | pte_flags(vma.prot, true) | PS;
                                return Some(Ok(()));
                            }
                        }
                    }
                }
                drop(w);
                frame::put_huge(pfn);
                None
            }
            Prep::Cow(expected_e, old_pfn) => {
                let np = if old_pfn == zero_pfn() {
                    match frame::alloc_zeroed() { Some(p) => p, None => { frame::put(old_pfn); return Some(Err(ENOMEM)) } }
                } else {
                    match frame::alloc_page() {
                        Some(p) => {
                            unsafe { core::ptr::copy_nonoverlapping(page_ptr(old_pfn), page_ptr(p), PAGE_SIZE) };
                            p
                        }
                        None => { frame::put(old_pfn); return Some(Err(ENOMEM)) }
                    }
                };
                let w = self.inner.write();
                if let Some(vma) = find_vma(&w.vmas, addr) {
                    if write && vma.prot & PROT_WRITE != 0 && !vma.shared() {
                        if let Some(pte) = paging::walk(self.pml4, page, false) {
                            if *pte == expected_e {
                                *pte = ((np as u64) << 12) | pte_flags(vma.prot, true);
                                unsafe { cpu::invlpg(page) };
                                self.shootdown_others(page, page + 4096);
                                drop(w);
                                frame::put(old_pfn); // PTE's old ref
                                frame::put(old_pfn); // our speculative ref
                                return Some(Ok(()));
                            }
                        }
                    }
                }
                drop(w);
                frame::put(np);
                frame::put(old_pfn);
                None
            }
        }
    }

    /// Fault a single page under `Mm::inner.write()` WITHOUT ever sleeping on disk I/O.
    /// Returns `Ok(None)` when resolved, or `Ok(Some((file, idx)))` when the caller must
    /// drop `Mm::inner.write()`, call `file.get_page(idx)` unlocked, and pass the result
    /// back in `prefetched`.
    fn fault_locked_nosleep(
        &self,
        inner: &mut MmInner,
        addr: u64,
        write: bool,
        exec: bool,
        prefetched: &mut Option<(Arc<dyn Inode>, u64, usize)>,
    ) -> KResult<Option<(Arc<dyn Inode>, u64)>> {
        let page = addr & !4095;
        if find_vma(&inner.vmas, addr).is_none() {
            // stack growth: a GROWSDOWN vma just above
            let (s, v) = inner.vmas.range(addr..).next().map(|(s, v)| (*s, v.clone())).ok_or(EFAULT)?;
            if v.flags & MAP_GROWSDOWN == 0 || s - page > 256 << 20 { return Err(EFAULT) }
            let mut nv = v;
            inner.vmas.remove(&s);
            nv.start = page;
            inner.vmas.insert(page, nv);
        }
        let vma = find_vma(&inner.vmas, addr).ok_or(EFAULT)?;
        if write && vma.prot & PROT_WRITE == 0 { return Err(EACCES) }
        if exec && vma.prot & PROT_EXEC == 0 { return Err(EACCES) }
        if vma.prot == 0 { return Err(EACCES) }
        // transparent huge page: a write to untouched private anonymous
        // memory whose aligned 2 MiB block lies inside the VMA
        if write && vma.file.is_none() && !vma.shared() && vma.flags & (MAP_GROWSDOWN | VMA_NOHUGEPAGE) == 0 {
            let h = page & !(HUGE - 1);
            if h >= vma.start && h + HUGE <= vma.end {
                let pde = paging::pde(self.pml4, h, true).ok_or(ENOMEM)?;
                if *pde == 0 {
                    if let Some(pfn) = frame::alloc_huge_at((addr - h) as usize) {
                        *pde = ((pfn as u64) << 12) | pte_flags(vma.prot, true) | PS;
                        return Ok(None);
                    }
                }
            }
        }
        let pte = paging::walk(self.pml4, page, true).ok_or(ENOMEM)?;
        let e = *pte;
        if e & P != 0 {
            if !write || e & W != 0 {
                // spurious (another path already fixed it)
                unsafe { cpu::invlpg(page) };
                return Ok(None);
            }
            // write to a read-only present page in a writable VMA: COW or shared upgrade
            let pfn = ((e & ADDR_MASK) >> 12) as usize;
            if vma.shared() || (e & SW_MMIO) != 0 || (frame::refcount(pfn) == 1 && pfn != zero_pfn()) {
                *pte = e | W | D;
                unsafe { cpu::invlpg(page) };
            } else {
                let np = if pfn == zero_pfn() { frame::alloc_zeroed().ok_or(ENOMEM)? } else {
                    let np = frame::alloc_page().ok_or(ENOMEM)?;
                    unsafe { core::ptr::copy_nonoverlapping(page_ptr(pfn), page_ptr(np), PAGE_SIZE) };
                    np
                };
                *pte = ((np as u64) << 12) | pte_flags(vma.prot, true);
                unsafe { cpu::invlpg(page) };
                // Gather-then-free: shoot down remote CPUs before releasing old page ref!
                self.shootdown_others(page, page + 4096);
                frame::put(pfn);
            }
            return Ok(None);
        }
        // not present: populate
        let new = if let Some(f) = &vma.file {
            let idx = vma.pgoff + (page - vma.start) / 4096;
            if let Some((pa, wc)) = f.mmio_page(idx) {
                let cache = if wc { PWT } else { PCD | PWT };
                (pa & ADDR_MASK) | pte_flags(vma.prot, true) | SW_MMIO | cache
            } else {
                let fp = match prefetched.take() {
                    Some((pf, pidx, pfn)) if Arc::ptr_eq(&pf, f) && pidx == idx => pfn,
                    other => {
                        *prefetched = other;
                        let mut one = [0usize; 1];
                        if f.get_cached_pages(idx, 0, &mut one) == 0 {
                            // Never sleep on ext4/NVMe while holding Mm::inner.write()!
                            return Ok(Some((f.clone(), idx)));
                        }
                        one[0]
                    }
                };
                let cache = f.page_cache(idx);
                if vma.shared() {
                    let mut fl = (pte_flags(vma.prot, true) & !D) | cache;
                    if write { fl |= D; }
                    ((fp as u64) << 12) | fl
                } else if write {
                    let np = frame::alloc_page().ok_or(ENOMEM)?;
                    unsafe { core::ptr::copy_nonoverlapping(page_ptr(fp), page_ptr(np), PAGE_SIZE) };
                    frame::put(fp);
                    ((np as u64) << 12) | pte_flags(vma.prot, true) | cache
                } else {
                    ((fp as u64) << 12) | pte_flags(vma.prot, false) | cache
                }
            }
        } else if write || vma.shared() {
            let np = frame::alloc_zeroed().ok_or(ENOMEM)?;
            ((np as u64) << 12) | pte_flags(vma.prot, true)
        } else {
            frame::get(zero_pfn());
            ((zero_pfn() as u64) << 12) | pte_flags(vma.prot, false)
        };
        *pte = new;
        Ok(None)
    }

    /// Pin `npages` 4 KiB user pages starting at page-aligned `va` for DMA.
    /// Faults pages in OUTSIDE `Mm::inner.write()` (so file I/O never sleeps under
    /// the write lock), splits 2 MiB THPs, takes a frame ref on each page, and returns PFNs.
    pub fn pin_user_pages(&self, va: u64, npages: usize, write: bool) -> KResult<Vec<usize>> {
        let base = va & !0xfff;
        for i in 0..npages {
            let page = base.checked_add((i as u64) << 12).ok_or(EFAULT)?;
            self.fault(page, write, false)?;
        }
        let mut pfns = Vec::with_capacity(npages);
        for i in 0..npages {
            let page = base.checked_add((i as u64) << 12).ok_or(EFAULT)?;
            let mut prefetched: Option<(Arc<dyn Inode>, u64, usize)> = None;
            let pfn = loop {
                let need_file = {
                    let mut inner = self.inner.write();
                    match self.fault_locked_nosleep(&mut inner, page, write, false, &mut prefetched) {
                        Ok(Some((f, idx))) => Some((f, idx)),
                        Ok(None) => {
                            let Some(pte) = paging::walk(self.pml4, page, false) else {
                                drop(inner);
                                if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
                                for p in pfns { frame::put(p); }
                                return Err(EFAULT);
                            };
                            let entry = *pte;
                            if entry & P == 0 || (entry & SW_MMIO) != 0 {
                                drop(inner);
                                if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
                                for p in pfns { frame::put(p); }
                                return Err(EFAULT);
                            }
                            let pfn = ((entry & ADDR_MASK) >> 12) as usize;
                            frame::get(pfn);
                            break pfn;
                        }
                        Err(e) => {
                            drop(inner);
                            if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
                            for p in pfns { frame::put(p); }
                            return Err(e);
                        }
                    }
                };
                if let Some((f, idx)) = need_file {
                    if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
                    match f.get_page(idx) {
                        Ok(fp) => prefetched = Some((f, idx, fp)),
                        Err(e) => {
                            for p in pfns { frame::put(p); }
                            return Err(e);
                        }
                    }
                }
            };
            if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
            pfns.push(pfn);
        }
        Ok(pfns)
    }

    /// Look up an MMIO/IO user mapping at `va` and return `(phys_addr, size_bytes)` if backed by `SW_MMIO`.
    pub fn lookup_user_io_memory(&self, va: u64) -> Option<(u64, u64)> {
        let page = va & !0xfff;
        let inner = self.inner.read();
        let vma = find_vma(&inner.vmas, page)?;
        let pte = paging::walk(self.pml4, page, false)?;
        let entry = *pte;
        if entry & P == 0 || (entry & SW_MMIO) == 0 { return None }
        let pa = (entry & ADDR_MASK) | (va & 0xfff);
        let rem = vma.end.saturating_sub(va);
        Some((pa, rem))
    }

    /// Release frame references acquired by `pin_user_pages`.
    pub fn unpin_user_pages(pfns: &[usize]) {
        for &p in pfns { frame::put(p); }
    }

    /// Write bytes into this (not necessarily active) address space, faulting pages in.
    pub fn write_bytes(&self, mut addr: u64, mut data: &[u8]) -> KResult<()> {
        while !data.is_empty() {
            let page = addr & !4095;
            let off = (addr & 4095) as usize;
            let n = data.len().min(4096 - off);
            self.fault(page, true, false)?;
            let inner = self.inner.write();
            let _ = &inner;
            let pte = paging::walk(self.pml4, page, false).ok_or(EFAULT)?;
            if *pte & P == 0 || *pte & W == 0 {
                drop(inner);
                continue;
            }
            let pfn = ((*pte & ADDR_MASK) >> 12) as usize;
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), page_ptr(pfn).add(off), n) };
            data = &data[n..];
            addr += n as u64;
        }
        Ok(())
    }

    /// Install a specific frame (takes the caller's reference).
    pub fn map_frame(&self, va: u64, pfn: usize, prot: u32) -> KResult<()> {
        let pte = paging::walk(self.pml4, va, true).ok_or(ENOMEM)?;
        if *pte & (P | SW_PROTNONE) != 0 { frame::put(((*pte & ADDR_MASK) >> 12) as usize); }
        *pte = ((pfn as u64) << 12) | pte_flags(prot, true);
        Ok(())
    }

    /// Set or clear `VMA_NOHUGEPAGE` on VMAs overlapping `[start, start + len)`.
    pub fn set_nohuge(&self, start: u64, len: u64, nohuge: bool) {
        let end = start.saturating_add((len + 4095) & !4095).min(USER_END);
        if start >= end { return }
        let mut inner = self.inner.write();
        let first = inner.vmas.range(..=start).next_back().map(|(&s, _)| s).unwrap_or(start);
        for (_, v) in inner.vmas.range_mut(first..end) {
            if v.end > start && v.start < end {
                if nohuge { v.flags |= VMA_NOHUGEPAGE; } else { v.flags &= !VMA_NOHUGEPAGE; }
            }
        }
    }

    /// Drop private anonymous pages in `[start, start + len)` (for `MADV_DONTNEED`)
    /// with SMP gather-then-free + remote TLB shootdown.
    ///
    /// Fast path runs under shared `self.inner.read()` using atomic leaf-PTE swaps
    /// and releases `self.inner` BEFORE remote TLB shootdown & frame freeing, so
    /// concurrent multi-threaded page faults never stall behind `MADV_DONTNEED`.
    pub fn dontneed(&self, start: u64, len: u64) {
        let end = start.saturating_add((len + 4095) & !4095).min(USER_END);
        if start >= end { return }
        let sub_huge = (start & (HUGE - 1)) != 0 || (end - start) < HUGE;
        let mut flushed = 0usize;
        let mut huge_zapped = false;
        let mut gather = GatherFree::new();

        // Fast path: shared read lock when no VMA needs VMA_NOHUGEPAGE stamped and no 2 MiB THP is hit.
        let mut need_write = false;
        {
            let r = self.inner.read();
            let first = r.vmas.range(..=start).next_back().map(|(&s, _)| s).unwrap_or(start);
            'vma_read: for (_, v) in r.vmas.range(first..end) {
                if v.end <= start { continue }
                if v.start >= end { break }
                if v.file.is_some() || v.flags & MAP_SHARED != 0 { continue }
                if sub_huge && (v.flags & VMA_NOHUGEPAGE) == 0 {
                    need_write = true;
                    break 'vma_read;
                }
                let lo = start.max(v.start);
                let hi = end.min(v.end);
                let mut a = lo;
                while a < hi {
                    let l4 = table(self.pml4)[((a >> 39) & 511) as usize];
                    if l4 & P == 0 { a = ((a >> 39) + 1) << 39; continue }
                    let l3 = table(l4 & ADDR_MASK)[((a >> 30) & 511) as usize];
                    if l3 & P == 0 { a = ((a >> 30) + 1) << 30; continue }
                    let pd = table(l3 & ADDR_MASK)[((a >> 21) & 511) as usize];
                    if pd & P == 0 { a = ((a >> 21) + 1) << 21; continue }
                    if pd & PS != 0 {
                        need_write = true;
                        break 'vma_read;
                    }
                    let pt = table(pd & ADDR_MASK);
                    let next_2m = (((a >> 21) + 1) << 21).min(hi);
                    while a < next_2m {
                        let i = ((a >> 12) & 511) as usize;
                        let atom = unsafe { &*(pt.as_ptr().add(i) as *const AtomicU64) };
                        if atom.load(Ordering::Relaxed) & (P | SW_PROTNONE) != 0 {
                            let old = atom.swap(0, Ordering::AcqRel);
                            if old & (P | SW_PROTNONE) != 0 {
                                if old & SW_MMIO == 0 {
                                    gather.push(((old & ADDR_MASK) >> 12) as usize);
                                }
                                if old & P != 0 && flushed < TLB_SINGLE_PAGE_CEILING { unsafe { cpu::invlpg(a) }; }
                                flushed += 1;
                            }
                        }
                        a += 4096;
                    }
                }
            }
        }

        // Fallback under exclusive write lock: stamps VMA_NOHUGEPAGE once on sub-2M arenas
        // and handles 2 MiB THP unmap (whole-page free without splitting) or split.
        if need_write {
            let mut w = self.inner.write();
            let first = w.vmas.range(..=start).next_back().map(|(&s, _)| s).unwrap_or(start);
            for (_, v) in w.vmas.range_mut(first..end) {
                if v.end <= start { continue }
                if v.start >= end { break }
                if v.file.is_some() || v.flags & MAP_SHARED != 0 { continue }
                if sub_huge { v.flags |= VMA_NOHUGEPAGE; }
                let lo = start.max(v.start);
                let hi = end.min(v.end);
                let mut a = lo;
                while a < hi {
                    let l4 = table(self.pml4)[((a >> 39) & 511) as usize];
                    if l4 & P == 0 { a = ((a >> 39) + 1) << 39; continue }
                    let l3 = table(l4 & ADDR_MASK)[((a >> 30) & 511) as usize];
                    if l3 & P == 0 { a = ((a >> 30) + 1) << 30; continue }
                    let pd = &mut table(l3 & ADDR_MASK)[((a >> 21) & 511) as usize];
                    if *pd & P == 0 { a = ((a >> 21) + 1) << 21; continue }
                    if *pd & PS != 0 {
                        if a & (HUGE - 1) == 0 && a + HUGE <= hi {
                            let e = *pd;
                            *pd = 0;
                            unsafe { cpu::invlpg(a) };
                            gather.push_huge(e);
                            huge_zapped = true;
                            a += HUGE;
                            continue;
                        }
                        if paging::split_huge(pd).is_none() { a += 4096; continue }
                    }
                    let pt = table(*pd & ADDR_MASK);
                    let next_2m = (((a >> 21) + 1) << 21).min(hi);
                    while a < next_2m {
                        let i = ((a >> 12) & 511) as usize;
                        let e = pt[i];
                        if e & (P | SW_PROTNONE) != 0 {
                            pt[i] = 0;
                            if e & SW_MMIO == 0 {
                                gather.push(((e & ADDR_MASK) >> 12) as usize);
                            }
                            if e & P != 0 && flushed < TLB_SINGLE_PAGE_CEILING { unsafe { cpu::invlpg(a) }; }
                            flushed += 1;
                        }
                        a += 4096;
                    }
                }
            }
        }

        if flushed >= TLB_SINGLE_PAGE_CEILING { flush_all(); }
        if flushed > 0 || huge_zapped {
            self.shootdown_others(start, end);
            gather.free_all();
        }
    }

    /// Return `(vsize_pages, rss_pages)` for `/proc/pid/status`, `statm`, and `getrusage`.
    pub fn mem_stats(&self) -> (usize, usize) {
        let inner = self.inner.read();
        let vsize: usize = inner.vmas.values().map(|v| ((v.end - v.start) / 4096) as usize).sum();
        let mut rss = 0usize;
        let l4 = table(self.pml4);
        for i4 in 0..256 {
            if l4[i4] & P == 0 { continue }
            let l3 = table(l4[i4] & ADDR_MASK);
            for i3 in 0..512 {
                if l3[i3] & P == 0 { continue }
                let l2 = table(l3[i3] & ADDR_MASK);
                for i2 in 0..512 {
                    let e2 = l2[i2];
                    if e2 & P == 0 { continue }
                    if e2 & PS != 0 { rss += 512; continue }
                    let l1 = table(e2 & ADDR_MASK);
                    for i1 in 0..512 {
                        if l1[i1] & P != 0 { rss += 1; }
                    }
                }
            }
        }
        (vsize, rss)
    }

    /// Read bytes from this address space (for /proc/pid/cmdline etc).
    pub fn read_bytes(&self, mut addr: u64, len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let _inner = self.inner.read();
        while out.len() < len {
            let page = addr & !4095;
            let off = (addr & 4095) as usize;
            let n = (len - out.len()).min(4096 - off);
            let Some(pte) = paging::walk(self.pml4, page, false) else { break };
            if *pte & P == 0 { break }
            let pfn = ((*pte & ADDR_MASK) >> 12) as usize;
            out.extend_from_slice(unsafe { core::slice::from_raw_parts(page_ptr(pfn).add(off), n) });
            addr += n as u64;
        }
        out
    }

    /// Read or write bytes in another (or current) address space, demand-faulting
    /// valid pages and honoring `force` (`FOLL_FORCE`: allows COW writes to private
    /// read-only pages such as `.text` for `PTRACE_POKETEXT` breakpoints).
    /// Returns the number of bytes transferred (short transfer if an unmapped/inaccessible
    /// address is reached after transferring >= 1 byte, or `Err(EFAULT)` if 0 bytes).
    pub fn access_remote(&self, mut addr: u64, buf: &mut [u8], write: bool, force: bool) -> KResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut done = 0usize;
        let mut need_flush: Option<(u64, u64)> = None;
        let mut prefetched: Option<(Arc<dyn Inode>, u64, usize)> = None;
        while done < buf.len() {
            if addr >= USER_END {
                break;
            }
            let page = addr & !4095;
            let off = (addr & 4095) as usize;
            let n = (buf.len() - done).min(4096 - off);
            let mut inner = self.inner.write();
            let Some(vma) = find_vma(&inner.vmas, page).cloned() else {
                break;
            };
            if vma.prot == 0 && !force {
                break;
            }
            if write && !force && (vma.prot & PROT_WRITE == 0) {
                break;
            }
            // Demand-fault the page in without sleeping under Mm::inner.write()
            let fault_w = write && (vma.prot & PROT_WRITE != 0);
            match self.fault_locked_nosleep(&mut inner, page, fault_w, false, &mut prefetched) {
                Ok(Some((file, idx))) => {
                    drop(inner);
                    if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
                    match file.get_page(idx) {
                        Ok(fp) => { prefetched = Some((file, idx, fp)); continue; }
                        Err(_) => break,
                    }
                }
                Ok(None) => {}
                Err(_) => break,
            }
            let Some(pte) = paging::walk(self.pml4, page, false) else {
                break;
            };
            if *pte & P == 0 {
                break;
            }
            let mut pfn = ((*pte & ADDR_MASK) >> 12) as usize;
            if write && !vma.shared() && (*pte & W == 0) {
                // Forced COW on a read-only private page (e.g. PTRACE_POKETEXT on .text).
                if pfn == zero_pfn() || frame::refcount(pfn) > 1 {
                    let np = frame::alloc_page().ok_or(ENOMEM)?;
                    unsafe { core::ptr::copy_nonoverlapping(page_ptr(pfn), page_ptr(np), PAGE_SIZE) };
                    let flags = *pte & !ADDR_MASK;
                    *pte = ((np as u64) << 12) | flags;
                    frame::put(pfn);
                    pfn = np;
                    need_flush = Some(match need_flush {
                        Some((s, e)) => (s.min(page), e.max(page + 4096)),
                        None => (page, page + 4096),
                    });
                }
            }
            unsafe {
                let dst_ptr = page_ptr(pfn).add(off);
                if write {
                    core::ptr::copy_nonoverlapping(buf.as_ptr().add(done), dst_ptr, n);
                } else {
                    core::ptr::copy_nonoverlapping(dst_ptr, buf.as_mut_ptr().add(done), n);
                }
            }
            drop(inner);
            done += n;
            addr = match addr.checked_add(n as u64) {
                Some(a) => a,
                None => break,
            };
        }
        if let Some((_, _, p)) = prefetched.take() { frame::put(p); }
        if let Some((start, end)) = need_flush {
            // Bump tlb_gen unconditionally so PCID reloads stale RO mappings when
            // switching back to this Mm (even on UP), and shoot down active CPUs.
            self.tlb_gen.fetch_add(1, Ordering::SeqCst);
            if gdt::percpu().active_mm == (self as *const Mm as u64) {
                let mut a = start;
                while a < end {
                    unsafe { cpu::invlpg(a) };
                    a += 4096;
                }
            }
            self.shootdown_others(start, end);
        }
        if done == 0 { Err(EFAULT) } else { Ok(done) }
    }
}

impl Drop for Mm {
    fn drop(&mut self) {
        let _p = crate::prof::span(crate::prof::P::MmDrop);
        let pml4 = self.pml4;
        let dirty = Self::collect_dirty_in_range(pml4, self.inner.get_mut(), 0, USER_END);
        if !dirty.is_empty() {
            let _ = Self::flush_dirty(dirty);
        }
        if gdt::percpu().active_mm == (self as *const Mm as u64) {
            switch_to_kernel_mm();
        }
        if let Some(ref e) = self.inner.get_mut().exe {
            if let Some(tf) = e.as_any().downcast_ref::<crate::fs::tmpfs::TmpFile>() { tf.allow_write(); }
        }
        let mut batch = frame::FreeBatch::new();
        let t = table(self.pml4);
        for i in 0..256 {
            if t[i] & P != 0 { free_level(t[i] & ADDR_MASK, 3, &mut batch); }
        }
        batch.put((self.pml4 >> 12) as usize);
        batch.flush();
        paging::free_pcid(self.pcid);
    }
}

fn find_vma(vmas: &BTreeMap<u64, Vma>, addr: u64) -> Option<&Vma> {
    vmas.range(..=addr).next_back().map(|(_, v)| v).filter(|v| addr < v.end)
}
fn is_free(vmas: &BTreeMap<u64, Vma>, s: u64, e: u64) -> bool {
    if let Some((_, v)) = vmas.range(..e).next_back() { if v.end > s { return false } }
    true
}

fn copy_level(src: u64, level: u32, base: u64, vmas: &BTreeMap<u64, Vma>) -> KResult<u64> {
    let dst = frame::alloc_zeroed().ok_or(ENOMEM)? as u64 * 4096;
    let s = table(src);
    let d = table(dst);
    for i in 0..512 {
        let e = s[i];
        let va = base + ((i as u64) << (12 + 9 * (level - 1)));
        if level == 2 && e & PS != 0 {
            // huge anonymous private page: share read-only, COW splits it
            let pfn = ((e & paging::HUGE_ADDR_MASK) >> 12) as usize;
            for k in 0..512 { frame::get(pfn + k); }
            s[i] = e & !W;
            d[i] = e & !W;
            continue;
        }
        if level == 1 {
            if e & (P | SW_PROTNONE) == 0 { continue }
            if e & SW_MMIO != 0 {
                d[i] = e;
                continue;
            }
            let pfn = ((e & ADDR_MASK) >> 12) as usize;
            frame::get(pfn);
            let shared = find_vma(vmas, va).map(|v| v.shared()).unwrap_or(false);
            if !shared && e & W != 0 {
                s[i] = e & !W;
                d[i] = e & !W;
            } else {
                d[i] = e;
            }
        } else {
            if e & P == 0 { continue }
            d[i] = copy_level(e & ADDR_MASK, level - 1, va, vmas)? | (e & !ADDR_MASK);
        }
    }
    Ok(dst)
}

fn free_level(pa: u64, level: u32, batch: &mut frame::FreeBatch) {
    let t = table(pa);
    for i in 0..512 {
        let e = t[i];
        if level == 1 {
            if e & (P | SW_PROTNONE) != 0 && e & SW_MMIO == 0 {
                batch.put(((e & ADDR_MASK) >> 12) as usize);
            }
        } else if level == 2 && e & PS != 0 {
            put_huge(e);
        } else if e & P != 0 {
            free_level(e & ADDR_MASK, level - 1, batch);
        }
    }
    batch.put((pa >> 12) as usize);
}

impl Mm {
    /// Remove PTEs in [start, end), shooting down remote TLBs BEFORE freeing any frames.
    fn zap_range(&self, start: u64, end: u64) {
        let mut a = start;
        let mut flushed = 0usize;
        let mut huge_zapped = false;
        let mut gather = GatherFree::new();
        while a < end {
            // skip whole missing upper-level tables quickly
            let l4 = table(self.pml4)[((a >> 39) & 511) as usize];
            if l4 & P == 0 { a = ((a >> 39) + 1) << 39; continue }
            let l3 = table(l4 & ADDR_MASK)[((a >> 30) & 511) as usize];
            if l3 & P == 0 { a = ((a >> 30) + 1) << 30; continue }
            let pd = &mut table(l3 & ADDR_MASK)[((a >> 21) & 511) as usize];
            if *pd & P == 0 { a = ((a >> 21) + 1) << 21; continue }
            if *pd & PS != 0 {
                if a & (HUGE - 1) == 0 && a + HUGE <= end {
                    let e = *pd;
                    *pd = 0;
                    unsafe { cpu::invlpg(a) };
                    gather.push_huge(e);
                    huge_zapped = true;
                    a += HUGE;
                    continue;
                }
                if paging::split_huge(pd).is_none() { a += 4096; continue }
            }
            let l2 = *pd;
            let pt = table(l2 & ADDR_MASK);
            let i = ((a >> 12) & 511) as usize;
            let e = pt[i];
            if e & (P | SW_PROTNONE) != 0 {
                pt[i] = 0;
                if e & SW_MMIO == 0 {
                    gather.push(((e & ADDR_MASK) >> 12) as usize);
                }
                if flushed < TLB_SINGLE_PAGE_CEILING { unsafe { cpu::invlpg(a) }; }
                flushed += 1;
            }
            a += 4096;
        }
        if flushed >= TLB_SINGLE_PAGE_CEILING { flush_all(); }
        if flushed > 0 || huge_zapped {
            self.shootdown_others(start, end);
            gather.free_all();
        }
    }
}

/// Deferred page-frame free list so TLB shootdowns always complete before any
/// unmapped frame returns to the allocator. Zero heap allocation for <= 64 pages.
struct GatherFree {
    inline: [usize; 64],
    n: usize,
    overflow: Vec<usize>,
    huge: Vec<u64>,
}
impl GatherFree {
    #[inline]
    fn new() -> Self {
        Self { inline: [0; 64], n: 0, overflow: Vec::new(), huge: Vec::new() }
    }
    #[inline]
    fn push(&mut self, pfn: usize) {
        if self.n < 64 {
            self.inline[self.n] = pfn;
            self.n += 1;
        } else {
            self.overflow.push(pfn);
        }
    }
    #[inline]
    fn push_huge(&mut self, e: u64) { self.huge.push(e); }
    #[inline]
    fn free_all(self) {
        if self.n > 0 {
            let mut batch = frame::FreeBatch::new();
            for &pfn in &self.inline[..self.n] { batch.put(pfn); }
            for pfn in self.overflow { batch.put(pfn); }
            batch.flush();
        }
        for e in self.huge { put_huge(e); }
    }
}

const HUGE: u64 = 2 << 20;
fn put_huge(e: u64) {
    let pfn = ((e & paging::HUGE_ADDR_MASK) >> 12) as usize;
    frame::put_huge(pfn);
}

pub fn flush_all() { unsafe { cpu::write_cr3(cpu::read_cr3()) } }

/// #PF entry.
pub fn page_fault(f: &mut TrapFrame) {
    let addr = cpu::read_cr2();
    let write = f.err & 2 != 0;
    let exec = f.err & 16 != 0;
    let user = f.err & 4 != 0;
    if !user {
        if let Some(fix) = crate::mm::uaccess::fixup_nofault(f.rip) {
            f.rip = fix;
            return;
        }
    }
    let fixup = if user { None } else { crate::mm::uaccess::fixup_for(f.rip) };
    if user || fixup.is_some() {
        let irqs_were_on = f.rflags & (1 << 9) != 0;
        if irqs_were_on {
            cpu::irq_enable();
        } else if !user {
            static WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                crate::println!("BUG: kernel uaccess #PF with IRQs disabled! addr={:#x} rip={:#x} rsp={:#x}", addr, f.rip, f.rsp);
            }
        }
        let r = if addr < USER_END { crate::task::current().mm_ref().fault(addr, write, exec) } else { Err(EFAULT) };
        cpu::irq_disable();
        if r.is_ok() { return }
        if let Some(fix) = fixup {
            f.rip = fix;
            return;
        }
        if r == Err(ENOMEM) {
            let cur = crate::task::current();
            let raw = *cur.comm.lock();
            let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let comm = core::str::from_utf8(&raw[..len]).unwrap_or("?");
            crate::println!("oom: killed process {} ({}) at {:#x} (out of memory)", cur.proc.pid, comm, addr);
            crate::task::signal::force(f, crate::task::signal::SIGKILL, 0, addr);
            return;
        }
        if r == Err(ENXIO) {
            crate::task::signal::force(f, crate::task::signal::SIGBUS, 2, addr);
            return;
        }
        crate::task::signal::force_segv(f, addr, r == Err(EFAULT));
        return;
    }
    crate::println!("kernel #PF addr={:#x} rip={:#x} rsp={:#x} rbp={:#x} rdi={:#x} err={:#x}", addr, f.rip, f.rsp, f.rbp, f.rdi, f.err);
    let mut bp = f.rbp;
    for i in 0..12 {
        if bp < crate::mm::PHYS_OFFSET || bp & 7 != 0 { break }
        let ret = unsafe { *((bp + 8) as *const u64) };
        let next = unsafe { *(bp as *const u64) };
        crate::println!("  #{}: rip={:#x} rbp={:#x}", i, ret, bp);
        if next <= bp { break }
        bp = next;
    }
    panic!("kernel page fault at {:#x} rip={:#x} err={:#x}", addr, f.rip, f.err);
}
