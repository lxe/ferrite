//! Tasks (threads) and processes (thread groups).
pub mod sched;
pub mod wait;
pub mod signal;
pub mod exec;
pub mod process;
pub mod ptrace;
pub mod futex;
pub mod kthread;

/// Bitmask on `Task::syscall_work` (checked with a single relaxed load on syscall entry).
pub const SW_SECCOMP: u8 = 1 << 0;
pub const SW_PTRACE_SYSCALL: u8 = 1 << 1;
pub const SW_PTRACE_SINGLESTEP: u8 = 1 << 2;
pub const SW_KSTRACE: u8 = 1 << 3;

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use crate::arch::{cpu, gdt};
use crate::arch::trap::TrapFrame;
use crate::fs::{FdTable, Inode};
use crate::mm::{frame, p2v, vm::Mm};
use crate::sync::{LazyBrRwLock, SpinLock};
use signal::SigInfo;
use wait::WaitQueue;

#[cfg(feature = "nvidia")]
pub const KSTACK_ORDER: usize = 4; // 64 KiB kernel stack for nv-kernel.o / nv-modeset-kernel.o RM/KMS call depth
#[cfg(not(feature = "nvidia"))]
pub const KSTACK_ORDER: usize = 2; // 16 KiB kernel stack
pub const KSTACK_SIZE: u64 = 4096 << KSTACK_ORDER;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum State { New = 0, Runnable = 1, Running = 2, Sleeping = 3, Stopped = 4, Dead = 5 }

/// SMP `Task::on_cpu` state machine (closes the stale-stack & wake-during-sleep races):
/// - `OFF (0)`: task is not executing on any CPU; its `ctx_rsp`, FPU, and bases are flushed to RAM.
/// - `ON (1)`: task is executing on a CPU (or switching off before `finish_switch`).
/// - `WAKE_PENDING (2)`: `sched::wake` raced while `on_cpu == ON`; `schedule()` or `finish_switch()`
///   must keep/re-enqueue the task.
pub const ON_CPU_OFF: u8 = 0;
pub const ON_CPU_ON: u8 = 1;
pub const ON_CPU_WAKE_PENDING: u8 = 2;

#[inline(always)]
pub const fn pack_sched(s: State, oc: u8) -> u32 { (s as u32) | ((oc as u32) << 8) }
#[inline(always)]
pub fn unpack_sched(v: u32) -> (State, u8) {
    let s = unsafe { core::mem::transmute::<u32, State>(v & 0xff) };
    (s, ((v >> 8) & 0xff) as u8)
}

/// XSAVE area (standard format). x87 + SSE + AVX on Raptor Lake = 832 bytes.
pub const XSAVE_MAX: usize = 1024;
#[repr(C, align(64))]
#[derive(Clone)]
pub struct FpuArea(pub [u8; XSAVE_MAX]);
impl FpuArea {
    /// All components in their init state (xstate_bv = 0); legacy fields set
    /// so the area is also valid if read as an FXSAVE image.
    pub fn initial() -> Self {
        let mut a = FpuArea([0; XSAVE_MAX]);
        a.0[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
        a.0[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        a.0[28..32].copy_from_slice(&0xffffu32.to_le_bytes());
        a
    }
    /// Initialize an `FpuArea` in place without an intermediate 1 KiB stack copy.
    pub unsafe fn write_initial(dst: *mut Self) {
        unsafe {
            let p = dst as *mut u8;
            core::ptr::write_bytes(p, 0, XSAVE_MAX);
            core::ptr::copy_nonoverlapping(&0x37fu16.to_le_bytes()[0], p, 2);
            core::ptr::copy_nonoverlapping(&0x1f80u32.to_le_bytes()[0], p.add(24), 4);
            core::ptr::copy_nonoverlapping(&0xffffu32.to_le_bytes()[0], p.add(28), 4);
        }
    }
}

/// Packed return-to-user work flags: independent `AtomicBool` fields let
/// writers use plain stores (no `lock` RMW prefix) while `exit_to_user_fast`
/// checks both in a single 16-bit load.
#[repr(C, align(2))]
pub struct UserFlags {
    pub sig_hint: AtomicBool,
    pub need_fpu: AtomicBool,
}
impl UserFlags {
    pub const fn new() -> Self {
        Self { sig_hint: AtomicBool::new(false), need_fpu: AtomicBool::new(false) }
    }
    #[inline(always)]
    pub fn any(&self) -> bool {
        let p = self as *const Self as *const AtomicU16;
        unsafe { (*p).load(Ordering::Acquire) != 0 }
    }
}

static XSAVE_SIZE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(512);
pub const XCR0: u64 = 0b111; // x87 | SSE | AVX
pub fn xsave_size() -> usize { XSAVE_SIZE.load(Ordering::Relaxed) }
/// Enable XSAVE with x87/SSE/AVX for user space.
pub fn fpu_init() {
    unsafe {
        cpu::write_cr4(cpu::read_cr4() | (1 << 18));
        core::arch::asm!("xsetbv", in("ecx") 0u32, in("eax") XCR0 as u32, in("edx") 0u32, options(nostack));
    }
    let (_, ebx, _, _) = cpu::cpuid(0xd, 0);
    assert!(ebx as usize <= XSAVE_MAX);
    XSAVE_SIZE.store(ebx as usize, Ordering::Relaxed);
}

pub struct FsCtx {
    pub cwd: Arc<dyn Inode>,
    pub cwd_path: Vec<u8>,
    pub root: Arc<dyn Inode>,
    pub root_path: Vec<u8>,
    pub chrooted: AtomicBool,
    pub umask: u32,
}

impl FsCtx {
    pub fn new_root(root: Arc<dyn Inode>) -> Self {
        Self {
            cwd: root.clone(),
            cwd_path: b"/".to_vec(),
            root,
            root_path: b"/".to_vec(),
            chrooted: AtomicBool::new(false),
            umask: 0o022,
        }
    }
    pub fn clone_ctx(&self) -> Self {
        Self {
            cwd: self.cwd.clone(),
            cwd_path: self.cwd_path.clone(),
            root: self.root.clone(),
            root_path: self.root_path.clone(),
            chrooted: AtomicBool::new(self.chrooted.load(Ordering::Acquire)),
            umask: self.umask,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Creds {
    /// Host (init UserNs) UIDs/GIDs (Linux `kuid`/`kgid`).
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub cap_effective: u64,
    pub cap_permitted: u64,
    pub cap_inheritable: u64,
    pub cap_bounding: u64,
    pub keepcaps: bool,
}

impl Default for Creds {
    fn default() -> Self {
        Self {
            uid: 0,
            euid: 0,
            suid: 0,
            gid: 0,
            egid: 0,
            sgid: 0,
            cap_effective: crate::ns::CAP_FULL_SET,
            cap_permitted: crate::ns::CAP_FULL_SET,
            cap_inheritable: 0,
            cap_bounding: crate::ns::CAP_FULL_SET,
            keepcaps: false,
        }
    }
}

pub struct ThreadSig {
    pub mask: u64,
    pub pending: u64,
    /// Inline 1-slot cache for the common single-pending-signal case (zero heap alloc);
    /// spills to `extra_info` only if multiple distinct signals are queued simultaneously.
    last_info: (u32, SigInfo),
    extra_info: Vec<(u32, SigInfo)>,
    pub rt_queue: Vec<(u32, SigInfo)>,
    pub altstack: (u64, u64, i32), // sp, size, flags
    pub saved_mask: Option<u64>,   // restore after handler (sigsuspend/ppoll)
}

impl ThreadSig {
    pub const fn new() -> Self {
        Self {
            mask: 0,
            pending: 0,
            last_info: (0, SigInfo { signo: 0, errno: 0, code: 0, pid: 0, uid: 0, status: 0, addr: 0, value: 0, timerid: 0, overrun: 0, syscall: 0, arch: 0 }),
            extra_info: Vec::new(),
            rt_queue: Vec::new(),
            altstack: (0, 0, 2),
            saved_mask: None,
        }
    }
    #[inline]
    pub fn set_info(&mut self, sig: u32, si: SigInfo) {
        if self.last_info.0 == 0 || self.last_info.0 == sig {
            self.last_info = (sig, si);
            return;
        }
        if let Some((_, slot)) = self.extra_info.iter_mut().find(|(s, _)| *s == sig) {
            *slot = si;
        } else {
            self.extra_info.push((sig, si));
        }
    }
    #[inline]
    pub fn take_info(&mut self, sig: u32) -> SigInfo {
        if self.last_info.0 == sig {
            self.last_info.0 = 0;
            return self.last_info.1;
        }
        if let Some(i) = self.extra_info.iter().position(|(s, _)| *s == sig) {
            return self.extra_info.swap_remove(i).1;
        }
        SigInfo { signo: sig as i32, ..Default::default() }
    }
}

pub struct Task {
    /// Global host TID (unique across the system, key in `TASKS`).
    pub tid: i32,
    /// TID visible inside `self.proc.pid_ns` (immutable -> lock-free `SYS_gettid`).
    pub vtid: i32,
    /// Hierarchical `(PidNs, local_tid)` chain; `None` when in `init_pid_ns` (zero alloc).
    pub ns_tids: Option<alloc::boxed::Box<[(Arc<crate::ns::PidNs>, i32)]>>,
    kstack: usize,
    pub ctx_rsp: UnsafeCell<u64>,
    /// Packed `(State as u8) | ((on_cpu as u8) << 8)` updated atomically so `sched::wake`
    /// never suffers an ABA race between checking `on_cpu == ON_CPU_OFF` and `cas_state`.
    pub(crate) sched_state: AtomicU32,
    pub running_cpu: AtomicI32,
    pub last_cpu: AtomicU32,
    pub cpu_affinity: AtomicU64,
    pub proc: Arc<process::Process>,
    pub mm: SpinLock<Arc<Mm>>,
    pml4: AtomicU64,
    mm_ptr: AtomicPtr<Mm>,
    pub files: SpinLock<Arc<LazyBrRwLock<FdTable>>>,
    files_ptr: AtomicPtr<LazyBrRwLock<FdTable>>,
    /// True if another thread shares this FdTable (CLONE_FILES); false lets
    /// syscalls borrow &File lock-free like Linux's __fget_light.
    pub files_shared: AtomicBool,
    /// True if another task shares `fs` (CLONE_FS).
    pub fs_shared: AtomicBool,
    /// Fast-path gate for VFS walks: false when unchrooted and in `init_mnt_ns`.
    pub custom_vfs: AtomicBool,
    /// Unified syscall-entry work mask (`SW_SECCOMP | SW_PTRACE_* | SW_KSTRACE`).
    /// Single relaxed load on every syscall replaces separate seccomp + strace checks.
    pub syscall_work: AtomicU8,
    /// Seccomp mode (0=disabled, 1=strict, 2=filter).
    pub seccomp_mode: AtomicU8,
    /// Sticky `PR_SET_NO_NEW_PRIVS` flag (survives fork/clone/exec).
    pub no_new_privs: AtomicBool,
    /// Immutable COW seccomp filter chain (`None` when `seccomp_mode != 2`).
    /// Append-only for the lifetime of the task, so `seccomp_head` is safe for
    /// lock-free owner reads on every syscall.
    pub seccomp: SpinLock<Option<Arc<crate::seccomp::SeccompFilter>>>,
    pub seccomp_head: AtomicPtr<crate::seccomp::SeccompFilter>,
    /// Host PID of current ptrace tracer (`0` when untraced; guards cold `ptrace` lock).
    pub tracer_tid: AtomicI32,
    /// Cold ptrace state (`None` on untraced tasks -> zero heap allocation on fork/clone).
    pub ptrace: SpinLock<Option<alloc::boxed::Box<ptrace::PtraceState>>>,
    pub ptrace_wq: WaitQueue,
    /// Namespace proxy (`mnt_ns`, `pid_ns_for_children`, `net_ns`).
    pub ns: SpinLock<Arc<crate::ns::NsProxy>>,
    /// Packed return-to-user work flags (signal hint + deferred FPU restore).
    pub user_flags: UserFlags,
    /// Set by a sibling thread calling execve(): this thread must call exit_thread(0),
    /// never exit_group(SIGKILL).
    pub exec_killed: AtomicBool,
    pub fs: SpinLock<Arc<SpinLock<FsCtx>>>,
    pub sig: SpinLock<ThreadSig>,
    pub fpu: UnsafeCell<MaybeUninit<FpuArea>>,
    pub fs_base: AtomicU64,
    pub gs_base: AtomicU64,
    pub clear_child_tid: AtomicU64,
    pub robust_list: AtomicU64,
    pub vfork_done: SpinLock<Option<Arc<(WaitQueue, AtomicU32)>>>,
    pub comm: SpinLock<[u8; 16]>,
    pub exit_code: AtomicI32,
    pub start_time: u64,
    pub utime_ns: AtomicU64,
    pub stime_ns: AtomicU64,
    pub last_sched_in: AtomicU64,
    pub vruntime: AtomicU64,
}
unsafe impl Sync for Task {}
unsafe impl Send for Task {}

static TASKS: SpinLock<BTreeMap<i32, Weak<Task>>> = SpinLock::new(BTreeMap::new());
static NEXT_TID: AtomicI32 = AtomicI32::new(1);

pub fn alloc_tid() -> i32 { NEXT_TID.fetch_add(1, Ordering::Relaxed) }
pub fn find_task(tid: i32) -> Option<Arc<Task>> { TASKS.lock().get(&tid).and_then(|w| w.upgrade()) }
pub fn all_tids() -> Vec<i32> { TASKS.lock().keys().copied().collect() }

impl Task {
    pub fn new(tid: i32, proc: Arc<process::Process>, mm: Arc<Mm>, files: Arc<LazyBrRwLock<FdTable>>, fs: Arc<SpinLock<FsCtx>>) -> Arc<Task> {
        let t = Self::new_uninit_fpu_ns(tid, tid, None, proc, mm, files, fs, crate::ns::init_nsproxy().clone());
        unsafe { FpuArea::write_initial(t.fpu_ptr()); }
        t
    }
    /// Create a Task leaving `fpu` uninitialized for callers (such as `clone`)
    /// that immediately overwrite it, avoiding a redundant 1 KiB zero + copy.
    pub fn new_uninit_fpu_ns(
        tid: i32,
        vtid: i32,
        ns_tids: Option<alloc::boxed::Box<[(Arc<crate::ns::PidNs>, i32)]>>,
        proc: Arc<process::Process>,
        mm: Arc<Mm>,
        files: Arc<LazyBrRwLock<FdTable>>,
        fs: Arc<SpinLock<FsCtx>>,
        ns: Arc<crate::ns::NsProxy>,
    ) -> Arc<Task> {
        let Some(kstack) = frame::alloc_kstack(KSTACK_ORDER) else { panic!("kstack allocation failed") };
        let pml4 = mm.cr3();
        let mm_ptr = AtomicPtr::new(Arc::as_ptr(&mm) as *mut Mm);
        let files_ptr = AtomicPtr::new(Arc::as_ptr(&files) as *mut LazyBrRwLock<FdTable>);
        let custom_vfs = !ns.mnt_ns.is_init || fs.lock().chrooted.load(Ordering::Acquire);
        let init_sw = if crate::syscall::STRACE.load(Ordering::Relaxed) { SW_KSTRACE } else { 0 };
        let now = crate::time::now();
        let t = Arc::new(Task {
            tid, vtid, ns_tids, kstack, ctx_rsp: UnsafeCell::new(0),
            sched_state: AtomicU32::new(pack_sched(State::New, ON_CPU_OFF)),
            running_cpu: AtomicI32::new(-1),
            last_cpu: AtomicU32::new(0), cpu_affinity: AtomicU64::new(u64::MAX),
            proc, mm: SpinLock::new(mm), pml4: AtomicU64::new(pml4), mm_ptr,
            files: SpinLock::new(files), files_ptr, files_shared: AtomicBool::new(false),
            fs_shared: AtomicBool::new(false), custom_vfs: AtomicBool::new(custom_vfs),
            syscall_work: AtomicU8::new(init_sw),
            seccomp_mode: AtomicU8::new(0), no_new_privs: AtomicBool::new(false),
            seccomp: SpinLock::new(None), seccomp_head: AtomicPtr::new(core::ptr::null_mut()),
            tracer_tid: AtomicI32::new(0),
            ptrace: SpinLock::new(None),
            ptrace_wq: WaitQueue::new(),
            ns: SpinLock::new(ns),
            user_flags: UserFlags::new(), exec_killed: AtomicBool::new(false), fs: SpinLock::new(fs),
            sig: SpinLock::new(ThreadSig::new()),
            fpu: UnsafeCell::new(MaybeUninit::uninit()),
            fs_base: AtomicU64::new(0), gs_base: AtomicU64::new(0),
            clear_child_tid: AtomicU64::new(0), robust_list: AtomicU64::new(0),
            vfork_done: SpinLock::new(None), comm: SpinLock::new([0; 16]),
            exit_code: AtomicI32::new(0), start_time: now, utime_ns: AtomicU64::new(0),
            stime_ns: AtomicU64::new(0),
            last_sched_in: AtomicU64::new(now),
            vruntime: AtomicU64::new(sched::min_vruntime()),
        });
        if tid != 0 {
            TASKS.lock().insert(tid, Arc::downgrade(&t));
            if let Some(ref chain) = t.ns_tids {
                for (pns, local) in chain.iter() {
                    pns.register_task(*local, &t);
                }
            }
        }
        t
    }
    #[inline(always)] pub fn fpu_ptr(&self) -> *mut FpuArea { self.fpu.get() as *mut FpuArea }
    #[inline(always)] pub fn need_fpu_load(&self) -> bool { self.user_flags.need_fpu.load(Ordering::Relaxed) }
    #[inline(always)] pub fn set_need_fpu(&self) { self.user_flags.need_fpu.store(true, Ordering::Release); }
    #[inline(always)] pub fn clear_need_fpu(&self) { self.user_flags.need_fpu.store(false, Ordering::Release); }

    #[inline] pub fn state(&self) -> State { unpack_sched(self.sched_state.load(Ordering::Acquire)).0 }
    #[inline] pub fn set_state(&self, s: State) {
        let mut cur = self.sched_state.load(Ordering::Relaxed);
        loop {
            let next = (cur & !0xff) | (s as u32);
            match self.sched_state.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return,
                Err(v) => cur = v,
            }
        }
    }
    /// Atomically return to `State::Running` and clear any `ON_CPU_WAKE_PENDING`
    /// bit on the currently executing task (preserving `ON_CPU_OFF` on UP).
    #[inline] pub fn finish_wait(&self) {
        let mut cur = self.sched_state.load(Ordering::Relaxed);
        loop {
            let oc = ((cur >> 8) & 0xff) as u8;
            let next_oc = if oc == ON_CPU_WAKE_PENDING { ON_CPU_ON } else { oc };
            let next = pack_sched(State::Running, next_oc);
            match self.sched_state.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return,
                Err(v) => cur = v,
            }
        }
    }
    #[inline] pub fn kstack_top(&self) -> u64 { p2v((self.kstack as u64) << 12) + KSTACK_SIZE }
    /// The user-mode register frame at the top of the kernel stack.
    #[inline] pub fn frame(&self) -> &mut TrapFrame {
        unsafe { &mut *((self.kstack_top() - core::mem::size_of::<TrapFrame>() as u64) as *mut TrapFrame) }
    }
    #[inline] pub fn mm(&self) -> Arc<Mm> { self.mm.lock().clone() }
    #[inline] pub fn mm_pml4(&self) -> u64 { self.pml4.load(Ordering::Relaxed) }
    pub fn set_mm(&self, mm: Arc<Mm>) -> Arc<Mm> {
        self.pml4.store(mm.cr3(), Ordering::Relaxed);
        let mut g = self.mm.lock();
        self.mm_ptr.store(Arc::as_ptr(&mm) as *mut Mm, Ordering::Release);
        core::mem::replace(&mut *g, mm)
    }
    /// The running task's own address space, without refcounting. Only the
    /// task itself replaces its mm (execve/exit), so the borrow is stable
    /// for as long as the caller does not exec.
    #[inline] pub fn mm_ref(&self) -> &Mm { unsafe { &*self.mm_ptr.load(Ordering::Acquire) } }
    pub fn files(&self) -> Arc<LazyBrRwLock<FdTable>> { self.files.lock().clone() }
    /// Owner fast path to the fd table (see `mm_ref`).
    #[inline] pub fn fdt(&self) -> &LazyBrRwLock<FdTable> { unsafe { &*self.files_ptr.load(Ordering::Acquire) } }
    /// Borrow `&FdTable` lock-free when unshared (`!files_shared`, Linux `__fget_light`),
    /// falling back to a per-CPU read lock when shared via `CLONE_FILES`.
    #[inline(always)]
    pub fn with_fdt_fast<R>(&self, f: impl FnOnce(&FdTable) -> R) -> R {
        if !self.files_shared.load(Ordering::Acquire) {
            // SAFETY: `!files_shared` guarantees no other task holds a reference
            // to this `FdTable`, so the running task has exclusive access.
            let tbl = unsafe { &*self.fdt().data_ptr() };
            return f(tbl);
        }
        let g = self.fdt().read();
        f(&g)
    }
    pub fn set_files(&self, f: Arc<LazyBrRwLock<FdTable>>) -> Arc<LazyBrRwLock<FdTable>> {
        let mut g = self.files.lock();
        self.files_ptr.store(Arc::as_ptr(&f) as *mut _, Ordering::Release);
        core::mem::replace(&mut *g, f)
    }
    pub fn cwd(&self) -> (Arc<dyn Inode>, Vec<u8>) { let f = self.fs.lock().clone(); let g = f.lock(); (g.cwd.clone(), g.cwd_path.clone()) }
    #[inline]
    pub fn cwd_inode(&self) -> Arc<dyn Inode> { let f = self.fs.lock().clone(); let g = f.lock(); g.cwd.clone() }
    pub fn root(&self) -> (Arc<dyn Inode>, Vec<u8>) { let f = self.fs.lock().clone(); let g = f.lock(); (g.root.clone(), g.root_path.clone()) }
    pub fn ns(&self) -> Arc<crate::ns::NsProxy> { self.ns.lock().clone() }
    /// Zero-overhead gate for VFS fast walks (false when unchrooted + init MountNs).
    #[inline(always)]
    pub fn has_custom_vfs(&self) -> bool {
        self.custom_vfs.load(Ordering::Relaxed)
            || (self.fs_shared.load(Ordering::Relaxed) && self.fs.lock().lock().chrooted.load(Ordering::Relaxed))
    }
    pub fn umask(&self) -> u32 { self.fs.lock().lock().umask }
    pub fn pid(&self) -> i32 { self.proc.pid }
    pub fn tid_in_ns(&self, ns: &Arc<crate::ns::PidNs>) -> i32 {
        if ns.is_init {
            return self.tid;
        }
        if let Some(ref chain) = self.ns_tids {
            for (pns, local) in chain.iter() {
                if Arc::ptr_eq(pns, ns) {
                    return *local;
                }
            }
        }
        0
    }
    /// Accumulated CPU runtime of this thread in nanoseconds (excludes sleep).
    pub fn cpu_time_ns(&self) -> u64 {
        let base = self.utime_ns.load(Ordering::Relaxed);
        if self.state() == State::Running {
            let last = self.last_sched_in.load(Ordering::Relaxed);
            base.saturating_add(crate::time::now().saturating_sub(last))
        } else {
            base
        }
    }

    /// Prepare the kernel stack so the first switch lands in `task_entry`,
    /// which returns to user mode with `frame`.
    pub fn prime(&self, frame: &TrapFrame) {
        *self.frame() = *frame;
        let top = self.kstack_top() - core::mem::size_of::<TrapFrame>() as u64;
        let sp = top - 8 * 7;
        unsafe {
            let s = sp as *mut u64;
            for i in 0..6 { *s.add(i) = 0; }
            *s.add(6) = sched::task_entry as *const () as usize as u64;
            *self.ctx_rsp.get() = sp;
        }
    }

    /// Prepare the kernel stack so the first switch lands in `kthread_trampoline`,
    /// running `entry(arg)` directly in kernel mode.
    pub fn prime_kthread(&self, entry: extern "C" fn(u64) -> !, arg: u64) {
        let top = self.kstack_top() - 16; // 16-byte aligned top
        let sp = top - 8 * 7;
        unsafe {
            let s = sp as *mut u64;
            *s.add(0) = 0; // r15
            *s.add(1) = 0; // r14
            *s.add(2) = 0; // r13
            *s.add(3) = entry as *const () as usize as u64; // r12
            *s.add(4) = arg; // rbx
            *s.add(5) = 0; // rbp
            *s.add(6) = sched::kthread_trampoline as *const () as usize as u64;
            *self.ctx_rsp.get() = sp;
        }
    }

    /// FS/GS base only (arch_prctl).
    pub fn save_bases(&self) {
        let irq = cpu::irq_save();
        if sched::is_base_owner(self) {
            let (fsb, gsb): (u64, u64);
            unsafe { core::arch::asm!("rdfsbase {f}", "swapgs", "rdgsbase {g}", "swapgs", f = out(reg) fsb, g = out(reg) gsb, options(nostack, nomem)) };
            self.fs_base.store(fsb, Ordering::Relaxed);
            self.gs_base.store(gsb, Ordering::Relaxed);
        }
        cpu::irq_restore(irq);
    }
    pub fn restore_bases(&self) {
        let (fsb, gsb) = (self.fs_base.load(Ordering::Relaxed), self.gs_base.load(Ordering::Relaxed));
        let irq = cpu::irq_save();
        unsafe { core::arch::asm!("wrfsbase {f}", "swapgs", "wrgsbase {g}", "swapgs", f = in(reg) fsb, g = in(reg) gsb, options(nostack, nomem)) };
        sched::set_base_owner_noirq(self);
        cpu::irq_restore(irq);
    }
    pub fn save_user_state(&self) {
        let irq = cpu::irq_save();
        unsafe {
            if sched::is_fpu_owner(self) {
                core::arch::asm!("xsaveopt64 [{}]", in(reg) self.fpu_ptr(), in("eax") XCR0 as u32, in("edx") 0u32, options(nostack));
            }
            if sched::is_base_owner(self) {
                let (fsb, gsb): (u64, u64);
                core::arch::asm!("rdfsbase {f}", "swapgs", "rdgsbase {g}", "swapgs", f = out(reg) fsb, g = out(reg) gsb, options(nostack, nomem));
                self.fs_base.store(fsb, Ordering::Relaxed);
                self.gs_base.store(gsb, Ordering::Relaxed);
            }
        }
        cpu::irq_restore(irq);
    }
    pub fn restore_user_state(&self) {
        let irq = cpu::irq_save();
        sched::claim_fpu_from(self, self.fpu_ptr());
        let (fsb, gsb) = (self.fs_base.load(Ordering::Relaxed), self.gs_base.load(Ordering::Relaxed));
        unsafe {
            core::arch::asm!("wrfsbase {f}", "swapgs", "wrgsbase {g}", "swapgs", f = in(reg) fsb, g = in(reg) gsb, options(nostack, nomem));
        }
        sched::set_base_owner_noirq(self);
        cpu::irq_restore(irq);
    }
    /// Save FPU/SSE/AVX state directly into `dst` (without touching FS/GS bases).
    /// Must use `xsave64` (not `xsaveopt64`) because `dst` is a fresh stack buffer.
    #[inline]
    pub fn save_fpu_into(&self, dst: &mut FpuArea) {
        let irq = cpu::irq_save();
        unsafe {
            if sched::is_fpu_owner(self) {
                core::arch::asm!("xsave64 [{}]", in(reg) dst as *mut FpuArea, in("eax") XCR0 as u32, in("edx") 0u32, options(nostack));
            } else {
                core::ptr::copy_nonoverlapping(self.fpu_ptr(), dst as *mut FpuArea, 1);
            }
        }
        cpu::irq_restore(irq);
    }
    /// Restore FPU/SSE/AVX state directly from `src` (without touching FS/GS bases).
    #[inline]
    pub fn restore_fpu_from(&self, src: &FpuArea) {
        sched::claim_fpu_from(self, src as *const FpuArea);
    }
    /// Reset live FPU/SSE/AVX state to the initial clean state (for signal handlers).
    #[inline]
    pub fn reset_fpu_live(&self) {
        static INIT_FPU: FpuArea = {
            let mut a = [0u8; XSAVE_MAX];
            a[0] = 0x7f; a[1] = 0x03;
            a[24] = 0x80; a[25] = 0x1f;
            a[28] = 0xff; a[29] = 0xff;
            FpuArea(a)
        };
        self.restore_fpu_from(&INIT_FPU);
    }

    #[inline]
    pub fn signal_pending(&self) -> bool {
        if !self.user_flags.sig_hint.load(Ordering::Acquire) { return false }
        let s = self.sig.lock();
        let shared = self.proc.shared_pending.load(Ordering::Acquire);
        let r = (s.pending | shared) & (!s.mask | signal::UNBLOCKABLE) != 0;
        if !r {
            if self.tracer_tid.load(Ordering::Acquire) != 0 {
                drop(s);
                if self.ptrace.lock().as_ref().map(|p| p.interrupt_pending).unwrap_or(false) {
                    return true;
                }
                let s = self.sig.lock();
                self.user_flags.sig_hint.store(false, Ordering::Release);
                if self.proc.shared_pending.load(Ordering::Acquire) & !s.mask != 0 {
                    self.user_flags.sig_hint.store(true, Ordering::Release);
                    return true;
                }
                return false;
            }
            self.user_flags.sig_hint.store(false, Ordering::Release);
            // a process-wide signal may have raced with the clear
            if self.proc.shared_pending.load(Ordering::Acquire) & !s.mask != 0 {
                self.user_flags.sig_hint.store(true, Ordering::Release);
                return true;
            }
        }
        r
    }
    #[inline] pub fn kick_signals(&self) { self.user_flags.sig_hint.store(true, Ordering::Release); }
    #[inline]
    pub fn set_seccomp_mode(&self, mode: u8) {
        self.seccomp_mode.store(mode, Ordering::Release);
        if mode != 0 {
            self.syscall_work.fetch_or(SW_SECCOMP, Ordering::Release);
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        frame::free_kstack(self.kstack, KSTACK_ORDER);
        if let Some(ref chain) = self.ns_tids {
            for (pns, local) in chain.iter() {
                pns.unregister_task(*local);
            }
        }
        let mut t = TASKS.lock();
        if t.get(&self.tid).map(|w| w.strong_count() == 0).unwrap_or(false) { t.remove(&self.tid); }
    }
}

#[inline(always)]
pub fn current() -> &'static Task { unsafe { &*(gdt::current_ptr() as *const Task) } }
pub fn current_arc() -> Arc<Task> {
    let p = gdt::current_ptr() as *const Task;
    unsafe { Arc::increment_strong_count(p); Arc::from_raw(p) }
}

/// Fast inline user-return check: skips function-call overhead in the 99.99%
/// common case where no net softirq, resched, signal, deferred FPU load, or
/// syscall restart is pending.
#[inline(always)]
pub fn exit_to_user_fast(f: &mut TrapFrame, irqs_enabled: bool, may_restart: bool) {
    if irqs_enabled { cpu::irq_disable(); }
    if crate::inet::pending() || sched::need_resched() || current().user_flags.any() || may_restart {
        exit_to_user_slow(f);
    }
}

/// Work done on every return to user mode: preemption and signal delivery.
pub fn exit_to_user(f: &mut TrapFrame) {
    exit_to_user_slow(f);
}

#[cold]
#[inline(never)]
fn exit_to_user_slow(f: &mut TrapFrame) {
    loop {
        if crate::inet::pending() { cpu::irq_enable(); crate::inet::softirq(); }
        cpu::irq_disable();
        if sched::need_resched() {
            cpu::irq_enable();
            crate::prof::add(crate::prof::P::Preempt, 0);
            sched::schedule();
            continue;
        }
        let cur = current();
        if cur.tracer_tid.load(Ordering::Relaxed) != 0 {
            cpu::irq_enable();
            let cur_arc = current_arc();
            if ptrace::check_pending_interrupt(&cur_arc, f) { continue }
            cpu::irq_disable();
        }
        if cur.signal_pending() {
            cpu::irq_enable();
            if signal::deliver(f) { continue }
            cpu::irq_disable();
        }
        if cur.need_fpu_load() {
            sched::load_fpu_noirq(cur);
        }
        break;
    }
    // a syscall interrupted with nothing to handle it restarts transparently
    if f.vector == u64::MAX {
        let r = f.rax as i64;
        if r <= -512 && r >= -516 { f.rax = f.err; f.rip -= 2; f.vector = 0; }
    }
}
