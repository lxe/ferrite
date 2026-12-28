//! Linux x86_64 `ptrace(2)` and `process_vm_readv`/`process_vm_writev` support.
//!
//! Zero-overhead on untraced tasks:
//! - Syscall entry checks a single per-thread `Task::syscall_work: AtomicU8`
//!   (unified with seccomp and kernel cmdline `strace`).
//! - Cold state lives in `Task::ptrace: SpinLock<Option<Box<PtraceState>>>`
//!   (`None` on untraced tasks -> zero heap allocs on fork/clone), guarded by
//!   `Task::tracer_tid: AtomicI32 == 0`.
use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::gdt::{UCS, UDS};
use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::mm::uaccess;
use crate::ns::{ns_capable, CAP_SYS_PTRACE};
use super::process::{self, Process};
use super::signal::{self, SigInfo, SIGCHLD, SIGKILL, SIGSTOP, SIGTRAP};
use super::wait::wait_uninterruptible;
use super::{current, current_arc, sched, Task, SW_PTRACE_SINGLESTEP, SW_PTRACE_SYSCALL};

// ---- Linux ptrace request numbers (x86_64) ----
pub const PTRACE_TRACEME: u64 = 0;
pub const PTRACE_PEEKTEXT: u64 = 1;
pub const PTRACE_PEEKDATA: u64 = 2;
pub const PTRACE_PEEKUSR: u64 = 3;
pub const PTRACE_POKETEXT: u64 = 4;
pub const PTRACE_POKEDATA: u64 = 5;
pub const PTRACE_POKEUSR: u64 = 6;
pub const PTRACE_CONT: u64 = 7;
pub const PTRACE_KILL: u64 = 8;
pub const PTRACE_SINGLESTEP: u64 = 9;
pub const PTRACE_GETREGS: u64 = 12;
pub const PTRACE_SETREGS: u64 = 13;
pub const PTRACE_GETFPREGS: u64 = 14;
pub const PTRACE_SETFPREGS: u64 = 15;
pub const PTRACE_ATTACH: u64 = 16;
pub const PTRACE_DETACH: u64 = 17;
pub const PTRACE_SYSCALL: u64 = 24;
pub const PTRACE_SETOPTIONS: u64 = 0x4200;
pub const PTRACE_GETEVENTMSG: u64 = 0x4201;
pub const PTRACE_GETSIGINFO: u64 = 0x4202;
pub const PTRACE_SETSIGINFO: u64 = 0x4203;
pub const PTRACE_GETREGSET: u64 = 0x4204;
pub const PTRACE_SETREGSET: u64 = 0x4205;
pub const PTRACE_SEIZE: u64 = 0x4206;
pub const PTRACE_INTERRUPT: u64 = 0x4207;
pub const PTRACE_LISTEN: u64 = 0x4208;
pub const PTRACE_GETSIGMASK: u64 = 0x420a;
pub const PTRACE_SETSIGMASK: u64 = 0x420b;
pub const PTRACE_GET_SYSCALL_INFO: u64 = 0x420e;

// ---- PTRACE_O_* options ----
pub const PTRACE_O_TRACESYSGOOD: u32 = 1 << 0;
pub const PTRACE_O_TRACEFORK: u32 = 1 << 1;
pub const PTRACE_O_TRACEVFORK: u32 = 1 << 2;
pub const PTRACE_O_TRACECLONE: u32 = 1 << 3;
pub const PTRACE_O_TRACEEXEC: u32 = 1 << 4;
pub const PTRACE_O_TRACEVFORKDONE: u32 = 1 << 5;
pub const PTRACE_O_TRACEEXIT: u32 = 1 << 6;
pub const PTRACE_O_TRACESECCOMP: u32 = 1 << 7;
pub const PTRACE_O_EXITKILL: u32 = 1 << 20;
pub const PTRACE_O_SUSPEND_SECCOMP: u32 = 1 << 21;
const PTRACE_O_MASK: u32 = 0x0030_00ff;

// ---- PTRACE_EVENT_* ----
pub const PTRACE_EVENT_FORK: u32 = 1;
pub const PTRACE_EVENT_VFORK: u32 = 2;
pub const PTRACE_EVENT_CLONE: u32 = 3;
pub const PTRACE_EVENT_EXEC: u32 = 4;
pub const PTRACE_EVENT_VFORK_DONE: u32 = 5;
pub const PTRACE_EVENT_EXIT: u32 = 6;
pub const PTRACE_EVENT_SECCOMP: u32 = 7;
pub const PTRACE_EVENT_STOP: u32 = 128;

// ---- PTRACE_SYSCALL_INFO_* ----
pub const PTRACE_SYSCALL_INFO_NONE: u8 = 0;
pub const PTRACE_SYSCALL_INFO_ENTRY: u8 = 1;
pub const PTRACE_SYSCALL_INFO_EXIT: u8 = 2;
pub const PTRACE_SYSCALL_INFO_SECCOMP: u8 = 3;

const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
const NT_PRSTATUS: u64 = 1;
const NT_PRFPREG: u64 = 2;
const NT_X86_XSTATE: u64 = 0x202;

const RFLAGS_TF: u64 = 1 << 8;
const RFLAGS_IF: u64 = 1 << 9;
const RFLAGS_USER_MASK: u64 = 0x0025_0dd5; // CF,PF,AF,ZF,SF,TF,DF,OF,RF,AC,ID

/// Linux x86_64 `struct user_regs_struct` (27 x u64 = 216 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UserRegs {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub orig_rax: u64,
    pub rip: u64,
    pub cs: u64,
    pub eflags: u64,
    pub rsp: u64,
    pub ss: u64,
    pub fs_base: u64,
    pub gs_base: u64,
    pub ds: u64,
    pub es: u64,
    pub fs: u64,
    pub gs: u64,
}

/// Linux `struct ptrace_syscall_info` (88 bytes on x86_64).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PtraceSyscallInfo {
    pub op: u8,
    pub reserved: u8,
    pub flags: u16,
    pub arch: u32,
    pub instruction_pointer: u64,
    pub stack_pointer: u64,
    pub data: [u64; 8], // union: entry(nr + 6 args), exit(rval + is_error), seccomp(nr + 6 args + ret_data)
}

impl Default for PtraceSyscallInfo {
    fn default() -> Self {
        Self {
            op: PTRACE_SYSCALL_INFO_NONE,
            reserved: 0,
            flags: 0,
            arch: AUDIT_ARCH_X86_64,
            instruction_pointer: 0,
            stack_pointer: 0,
            data: [0; 8],
        }
    }
}

impl PtraceSyscallInfo {
    fn payload_len(&self) -> usize {
        match self.op {
            PTRACE_SYSCALL_INFO_ENTRY => 24 + 56,   // op..sp (24) + nr(8) + args[6](48) = 80
            PTRACE_SYSCALL_INFO_EXIT => 24 + 9,     // op..sp (24) + rval(8) + is_error(1) = 33
            PTRACE_SYSCALL_INFO_SECCOMP => 24 + 64, // 88
            _ => 24,                                // NONE
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    None,
    Signal,
    SyscallEnter,
    SyscallExit,
    Event,
    GroupStop,
}

#[derive(Clone, Copy)]
enum ResumeMode {
    Cont,
    Syscall,
    SingleStep,
    Listen,
}

#[derive(Clone, Copy)]
struct ResumeCmd {
    mode: ResumeMode,
    sig: u32,
}

pub struct PtraceState {
    /// Tells this attachment from a later one.
    attachment: u64,
    pub tracer_proc: Weak<Process>,
    pub tracer_pid: i32,
    pub seized: bool,
    pub options: u32,
    pub eventmsg: u64,
    pub stopped: bool,
    pub stop_kind: StopKind,
    pub stop_status: i32, // full wait4 status word: (event<<16) | (sig<<8) | 0x7f
    pub stop_sig: u32,    // base signal (for signal-delivery-stop)
    pub stop_siginfo: SigInfo,
    pub report_pending: bool,
    pub interrupt_pending: bool,
    pub listening: bool,
    resume_cmd: Option<ResumeCmd>,
    pub syscall_info: PtraceSyscallInfo,
    pub stopped_frame: *mut TrapFrame,
    pub regs_dirty: bool,
    pub fpu_dirty: bool,
    pub debugregs: [u64; 8],
}

// SAFETY: `stopped_frame` points to the tracee's kernel stack TrapFrame and is
// only dereferenced while `stopped == true` under the `Task::ptrace` SpinLock.
unsafe impl Send for PtraceState {}

impl PtraceState {
    fn new(tracer: &Arc<Process>, seized: bool, options: u32) -> Self {
        static NEXT_ATTACHMENT: AtomicU64 = AtomicU64::new(0);
        Self {
            attachment: NEXT_ATTACHMENT.fetch_add(1, Ordering::Relaxed),
            tracer_proc: Arc::downgrade(tracer),
            tracer_pid: tracer.pid,
            seized,
            options,
            eventmsg: 0,
            stopped: false,
            stop_kind: StopKind::None,
            stop_status: 0,
            stop_sig: 0,
            stop_siginfo: SigInfo::default(),
            report_pending: false,
            interrupt_pending: false,
            listening: false,
            resume_cmd: None,
            syscall_info: PtraceSyscallInfo::default(),
            stopped_frame: core::ptr::null_mut(),
            regs_dirty: false,
            fpu_dirty: false,
            debugregs: [0; 8],
        }
    }
}

#[inline]
pub fn is_traced(t: &Task) -> bool {
    t.tracer_tid.load(Ordering::Relaxed) != 0
}

pub fn tracer_pid_in_ns(t: &Task, viewer_ns: &Arc<crate::ns::PidNs>) -> i32 {
    if !is_traced(t) {
        return 0;
    }
    let g = t.ptrace.lock();
    if let Some(ref ps) = *g {
        if let Some(tp) = ps.tracer_proc.upgrade() {
            return tp.pid_in_ns(viewer_ns);
        }
    }
    0
}

/// The caller's IDs that count: the real ones for memory and tracing, the effective ones for `/proc`.
#[derive(Clone, Copy)]
pub enum AccessMode { Real, Effective }

fn capable_over(caller: &Process, target: &Process) -> bool {
    let c = caller.creds();
    ns_capable(&caller.user_ns(), c.euid, c.cap_effective, &target.user_ns(), CAP_SYS_PTRACE)
}

/// Whether `caller` may read, write or trace `target` (Linux `__ptrace_may_access`).
fn may_access(caller: &Process, target: &Process, mode: AccessMode) -> bool {
    if core::ptr::eq(caller, target) || capable_over(caller, target) { return true }
    let c = caller.creds();
    let (uid, gid, caps) = match mode {
        AccessMode::Real => (c.uid, c.gid, c.cap_permitted),
        AccessMode::Effective => (c.euid, c.egid, c.cap_effective),
    };
    let (t, dumpable) = { let pi = target.inner.lock(); (pi.creds, pi.dumpable) };
    dumpable == 1
        && [t.uid, t.euid, t.suid] == [uid; 3]
        && [t.gid, t.egid, t.sgid] == [gid; 3]
        && Arc::ptr_eq(&caller.user_ns(), &target.user_ns())
        && t.cap_permitted & !caps == 0
}

/// Take something of `target`'s that only a process with access to it may have. The second
/// check refuses what a set-ID `execve` brought in after the first.
pub fn access_snapshot<T>(target: &Process, mode: AccessMode, snapshot: impl FnOnce() -> T) -> KResult<T> {
    let caller = &current().proc;
    if !may_access(caller, target, mode) { return Err(EPERM) }
    let value = snapshot();
    if !may_access(caller, target, mode) { return Err(EPERM) }
    Ok(value)
}

/// Whether a set-ID `execve` of `task` may gain privilege: not under a tracer that has none.
/// Called, and the credentials changed, with `task.ptrace` locked, as is the check for an attach.
pub fn may_gain_privilege(task: &Task, state: Option<&PtraceState>) -> bool {
    state.is_none_or(|ps| ps.tracer_proc.upgrade().is_some_and(|tracer| capable_over(&tracer, &task.proc)))
}

/// Linux `ptrace_access_vm`: a tracer loses the memory of a tracee that is no longer dumpable.
fn tracee_memory(me: &Process, t: &Task) -> KResult<Arc<crate::mm::vm::Mm>> {
    let allowed = || t.proc.inner.lock().dumpable == 1 || capable_over(me, &t.proc);
    if !allowed() { return Err(EIO) }
    let mm = t.mm();
    if !allowed() { return Err(EIO) }
    Ok(mm)
}

fn attach_task_to(target: &Arc<Task>, tracer: &Arc<Process>, seized: bool, options: u32, check: bool) -> KResult<()> {
    // Reject attaching to self or any thread in our own thread group.
    if target.proc.pid == tracer.pid {
        return Err(EPERM);
    }
    {
        let mut pg = target.ptrace.lock();
        if pg.is_some() || (check && !may_access(tracer, &target.proc, AccessMode::Real)) {
            return Err(EPERM);
        }
        *pg = Some(Box::new(PtraceState::new(tracer, seized, options)));
        target.tracer_tid.store(tracer.pid, Ordering::Release);
    }
    {
        let mut ti = tracer.inner.lock();
        ti.tracees.retain(|w| w.strong_count() > 0);
        if !ti.tracees.iter().any(|w| w.upgrade().map(|x| x.tid == target.tid).unwrap_or(false)) {
            ti.tracees.push(Arc::downgrade(target));
        }
    }
    Ok(())
}

fn detach_task_locked(target: &Arc<Task>, resume_sig: u32, kill: bool) {
    let tracer = {
        let mut pg = target.ptrace.lock();
        let Some(ps) = pg.take() else { return };
        target.tracer_tid.store(0, Ordering::Release);
        target.syscall_work.fetch_and(!(SW_PTRACE_SYSCALL | SW_PTRACE_SINGLESTEP), Ordering::Release);
        // If target was stopped in ptrace_stop, release it.
        if ps.stopped && !ps.stopped_frame.is_null() {
            unsafe { (*ps.stopped_frame).rflags &= !RFLAGS_TF; }
        }
        ps.tracer_proc.upgrade()
    };
    if let Some(tp) = tracer {
        let mut ti = tp.inner.lock();
        ti.tracees.retain(|w| w.upgrade().map(|x| x.tid != target.tid).unwrap_or(false));
    }
    if kill {
        signal::send_task(target, SIGKILL, None);
    } else if resume_sig != 0 {
        signal::send_task(target, resume_sig, None);
    }
    // Also release job-control stop if it was parked there.
    if target.proc.stopped.swap(0, Ordering::AcqRel) != 0 {
        target.proc.stop_wq.wake_all();
    }
    target.ptrace_wq.wake_all();
    sched::wake(target);
}

/// Called when a tracer process exits: detach all its tracees (or kill if PTRACE_O_EXITKILL).
pub fn on_tracer_exit(tracer: &Arc<Process>) {
    let tracees: Vec<Arc<Task>> = {
        let mut ti = tracer.inner.lock();
        core::mem::take(&mut ti.tracees).into_iter().filter_map(|w| w.upgrade()).collect()
    };
    for t in tracees {
        let kill = {
            let pg = t.ptrace.lock();
            pg.as_ref().map(|ps| ps.options & PTRACE_O_EXITKILL != 0).unwrap_or(false)
        };
        detach_task_locked(&t, 0, kill);
    }
}

/// Called when a traced thread is exiting (before `exit_thread` drops its mm/files).
pub fn on_tracee_exit(cur: &Arc<Task>, f: Option<&mut TrapFrame>, status: i32) {
    if !is_traced(cur) {
        return;
    }
    let want_exit = {
        let pg = cur.ptrace.lock();
        pg.as_ref().map(|ps| ps.options & PTRACE_O_TRACEEXIT != 0).unwrap_or(false)
    };
    if want_exit {
        if let Some(frame) = f {
            let _ = ptrace_stop_event(cur, frame, PTRACE_EVENT_EXIT, status as u64);
        }
    }
    // Detach cleanly so tracer's tracee list doesn't hold a dead stop report,
    // while waking tracer's child_wq so wait4 reaps the exiting child/thread.
    let tracer = {
        let mut pg = cur.ptrace.lock();
        let tp = pg.as_ref().and_then(|ps| ps.tracer_proc.upgrade());
        *pg = None;
        cur.tracer_tid.store(0, Ordering::Release);
        cur.syscall_work.fetch_and(!(SW_PTRACE_SYSCALL | SW_PTRACE_SINGLESTEP), Ordering::Release);
        tp
    };
    if let Some(tp) = tracer {
        let real_parent_pid = cur.proc.inner.lock().parent.upgrade().map(|p| p.pid).unwrap_or(-1);
        let is_non_leader = cur.tid != cur.proc.pid;
        let is_non_child = tp.pid != real_parent_pid;
        let tid_vis = cur.tid_in_ns(&tp.pid_ns);
        let is_clone = is_non_leader || cur.proc.inner.lock().exit_signal != SIGCHLD;
        {
            let mut ti = tp.inner.lock();
            ti.tracees.retain(|w| w.upgrade().map(|x| x.tid != cur.tid).unwrap_or(false));
            if is_non_child || is_non_leader {
                ti.tracee_exits.push((tid_vis, status, is_clone));
            }
        }
        if is_non_child || is_non_leader {
            let info = SigInfo {
                signo: SIGCHLD as i32,
                code: if status & 0x7f == 0 { 1 } else if status & 0x80 != 0 { 3 } else { 2 },
                pid: tid_vis,
                uid: tp.user_ns().from_kuid(cur.proc.creds().uid),
                status: if status & 0x7f == 0 { (status >> 8) & 0xff } else { status & 0x7f },
                ..Default::default()
            };
            signal::send_proc(&tp, SIGCHLD, Some(info));
        }
        tp.child_wq.wake_all();
    }
}

fn notify_tracer_stop(cur: &Arc<Task>, tracer: &Arc<Process>, sig: u32) {
    let act = tracer.sigactions.lock()[(SIGCHLD - 1) as usize];
    if act.flags & signal::SA_NOCLDSTOP == 0 {
        let info = SigInfo {
            signo: SIGCHLD as i32,
            code: 4, // CLD_TRAPPED
            pid: cur.tid_in_ns(&tracer.pid_ns),
            uid: tracer.user_ns().from_kuid(cur.proc.creds().uid),
            status: sig as i32,
            ..Default::default()
        };
        signal::send_proc(tracer, SIGCHLD, Some(info));
    }
    tracer.child_wq.wake_all();
}

/// Park `cur` in a ptrace-stop until the tracer resumes, detaches, or SIGKILL arrives.
/// Returns `Some(inject_sig)` if tracer requested delivering a signal on resume.
fn ptrace_stop(
    cur: &Arc<Task>,
    f: &mut TrapFrame,
    kind: StopKind,
    status: i32,
    sig: u32,
    siginfo: SigInfo,
    sysinfo: PtraceSyscallInfo,
) -> Option<u32> {
    // Save live FPU & FS/GS bases so tracer sees exact user register state.
    cur.save_user_state();
    let (tracer, attachment) = {
        let mut pg = cur.ptrace.lock();
        let Some(ref mut ps) = *pg else { return Some(sig) };
        ps.stopped = true;
        ps.stop_kind = kind;
        ps.stop_status = status;
        ps.stop_sig = sig;
        ps.stop_siginfo = siginfo;
        ps.syscall_info = sysinfo;
        ps.report_pending = true;
        ps.listening = false;
        ps.resume_cmd = None;
        ps.stopped_frame = f as *mut TrapFrame;
        ps.regs_dirty = false;
        ps.fpu_dirty = false;
        (ps.tracer_proc.upgrade(), ps.attachment)
    };

    if let Some(ref tp) = tracer {
        notify_tracer_stop(cur, tp, sig);
    } else {
        // Tracer died; detach ourselves immediately.
        detach_task_locked(cur, 0, false);
        return None;
    }

    // Wait until resume_cmd, detach, or SIGKILL arrives (wait_uninterruptible
    // manages State::Sleeping so sched::wake wakes us reliably).
    let mut out_sig: Option<u32> = None;
    let mut need_restore_regs = false;
    let mut need_restore_fpu = false;

    wait_uninterruptible(&[&cur.ptrace_wq], || {
        // SIGKILL always breaks ptrace stop immediately!
        let kill_pending = (cur.sig.lock().pending | cur.proc.shared_pending.load(Ordering::Acquire))
            & signal::bit(SIGKILL)
            != 0;
        let mut pg = cur.ptrace.lock();
        let Some(ref mut ps) = *pg else { return Some(()) };
        // A new attach can come before this detached task runs again.
        if ps.attachment != attachment { return Some(()) }
        if kill_pending {
            ps.stopped = false;
            ps.stopped_frame = core::ptr::null_mut();
            ps.report_pending = false;
            return Some(());
        }
        if let Some(cmd) = ps.resume_cmd.take() {
            match cmd.mode {
                ResumeMode::Listen => {
                    ps.listening = true;
                    // Stay stopped until a signal or PTRACE_INTERRUPT wakes us!
                    if ps.interrupt_pending {
                        ps.interrupt_pending = false;
                        ps.listening = false;
                        ps.stop_kind = StopKind::GroupStop;
                        ps.stop_status = ((PTRACE_EVENT_STOP as i32) << 16) | ((SIGTRAP as i32) << 8) | 0x7f;
                        ps.report_pending = true;
                        if let Some(tp) = ps.tracer_proc.upgrade() {
                            drop(pg);
                            notify_tracer_stop(cur, &tp, SIGTRAP);
                        }
                    }
                    return None;
                }
                ResumeMode::Cont => {
                    cur.syscall_work.fetch_and(!(SW_PTRACE_SYSCALL | SW_PTRACE_SINGLESTEP), Ordering::Release);
                    f.rflags &= !RFLAGS_TF;
                }
                ResumeMode::Syscall => {
                    cur.syscall_work.fetch_or(SW_PTRACE_SYSCALL, Ordering::Release);
                    cur.syscall_work.fetch_and(!SW_PTRACE_SINGLESTEP, Ordering::Release);
                    f.rflags &= !RFLAGS_TF;
                }
                ResumeMode::SingleStep => {
                    cur.syscall_work.fetch_or(SW_PTRACE_SINGLESTEP, Ordering::Release);
                    cur.syscall_work.fetch_and(!SW_PTRACE_SYSCALL, Ordering::Release);
                    f.rflags |= RFLAGS_TF;
                    f.vector = 0; // force IRET so TF is loaded cleanly
                }
            }
            need_restore_regs = ps.regs_dirty;
            need_restore_fpu = ps.fpu_dirty;
            if ps.regs_dirty {
                f.vector = 0; // force IRET when tracer modified registers
            }
            ps.stopped = false;
            ps.stop_kind = StopKind::None;
            ps.stopped_frame = core::ptr::null_mut();
            ps.report_pending = false;
            ps.syscall_info = PtraceSyscallInfo::default();
            out_sig = if cmd.sig != 0 { Some(cmd.sig) } else { None };
            return Some(());
        }
        None
    });

    if need_restore_regs {
        cur.restore_bases();
    }
    if need_restore_fpu {
        let fpu_copy = unsafe { (*cur.fpu_ptr()).clone() };
        cur.restore_fpu_from(&fpu_copy);
    }
    out_sig
}

pub fn ptrace_stop_event(cur: &Arc<Task>, f: &mut TrapFrame, event: u32, msg: u64) -> Option<u32> {
    if !is_traced(cur) {
        return None;
    }
    {
        let mut pg = cur.ptrace.lock();
        if let Some(ref mut ps) = *pg {
            ps.eventmsg = msg;
        } else {
            return None;
        }
    }
    let status = ((event as i32) << 16) | ((SIGTRAP as i32) << 8) | 0x7f;
    let si = SigInfo { signo: SIGTRAP as i32, code: ((event << 8) | SIGTRAP) as i32, ..Default::default() };
    let sys = PtraceSyscallInfo {
        op: PTRACE_SYSCALL_INFO_NONE,
        instruction_pointer: f.rip,
        stack_pointer: f.rsp,
        ..Default::default()
    };
    ptrace_stop(cur, f, StopKind::Event, status, SIGTRAP, si, sys)
}

/// Syscall entry stop. Returns `true` to execute syscall (using possibly modified `f.err`),
/// or `false` if tracer skipped the syscall (e.g. set `orig_rax = -1`).
#[cold]
#[inline(never)]
pub fn on_syscall_enter(f: &mut TrapFrame) -> bool {
    let cur = current_arc();
    if !is_traced(&cur) {
        return true;
    }
    let nr = f.err;
    // Linux ABI: at syscall-entry-stop, `orig_rax` holds syscall nr and `rax` holds `-ENOSYS`.
    f.rax = (-(ENOSYS.0 as i64)) as u64;
    let opts = cur.ptrace.lock().as_ref().map(|p| p.options).unwrap_or(0);
    let sig = if opts & PTRACE_O_TRACESYSGOOD != 0 { SIGTRAP | 0x80 } else { SIGTRAP };
    let status = ((sig as i32) << 8) | 0x7f;
    let si = SigInfo { signo: SIGTRAP as i32, code: (SIGTRAP | 0x80) as i32, ..Default::default() };
    let mut sys = PtraceSyscallInfo {
        op: PTRACE_SYSCALL_INFO_ENTRY,
        instruction_pointer: f.rip,
        stack_pointer: f.rsp,
        ..Default::default()
    };
    sys.data[0] = nr;
    sys.data[1] = f.rdi;
    sys.data[2] = f.rsi;
    sys.data[3] = f.rdx;
    sys.data[4] = f.r10;
    sys.data[5] = f.r8;
    sys.data[6] = f.r9;

    if let Some(inject) = ptrace_stop(&cur, f, StopKind::SyscallEnter, status, SIGTRAP, si, sys) {
        signal::send_task(&cur, inject, None);
    }

    // Tracer may have rewritten `orig_rax` (in `f.err`) to skip (`-1`) or redirect syscall.
    (f.err as i64) >= 0
}

/// Syscall exit stop (called after `f.rax` holds the syscall return value).
#[cold]
#[inline(never)]
pub fn on_syscall_exit(f: &mut TrapFrame) {
    let cur = current_arc();
    if !is_traced(&cur) {
        return;
    }
    let sw = cur.syscall_work.load(Ordering::Relaxed);
    if sw & SW_PTRACE_SYSCALL != 0 {
        let opts = cur.ptrace.lock().as_ref().map(|p| p.options).unwrap_or(0);
        let sig = if opts & PTRACE_O_TRACESYSGOOD != 0 { SIGTRAP | 0x80 } else { SIGTRAP };
        let status = ((sig as i32) << 8) | 0x7f;
        let si = SigInfo { signo: SIGTRAP as i32, code: (SIGTRAP | 0x80) as i32, ..Default::default() };
        let rval = f.rax as i64;
        let is_err = (rval >= -4095 && rval <= -1) as u64;
        let mut sys = PtraceSyscallInfo {
            op: PTRACE_SYSCALL_INFO_EXIT,
            instruction_pointer: f.rip,
            stack_pointer: f.rsp,
            ..Default::default()
        };
        sys.data[0] = rval as u64;
        sys.data[1] = is_err;
        if let Some(inject) = ptrace_stop(&cur, f, StopKind::SyscallExit, status, SIGTRAP, si, sys) {
            signal::send_task(&cur, inject, None);
        }
    } else if sw & SW_PTRACE_SINGLESTEP != 0 {
        // SYSCALL masked RFLAGS.TF via SFMASK; deliver single-step SIGTRAP on exit.
        cur.syscall_work.fetch_and(!SW_PTRACE_SINGLESTEP, Ordering::Release);
        f.rflags &= !RFLAGS_TF;
        let si = SigInfo { signo: SIGTRAP as i32, code: 2 /* TRAP_TRACE */, addr: f.rip, ..Default::default() };
        let status = ((SIGTRAP as i32) << 8) | 0x7f;
        let sys = PtraceSyscallInfo {
            op: PTRACE_SYSCALL_INFO_NONE,
            instruction_pointer: f.rip,
            stack_pointer: f.rsp,
            ..Default::default()
        };
        if let Some(inject) = ptrace_stop(&cur, f, StopKind::Signal, status, SIGTRAP, si, sys) {
            signal::send_task(&cur, inject, None);
        }
    }
}

/// Called from `signal::deliver` when `cur` is traced and a signal (other than SIGKILL) is dequeued.
/// Returns `Some((sig, info))` if the signal should still be delivered to the tracee, or `None` if suppressed.
#[cold]
#[inline(never)]
pub fn on_signal_deliver(cur: &Arc<Task>, f: &mut TrapFrame, sig: u32, info: SigInfo) -> Option<(u32, SigInfo)> {
    if sig == SIGKILL || !is_traced(cur) {
        return Some((sig, info));
    }
    // Check if an async PTRACE_INTERRUPT was requested first.
    let status = ((sig as i32) << 8) | 0x7f;
    let sys = PtraceSyscallInfo {
        op: PTRACE_SYSCALL_INFO_NONE,
        instruction_pointer: f.rip,
        stack_pointer: f.rsp,
        ..Default::default()
    };
    let inject = ptrace_stop(cur, f, StopKind::Signal, status, sig, info, sys)?;
    // Tracer may have replaced siginfo via PTRACE_SETSIGINFO.
    let updated_info = {
        let pg = cur.ptrace.lock();
        if let Some(ref ps) = *pg {
            if ps.stop_siginfo.signo == inject as i32 {
                ps.stop_siginfo
            } else {
                SigInfo { signo: inject as i32, ..info }
            }
        } else {
            SigInfo { signo: inject as i32, ..info }
        }
    };
    Some((inject, updated_info))
}

/// Check if an async `PTRACE_INTERRUPT` stop is pending on return to user mode.
#[cold]
#[inline(never)]
pub fn check_pending_interrupt(cur: &Arc<Task>, f: &mut TrapFrame) -> bool {
    if !is_traced(cur) {
        return false;
    }
    let pending = {
        let mut pg = cur.ptrace.lock();
        if let Some(ref mut ps) = *pg {
            if ps.interrupt_pending {
                ps.interrupt_pending = false;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if !pending {
        return false;
    }
    let status = ((PTRACE_EVENT_STOP as i32) << 16) | ((SIGTRAP as i32) << 8) | 0x7f;
    let si = SigInfo { signo: SIGTRAP as i32, code: ((PTRACE_EVENT_STOP << 8) | SIGTRAP) as i32, ..Default::default() };
    let sys = PtraceSyscallInfo {
        op: PTRACE_SYSCALL_INFO_NONE,
        instruction_pointer: f.rip,
        stack_pointer: f.rsp,
        ..Default::default()
    };
    if let Some(inject) = ptrace_stop(cur, f, StopKind::GroupStop, status, SIGTRAP, si, sys) {
        signal::send_task(cur, inject, None);
    }
    true
}

/// Called from `execve` right after the new ELF image and `TrapFrame` are installed.
pub fn on_exec(cur: &Arc<Task>, f: &mut TrapFrame) {
    if !is_traced(cur) {
        return;
    }
    let (want_event, old_tid) = {
        let pg = cur.ptrace.lock();
        let Some(ref ps) = *pg else { return };
        let ns_tid = ps.tracer_proc.upgrade().map(|tp| cur.tid_in_ns(&tp.pid_ns)).unwrap_or(cur.tid);
        (ps.options & PTRACE_O_TRACEEXEC != 0, ns_tid as u64)
    };
    if want_event {
        let _ = ptrace_stop_event(cur, f, PTRACE_EVENT_EXEC, old_tid);
    } else {
        // Legacy Linux behavior without PTRACE_O_TRACEEXEC: deliver plain SIGTRAP.
        let si = SigInfo { signo: SIGTRAP as i32, code: 0, ..Default::default() };
        signal::send_task(cur, SIGTRAP, Some(si));
    }
}

/// Called from `process::clone` after creating child `t` (before waking `t`) and before returning to parent.
/// Returns `Some((event_id, child_tid_in_tracer_ns))` if the parent should stop after waking child.
pub fn on_clone_attach(cur: &Arc<Task>, child: &Arc<Task>, clone_flags: u64) -> Option<(u32, u64)> {
    if !is_traced(cur) {
        return None;
    }
    let (tracer, seized, opts) = {
        let pg = cur.ptrace.lock();
        let Some(ref ps) = *pg else { return None };
        (ps.tracer_proc.upgrade()?, ps.seized, ps.options)
    };
    let is_thread = clone_flags & process::CLONE_THREAD != 0;
    let is_vfork = clone_flags & process::CLONE_VFORK != 0;
    let event = if is_thread {
        if opts & PTRACE_O_TRACECLONE != 0 { Some(PTRACE_EVENT_CLONE) } else { None }
    } else if is_vfork {
        if opts & PTRACE_O_TRACEVFORK != 0 { Some(PTRACE_EVENT_VFORK) } else { None }
    } else if opts & PTRACE_O_TRACEFORK != 0 {
        Some(PTRACE_EVENT_FORK)
    } else {
        None
    };

    let auto_attach = event.is_some() || (clone_flags & process::CLONE_PTRACE != 0);
    if auto_attach {
        if attach_task_to(child, &tracer, seized, opts, false).is_ok() {
            if seized {
                if let Some(ref mut ps) = *child.ptrace.lock() {
                    ps.interrupt_pending = true;
                }
                child.kick_signals();
            } else {
                signal::send_task(child, SIGSTOP, None);
            }
        }
    }
    event.map(|ev| (ev, child.tid_in_ns(&tracer.pid_ns) as u64))
}

/// Check if a tracer has any tracee with a pending stop report matching `(target, options)`.
pub fn poll_tracee_wait(
    me: &Arc<Process>,
    target: &process::WaitTarget,
    options: u32,
) -> (bool, Option<(i32, i32)>) {
    let mut found_any = false;
    // Check queued exit reports for non-child or non-leader tracees first.
    if options & process::WEXITED != 0 {
        let mut ti = me.inner.lock();
        if let Some(idx) = ti.tracee_exits.iter().position(|&(tid_vis, _, is_clone)| {
            let ok = match *target {
                process::WaitTarget::Any => true,
                process::WaitTarget::Pid(p) => tid_vis == p,
                process::WaitTarget::Pgid(_) => false,
            };
            ok && (options & process::WALL != 0 || ((options & process::WCLONE != 0) == is_clone))
        }) {
            let (tid_vis, st, _) = if options & process::WNOWAIT != 0 {
                ti.tracee_exits[idx]
            } else {
                ti.tracee_exits.remove(idx)
            };
            return (true, Some((tid_vis, st)));
        }
    }
    let tracees: alloc::vec::Vec<Arc<Task>> = {
        let ti = me.inner.lock();
        if ti.tracees.is_empty() {
            return (false, None);
        }
        ti.tracees.iter().filter_map(|w| w.upgrade()).collect()
    };
    for t in tracees {
        let tid_vis = t.tid_in_ns(&me.pid_ns);
        let pgid_vis = t.proc.pgid_in_ns(&me.pid_ns);
        let ok = match *target {
            process::WaitTarget::Any => true,
            process::WaitTarget::Pid(p) => tid_vis == p,
            process::WaitTarget::Pgid(g) => pgid_vis == g,
        };
        if !ok {
            continue;
        }
        // Tracees that are non-leader threads count as WCLONE unless __WALL is set.
        let is_clone = t.tid != t.proc.pid || t.proc.inner.lock().exit_signal != SIGCHLD;
        if options & process::WALL == 0 && ((options & process::WCLONE != 0) != is_clone) {
            continue;
        }
        found_any = true;
        let mut pg = t.ptrace.lock();
        if let Some(ref mut ps) = *pg {
            if ps.report_pending {
                let st = ps.stop_status;
                if options & process::WNOWAIT == 0 {
                    ps.report_pending = false;
                }
                return (true, Some((tid_vis, st)));
            }
        }
    }
    (found_any, None)
}

fn find_tracee(me: &Process, pid: i32) -> KResult<Arc<Task>> {
    let t = me.pid_ns.find_task(pid).ok_or(ESRCH)?;
    if t.tracer_tid.load(Ordering::Acquire) != me.pid {
        return Err(ESRCH);
    }
    Ok(t)
}

fn require_stopped_tracee(me: &Process, pid: i32) -> KResult<Arc<Task>> {
    let t = find_tracee(me, pid)?;
    let stopped = {
        let pg = t.ptrace.lock();
        pg.as_ref().map(|ps| ps.stopped && !ps.stopped_frame.is_null()).unwrap_or(false)
    };
    if !stopped {
        return Err(ESRCH);
    }
    Ok(t)
}

fn read_user_regs(t: &Task, f: &TrapFrame) -> UserRegs {
    UserRegs {
        r15: f.r15, r14: f.r14, r13: f.r13, r12: f.r12,
        rbp: f.rbp, rbx: f.rbx, r11: f.r11, r10: f.r10,
        r9: f.r9, r8: f.r8, rax: f.rax, rcx: f.rcx,
        rdx: f.rdx, rsi: f.rsi, rdi: f.rdi,
        orig_rax: f.err,
        rip: f.rip, cs: f.cs, eflags: f.rflags, rsp: f.rsp, ss: f.ss,
        fs_base: t.fs_base.load(Ordering::Relaxed),
        gs_base: t.gs_base.load(Ordering::Relaxed),
        ds: 0, es: 0, fs: 0, gs: 0,
    }
}

fn write_user_regs(t: &Task, f: &mut TrapFrame, r: &UserRegs) {
    f.r15 = r.r15; f.r14 = r.r14; f.r13 = r.r13; f.r12 = r.r12;
    f.rbp = r.rbp; f.rbx = r.rbx; f.r11 = r.r11; f.r10 = r.r10;
    f.r9 = r.r9; f.r8 = r.r8; f.rax = r.rax; f.rcx = r.rcx;
    f.rdx = r.rdx; f.rsi = r.rsi; f.rdi = r.rdi;
    f.err = r.orig_rax;
    f.rip = r.rip;
    f.cs = UCS as u64;
    f.ss = UDS as u64;
    f.rsp = r.rsp;
    f.rflags = (f.rflags & !RFLAGS_USER_MASK) | (r.eflags & RFLAGS_USER_MASK) | RFLAGS_IF | 2;
    t.fs_base.store(r.fs_base, Ordering::Relaxed);
    t.gs_base.store(r.gs_base, Ordering::Relaxed);
}

fn resume_tracee(me: &Process, pid: i32, mode: ResumeMode, sig: u64) -> KResult<i64> {
    if sig > 64 {
        return Err(EIO);
    }
    let t = require_stopped_tracee(me, pid)?;
    {
        let mut pg = t.ptrace.lock();
        let Some(ref mut ps) = *pg else { return Err(ESRCH) };
        if matches!(mode, ResumeMode::Listen) && !ps.seized {
            return Err(EIO);
        }
        ps.resume_cmd = Some(ResumeCmd { mode, sig: sig as u32 });
    }
    t.ptrace_wq.wake_all();
    sched::wake(&t);
    Ok(0)
}

/// `ptrace(request, pid, addr, data)` — syscall 101.
pub fn sys_ptrace(request: u64, pid: i32, addr: u64, data: u64) -> KResult<i64> {
    let cur = current_arc();
    match request {
        PTRACE_TRACEME => {
            if is_traced(&cur) {
                return Err(EPERM);
            }
            let parent = cur.proc.inner.lock().parent.upgrade().ok_or(EPERM)?;
            attach_task_to(&cur, &parent, false, 0, false)?;
            Ok(0)
        }
        PTRACE_ATTACH | PTRACE_SEIZE => {
            let seized = request == PTRACE_SEIZE;
            if seized {
                if addr != 0 || (data as u32) & !PTRACE_O_MASK != 0 {
                    return Err(EIO);
                }
            }
            let target = cur.proc.pid_ns.find_task(pid).ok_or(ESRCH)?;
            let opts = if seized { data as u32 } else { 0 };
            attach_task_to(&target, &cur.proc, seized, opts, true)?;
            if seized {
                // If target is already in job-control stop, convert it to a ptrace group-stop
                // cleanly when woken or let PTRACE_INTERRUPT/CONT/SYSCALL handle it.
                if target.proc.stopped.load(Ordering::Acquire) != 0 {
                    if let Some(ref mut ps) = *target.ptrace.lock() {
                        ps.interrupt_pending = true;
                    }
                    target.kick_signals();
                    target.proc.stopped.store(0, Ordering::Release);
                    target.proc.stop_wq.wake_all();
                }
            } else {
                signal::send_task(&target, SIGSTOP, None);
            }
            Ok(0)
        }
        PTRACE_DETACH => {
            let sig = data;
            if sig > 64 {
                return Err(EIO);
            }
            let t = require_stopped_tracee(&cur.proc, pid)?;
            detach_task_locked(&t, sig as u32, false);
            Ok(0)
        }
        PTRACE_KILL => {
            let t = find_tracee(&cur.proc, pid)?;
            signal::send_task(&t, SIGKILL, None);
            t.ptrace_wq.wake_all();
            sched::wake(&t);
            Ok(0)
        }
        PTRACE_INTERRUPT => {
            let t = find_tracee(&cur.proc, pid)?;
            let already_stopped_listening = {
                let mut pg = t.ptrace.lock();
                let Some(ref mut ps) = *pg else { return Err(ESRCH) };
                if !ps.seized {
                    return Err(EIO);
                }
                ps.interrupt_pending = true;
                ps.stopped && ps.listening
            };
            t.kick_signals();
            if already_stopped_listening {
                t.ptrace_wq.wake_all();
            }
            sched::wake(&t);
            sched::kick_task_signal(&t);
            Ok(0)
        }
        PTRACE_LISTEN => resume_tracee(&cur.proc, pid, ResumeMode::Listen, 0),
        PTRACE_CONT => resume_tracee(&cur.proc, pid, ResumeMode::Cont, data),
        PTRACE_SYSCALL => resume_tracee(&cur.proc, pid, ResumeMode::Syscall, data),
        PTRACE_SINGLESTEP => resume_tracee(&cur.proc, pid, ResumeMode::SingleStep, data),
        PTRACE_SETOPTIONS => {
            let opts = data as u32;
            if opts & !PTRACE_O_MASK != 0 {
                return Err(EINVAL);
            }
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mut pg = t.ptrace.lock();
            if let Some(ref mut ps) = *pg {
                ps.options = opts;
                Ok(0)
            } else {
                Err(ESRCH)
            }
        }
        PTRACE_GETEVENTMSG => {
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let msg = t.ptrace.lock().as_ref().ok_or(ESRCH)?.eventmsg;
            uaccess::write(data, &msg)?;
            Ok(0)
        }
        PTRACE_GETSIGINFO => {
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let si = t.ptrace.lock().as_ref().ok_or(ESRCH)?.stop_siginfo;
            uaccess::copy_to_user(data, &si.to_bytes())?;
            Ok(0)
        }
        PTRACE_SETSIGINFO => {
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mut raw = [0u8; 128];
            uaccess::copy_from_user(&mut raw, data)?;
            let mut si = SigInfo::default();
            si.signo = i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
            si.errno = i32::from_ne_bytes([raw[4], raw[5], raw[6], raw[7]]);
            si.code = i32::from_ne_bytes([raw[8], raw[9], raw[10], raw[11]]);
            let mut pg = t.ptrace.lock();
            if let Some(ref mut ps) = *pg {
                ps.stop_siginfo = si;
                Ok(0)
            } else {
                Err(ESRCH)
            }
        }
        PTRACE_GETSIGMASK => {
            if addr != 8 {
                return Err(EINVAL);
            }
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mask = t.sig.lock().mask;
            uaccess::write(data, &mask)?;
            Ok(0)
        }
        PTRACE_SETSIGMASK => {
            if addr != 8 {
                return Err(EINVAL);
            }
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mask: u64 = uaccess::read(data)?;
            t.sig.lock().mask = mask & !signal::UNBLOCKABLE;
            Ok(0)
        }
        PTRACE_GET_SYSCALL_INFO => {
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let info = t.ptrace.lock().as_ref().ok_or(ESRCH)?.syscall_info;
            let full_len = info.payload_len();
            let copy_len = (addr as usize).min(full_len);
            if copy_len > 0 {
                let raw = unsafe {
                    core::slice::from_raw_parts(&info as *const PtraceSyscallInfo as *const u8, core::mem::size_of::<PtraceSyscallInfo>())
                };
                uaccess::copy_to_user(data, &raw[..copy_len])?;
            }
            Ok(full_len as i64)
        }
        PTRACE_GETREGS => {
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let regs = {
                let pg = t.ptrace.lock();
                let ps = pg.as_ref().ok_or(ESRCH)?;
                if !ps.stopped || ps.stopped_frame.is_null() {
                    return Err(ESRCH);
                }
                read_user_regs(&t, unsafe { &*ps.stopped_frame })
            };
            uaccess::write(data, &regs)?;
            Ok(0)
        }
        PTRACE_SETREGS => {
            let regs: UserRegs = uaccess::read(data)?;
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mut pg = t.ptrace.lock();
            let ps = pg.as_mut().ok_or(ESRCH)?;
            if !ps.stopped || ps.stopped_frame.is_null() {
                return Err(ESRCH);
            }
            write_user_regs(&t, unsafe { &mut *ps.stopped_frame }, &regs);
            ps.regs_dirty = true;
            Ok(0)
        }
        PTRACE_GETFPREGS => {
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mut fpu = [0u8; 512];
            {
                let pg = t.ptrace.lock();
                let ps = pg.as_ref().ok_or(ESRCH)?;
                if !ps.stopped { return Err(ESRCH); }
                unsafe { core::ptr::copy_nonoverlapping(t.fpu_ptr() as *const u8, fpu.as_mut_ptr(), 512); }
            }
            uaccess::copy_to_user(data, &fpu)?;
            Ok(0)
        }
        PTRACE_SETFPREGS => {
            let mut fpu = [0u8; 512];
            uaccess::copy_from_user(&mut fpu, data)?;
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mut pg = t.ptrace.lock();
            let ps = pg.as_mut().ok_or(ESRCH)?;
            if !ps.stopped { return Err(ESRCH); }
            unsafe { core::ptr::copy_nonoverlapping(fpu.as_ptr(), t.fpu_ptr() as *mut u8, 512); }
            ps.fpu_dirty = true;
            Ok(0)
        }
        PTRACE_GETREGSET | PTRACE_SETREGSET => {
            let is_set = request == PTRACE_SETREGSET;
            let iov: [u64; 2] = uaccess::read(data)?;
            let (base, len) = (iov[0], iov[1] as usize);
            let t = require_stopped_tracee(&cur.proc, pid)?;
            match addr {
                NT_PRSTATUS => {
                    let sz = core::mem::size_of::<UserRegs>();
                    if is_set {
                        if len < sz { return Err(EINVAL); }
                        let regs: UserRegs = uaccess::read(base)?;
                        let mut pg = t.ptrace.lock();
                        let ps = pg.as_mut().ok_or(ESRCH)?;
                        if !ps.stopped || ps.stopped_frame.is_null() { return Err(ESRCH); }
                        write_user_regs(&t, unsafe { &mut *ps.stopped_frame }, &regs);
                        ps.regs_dirty = true;
                        uaccess::write(data + 8, &(sz as u64))?;
                    } else {
                        let copy_len = len.min(sz);
                        let regs = {
                            let pg = t.ptrace.lock();
                            let ps = pg.as_ref().ok_or(ESRCH)?;
                            if !ps.stopped || ps.stopped_frame.is_null() { return Err(ESRCH); }
                            read_user_regs(&t, unsafe { &*ps.stopped_frame })
                        };
                        let raw = unsafe { core::slice::from_raw_parts(&regs as *const UserRegs as *const u8, sz) };
                        if copy_len > 0 { uaccess::copy_to_user(base, &raw[..copy_len])?; }
                        uaccess::write(data + 8, &(copy_len as u64))?;
                    }
                    Ok(0)
                }
                NT_PRFPREG | NT_X86_XSTATE => {
                    let sz = if addr == NT_PRFPREG { 512 } else { super::xsave_size() };
                    let copy_len = len.min(sz);
                    if is_set {
                        let mut buf = vec![0u8; copy_len];
                        if copy_len > 0 { uaccess::copy_from_user(&mut buf, base)?; }
                        let mut pg = t.ptrace.lock();
                        let ps = pg.as_mut().ok_or(ESRCH)?;
                        if !ps.stopped { return Err(ESRCH); }
                        unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), t.fpu_ptr() as *mut u8, copy_len); }
                        ps.fpu_dirty = true;
                        uaccess::write(data + 8, &(copy_len as u64))?;
                    } else {
                        let mut buf = vec![0u8; copy_len];
                        {
                            let pg = t.ptrace.lock();
                            let ps = pg.as_ref().ok_or(ESRCH)?;
                            if !ps.stopped { return Err(ESRCH); }
                            unsafe { core::ptr::copy_nonoverlapping(t.fpu_ptr() as *const u8, buf.as_mut_ptr(), copy_len); }
                        }
                        if copy_len > 0 { uaccess::copy_to_user(base, &buf)?; }
                        uaccess::write(data + 8, &(copy_len as u64))?;
                    }
                    Ok(0)
                }
                _ => Err(EINVAL),
            }
        }
        PTRACE_PEEKTEXT | PTRACE_PEEKDATA => {
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mm = tracee_memory(&cur.proc, &t)?;
            let mut word = [0u8; 8];
            let n = mm.access_remote(addr, &mut word, false, true).map_err(|_| EIO)?;
            if n < 8 {
                return Err(EIO);
            }
            // Linux raw syscall ABI: write the 64-bit word to `*data` and return 0.
            uaccess::copy_to_user(data, &word)?;
            Ok(0)
        }
        PTRACE_POKETEXT | PTRACE_POKEDATA => {
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mm = tracee_memory(&cur.proc, &t)?;
            let mut word = data.to_ne_bytes();
            let n = mm.access_remote(addr, &mut word, true, true).map_err(|_| EIO)?;
            if n < 8 {
                return Err(EIO);
            }
            Ok(0)
        }
        PTRACE_PEEKUSR => {
            if addr & 7 != 0 || addr >= 912 {
                return Err(EIO);
            }
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let val = {
                let pg = t.ptrace.lock();
                let ps = pg.as_ref().ok_or(ESRCH)?;
                if !ps.stopped || ps.stopped_frame.is_null() { return Err(ESRCH); }
                if addr < core::mem::size_of::<UserRegs>() as u64 {
                    let regs = read_user_regs(&t, unsafe { &*ps.stopped_frame });
                    let words: &[u64; 27] = unsafe { &*(&regs as *const UserRegs as *const [u64; 27]) };
                    words[(addr / 8) as usize]
                } else if addr >= 848 {
                    ps.debugregs[((addr - 848) / 8) as usize]
                } else {
                    0
                }
            };
            uaccess::write(data, &val)?;
            Ok(0)
        }
        PTRACE_POKEUSR => {
            if addr & 7 != 0 || addr >= 912 {
                return Err(EIO);
            }
            let t = require_stopped_tracee(&cur.proc, pid)?;
            let mut pg = t.ptrace.lock();
            let ps = pg.as_mut().ok_or(ESRCH)?;
            if !ps.stopped || ps.stopped_frame.is_null() { return Err(ESRCH); }
            if addr < core::mem::size_of::<UserRegs>() as u64 {
                let mut regs = read_user_regs(&t, unsafe { &*ps.stopped_frame });
                let words: &mut [u64; 27] = unsafe { &mut *(&mut regs as *mut UserRegs as *mut [u64; 27]) };
                words[(addr / 8) as usize] = data;
                write_user_regs(&t, unsafe { &mut *ps.stopped_frame }, &regs);
                ps.regs_dirty = true;
            } else if addr >= 848 {
                ps.debugregs[((addr - 848) / 8) as usize] = data;
            }
            Ok(0)
        }
        _ => Err(EIO),
    }
}

/// `process_vm_readv` (310) / `process_vm_writev` (311).
pub fn sys_process_vm_rw(
    pid: i32,
    lvec_ptr: u64,
    liovcnt: u64,
    rvec_ptr: u64,
    riovcnt: u64,
    flags: u64,
    write: bool,
) -> KResult<i64> {
    if flags != 0 || liovcnt > 1024 || riovcnt > 1024 {
        return Err(EINVAL);
    }
    let cur = current();
    let target = cur.proc.pid_ns.find_task(pid).ok_or(ESRCH)?;
    let target_mm = access_snapshot(&target.proc, AccessMode::Real, || target.mm())?;

    let mut lvecs = vec![(0u64, 0usize); liovcnt as usize];
    for i in 0..liovcnt as usize {
        let e: [u64; 2] = uaccess::read(lvec_ptr + (i as u64) * 16)?;
        if (e[1] as isize) < 0 { return Err(EINVAL); }
        lvecs[i] = (e[0], e[1] as usize);
    }
    let mut rvecs = vec![(0u64, 0usize); riovcnt as usize];
    for i in 0..riovcnt as usize {
        let e: [u64; 2] = uaccess::read(rvec_ptr + (i as u64) * 16)?;
        if (e[1] as isize) < 0 { return Err(EINVAL); }
        rvecs[i] = (e[0], e[1] as usize);
    }

    let mut total = 0usize;
    let mut li = 0usize;
    let mut loff = 0usize;
    let mut ri = 0usize;
    let mut roff = 0usize;
    let mut scratch = [0u8; 4096];

    while li < lvecs.len() && ri < rvecs.len() {
        let (lbase, llen) = lvecs[li];
        let (rbase, rlen) = rvecs[ri];
        if loff >= llen { li += 1; loff = 0; continue; }
        if roff >= rlen { ri += 1; roff = 0; continue; }
        let chunk = (llen - loff).min(rlen - roff).min(scratch.len());
        let laddr = lbase.wrapping_add(loff as u64);
        let raddr = rbase.wrapping_add(roff as u64);
        if write {
            if uaccess::copy_from_user(&mut scratch[..chunk], laddr).is_err() {
                if total == 0 { return Err(EFAULT); }
                break;
            }
            match target_mm.access_remote(raddr, &mut scratch[..chunk], true, false) {
                Ok(n) => {
                    total += n;
                    loff += n;
                    roff += n;
                    if n < chunk { break; }
                }
                Err(e) => {
                    if total == 0 { return Err(e); }
                    break;
                }
            }
        } else {
            match target_mm.access_remote(raddr, &mut scratch[..chunk], false, false) {
                Ok(n) => {
                    if uaccess::copy_to_user(laddr, &scratch[..n]).is_err() {
                        if total == 0 { return Err(EFAULT); }
                        break;
                    }
                    total += n;
                    loff += n;
                    roff += n;
                    if n < chunk { break; }
                }
                Err(e) => {
                    if total == 0 { return Err(e); }
                    break;
                }
            }
        }
    }
    Ok(total as i64)
}
