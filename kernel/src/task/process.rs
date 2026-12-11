//! Processes: clone/fork, exit, wait, process groups and sessions.
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::fs::FdTable;
use crate::mm::{uaccess, vm::Mm};
use crate::sync::{LazyBrRwLock, SpinLock};
use super::signal::{self, SigAction};
use super::wait::{wait_uninterruptible, wait_until, WaitQueue};
use super::*;

pub struct ProcInner {
    pub parent: Weak<Process>,
    pub children: Vec<Arc<Process>>,
    pub threads: Vec<Arc<Task>>,
    pub tracees: Vec<Weak<Task>>,
    /// Exit statuses of detached-on-exit non-child or non-leader tracees: `(tid_in_ns, status, is_clone)`.
    pub tracee_exits: Vec<(i32, i32, bool)>,
    pub pgid: i32,
    pub sid: i32,
    pub exit_status: Option<i32>, // wait status once the group is dead
    pub exit_signal: u32,
    pub group_exiting: Option<i32>,
    pub creds: Creds,
    pub groups: Vec<u32>,
    pub stop_report: Option<i32>,   // pending WUNTRACED/WCONTINUED status
    pub rlimits: [(u64, u64); 16],
    pub cutime: u64,
    /// Controlling terminal (what /dev/tty opens), set by TIOCSCTTY.
    pub ctty: Option<crate::tty::Ctty>,
    pub dumpable: u8,
    pub pdeathsig: u32,
    pub subreaper: bool,
}

pub struct Process {
    /// Global host PID (unique across the system, key in `PROCS`).
    pub pid: i32,
    /// PID visible inside `self.pid_ns` (immutable -> lock-free `SYS_getpid`).
    pub vpid: i32,
    /// This process's own PID namespace (immutable for process lifetime).
    pub pid_ns: Arc<crate::ns::PidNs>,
    /// Hierarchical `(PidNs, local_pid)` chain; `None` when in `init_pid_ns` (zero alloc).
    pub ns_pids: Option<alloc::boxed::Box<[(Arc<crate::ns::PidNs>, i32)]>>,
    /// This process's UserNs (may change on `unshare(CLONE_NEWUSER)`).
    user_ns: SpinLock<Arc<crate::ns::UserNs>>,
    pub inner: SpinLock<ProcInner>,
    pub child_wq: WaitQueue,
    pub exit_wq: Arc<WaitQueue>,
    pub sigactions: SpinLock<[SigAction; 64]>,
    pub shared_pending: AtomicU64,
    pub stopped: AtomicU32,
    pub stop_wq: WaitQueue,
    /// Parent's pid as visible in `self.pid_ns` (`0` if parent is outside `self.pid_ns`),
    /// kept beside `inner.parent` for a lock-free getppid.
    ppid: core::sync::atomic::AtomicI32,
    /// Namespace-visible effective uid for lock-free `SYS_geteuid`.
    euid: AtomicU32,
    /// Host effective uid (`keuid`) for lock-free capability/owner checks.
    keuid: AtomicU32,
    /// Effective capability mask for lock-free `ns_capable` checks.
    cap_eff: AtomicU64,
    /// True when in `init_user_ns` (lock-free fast path for `stat`/VFS UID mapping).
    in_init_userns: core::sync::atomic::AtomicBool,
    fsize_limit: AtomicU64,
    pub nice: core::sync::atomic::AtomicI32,
}

static PROCS: SpinLock<BTreeMap<i32, Weak<Process>>> = SpinLock::new(BTreeMap::new());

pub fn find_proc(pid: i32) -> Option<Arc<Process>> { PROCS.lock().get(&pid).and_then(|w| w.upgrade()) }
pub fn all_procs() -> Vec<Arc<Process>> { PROCS.lock().values().filter_map(|w| w.upgrade()).collect() }

const RLIM_INF: u64 = u64::MAX;
fn default_rlimits() -> [(u64, u64); 16] {
    let mut r = [(RLIM_INF, RLIM_INF); 16];
    r[3] = (8 << 20, RLIM_INF);  // STACK
    r[4] = (0, RLIM_INF);        // CORE
    r[6] = (63432, 63432);       // NPROC
    r[7] = (1024, 4096);         // NOFILE
    r[8] = (8 << 20, 8 << 20);   // MEMLOCK
    r[11] = (63432, 63432);      // SIGPENDING
    r[12] = (819200, 819200);    // MSGQUEUE
    r[13] = (0, 0);              // NICE
    r[14] = (0, 0);              // RTPRIO
    r
}

impl Process {
    pub fn new(pid: i32, parent: Weak<Process>, pgid: i32, sid: i32) -> Arc<Process> {
        Self::new_in_ns(
            pid,
            pid,
            crate::ns::init_pid_ns().clone(),
            None,
            crate::ns::init_user_ns().clone(),
            parent,
            pgid,
            sid,
        )
    }

    pub fn new_in_ns(
        pid: i32,
        vpid: i32,
        pid_ns: Arc<crate::ns::PidNs>,
        ns_pids: Option<alloc::boxed::Box<[(Arc<crate::ns::PidNs>, i32)]>>,
        user_ns: Arc<crate::ns::UserNs>,
        parent: Weak<Process>,
        pgid: i32,
        sid: i32,
    ) -> Arc<Process> {
        let ppid = parent.upgrade().map(|p| p.pid_in_ns(&pid_ns)).unwrap_or(0);
        let in_init_userns = user_ns.is_init;
        let p = Arc::new(Process {
            pid,
            vpid,
            pid_ns,
            ns_pids,
            user_ns: SpinLock::new(user_ns),
            ppid: core::sync::atomic::AtomicI32::new(ppid),
            euid: AtomicU32::new(0),
            keuid: AtomicU32::new(0),
            cap_eff: AtomicU64::new(crate::ns::CAP_FULL_SET),
            in_init_userns: core::sync::atomic::AtomicBool::new(in_init_userns),
            fsize_limit: AtomicU64::new(RLIM_INF),
            nice: core::sync::atomic::AtomicI32::new(0),
            inner: SpinLock::new(ProcInner {
                parent, children: Vec::new(), threads: Vec::new(), tracees: Vec::new(), tracee_exits: Vec::new(), pgid, sid, exit_status: None, exit_signal: 17,
                group_exiting: None, creds: Creds::default(), groups: Vec::new(), stop_report: None,
                rlimits: default_rlimits(), cutime: 0, ctty: None, dumpable: 1, pdeathsig: 0, subreaper: false,
            }),
            child_wq: WaitQueue::new(),
            exit_wq: Arc::new(WaitQueue::new()),
            sigactions: SpinLock::new([SigAction::default(); 64]),
            shared_pending: AtomicU64::new(0),
            stopped: AtomicU32::new(0),
            stop_wq: WaitQueue::new(),
        });
        PROCS.lock().insert(pid, Arc::downgrade(&p));
        if let Some(ref chain) = p.ns_pids {
            for (pns, local) in chain.iter() {
                pns.register_proc(*local, &p);
            }
        }
        p
    }
    pub fn pgid(&self) -> i32 { self.inner.lock().pgid }
    pub fn sid(&self) -> i32 { self.inner.lock().sid }
    pub fn pgid_in_ns(&self, ns: &Arc<crate::ns::PidNs>) -> i32 {
        let pg = self.inner.lock().pgid;
        if ns.is_init { return pg; }
        find_proc(pg).map(|leader| leader.pid_in_ns(ns)).unwrap_or(0)
    }
    pub fn sid_in_ns(&self, ns: &Arc<crate::ns::PidNs>) -> i32 {
        let s = self.inner.lock().sid;
        if ns.is_init { return s; }
        find_proc(s).map(|leader| leader.pid_in_ns(ns)).unwrap_or(0)
    }
    #[inline]
    pub fn pid_in_ns(&self, ns: &Arc<crate::ns::PidNs>) -> i32 {
        if ns.is_init {
            return self.pid;
        }
        if Arc::ptr_eq(&self.pid_ns, ns) {
            return self.vpid;
        }
        if let Some(ref chain) = self.ns_pids {
            for (pns, local) in chain.iter() {
                if Arc::ptr_eq(pns, ns) {
                    return *local;
                }
            }
        }
        0
    }
    /// Outer-to-inner PID chain for `/proc/<pid>/status` `NSpid:`.
    pub fn ns_pid_chain(&self) -> Vec<i32> {
        let mut out = alloc::vec![self.pid];
        if let Some(ref chain) = self.ns_pids {
            // `chain` is inner-to-outer (level N down to 1); reverse to outer-to-inner
            for (_, local) in chain.iter().rev() {
                out.push(*local);
            }
        }
        out
    }
    #[inline] pub fn ppid(&self) -> i32 { self.ppid.load(Ordering::Relaxed) }
    #[inline] pub fn euid(&self) -> u32 { self.euid.load(Ordering::Relaxed) }
    #[inline] pub fn set_euid(&self, v: u32) { self.euid.store(v, Ordering::Relaxed) }
    #[inline] pub fn keuid(&self) -> u32 { self.keuid.load(Ordering::Relaxed) }
    #[inline] pub fn set_keuid(&self, v: u32) { self.keuid.store(v, Ordering::Relaxed) }
    #[inline] pub fn cap_eff(&self) -> u64 { self.cap_eff.load(Ordering::Relaxed) }
    #[inline] pub fn set_cap_eff(&self, v: u64) { self.cap_eff.store(v, Ordering::Relaxed) }
    #[inline] pub fn in_init_userns(&self) -> bool { self.in_init_userns.load(Ordering::Relaxed) }
    #[inline] pub fn user_ns(&self) -> Arc<crate::ns::UserNs> { self.user_ns.lock().clone() }
    pub fn set_user_ns(&self, ns: Arc<crate::ns::UserNs>) {
        self.in_init_userns.store(ns.is_init, Ordering::Release);
        *self.user_ns.lock() = ns;
        self.refresh_ns_euid();
    }
    pub fn refresh_ns_euid(&self) {
        let ns = self.user_ns();
        let ke = self.keuid();
        self.set_euid(ns.from_kuid(ke));
    }
    #[inline] pub fn fsize_limit(&self) -> u64 { self.fsize_limit.load(Ordering::Relaxed) }
    #[inline] pub fn set_fsize_limit(&self, v: u64) { self.fsize_limit.store(v, Ordering::Relaxed) }
    pub fn creds(&self) -> Creds { self.inner.lock().creds }

    /// POSIX permission bits (r=4, w=2, x=1) for `st_uid`/`st_gid`/`st_mode`,
    /// matching Linux `generic_permission()` / `in_group_p()` by checking both
    /// primary (`egid`, or `gid` when `use_real`) and supplementary `groups`.
    pub fn perm_bits(&self, st_uid: u32, st_gid: u32, st_mode: u32, use_real: bool) -> u32 {
        let inner = self.inner.lock();
        let (uid, gid) = if use_real {
            (inner.creds.uid, inner.creds.gid)
        } else {
            (inner.creds.euid, inner.creds.egid)
        };
        let shifted = if st_uid == uid {
            st_mode >> 6
        } else if st_gid == gid || inner.groups.contains(&st_gid) {
            st_mode >> 3
        } else {
            st_mode
        };
        shifted & 7
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(ref chain) = self.ns_pids {
            for (pns, local) in chain.iter() {
                pns.unregister_proc(*local);
            }
        }
        let mut p = PROCS.lock();
        if p.get(&self.pid).map(|w| w.strong_count() == 0).unwrap_or(false) { p.remove(&self.pid); }
    }
}

pub const CLONE_VM: u64 = 0x100;
pub const CLONE_FS: u64 = 0x200;
pub const CLONE_FILES: u64 = 0x400;
pub const CLONE_SIGHAND: u64 = 0x800;
pub const CLONE_PIDFD: u64 = 0x1000;
pub const CLONE_PTRACE: u64 = 0x2000;
pub const CLONE_VFORK: u64 = 0x4000;
pub const CLONE_PARENT: u64 = 0x8000;
pub const CLONE_THREAD: u64 = 0x10000;
pub const CLONE_NEWNS: u64 = 0x20000;
pub const CLONE_SYSVSEM: u64 = 0x40000;
pub const CLONE_SETTLS: u64 = 0x80000;
pub const CLONE_PARENT_SETTID: u64 = 0x100000;
pub const CLONE_CHILD_CLEARTID: u64 = 0x200000;
pub const CLONE_DETACHED: u64 = 0x400000;
pub const CLONE_CHILD_SETTID: u64 = 0x1000000;
pub const CLONE_NEWUSER: u64 = 0x1000_0000;
pub const CLONE_NEWPID: u64 = 0x2000_0000;
pub const CLONE_NEWNET: u64 = 0x4000_0000;

pub struct CloneArgs { pub flags: u64, pub stack: u64, pub parent_tid: u64, pub child_tid: u64, pub tls: u64, pub exit_signal: u32 }

/// Allocate local IDs for every non-init PidNs from `ns` up to level 1.
fn alloc_ns_chain(ns: &Arc<crate::ns::PidNs>) -> KResult<(i32, Option<alloc::boxed::Box<[(Arc<crate::ns::PidNs>, i32)]>>)> {
    if ns.is_init {
        return Ok((0, None));
    }
    let mut chain: Vec<(Arc<crate::ns::PidNs>, i32)> = Vec::new();
    let mut cur = Some(ns.clone());
    while let Some(pns) = cur {
        if pns.is_init {
            break;
        }
        let local = pns.alloc_local_id()?;
        let next = pns.parent.clone();
        chain.push((pns, local));
        cur = next;
    }
    let v = chain[0].1;
    Ok((v, Some(chain.into_boxed_slice())))
}

pub fn clone(f: &mut TrapFrame, a: CloneArgs) -> KResult<i32> {
    let cur = current_arc();
    let fl = a.flags;
    if fl & CLONE_THREAD != 0 && fl & CLONE_SIGHAND == 0 { return Err(EINVAL) }
    if fl & CLONE_SIGHAND != 0 && fl & CLONE_VM == 0 { return Err(EINVAL) }
    if fl & CLONE_NEWUSER != 0 && fl & (CLONE_THREAD | CLONE_FS | CLONE_PARENT) != 0 { return Err(EINVAL) }
    if fl & CLONE_NEWPID != 0 && fl & (CLONE_THREAD | CLONE_PARENT | CLONE_SIGHAND) != 0 { return Err(EINVAL) }
    if fl & CLONE_NEWNS != 0 && fl & CLONE_FS != 0 { return Err(EINVAL) }

    // 1. User namespace (processed first so CLONE_NEWUSER | CLONE_NEWPID|NEWNET|NEWNS succeeds unprivileged!)
    let mut child_user_ns = cur.proc.user_ns();
    let mut child_creds = cur.proc.creds();
    if fl & CLONE_NEWUSER != 0 {
        child_user_ns = crate::ns::UserNs::new_child(child_user_ns, child_creds.euid, child_creds.egid)?;
        child_creds.cap_effective = crate::ns::CAP_FULL_SET;
        child_creds.cap_permitted = crate::ns::CAP_FULL_SET;
        child_creds.cap_bounding = crate::ns::CAP_FULL_SET;
        child_creds.cap_inheritable = 0;
    }

    // 2. Capability check for Mount / PID / Net namespaces in child_user_ns
    let need_ns_cap = fl & (CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWNET) != 0;
    if need_ns_cap && !crate::ns::ns_capable(&child_user_ns, child_creds.euid, child_creds.cap_effective, &child_user_ns, crate::ns::CAP_SYS_ADMIN) {
        return Err(EPERM);
    }

    // 3. Build child NsProxy (zero alloc when no new NS flags)
    let cur_ns = cur.ns();
    let child_pid_ns = if fl & CLONE_NEWPID != 0 {
        crate::ns::PidNs::new_child(cur_ns.pid_ns_for_children.clone(), child_user_ns.clone())?
    } else if fl & CLONE_THREAD != 0 {
        cur.proc.pid_ns.clone()
    } else {
        cur_ns.pid_ns_for_children.clone()
    };
    let child_ns = if fl & (CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWNET) != 0 {
        let mnt_ns = if fl & CLONE_NEWNS != 0 {
            crate::ns::MountNs::new_child(&cur_ns.mnt_ns, child_user_ns.clone())
        } else {
            cur_ns.mnt_ns.clone()
        };
        let net_ns = if fl & CLONE_NEWNET != 0 {
            crate::ns::NetNs::new_child(child_user_ns.clone())
        } else {
            cur_ns.net_ns.clone()
        };
        Arc::new(crate::ns::NsProxy {
            mnt_ns,
            pid_ns_for_children: child_pid_ns.clone(),
            net_ns,
        })
    } else {
        cur_ns
    };

    // 4. Allocate host TID and (only if non-init PidNs) hierarchical namespace TIDs
    let (v_raw, ns_chain) = alloc_ns_chain(&child_pid_ns)?;
    let tid = alloc_tid();
    let vtid = if ns_chain.is_some() { v_raw } else { tid };

    let mm = if fl & CLONE_VM != 0 { cur.mm() } else { cur.mm().fork()? };
    let files = if fl & CLONE_FILES != 0 {
        let f = cur.files();
        f.enable_percpu();
        cur.files_shared.store(true, Ordering::Release);
        f
    } else {
        Arc::new(LazyBrRwLock::new(cur.files().read().clone()))
    };
    let fs = if fl & CLONE_FS != 0 {
        cur.fs_shared.store(true, Ordering::Release);
        cur.fs.lock().clone()
    } else {
        let g = cur.fs.lock().clone();
        let cloned = g.lock().clone_ctx();
        Arc::new(SpinLock::new(cloned))
    };
    let proc = if fl & CLONE_THREAD != 0 { cur.proc.clone() } else {
        let pi = cur.proc.inner.lock();
        let parent = if fl & CLONE_PARENT != 0 { pi.parent.clone() } else { Arc::downgrade(&cur.proc) };
        let (pgid, sid, groups, rl, ctty, dumpable) = (pi.pgid, pi.sid, pi.groups.clone(), pi.rlimits, pi.ctty.clone(), pi.dumpable);
        drop(pi);
        let p = Process::new_in_ns(tid, vtid, child_pid_ns.clone(), ns_chain.clone(), child_user_ns.clone(), parent.clone(), pgid, sid);
        {
            let mut ni = p.inner.lock();
            ni.creds = child_creds; ni.groups = groups; ni.rlimits = rl; ni.exit_signal = a.exit_signal; ni.ctty = ctty; ni.dumpable = dumpable;
            p.set_keuid(child_creds.euid);
            p.set_euid(child_user_ns.from_kuid(child_creds.euid));
            p.set_cap_eff(child_creds.cap_effective);
            p.set_fsize_limit(rl[1].0);
            p.nice.store(cur.proc.nice.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        *p.sigactions.lock() = *cur.proc.sigactions.lock();
        if let Some(par) = parent.upgrade() { par.inner.lock().children.push(p.clone()); }
        p
    };
    let t = Task::new_uninit_fpu_ns(tid, vtid, ns_chain, proc.clone(), mm, files, fs, child_ns);
    t.cpu_affinity.store(cur.cpu_affinity.load(Ordering::Relaxed), Ordering::Relaxed);
    if fl & CLONE_FILES != 0 { t.files_shared.store(true, Ordering::Release); }
    if fl & CLONE_FS != 0 { t.fs_shared.store(true, Ordering::Release); }
    {
        let cs = cur.sig.lock();
        let mut ns = t.sig.lock();
        ns.mask = cs.mask;
        ns.altstack = (0, 0, 2);
    }
    *t.comm.lock() = *cur.comm.lock();
    // user state: copy registers + FPU, child returns 0
    cur.save_user_state();
    unsafe { core::ptr::copy_nonoverlapping(cur.fpu_ptr(), t.fpu_ptr(), 1) };
    t.fs_base.store(if fl & CLONE_SETTLS != 0 { a.tls } else { cur.fs_base.load(Ordering::Relaxed) }, Ordering::Relaxed);
    t.gs_base.store(cur.gs_base.load(Ordering::Relaxed), Ordering::Relaxed);
    let mut cf = *f;
    cf.rax = 0;
    if a.stack != 0 { cf.rsp = a.stack; }
    cf.vector = 0;
    t.prime(&cf);
    let ret_tid = t.tid_in_ns(&cur.proc.pid_ns);
    if fl & CLONE_CHILD_CLEARTID != 0 { t.clear_child_tid.store(a.child_tid, Ordering::Relaxed); }
    if fl & CLONE_PARENT_SETTID != 0 { uaccess::write(a.parent_tid, &ret_tid)?; }
    if fl & CLONE_CHILD_SETTID != 0 { t.mm().write_bytes(a.child_tid, &vtid.to_ne_bytes())?; }
    let vfork = if fl & CLONE_VFORK != 0 {
        let c = Arc::new((WaitQueue::new(), AtomicU32::new(0)));
        *t.vfork_done.lock() = Some(c.clone());
        Some(c)
    } else { None };
    let copy_seccomp = |dst: &Task| {
        if cur.no_new_privs.load(Ordering::Acquire) {
            dst.no_new_privs.store(true, Ordering::Release);
        }
        let sm = cur.seccomp_mode.load(Ordering::Acquire);
        if sm != 0 {
            if sm == crate::seccomp::SECCOMP_MODE_FILTER {
                let flt = cur.seccomp.lock().clone();
                if let Some(ref f) = flt {
                    dst.seccomp_head.store(Arc::as_ptr(f) as *mut _, Ordering::Release);
                }
                *dst.seccomp.lock() = flt;
            }
            dst.set_seccomp_mode(sm);
        }
    };
    if fl & CLONE_THREAD != 0 {
        // Inherit seccomp and publish `t` into `threads` atomically under
        // `proc.inner` so a concurrent sibling `SECCOMP_FILTER_FLAG_TSYNC`
        // cannot miss the newly created thread.
        let mut pi = proc.inner.lock();
        copy_seccomp(&t);
        pi.threads.push(t.clone());
    } else {
        {
            let _cur_pi = cur.proc.inner.lock();
            copy_seccomp(&t);
        }
        proc.inner.lock().threads.push(t.clone());
    }
    let ptrace_ev = ptrace::on_clone_attach(&cur, &t, fl);
    sched::wake(&t);
    if let Some((ev, child_tid)) = ptrace_ev {
        let _ = ptrace::ptrace_stop_event(&cur, f, ev, child_tid);
    }
    if let Some(c) = vfork {
        wait_uninterruptible(&[&c.0], || if c.1.load(Ordering::Acquire) != 0 { Some(()) } else { None });
        if ptrace::is_traced(&cur) {
            let want_vfd = cur.ptrace.lock().as_ref().map(|p| p.options & ptrace::PTRACE_O_TRACEVFORKDONE != 0).unwrap_or(false);
            if want_vfd {
                let _ = ptrace::ptrace_stop_event(&cur, f, ptrace::PTRACE_EVENT_VFORK_DONE, ret_tid as u64);
            }
        }
    }
    Ok(ret_tid)
}

/// Linux `unshare(2)`: disassociate parts of the execution context / namespaces.
pub fn unshare(flags: u64) -> KResult<()> {
    let known = CLONE_FILES | CLONE_FS | CLONE_NEWNS | CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET | CLONE_SYSVSEM;
    if flags & !known != 0 {
        return Err(EINVAL);
    }
    let cur = current_arc();
    let new_user = flags & CLONE_NEWUSER != 0;
    if new_user {
        // Linux: unshare(CLONE_NEWUSER) requires single-threaded and not chrooted
        if cur.proc.inner.lock().threads.len() > 1 {
            return Err(EINVAL);
        }
        if cur.fs.lock().lock().chrooted.load(Ordering::Acquire) {
            return Err(EPERM);
        }
    }
    let mut user_ns = cur.proc.user_ns();
    let mut new_user_ns: Option<Arc<crate::ns::UserNs>> = None;
    let keuid = cur.proc.keuid();
    let kegid = cur.proc.creds().egid;
    let mut cap_eff = cur.proc.cap_eff();
    if new_user {
        let u = crate::ns::UserNs::new_child(user_ns, keuid, kegid)?;
        user_ns = u.clone();
        new_user_ns = Some(u);
        cap_eff = crate::ns::CAP_FULL_SET;
    }

    let need_admin = flags & (CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWNET) != 0;
    if need_admin && !crate::ns::ns_capable(&user_ns, keuid, cap_eff, &user_ns, crate::ns::CAP_SYS_ADMIN) {
        return Err(EPERM);
    }

    // Prepare new NsProxy if any of MNT/PID/NET requested
    let cur_ns = cur.ns();
    let new_mnt = if flags & CLONE_NEWNS != 0 {
        Some(crate::ns::MountNs::new_child(&cur_ns.mnt_ns, user_ns.clone()))
    } else {
        None
    };
    let new_pid = if flags & CLONE_NEWPID != 0 {
        Some(crate::ns::PidNs::new_child(cur_ns.pid_ns_for_children.clone(), user_ns.clone())?)
    } else {
        None
    };
    let new_net = if flags & CLONE_NEWNET != 0 {
        Some(crate::ns::NetNs::new_child(user_ns.clone()))
    } else {
        None
    };

    // Commit changes atomically
    if let Some(u) = new_user_ns {
        {
            let mut pi = cur.proc.inner.lock();
            pi.creds.cap_effective = crate::ns::CAP_FULL_SET;
            pi.creds.cap_permitted = crate::ns::CAP_FULL_SET;
            pi.creds.cap_bounding = crate::ns::CAP_FULL_SET;
            pi.creds.cap_inheritable = 0;
        }
        cur.proc.set_cap_eff(crate::ns::CAP_FULL_SET);
        cur.proc.set_user_ns(u);
        // Unshare FS as Linux implies CLONE_FS on CLONE_NEWUSER
        let cloned_fs = cur.fs.lock().lock().clone_ctx();
        *cur.fs.lock() = Arc::new(SpinLock::new(cloned_fs));
        cur.fs_shared.store(false, Ordering::Release);
    }
    if flags & (CLONE_FS | CLONE_NEWNS) != 0 {
        let cloned_fs = cur.fs.lock().lock().clone_ctx();
        *cur.fs.lock() = Arc::new(SpinLock::new(cloned_fs));
        cur.fs_shared.store(false, Ordering::Release);
    }
    if flags & CLONE_FILES != 0 {
        let cloned_fdt = Arc::new(LazyBrRwLock::new(cur.files().read().clone()));
        cur.set_files(cloned_fdt);
        cur.files_shared.store(false, Ordering::Release);
    }
    if new_mnt.is_some() || new_pid.is_some() || new_net.is_some() {
        let mnt_changed = new_mnt.is_some();
        let next_ns = Arc::new(crate::ns::NsProxy {
            mnt_ns: new_mnt.unwrap_or_else(|| cur_ns.mnt_ns.clone()),
            pid_ns_for_children: new_pid.unwrap_or_else(|| cur_ns.pid_ns_for_children.clone()),
            net_ns: new_net.unwrap_or_else(|| cur_ns.net_ns.clone()),
        });
        *cur.ns.lock() = next_ns;
        if mnt_changed {
            cur.custom_vfs.store(true, Ordering::Release);
        }
    }
    Ok(())
}

pub fn release_vfork(t: &Task) {
    let done = t.vfork_done.lock().take();
    if let Some(c) = done {
        c.1.store(1, Ordering::Release);
        c.0.wake_all();
    }
}

/// Terminate the calling thread. If it is the last one, the process becomes a zombie.
pub fn exit_thread(status: i32) -> ! {
    exit_thread_with_frame(status, None)
}

pub fn exit_thread_with_frame(status: i32, f: Option<&mut TrapFrame>) -> ! {
    let cur = current_arc();
    ptrace::on_tracee_exit(&cur, f, status);
    release_vfork(&cur);
    let ctid = cur.clear_child_tid.swap(0, Ordering::Relaxed);
    if ctid != 0 {
        if uaccess::write(ctid, &0u32).is_ok() { let _ = super::futex::wake(ctid, 1, u32::MAX); }
    }
    super::futex::exit_robust_list(&cur);
    let proc = cur.proc.clone();
    let last = {
        let mut pi = proc.inner.lock();
        pi.threads.retain(|t| !Arc::ptr_eq(t, &cur));
        pi.threads.is_empty()
    };
    // drop resources we can release now (reuse shared empty FdTable to avoid heap alloc on exit)
    let empty_fdt = EMPTY_FDT.try_get().cloned().unwrap_or_else(|| {
        let f = Arc::new(LazyBrRwLock::new(FdTable::new()));
        EMPTY_FDT.set(f.clone());
        f
    });
    let old_files = cur.set_files(empty_fdt);
    drop(old_files);
    if last { exit_process(&proc, status); }
    // switch to kernel page tables before dropping our mm
    let kmm = KERNEL_MM.get().clone();
    let old_mm = cur.set_mm(kmm);
    crate::mm::vm::switch_to_kernel_mm();
    drop(old_mm);
    sched::release_cpu_state(&cur);
    cur.set_state(State::Dead);
    drop(proc);
    drop(cur);
    sched::schedule();
    unreachable!("dead task scheduled");
}

pub static KERNEL_MM: crate::sync::Once<Arc<Mm>> = crate::sync::Once::new();
static EMPTY_FDT: crate::sync::Once<Arc<LazyBrRwLock<FdTable>>> = crate::sync::Once::new();

fn exit_process(proc: &Arc<Process>, status: i32) {
    ptrace::on_tracer_exit(proc);
    crate::fs::locks::release_all_posix(proc.pid);
    let status = proc.inner.lock().group_exiting.unwrap_or(status);

    // If PID 1 of a non-init PidNs exits, zap all remaining members of this PidNs
    // (Linux zap_pid_ns_processes) before notifying our parent in the outer PidNs.
    if proc.vpid == 1 && !proc.pid_ns.is_init {
        proc.pid_ns.dead.store(true, Ordering::Release);
        for (_, member) in proc.pid_ns.all_procs() {
            if !Arc::ptr_eq(&member, proc) {
                signal::send_proc_ex(&member, signal::SIGKILL, None, true);
            }
        }
        // Reap any children until all other live members in this PidNs have exited.
        wait_uninterruptible(&[&proc.child_wq], || {
            let mut mi = proc.inner.lock();
            mi.children.retain(|c| {
                let dead = {
                    let ci = c.inner.lock();
                    ci.exit_status.is_some() && ci.threads.is_empty()
                };
                if dead {
                    PROCS.lock().remove(&c.pid);
                    false
                } else {
                    true
                }
            });
            drop(mi);
            let any_other = proc.pid_ns.all_procs().into_iter().any(|(_, m)| {
                !Arc::ptr_eq(&m, proc) && {
                    let mi = m.inner.lock();
                    mi.exit_status.is_none() || !mi.threads.is_empty()
                }
            });
            if any_other { None } else { Some(()) }
        });
    }

    // Find nearest living subreaper ancestor within the same PidNs, falling back to this PidNs's PID 1.
    let mut reaper = None;
    {
        let mut anc = proc.inner.lock().parent.upgrade();
        while let Some(a) = anc {
            if !Arc::ptr_eq(&a.pid_ns, &proc.pid_ns) {
                break;
            }
            let (is_sr, dead, next_p) = {
                let ai = a.inner.lock();
                (ai.subreaper, ai.exit_status.is_some(), ai.parent.upgrade())
            };
            if is_sr && !dead { reaper = Some(a); break }
            if a.vpid == 1 { break }
            anc = next_p;
        }
    }
    let reaper = reaper.or_else(|| {
        if proc.pid_ns.is_init {
            find_proc(1)
        } else {
            proc.pid_ns.reaper.lock().upgrade()
        }
    });
    let children = core::mem::take(&mut proc.inner.lock().children);
    let mut zombie_to_reaper = false;
    if let Some(reaper) = &reaper {
        if !Arc::ptr_eq(reaper, proc) {
            for c in children {
                let pds = {
                    let mut ci = c.inner.lock();
                    ci.parent = Arc::downgrade(reaper);
                    if ci.exit_status.is_some() { zombie_to_reaper = true; }
                    ci.pdeathsig
                };
                c.ppid.store(reaper.pid_in_ns(&c.pid_ns), Ordering::Relaxed);
                reaper.inner.lock().children.push(c.clone());
                if pds != 0 { signal::send_proc(&c, pds, None); }
            }
        }
    }
    if zombie_to_reaper { if let Some(r) = &reaper { r.child_wq.wake_all(); } }
    let (parent, sig) = {
        let mut pi = proc.inner.lock();
        pi.exit_status = Some(status);
        (pi.parent.upgrade(), pi.exit_signal)
    };
    proc.exit_wq.wake_all();
    if proc.pid == 1 && proc.pid_ns.is_init {
        crate::println!("ferrite: init exited with status {:#x}", status);
        crate::power::poweroff((status >> 8) & 0xff);
    }
    if let Some(parent) = parent {
        // auto-reap if parent ignores SIGCHLD or set SA_NOCLDWAIT
        let act = parent.sigactions.lock()[(signal::SIGCHLD - 1) as usize];
        if sig == signal::SIGCHLD && (act.handler == signal::SIG_IGN || act.flags & signal::SA_NOCLDWAIT != 0) {
            parent.inner.lock().children.retain(|c| !Arc::ptr_eq(c, proc));
            PROCS.lock().remove(&proc.pid);
        } else if sig != 0 {
            let mut info = signal::SigInfo::default();
            info.signo = sig as i32;
            info.code = if status & 0x7f == 0 { 1 } else if status & 0x80 != 0 { 3 } else { 2 }; // CLD_EXITED/KILLED/DUMPED
            info.pid = proc.pid_in_ns(&parent.pid_ns);
            info.uid = parent.user_ns().from_kuid(proc.creds().uid);
            info.status = if status & 0x7f == 0 { (status >> 8) & 0xff } else { status & 0x7f };
            signal::send_proc(&parent, sig, Some(info));
        }
        parent.child_wq.wake_all();
    }
}

/// Kill all threads of the group and exit (exit_group / fatal signal).
pub fn exit_group(status: i32) -> ! {
    exit_group_with_frame(status, None)
}

pub fn exit_group_with_frame(status: i32, f: Option<&mut TrapFrame>) -> ! {
    let cur = current_arc();
    let others: Vec<Arc<Task>> = {
        let mut pi = cur.proc.inner.lock();
        if pi.group_exiting.is_none() { pi.group_exiting = Some(status); }
        pi.threads.iter().filter(|t| !Arc::ptr_eq(t, &cur)).cloned().collect()
    };
    for t in others {
        t.sig.lock().pending |= 1 << (signal::SIGKILL - 1);
        t.kick_signals();
        t.ptrace_wq.wake_all();
        sched::wake(&t);
        sched::kick_task_signal(&t);
    }
    drop(cur);
    exit_thread_with_frame(status, f)
}

pub const WNOHANG: u32 = 1;
pub const WUNTRACED: u32 = 2;
pub const WEXITED: u32 = 4;
pub const WCONTINUED: u32 = 8;
pub const WNOWAIT: u32 = 0x0100_0000;
pub const WALL: u32 = 0x4000_0000;
pub const WCLONE: u32 = 0x8000_0000;

pub enum WaitTarget { Any, Pid(i32), Pgid(i32) }

/// Returns (pid, status, child) of a waited child or 0 with WNOHANG.
pub fn wait(target: WaitTarget, options: u32) -> KResult<(i32, i32, Option<(u64, u64)>)> {
    let cur = current_arc();
    let me = cur.proc.clone();
    wait_until(&[&me.child_wq], None, || {
        // Check ptrace tracees first (includes per-TID stops and non-child attached tracees).
        let (traced_any, traced_report) = ptrace::poll_tracee_wait(&me, &target, options);
        if let Some((pid, st)) = traced_report {
            return Some(Ok((pid, st, None)));
        }
        let mut mi = me.inner.lock();
        let mut found_any = traced_any;
        let mut idx = None;
        let mut report = None;
        for (i, c) in mi.children.iter().enumerate() {
            let ok = match target {
                WaitTarget::Any => true,
                WaitTarget::Pid(p) => c.pid_in_ns(&me.pid_ns) == p,
                WaitTarget::Pgid(g) => c.pgid_in_ns(&me.pid_ns) == g,
            };
            if !ok { continue }
            // __WCLONE semantics: only children with exit_signal != SIGCHLD
            let es = c.inner.lock().exit_signal;
            if options & WALL == 0 && ((options & WCLONE != 0) != (es != 17)) { continue }
            found_any = true;
            let mut ci = c.inner.lock();
            if let Some(st) = ci.exit_status {
                if ci.threads.is_empty() && options & WEXITED != 0 { idx = Some((i, st)); break }
            }
            if let Some(st) = ci.stop_report {
                let is_cont = st == 0xffff;
                if (is_cont && options & WCONTINUED != 0) || (!is_cont && options & WUNTRACED != 0) {
                    if options & WNOWAIT == 0 { ci.stop_report = None; }
                    report = Some((c.pid_in_ns(&me.pid_ns), st));
                    break;
                }
            }
        }
        if let Some((pid, st)) = report { return Some(Ok((pid, st, None))) }
        if let Some((i, st)) = idx {
            let c = if options & WNOWAIT != 0 {
                mi.children[i].clone()
            } else {
                let c = mi.children.remove(i);
                PROCS.lock().remove(&c.pid);
                c
            };
            let cut = c.inner.lock().cutime;
            mi.cutime += cut;
            return Some(Ok((c.pid_in_ns(&me.pid_ns), st, Some((cut, 0)))));
        }
        if !found_any { return Some(Err(ECHILD)) }
        if options & WNOHANG != 0 { return Some(Ok((0, 0, None))) }
        None
    })?
}

pub fn setpgid(pid: i32, pgid: i32) -> KResult<()> {
    let cur = current();
    let p = if pid == 0 { cur.proc.clone() } else { cur.proc.pid_ns.find_proc(pid).ok_or(ESRCH)? };
    let pgid_host = if pgid == 0 {
        p.pid
    } else if pgid < 0 {
        return Err(EINVAL);
    } else if cur.proc.pid_ns.is_init {
        pgid
    } else {
        cur.proc.pid_ns.find_proc(pgid).map(|l| l.pid).unwrap_or(pgid)
    };
    let mut pi = p.inner.lock();
    if pi.sid == p.pid { return Err(EPERM) }
    pi.pgid = pgid_host;
    Ok(())
}

pub fn setsid() -> KResult<i32> {
    let cur = current();
    let p = &cur.proc;
    if p.pid_ns.all_procs().iter().any(|(_, q)| q.pid != p.pid && q.pgid() == p.pid) { return Err(EPERM) }
    let mut pi = p.inner.lock();
    if pi.pgid == p.pid { return Err(EPERM) }
    pi.pgid = p.pid;
    pi.sid = p.pid;
    pi.ctty = None;
    Ok(p.vpid)
}
