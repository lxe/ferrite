//! Native PCIe NVMe 1.4/2.0 block driver (`/dev/nvme0n1`, block major 259).
//!
//! Architecture:
//! - Direct PCIe class `0x010802` probe (respects `pci.rs` bare-metal blocklist).
//! - Admin SQ/CQ (64 entries) for Identify Controller/Namespace & Queue creation.
//! - One lock-free per-CPU I/O SQ/CQ pair (`CachePadded<SpinLock<IoQueue>>`, up to
//!   16 queues) with PRP1/PRP2 scatter-gather lists (up to 256 KiB per command),
//!   Phase Tag completion detection, and MSI-X/MSI interrupt wakeups.
//! - `policy`: the only commands and LBA ranges that may reach the drive; every
//!   drive is read-only unless the command line grants one partition or disk.
//! - A queue (and its DMA buffer) belongs to one command until that command
//!   completes; a queue whose command times out is retired, never reused.
//! - `flush_all` (sync/fsync) and `shutdown` (poweroff, reboot, panic: NVMe
//!   normal shutdown, which commits the drive's volatile write cache).
mod policy;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use crate::arch::{gdt, smp};
use crate::blk::{self, BlockDevice};
use crate::errno::*;
use crate::mm::{frame, p2v};
use crate::sync::{CachePadded, RawSpinLock, SleepMutex, SpinLock};
use crate::task::wait::{wait_until, WaitQueue};
use policy::*;

const ADMIN_DEPTH: usize = 64;
const ADM_GET_LOG_PAGE: u8 = 0x02;
const IO_DEPTH: usize = 128;
const MAX_IO_QUEUES: usize = 16;
// Maximum zero-copy DMA transfer per command (256 PRP2 entries + PRP1 = 1028 KiB; cap at 1 MiB)
const MAX_DMA_BYTES: usize = 1024 * 1024;
// Contiguous PRP list pool per I/O queue: 32 pages = 128 KiB = 64 x 2 KiB slots (never cross 4 KiB page boundary)
const PRP_POOL_ORDER: usize = 5;
const PRP_SLOT_STRIDE: usize = 2048;
const MAX_BATCH_CMDS: usize = 64;
// Per-queue contiguous DMA bounce buffer: 256 KiB (order 6 = 64 pages) for non-contiguous callers
const DMA_ORDER: usize = 6;
const DMA_BYTES: usize = 4096 << DMA_ORDER; // 256 KiB

// BAR0 Controller Registers
const REG_CAP: usize = 0x00;
const REG_CC: usize = 0x14;
const REG_CSTS: usize = 0x1C;
const REG_AQA: usize = 0x24;
const REG_ASQ: usize = 0x28;
const REG_ACQ: usize = 0x30;
const REG_DBS: usize = 0x1000;

/// How long one I/O command may take before its queue is retired.
const IO_TIMEOUT_NS: u64 = 15_000_000_000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Sqe {
    cdw0: u32,
    nsid: u32,
    rsvd: [u32; 2],
    mptr: u64,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Cqe {
    result: u32,
    rsvd: u32,
    sq_head: u16,
    sq_id: u16,
    cid: u16,
    status: u16,
}

struct QueueRing {
    qid: u16,
    depth: u16,
    sq_pa: u64,
    sq_va: u64,
    cq_pa: u64,
    cq_va: u64,
    sq_tail: u16,
    cq_head: u16,
    phase: u16,
    next_cid: u16,
    sq_db: u64,
    cq_db: u64,
    /// Writes allowed on this queue (I/O queues only; see `policy`).
    fence: Option<WriteFence>,
}

impl QueueRing {
    fn new(qid: u16, depth: u16, bar_va: u64, db_stride: usize) -> Option<Self> {
        let sq_pages = (depth as usize * core::mem::size_of::<Sqe>()).div_ceil(4096);
        let sq_order = sq_pages.next_power_of_two().trailing_zeros() as usize;
        let sq_pfn = frame::alloc_pages(sq_order)?;
        frame::zero_pages(sq_pfn, 1 << sq_order);
        let cq_pages = (depth as usize * core::mem::size_of::<Cqe>()).div_ceil(4096);
        let cq_order = cq_pages.next_power_of_two().trailing_zeros() as usize;
        let cq_pfn = frame::alloc_pages(cq_order)?;
        frame::zero_pages(cq_pfn, 1 << cq_order);
        let sq_pa = (sq_pfn as u64) << 12;
        let cq_pa = (cq_pfn as u64) << 12;
        let sq_db = bar_va + (REG_DBS + (2 * qid as usize) * db_stride) as u64;
        let cq_db = bar_va + (REG_DBS + (2 * qid as usize + 1) * db_stride) as u64;
        Some(Self {
            qid,
            depth,
            sq_pa,
            sq_va: p2v(sq_pa),
            cq_pa,
            cq_va: p2v(cq_pa),
            sq_tail: 0,
            cq_head: 0,
            phase: 1,
            next_cid: 1,
            sq_db,
            cq_db,
            fence: None,
        })
    }

    /// Stage one command into the SQ without ringing the doorbell (enforces `policy::allowed`).
    fn stage(&mut self, mut sqe: Sqe) -> KResult<u16> {
        let cmd = Cmd { cdw0: sqe.cdw0, nsid: sqe.nsid, mptr: sqe.mptr, cdw10: sqe.cdw10, cdw11: sqe.cdw11, cdw12: sqe.cdw12 };
        if !allowed(self.qid == 0, &cmd, self.fence) {
            crate::println!("nvme: refused {} opcode {:#04x} (nsid {}, cdw10 {:#x}, cdw12 {:#x})",
                if self.qid == 0 { "admin" } else { "I/O" }, sqe.cdw0 as u8, sqe.nsid, sqe.cdw10, sqe.cdw12);
            return Err(if self.qid != 0 && sqe.cdw0 as u8 == NVM_WRITE { EROFS } else { EPERM });
        }
        let cid = self.next_cid;
        self.next_cid = self.next_cid.wrapping_add(1).max(1);
        sqe.cdw0 = (sqe.cdw0 & 0x0000_ffff) | ((cid as u32) << 16);
        let idx = self.sq_tail as usize;
        unsafe {
            let slot = (self.sq_va as *mut Sqe).add(idx);
            core::ptr::write_volatile(slot, sqe);
        }
        self.sq_tail = (self.sq_tail + 1) % self.depth;
        Ok(cid)
    }

    #[inline]
    fn ring_sq(&self) {
        fence(Ordering::Release);
        unsafe { core::ptr::write_volatile(self.sq_db as *mut u32, self.sq_tail as u32) };
    }

    /// The only path to the drive: refuses what `policy::allowed` does not permit.
    fn submit(&mut self, sqe: Sqe) -> KResult<u16> {
        let cid = self.stage(sqe)?;
        self.ring_sq();
        Ok(cid)
    }

    #[inline]
    fn peek_cqe(&self) -> Option<Cqe> {
        let cqe = unsafe { core::ptr::read_volatile((self.cq_va as *const Cqe).add(self.cq_head as usize)) };
        if (cqe.status & 1) == self.phase {
            fence(Ordering::Acquire);
            Some(cqe)
        } else {
            None
        }
    }

    #[inline]
    fn pop_cqe_no_db(&mut self) -> Option<Cqe> {
        let cqe = self.peek_cqe()?;
        self.cq_head += 1;
        if self.cq_head >= self.depth {
            self.cq_head = 0;
            self.phase ^= 1;
        }
        Some(cqe)
    }

    #[inline]
    fn ring_cq(&self) {
        unsafe { core::ptr::write_volatile(self.cq_db as *mut u32, self.cq_head as u32) };
    }

    #[inline]
    fn pop_cqe(&mut self) -> Option<Cqe> {
        let cqe = self.pop_cqe_no_db()?;
        self.ring_cq();
        Some(cqe)
    }

    fn poll_complete(&mut self, cid: u16, timeout_ms: u64) -> KResult<Cqe> {
        let deadline = crate::time::now() + timeout_ms * 1_000_000;
        loop {
            if let Some(cqe) = self.pop_cqe() {
                if cqe.cid == cid {
                    let sc = (cqe.status >> 1) & 0x7fff;
                    return if sc == 0 { Ok(cqe) } else { Err(EIO) };
                }
            }
            if crate::time::now() >= deadline {
                return Err(ETIMEDOUT);
            }
            core::hint::spin_loop();
        }
    }

    /// Like `poll_complete`, but yields the CPU after 1 ms of spinning when
    /// called in sleepable process context (e.g. sysfs SMART reads).
    fn poll_complete_yielding(&mut self, cid: u16, timeout_ms: u64) -> KResult<Cqe> {
        let start = crate::time::now();
        let deadline = start.saturating_add(timeout_ms * 1_000_000);
        let spin_until = start.saturating_add(1_000_000);
        loop {
            if let Some(cqe) = self.pop_cqe() {
                if cqe.cid == cid {
                    let sc = (cqe.status >> 1) & 0x7fff;
                    return if sc == 0 { Ok(cqe) } else { Err(EIO) };
                }
            }
            let now = crate::time::now();
            if now >= deadline {
                return Err(ETIMEDOUT);
            }
            if now >= spin_until && crate::arch::cpu::irqs_enabled() && crate::task::kthread::ready() {
                crate::task::sched::schedule();
            } else {
                core::hint::spin_loop();
            }
        }
    }
}

struct IoQueue {
    ring: QueueRing,
    dma_pa: u64,
    dma_va: u64,
    prp_pa: u64,
    prp_va: u64,
    /// A command owns the queue and its DMA buffer (even while its submitter sleeps).
    busy: bool,
    cid: u16,
    done: Option<Cqe>,
    /// A command timed out and may still DMA into the buffer: the queue is never used again.
    dead: bool,
}

impl IoQueue {
    fn new(qid: u16, depth: u16, bar_va: u64, db_stride: usize) -> Option<Self> {
        let ring = QueueRing::new(qid, depth, bar_va, db_stride)?;
        let dma_pfn = frame::alloc_pages(DMA_ORDER)?;
        let prp_pfn = frame::alloc_pages(PRP_POOL_ORDER)?;
        frame::zero_pages(prp_pfn, 1 << PRP_POOL_ORDER);
        let dma_pa = (dma_pfn as u64) << 12;
        let prp_pa = (prp_pfn as u64) << 12;
        Some(Self {
            ring,
            dma_pa,
            dma_va: p2v(dma_pa),
            prp_pa,
            prp_va: p2v(prp_pa),
            busy: false,
            cid: 0,
            done: None,
            dead: false,
        })
    }

    /// Takes completions off the ring; the owner's lands in `done`.
    fn reap(&mut self) {
        while let Some(c) = self.ring.pop_cqe() {
            if self.busy && c.cid == self.cid { self.done = Some(c) }
        }
    }

    /// Build PRP1/PRP2 (using `prp_va` list for transfers > 2 pages).
    fn setup_prp(&self, sqe: &mut Sqe, bytes: usize) {
        let pages = bytes.div_ceil(4096);
        if pages == 0 { return }
        sqe.prp1 = self.dma_pa;
        if pages <= 1 {
            sqe.prp2 = 0;
        } else if pages == 2 {
            sqe.prp2 = self.dma_pa + 4096;
        } else {
            let list = unsafe { core::slice::from_raw_parts_mut(self.prp_va as *mut u64, pages - 1) };
            for i in 0..(pages - 1) {
                list[i] = self.dma_pa + ((i + 1) as u64) * 4096;
            }
            sqe.prp2 = self.prp_pa;
        }
    }

    /// Build PRP1/PRP2 for a physically contiguous DMA buffer at `phys` using PRP slot `slot`.
    fn setup_prp_phys_slot(&self, slot: usize, sqe: &mut Sqe, phys: u64, bytes: usize) {
        let pages = bytes.div_ceil(4096);
        if pages == 0 { return }
        sqe.prp1 = phys;
        if pages <= 1 {
            sqe.prp2 = 0;
        } else if pages == 2 {
            sqe.prp2 = phys + 4096;
        } else {
            let off = (slot * PRP_SLOT_STRIDE) as u64;
            let list = unsafe { core::slice::from_raw_parts_mut((self.prp_va + off) as *mut u64, pages - 1) };
            for i in 0..(pages - 1) {
                list[i] = phys + ((i + 1) as u64) * 4096;
            }
            sqe.prp2 = self.prp_pa + off;
        }
    }

    /// Build PRP1/PRP2 for a physically contiguous DMA buffer at `phys` (`bytes <= MAX_DMA_BYTES`).
    fn setup_prp_phys(&self, sqe: &mut Sqe, phys: u64, bytes: usize) {
        self.setup_prp_phys_slot(0, sqe, phys, bytes);
    }

    /// Build PRP1/PRP2 scatter-gather list directly from caller physical page frames (zero-copy DMA).
    fn setup_prp_pages(&self, sqe: &mut Sqe, pfns: &[usize]) {
        let pages = pfns.len();
        if pages == 0 { return }
        sqe.prp1 = (pfns[0] as u64) << 12;
        if pages == 1 {
            sqe.prp2 = 0;
        } else if pages == 2 {
            sqe.prp2 = (pfns[1] as u64) << 12;
        } else {
            let list = unsafe { core::slice::from_raw_parts_mut(self.prp_va as *mut u64, pages - 1) };
            for i in 0..(pages - 1) {
                list[i] = (pfns[i + 1] as u64) << 12;
            }
            sqe.prp2 = self.prp_pa;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct SmartTemps {
    valid: bool,
    composite_mc: i32,
    sensors_mc: [Option<i32>; 8],
}

struct AdminState {
    ring: QueueRing,
    dma_pfn: usize,
    last_ns: u64,
    cached: SmartTemps,
}

fn kelvin_to_mc(k: u16) -> i32 {
    (k as i32) * 1000 - 273_150
}

struct NvmeCtrl {
    name: String,
    pci_name: String,
    bar_va: u64,
    admin: SleepMutex<AdminState>,
    wctemp_mc: i32,
    cctemp_mc: i32,
    io_queues: Vec<CachePadded<RawSpinLock<IoQueue>>>,
    waiters: Vec<WaitQueue>,
    has_irq: bool,
    max_transfer: usize,
    /// Normal-shutdown completion budget (RTD3 entry latency), ms.
    shutdown_ms: u64,
    fence: SpinLock<Option<WriteFence>>,
}

/// Sleep on `wq` until `cond` holds or `deadline` passes. Block I/O is not
/// interruptible: with a signal pending every sleep returns at once, so poll
/// (yielding the CPU) until the deadline instead.
fn wait_io<R>(wq: &WaitQueue, deadline: u64, mut cond: impl FnMut() -> Option<R>) -> Option<R> {
    match wait_until(&[wq], Some(deadline), &mut cond) {
        Ok(r) => Some(r),
        Err(_) => loop {
            if let Some(r) = cond() { break Some(r) }
            if crate::time::now() >= deadline { break None }
            crate::task::sched::schedule();
        },
    }
}

impl NvmeCtrl {
    /// One command on I/O queue `qidx`, with `out` copied to the DMA buffer before
    /// and `inp` filled from it after.
    fn run(&self, qidx: usize, mut sqe: Sqe, out: Option<&[u8]>, inp: Option<&mut [u8]>) -> KResult<Cqe> {
        let wq = &self.waiters[qidx];
        let lock = || self.io_queues[qidx].0.lock();
        let can_sleep = self.has_irq && gdt::percpu().current != 0 && crate::arch::cpu::irqs_enabled();
        let deadline = crate::time::now() + IO_TIMEOUT_NS;

        // 1. Own the queue.
        let mut q = loop {
            let q = lock();
            if q.dead { return Err(EIO) }
            if !q.busy { break q }
            drop(q);
            if can_sleep {
                wait_io(wq, deadline, || { let q = lock(); (!q.busy || q.dead).then_some(()) }).ok_or(ETIMEDOUT)?;
            } else if crate::time::now() >= deadline {
                return Err(ETIMEDOUT);
            } else {
                core::hint::spin_loop();
            }
        };
        let bytes = out.map(|b| b.len()).or(inp.as_ref().map(|b| b.len())).unwrap_or(0);
        if bytes > DMA_BYTES { return Err(EINVAL) }
        if let Some(src) = out {
            unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), q.dma_va as *mut u8, bytes) };
        }
        q.setup_prp(&mut sqe, bytes);
        let cid = q.ring.submit(sqe)?;
        (q.busy, q.cid, q.done) = (true, cid, None);

        // 2. Wait for it: a short spin, then sleep (the IRQ wakes `wq`) or keep polling.
        let spin_until = crate::time::now() + 50_000;
        while q.done.is_none() && crate::time::now() < spin_until { q.reap(); core::hint::spin_loop() }
        if q.done.is_none() {
            if can_sleep {
                drop(q);
                let _ = wait_io(wq, deadline, || { let mut q = lock(); q.reap(); q.done.map(|_| ()) });
                q = lock();
            } else {
                while q.done.is_none() && crate::time::now() < deadline { q.reap(); core::hint::spin_loop() }
            }
        }
        let Some(cqe) = q.done.take() else {
            let raw_cqe = unsafe { core::ptr::read_volatile((q.ring.cq_va as *const Cqe).add(q.ring.cq_head as usize)) };
            let csts = r32(self.bar_va, REG_CSTS);
            crate::println!("{}: I/O queue {} timed out (op={:#x} cid={} sq_tail={} cq_head={} phase={} cqe_cid={} cqe_st={:#x} csts={:#x}); retired",
                self.name, qidx + 1, sqe.cdw0 as u8, cid, q.ring.sq_tail, q.ring.cq_head, q.ring.phase, raw_cqe.cid, raw_cqe.status, csts);
            q.dead = true;
            drop(q);
            wq.wake_all();
            return Err(ETIMEDOUT);
        };
        let ok = (cqe.status >> 1) & 0x7fff == 0;
        if let (true, Some(dst)) = (ok, inp) {
            unsafe { core::ptr::copy_nonoverlapping(q.dma_va as *const u8, dst.as_mut_ptr(), bytes) };
        }
        q.busy = false;
        drop(q);
        wq.wake_all();
        if ok { Ok(cqe) } else {
            crate::println!("nvme: I/O error op={:#x} lba={:#x} nlb={} sc={:#x}", sqe.cdw0 as u8, ((sqe.cdw11 as u64) << 32) | sqe.cdw10 as u64, sqe.cdw12 & 0xffff, (cqe.status >> 1) & 0x7fff);
            Err(EIO)
        }
    }

    /// Zero-bounce command on I/O queue `qidx` targeting physically contiguous RAM at `phys`.
    fn run_phys_dma(&self, qidx: usize, mut sqe: Sqe, phys: u64, bytes: usize) -> KResult<Cqe> {
        let wq = &self.waiters[qidx];
        let lock = || self.io_queues[qidx].0.lock();
        let can_sleep = self.has_irq && gdt::percpu().current != 0 && crate::arch::cpu::irqs_enabled();
        let deadline = crate::time::now() + IO_TIMEOUT_NS;

        let mut q = loop {
            let q = lock();
            if q.dead { return Err(EIO) }
            if !q.busy { break q }
            drop(q);
            if can_sleep {
                wait_io(wq, deadline, || { let q = lock(); (!q.busy || q.dead).then_some(()) }).ok_or(ETIMEDOUT)?;
            } else if crate::time::now() >= deadline {
                return Err(ETIMEDOUT);
            } else {
                core::hint::spin_loop();
            }
        };
        if bytes == 0 || bytes > MAX_DMA_BYTES { return Err(EINVAL) }
        q.setup_prp_phys(&mut sqe, phys, bytes);
        let cid = q.ring.submit(sqe)?;
        (q.busy, q.cid, q.done) = (true, cid, None);

        let spin_until = crate::time::now() + 50_000;
        while q.done.is_none() && crate::time::now() < spin_until { q.reap(); core::hint::spin_loop() }
        if q.done.is_none() {
            if can_sleep {
                drop(q);
                let _ = wait_io(wq, deadline, || { let mut q = lock(); q.reap(); q.done.map(|_| ()) });
                q = lock();
            } else {
                while q.done.is_none() && crate::time::now() < deadline { q.reap(); core::hint::spin_loop() }
            }
        }
        let Some(cqe) = q.done.take() else {
            q.dead = true;
            drop(q);
            wq.wake_all();
            return Err(ETIMEDOUT);
        };
        let ok = (cqe.status >> 1) & 0x7fff == 0;
        q.busy = false;
        drop(q);
        wq.wake_all();
        if ok { Ok(cqe) } else {
            crate::println!("nvme: phys DMA error op={:#x} lba={:#x} nlb={} sc={:#x}", sqe.cdw0 as u8, ((sqe.cdw11 as u64) << 32) | sqe.cdw10 as u64, sqe.cdw12 & 0xffff, (cqe.status >> 1) & 0x7fff);
            Err(EIO)
        }
    }

    /// Pipelined multi-command zero-bounce submission on I/O queue `qidx`:
    /// stages up to `MAX_BATCH_CMDS` (32) SQEs with a single SQ doorbell write,
    /// then reaps all completions in one CQ doorbell pass.
    fn run_phys_batch(&self, qidx: usize, cmds: &[(Sqe, u64, usize)]) -> KResult<()> {
        if cmds.is_empty() { return Ok(()); }
        let wq = &self.waiters[qidx];
        let lock = || self.io_queues[qidx].0.lock();
        let can_sleep = self.has_irq && gdt::percpu().current != 0 && crate::arch::cpu::irqs_enabled();
        let deadline = crate::time::now() + IO_TIMEOUT_NS;

        let mut q = loop {
            let q = lock();
            if q.dead { return Err(EIO) }
            if !q.busy { break q }
            drop(q);
            if can_sleep {
                wait_io(wq, deadline, || { let q = lock(); (!q.busy || q.dead).then_some(()) }).ok_or(ETIMEDOUT)?;
            } else if crate::time::now() >= deadline {
                return Err(ETIMEDOUT);
            } else {
                core::hint::spin_loop();
            }
        };
        q.busy = true;
        let max_per_batch = MAX_BATCH_CMDS.min(q.ring.depth as usize - 1);
        let mut first_err: Option<Errno> = None;
        let mut off = 0usize;

        while off < cmds.len() && first_err.is_none() {
            let take = (cmds.len() - off).min(max_per_batch);
            let mut staged = 0usize;
            for i in 0..take {
                let (mut sqe, phys, bytes) = cmds[off + i];
                if bytes == 0 || bytes > MAX_DMA_BYTES {
                    first_err = Some(EINVAL);
                    break;
                }
                q.setup_prp_phys_slot(i, &mut sqe, phys, bytes);
                match q.ring.stage(sqe) {
                    Ok(_) => staged += 1,
                    Err(e) => {
                        first_err = Some(e);
                        break;
                    }
                }
            }
            if staged == 0 {
                break;
            }
            q.ring.ring_sq();
            let mut completed = 0usize;
            let spin_until = crate::time::now() + 200_000;
            let mut reap_all = |q: &mut IoQueue| -> usize {
                let mut got = 0usize;
                while let Some(cqe) = q.ring.pop_cqe_no_db() {
                    got += 1;
                    if (cqe.status >> 1) & 0x7fff != 0 && first_err.is_none() {
                        first_err = Some(EIO);
                    }
                }
                if got > 0 {
                    q.ring.ring_cq();
                }
                got
            };
            while completed < staged && crate::time::now() < spin_until {
                let got = reap_all(&mut q);
                if got > 0 {
                    completed += got;
                } else {
                    core::hint::spin_loop();
                }
            }
            while completed < staged {
                let got = reap_all(&mut q);
                if got > 0 {
                    completed += got;
                    continue;
                }
                if crate::time::now() >= deadline {
                    q.dead = true;
                    drop(q);
                    wq.wake_all();
                    return Err(ETIMEDOUT);
                }
                if can_sleep {
                    drop(q);
                    let _ = wait_io(wq, deadline, || {
                        let q = lock();
                        q.ring.peek_cqe().map(|_| ())
                    });
                    q = lock();
                } else {
                    core::hint::spin_loop();
                }
            }
            off += staged;
        }
        q.busy = false;
        drop(q);
        wq.wake_all();
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Zero-bounce scatter-gather command on I/O queue `qidx` directly targeting `pfns`.
    fn run_pages_dma(&self, qidx: usize, mut sqe: Sqe, pfns: &[usize]) -> KResult<Cqe> {
        let wq = &self.waiters[qidx];
        let lock = || self.io_queues[qidx].0.lock();
        let can_sleep = self.has_irq && gdt::percpu().current != 0 && crate::arch::cpu::irqs_enabled();
        let deadline = crate::time::now() + IO_TIMEOUT_NS;

        let mut q = loop {
            let q = lock();
            if q.dead { return Err(EIO) }
            if !q.busy { break q }
            drop(q);
            if can_sleep {
                wait_io(wq, deadline, || { let q = lock(); (!q.busy || q.dead).then_some(()) }).ok_or(ETIMEDOUT)?;
            } else if crate::time::now() >= deadline {
                return Err(ETIMEDOUT);
            } else {
                core::hint::spin_loop();
            }
        };
        if pfns.is_empty() || pfns.len() * 4096 > MAX_DMA_BYTES { return Err(EINVAL) }
        q.setup_prp_pages(&mut sqe, pfns);
        let cid = q.ring.submit(sqe)?;
        (q.busy, q.cid, q.done) = (true, cid, None);

        let spin_until = crate::time::now() + 50_000;
        while q.done.is_none() && crate::time::now() < spin_until { q.reap(); core::hint::spin_loop() }
        if q.done.is_none() {
            if can_sleep {
                drop(q);
                let _ = wait_io(wq, deadline, || { let mut q = lock(); q.reap(); q.done.map(|_| ()) });
                q = lock();
            } else {
                while q.done.is_none() && crate::time::now() < deadline { q.reap(); core::hint::spin_loop() }
            }
        }
        let Some(cqe) = q.done.take() else {
            q.dead = true;
            drop(q);
            wq.wake_all();
            return Err(ETIMEDOUT);
        };
        let ok = (cqe.status >> 1) & 0x7fff == 0;
        q.busy = false;
        drop(q);
        wq.wake_all();
        if ok { Ok(cqe) } else {
            crate::println!("nvme: DMA I/O error op={:#x} lba={:#x} nlb={} sc={:#x}", sqe.cdw0 as u8, ((sqe.cdw11 as u64) << 32) | sqe.cdw10 as u64, sqe.cdw12 & 0xffff, (cqe.status >> 1) & 0x7fff);
            Err(EIO)
        }
    }

    fn flush(&self, nsid: u32) -> KResult<()> {
        let qidx = gdt::cpu_id_safe() as usize % self.io_queues.len();
        self.run(qidx, Sqe { cdw0: NVM_FLUSH as u32, nsid, ..Default::default() }, None, None).map(|_| ())
    }

    /// NVMe normal shutdown (CC.SHN = 01b): the drive commits its volatile cache.
    fn shutdown(&self) {
        w32(self.bar_va, REG_CC, (r32(self.bar_va, REG_CC) & !(3 << 14)) | (1 << 14));
        let deadline = crate::time::now() + self.shutdown_ms * 1_000_000;
        while (r32(self.bar_va, REG_CSTS) >> 2) & 3 != 2 {
            if crate::time::now() >= deadline {
                crate::println!("{}: shutdown not acknowledged within {} ms", self.name, self.shutdown_ms);
                return;
            }
            core::hint::spin_loop();
        }
        crate::println!("{}: shutdown complete", self.name);
    }
}

static CTRLS: SpinLock<Vec<Arc<NvmeCtrl>>> = SpinLock::new(Vec::new());

fn nvme_irq() {
    let ctrls = CTRLS.lock();
    for ctrl in ctrls.iter() {
        for wq in ctrl.waiters.iter() {
            wq.wake_all();
        }
    }
}

struct NvmeNamespace {
    ctrl: Arc<NvmeCtrl>,
    nsid: u32,
    block_size: u32,
    num_blocks: u64,
    model: String,
}

impl NvmeNamespace {
    fn do_io(&self, opcode: u8, lba: u64, out: Option<&[u8]>, mut inp: Option<&mut [u8]>, fua: bool) -> KResult<()> {
        let bs = self.block_size as usize;
        let len = out.map_or_else(|| inp.as_ref().map_or(0, |b| b.len()), |b| b.len());
        if len == 0 || len % bs != 0 { return Err(EINVAL) }
        let max_blks = (self.ctrl.max_transfer.min(DMA_BYTES) / bs).max(1);
        let qidx = gdt::cpu_id_safe() as usize % self.ctrl.io_queues.len();
        let fua_bit = if fua { 1u32 << 30 } else { 0 };
        let mut off = 0usize;
        while off < len {
            let nblks = ((len - off) / bs).min(max_blks);
            let (bytes, cur) = (nblks * bs, lba + (off / bs) as u64);
            let sqe = Sqe { cdw0: opcode as u32, nsid: self.nsid, cdw10: cur as u32, cdw11: (cur >> 32) as u32, cdw12: (nblks as u32 - 1) | fua_bit, ..Default::default() };
            let chunk_out = out.map(|b| &b[off..off + bytes]);
            let chunk_in = inp.as_mut().map(|b| &mut b[off..off + bytes]);
            self.ctrl.run(qidx, sqe, chunk_out, chunk_in)?;
            off += bytes;
        }
        Ok(())
    }
}

impl BlockDevice for NvmeNamespace {
    fn name(&self) -> &str { &self.model }
    fn block_size(&self) -> u32 { self.block_size }
    fn num_blocks(&self) -> u64 { self.num_blocks }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::NvmeRead);
        self.do_io(NVM_READ, lba, None, Some(buf), false)
    }
    /// Refused in `QueueRing::submit` outside the write grant.
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::NvmeWrite);
        self.do_io(NVM_WRITE, lba, Some(buf), None, false)
    }
    /// Write with NVMe FUA (Force Unit Access, CDW12 bit 30 — permitted by `policy`).
    fn write_blocks_fua(&self, lba: u64, buf: &[u8]) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::NvmeWrite);
        self.do_io(NVM_WRITE, lba, Some(buf), None, true)
    }
    fn read_pages_dma(&self, lba: u64, pfns: &[usize]) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::NvmeRead);
        if pfns.is_empty() { return Ok(()); }
        let bs = self.block_size as usize;
        if bs == 0 || 4096 % bs != 0 { return Err(EINVAL); }
        let spb = (4096 / bs) as u64;
        let max_pages = (self.ctrl.max_transfer.min(MAX_DMA_BYTES) / 4096).max(1);
        let qidx = gdt::cpu_id_safe() as usize % self.ctrl.io_queues.len();
        let mut off = 0usize;
        while off < pfns.len() {
            let take = (pfns.len() - off).min(max_pages);
            let nblks = (take as u64) * spb;
            let cur = lba + (off as u64) * spb;
            let sqe = Sqe { cdw0: NVM_READ as u32, nsid: self.nsid, cdw10: cur as u32, cdw11: (cur >> 32) as u32, cdw12: nblks as u32 - 1, ..Default::default() };
            self.ctrl.run_pages_dma(qidx, sqe, &pfns[off..off + take])?;
            off += take;
        }
        Ok(())
    }
    fn write_phys_dma(&self, lba: u64, phys: u64, len: usize, fua: bool) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::NvmeWrite);
        let bs = self.block_size as usize;
        if len == 0 || bs == 0 || len % bs != 0 || (phys & 4095) != 0 { return Err(EINVAL); }
        let max_bytes = self.ctrl.max_transfer.min(MAX_DMA_BYTES) & !4095;
        let fua_bit = if fua { 1u32 << 30 } else { 0 };
        let qidx = gdt::cpu_id_safe() as usize % self.ctrl.io_queues.len();
        let mut off = 0usize;
        while off < len {
            let chunk = (len - off).min(max_bytes);
            let nblks = (chunk / bs) as u32;
            let cur = lba + (off / bs) as u64;
            let sqe = Sqe { cdw0: NVM_WRITE as u32, nsid: self.nsid, cdw10: cur as u32, cdw11: (cur >> 32) as u32, cdw12: (nblks - 1) | fua_bit, ..Default::default() };
            self.ctrl.run_phys_dma(qidx, sqe, phys + off as u64, chunk)?;
            off += chunk;
        }
        Ok(())
    }
    fn write_phys_batch(&self, items: &[(u64, u64, usize)], fua: bool) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::NvmeWrite);
        if items.is_empty() { return Ok(()); }
        let bs = self.block_size as usize;
        if bs == 0 { return Err(EINVAL); }
        let max_bytes = self.ctrl.max_transfer.min(MAX_DMA_BYTES) & !4095;
        if max_bytes == 0 { return Err(EINVAL); }
        let fua_bit = if fua { 1u32 << 30 } else { 0 };
        let qidx = gdt::cpu_id_safe() as usize % self.ctrl.io_queues.len();
        let mut cmds: Vec<(Sqe, u64, usize)> = Vec::with_capacity(items.len());
        for &(lba, phys, len) in items {
            if len == 0 { continue; }
            if len % bs != 0 || (phys & 4095) != 0 { return Err(EINVAL); }
            let mut off = 0usize;
            while off < len {
                let chunk = (len - off).min(max_bytes);
                let nblks = (chunk / bs) as u32;
                let cur = lba + (off / bs) as u64;
                let sqe = Sqe {
                    cdw0: NVM_WRITE as u32,
                    nsid: self.nsid,
                    cdw10: cur as u32,
                    cdw11: (cur >> 32) as u32,
                    cdw12: (nblks - 1) | fua_bit,
                    ..Default::default()
                };
                cmds.push((sqe, phys + off as u64, chunk));
                off += chunk;
            }
        }
        self.ctrl.run_phys_batch(qidx, &cmds)
    }
    fn flush(&self) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::NvmeFlush);
        if self.ctrl.fence.lock().is_some() {
            self.ctrl.flush(self.nsid)
        } else {
            Ok(())
        }
    }
    fn writable(&self, lba: u64, count: u64) -> bool {
        count != 0 && self.ctrl.fence.lock().is_some_and(|f| f.allows(self.nsid, lba, count - 1))
    }
}

#[inline]
fn r32(base: u64, off: usize) -> u32 { unsafe { core::ptr::read_volatile((base + off as u64) as *const u32) } }
#[inline]
fn w32(base: u64, off: usize, v: u32) { unsafe { core::ptr::write_volatile((base + off as u64) as *mut u32, v) } }
#[inline]
fn r64(base: u64, off: usize) -> u64 { unsafe { core::ptr::read_volatile((base + off as u64) as *const u64) } }
#[inline]
fn w64(base: u64, off: usize, v: u64) { unsafe { core::ptr::write_volatile((base + off as u64) as *mut u64, v) } }

fn wait_rdy(bar_va: u64, want: bool, timeout_ms: u64) -> bool {
    let deadline = crate::time::now() + timeout_ms * 1_000_000;
    while crate::time::now() < deadline {
        let csts = r32(bar_va, REG_CSTS);
        if (csts & 2) != 0 { return false; } // CFS fatal status
        if ((csts & 1) != 0) == want { return true; }
        core::hint::spin_loop();
    }
    false
}

/// An admin command, polled to completion.
fn admin_cmd(admin: &mut QueueRing, sqe: Sqe) -> KResult<Cqe> {
    let cid = admin.submit(sqe)?;
    admin.poll_complete(cid, 2000)
}

fn init_one(ctrl_idx: usize, pci: &crate::pci::Dev) {
    if !pci.bars[0].mmio || pci.bars[0].addr == 0 { return; }
    pci.enable();
    let bar_va = pci.map_bar(0, 0, pci.bars[0].size.max(0x4000).min(0x10000));

    let cap = r64(bar_va, REG_CAP);
    let mqes = ((cap & 0xffff) + 1) as usize;
    let dstrd = ((cap >> 32) & 0xf) as usize;
    let db_stride = 4usize << dstrd;
    let to_ms = (((cap >> 24) & 0xff) as u64).max(1) * 500;
    if mqes < 16 { return; }

    // Disable controller before configuring Admin queues
    w32(bar_va, REG_CC, r32(bar_va, REG_CC) & !1);
    if !wait_rdy(bar_va, false, to_ms) {
        crate::println!("nvme{}: timeout waiting for CSTS.RDY=0", ctrl_idx);
        return;
    }

    let Some(mut admin) = QueueRing::new(0, ADMIN_DEPTH as u16, bar_va, db_stride) else { return };
    let aqa = (((ADMIN_DEPTH - 1) as u32) << 16) | ((ADMIN_DEPTH - 1) as u32);
    w32(bar_va, REG_AQA, aqa);
    w64(bar_va, REG_ASQ, admin.sq_pa);
    w64(bar_va, REG_ACQ, admin.cq_pa);
    // CC: IOCQES=4 (16B), IOSQES=6 (64B), MPS=0 (4KiB), CSS=0 (NVM), EN=1
    w32(bar_va, REG_CC, (4 << 20) | (6 << 16) | 1);
    if !wait_rdy(bar_va, true, to_ms) {
        crate::println!("nvme{}: timeout waiting for CSTS.RDY=1", ctrl_idx);
        return;
    }

    // Scratch page for Identify Controller & Identify Namespace
    let Some(id_pfn) = frame::alloc_zeroed() else { return };
    let id_pa = (id_pfn as u64) << 12;
    let id_buf = unsafe { core::slice::from_raw_parts(p2v(id_pa) as *const u8, 4096) };

    // 1. Identify Controller (CNS=1)
    if admin_cmd(&mut admin, Sqe { cdw0: ADM_IDENTIFY as u32, prp1: id_pa, cdw10: 1, ..Default::default() }).is_err() {
        crate::println!("nvme{}: Identify Controller failed", ctrl_idx);
        frame::free_pages(id_pfn, 0);
        return;
    }
    let serial = String::from(core::str::from_utf8(&id_buf[4..24]).unwrap_or("").trim());
    let rtd3e_us = id_buf.get(88..92).and_then(|s| s.try_into().ok()).map(u32::from_le_bytes).unwrap_or(0) as u64;
    let model = core::str::from_utf8(&id_buf[24..64]).unwrap_or("NVMe").trim();
    let model_str = if model.is_empty() { format!("NVMe-{}", ctrl_idx) } else { String::from(model) };
    let mdts = id_buf[77];
    let max_transfer = if mdts == 0 { MAX_DMA_BYTES } else { (4096usize << (mdts.min(10) as usize)).min(MAX_DMA_BYTES) };
    // NVMe Identify Controller bytes 266..268 (WCTEMP) and 268..270 (CCTEMP) in Kelvin
    let wctemp_k = id_buf.get(266..268).and_then(|s| s.try_into().ok()).map(u16::from_le_bytes).unwrap_or(0);
    let cctemp_k = id_buf.get(268..270).and_then(|s| s.try_into().ok()).map(u16::from_le_bytes).unwrap_or(0);
    let wctemp_mc = if wctemp_k >= 200 { kelvin_to_mc(wctemp_k) } else { 80_000 };
    let cctemp_mc = if cctemp_k >= 200 { kelvin_to_mc(cctemp_k) } else { 85_000 };

    // 2. Identify Namespace 1 (CNS=0, NSID=1)
    if admin_cmd(&mut admin, Sqe { cdw0: ADM_IDENTIFY as u32, nsid: 1, prp1: id_pa, cdw10: 0, ..Default::default() }).is_err() {
        crate::println!("nvme{}: Identify Namespace 1 failed", ctrl_idx);
        frame::free_pages(id_pfn, 0);
        return;
    }
    let nsze = id_buf.get(0..8).and_then(|s| s.try_into().ok()).map(u64::from_le_bytes).unwrap_or(0);
    let flbas = (id_buf[26] & 0x0f) as usize;
    let lbaf_off = 128 + flbas * 4;
    let lbaf = id_buf.get(lbaf_off..lbaf_off + 4).and_then(|s| s.try_into().ok()).map(u32::from_le_bytes).unwrap_or(0);
    let lbads = ((lbaf >> 16) & 0xff) as u32;
    let block_size = 1u32 << lbads.clamp(9, 12);

    if nsze == 0 {
        crate::println!("nvme{}: namespace 1 empty", ctrl_idx);
        frame::free_pages(id_pfn, 0);
        return;
    }

    // 3. Enable MSI-X or MSI for I/O completions
    let mut has_irq = false;
    if let Some(vec) = crate::irq::alloc_msi(nvme_irq) {
        if pci.enable_msix(&[vec]) || pci.enable_msi(vec) {
            has_irq = true;
        }
    }

    // 4. Request per-CPU I/O queues via Set Features (0x07 Number of Queues)
    let want_q = (smp::online_cpus() as usize).clamp(1, MAX_IO_QUEUES);
    let q_req = ((want_q as u32 - 1) << 16) | (want_q as u32 - 1);
    let mut num_q = want_q;
    if let Ok(cqe) = admin_cmd(&mut admin, Sqe { cdw0: ADM_SET_FEATURES as u32, cdw10: FID_NUM_QUEUES, cdw11: q_req, ..Default::default() }) {
        let nsqr = ((cqe.result & 0xffff) + 1) as usize;
        let ncqr = (((cqe.result >> 16) & 0xffff) + 1) as usize;
        num_q = want_q.min(nsqr).min(ncqr).max(1);
    }

    // 5. Create I/O CQ + SQ pairs (qid 1..=num_q)
    let io_depth = IO_DEPTH.min(mqes).max(16) as u16;
    let mut io_queues = Vec::with_capacity(num_q);
    let mut waiters = Vec::with_capacity(num_q);
    for i in 0..num_q {
        let qid = (i + 1) as u16;
        let Some(iq) = IoQueue::new(qid, io_depth, bar_va, db_stride) else { break };
        let ien = if has_irq { 1u32 << 1 } else { 0 };
        let cq_cdw10 = (((io_depth - 1) as u32) << 16) | (qid as u32);
        let cq_cdw11 = (0u32 << 16) | ien | 1; // IV=0, IEN, PC=1
        if admin_cmd(&mut admin, Sqe { cdw0: ADM_CREATE_IOCQ as u32, prp1: iq.ring.cq_pa, cdw10: cq_cdw10, cdw11: cq_cdw11, ..Default::default() }).is_err() { break }

        let sq_cdw10 = (((io_depth - 1) as u32) << 16) | (qid as u32);
        let sq_cdw11 = ((qid as u32) << 16) | 1; // CQID=qid, PC=1
        if admin_cmd(&mut admin, Sqe { cdw0: ADM_CREATE_IOSQ as u32, prp1: iq.ring.sq_pa, cdw10: sq_cdw10, cdw11: sq_cdw11, ..Default::default() }).is_err() { break }

        io_queues.push(CachePadded::new(RawSpinLock::new(iq)));
        waiters.push(WaitQueue::new());
    }
    if io_queues.is_empty() {
        crate::println!("nvme{}: failed to create I/O queues", ctrl_idx);
        frame::free_pages(id_pfn, 0);
        return;
    }

    let nq = io_queues.len();
    let shutdown_ms = (rtd3e_us / 1000).clamp(1000, 30_000);
    let name = format!("nvme{}", ctrl_idx);
    let admin_state = SleepMutex::new(AdminState {
        ring: admin,
        dma_pfn: id_pfn,
        last_ns: 0,
        cached: SmartTemps::default(),
    });
    let ctrl = Arc::new(NvmeCtrl {
        name,
        pci_name: pci.name(),
        bar_va,
        admin: admin_state,
        wctemp_mc,
        cctemp_mc,
        io_queues,
        waiters,
        has_irq,
        max_transfer,
        shutdown_ms,
        fence: SpinLock::new(None),
    });
    CTRLS.lock().push(ctrl.clone());

    crate::println!(
        "nvme{}: {} '{}' ({} I/O queue(s), irq={}, max_io={} KiB)",
        ctrl_idx, pci.name(), model_str, nq, has_irq, max_transfer / 1024
    );

    let ns = Arc::new(NvmeNamespace {
        ctrl: ctrl.clone(),
        nsid: 1,
        block_size,
        num_blocks: nsze,
        model: model_str,
    });
    let dev_name = format!("nvme{}n1", ctrl_idx);

    // Writes: only what the command line grants, by identity (see `policy`).
    let g = grants(crate::cmdline());
    let fence = if g.serials.iter().any(|s| *s == serial) {
        crate::println!("nvme{}: serial {} granted: {} writable", ctrl_idx, serial, dev_name);
        Some(WriteFence { nsid: 1, first: 0, last: nsze - 1 })
    } else if g.partuuids.is_empty() {
        None
    } else {
        let mut read = |lba: u64, buf: &mut [u8]| ns.read_blocks(lba, buf).is_ok();
        match partition_fence(1, block_size as usize, nsze, &g.partuuids, &mut read) {
            Ok((f, guid)) => {
                crate::println!("nvme{}: PARTUUID={} granted: LBA {}..={} ({} MiB) writable, the rest of {} read-only",
                    ctrl_idx, guid, f.first, f.last, (f.last - f.first + 1) * block_size as u64 >> 20, dev_name);
                Some(f)
            }
            Err(why) => { crate::println!("nvme{}: no write grant ({})", ctrl_idx, why); None }
        }
    };
    if fence.is_none() { crate::println!("nvme{}: {} is read-only", ctrl_idx, dev_name) }
    *ctrl.fence.lock() = fence;
    for q in ctrl.io_queues.iter() { q.0.lock().ring.fence = fence }
    blk::register_named(&dev_name, 259, (ctrl_idx as u64) * 16, ns);
}

/// Empties every writable drive's volatile write cache (sync, fsync).
pub fn flush_all() {
    let ctrls: Vec<Arc<NvmeCtrl>> = CTRLS.lock().clone();
    for c in ctrls {
        let fence = *c.fence.lock();
        if let Some(f) = fence {
            if let Err(e) = c.flush(f.nsid) { crate::println!("{}: flush failed: {:?}", c.name, e) }
        }
    }
}

/// Before power-off or reset: flush writable drives (unless panicking, when
/// another CPU may own a queue), then NVMe normal shutdown of every controller.
pub fn shutdown(panicking: bool) {
    let ctrls: Vec<Arc<NvmeCtrl>> = match if panicking { CTRLS.try_lock() } else { Some(CTRLS.lock()) } {
        Some(c) => c.clone(),
        None => return,
    };
    if !panicking { flush_all() }
    for c in ctrls { c.shutdown() }
}

impl NvmeCtrl {
    /// Read read-only NVMe SMART / Health Information Log (LID 0x02, 512 bytes),
    /// cached for 1 s so bursts of sysfs sensor reads issue a single Admin command.
    fn read_smart_temps(&self) -> SmartTemps {
        let mut adm = if crate::arch::cpu::irqs_enabled() {
            self.admin.lock()
        } else {
            let Some(g) = self.admin.try_lock() else { return SmartTemps::default() };
            g
        };
        let now = crate::time::now();
        if adm.cached.valid && now.saturating_sub(adm.last_ns) < 1_000_000_000 {
            return adm.cached;
        }
        let dma_pa = (adm.dma_pfn as u64) << 12;
        let dma_va = p2v(dma_pa) as *mut u8;
        unsafe { core::ptr::write_bytes(dma_va, 0, 512); }
        // NVMe Get Log Page: LID=0x02 (SMART/Health), NUMDL=127 (128 dwords = 512 B), NSID=0xFFFFFFFF
        let sqe = Sqe {
            cdw0: ADM_GET_LOG_PAGE as u32,
            nsid: 0xffff_ffff,
            prp1: dma_pa,
            cdw10: (127u32 << 16) | 0x02,
            ..Default::default()
        };
        if adm.ring.submit(sqe).and_then(|cid| adm.ring.poll_complete_yielding(cid, 500)).is_ok() {
            let log = unsafe { core::slice::from_raw_parts(dma_va as *const u8, 512) };
            let comp_k = u16::from_le_bytes([log[1], log[2]]);
            if comp_k >= 200 {
                let mut sensors = [None; 8];
                for i in 0..8 {
                    let off = 200 + i * 2;
                    let sk = u16::from_le_bytes([log[off], log[off + 1]]);
                    if sk >= 200 {
                        sensors[i] = Some(kelvin_to_mc(sk));
                    }
                }
                adm.cached = SmartTemps {
                    valid: true,
                    composite_mc: kelvin_to_mc(comp_k),
                    sensors_mc: sensors,
                };
                adm.last_ns = now.max(1);
            }
        }
        adm.cached
    }
}

/// Expose read-only NVMe SMART temperatures under `/sys/class/hwmon/hwmonN` (`name = nvme`).
pub fn register_hwmon() {
    let ctrls: Vec<Arc<NvmeCtrl>> = CTRLS.lock().clone();
    for ctrl in ctrls {
        let initial = ctrl.read_smart_temps();
        if !initial.valid {
            continue;
        }
        let dev_sub = format!("devices/pci/{}/nvme/{}", ctrl.pci_name, ctrl.name);
        let (hw_idx, hwdir) = crate::hwmon::register_hwmon(&dev_sub, "nvme");
        let _ = hwdir.symlink(b"device", format!("../../{}", ctrl.name).as_bytes());
        crate::sysfs::put_file(&hwdir, b"temp1_label", b"Composite\n");
        crate::sysfs::put_file(&hwdir, b"temp1_min", b"-273150\n");
        crate::sysfs::put_file(&hwdir, b"temp1_max", format!("{}\n", ctrl.wctemp_mc).as_bytes());
        crate::sysfs::put_file(&hwdir, b"temp1_crit", format!("{}\n", ctrl.cctemp_mc).as_bytes());
        let c1 = ctrl.clone();
        crate::hwmon::put_dynamic(&hwdir, b"temp1_input", move || {
            format!("{}\n", c1.read_smart_temps().composite_mc).into_bytes()
        });
        let c_al = ctrl.clone();
        crate::hwmon::put_dynamic(&hwdir, b"temp1_alarm", move || {
            let alarm = if c_al.read_smart_temps().composite_mc >= c_al.wctemp_mc { 1 } else { 0 };
            format!("{}\n", alarm).into_bytes()
        });
        for i in 0..8 {
            if initial.sensors_mc[i].is_some() {
                let n = i + 2;
                crate::sysfs::put_file(&hwdir, format!("temp{}_label", n).as_bytes(), format!("Sensor {}\n", i + 1).as_bytes());
                let cs = ctrl.clone();
                crate::hwmon::put_dynamic(&hwdir, format!("temp{}_input", n).as_bytes(), move || {
                    format!("{}\n", cs.read_smart_temps().sensors_mc[i].unwrap_or(0)).into_bytes()
                });
            }
        }
        crate::println!(
            "hwmon: {} ({}) ready (hwmon{}, {} C)",
            ctrl.name, ctrl.pci_name, hw_idx, initial.composite_mc / 1000
        );
    }
}

pub fn init() {
    let mut idx = 0usize;
    for pci in crate::pci::devices() {
        if pci.class == 0x010802 {
            init_one(idx, pci);
            idx += 1;
        }
    }
}
