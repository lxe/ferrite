//! execve: ELF64 loader (static, PIE, PT_INTERP) and the initial stack.
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::fs::{self, Inode, IoBuf, S_IFMT, S_IFREG};
use crate::mm::vm::{self, Mm, VmaName, MAP_FIXED, MAP_GROWSDOWN, MAP_PRIVATE, PROT_EXEC, PROT_READ, PROT_WRITE};
use super::*;

const STACK_TOP: u64 = 0x7fff_ffff_f000;
const STACK_SIZE: u64 = 8 << 20;
const PIE_BASE: u64 = 0x5555_5555_4000;
const INTERP_BASE: u64 = 0x7fff_f7fc_1000;

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Ehdr { ident: [u8; 16], typ: u16, machine: u16, version: u32, entry: u64, phoff: u64, shoff: u64, flags: u32, ehsize: u16, phentsize: u16, phnum: u16, shentsize: u16, shnum: u16, shstrndx: u16 }
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Phdr { typ: u32, flags: u32, offset: u64, vaddr: u64, paddr: u64, filesz: u64, memsz: u64, align: u64 }

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PT_GNU_STACK: u32 = 0x6474e551;

fn read_exact(i: &Arc<dyn Inode>, off: u64, buf: &mut [u8]) -> KResult<()> {
    let n = i.read_at(off, &mut IoBuf::K(buf), None)?;
    if n != buf.len() { return Err(ENOEXEC) }
    Ok(())
}

struct Loaded { entry: u64, base: u64, phdr: u64, phnum: u16, interp: Option<Vec<u8>>, end: u64 }

fn load_elf(mm: &Mm, i: &Arc<dyn Inode>, is_interp: bool) -> KResult<Loaded> {
    let mut eh = Ehdr::default();
    read_exact(i, 0, unsafe { core::slice::from_raw_parts_mut(&mut eh as *mut _ as *mut u8, 64) })?;
    if &eh.ident[..4] != b"\x7fELF" || eh.ident[4] != 2 || eh.machine != 62 { return Err(ENOEXEC) }
    if eh.typ != 2 && eh.typ != 3 { return Err(ENOEXEC) }
    if eh.phentsize != 56 || eh.phnum == 0 || eh.phnum > 128 { return Err(ENOEXEC) }
    let mut ph = alloc::vec![Phdr::default(); eh.phnum as usize];
    read_exact(i, eh.phoff, unsafe { core::slice::from_raw_parts_mut(ph.as_mut_ptr() as *mut u8, 56 * eh.phnum as usize) })?;
    let base = if eh.typ == 3 { if is_interp { INTERP_BASE } else { PIE_BASE } } else { 0 };
    let mut interp = None;
    let mut phdr_addr = 0;
    let mut end = 0;
    let mut first_load_va = None;
    for p in &ph {
        match p.typ {
            PT_INTERP => {
                let mut b = alloc::vec![0u8; p.filesz as usize];
                read_exact(i, p.offset, &mut b)?;
                while b.last() == Some(&0) { b.pop(); }
                interp = Some(b);
            }
            PT_PHDR => phdr_addr = base + p.vaddr,
            PT_LOAD => {
                if p.offset % 4096 != p.vaddr % 4096 { return Err(ENOEXEC) }
                let prot = (if p.flags & 4 != 0 { PROT_READ } else { 0 }) | (if p.flags & 2 != 0 { PROT_WRITE } else { 0 }) | (if p.flags & 1 != 0 { PROT_EXEC } else { 0 });
                let va = base + p.vaddr;
                let start = va & !4095;
                let file_end = va + p.filesz;
                let mem_end = va + p.memsz;
                if first_load_va.is_none() { first_load_va = Some(start - (p.offset & !4095)); }
                if p.filesz > 0 {
                    let map_end = (file_end + 4095) & !4095;
                    mm.mmap(start, map_end - start, prot, MAP_PRIVATE | MAP_FIXED, Some(i.clone()), p.offset & !4095, VmaName::None)?;
                    // zero the tail of the last file page if bss follows
                    if p.memsz > p.filesz && file_end & 4095 != 0 {
                        let z = alloc::vec![0u8; (4096 - (file_end & 4095)) as usize];
                        mm.write_bytes(file_end, &z)?;
                    }
                }
                let bss_start = (file_end + 4095) & !4095;
                let bss_end = (mem_end + 4095) & !4095;
                if bss_end > bss_start {
                    mm.mmap(bss_start, bss_end - bss_start, prot, MAP_PRIVATE | MAP_FIXED, None, 0, VmaName::None)?;
                }
                end = end.max(mem_end);
            }
            _ => {}
        }
    }
    if phdr_addr == 0 {
        // phdrs inside the first loaded segment
        phdr_addr = first_load_va.unwrap_or(base) + eh.phoff;
    }
    Ok(Loaded { entry: base + eh.entry, base, phdr: phdr_addr, phnum: eh.phnum, interp, end })
}

pub fn execve(f: &mut TrapFrame, path: &[u8], argv: Vec<Vec<u8>>, envp: Vec<Vec<u8>>) -> KResult<()> {
    exec_depth(f, path, argv, envp, 0)
}

fn exec_depth(f: &mut TrapFrame, path: &[u8], mut argv: Vec<Vec<u8>>, envp: Vec<Vec<u8>>, depth: u32) -> KResult<()> {
    let (inode, canon) = fs::resolve(None, path, true)?;
    let st = inode.stat();
    if st.mode & S_IFMT != S_IFREG { return Err(EACCES) }
    if st.mode & 0o111 == 0 { return Err(EACCES) }
    if current().proc.euid() != 0 {
        let bits = current().proc.perm_bits(st.uid, st.gid, st.mode, false);
        if bits & 1 == 0 { return Err(EACCES) }
    }
    let mut head = [0u8; 256];
    let n = inode.read_at(0, &mut IoBuf::K(&mut head), None)?;
    if n >= 2 && &head[..2] == b"#!" {
        if depth > 4 { return Err(ELOOP) }
        let line_end = head[..n].iter().position(|&c| c == b'\n').unwrap_or(n);
        let line = &head[2..line_end];
        let line: Vec<u8> = line.iter().copied().skip_while(|c| *c == b' ' || *c == b'\t').collect();
        let mut parts = line.splitn(2, |c| *c == b' ' || *c == b'\t');
        let interp = parts.next().unwrap_or(b"").to_vec();
        if interp.is_empty() { return Err(EACCES) }
        let arg = parts.next().map(|a| {
            let mut a: Vec<u8> = a.iter().copied().skip_while(|c| *c == b' ' || *c == b'\t').collect();
            while matches!(a.last(), Some(b' ' | b'\t' | b'\r')) { a.pop(); }
            a
        }).filter(|a| !a.is_empty());
        let mut nargv = alloc::vec![interp.clone()];
        if let Some(a) = arg { nargv.push(a); }
        nargv.push(path.to_vec());
        if !argv.is_empty() { argv.remove(0); }
        nargv.extend(argv);
        return exec_depth(f, &interp, nargv, envp, depth + 1);
    }
    if n < 64 || &head[..4] != b"\x7fELF" { return Err(ENOEXEC) }
    if let Some(tf) = inode.as_any().downcast_ref::<fs::tmpfs::TmpFile>() { tf.deny_write()?; }

    let mm = match Mm::new() {
        Ok(m) => m,
        Err(e) => { if let Some(tf) = inode.as_any().downcast_ref::<fs::tmpfs::TmpFile>() { tf.allow_write(); } return Err(e) }
    };
    {
        let mut inner = mm.inner.write();
        inner.exe = Some(inode.clone());
        inner.exe_path = canon.clone();
    }
    let proc = &current().proc;
    let readable = |st: &fs::Stat| proc.keuid() == 0 || proc.perm_bits(st.uid, st.gid, st.mode, false) & 4 != 0;
    let mut image_readable = readable(&st);
    let main = load_elf(&mm, &inode, false)?;
    let mut entry = main.entry;
    let mut interp_base = 0;
    if let Some(ip) = &main.interp {
        let (ii, _) = fs::resolve(None, ip, true)?;
        image_readable &= readable(&ii.stat());
        let l = load_elf(&mm, &ii, true)?;
        entry = l.entry;
        interp_base = l.base;
    }
    // heap right after the image
    {
        let mut inner = mm.inner.write();
        let brk = (main.end + 4095) & !4095;
        inner.brk_start = brk;
        inner.brk = brk;
    }
    mm.mmap(STACK_TOP - STACK_SIZE, STACK_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_FIXED | MAP_GROWSDOWN, None, 0, VmaName::Stack)?;
    let vdso = crate::vdso::map(&mm)?;

    // ---- build the initial stack ----
    let mut sp = STACK_TOP;
    let push_bytes = |sp: &mut u64, b: &[u8]| -> KResult<u64> { *sp -= b.len() as u64; mm.write_bytes(*sp, b)?; Ok(*sp) };
    let mut execfn = canon.clone(); execfn.push(0);
    let mut execfn_user = path.to_vec(); execfn_user.push(0);
    let execfn_addr = push_bytes(&mut sp, &execfn_user)?;
    let _ = execfn;
    let mut env_ptrs = Vec::new();
    for e in envp.iter().rev() { let mut s = e.clone(); s.push(0); env_ptrs.push(push_bytes(&mut sp, &s)?); }
    env_ptrs.reverse();
    let env_end = STACK_TOP - execfn_user.len() as u64;
    let mut arg_ptrs = Vec::new();
    for a in argv.iter().rev() { let mut s = a.clone(); s.push(0); arg_ptrs.push(push_bytes(&mut sp, &s)?); }
    arg_ptrs.reverse();
    let arg_start = arg_ptrs.first().copied().unwrap_or(sp);
    let arg_end = env_ptrs.first().copied().unwrap_or(env_end);
    let platform = push_bytes(&mut sp, b"x86_64\0")?;
    let mut rnd = [0u8; 16];
    crate::random::fill(&mut rnd);
    let random = push_bytes(&mut sp, &rnd)?;
    sp &= !15;
    let cur = current_arc();
    let user_ns = cur.proc.user_ns();
    let set_id = (st.mode & 0o6000) != 0 && !cur.no_new_privs.load(Ordering::Acquire);
    // What the file's set-ID bits make of `c`; true when they change it.
    let gain = |c: &mut Creds| {
        let mut secure = false;
        if (st.mode & 0o4000) != 0 && c.euid != st.uid && user_ns.kuid_mapped(st.uid) {
            c.euid = st.uid;
            if user_ns.from_kuid(st.uid) == 0 {
                c.cap_permitted = c.cap_bounding;
                c.cap_effective = c.cap_bounding;
            }
            secure = true;
        }
        if (st.mode & 0o2000) != 0 && c.egid != st.gid {
            c.egid = st.gid;
            secure = true;
        }
        secure
    };
    // For the auxiliary vector. The change itself waits until the other threads are gone, and is
    // refused then if it is refused here: the program must not gain what AT_SECURE does not tell it.
    let mut creds = cur.proc.creds();
    let mut gained = creds;
    let secure = set_id && gain(&mut gained); // under a tracer too, as on Linux
    let may_gain = secure && { let pg = cur.ptrace.lock(); ptrace::may_gain_privilege(&cur, pg.as_deref()) };
    if may_gain { creds = gained; }
    let (_, _, _, edx1) = crate::arch::cpu::cpuid(1, 0);
    let auxv: [(u64, u64); 21] = [
        (33, vdso), (16, edx1 as u64), (6, 4096), (17, 100), (3, main.phdr), (4, 56), (5, main.phnum as u64),
        (7, interp_base), (8, 0), (9, main.entry), (11, user_ns.from_kuid(creds.uid) as u64), (12, user_ns.from_kuid(creds.euid) as u64),
        (13, user_ns.from_kgid(creds.gid) as u64), (14, user_ns.from_kgid(creds.egid) as u64), (23, secure as u64), (25, random), (26, 2), (31, execfn_addr),
        (15, platform), (51, 2048 + 512 + 440), (0, 0),
    ];
    let words = 1 + arg_ptrs.len() + 1 + env_ptrs.len() + 1 + auxv.len() * 2;
    if (sp - words as u64 * 8) % 16 != 0 { sp -= 8; }
    let mut v: Vec<u64> = Vec::with_capacity(words);
    v.push(argv.len() as u64);
    v.extend(arg_ptrs.iter());
    v.push(0);
    v.extend(env_ptrs.iter());
    v.push(0);
    for (k, val) in auxv { v.push(k); v.push(val); }
    sp -= v.len() as u64 * 8;
    mm.write_bytes(sp, unsafe { core::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 8) })?;
    {
        let mut inner = mm.inner.write();
        inner.arg = (arg_start, arg_end);
        inner.env = (arg_end, env_end);
    }

    // ---- point of no return ----
    // other threads die individually (de_thread: never exit_group the exec'ing thread!)
    let others: Vec<Arc<Task>> = cur.proc.inner.lock().threads.iter().filter(|t| !Arc::ptr_eq(t, &cur)).cloned().collect();
    if !others.is_empty() {
        for t in &others {
            t.exec_killed.store(true, core::sync::atomic::Ordering::Release);
            t.sig.lock().pending |= signal::bit(signal::SIGKILL);
            t.kick_signals();
            sched::wake(t);
            sched::kick_task_signal(t);
        }
        loop {
            let rem: Vec<Arc<Task>> = cur.proc.inner.lock().threads.iter()
                .filter(|t| !Arc::ptr_eq(t, &cur)).cloned().collect();
            if rem.is_empty() { break }
            for t in &rem {
                sched::wake(t);
                sched::kick_task_signal(t);
            }
            sched::schedule();
        }
    }
    // the exec'ing thread now stands for the process (Linux makes it the leader): a
    // leader that already exited, whether killed just above or before this exec, no
    // longer names the zombie, this thread's exit does (`ZombieInfo`); a leader that
    // execs has left no record yet
    if let Some(z) = cur.proc.inner.lock().zombie_info.as_mut() { z.successor = Some(cur.tid); }
    let dumpable = {
        let pg = cur.ptrace.lock();
        let may_gain = may_gain && !cur.no_new_privs.load(Ordering::Acquire) && ptrace::may_gain_privilege(&cur, pg.as_deref());
        let mut pi = cur.proc.inner.lock();
        let gained = may_gain && gain(&mut pi.creds);
        let c = &mut pi.creds;
        c.suid = c.euid;
        c.sgid = c.egid;
        cur.proc.set_euid(user_ns.from_kuid(c.euid));
        cur.proc.set_keuid(c.euid);
        cur.proc.set_cap_eff(c.cap_effective);
        let dumpable = image_readable && !gained && c.euid == c.uid && c.egid == c.gid;
        pi.dumpable = 0; // the old memory and close-on-exec files may be private, and are still there
        dumpable
    };
    let old = cur.set_mm(mm);
    cur.mm_ref().activate();
    drop(old);
    // unshare and close-on-exec the fd table
    let ft = {
        // The threads killed above left the table before they left `threads`, so only
        // other processes' tasks are left in its task count below.
        let f = cur.files();
        let mut g = f.lock();
        let mut t = g.clone();
        // A table no other process shares stays the same table across exec on Linux
        // (`unshare_files()` copies only a shared one), keeping its record locks: the
        // copy takes over its lock owner.
        if !g.shared() { core::mem::swap(&mut t.posix_owner, &mut g.posix_owner); }
        g.detach();
        t
    };
    let mut ft = ft;
    ft.close_on_exec();
    let old_files = cur.set_files(Arc::new(crate::sync::LazyBrRwLock::new(ft)));
    cur.proc.inner.lock().dumpable = dumpable as u8;
    // A parent that waits for the exec, by vfork or a close-on-exec pipe, may use its access at once.
    process::release_vfork(&cur);
    drop(old_files);
    cur.files_shared.store(false, core::sync::atomic::Ordering::Release);
    // reset handled signals to default
    for a in cur.proc.sigactions.lock().iter_mut() {
        if a.handler != signal::SIG_IGN { *a = signal::SigAction::default(); }
    }
    cur.sig.lock().altstack = (0, 0, 2);
    let name = canon.rsplit(|c| *c == b'/').next().unwrap_or(b"");
    let mut comm = [0u8; 16];
    let l = name.len().min(15);
    comm[..l].copy_from_slice(&name[..l]);
    *cur.comm.lock() = comm;
    cur.clear_child_tid.store(0, core::sync::atomic::Ordering::Relaxed);
    unsafe { FpuArea::write_initial(cur.fpu_ptr()); }
    cur.fs_base.store(0, core::sync::atomic::Ordering::Relaxed);
    cur.gs_base.store(0, core::sync::atomic::Ordering::Relaxed);
    cur.restore_user_state();

    *f = TrapFrame::default();
    f.rip = entry;
    f.rsp = sp;
    f.cs = crate::arch::gdt::UCS as u64;
    f.ss = crate::arch::gdt::UDS as u64;
    f.rflags = 0x202;
    f.vector = 0;
    ptrace::on_exec(&cur, f);
    Ok(())
}

pub fn spawn_init(path: &[u8]) -> Arc<Task> {
    let _ = (vm::PROT_READ, PROT_EXEC);
    let proc = process::Process::new(1, alloc::sync::Weak::new(), 1, 1);
    let root = fs::root();
    let fsx = Arc::new(crate::sync::SpinLock::new(FsCtx::new_root(root)));
    let files = Arc::new(crate::sync::LazyBrRwLock::new(fs::FdTable::new()));
    let t = Task::new(alloc_tid(), proc.clone(), process::KERNEL_MM.get().clone(), files, fsx);
    proc.inner.lock().threads.push(t.clone());
    let _ = path;
    t
}
