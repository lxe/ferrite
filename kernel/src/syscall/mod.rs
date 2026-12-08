//! Linux x86_64 syscall dispatch.
pub mod fs;
pub mod mm;
pub mod proc;
pub mod misc;
pub mod poll;

use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::task;

pub type R = KResult<i64>;

/// Boot with `strace` on the kernel command line to log every syscall of pid > 1.
pub static STRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
#[cold]
fn trace_enter(nr: u64, a: &[u64; 6]) {
    let p = task::current().tid;
    if p > 1 { crate::println!("[{p}] {nr}({:#x}, {:#x}, {:#x}, {:#x}) ...", a[0], a[1], a[2], a[3]); }
}
#[cold]
fn trace_exit(nr: u64, r: &R) {
    let p = task::current().tid;
    if p > 1 { match r { Ok(v) => crate::println!("[{p}] {nr} = {v:#x}"), Err(e) => crate::println!("[{p}] {nr} = -{}", e.0) } }
}

#[cold]
#[inline(never)]
fn syscall_handler_traced(f: &mut TrapFrame, sw: u8) {
    crate::arch::cpu::irq_enable();
    let kstrace = sw & task::SW_KSTRACE != 0;
    let ptrace_sys = sw & task::SW_PTRACE_SYSCALL != 0;
    let a = [f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9];
    if kstrace {
        trace_enter(f.err, &a);
    }
    let run_syscall = if ptrace_sys {
        task::ptrace::on_syscall_enter(f)
    } else {
        true
    };
    let nr = f.err;
    if run_syscall {
        let cur = task::current();
        if cur.seccomp_mode.load(core::sync::atomic::Ordering::Relaxed) != 0 {
            let ptr = cur.seccomp_head.load(core::sync::atomic::Ordering::Acquire);
            let allowed = !ptr.is_null() && nr < 512 && unsafe {
                ((*ptr).allow_bitmap[(nr >> 6) as usize] >> (nr & 63)) & 1 != 0
            };
            if !allowed {
                crate::arch::cpu::irq_disable();
                if !crate::seccomp::check_syscall_slow(f, ptr) {
                    return;
                }
                crate::arch::cpu::irq_enable();
            }
        }
        let r = dispatch(f, nr);
        if kstrace {
            trace_exit(nr, &r);
        }
        match r {
            Ok(v) => f.rax = v as u64,
            Err(e) => f.rax = (-(e.0 as i64)) as u64,
        }
    }
    task::ptrace::on_syscall_exit(f);
    task::exit_to_user(f);
}

#[unsafe(no_mangle)]
extern "C" fn syscall_handler(f: &mut TrapFrame) {
    let cur = task::current();
    let sw = cur.syscall_work.load(core::sync::atomic::Ordering::Relaxed);
    if sw != 0 {
        if sw & (task::SW_PTRACE_SYSCALL | task::SW_PTRACE_SINGLESTEP | task::SW_KSTRACE) != 0 {
            syscall_handler_traced(f, sw);
            return;
        }
        // Seccomp-only fast path (no ptrace / kstrace): O(1) lock-free allow bitmap.
        let nr = f.rax;
        let ptr = cur.seccomp_head.load(core::sync::atomic::Ordering::Acquire);
        let allowed = !ptr.is_null() && nr < 512 && unsafe {
            ((*ptr).allow_bitmap[(nr >> 6) as usize] >> (nr & 63)) & 1 != 0
        };
        if allowed {
            crate::prof::add(crate::prof::P::SeccompFast, 1);
        } else if !crate::seccomp::check_syscall_slow(f, ptr) {
            return;
        }
    }
    let nr = f.rax;
    // Fast inline lane for the hottest syscalls so `syscall_handler` needs
    // almost no stack frame or callee-saved spills.
    if nr <= 1 {
        crate::arch::cpu::irq_enable();
        let r = if nr == 0 {
            fs::sys_read(f.rdi as i32, f.rsi, f.rdx as usize)
        } else {
            fs::sys_write(f.rdi as i32, f.rsi, f.rdx as usize)
        };
        let may_restart = match r {
            Ok(v) => { f.rax = v as u64; false }
            Err(e) => { f.rax = (-(e.0 as i64)) as u64; e.0 >= 512 && e.0 <= 516 }
        };
        task::exit_to_user_fast(f, true, may_restart);
        return;
    }
    // Pure atomic/register syscalls: skip sti+cli (~40 cycles on Raptor Lake).
    let fast: Option<i64> = match nr {
        110 => Some(task::current().proc.ppid() as i64),
        39 => Some(task::current().proc.vpid as i64),
        186 => Some(task::current().vtid as i64),
        107 => Some(task::current().proc.euid() as i64),
        _ => None,
    };
    if let Some(v) = fast {
        f.rax = v as u64;
        task::exit_to_user_fast(f, false, false);
        return;
    }
    crate::arch::cpu::irq_enable();
    let r = dispatch(f, nr);
    let may_restart = match r {
        Ok(v) => { f.rax = v as u64; false }
        Err(e) => { f.rax = (-(e.0 as i64)) as u64; e.0 >= 512 && e.0 <= 516 }
    };
    task::exit_to_user_fast(f, true, may_restart);
}

#[inline(never)]
fn dispatch(f: &mut TrapFrame, nr: u64) -> R {
    use fs::*; use mm::*; use proc::*; use misc::*; use poll::*;
    let i = |x: u64| x as i32;
    let args = |f: &TrapFrame| [f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9];
    match nr {
        0 => sys_read(i(f.rdi), f.rsi, f.rdx as usize),
        1 => sys_write(i(f.rdi), f.rsi, f.rdx as usize),
        2 => sys_openat(crate::fs::AT_FDCWD, f.rdi, f.rsi as u32, f.rdx as u32),
        3 => sys_close(i(f.rdi)),
        4 => sys_fstatat(crate::fs::AT_FDCWD, f.rdi, f.rsi, 0),
        5 => sys_fstat(i(f.rdi), f.rsi),
        6 => sys_fstatat(crate::fs::AT_FDCWD, f.rdi, f.rsi, AT_SYMLINK_NOFOLLOW),
        7 => sys_poll(f.rdi, f.rsi as u32, f.rdx as i32 as i64),
        8 => sys_lseek(i(f.rdi), f.rsi as i64, f.rdx as u32),
        9 => sys_mmap(f.rdi, f.rsi, f.rdx as u32, f.r10 as u32, i(f.r8), f.r9),
        10 => sys_mprotect(f.rdi, f.rsi, f.rdx as u32),
        11 => sys_munmap(f.rdi, f.rsi),
        12 => sys_brk(f.rdi),
        13 => sys_rt_sigaction(f.rdi as u32, f.rsi, f.rdx, f.r10),
        14 => sys_rt_sigprocmask(f.rdi as u32, f.rsi, f.rdx, f.r10),
        15 => crate::task::signal::sigreturn(f).map(|v| v as i64),
        16 => sys_ioctl(i(f.rdi), f.rsi as u32, f.rdx),
        17 => sys_pread(i(f.rdi), f.rsi, f.rdx as usize, f.r10 as i64),
        18 => sys_pwrite(i(f.rdi), f.rsi, f.rdx as usize, f.r10 as i64),
        19 => sys_readv(i(f.rdi), f.rsi, f.rdx as usize, None),
        20 => sys_writev(i(f.rdi), f.rsi, f.rdx as usize, None, 0),
        21 => sys_faccessat(crate::fs::AT_FDCWD, f.rdi, f.rsi as u32, 0),
        22 => sys_pipe2(f.rdi, 0),
        23 => sys_select(i(f.rdi), f.rsi, f.rdx, f.r10, f.r8),
        24 => { task::sched::schedule(); Ok(0) }
        25 => sys_mremap(f.rdi, f.rsi, f.rdx, f.r10 as u32, f.r8),
        26 => sys_msync(f.rdi, f.rsi, f.rdx as u32),
        27 => sys_mincore(f.rdi, f.rsi, f.rdx),
        28 => sys_madvise(f.rdi, f.rsi, f.rdx as u32),
        32 => sys_dup(i(f.rdi)),
        33 => sys_dup3(i(f.rdi), i(f.rsi), 0, true),
        34 => sys_pause(),
        35 => sys_nanosleep(f.rdi, f.rsi),
        36 => sys_getitimer(i(f.rdi), f.rsi),
        37 => sys_alarm(f.rdi as u32),
        38 => sys_setitimer(i(f.rdi), f.rsi, f.rdx),
        39 => Ok(task::current().proc.vpid as i64),
        40 => sys_sendfile(i(f.rdi), i(f.rsi), f.rdx, f.r10 as usize),
        41..=55 | 288 | 299 | 307 => crate::net::dispatch(nr, args(f)),
        56 => sys_clone(f, f.rdi, f.rsi, f.rdx, f.r10, f.r8),
        57 => sys_clone(f, 17, 0, 0, 0, 0),
        58 => sys_clone(f, 0x4000 | 0x100 | 17, 0, 0, 0, 0),
        59 => sys_execve(f, crate::fs::AT_FDCWD, f.rdi, f.rsi, f.rdx, 0),
        60 => crate::task::process::exit_thread_with_frame(((f.rdi & 0xff) << 8) as i32, Some(f)),
        61 => sys_wait4(i(f.rdi), f.rsi, f.rdx as u32, f.r10),
        62 => crate::task::signal::kill(i(f.rdi), f.rsi as u32).map(|_| 0),
        63 => sys_uname(f.rdi),
        72 => sys_fcntl(i(f.rdi), f.rsi as u32, f.rdx),
        73 => sys_flock(i(f.rdi), f.rsi as u32),
        74 | 75 => {
            let file = task::current().fdt().lock().get(i(f.rdi))?;
            file.inode.sync()?;
            Ok(0)
        }
        76 => sys_truncate(f.rdi, f.rsi as i64),
        77 => sys_ftruncate(i(f.rdi), f.rsi as i64),
        78 => sys_getdents(i(f.rdi), f.rsi, f.rdx as usize, false),
        79 => sys_getcwd(f.rdi, f.rsi as usize),
        80 => sys_chdir(f.rdi),
        81 => sys_fchdir(i(f.rdi)),
        82 => sys_renameat2(crate::fs::AT_FDCWD, f.rdi, crate::fs::AT_FDCWD, f.rsi, 0),
        83 => sys_mkdirat(crate::fs::AT_FDCWD, f.rdi, f.rsi as u32),
        84 => sys_unlinkat(crate::fs::AT_FDCWD, f.rdi, AT_REMOVEDIR),
        85 => sys_openat(crate::fs::AT_FDCWD, f.rdi, 0o1101, f.rsi as u32),
        86 => sys_linkat(crate::fs::AT_FDCWD, f.rdi, crate::fs::AT_FDCWD, f.rsi, 0),
        87 => sys_unlinkat(crate::fs::AT_FDCWD, f.rdi, 0),
        88 => sys_symlinkat(f.rdi, crate::fs::AT_FDCWD, f.rsi),
        89 => sys_readlinkat(crate::fs::AT_FDCWD, f.rdi, f.rsi, f.rdx as usize),
        90 => sys_fchmodat(crate::fs::AT_FDCWD, f.rdi, f.rsi as u32),
        91 => sys_fchmod(i(f.rdi), f.rsi as u32),
        92 => sys_fchownat(crate::fs::AT_FDCWD, f.rdi, f.rsi as u32, f.rdx as u32, 0),
        93 => sys_fchown(i(f.rdi), f.rsi as u32, f.rdx as u32),
        94 => sys_fchownat(crate::fs::AT_FDCWD, f.rdi, f.rsi as u32, f.rdx as u32, AT_SYMLINK_NOFOLLOW),
        95 => sys_umask(f.rdi as u32),
        96 => sys_gettimeofday(f.rdi, f.rsi),
        97 => sys_prlimit(0, f.rdi as u32, 0, f.rsi),
        98 => sys_getrusage(i(f.rdi), f.rsi),
        99 => sys_sysinfo(f.rdi),
        100 => sys_times(f.rdi),
        101 => task::ptrace::sys_ptrace(f.rdi, i(f.rsi), f.rdx, f.r10),
        102 => Ok(task::current().proc.user_ns().from_kuid(task::current().proc.creds().uid) as i64),
        104 => Ok(task::current().proc.user_ns().from_kgid(task::current().proc.creds().gid) as i64),
        105 => sys_setresuid(f.rdi as u32, f.rdi as u32, f.rdi as u32),
        106 => sys_setresgid(f.rdi as u32, f.rdi as u32, f.rdi as u32),
        107 => Ok(task::current().proc.euid() as i64),
        108 => Ok(task::current().proc.user_ns().from_kgid(task::current().proc.creds().egid) as i64),
        109 => crate::task::process::setpgid(i(f.rdi), i(f.rsi)).map(|_| 0),
        110 => Ok(task::current().proc.ppid() as i64),
        111 => Ok(task::current().proc.pgid_in_ns(&task::current().proc.pid_ns) as i64),
        112 => crate::task::process::setsid().map(|v| v as i64),
        113 => sys_setresuid(f.rdi as u32, f.rsi as u32, u32::MAX),
        114 => sys_setresgid(f.rdi as u32, f.rsi as u32, u32::MAX),
        115 => sys_getgroups(i(f.rdi), f.rsi),
        116 => sys_setgroups(i(f.rdi), f.rsi),
        117 => sys_setresuid(f.rdi as u32, f.rsi as u32, f.rdx as u32),
        118 => sys_getresuid(f.rdi, f.rsi, f.rdx),
        119 => sys_setresgid(f.rdi as u32, f.rsi as u32, f.rdx as u32),
        120 => sys_getresgid(f.rdi, f.rsi, f.rdx),
        121 => sys_getpgid(i(f.rdi)),
        122 | 123 => Ok(0), // setfsuid/setfsgid
        124 => sys_getsid(i(f.rdi)),
        125 => sys_capget(f.rdi, f.rsi),
        126 => sys_capset(f.rdi, f.rsi),
        127 => sys_rt_sigpending(f.rdi),
        128 => sys_rt_sigtimedwait(f.rdi, f.rsi, f.rdx, f.r10),
        129 => sys_rt_sigqueueinfo(i(f.rdi), f.rsi as u32, f.rdx),
        130 => sys_rt_sigsuspend(f.rdi, f.rsi),
        131 => sys_sigaltstack(f.rdi, f.rsi),
        132 => sys_utime(f.rdi, f.rsi),
        133 => sys_mknodat(crate::fs::AT_FDCWD, f.rdi, f.rsi as u32, f.rdx),
        135 => Ok(0), // personality
        137 => sys_statfs(f.rdi, f.rsi),
        138 => sys_fstatfs(i(f.rdi), f.rsi),
        140 => sys_getpriority(i(f.rdi), i(f.rsi)),
        141 => sys_setpriority(i(f.rdi), i(f.rsi), i(f.rdx)),
        142..=148 => sys_sched_misc(nr, args(f)),
        149 | 150 | 151 | 152 => Ok(0), // mlock family
        157 => sys_prctl(f.rdi as u32, f.rsi, f.rdx, f.r10, f.r8),
        158 => sys_arch_prctl(f.rdi as u32, f.rsi),
        160 => sys_prlimit(0, f.rdi as u32, f.rsi, 0),
        161 => sys_chroot(f.rdi),
        162 => { if !crate::fs::ext4::sync_all(false) { crate::nvme::flush_all(); } Ok(0) }
        165 => sys_mount(f.rdi, f.rsi, f.rdx, f.r10, f.r8),
        166 => sys_umount(f.rdi, f.rsi as u32),
        169 => sys_reboot(f.rdi as u32, f.rsi as u32, f.rdx as u32),
        170 => sys_sethostname(f.rdi, f.rsi as usize),
        171 => sys_setdomainname(f.rdi, f.rsi as usize),
        186 => Ok(task::current().vtid as i64),
        200 => sys_tgkill(-1, i(f.rdi), f.rsi as u32),
        201 => sys_time(f.rdi),
        202 => sys_futex(f.rdi, f.rsi as u32, f.rdx as u32, f.r10, f.r8, f.r9 as u32),
        203 => sys_sched_setaffinity(i(f.rdi), f.rsi as usize, f.rdx),
        204 => sys_sched_getaffinity(i(f.rdi), f.rsi as usize, f.rdx),
        213 => sys_epoll_create1(0),
        217 => sys_getdents(i(f.rdi), f.rsi, f.rdx as usize, true),
        218 => { task::current().clear_child_tid.store(f.rdi, core::sync::atomic::Ordering::Relaxed); Ok(task::current().vtid as i64) }
        219 => Err(EINTR),
        221 => Ok(0), // fadvise64
        222..=226 => sys_timer(nr, args(f)),
        227 => sys_clock_settime(i(f.rdi), f.rsi),
        228 => sys_clock_gettime(i(f.rdi), f.rsi),
        229 => sys_clock_getres(i(f.rdi), f.rsi),
        230 => sys_clock_nanosleep(i(f.rdi), f.rsi as u32, f.rdx, f.r10),
        231 => crate::task::process::exit_group_with_frame(((f.rdi & 0xff) << 8) as i32, Some(f)),
        232 => sys_epoll_pwait(i(f.rdi), f.rsi, i(f.rdx), i(f.r10) as i64, 0),
        233 => sys_epoll_ctl(i(f.rdi), i(f.rsi), i(f.rdx), f.r10),
        234 => sys_tgkill(i(f.rdi), i(f.rsi), f.rdx as u32),
        235 => sys_utimes(crate::fs::AT_FDCWD, f.rdi, f.rsi),
        247 => sys_waitid(f.rdi as u32, i(f.rsi), f.rdx, f.r10 as u32, f.r8),
        253 => crate::fs::inotify::sys_inotify_init1(0),
        254 => crate::fs::inotify::sys_inotify_add_watch(i(f.rdi), f.rsi, f.rdx as u32),
        255 => crate::fs::inotify::sys_inotify_rm_watch(i(f.rdi), i(f.rsi)),
        257 => sys_openat(i(f.rdi), f.rsi, f.rdx as u32, f.r10 as u32),
        258 => sys_mkdirat(i(f.rdi), f.rsi, f.rdx as u32),
        259 => sys_mknodat(i(f.rdi), f.rsi, f.rdx as u32, f.r10),
        260 => sys_fchownat(i(f.rdi), f.rsi, f.rdx as u32, f.r10 as u32, f.r8 as u32),
        261 => sys_utimes(i(f.rdi), f.rsi, f.rdx),
        262 => sys_fstatat(i(f.rdi), f.rsi, f.rdx, f.r10 as u32),
        263 => sys_unlinkat(i(f.rdi), f.rsi, f.rdx as u32),
        264 => sys_renameat2(i(f.rdi), f.rsi, i(f.rdx), f.r10, 0),
        265 => sys_linkat(i(f.rdi), f.rsi, i(f.rdx), f.r10, f.r8 as u32),
        266 => sys_symlinkat(f.rdi, i(f.rsi), f.rdx),
        267 => sys_readlinkat(i(f.rdi), f.rsi, f.rdx, f.r10 as usize),
        268 => sys_fchmodat(i(f.rdi), f.rsi, f.rdx as u32),
        269 => sys_faccessat(i(f.rdi), f.rsi, f.rdx as u32, 0),
        270 => sys_pselect6(i(f.rdi), f.rsi, f.rdx, f.r10, f.r8, f.r9),
        271 => sys_ppoll(f.rdi, f.rsi as u32, f.rdx, f.r10, f.r8),
        272 => crate::task::process::unshare(f.rdi).map(|_| 0),
        273 => { task::current().robust_list.store(f.rdi, core::sync::atomic::Ordering::Relaxed); Ok(0) }
        274 => sys_get_robust_list(i(f.rdi), f.rsi, f.rdx),
        275 | 276 | 278 => Err(EINVAL), // splice/tee/vmsplice
        277 => Ok(0), // sync_file_range
        280 => sys_utimensat(i(f.rdi), f.rsi, f.rdx, f.r10 as u32),
        281 => sys_epoll_pwait(i(f.rdi), f.rsi, i(f.rdx), i(f.r10) as i64, f.r8),
        282 | 289 => sys_signalfd4(i(f.rdi), f.rsi, f.rdx as usize, if nr == 289 { f.r10 as u32 } else { 0 }),
        283 => sys_timerfd_create(i(f.rdi), f.rsi as u32),
        284 => sys_eventfd2(f.rdi as u32, 0),
        285 => sys_fallocate(i(f.rdi), f.rsi as u32, f.rdx as i64, f.r10 as i64),
        286 => sys_timerfd_settime(i(f.rdi), f.rsi as u32, f.rdx, f.r10),
        287 => sys_timerfd_gettime(i(f.rdi), f.rsi),
        290 => sys_eventfd2(f.rdi as u32, f.rsi as u32),
        291 => sys_epoll_create1(f.rdi as u32),
        292 => sys_dup3(i(f.rdi), i(f.rsi), f.rdx as u32, false),
        293 => sys_pipe2(f.rdi, f.rsi as u32),
        294 => crate::fs::inotify::sys_inotify_init1(f.rdi as u32),
        295 => sys_readv(i(f.rdi), f.rsi, f.rdx as usize, Some(f.r10 as i64)),
        296 => sys_writev(i(f.rdi), f.rsi, f.rdx as usize, Some(f.r10 as i64), 0),
        297 => sys_rt_sigqueueinfo(i(f.rsi), f.rdx as u32, f.r10),
        302 => sys_prlimit(i(f.rdi), f.rsi as u32, f.rdx, f.r10),
        309 => sys_getcpu(f.rdi, f.rsi),
        310 => task::ptrace::sys_process_vm_rw(i(f.rdi), f.rsi, f.rdx, f.r10, f.r8, f.r9, false),
        311 => task::ptrace::sys_process_vm_rw(i(f.rdi), f.rsi, f.rdx, f.r10, f.r8, f.r9, true),
        316 => sys_renameat2(i(f.rdi), f.rsi, i(f.rdx), f.r10, f.r8 as u32),
        317 => crate::seccomp::sys_seccomp(f.rdi as u32, f.rsi as u32, f.rdx),
        318 => sys_getrandom(f.rdi, f.rsi as usize, f.rdx as u32),
        319 => sys_memfd_create(f.rdi, f.rsi as u32),
        320 => crate::kexec::sys_kexec_file_load(i(f.rdi), i(f.rsi), f.rdx as usize, f.r10, f.r8),
        322 => sys_execve(f, i(f.rdi), f.rsi, f.rdx, f.r10, f.r8 as u32),
        324 => sys_membarrier(i(f.rdi), f.rsi as u32, i(f.rdx)),
        326 => sys_copy_file_range(i(f.rdi), f.rsi, i(f.rdx), f.r10, f.r8 as usize),
        327 => { if f.r9 & !0x3f != 0 { Err(EOPNOTSUPP) } else { let o = f.r10 as i64; sys_readv(i(f.rdi), f.rsi, f.rdx as usize, if o == -1 { None } else { Some(o) }) } }
        328 => { if f.r9 & !0x3f != 0 { Err(EOPNOTSUPP) } else { let o = f.r10 as i64; sys_writev(i(f.rdi), f.rsi, f.rdx as usize, if o == -1 { None } else { Some(o) }, f.r9 as u32) } }
        332 => sys_statx(i(f.rdi), f.rsi, f.rdx as u32, f.r10 as u32, f.r8),
        334 => Err(ENOSYS), // rseq: glibc copes
        424 => sys_pidfd_send_signal(i(f.rdi), f.rsi as u32),
        434 => sys_pidfd_open(i(f.rdi), f.rsi as u32),
        435 => sys_clone3(f, f.rdi, f.rsi as usize),
        436 => sys_close_range(f.rdi as u32, f.rsi as u32, f.rdx as u32),
        439 => sys_faccessat(i(f.rdi), f.rsi, f.rdx as u32, f.r10 as u32),
        441 => sys_epoll_pwait2(i(f.rdi), f.rsi, i(f.rdx), f.r10, f.r8),
        452 => sys_fchmodat2(i(f.rdi), f.rsi, f.rdx as u32, f.r10 as u32),
        _ => {
            if STRACE.load(core::sync::atomic::Ordering::Relaxed) { crate::println!("[ferrite] unimplemented syscall {} from pid {}", nr, task::current().pid()); }
            Err(ENOSYS)
        }
    }
}
