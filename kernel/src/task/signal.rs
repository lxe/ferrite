//! POSIX signals with Linux x86_64 rt_sigframe layout.
use alloc::sync::Arc;
use core::sync::atomic::Ordering;
use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::mm::uaccess;
use super::process::{self, Process};
use super::*;

pub const SIGHUP: u32 = 1; pub const SIGINT: u32 = 2; pub const SIGQUIT: u32 = 3; pub const SIGILL: u32 = 4;
pub const SIGTRAP: u32 = 5; pub const SIGABRT: u32 = 6; pub const SIGBUS: u32 = 7; pub const SIGFPE: u32 = 8;
pub const SIGKILL: u32 = 9; pub const SIGUSR1: u32 = 10; pub const SIGSEGV: u32 = 11; pub const SIGUSR2: u32 = 12;
pub const SIGPIPE: u32 = 13; pub const SIGALRM: u32 = 14; pub const SIGTERM: u32 = 15; pub const SIGSTKFLT: u32 = 16;
pub const SIGCHLD: u32 = 17; pub const SIGCONT: u32 = 18; pub const SIGSTOP: u32 = 19; pub const SIGTSTP: u32 = 20;
pub const SIGTTIN: u32 = 21; pub const SIGTTOU: u32 = 22; pub const SIGURG: u32 = 23; pub const SIGXCPU: u32 = 24;
pub const SIGXFSZ: u32 = 25; pub const SIGVTALRM: u32 = 26; pub const SIGPROF: u32 = 27; pub const SIGWINCH: u32 = 28;
pub const SIGIO: u32 = 29; pub const SIGPWR: u32 = 30; pub const SIGSYS: u32 = 31;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;
pub const SA_NOCLDSTOP: u64 = 1;
pub const SA_NOCLDWAIT: u64 = 2;
pub const SA_SIGINFO: u64 = 4;
pub const SA_RESTORER: u64 = 0x0400_0000;
pub const SA_ONSTACK: u64 = 0x0800_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;

pub const UNBLOCKABLE: u64 = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));
#[inline] pub const fn bit(sig: u32) -> u64 { 1 << (sig - 1) }

#[derive(Clone, Copy, Default, Debug)]
#[repr(C)]
pub struct SigAction { pub handler: u64, pub flags: u64, pub restorer: u64, pub mask: u64 }

/// Kernel-side siginfo (serialized to the 128-byte Linux layout on delivery).
#[derive(Clone, Copy, Default, Debug)]
pub struct SigInfo {
    pub signo: i32,
    pub errno: i32,
    pub code: i32,
    pub pid: i32,
    pub uid: u32,
    pub status: i32,
    pub addr: u64,
    pub value: u64,
    pub timerid: i32,
    pub overrun: i32,
    pub syscall: i32,
    pub arch: u32,
}

impl SigInfo {
    pub fn to_bytes(&self) -> [u8; 128] {
        let mut b = [0u8; 128];
        b[0..4].copy_from_slice(&self.signo.to_ne_bytes());
        b[4..8].copy_from_slice(&self.errno.to_ne_bytes());
        b[8..12].copy_from_slice(&self.code.to_ne_bytes());
        match self.signo as u32 {
            SIGSEGV | SIGBUS | SIGILL | SIGFPE | SIGTRAP => b[16..24].copy_from_slice(&self.addr.to_ne_bytes()),
            SIGSYS => {
                b[16..24].copy_from_slice(&self.addr.to_ne_bytes());
                b[24..28].copy_from_slice(&self.syscall.to_ne_bytes());
                b[28..32].copy_from_slice(&self.arch.to_ne_bytes());
            }
            SIGCHLD => {
                b[16..20].copy_from_slice(&self.pid.to_ne_bytes());
                b[20..24].copy_from_slice(&self.uid.to_ne_bytes());
                b[24..28].copy_from_slice(&self.status.to_ne_bytes());
            }
            _ if self.code == -2 => { // SI_TIMER
                b[16..20].copy_from_slice(&self.timerid.to_ne_bytes());
                b[20..24].copy_from_slice(&self.overrun.to_ne_bytes());
                b[24..32].copy_from_slice(&self.value.to_ne_bytes());
            }
            _ => {
                b[16..20].copy_from_slice(&self.pid.to_ne_bytes());
                b[20..24].copy_from_slice(&self.uid.to_ne_bytes());
                b[24..32].copy_from_slice(&self.value.to_ne_bytes());
            }
        }
        b
    }
}

#[derive(PartialEq)]
enum Default_ { Term, Ign, Core, Stop, Cont }
fn default_action(sig: u32) -> Default_ {
    match sig {
        SIGCHLD | SIGURG | SIGWINCH => Default_::Ign,
        SIGCONT => Default_::Cont,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => Default_::Stop,
        SIGQUIT | SIGILL | SIGTRAP | SIGABRT | SIGBUS | SIGFPE | SIGSEGV | SIGXCPU | SIGXFSZ | SIGSYS => Default_::Core,
        _ => Default_::Term,
    }
}

fn is_ignored(p: &Process, sig: u32) -> bool {
    let a = p.sigactions.lock()[(sig - 1) as usize];
    a.handler == SIG_IGN || (a.handler == SIG_DFL && default_action(sig) == Default_::Ign)
}

fn default_info_for(target: &Process, sig: u32) -> SigInfo {
    let cur = current();
    let pid = cur.proc.pid_in_ns(&target.pid_ns);
    let uid = target.user_ns().from_kuid(cur.proc.creds().uid);
    SigInfo { signo: sig as i32, code: 0, pid, uid, ..Default::default() }
}

/// True if `p` is PID 1 in its PidNs and `sig` should be ignored when sent from
/// within `p`'s own PidNs (unless `p` installed a catchable handler).
fn pid1_protected(p: &Process, sig: u32, from_ancestor: bool) -> bool {
    if p.vpid != 1 || from_ancestor {
        return false;
    }
    let a = p.sigactions.lock()[(sig - 1) as usize];
    // SIGKILL/SIGSTOP are ignored by PID 1 unless sent from an ancestor PidNs.
    // Other signals with SIG_DFL whose default action is Term/Core/Stop are ignored.
    if sig == SIGKILL || sig == SIGSTOP {
        return true;
    }
    a.handler == SIG_DFL && matches!(default_action(sig), Default_::Term | Default_::Core | Default_::Stop)
}

/// Synchronous `SIGSYS` forced by `SECCOMP_RET_TRAP`. If `SIGSYS` is blocked or
/// ignored, Linux resets it to `SIG_DFL` and unblocks it so the task terminates.
pub fn force_seccomp_sigsys(t: &Arc<Task>, info: SigInfo) {
    let mut act = t.proc.sigactions.lock()[(SIGSYS - 1) as usize];
    let mut s = t.sig.lock();
    if act.handler == SIG_IGN || (s.mask & bit(SIGSYS)) != 0 {
        act.handler = SIG_DFL;
        t.proc.sigactions.lock()[(SIGSYS - 1) as usize] = act;
        s.mask &= !bit(SIGSYS);
    }
    s.pending |= bit(SIGSYS);
    s.set_info(SIGSYS, info);
    drop(s);
    t.kick_signals();
}

/// Process-directed signal.
pub fn send_proc(p: &Arc<Process>, sig: u32, info: Option<SigInfo>) {
    send_proc_ex(p, sig, info, false);
}

/// Process-directed signal with explicit `from_ancestor` flag (allows host/outer
/// PidNs to deliver `SIGKILL`/`SIGSTOP` to a child PidNs's PID 1).
pub fn send_proc_ex(p: &Arc<Process>, sig: u32, info: Option<SigInfo>, from_ancestor: bool) {
    if sig == 0 { return }
    if pid1_protected(p, sig, from_ancestor) { return }
    if sig == SIGCONT || sig == SIGKILL { continue_proc(p); }
    if matches!(sig, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU) {
        p.shared_pending.fetch_and(!bit(SIGCONT), Ordering::AcqRel);
    }
    if sig == SIGCONT {
        p.shared_pending.fetch_and(!(bit(SIGSTOP) | bit(SIGTSTP) | bit(SIGTTIN) | bit(SIGTTOU)), Ordering::AcqRel);
    }
    let ignored = is_ignored(p, sig) && sig != SIGKILL;
    let si = info.unwrap_or_else(|| default_info_for(p, sig));
    // Fast path for single-threaded self-signal (avoids Vec heap alloc, Arc clones, and self-wake).
    let cur = current();
    if core::ptr::eq(&*cur.proc, &**p) {
        let single = p.inner.lock().threads.len() <= 1;
        if single {
            let mut s = cur.sig.lock();
            if ignored && !ptrace::is_traced(cur) && s.mask & bit(sig) == 0 { return }
            if sig >= 32 { s.rt_queue.push((sig, si)); }
            s.set_info(sig, si);
            drop(s);
            p.shared_pending.fetch_or(bit(sig), Ordering::AcqRel);
            cur.kick_signals();
            crate::syscall::poll::SIGNAL_WQ.wake_all();
            return;
        }
    }
    let threads: alloc::vec::Vec<Arc<Task>> = p.inner.lock().threads.clone();
    if ignored {
        let any_blocked_or_traced = threads.iter().any(|t| ptrace::is_traced(t) || t.sig.lock().mask & bit(sig) != 0);
        if !any_blocked_or_traced { return }
    }
    if let Some(t) = threads.first() {
        let mut s = t.sig.lock();
        if sig >= 32 { s.rt_queue.push((sig, si)); }
        s.set_info(sig, si);
    }
    p.shared_pending.fetch_or(bit(sig), Ordering::AcqRel);
    for t in threads.iter() { t.kick_signals(); }
    crate::syscall::poll::SIGNAL_WQ.wake_all();
    // wake a thread that does not block it (and kick it via IPI if spinning on another CPU)
    for t in threads.iter() {
        let unblocked = t.sig.lock().mask & bit(sig) == 0 || sig == SIGKILL;
        if unblocked {
            if !core::ptr::eq(&**t, cur) {
                super::sched::wake(t);
                super::sched::kick_task_signal(t);
            }
            if sig != SIGKILL { break }
        }
    }
}

/// Thread-directed signal.
pub fn send_task(t: &Arc<Task>, sig: u32, info: Option<SigInfo>) {
    if sig == 0 { return }
    if sig == SIGCONT || sig == SIGKILL { continue_proc(&t.proc); }
    let ignored = is_ignored(&t.proc, sig) && sig != SIGKILL;
    let si = info.unwrap_or_else(|| default_info_for(&t.proc, sig));
    {
        let mut s = t.sig.lock();
        if ignored && !ptrace::is_traced(t) && s.mask & bit(sig) == 0 { return }
        if sig >= 32 { s.rt_queue.push((sig, si)); }
        s.set_info(sig, si);
        s.pending |= bit(sig);
    }
    t.kick_signals();
    crate::syscall::poll::SIGNAL_WQ.wake_all();
    if !core::ptr::eq(&**t, current()) {
        super::sched::wake(t);
        super::sched::kick_task_signal(t);
    }
}

fn continue_proc(p: &Arc<Process>) {
    if p.stopped.swap(0, Ordering::AcqRel) != 0 {
        let par = {
            let mut pi = p.inner.lock();
            pi.stop_report = Some(0xffff);
            pi.parent.upgrade()
        };
        p.stop_wq.wake_all();
        if let Some(par) = par { par.child_wq.wake_all(); }
    }
}

fn can_signal(cur: &Process, target: &Process) -> bool {
    let cur_uns = cur.user_ns();
    let tgt_uns = target.user_ns();
    if crate::ns::ns_capable(&cur_uns, cur.keuid(), cur.cap_eff(), &tgt_uns, crate::ns::CAP_KILL) {
        return true;
    }
    let c = cur.creds();
    let tc = target.creds();
    c.uid == tc.uid || c.uid == tc.suid || c.euid == tc.uid || c.euid == tc.suid
}

pub fn kill(pid: i32, sig: u32) -> KResult<()> {
    if sig > 64 { return Err(EINVAL) }
    let cur = current();
    if pid == cur.proc.vpid {
        send_proc(&cur.proc, sig, None);
        return Ok(());
    }
    if pid > 0 {
        let p = cur.proc.pid_ns.find_proc(pid).ok_or(ESRCH)?;
        if !can_signal(&cur.proc, &p) { return Err(EPERM) }
        if p.inner.lock().exit_status.is_some() { return Ok(()) }
        let from_anc = crate::ns::PidNs::is_ancestor_of(&cur.proc.pid_ns, &p.pid_ns);
        send_proc_ex(&p, sig, None, from_anc);
        return Ok(());
    }
    let pgid = if pid == 0 { cur.proc.pgid_in_ns(&cur.proc.pid_ns) } else if pid == -1 { -1 } else { -pid };
    let mut any = false;
    let mut perm = false;
    for (vpid, p) in cur.proc.pid_ns.all_procs() {
        if p.inner.lock().exit_status.is_some() { continue }
        if pgid == -1 { if vpid == 1 || vpid == cur.proc.vpid { continue } }
        else if p.pgid_in_ns(&cur.proc.pid_ns) != pgid { continue }
        any = true;
        if can_signal(&cur.proc, &p) {
            let from_anc = crate::ns::PidNs::is_ancestor_of(&cur.proc.pid_ns, &p.pid_ns);
            send_proc_ex(&p, sig, None, from_anc);
            perm = true;
        }
    }
    if perm { Ok(()) } else if any { Err(EPERM) } else { Err(ESRCH) }
}

/// Synchronous fault → signal.
pub fn force(f: &TrapFrame, sig: u32, code: i32, addr: u64) {
    let cur = current_arc();
    let info = SigInfo { signo: sig as i32, code, addr, ..Default::default() };
    // a blocked or ignored synchronous signal kills the process (Linux semantics)
    {
        let mut acts = cur.proc.sigactions.lock();
        let a = &mut acts[(sig - 1) as usize];
        let blocked = cur.sig.lock().mask & bit(sig) != 0;
        if blocked || a.handler == SIG_IGN { a.handler = SIG_DFL; cur.sig.lock().mask &= !bit(sig); }
    }
    let _ = f;
    let mut s = cur.sig.lock();
    s.set_info(sig, info);
    s.pending |= bit(sig);
    cur.kick_signals();
}

pub fn force_segv(f: &TrapFrame, addr: u64, maperr: bool) {
    force(f, SIGSEGV, if maperr { 1 } else { 2 }, addr);
}

/// CPU exception from user mode → signal; from kernel → uaccess fixup or panic.
pub fn exception(f: &mut TrapFrame) {
    if !f.from_user() {
        // Defense in depth: a non-canonical user pointer in uaccess raises #GP (13).
        if f.vector == 13 {
            if let Some(fix) = uaccess::fixup_nofault(f.rip).or_else(|| uaccess::fixup_for(f.rip)) {
                f.rip = fix;
                return;
            }
        }
        panic!("kernel exception {} err={:#x} rip={:#x} rsp={:#x}", f.vector, f.err, f.rip, f.rsp);
    }
    let (sig, code) = match f.vector {
        0 => (SIGFPE, 1),          // FPE_INTDIV
        1 => {
            // #DB single-step / debug trap: clear RFLAGS.TF so tracee doesn't loop.
            f.rflags &= !(1 << 8);
            current().syscall_work.fetch_and(!SW_PTRACE_SINGLESTEP, Ordering::Release);
            (SIGTRAP, 2)           // TRAP_TRACE
        }
        3 => (SIGTRAP, 1),         // TRAP_BRKPT (INT3)
        4 => (SIGSEGV, 128),
        5 => (SIGSEGV, 128),
        6 => (SIGILL, 2),          // ILL_ILLOPN
        7 => (SIGSEGV, 128),
        13 => (SIGSEGV, 128),      // SI_KERNEL
        16 => (SIGFPE, 0),
        17 => (SIGBUS, 2),
        19 => (SIGFPE, simd_code()),
        _ => (SIGSEGV, 128),
    };
    force(f, sig, code, if sig == SIGSEGV { 0 } else { f.rip });
}
fn simd_code() -> i32 { 7 } // FPE_FLTINV approximation

const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
const FP_XSTATE_MAGIC2: u32 = 0x4650_5845;

/// Deliver one pending signal. Returns true if something was done.
/// The exits below never return, so `cur` is dropped before each of them: a
/// reference held across one keeps the task, its kernel stack and its FPU
/// state allocated forever.
pub fn deliver(f: &mut TrapFrame) -> bool {
    let cur = current_arc();
    if cur.exec_killed.load(Ordering::Acquire) {
        drop(cur);
        process::exit_thread(0);
    }
    let (sig, info) = loop {
        let mut s = cur.sig.lock();
        let shared = cur.proc.shared_pending.load(Ordering::Acquire);
        let ready = (s.pending | shared) & (!s.mask | UNBLOCKABLE);
        if ready == 0 { return false }
        // synchronous signals first, then lowest number
        let sync_mask = bit(SIGSEGV) | bit(SIGBUS) | bit(SIGILL) | bit(SIGFPE) | bit(SIGTRAP) | bit(SIGSYS);
        let pick = if ready & sync_mask & s.pending != 0 { ready & sync_mask & s.pending } else { ready };
        let sig = pick.trailing_zeros() + 1;
        let from_thread = (s.pending & bit(sig)) != 0;
        let si = if sig >= 32 {
            if let Some(idx) = s.rt_queue.iter().position(|(x, _)| *x == sig) {
                let (_, info) = s.rt_queue.remove(idx);
                let more = s.rt_queue.iter().any(|(x, _)| *x == sig);
                if !more {
                    if from_thread {
                        s.pending &= !bit(sig);
                    } else {
                        let prev = cur.proc.shared_pending.fetch_and(!bit(sig), Ordering::AcqRel);
                        if prev & bit(sig) == 0 { continue }
                    }
                }
                info
            } else {
                if from_thread {
                    s.pending &= !bit(sig);
                } else {
                    let prev = cur.proc.shared_pending.fetch_and(!bit(sig), Ordering::AcqRel);
                    if prev & bit(sig) == 0 { continue }
                }
                s.take_info(sig)
            }
        } else {
            if from_thread {
                s.pending &= !bit(sig);
            } else {
                // Atomically claim the process-wide signal so only one thread delivers it.
                let prev = cur.proc.shared_pending.fetch_and(!bit(sig), Ordering::AcqRel);
                if prev & bit(sig) == 0 { continue }
            }
            let mut info = s.take_info(sig);
            if info.signo == 0 { info.signo = sig as i32; }
            info
        };
        break (sig, si);
    };
    let (sig, info) = if ptrace::is_traced(&cur) && sig != SIGKILL {
        match ptrace::on_signal_deliver(&cur, f, sig, info) {
            Some(pair) => pair,
            None => return true,
        }
    } else {
        (sig, info)
    };
    let act = cur.proc.sigactions.lock()[(sig - 1) as usize];
    let in_syscall = f.vector == u64::MAX;
    if act.handler == SIG_IGN || (act.handler == SIG_DFL && default_action(sig) == Default_::Ign) || (act.handler == SIG_DFL && default_action(sig) == Default_::Cont) {
        return true;
    }
    if act.handler == SIG_DFL {
        match default_action(sig) {
            Default_::Stop => {
                do_stop(&cur, sig);
                return true;
            }
            Default_::Core => { drop(cur); process::exit_group_with_frame(sig as i32 | 0x80, Some(f)) }
            _ => { drop(cur); process::exit_group_with_frame(sig as i32, Some(f)) }
        }
    }
    // syscall restart handling
    if in_syscall {
        let r = f.rax as i64;
        if r == -(ERESTARTSYS.0 as i64) {
            if act.flags & SA_RESTART != 0 { f.rax = f.err; f.rip -= 2; } else { f.rax = (-(EINTR.0 as i64)) as u64; }
        } else if r == -(ERESTARTNOHAND.0 as i64) || r == -(ERESTART_RESTARTBLOCK.0 as i64) {
            f.rax = (-(EINTR.0 as i64)) as u64;
        } else if r == -(ERESTARTNOINTR.0 as i64) {
            f.rax = f.err; f.rip -= 2;
        }
        f.vector = 0;
    }
    if setup_frame(&cur, f, sig, &act, &info).is_err() {
        drop(cur);
        process::exit_group(SIGSEGV as i32 | 0x80);
    }
    if act.flags & SA_RESETHAND != 0 {
        cur.proc.sigactions.lock()[(sig - 1) as usize].handler = SIG_DFL;
    }
    true
}

fn do_stop(cur: &Arc<Task>, sig: u32) {
    let p = cur.proc.clone();
    p.stopped.store(sig, Ordering::Release);
    let par = {
        let mut pi = p.inner.lock();
        pi.stop_report = Some(0x7f | ((sig as i32) << 8));
        pi.parent.upgrade()
    };
    if let Some(par) = par {
        let act = par.sigactions.lock()[(SIGCHLD - 1) as usize];
        if act.flags & SA_NOCLDSTOP == 0 {
            let info = SigInfo { signo: SIGCHLD as i32, code: 5, pid: p.pid_in_ns(&par.pid_ns), status: sig as i32, ..Default::default() };
            send_proc(&par, SIGCHLD, Some(info));
        }
        par.child_wq.wake_all();
    }
    let _ = super::wait::wait_until(&[&p.stop_wq], None, || {
        if p.stopped.load(Ordering::Acquire) == 0 || cur.sig.lock().pending & bit(SIGKILL) != 0 { Some(()) } else { None }
    });
    // an ERESTARTSYS here just means a signal arrived; loop in exit_to_user handles it
}

fn setup_frame(cur: &Task, f: &mut TrapFrame, sig: u32, act: &SigAction, info: &SigInfo) -> KResult<()> {
    let (mask, alt) = { let s = cur.sig.lock(); (s.saved_mask.unwrap_or(s.mask), s.altstack) };
    // The program chose these addresses. The arithmetic may wrap; copy_to_user refuses the result.
    let mut sp = f.rsp;
    let on_alt = sp > alt.0 && sp - alt.0 <= alt.1;
    if act.flags & SA_ONSTACK != 0 && alt.2 & 2 == 0 && !on_alt {
        sp = alt.0.wrapping_add(alt.1);
    } else {
        sp = sp.wrapping_sub(128); // red zone
    }
    // FP state: full XSAVE image + MAGIC2 trailer, described in sw_reserved (Linux layout)
    let xs = super::xsave_size();
    sp = sp.wrapping_sub(xs as u64 + 4) & !63;
    let fp_addr = sp;
    let mut img = FpuArea([0; XSAVE_MAX]);
    cur.save_fpu_into(&mut img);
    img.0[464..468].copy_from_slice(&FP_XSTATE_MAGIC1.to_ne_bytes());
    img.0[468..472].copy_from_slice(&((xs + 4) as u32).to_ne_bytes());
    img.0[472..480].copy_from_slice(&super::XCR0.to_ne_bytes());
    img.0[480..484].copy_from_slice(&(xs as u32).to_ne_bytes());
    img.0[xs..xs + 4].copy_from_slice(&FP_XSTATE_MAGIC2.to_ne_bytes());
    uaccess::copy_to_user(fp_addr, &img.0[..xs + 4])?;
    // rt_sigframe: pretcode(8) + ucontext(304) + siginfo(128)
    const FRAME: u64 = 8 + 304 + 128;
    sp = (sp.wrapping_sub(FRAME) & !15).wrapping_sub(8);
    let mut b = [0u8; FRAME as usize];
    let put = |b: &mut [u8], off: usize, v: u64| b[off..off + 8].copy_from_slice(&v.to_ne_bytes());
    put(&mut b, 0, act.restorer);
    // ucontext at 8
    let uc = 8;
    put(&mut b, uc, 1 | 2 | 4); // UC_FP_XSTATE | UC_SIGCONTEXT_SS | UC_STRICT_RESTORE_SS
    put(&mut b, uc + 8, 0);
    put(&mut b, uc + 16, alt.0);
    b[uc + 24..uc + 28].copy_from_slice(&(if on_alt { 1i32 } else if alt.1 == 0 { 2 } else { 0 }).to_ne_bytes());
    put(&mut b, uc + 32, alt.1);
    // sigcontext at uc+40
    let sc = uc + 40;
    let regs = [f.r8, f.r9, f.r10, f.r11, f.r12, f.r13, f.r14, f.r15, f.rdi, f.rsi, f.rbp, f.rbx, f.rdx, f.rax, f.rcx, f.rsp, f.rip, f.rflags];
    for (i, r) in regs.iter().enumerate() { put(&mut b, sc + i * 8, *r); }
    let segs: u64 = (f.cs & 0xffff) | ((f.ss & 0xffff) << 48);
    put(&mut b, sc + 144, segs);
    put(&mut b, sc + 152, if f.vector == 14 { f.err } else { 0 }); // err
    put(&mut b, sc + 160, if f.vector == u64::MAX { 0 } else { f.vector }); // trapno
    put(&mut b, sc + 168, mask);
    put(&mut b, sc + 176, info.addr);
    put(&mut b, sc + 184, fp_addr);
    // uc_sigmask at uc + 40 + 256
    put(&mut b, uc + 40 + 256, mask);
    // siginfo at 8 + 304
    b[312..440].copy_from_slice(&info.to_bytes());
    uaccess::copy_to_user(sp, &b)?;

    f.rsp = sp;
    f.rip = act.handler;
    f.rdi = sig as u64;
    f.rsi = sp + 312;
    f.rdx = sp + 8;
    f.rax = 0;
    f.rflags &= !((1 << 8) | (1 << 10) | (1 << 18)); // TF, DF, AC
    f.cs = crate::arch::gdt::UCS as u64;
    f.ss = crate::arch::gdt::UDS as u64;
    {
        let mut s = cur.sig.lock();
        s.saved_mask = None;
        s.mask |= act.mask;
        if act.flags & SA_NODEFER == 0 { s.mask |= bit(sig); }
        s.mask &= !UNBLOCKABLE;
    }
    // fresh FPU state for the handler (no FS/GS touch needed)
    cur.reset_fpu_live();
    Ok(())
}

pub fn sigreturn(f: &mut TrapFrame) -> KResult<u64> {
    let cur = current();
    let frame = f.rsp.wrapping_sub(8);
    let mut b = [0u8; 440];
    uaccess::copy_from_user(&mut b, frame)?;
    let get = |off: usize| {
        b.get(off..off + 8)
            .and_then(|s| s.try_into().ok())
            .map(u64::from_ne_bytes)
            .unwrap_or(0)
    };
    let sc = 8 + 40;
    f.r8 = get(sc); f.r9 = get(sc + 8); f.r10 = get(sc + 16); f.r11 = get(sc + 24);
    f.r12 = get(sc + 32); f.r13 = get(sc + 40); f.r14 = get(sc + 48); f.r15 = get(sc + 56);
    f.rdi = get(sc + 64); f.rsi = get(sc + 72); f.rbp = get(sc + 80); f.rbx = get(sc + 88);
    f.rdx = get(sc + 96); f.rax = get(sc + 104); f.rcx = get(sc + 112); f.rsp = get(sc + 120);
    f.rip = get(sc + 128);
    let user_flags = 0x40dd5; // CF PF AF ZF SF TF DF OF AC... (FIX_EFLAGS)
    f.rflags = (f.rflags & !user_flags) | (get(sc + 136) & user_flags) | (1 << 9);
    f.cs = crate::arch::gdt::UCS as u64;
    f.ss = crate::arch::gdt::UDS as u64;
    let fp = get(sc + 184);
    if fp != 0 {
        let xs = super::xsave_size();
        let mut area = FpuArea([0; super::XSAVE_MAX]);
        uaccess::copy_from_user(&mut area.0[..xs], fp)?;
        let magic1 = area.0.get(464..468).and_then(|s| s.try_into().ok()).map(u32::from_ne_bytes).unwrap_or(0);
        if magic1 != FP_XSTATE_MAGIC1 {
            // legacy-only image: mark x87+SSE present, AVX in init state
            area.0[512..xs].fill(0);
            area.0[512..520].copy_from_slice(&3u64.to_ne_bytes());
        }
        // sanitize: MXCSR reserved bits, XSAVE header (xstate_bv within XCR0, no compaction, reserved zero)
        let mx = area.0.get(24..28).and_then(|s| s.try_into().ok()).map(u32::from_ne_bytes).unwrap_or(0) & 0xffff;
        area.0[24..28].copy_from_slice(&mx.to_ne_bytes());
        let bv = area.0.get(512..520).and_then(|s| s.try_into().ok()).map(u64::from_ne_bytes).unwrap_or(0) & super::XCR0;
        area.0[512..576].fill(0);
        area.0[512..520].copy_from_slice(&bv.to_ne_bytes());
        area.0[464..512].fill(0);
        cur.restore_fpu_from(&area);
    }
    let mask = get(8 + 40 + 256);
    cur.sig.lock().mask = mask & !UNBLOCKABLE;
    cur.kick_signals();
    // uc_stack restore (sigaltstack) ignored on purpose; flags kept
    f.vector = 0; // do not restart
    Ok(f.rax)
}
