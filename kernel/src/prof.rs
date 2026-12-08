//! Cycle counters for named code spans, for finding where time goes.
//! Compiled in only with `--features prof` (otherwise every call is empty),
//! exposed live at `/proc/prof` (write anything to reset counters), and printed
//! to the console at reboot or poweroff.
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub const ON: bool = cfg!(feature = "prof");

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum P {
    Send, Recv, Blocked, Poll, IfacePoll, PollWake, Softirq, SchedPre, SchedPost, Wake,
    UdpRecvCopy, TcpRecvCopy, TcpSendCopy, RecvFlush, SendFlush, Mask, Preempt, Respin, LoopTx, LoopRx, PollDelay, NicTx, NicRx,
    // Storage, VFS, NVMe, and VM spans
    Ext4ReadAt, Ext4ReadMiss, Ext4WriteAt, Ext4Lookup, Ext4Create, Ext4Rename, Ext4Unlink,
    Ext4GetPage, Ext4Writeback, Ext4AllocBlk,
    Jbd2Commit, Jbd2Flush,
    NvmeRead, NvmeWrite, NvmeFlush,
    PageFault, TlbShootdown,
    VfsResolve, Fork, Execve, MmDrop, Mmap, Munmap,
    SeccompFast, SeccompSlow, FaultAround,
}
const COUNT: usize = 49;
const NAMES: [&str; COUNT] = [
    "inet send", "inet recv", "  blocked in recv/send", "poll", "  iface.poll", "  wake sockets", "softirq poll",
    "schedule before switch", "schedule after switch", "sched::wake", "udp recv copy", "tcp recv copy", "tcp send copy",
    "flush after recv", "flush after send", "socket poll mask", "preempt on return to user", "woken, condition still false", "loop frame build (tx)", "loop frame process (rx)", "poll_delay", "nic frames sent (bytes in ns column)", "nic frames received (bytes)",
    "ext4 read_at", "ext4 read_block miss", "ext4 write_at", "ext4 lookup", "ext4 create", "ext4 rename", "ext4 unlink",
    "ext4 get_page", "ext4 writeback_pages", "ext4 alloc_blocks",
    "jbd2 commit_tx", "jbd2 dev.flush",
    "nvme read_blocks", "nvme write_blocks", "nvme flush",
    "mm page_fault", "mm tlb_shootdown",
    "vfs resolve", "proc clone/fork", "proc execve", "mm drop", "mm mmap", "mm munmap",
    "seccomp bitmap hit", "seccomp bpf slow", "mm fault_around (pages)",
];
static CYC: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];
static CNT: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];
/// TSC when the outgoing task entered switch_stack.
pub static SWITCH_AT: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
pub fn tsc() -> u64 { if ON { crate::arch::cpu::rdtsc() } else { 0 } }

#[inline(always)]
pub fn add(p: P, cyc: u64) {
    if ON {
        CYC[p as usize].fetch_add(cyc, Relaxed);
        CNT[p as usize].fetch_add(1, Relaxed);
    }
}

pub struct Span(P, u64);
#[inline(always)]
pub fn span(p: P) -> Span { Span(p, tsc()) }
impl Drop for Span {
    #[inline(always)]
    fn drop(&mut self) { if ON { add(self.0, tsc() - self.1) } }
}

pub fn reset() {
    if !ON { return }
    for i in 0..COUNT {
        CYC[i].store(0, Relaxed);
        CNT[i].store(0, Relaxed);
    }
}

pub fn format_table() -> String {
    if !ON {
        return String::from("prof: disabled (rebuild with --features prof)\n");
    }
    let khz = crate::time::tsc_khz().max(1);
    let mut out = String::from("span                           calls     total_us    ns/call\n");
    for i in 0..COUNT {
        let (c, n) = (CYC[i].load(Relaxed), CNT[i].load(Relaxed));
        if n == 0 { continue }
        let us = (c as u128 * 1000 / khz as u128) as u64;
        let ns_per = (c as u128 * 1_000_000 / khz as u128 / n as u128) as u64;
        out.push_str(&format!("{:28} {:>7} {:>12} {:>10}\n", NAMES[i], n, us, ns_per));
    }
    out
}

pub fn dump() {
    if !ON { return }
    let khz = crate::time::tsc_khz().max(1);
    crate::println!("prof: span, calls, total ms, ns per call");
    for i in 0..NAMES.len() {
        let (c, n) = (CYC[i].load(Relaxed), CNT[i].load(Relaxed));
        if n == 0 { continue }
        crate::println!("prof: {:28} {:>10} {:>9} {:>8}", NAMES[i], n, c / khz, c * 1_000_000 / khz / n);
    }
}
