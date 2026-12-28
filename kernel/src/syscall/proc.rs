//! Process, signal, credential and futex syscalls.
use core::sync::atomic::Ordering;
use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::mm::uaccess;
use crate::task::{self, current, current_arc, futex, process::{self, *}, signal::*};
use super::R;

pub fn sys_clone(f: &mut TrapFrame, flags: u64, stack: u64, ptid: u64, ctid: u64, tls: u64) -> R {
    let _p = crate::prof::span(crate::prof::P::Fork);
    let a = CloneArgs { flags: flags & !0xff, stack, parent_tid: ptid, child_tid: ctid, tls, exit_signal: (flags & 0xff) as u32 };
    Ok(process::clone(f, a)? as i64)
}

pub fn sys_clone3(f: &mut TrapFrame, args: u64, size: usize) -> R {
    let _p = crate::prof::span(crate::prof::P::Fork);
    if size < 64 { return Err(EINVAL) }
    let a: [u64; 8] = uaccess::read(args)?;
    // flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls
    let stack = if a[5] != 0 { a[5] + a[6] } else { 0 };
    let ca = CloneArgs { flags: a[0], stack, parent_tid: a[3], child_tid: a[2], tls: a[7], exit_signal: a[4] as u32 };
    Ok(process::clone(f, ca)? as i64)
}

pub fn sys_execve(f: &mut TrapFrame, dirfd: i32, path: u64, argv: u64, envp: u64, flags: u32) -> R {
    let _p = crate::prof::span(crate::prof::P::Execve);
    let p = uaccess::read_cstr(path, 4096)?;
    let argv = uaccess::read_strv(argv)?;
    let envp = uaccess::read_strv(envp)?;
    let p = if dirfd != crate::fs::AT_FDCWD && p.first() != Some(&b'/') {
        let fl = super::fs::file(dirfd)?;
        if p.is_empty() && flags & 0x1000 != 0 { fl.path.to_vec() } else { crate::fs::join(&fl.path, &p) }
    } else { p };
    task::exec::execve(f, &p, argv, envp)?;
    Ok(0)
}

pub fn sys_wait4(pid: i32, status: u64, options: u32, rusage: u64) -> R {
    if options & !(WNOHANG | WUNTRACED | WCONTINUED | WALL | WCLONE | 0x2000_0000) != 0 { return Err(EINVAL) }
    let target = if pid == -1 { WaitTarget::Any } else if pid > 0 { WaitTarget::Pid(pid) } else if pid == 0 { WaitTarget::Pgid(current().proc.pgid()) } else { WaitTarget::Pgid(-pid) };
    let (p, st, ru) = process::wait(target, options | WEXITED)?;
    if p > 0 && status != 0 { uaccess::write(status, &st)?; }
    if rusage != 0 {
        if let Some(ru) = ru {
            uaccess::write(rusage, &ru.to_linux_rusage())?;
        } else {
            uaccess::clear_user(rusage, 144)?;
        }
    }
    Ok(p as i64)
}

pub fn sys_waitid(idtype: u32, id: i32, info: u64, options: u32, rusage: u64) -> R {
    let target = match idtype {
        0 => WaitTarget::Any,
        1 => WaitTarget::Pid(id),
        2 => WaitTarget::Pgid(if id == 0 { current().proc.pgid() } else { id }),
        3 => {
            // P_PIDFD
            let f = super::fs::file(id)?;
            let pf = f.inode.as_any().downcast_ref::<PidFd>().ok_or(EINVAL)?;
            let p = pf.proc.upgrade().ok_or(ECHILD)?;
            WaitTarget::Pid(p.pid_in_ns(&current().proc.pid_ns))
        }
        _ => return Err(EINVAL),
    };
    if options & (WEXITED | WUNTRACED | WCONTINUED) == 0 { return Err(EINVAL) }
    let (p, st, ru) = process::wait(target, options)?;
    if info != 0 {
        let mut si = SigInfo::default();
        if p > 0 {
            si.signo = SIGCHLD as i32;
            si.pid = p;
            if st & 0x7f == 0 { si.code = 1; si.status = (st >> 8) & 0xff; }
            else if st == 0xffff { si.code = 6; si.status = SIGCONT as i32; }
            else if st & 0xff == 0x7f { si.code = 5; si.status = (st >> 8) & 0xff; }
            else { si.code = if st & 0x80 != 0 { 3 } else { 2 }; si.status = st & 0x7f; }
            uaccess::copy_to_user(info, &si.to_bytes())?;
        } else {
            uaccess::clear_user(info, 128)?;
        }
    }
    if rusage != 0 {
        if let Some(ru) = ru {
            uaccess::write(rusage, &ru.to_linux_rusage())?;
        } else {
            uaccess::clear_user(rusage, 144)?;
        }
    }
    Ok(0)
}

pub fn sys_rt_sigaction(sig: u32, act: u64, old: u64, size: u64) -> R {
    if sig == 0 || sig > 64 || size != 8 { return Err(EINVAL) }
    let cur = current();
    let prev = cur.proc.sigactions.lock()[(sig - 1) as usize];
    if act != 0 {
        if sig == SIGKILL || sig == SIGSTOP { return Err(EINVAL) }
        let mut a: SigAction = uaccess::read(act)?;
        a.mask &= !UNBLOCKABLE;
        cur.proc.sigactions.lock()[(sig - 1) as usize] = a;
        // setting SIG_IGN discards pending instances
        if a.handler == SIG_IGN || (a.handler == SIG_DFL && matches!(sig, SIGCHLD | SIGURG | SIGWINCH)) {
            cur.proc.shared_pending.fetch_and(!bit(sig), Ordering::AcqRel);
            for t in cur.proc.inner.lock().threads.iter() {
                let mut ts = t.sig.lock();
                ts.pending &= !bit(sig);
                ts.rt_queue.retain(|(x, _)| *x != sig);
            }
        }
    }
    if old != 0 { uaccess::write(old, &prev)?; }
    Ok(0)
}

pub fn sys_rt_sigprocmask(how: u32, set: u64, old: u64, size: u64) -> R {
    if size != 8 { return Err(EINVAL) }
    let cur = current();
    let new_set = if set != 0 { Some(uaccess::read::<u64>(set)?) } else { None };
    let prev = {
        let mut g = cur.sig.lock();
        let prev = g.mask;
        if let Some(s) = new_set {
            let next = match how { 0 => prev | s, 1 => prev & !s, 2 => s, _ => return Err(EINVAL) } & !UNBLOCKABLE;
            g.mask = next;
            if prev & !next != 0 {
                // Only kick signal check if at least one signal was unblocked.
                cur.kick_signals();
            }
        }
        prev
    };
    if old != 0 { uaccess::write(old, &prev)?; }
    Ok(0)
}

pub fn sys_rt_sigpending(set: u64) -> R {
    let cur = current();
    let p = cur.sig.lock().pending | cur.proc.shared_pending.load(Ordering::Acquire);
    let m = cur.sig.lock().mask;
    uaccess::write(set, &(p & m))?;
    Ok(0)
}

pub fn sys_rt_sigsuspend(set: u64, size: u64) -> R {
    if size != 8 { return Err(EINVAL) }
    let s: u64 = uaccess::read(set)?;
    let cur = current_arc();
    {
        let mut g = cur.sig.lock();
        g.saved_mask = Some(g.mask);
        g.mask = s & !UNBLOCKABLE;
        cur.kick_signals();
    }
    static Q: task::wait::WaitQueue = task::wait::WaitQueue::new();
    let _ = task::wait::wait_until::<()>(&[&Q], None, || None);
    // saved_mask is restored by signal delivery (it is put in the frame)
    Err(ERESTARTNOHAND)
}

pub fn sys_pause() -> R {
    static Q: task::wait::WaitQueue = task::wait::WaitQueue::new();
    let _ = task::wait::wait_until::<()>(&[&Q], None, || None);
    Err(ERESTARTNOHAND)
}

pub fn sys_rt_sigtimedwait(set: u64, info: u64, timeout: u64, size: u64) -> R {
    if size != 8 { return Err(EINVAL) }
    let s: u64 = uaccess::read::<u64>(set)? & !UNBLOCKABLE;
    let deadline = if timeout != 0 { let t: [i64; 2] = uaccess::read(timeout)?; Some(crate::time::now() + (t[0] as u64) * 1_000_000_000 + t[1] as u64) } else { None };
    let cur = current_arc();
    static Q: task::wait::WaitQueue = task::wait::WaitQueue::new();
    // temporarily unblock nothing: we poll pending bits of the wanted set
    let take = || {
        let mut g = cur.sig.lock();
        let shared = cur.proc.shared_pending.load(Ordering::Acquire);
        let ready = (g.pending | shared) & s;
        if ready == 0 { return None }
        let sig = ready.trailing_zeros() + 1;
        let si = if sig >= 32 {
            if let Some(idx) = g.rt_queue.iter().position(|(x, _)| *x == sig) {
                let (_, info) = g.rt_queue.remove(idx);
                if !g.rt_queue.iter().any(|(x, _)| *x == sig) {
                    if g.pending & bit(sig) != 0 { g.pending &= !bit(sig); } else { cur.proc.shared_pending.fetch_and(!bit(sig), Ordering::AcqRel); }
                }
                info
            } else {
                if g.pending & bit(sig) != 0 { g.pending &= !bit(sig); } else { cur.proc.shared_pending.fetch_and(!bit(sig), Ordering::AcqRel); }
                g.take_info(sig)
            }
        } else {
            if g.pending & bit(sig) != 0 { g.pending &= !bit(sig); } else { cur.proc.shared_pending.fetch_and(!bit(sig), Ordering::AcqRel); }
            g.take_info(sig)
        };
        Some((sig, si))
    };
    // wake on any signal: signal_pending() wakes us only for unblocked signals, so
    // temporarily unblock the waited set (Linux does the same)
    let old_mask = { let mut g = cur.sig.lock(); let m = g.mask; g.mask &= !s; m };
    cur.kick_signals();
    let r = task::wait::wait_until(&[&Q], deadline, || take());
    cur.sig.lock().mask = old_mask;
    let r = match r { Ok(v) => Some(v), Err(ETIMEDOUT) => return Err(EAGAIN), Err(_) => take() };
    match r {
        Some((sig, si)) => { if info != 0 { uaccess::copy_to_user(info, &si.to_bytes())?; } Ok(sig as i64) }
        None => Err(EINTR),
    }
}

pub fn sys_rt_sigqueueinfo(pid: i32, sig: u32, info: u64) -> R {
    let mut b = [0u8; 128];
    uaccess::copy_from_user(&mut b, info)?;
    let cur = current();
    let p = cur.proc.pid_ns.find_proc(pid).ok_or(ESRCH)?;
    let si = SigInfo {
        signo: sig as i32,
        code: i32::from_ne_bytes([b[8], b[9], b[10], b[11]]),
        pid: i32::from_ne_bytes([b[16], b[17], b[18], b[19]]),
        value: u64::from_ne_bytes([b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31]]),
        ..Default::default()
    };
    let from_anc = crate::ns::PidNs::is_ancestor_of(&cur.proc.pid_ns, &p.pid_ns);
    send_proc_ex(&p, sig, Some(si), from_anc);
    Ok(0)
}

pub fn sys_sigaltstack(ss: u64, old: u64) -> R {
    let cur = current();
    let (sp, size, flags) = cur.sig.lock().altstack;
    let rsp = cur.frame().rsp;
    let on = size != 0 && rsp > sp && rsp <= sp + size;
    if old != 0 {
        let mut b = [0u8; 24];
        b[0..8].copy_from_slice(&sp.to_ne_bytes());
        b[8..12].copy_from_slice(&(if on { 1i32 } else { flags }).to_ne_bytes());
        b[16..24].copy_from_slice(&size.to_ne_bytes());
        uaccess::copy_to_user(old, &b)?;
    }
    if ss != 0 {
        if on { return Err(EPERM) }
        let b: [u64; 3] = uaccess::read(ss)?;
        let fl = b[1] as i32;
        if fl & !(2 | (1 << 31)) != 0 { return Err(EINVAL) }
        if fl & 2 != 0 { cur.sig.lock().altstack = (0, 0, 2); }
        else {
            if b[2] < 2048 { return Err(ENOMEM) }
            cur.sig.lock().altstack = (b[0], b[2], 0);
        }
    }
    Ok(0)
}

pub fn sys_tgkill(tgid: i32, tid: i32, sig: u32) -> R {
    if sig > 64 || tid <= 0 { return Err(EINVAL) }
    let cur = current();
    let t = cur.proc.pid_ns.find_task(tid).ok_or(ESRCH)?;
    if tgid != -1 && t.proc.pid_in_ns(&cur.proc.pid_ns) != tgid { return Err(ESRCH) }
    let si = SigInfo {
        signo: sig as i32,
        code: -6, /* SI_TKILL */
        pid: cur.proc.pid_in_ns(&t.proc.pid_ns),
        uid: t.proc.user_ns().from_kuid(cur.proc.creds().uid),
        ..Default::default()
    };
    send_task(&t, sig, Some(si));
    Ok(0)
}
/// Linux `pidfd` inode (`pidfd_open(2)` / `pidfd_send_signal(2)` / `waitid(P_PIDFD)`).
pub struct PidFd {
    pub ino: u64,
    pub proc: alloc::sync::Weak<Process>,
    pub exit_wq: alloc::sync::Arc<crate::task::wait::WaitQueue>,
}

impl crate::fs::Inode for PidFd {
    fn stat(&self) -> crate::fs::Stat {
        crate::fs::Stat { dev: 9, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() }
    }
    fn seekable(&self) -> bool { false }
    fn poll(&self, _f: &crate::fs::File) -> u32 {
        let dead = self.proc.upgrade().map(|p| p.inner.lock().exit_status.is_some()).unwrap_or(true);
        if dead { crate::fs::POLLIN | crate::fs::POLLRDNORM } else { 0 }
    }
    fn ioctl(&self, _f: &crate::fs::File, cmd: u32, arg: u64) -> KResult<i64> {
        // PIDFD_GET_INFO: _IOWR(0xFF, 11, struct pidfd_info) (sizes 64..=88 across VER0..VER3)
        if (cmd & 0xffff) == 0xff0b {
            let sz = ((cmd >> 16) & 0x3fff) as usize;
            if sz < 64 { return Err(EINVAL) }
            let req_mask: u64 = uaccess::read(arg)?;
            let p = self.proc.upgrade().ok_or(ESRCH)?;
            let cur = current();
            let vpid = p.pid_in_ns(&cur.proc.pid_ns) as u32;
            let vppid = p.inner.lock().parent.upgrade().map(|par| par.pid_in_ns(&cur.proc.pid_ns)).unwrap_or(0) as u32;
            let c = p.creds();
            let uns = cur.proc.user_ns();
            let exit_st = p.inner.lock().exit_status;
            let mut out = [0u8; 88];
            let mut mask: u64 = (1 << 0) | (1 << 1); // PIDFD_INFO_PID | PIDFD_INFO_CREDS
            if req_mask & (1 << 3) != 0 && exit_st.is_some() {
                mask |= 1 << 3; // PIDFD_INFO_EXIT
            }
            if req_mask & (1 << 5) != 0 && sz >= 88 {
                mask |= 1 << 5; // PIDFD_INFO_SUPPORTED_MASK
            }
            let w32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_ne_bytes());
            let w64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_ne_bytes());
            w64(&mut out, 0, mask);
            w64(&mut out, 8, 0); // cgroupid
            w32(&mut out, 16, vpid); // pid
            w32(&mut out, 20, vpid); // tgid
            w32(&mut out, 24, vppid); // ppid
            w32(&mut out, 28, uns.from_kuid(c.uid));
            w32(&mut out, 32, uns.from_kgid(c.gid));
            w32(&mut out, 36, uns.from_kuid(c.euid));
            w32(&mut out, 40, uns.from_kgid(c.egid));
            w32(&mut out, 44, uns.from_kuid(c.suid));
            w32(&mut out, 48, uns.from_kgid(c.sgid));
            w32(&mut out, 52, uns.from_kuid(c.euid));
            w32(&mut out, 56, uns.from_kgid(c.egid));
            if let Some(st) = exit_st {
                w32(&mut out, 60, st as u32);
            }
            if sz >= 88 {
                w64(&mut out, 80, (1 << 0) | (1 << 1) | (1 << 3) | (1 << 5));
            }
            let copy = sz.min(out.len());
            uaccess::copy_to_user(arg, &out[..copy])?;
            return Ok(0);
        }
        Err(ENOTTY)
    }
    fn wait_queue(&self) -> Option<&crate::task::wait::WaitQueue> { Some(&self.exit_wq) }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

pub fn sys_pidfd_open(pid: i32, flags: u32) -> R {
    if pid <= 0 || (flags & !(crate::fs::O_NONBLOCK | crate::fs::O_EXCL)) != 0 {
        return Err(EINVAL);
    }
    let cur = current();
    let p = if let Some(p) = cur.proc.pid_ns.find_proc(pid) {
        p
    } else if flags & crate::fs::O_EXCL != 0 {
        cur.proc.pid_ns.find_task(pid).ok_or(ESRCH)?.proc.clone()
    } else {
        return Err(ESRCH);
    };
    let node = alloc::sync::Arc::new(PidFd {
        ino: crate::fs::alloc_ino(),
        proc: alloc::sync::Arc::downgrade(&p),
        exit_wq: p.exit_wq.clone(),
    });
    let fl = crate::fs::O_RDWR | (flags & crate::fs::O_NONBLOCK);
    let f = crate::fs::File::new(node, fl, b"anon_inode:[pidfd]".to_vec())?;
    let fd = cur.fdt().lock().alloc(f, true)?; // pidfd is always O_CLOEXEC
    Ok(fd as i64)
}

pub fn sys_pidfd_send_signal(fd: i32, sig: u32) -> R {
    if sig > 64 { return Err(EINVAL) }
    let f = super::fs::file(fd)?;
    let pf = f.inode.as_any().downcast_ref::<PidFd>().ok_or(EBADF)?;
    let p = pf.proc.upgrade().ok_or(ESRCH)?;
    if p.inner.lock().exit_status.is_some() { return Err(ESRCH) }
    if sig == 0 { return Ok(0) }
    let cur = current();
    let from_anc = crate::ns::PidNs::is_ancestor_of(&cur.proc.pid_ns, &p.pid_ns);
    send_proc_ex(&p, sig, None, from_anc);
    Ok(0)
}

pub fn sys_arch_prctl(code: u32, addr: u64) -> R {
    let cur = current();
    match code {
        0x1001 => { if addr >= crate::mm::USER_END { return Err(EPERM) } cur.gs_base.store(addr, Ordering::Relaxed); cur.restore_bases(); Ok(0) }
        0x1002 => { if addr >= crate::mm::USER_END { return Err(EPERM) } cur.fs_base.store(addr, Ordering::Relaxed); cur.restore_bases(); Ok(0) }
        0x1003 => { cur.save_bases(); uaccess::write(addr, &cur.fs_base.load(Ordering::Relaxed))?; Ok(0) }
        0x1004 => { cur.save_bases(); uaccess::write(addr, &cur.gs_base.load(Ordering::Relaxed))?; Ok(0) }
        0x3001 => Err(EINVAL), // ARCH_CET_STATUS
        0x1011 => Ok(0),        // ARCH_GET_CPUID
        _ => Err(EINVAL),
    }
}

pub fn sys_prctl(op: u32, a2: u64, a3: u64, a4: u64, a5: u64) -> R {
    let cur = current();
    match op {
        1 => { // PR_SET_PDEATHSIG
            if a2 > 64 { return Err(EINVAL) }
            cur.proc.inner.lock().pdeathsig = a2 as u32;
            Ok(0)
        }
        2 => { // PR_GET_PDEATHSIG
            let s = cur.proc.inner.lock().pdeathsig as i32;
            uaccess::write(a2, &s)?;
            Ok(0)
        }
        3 => Ok(cur.proc.inner.lock().dumpable as i64), // PR_GET_DUMPABLE
        4 => { // PR_SET_DUMPABLE
            if a2 > 1 { return Err(EINVAL) }
            cur.proc.inner.lock().dumpable = a2 as u8;
            Ok(0)
        }
        7 => Ok(cur.proc.creds().keepcaps as i64), // PR_GET_KEEPCAPS
        8 => { // PR_SET_KEEPCAPS
            if a2 > 1 { return Err(EINVAL) }
            cur.proc.inner.lock().creds.keepcaps = a2 != 0;
            Ok(0)
        }
        15 => { // PR_SET_NAME
            let n = uaccess::read_cstr(a2, 64).unwrap_or_default();
            let mut c = [0u8; 16]; let l = n.len().min(15); c[..l].copy_from_slice(&n[..l]);
            *cur.comm.lock() = c; Ok(0)
        }
        16 => { let c = *cur.comm.lock(); uaccess::copy_to_user(a2, &c)?; Ok(0) }
        21 => Ok(cur.seccomp_mode.load(Ordering::Acquire) as i64), // PR_GET_SECCOMP
        22 => { // PR_SET_SECCOMP
            match a2 as u32 {
                1 => crate::seccomp::set_mode_strict(),
                2 => crate::seccomp::attach_filter(a3, 0),
                _ => Err(EINVAL),
            }
        }
        23 => { // PR_CAPBSET_READ
            if a2 > crate::ns::CAP_LAST_CAP as u64 { return Err(EINVAL) }
            Ok(((cur.proc.creds().cap_bounding >> a2) & 1) as i64)
        }
        24 => { // PR_CAPBSET_DROP
            if a2 > crate::ns::CAP_LAST_CAP as u64 { return Err(EINVAL) }
            let uns = cur.proc.user_ns();
            if !crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &uns, crate::ns::CAP_SETPCAP) {
                return Err(EPERM);
            }
            cur.proc.inner.lock().creds.cap_bounding &= !(1u64 << a2);
            Ok(0)
        }
        36 => { cur.proc.inner.lock().subreaper = a2 != 0; Ok(0) } // PR_SET_CHILD_SUBREAPER
        37 => { let v = cur.proc.inner.lock().subreaper as i32; uaccess::write(a2, &v)?; Ok(0) } // PR_GET_CHILD_SUBREAPER
        38 => { // PR_SET_NO_NEW_PRIVS
            if a2 != 1 || a3 != 0 || a4 != 0 || a5 != 0 { return Err(EINVAL) }
            cur.no_new_privs.store(true, Ordering::Release);
            Ok(0)
        }
        39 => { // PR_GET_NO_NEW_PRIVS
            if a2 != 0 || a3 != 0 || a4 != 0 || a5 != 0 { return Err(EINVAL) }
            Ok(cur.no_new_privs.load(Ordering::Acquire) as i64)
        }
        52 => Ok(0), // PR_GET_SPECULATION_CTRL: PR_SPEC_NOT_AFFECTED
        53 => Err(EINVAL), // PR_SET_SPECULATION_CTRL
        47 | 59 => Ok(0), // PR_CAP_AMBIENT / PR_SET_VMA
        _ => Err(EINVAL),
    }
}

const FUTEX_WAIT: u32 = 0; const FUTEX_WAKE: u32 = 1; const FUTEX_REQUEUE: u32 = 3; const FUTEX_CMP_REQUEUE: u32 = 4;
const FUTEX_WAKE_OP: u32 = 5; const FUTEX_WAIT_BITSET: u32 = 9; const FUTEX_WAKE_BITSET: u32 = 10;

pub fn sys_futex(addr: u64, op: u32, val: u32, timeout: u64, addr2: u64, val3: u32) -> R {
    let private = op & 128 != 0;
    let realtime = op & 256 != 0;
    match op & 127 {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let deadline = if timeout != 0 {
                let t: [i64; 2] = uaccess::read(timeout)?;
                if t[0] < 0 || t[1] < 0 || t[1] >= 1_000_000_000 { return Err(EINVAL) }
                let ns = t[0] as u64 * 1_000_000_000 + t[1] as u64;
                Some(if op & 127 == FUTEX_WAIT { crate::time::now() + ns } else if realtime { (ns.saturating_sub(crate::time::realtime())) + crate::time::now() } else { ns })
            } else { None };
            let bs = if op & 127 == FUTEX_WAIT { u32::MAX } else { val3 };
            futex::wait(addr, val, deadline, bs, private)
        }
        FUTEX_WAKE => futex::wake_shared(addr, val, u32::MAX, private),
        FUTEX_WAKE_BITSET => { if val3 == 0 { return Err(EINVAL) } futex::wake_shared(addr, val, val3, private) }
        FUTEX_REQUEUE => futex::requeue(addr, val, timeout as u32, addr2, None, private),
        FUTEX_CMP_REQUEUE => futex::requeue(addr, val, timeout as u32, addr2, Some(val3), private),
        FUTEX_WAKE_OP => futex::wake_op(addr, val, addr2, timeout as u32, val3, private),
        _ => Err(ENOSYS),
    }
}
pub fn sys_get_robust_list(tid: i32, head: u64, len: u64) -> R {
    let t = if tid == 0 { current_arc() } else { task::find_task(tid).ok_or(ESRCH)? };
    let list = task::ptrace::access_snapshot(&t.proc, task::ptrace::AccessMode::Real, || t.robust_list.load(Ordering::Relaxed))?;
    uaccess::write(head, &list)?;
    uaccess::write(len, &24u64)?;
    Ok(0)
}

pub fn sys_setresuid(r: u32, e: u32, s: u32) -> R {
    let cur = current();
    let uns = cur.proc.user_ns();
    let kr = if r == u32::MAX { None } else { Some(uns.to_kuid(r).ok_or(EINVAL)?) };
    let ke = if e == u32::MAX { None } else { Some(uns.to_kuid(e).ok_or(EINVAL)?) };
    let ks = if s == u32::MAX { None } else { Some(uns.to_kuid(s).ok_or(EINVAL)?) };
    let has_cap = crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &uns, crate::ns::CAP_SETUID);
    let mut pi = cur.proc.inner.lock();
    let old = pi.creds;
    let c = &mut pi.creds;
    let old_euid_ns = uns.from_kuid(c.euid);
    let old_any_root = uns.from_kuid(c.uid) == 0 || old_euid_ns == 0 || uns.from_kuid(c.suid) == 0;
    if !has_cap {
        for v in [kr, ke, ks].into_iter().flatten() {
            if v != c.uid && v != c.euid && v != c.suid { return Err(EPERM) }
        }
    }
    if let Some(v) = kr { c.uid = v }
    if let Some(v) = ke { c.euid = v; cur.proc.set_keuid(v); cur.proc.set_euid(uns.from_kuid(v)); }
    if let Some(v) = ks { c.suid = v }
    let new_euid_ns = uns.from_kuid(c.euid);
    let new_all_nonroot = uns.from_kuid(c.uid) != 0 && new_euid_ns != 0 && uns.from_kuid(c.suid) != 0;
    if old_any_root && new_all_nonroot && !c.keepcaps {
        c.cap_permitted = 0;
        c.cap_effective = 0;
        cur.proc.set_cap_eff(0);
    } else if old_euid_ns == 0 && new_euid_ns != 0 {
        c.cap_effective = 0;
        cur.proc.set_cap_eff(0);
    } else if old_euid_ns != 0 && new_euid_ns == 0 {
        c.cap_effective = c.cap_permitted;
        cur.proc.set_cap_eff(c.cap_effective);
    }
    if c.euid != old.euid { pi.dumpable = 0; }
    Ok(0)
}
pub fn sys_setresgid(r: u32, e: u32, s: u32) -> R {
    let cur = current();
    let uns = cur.proc.user_ns();
    let kr = if r == u32::MAX { None } else { Some(uns.to_kgid(r).ok_or(EINVAL)?) };
    let ke = if e == u32::MAX { None } else { Some(uns.to_kgid(e).ok_or(EINVAL)?) };
    let ks = if s == u32::MAX { None } else { Some(uns.to_kgid(s).ok_or(EINVAL)?) };
    let has_cap = crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &uns, crate::ns::CAP_SETGID);
    let mut pi = cur.proc.inner.lock();
    let old = pi.creds;
    let c = &mut pi.creds;
    if !has_cap {
        for v in [kr, ke, ks].into_iter().flatten() {
            if v != c.gid && v != c.egid && v != c.sgid { return Err(EPERM) }
        }
    }
    if let Some(v) = kr { c.gid = v }
    if let Some(v) = ke { c.egid = v }
    if let Some(v) = ks { c.sgid = v }
    if c.egid != old.egid { pi.dumpable = 0; }
    Ok(0)
}
pub fn sys_getresuid(r: u64, e: u64, s: u64) -> R {
    let cur = current();
    let uns = cur.proc.user_ns();
    let c = cur.proc.creds();
    uaccess::write(r, &uns.from_kuid(c.uid))?;
    uaccess::write(e, &uns.from_kuid(c.euid))?;
    uaccess::write(s, &uns.from_kuid(c.suid))?;
    Ok(0)
}
pub fn sys_getresgid(r: u64, e: u64, s: u64) -> R {
    let cur = current();
    let uns = cur.proc.user_ns();
    let c = cur.proc.creds();
    uaccess::write(r, &uns.from_kgid(c.gid))?;
    uaccess::write(e, &uns.from_kgid(c.egid))?;
    uaccess::write(s, &uns.from_kgid(c.sgid))?;
    Ok(0)
}
pub fn sys_getpgid(pid: i32) -> R {
    let cur = current();
    let p = if pid == 0 { cur.proc.clone() } else { cur.proc.pid_ns.find_proc(pid).ok_or(ESRCH)? };
    Ok(p.pgid_in_ns(&cur.proc.pid_ns) as i64)
}
pub fn sys_getsid(pid: i32) -> R {
    let cur = current();
    let p = if pid == 0 { cur.proc.clone() } else { cur.proc.pid_ns.find_proc(pid).ok_or(ESRCH)? };
    Ok(p.sid_in_ns(&cur.proc.pid_ns) as i64)
}
pub fn sys_capget(hdr: u64, data: u64) -> R {
    let mut h: [u32; 2] = uaccess::read(hdr)?;
    let words = match h[0] {
        0x19980330 => 1usize,
        0x20071026 | 0x20080522 => 2usize,
        _ => {
            h[0] = 0x20080522;
            uaccess::write(hdr, &h)?;
            return if data == 0 { Ok(0) } else { Err(EINVAL) };
        }
    };
    let pid = h[1] as i32;
    if pid < 0 { return Err(EINVAL) }
    let cur = current();
    let target = if pid == 0 || pid == cur.proc.vpid || pid == cur.vtid {
        cur.proc.clone()
    } else {
        cur.proc.pid_ns.find_proc(pid).ok_or(ESRCH)?
    };
    if data != 0 {
        let c = target.creds();
        let d: [u32; 6] = [
            c.cap_effective as u32,
            c.cap_permitted as u32,
            c.cap_inheritable as u32,
            (c.cap_effective >> 32) as u32,
            (c.cap_permitted >> 32) as u32,
            (c.cap_inheritable >> 32) as u32,
        ];
        if words == 1 {
            uaccess::write(data, &[d[0], d[1], d[2]])?;
        } else {
            uaccess::write(data, &d)?;
        }
    }
    Ok(0)
}
pub fn sys_capset(hdr: u64, data: u64) -> R {
    let mut h: [u32; 2] = uaccess::read(hdr)?;
    let words = match h[0] {
        0x19980330 => 1usize,
        0x20071026 | 0x20080522 => 2usize,
        _ => {
            h[0] = 0x20080522;
            uaccess::write(hdr, &h)?;
            return Err(EINVAL);
        }
    };
    let pid = h[1] as i32;
    let cur = current();
    if pid != 0 && pid != cur.vtid && pid != cur.proc.vpid {
        return Err(EPERM);
    }
    let (eff, prm, inh) = if words == 1 {
        let d: [u32; 3] = uaccess::read(data)?;
        (d[0] as u64, d[1] as u64, d[2] as u64)
    } else {
        let d: [u32; 6] = uaccess::read(data)?;
        (
            (d[0] as u64) | ((d[3] as u64) << 32),
            (d[1] as u64) | ((d[4] as u64) << 32),
            (d[2] as u64) | ((d[5] as u64) << 32),
        )
    };
    let eff = eff & crate::ns::CAP_FULL_SET;
    let prm = prm & crate::ns::CAP_FULL_SET;
    let inh = inh & crate::ns::CAP_FULL_SET;
    let mut pi = cur.proc.inner.lock();
    let c = &mut pi.creds;
    let has_setpcap = (c.cap_effective & crate::ns::cap_bit(crate::ns::CAP_SETPCAP)) != 0;
    // Linux capset validation:
    // - new permitted must be subset of old permitted
    // - new effective must be subset of new permitted
    // - new inheritable must be subset of (old inheritable | old permitted), or bounding if CAP_SETPCAP
    if (prm & !c.cap_permitted) != 0 { return Err(EPERM) }
    if (eff & !prm) != 0 { return Err(EPERM) }
    let allowed_inh = if has_setpcap { c.cap_inheritable | c.cap_permitted | c.cap_bounding } else { c.cap_inheritable | c.cap_permitted };
    if (inh & !allowed_inh) != 0 { return Err(EPERM) }
    c.cap_effective = eff;
    c.cap_permitted = prm;
    c.cap_inheritable = inh;
    cur.proc.set_cap_eff(eff);
    Ok(0)
}

pub fn sys_getgroups(size: i32, list: u64) -> R {
    if size < 0 { return Err(EINVAL) }
    let cur = current();
    let uns = cur.proc.user_ns();
    let gs = cur.proc.inner.lock().groups.clone();
    if size == 0 { return Ok(gs.len() as i64) }
    if (size as usize) < gs.len() { return Err(EINVAL) }
    for (i, &g) in gs.iter().enumerate() {
        uaccess::write(list + (i * 4) as u64, &uns.from_kgid(g))?;
    }
    Ok(gs.len() as i64)
}
pub fn sys_setgroups(size: i32, list: u64) -> R {
    let cur = current();
    let uns = cur.proc.user_ns();
    if !uns.setgroups_allowed() { return Err(EPERM) }
    if !crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &uns, crate::ns::CAP_SETGID) {
        return Err(EPERM);
    }
    if size < 0 || size > 65536 { return Err(EINVAL) }
    let mut gs = alloc::vec::Vec::with_capacity(size as usize);
    for i in 0..size as usize {
        let g: u32 = uaccess::read(list + (i * 4) as u64)?;
        let kg = uns.to_kgid(g).ok_or(EINVAL)?;
        gs.push(kg);
    }
    cur.proc.inner.lock().groups = gs;
    Ok(0)
}

pub fn sys_prlimit(pid: i32, res: u32, new: u64, old: u64) -> R {
    if res >= 16 { return Err(EINVAL) }
    let p = if pid == 0 { current().proc.clone() } else { process::find_proc(pid).ok_or(ESRCH)? };
    let prev = p.inner.lock().rlimits[res as usize];
    if new != 0 {
        let n: [u64; 2] = uaccess::read(new)?;
        if n[0] > n[1] { return Err(EINVAL) }
        if n[1] > prev.1 && current().proc.euid() != 0 { return Err(EPERM) }
        p.inner.lock().rlimits[res as usize] = (n[0], n[1]);
        if res == 1 { p.set_fsize_limit(n[0]); }
        if res == 7 { current().fdt().lock().limit = n[0].min(1 << 20) as usize; }
    }
    if old != 0 { uaccess::write(old, &[prev.0, prev.1])?; }
    Ok(0)
}

pub fn sys_getrusage(who: i32, buf: u64) -> R {
    if who != 0 && who != -1 && who != 1 { return Err(EINVAL) }
    let cur = current();
    let ru = match who {
        0 => {
            // RUSAGE_SELF: exited threads + all live threads in this process
            let (_, rss) = cur.mm_ref().mem_stats();
            let pi = cur.proc.inner.lock();
            let mut total = pi.self_rusage;
            for th in &pi.threads {
                let (ut, st) = th.split_times_ns();
                total.utime_ns = total.utime_ns.saturating_add(ut);
                total.stime_ns = total.stime_ns.saturating_add(st);
                total.minflt = total.minflt.saturating_add(th.minflt.load(Ordering::Relaxed));
                total.majflt = total.majflt.saturating_add(th.majflt.load(Ordering::Relaxed));
                total.nvcsw = total.nvcsw.saturating_add(th.nvcsw.load(Ordering::Relaxed));
                total.nivcsw = total.nivcsw.saturating_add(th.nivcsw.load(Ordering::Relaxed));
            }
            total.maxrss_kib = total.maxrss_kib.max((rss.max(1) * 4) as u64);
            if total.utime_ns == 0 && total.stime_ns == 0 { total.utime_ns = 1_000; }
            total
        }
        -1 => {
            // RUSAGE_CHILDREN: all waited-for children (recursively)
            cur.proc.inner.lock().child_rusage
        }
        _ => {
            // RUSAGE_THREAD (who == 1)
            let (_, rss) = cur.mm_ref().mem_stats();
            let (ut, st) = cur.split_times_ns();
            RusageStats {
                utime_ns: if ut == 0 && st == 0 { 1_000 } else { ut },
                stime_ns: st,
                maxrss_kib: (rss.max(1) * 4) as u64,
                minflt: cur.minflt.load(Ordering::Relaxed),
                majflt: cur.majflt.load(Ordering::Relaxed),
                nvcsw: cur.nvcsw.load(Ordering::Relaxed),
                nivcsw: cur.nivcsw.load(Ordering::Relaxed),
            }
        }
    };
    uaccess::write(buf, &ru.to_linux_rusage())?;
    Ok(0)
}
pub fn sys_getpriority(which: i32, who: i32) -> R {
    if which < 0 || which > 2 { return Err(EINVAL) }
    let p = if who == 0 { current().proc.clone() } else { process::find_proc(who).ok_or(ESRCH)? };
    Ok((20 - p.nice.load(Ordering::Relaxed)) as i64)
}
pub fn sys_setpriority(which: i32, who: i32, prio: i32) -> R {
    if which < 0 || which > 2 { return Err(EINVAL) }
    let p = if who == 0 { current().proc.clone() } else { process::find_proc(who).ok_or(ESRCH)? };
    let clamped = prio.clamp(-20, 19);
    let cur_nice = p.nice.load(Ordering::Relaxed);
    if clamped < cur_nice {
        let cur_proc = &current().proc;
        let priv_ok = cur_proc.euid() == 0 || (cur_proc.cap_eff() & crate::ns::cap_bit(crate::ns::CAP_SYS_NICE)) != 0;
        let rlim_nice = cur_proc.inner.lock().rlimits[13].0;
        let needed = (20 - clamped) as u64;
        if !priv_ok && needed > rlim_nice {
            return Err(EACCES);
        }
    }
    p.nice.store(clamped, Ordering::Relaxed);
    Ok(0)
}
pub fn sys_times(buf: u64) -> R {
    let ticks = crate::time::now() / 10_000_000;
    if buf != 0 {
        let cur = current();
        let pi = cur.proc.inner.lock();
        let mut ut = pi.self_rusage.utime_ns;
        let mut st = pi.self_rusage.stime_ns;
        for th in &pi.threads {
            let (u, s) = th.split_times_ns();
            ut = ut.saturating_add(u);
            st = st.saturating_add(s);
        }
        let cut = pi.child_rusage.utime_ns;
        let cst = pi.child_rusage.stime_ns;
        drop(pi);
        uaccess::write(buf, &[ut / 10_000_000, st / 10_000_000, cut / 10_000_000, cst / 10_000_000])?;
    }
    Ok(ticks as i64)
}

pub fn sys_sched_misc(nr: u64, a: [u64; 6]) -> R {
    use task::sched::{SCHED_OTHER, SCHED_FIFO, SCHED_RR, SCHED_BATCH, SCHED_IDLE, SCHED_RESET_ON_FORK};
    match nr {
        142 => {
            // sched_setparam(pid, param)
            let pid = a[0] as i32;
            if pid < 0 || a[1] == 0 { return Err(EINVAL) }
            let target = if pid == 0 { current_arc() } else { task::find_task(pid).ok_or(ESRCH)? };
            let prio: i32 = uaccess::read(a[1])?;
            let pol = target.sched_policy.load(Ordering::Relaxed);
            let is_rt = pol == SCHED_FIFO || pol == SCHED_RR;
            if is_rt {
                if prio < 1 || prio > 99 { return Err(EINVAL) }
                let cur_proc = &current().proc;
                let priv_ok = cur_proc.euid() == 0 || (cur_proc.cap_eff() & crate::ns::cap_bit(crate::ns::CAP_SYS_NICE)) != 0;
                let rlim_rt = cur_proc.inner.lock().rlimits[14].0;
                if !priv_ok && (prio as u64) > rlim_rt { return Err(EPERM) }
                target.rt_prio.store(prio as u8, Ordering::Release);
            } else {
                if prio != 0 { return Err(EINVAL) }
                target.rt_prio.store(0, Ordering::Release);
            }
            Ok(0)
        }
        144 => {
            // sched_setscheduler(pid, policy, param)
            let pid = a[0] as i32;
            if pid < 0 || a[2] == 0 { return Err(EINVAL) }
            let raw_pol = a[1] as u32;
            let reset = (raw_pol & SCHED_RESET_ON_FORK) != 0;
            let pol_u32 = raw_pol & !SCHED_RESET_ON_FORK;
            if !matches!(pol_u32, 0 | 1 | 2 | 3 | 5) { return Err(EINVAL) }
            let pol = pol_u32 as u8;
            let prio: i32 = uaccess::read(a[2])?;
            let target = if pid == 0 { current_arc() } else { task::find_task(pid).ok_or(ESRCH)? };
            let is_rt = pol == SCHED_FIFO || pol == SCHED_RR;
            if is_rt {
                if prio < 1 || prio > 99 { return Err(EINVAL) }
                let cur_proc = &current().proc;
                let priv_ok = cur_proc.euid() == 0 || (cur_proc.cap_eff() & crate::ns::cap_bit(crate::ns::CAP_SYS_NICE)) != 0;
                let rlim_rt = cur_proc.inner.lock().rlimits[14].0;
                if !priv_ok && (prio as u64) > rlim_rt { return Err(EPERM) }
            } else if prio != 0 {
                return Err(EINVAL);
            }
            target.sched_policy.store(pol, Ordering::Release);
            target.rt_prio.store(if is_rt { prio as u8 } else { 0 }, Ordering::Release);
            target.reset_on_fork.store(reset, Ordering::Release);
            if is_rt {
                target.rt_period_start.store(0, Ordering::Relaxed);
                target.rt_runtime_ns.store(0, Ordering::Relaxed);
            }
            Ok(0)
        }
        143 => {
            // sched_getparam(pid, param)
            let pid = a[0] as i32;
            if pid < 0 || a[1] == 0 { return Err(EINVAL) }
            let target = if pid == 0 { current_arc() } else { task::find_task(pid).ok_or(ESRCH)? };
            let prio = target.rt_prio.load(Ordering::Acquire) as i32;
            uaccess::write(a[1], &prio)?;
            Ok(0)
        }
        145 => {
            // sched_getscheduler(pid)
            let pid = a[0] as i32;
            if pid < 0 { return Err(EINVAL) }
            let target = if pid == 0 { current_arc() } else { task::find_task(pid).ok_or(ESRCH)? };
            let mut pol = target.sched_policy.load(Ordering::Acquire) as u32;
            if target.reset_on_fork.load(Ordering::Acquire) {
                pol |= SCHED_RESET_ON_FORK;
            }
            Ok(pol as i64)
        }
        146 => match a[0] as u8 {
            SCHED_FIFO | SCHED_RR => Ok(99),
            SCHED_OTHER | SCHED_BATCH | SCHED_IDLE => Ok(0),
            _ => Err(EINVAL),
        },
        147 => match a[0] as u8 {
            SCHED_FIFO | SCHED_RR => Ok(1),
            SCHED_OTHER | SCHED_BATCH | SCHED_IDLE => Ok(0),
            _ => Err(EINVAL),
        },
        148 => { uaccess::write(a[1], &[0i64, task::sched::SLICE_NS as i64])?; Ok(0) }
        _ => Err(ENOSYS),
    }
}
pub fn sys_sched_setaffinity(pid: i32, len: usize, mask: u64) -> R {
    if len == 0 { return Err(EINVAL) }
    let mut b = [0u8; 8];
    let n = len.min(8);
    uaccess::copy_from_user(&mut b[..n], mask)?;
    let req = u64::from_ne_bytes(b);
    let online = crate::arch::smp::online_mask();
    let eff = req & online;
    if eff == 0 { return Err(EINVAL) }
    let target = if pid == 0 {
        task::current_arc()
    } else {
        task::find_task(pid).ok_or(ESRCH)?
    };
    target.cpu_affinity.store(eff, Ordering::Release);
    if core::ptr::eq(&*target, task::current()) {
        if (eff & (1u64 << crate::arch::gdt::cpu_id())) == 0 {
            task::sched::schedule();
        }
    } else {
        let rc = target.running_cpu.load(Ordering::Acquire);
        if rc >= 0 && (eff & (1u64 << rc)) == 0 {
            crate::irq::send_ipi(crate::arch::smp::apic_id_of(rc as usize), crate::irq::RESCHED_VEC);
        }
    }
    Ok(0)
}
pub fn sys_sched_getaffinity(pid: i32, len: usize, mask: u64) -> R {
    if len < 8 { return Err(EINVAL) }
    let target = if pid == 0 {
        task::current_arc()
    } else {
        task::find_task(pid).ok_or(ESRCH)?
    };
    let m = target.cpu_affinity.load(Ordering::Acquire) & crate::arch::smp::online_mask();
    uaccess::write(mask, &m)?;
    Ok(8)
}
pub fn sys_getcpu(cpu: u64, node: u64) -> R {
    let cid = crate::arch::gdt::cpu_id();
    if cpu != 0 { uaccess::write(cpu, &cid)?; }
    if node != 0 { uaccess::write(node, &0u32)?; }
    Ok(0)
}

pub fn sys_membarrier(cmd: i32, flags: u32, _cpu_id: i32) -> R {
    const CMD_QUERY: i32 = 0;
    const CMD_GLOBAL: i32 = 1 << 0;
    const CMD_GLOBAL_EXPEDITED: i32 = 1 << 1;
    const CMD_REGISTER_GLOBAL_EXPEDITED: i32 = 1 << 2;
    const CMD_PRIVATE_EXPEDITED: i32 = 1 << 3;
    const CMD_REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;
    const CMD_PRIVATE_EXPEDITED_SYNC_CORE: i32 = 1 << 5;
    const CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE: i32 = 1 << 6;
    const SUPPORTED: i64 = (CMD_GLOBAL
        | CMD_GLOBAL_EXPEDITED
        | CMD_REGISTER_GLOBAL_EXPEDITED
        | CMD_PRIVATE_EXPEDITED
        | CMD_REGISTER_PRIVATE_EXPEDITED
        | CMD_PRIVATE_EXPEDITED_SYNC_CORE
        | CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE) as i64;
    if flags != 0 { return Err(EINVAL) }
    match cmd {
        CMD_QUERY => Ok(SUPPORTED),
        CMD_REGISTER_GLOBAL_EXPEDITED
        | CMD_REGISTER_PRIVATE_EXPEDITED
        | CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE => Ok(0),
        CMD_GLOBAL | CMD_GLOBAL_EXPEDITED => {
            crate::mm::vm::membarrier_sync(false);
            Ok(0)
        }
        CMD_PRIVATE_EXPEDITED | CMD_PRIVATE_EXPEDITED_SYNC_CORE => {
            crate::mm::vm::membarrier_sync(true);
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

pub fn sys_reboot(m1: u32, m2: u32, cmd: u32) -> R {
    crate::prof::dump();
    if m1 != 0xfee1dead || ![672274793, 85072278, 369367448, 537993216].contains(&m2) { return Err(EINVAL) }
    match cmd {
        0x4321FEDC | 0xCDEF0123 => crate::power::poweroff(0),
        0x01234567 | 0xA1B2C3D4 => crate::power::reboot(),
        0x45584543 => crate::kexec::execute(),
        0 | 0x89ABCDEF => Ok(0),
        _ => Err(EINVAL),
    }
}
