//! procfs: generated on read.
#![deny(unsafe_code)]
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use crate::errno::*;
use crate::mm::vm::Mm;
use crate::sync::SpinLock;
use crate::task::{self, process, ptrace::{access_snapshot, AccessMode}};
use super::*;

const PROC_MAGIC: u64 = 0x9fa0;

pub type Gen = Box<dyn Fn() -> KResult<Vec<u8>> + Send + Sync>;

pub struct ProcFile {
    ino: u64, mode: u32, uid: u32, gid: u32, generate: Gen,
    protected_pid: Option<i32>,
}
impl ProcFile {
    pub fn new(mode: u32, generate: Gen) -> Arc<dyn Inode> {
        Self::new_owned(mode, 0, 0, generate)
    }
    pub fn new_owned(mode: u32, uid: u32, gid: u32, generate: Gen) -> Arc<dyn Inode> {
        Arc::new(ProcFile { ino: alloc_ino(), mode, uid, gid, generate, protected_pid: None })
    }
    fn protected(pid: i32, mode: u32, uid: u32, gid: u32, generate: Gen) -> Arc<dyn Inode> {
        Arc::new(ProcFile { ino: alloc_ino(), mode, uid, gid, generate, protected_pid: Some(pid) })
    }
}
impl Inode for ProcFile {
    fn on_open(&self, flags: u32) -> KResult<()> {
        if let Some(pid) = self.protected_pid {
            if flags & O_PATH == 0 {
                if let Some(t) = proc_task(pid) {
                    proc_access(&t, || ())?;
                } else if zombie_info(pid).is_none() {
                    return Err(ESRCH);
                }
            }
        }
        Ok(())
    }
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFREG | self.mode, nlink: 1, uid: self.uid, gid: self.gid, blksize: 1024, ..Default::default() } }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let data = (self.generate)()?;
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        buf.put(0, &data[off as usize..off as usize + n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> { Ok(src.len()) }
    fn truncate(&self, _l: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// A file about a process's memory. Opening it checks the access and settles which memory it is:
/// later reads need no access, and find nothing once that memory is gone (Linux `proc_mem_open`).
struct ProcMemFile { ino: u64, mode: u32, uid: u32, gid: u32, pid: i32, opened: SpinLock<Option<Weak<Mm>>>, show: fn(&Mm) -> Vec<u8> }
impl ProcMemFile {
    fn new(pid: i32, mode: u32, uid: u32, gid: u32, show: fn(&Mm) -> Vec<u8>) -> Arc<dyn Inode> {
        Arc::new(ProcMemFile { ino: alloc_ino(), mode, uid, gid, pid, opened: SpinLock::new(None), show })
    }
}
impl Inode for ProcMemFile {
    fn on_open(&self, flags: u32) -> KResult<()> {
        if flags & O_PATH != 0 { return Ok(()) }
        let Some(t) = proc_task(self.pid) else { return empty_if_zombie(self.pid).map(|_| ()) };
        let mm = proc_access(&t, || t.mm())?;
        // One lookup makes one of these. A second open can only come through /proc/PID/fd, and
        // must not change what the first one shows.
        self.opened.lock().get_or_insert_with(|| Arc::downgrade(&mm));
        Ok(())
    }
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFREG | self.mode, nlink: 1, uid: self.uid, gid: self.gid, blksize: 1024, ..Default::default() } }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let mm = self.opened.lock().as_ref().and_then(Weak::upgrade);
        let Some(mm) = mm else { return Ok(0) };
        let data = (self.show)(&mm);
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        buf.put(0, &data[off as usize..off as usize + n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> { Ok(src.len()) }
    fn truncate(&self, _l: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

pub struct ProcLink { ino: u64, uid: u32, gid: u32, generate: Box<dyn Fn() -> KResult<Vec<u8>> + Send + Sync> }
impl Inode for ProcLink {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFLNK | 0o777, nlink: 1, uid: self.uid, gid: self.gid, blksize: 1024, ..Default::default() } }
    fn readlink(&self) -> KResult<Vec<u8>> { (self.generate)() }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}
fn link(generate: Box<dyn Fn() -> KResult<Vec<u8>> + Send + Sync>) -> Arc<dyn Inode> {
    link_owned(0, 0, generate)
}
fn link_owned(uid: u32, gid: u32, generate: Box<dyn Fn() -> KResult<Vec<u8>> + Send + Sync>) -> Arc<dyn Inode> {
    Arc::new(ProcLink { ino: alloc_ino(), uid, gid, generate })
}

/// Writable `/proc/<pid>/comm`.
struct ProcComm { ino: u64, pid: i32 }
impl Inode for ProcComm {
    fn stat(&self) -> Stat {
        let (uid, gid) = proc_ugid(self.pid);
        Stat { dev: 3, ino: self.ino, mode: S_IFREG | 0o644, nlink: 1, uid, gid, blksize: 1024, ..Default::default() }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let c = match proc_task(self.pid) {
            Some(t) => *t.comm.lock(),
            None => zombie_info(self.pid).ok_or(ESRCH)?.comm,
        };
        let n = c.iter().position(|&b| b == 0).unwrap_or(16);
        let mut v = c[..n].to_vec();
        v.push(b'\n');
        if off >= v.len() as u64 { return Ok(0) }
        let k = buf.len().min(v.len() - off as usize);
        buf.put(0, &v[off as usize..off as usize + k])?;
        Ok(k)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        let t = proc_task(self.pid).ok_or(ESRCH)?;
        let n = src.len().min(64);
        let mut tmp = [0u8; 64];
        src.get(0, &mut tmp[..n])?;
        let end = tmp[..n].iter().position(|&b| b == b'\n' || b == 0).unwrap_or(n).min(15);
        let mut c = [0u8; 16];
        c[..end].copy_from_slice(&tmp[..end]);
        *t.comm.lock() = c;
        Ok(src.len())
    }
    fn truncate(&self, _l: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// Writable `/proc/prof`: read cycle-counter table, write anything to reset.
struct ProfFile { ino: u64 }
impl Inode for ProfFile {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFREG | 0o666, nlink: 1, blksize: 1024, ..Default::default() } }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let data = crate::prof::format_table().into_bytes();
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        buf.put(0, &data[off as usize..off as usize + n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        crate::prof::reset();
        Ok(src.len())
    }
    fn truncate(&self, _l: u64) -> KResult<()> {
        crate::prof::reset();
        Ok(())
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// Writable `/proc/pgo`: read LLVM raw profile (`.profraw`), write anything to reset counters.
struct PgoFile {
    ino: u64,
    cached: crate::sync::SpinLock<Option<Vec<u8>>>,
}
impl Inode for PgoFile {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFREG | 0o666, nlink: 1, blksize: 4096, ..Default::default() } }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let mut guard = self.cached.lock();
        let data = if off == 0 {
            guard.insert(crate::pgo::snapshot())
        } else {
            guard.get_or_insert_with(crate::pgo::snapshot)
        };
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        let chunk = data[off as usize..off as usize + n].to_vec();
        drop(guard);
        buf.put(0, &chunk)?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        *self.cached.lock() = None;
        crate::pgo::reset();
        Ok(src.len())
    }
    fn truncate(&self, _l: u64) -> KResult<()> {
        *self.cached.lock() = None;
        crate::pgo::reset();
        Ok(())
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// Top-level entries drivers add (Linux's proc_mkdir("driver/...")).
static EXTRA: crate::sync::SpinLock<Vec<(&'static str, Arc<dyn Inode>)>> = crate::sync::SpinLock::new(Vec::new());
pub fn register_root_entry(name: &'static str, node: Arc<dyn Inode>) { EXTRA.lock().push((name, node)); }

/// Writable `/proc/<pid>/{uid_map,gid_map}` file.
struct IdMapFile { ino: u64, host_pid: i32, is_gid: bool }
impl Inode for IdMapFile {
    fn stat(&self) -> Stat {
        let (uid, gid) = process::find_proc(self.host_pid)
            .map(|p| { let c = p.creds(); (c.euid, c.egid) })
            .unwrap_or((0, 0));
        Stat { dev: 3, ino: self.ino, mode: S_IFREG | 0o644, nlink: 1, uid, gid, blksize: 1024, ..Default::default() }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _file: Option<&File>) -> KResult<usize> {
        let p = process::find_proc(self.host_pid).ok_or(ESRCH)?;
        let data = p.user_ns().format_map(self.is_gid);
        if off as usize >= data.len() { return Ok(0); }
        let s = &data[off as usize..];
        let n = s.len().min(buf.len());
        buf.put(0, &s[..n])?;
        Ok(n)
    }
    fn write_at(&self, off: u64, buf: &IoSrc, _file: Option<&File>) -> KResult<usize> {
        if off != 0 { return Err(EINVAL); }
        let p = process::find_proc(self.host_pid).ok_or(ESRCH)?;
        let n = buf.len().min(4096);
        let mut data = alloc::vec![0u8; n];
        buf.get(0, &mut data)?;
        let writer = task::current();
        let w_uns = writer.proc.user_ns();
        let w_c = writer.proc.creds();
        let target_uns = p.user_ns();
        target_uns.write_map(self.is_gid, &data, &w_uns, w_c.euid, w_c.egid, writer.proc.cap_eff())?;
        // Refresh cached NS-visible euid for every process in this UserNs (at minimum target & writer).
        p.refresh_ns_euid();
        writer.proc.refresh_ns_euid();
        Ok(n)
    }
    fn truncate(&self, _size: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// Writable `/proc/<pid>/setgroups` file (`"allow"` / `"deny"`).
struct SetgroupsFile { ino: u64, host_pid: i32 }
impl Inode for SetgroupsFile {
    fn stat(&self) -> Stat {
        let (uid, gid) = process::find_proc(self.host_pid)
            .map(|p| { let c = p.creds(); (c.euid, c.egid) })
            .unwrap_or((0, 0));
        Stat { dev: 3, ino: self.ino, mode: S_IFREG | 0o644, nlink: 1, uid, gid, blksize: 1024, ..Default::default() }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _file: Option<&File>) -> KResult<usize> {
        let p = process::find_proc(self.host_pid).ok_or(ESRCH)?;
        let data = p.user_ns().format_setgroups();
        if off as usize >= data.len() { return Ok(0); }
        let s = &data[off as usize..];
        let n = s.len().min(buf.len());
        buf.put(0, &s[..n])?;
        Ok(n)
    }
    fn write_at(&self, off: u64, buf: &IoSrc, _file: Option<&File>) -> KResult<usize> {
        if off != 0 { return Err(EINVAL); }
        let p = process::find_proc(self.host_pid).ok_or(ESRCH)?;
        let n = buf.len().min(64);
        let mut data = alloc::vec![0u8; n];
        buf.get(0, &mut data)?;
        p.user_ns().write_setgroups(&data)?;
        Ok(n)
    }
    fn truncate(&self, _size: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

struct OomScoreAdjFile { ino: u64, host_pid: i32 }
impl Inode for OomScoreAdjFile {
    fn stat(&self) -> Stat {
        let (uid, gid) = process::find_proc(self.host_pid)
            .map(|p| { let c = p.creds(); (c.euid, c.egid) })
            .unwrap_or((0, 0));
        Stat { dev: 3, ino: self.ino, mode: S_IFREG | 0o644, nlink: 1, uid, gid, blksize: 1024, ..Default::default() }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _file: Option<&File>) -> KResult<usize> {
        let data = b"0\n";
        if off as usize >= data.len() { return Ok(0); }
        let s = &data[off as usize..];
        let n = s.len().min(buf.len());
        buf.put(0, &s[..n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, buf: &IoSrc, _file: Option<&File>) -> KResult<usize> { Ok(buf.len()) }
    fn truncate(&self, _size: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// A directory whose entries are computed.
pub struct ProcDir { ino: u64, kind: DirKind, parent: Option<Arc<dyn Inode>>, pid_ns: Arc<crate::ns::PidNs> }
#[derive(Clone)]
enum DirKind { Root, Pid(i32), Fd(i32), FdInfo(i32), Task(i32), Ns(i32), Sys(&'static [&'static str]) }

impl ProcDir {
    fn names(&self) -> KResult<Vec<Vec<u8>>> {
        Ok(match &self.kind {
            DirKind::Root => {
                let mut v: Vec<Vec<u8>> = ["self", "thread-self", "meminfo", "cpuinfo", "uptime", "loadavg", "mounts", "filesystems", "version", "stat", "sys", "cmdline", "devices", "modules", "kmsg", "timer_list", "prof", "pgo"]
                    .iter().map(|s| s.as_bytes().to_vec()).collect();
                for e in EXTRA.lock().iter() { v.push(e.0.as_bytes().to_vec()); }
                for (vpid, _) in self.pid_ns.all_procs() { v.push(format!("{}", vpid).into_bytes()); }
                v
            }
            DirKind::Pid(pid) if proc_task(*pid).is_none() && zombie_info(*pid).is_some() => {
                ZOMBIE_ENTRIES.iter().map(|s| s.as_bytes().to_vec()).collect()
            }
            DirKind::Pid(_) => ["stat", "status", "cmdline", "comm", "exe", "cwd", "root", "fd", "fdinfo", "maps", "environ", "statm", "mounts", "task", "ns", "uid_map", "gid_map", "setgroups", "cgroup", "limits", "oom_score_adj"]
                .iter().map(|s| s.as_bytes().to_vec()).collect(),
            DirKind::Fd(pid) | DirKind::FdInfo(pid) => {
                let t = proc_task(*pid).ok_or(ESRCH)?;
                let f = proc_access(&t, || t.files())?;
                let tab = f.lock();
                tab.fds.iter().enumerate().filter(|(_, e)| e.is_some()).map(|(i, _)| format!("{}", i).into_bytes()).collect()
            }
            DirKind::Task(pid) => {
                let Some(p) = process::find_proc(*pid) else { return Ok(Vec::new()) };
                p.inner.lock().threads.iter().map(|t| format!("{}", t.tid_in_ns(&self.pid_ns)).into_bytes()).collect()
            }
            DirKind::Ns(_) => ["user", "pid", "pid_for_children", "net", "mnt"]
                .iter().map(|s| s.as_bytes().to_vec()).collect(),
            DirKind::Sys(list) => list.iter().map(|s| s.as_bytes().to_vec()).collect(),
        })
    }
    fn me(&self) -> Arc<dyn Inode> {
        Arc::new(ProcDir { ino: self.ino, kind: self.kind.clone(), parent: self.parent.clone(), pid_ns: self.pid_ns.clone() })
    }
    fn child_dir(&self, kind: DirKind, parent: Arc<dyn Inode>) -> Arc<dyn Inode> {
        Arc::new(ProcDir { ino: alloc_ino(), kind, parent: Some(parent), pid_ns: self.pid_ns.clone() })
    }
}

/// For a zombie (exited, not yet reaped, no task left): what was saved at exit.
/// `None` for anything else, including a process that has no task yet.
fn zombie_info(pid: i32) -> Option<process::ZombieInfo> {
    let p = process::find_proc(pid)?;
    let pi = p.inner.lock();
    if pi.exit_status.is_none() || !pi.threads.is_empty() { return None }
    Some(pi.zombie_info.unwrap_or_default())
}

/// The entries of a zombie's `/proc/<pid>`: those that need no task.
const ZOMBIE_ENTRIES: [&str; 10] =
    ["stat", "status", "comm", "cmdline", "environ", "maps", "statm", "cgroup", "limits", "oom_score_adj"];

/// A zombie's address space is gone: its cmdline, environ and maps read empty.
fn empty_if_zombie(pid: i32) -> KResult<Vec<u8>> {
    zombie_info(pid).map(|_| Vec::new()).ok_or(ESRCH)
}

fn comm_string(c: &[u8; 16]) -> String {
    let n = c.iter().position(|&b| b == 0).unwrap_or(16);
    String::from_utf8_lossy(&c[..n]).into_owned()
}

fn proc_task(pid: i32) -> Option<Arc<task::Task>> {
    if let Some(p) = process::find_proc(pid) {
        let t = p.inner.lock().threads.first().cloned();
        if t.is_some() { return t; }
    }
    task::find_task(pid)
}

fn proc_access<T>(t: &task::Task, snapshot: impl FnOnce() -> T) -> KResult<T> {
    access_snapshot(&t.proc, AccessMode::Effective, snapshot).map_err(|_| EACCES)
}

fn proc_ugid(pid: i32) -> (u32, u32) {
    proc_task(pid)
        .map(|t| t.proc.clone())
        .or_else(|| zombie_info(pid).and_then(|_| process::find_proc(pid)))
        .map(|p| { let c = p.creds(); (c.euid, c.egid) })
        .unwrap_or((0, 0))
}

impl Inode for ProcDir {
    fn on_open(&self, flags: u32) -> KResult<()> {
        if flags & O_PATH == 0 {
            if let DirKind::Fd(pid) | DirKind::FdInfo(pid) = self.kind {
                let t = proc_task(pid).ok_or(ESRCH)?;
                proc_access(&t, || ())?;
            }
        }
        Ok(())
    }
    fn stat(&self) -> Stat {
        let nlink = match &self.kind {
            DirKind::Task(pid) => {
                let n = process::find_proc(*pid).map(|p| p.inner.lock().threads.len()).unwrap_or(0);
                (2 + n) as u32
            }
            _ => 2,
        };
        let (uid, gid) = match &self.kind {
            DirKind::Pid(pid) | DirKind::Fd(pid) | DirKind::FdInfo(pid) | DirKind::Task(pid) | DirKind::Ns(pid) => proc_ugid(*pid),
            DirKind::Root | DirKind::Sys(_) => (0, 0),
        };
        Stat { dev: 3, ino: self.ino, mode: S_IFDIR | 0o555, nlink, uid, gid, blksize: 1024, ..Default::default() }
    }
    fn parent(&self) -> Option<Arc<dyn Inode>> { self.parent.clone() }
    fn create(&self, _name: &[u8], _mode: u32, _rdev: u64) -> KResult<Arc<dyn Inode>> { Err(ENOENT) }
    fn lookup(&self, name: &[u8]) -> KResult<Arc<dyn Inode>> {
        let me = self.me();
        let s = core::str::from_utf8(name).map_err(|_| ENOENT)?;
        match &self.kind {
            DirKind::Root => {
                if let Ok(vpid) = s.parse::<i32>() {
                    if let Some(p) = self.pid_ns.find_proc(vpid) {
                        return Ok(self.child_dir(DirKind::Pid(p.pid), me));
                    }
                    if let Some(t) = self.pid_ns.find_task(vpid) {
                        if t.state() != task::State::Dead {
                            return Ok(self.child_dir(DirKind::Pid(t.tid), me));
                        }
                    }
                    return Err(ENOENT);
                }
                let pns = self.pid_ns.clone();
                let pns2 = self.pid_ns.clone();
                Ok(match s {
                    "self" => link(Box::new(move || {
                        let cur = task::current();
                        let v = cur.proc.pid_in_ns(&pns);
                        Ok(format!("{}", if v > 0 { v } else { cur.proc.vpid }).into_bytes())
                    })),
                    "thread-self" => link(Box::new(move || {
                        let c = task::current();
                        let vp = c.proc.pid_in_ns(&pns2);
                        let vt = c.tid_in_ns(&pns2);
                        Ok(format!("{}/task/{}", if vp > 0 { vp } else { c.proc.vpid }, if vt > 0 { vt } else { c.vtid }).into_bytes())
                    })),
                    "meminfo" => ProcFile::new(0o444, Box::new(meminfo)),
                    "cpuinfo" => ProcFile::new(0o444, Box::new(cpuinfo)),
                    "uptime" => ProcFile::new(0o444, Box::new(|| {
                        let now = crate::time::now();
                        let n = crate::arch::smp::online_cpus() as usize;
                        let mut idle_sum = 0u64;
                        for c in 0..n {
                            idle_sum += crate::time::cpu_acct_snapshot(c, now).2;
                        }
                        Ok(format!(
                            "{}.{:02} {}.{:02}\n",
                            now / 1_000_000_000,
                            (now / 10_000_000) % 100,
                            idle_sum / 1_000_000_000,
                            (idle_sum / 10_000_000) % 100
                        ).into_bytes())
                    })),
                    "loadavg" => ProcFile::new(0o444, Box::new(|| {
                        let (l1, l5, l15) = crate::time::loadavg_centi();
                        let tids = task::all_tids();
                        let running = task::sched::nr_active().max(1);
                        Ok(format!(
                            "{}.{:02} {}.{:02} {}.{:02} {}/{} {}\n",
                            l1 / 100, l1 % 100,
                            l5 / 100, l5 % 100,
                            l15 / 100, l15 % 100,
                            running, tids.len().max(1), tids.last().copied().unwrap_or(1)
                        ).into_bytes())
                    })),
                    "mounts" => ProcFile::new(0o444, Box::new(|| Ok(super::mounts_text()))),
                    "filesystems" => ProcFile::new(0o444, Box::new(|| Ok(b"nodev\ttmpfs\nnodev\tproc\nnodev\tdevtmpfs\nnodev\tsysfs\nnodev\tpipefs\n".to_vec()))),
                    "version" => ProcFile::new(0o444, Box::new(|| Ok(format!("Linux version {} (ferrite) {}\n", crate::syscall::misc::RELEASE, crate::syscall::misc::VERSION).into_bytes()))),
                    "cmdline" => ProcFile::new(0o444, Box::new(|| { let mut v = crate::cmdline().as_bytes().to_vec(); v.push(b'\n'); Ok(v) })),
                    "stat" => ProcFile::new(0o444, Box::new(|| {
                        let now = crate::time::now();
                        let n = crate::arch::smp::online_cpus() as usize;
                        let mut tot_u = 0u64;
                        let mut tot_s = 0u64;
                        let mut tot_i = 0u64;
                        let mut tot_q = 0u64;
                        let mut tot_ctxt = 0u64;
                        let mut tot_intr = 0u64;
                        let mut per_cpu = String::new();
                        for c in 0..n {
                            let (u, s, i, q, ctxt, intr) = crate::time::cpu_acct_snapshot(c, now);
                            let (ut, st, it, qt) = (u / 10_000_000, s / 10_000_000, i / 10_000_000, q / 10_000_000);
                            tot_u += ut;
                            tot_s += st;
                            tot_i += it;
                            tot_q += qt;
                            tot_ctxt += ctxt;
                            tot_intr += intr;
                            per_cpu.push_str(&format!("cpu{} {} 0 {} {} 0 {} 0 0 0 0\n", c, ut, st, it, qt));
                        }
                        let mut s = format!("cpu  {} 0 {} {} 0 {} 0 0 0 0\n", tot_u, tot_s, tot_i, tot_q);
                        s.push_str(&per_cpu);
                        s.push_str(&format!(
                            "intr {}\nctxt {}\nbtime {}\nprocesses {}\nprocs_running {}\nprocs_blocked 0\n",
                            tot_intr,
                            tot_ctxt,
                            crate::time::boot_epoch_ns() / 1_000_000_000,
                            task::all_tids().len(),
                            task::sched::nr_active().max(1)
                        ));
                        Ok(s.into_bytes())
                    })),
                    "devices" => ProcFile::new(0o444, Box::new(|| Ok(format!("Character devices:\n  1 mem\n  4 /dev/vc/0\n  4 tty\n  4 ttyS\n  5 /dev/tty\n  5 /dev/console\n{}\nBlock devices:\n", super::dev::chrdev_lines()).into_bytes()))),
                    "modules" => ProcFile::new(0o444, Box::new(|| Ok(Vec::new()))),
                    "kmsg" => ProcFile::new(0o400, Box::new(|| Ok(crate::console::kmsg_snapshot()))),
                    "timer_list" => ProcFile::new(0o400, Box::new(|| Ok(crate::time::timer_list_snapshot()))),
                    "prof" => Arc::new(ProfFile { ino: alloc_ino() }),
                    "pgo" => Arc::new(PgoFile { ino: alloc_ino(), cached: crate::sync::SpinLock::new(None) }),
                    "sys" => self.child_dir(DirKind::Sys(&["kernel", "vm", "fs", "net"]), me),
                    _ => return EXTRA.lock().iter().find(|e| e.0 == s).map(|e| e.1.clone()).ok_or(ENOENT),
                })
            }
            DirKind::Pid(pid) => {
                let pid = *pid;
                let p = match proc_task(pid) {
                    Some(t) => t.proc.clone(),
                    // A zombie has no task left: only these entries, all answered without one.
                    None if zombie_info(pid).is_some() => {
                        if !ZOMBIE_ENTRIES.contains(&s) { return Err(ENOENT) }
                        process::find_proc(pid).ok_or(ENOENT)?
                    }
                    None => return Err(ENOENT),
                };
                let (uid, gid) = { let c = p.creds(); (c.euid, c.egid) };
                let host_pid = p.pid;
                let pns = self.pid_ns.clone();
                let pns2 = self.pid_ns.clone();
                Ok(match s {
                    "stat" => ProcFile::new_owned(0o444, uid, gid, Box::new(move || pid_stat(pid, &pns))),
                    "status" => ProcFile::new_owned(0o444, uid, gid, Box::new(move || pid_status(pid, &pns2))),
                    "statm" => ProcFile::new_owned(0o444, uid, gid, Box::new(move || {
                        let Some(t) = proc_task(pid) else {
                            // a zombie has no address space (Linux: all zeros)
                            return zombie_info(pid).map(|_| b"0 0 0 0 0 0 0\n".to_vec()).ok_or(ESRCH);
                        };
                        let (vs, rss) = t.mm().mem_stats();
                        let rss = rss.max(1);
                        let vs = vs.max(rss);
                        Ok(format!("{} {} 0 0 0 0 0\n", vs, rss).into_bytes())
                    })),
                    "cmdline" => ProcFile::new_owned(0o444, uid, gid, Box::new(move || { let Some(t) = proc_task(pid) else { return empty_if_zombie(pid) }; let mm = t.mm(); let (a, b) = mm.inner.read().arg; Ok(mm.read_bytes(a, (b - a) as usize)) })),
                    "environ" => ProcMemFile::new(pid, 0o400, uid, gid, environ),
                    "comm" => Arc::new(ProcComm { ino: alloc_ino(), pid }),
                    "exe" => link_owned(uid, gid, Box::new(move || {
                        let t = proc_task(pid).ok_or(ESRCH)?;
                        let mm = proc_access(&t, || t.mm())?;
                        let path = mm.inner.read().exe_path.clone();
                        Ok(path)
                    })),
                    "cwd" => link_owned(uid, gid, Box::new(move || {
                        let t = proc_task(pid).ok_or(ESRCH)?;
                        proc_access(&t, || t.cwd().1)
                    })),
                    "root" => link_owned(uid, gid, Box::new(move || {
                        let t = proc_task(pid).ok_or(ESRCH)?;
                        proc_access(&t, || t.root().1)
                    })),
                    "fd" => self.child_dir(DirKind::Fd(pid), me),
                    "fdinfo" => self.child_dir(DirKind::FdInfo(pid), me),
                    "task" => self.child_dir(DirKind::Task(host_pid), me),
                    "ns" => self.child_dir(DirKind::Ns(host_pid), me),
                    "uid_map" => Arc::new(IdMapFile { ino: alloc_ino(), host_pid, is_gid: false }),
                    "gid_map" => Arc::new(IdMapFile { ino: alloc_ino(), host_pid, is_gid: true }),
                    "setgroups" => Arc::new(SetgroupsFile { ino: alloc_ino(), host_pid }),
                    "maps" => ProcMemFile::new(pid, 0o444, uid, gid, maps),
                    "mounts" => ProcFile::new_owned(0o444, uid, gid, Box::new(move || {
                        let t = proc_task(pid).ok_or(ESRCH)?;
                        Ok(super::mounts_text_for(&t.ns().mnt_ns))
                    })),
                    "cgroup" => ProcFile::new_owned(0o444, uid, gid, Box::new(|| Ok(b"0::/\n".to_vec()))),
                    "oom_score_adj" => Arc::new(OomScoreAdjFile { ino: alloc_ino(), host_pid }),
                    "limits" => ProcFile::new_owned(0o444, uid, gid, Box::new(|| Ok(b"Limit                     Soft Limit           Hard Limit           Units     \nMax open files            1024                 1048576              files     \n".to_vec()))),
                    _ => return Err(ENOENT),
                })
            }
            DirKind::Ns(host_pid) => {
                let host_pid = *host_pid;
                let t = proc_task(host_pid).ok_or(ENOENT)?;
                let (kind, id) = match s {
                    "user" => ("user", t.proc.user_ns().id),
                    "pid" => ("pid", t.proc.pid_ns.id),
                    "pid_for_children" => ("pid", t.ns().pid_ns_for_children.id),
                    "net" => ("net", t.ns().net_ns.id),
                    "mnt" => ("mnt", t.ns().mnt_ns.id),
                    _ => return Err(ENOENT),
                };
                Ok(Arc::new(NsLink { ino: alloc_ino(), pid: host_pid, kind, ns_id: id }))
            }
            DirKind::Fd(pid) => {
                let fd: i32 = s.parse().map_err(|_| ENOENT)?;
                let t = proc_task(*pid).ok_or(ENOENT)?;
                let (uid, gid) = { let c = t.proc.creds(); (c.euid, c.egid) };
                let file = proc_access(&t, || t.files().lock().get(fd))?.map_err(|_| ENOENT)?;
                Ok(Arc::new(FdLink { ino: alloc_ino(), uid, gid, file }))
            }
            DirKind::FdInfo(pid) => {
                let fd: i32 = s.parse().map_err(|_| ENOENT)?;
                let pid = *pid;
                let t = proc_task(pid).ok_or(ENOENT)?;
                let (uid, gid) = { let c = t.proc.creds(); (c.euid, c.egid) };
                proc_access(&t, || t.files().lock().get(fd))?.map_err(|_| ENOENT)?;
                Ok(ProcFile::protected(pid, 0o400, uid, gid, Box::new(move || {
                    let t = proc_task(pid).ok_or(ENOENT)?;
                    let f = proc_access(&t, || t.files().lock().get(fd))?.map_err(|_| ENOENT)?;
                    let pos = f.pos.get(); // never the lock: this may be read by a copy that holds it
                    let fl = f.flags() | 0o100000;
                    let ino = f.inode.stat().ino;
                    Ok(format!("pos:\t{}\nflags:\t0{:o}\nmnt_id:\t0\nino:\t{}\n", pos, fl, ino).into_bytes())
                })))
            }
            DirKind::Task(host_pid) => {
                let vtid: i32 = s.parse().map_err(|_| ENOENT)?;
                let t = self.pid_ns.find_task(vtid).ok_or(ENOENT)?;
                if t.proc.pid != *host_pid { return Err(ENOENT) }
                Ok(self.child_dir(DirKind::Pid(t.tid), me))
            }
            DirKind::Sys(list) => {
                if !list.iter().any(|x| x.as_bytes() == name) { return Err(ENOENT) }
                Ok(match s {
                    "kernel" => self.child_dir(DirKind::Sys(&["hostname", "ostype", "osrelease", "pid_max", "random", "ngroups_max", "cap_last_cap", "overflowuid", "overflowgid"]), me),
                    "vm" => self.child_dir(DirKind::Sys(&["overcommit_memory", "max_map_count", "mmap_min_addr"]), me),
                    "fs" => self.child_dir(DirKind::Sys(&["file-max", "nr_open", "pipe-max-size", "inotify"]), me),
                    "inotify" => self.child_dir(DirKind::Sys(&["max_user_watches", "max_user_instances", "max_queued_events"]), me),
                    "net" => self.child_dir(DirKind::Sys(&[]), me),
                    "random" => self.child_dir(DirKind::Sys(&["boot_id", "uuid", "entropy_avail"]), me),
                    "hostname" => ProcFile::new(0o644, Box::new(|| { let mut v = crate::syscall::misc::hostname(); v.push(b'\n'); Ok(v) })),
                    "ostype" => ProcFile::new(0o444, Box::new(|| Ok(b"Linux\n".to_vec()))),
                    "osrelease" => ProcFile::new(0o444, Box::new(|| Ok(format!("{}\n", crate::syscall::misc::RELEASE).into_bytes()))),
                    "pid_max" => ProcFile::new(0o644, Box::new(|| Ok(b"4194304\n".to_vec()))),
                    "ngroups_max" => ProcFile::new(0o444, Box::new(|| Ok(b"65536\n".to_vec()))),
                    "cap_last_cap" => ProcFile::new(0o444, Box::new(|| Ok(b"40\n".to_vec()))),
                    "overflowuid" | "overflowgid" => ProcFile::new(0o444, Box::new(|| Ok(b"65534\n".to_vec()))),
                    "overcommit_memory" => ProcFile::new(0o644, Box::new(|| Ok(b"0\n".to_vec()))),
                    "max_map_count" => ProcFile::new(0o644, Box::new(|| Ok(b"1048576\n".to_vec()))),
                    "mmap_min_addr" => ProcFile::new(0o644, Box::new(|| Ok(b"65536\n".to_vec()))),
                    "file-max" => ProcFile::new(0o644, Box::new(|| Ok(b"9223372036854775807\n".to_vec()))),
                    "nr_open" => ProcFile::new(0o644, Box::new(|| Ok(b"1073741816\n".to_vec()))),
                    "pipe-max-size" => ProcFile::new(0o644, Box::new(|| Ok(b"1048576\n".to_vec()))),
                    "max_user_watches" => ProcFile::new(0o644, Box::new(|| Ok(b"524288\n".to_vec()))),
                    "max_user_instances" => ProcFile::new(0o644, Box::new(|| Ok(b"1024\n".to_vec()))),
                    "max_queued_events" => ProcFile::new(0o644, Box::new(|| Ok(b"16384\n".to_vec()))),
                    "boot_id" | "uuid" => { let boot = s == "boot_id"; ProcFile::new(0o444, Box::new(move || {
                        // `boot_id` stays the same for the whole boot; `uuid` is new on every read.
                        let r = if boot { crate::random::boot_id() } else { let mut r = [0u8; 16]; crate::random::fill(&mut r); r };
                        Ok(format!("{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-a{:01x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}\n", r[0], r[1], r[2], r[3], r[4], r[5], r[6] & 15, r[7], r[8] & 15, r[9], r[10], r[11], r[12], r[13], r[14], r[15]).into_bytes())
                    })) }
                    "entropy_avail" => ProcFile::new(0o444, Box::new(|| Ok(b"256\n".to_vec()))),
                    _ => return Err(ENOENT),
                })
            }
        }
    }
    fn readdir(&self, pos: u64) -> KResult<Option<(DirEntry, u64)>> {
        if let DirKind::Fd(pid) | DirKind::FdInfo(pid) = self.kind {
            let t = proc_task(pid).ok_or(ESRCH)?;
            proc_access(&t, || ())?;
        }
        if pos == 0 { return Ok(Some((DirEntry { ino: self.ino, typ: DT_DIR, name: b".".to_vec() }, 1))) }
        if pos == 1 { return Ok(Some((DirEntry { ino: self.ino, typ: DT_DIR, name: b"..".to_vec() }, 2))) }
        let names = self.names()?;
        match names.get((pos - 2) as usize) {
            Some(n) => {
                let typ = match self.lookup(n) { Ok(i) => dt_of(i.mode()), Err(_) => DT_UNKNOWN };
                Ok(Some((DirEntry { ino: alloc_ino(), typ, name: n.clone() }, pos + 1)))
            }
            None => Ok(None),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// /proc/pid/fd/N: a magic link that opens the same file description.
pub struct FdLink { ino: u64, uid: u32, gid: u32, pub file: Arc<File> }
impl Inode for FdLink {
    fn stat(&self) -> Stat {
        let perm = match self.file.flags() & O_ACCMODE {
            O_RDONLY => 0o500,
            O_WRONLY => 0o300,
            _ => 0o700,
        };
        Stat { dev: 3, ino: self.ino, mode: S_IFLNK | perm, nlink: 1, uid: self.uid, gid: self.gid, blksize: 1024, ..Default::default() }
    }
    fn readlink(&self) -> KResult<Vec<u8>> {
        let f = &self.file;
        if !f.path.is_empty() { return Ok(f.path.to_vec()) }
        let st = f.inode.stat();
        Ok(match st.mode & S_IFMT { S_IFIFO => format!("pipe:[{}]", st.ino), S_IFSOCK => format!("socket:[{}]", st.ino), _ => format!("anon_inode:[{}]", st.ino) }.into_bytes())
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// /proc/pid/ns/*: magic symlink whose target is an nsfs inode (`ns_id`), not a path.
pub struct NsLink { ino: u64, pid: i32, pub kind: &'static str, pub ns_id: u64 }
impl NsLink {
    fn check(&self) -> KResult<()> { let t = proc_task(self.pid).ok_or(ENOENT)?; proc_access(&t, || ()) }
    pub fn target_inode(&self) -> KResult<Arc<dyn Inode>> {
        self.check()?;
        Ok(Arc::new(NsTarget { ns_id: self.ns_id }))
    }
}
impl Inode for NsLink {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFLNK | 0o777, nlink: 1, blksize: 1024, ..Default::default() } }
    fn readlink(&self) -> KResult<Vec<u8>> { self.check()?; Ok(format!("{}:[{}]", self.kind, self.ns_id).into_bytes()) }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

struct NsTarget { ns_id: u64 }
impl Inode for NsTarget {
    fn stat(&self) -> Stat { Stat { dev: 14, ino: self.ns_id, mode: S_IFREG | 0o444, nlink: 1, blksize: 4096, ..Default::default() } }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { 0x6e736673 } // NSFS_MAGIC
}

pub fn new_root() -> Arc<dyn Inode> {
    new_root_for(crate::ns::init_pid_ns().clone())
}
pub fn new_root_for(pid_ns: Arc<crate::ns::PidNs>) -> Arc<dyn Inode> {
    Arc::new(ProcDir { ino: 1, kind: DirKind::Root, parent: None, pid_ns })
}

fn meminfo() -> KResult<Vec<u8>> {
    let (total, free) = crate::mm::frame::stats();
    let (t, f) = (total * 4, free * 4);
    let used = t.saturating_sub(f);
    Ok(format!(
        "MemTotal:       {:8} kB\nMemFree:        {:8} kB\nMemAvailable:   {:8} kB\nBuffers:               0 kB\nCached:                0 kB\nSwapCached:            0 kB\nActive:         {:8} kB\nInactive:              0 kB\nActive(anon):   {:8} kB\nInactive(anon):        0 kB\nActive(file):          0 kB\nInactive(file):        0 kB\nShmem:                 0 kB\nKReclaimable:          0 kB\nSlab:                  0 kB\nSReclaimable:          0 kB\nSUnreclaim:            0 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n",
        t, f, f, used, used
    ).into_bytes())
}

fn cpuinfo() -> KResult<Vec<u8>> {
    let mut brand = [0u8; 48];
    for (i, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004].iter().enumerate() {
        let (a, b, c, d) = crate::arch::cpu::cpuid(*leaf, 0);
        for (j, r) in [a, b, c, d].iter().enumerate() { brand[i * 16 + j * 4..i * 16 + j * 4 + 4].copy_from_slice(&r.to_le_bytes()); }
    }
    let n = brand.iter().position(|&b| b == 0).unwrap_or(48);
    let name = core::str::from_utf8(&brand[..n]).unwrap_or("").trim();
    let mhz = crate::time::tsc_khz() / 1000;
    let ncpus = crate::arch::smp::online_cpus().max(1);
    let mut out = String::new();
    for c in 0..ncpus {
        let khz = crate::hwmon::cpu_freq_khz(c as usize);
        let mhz_int = khz / 1000;
        let mhz_frac = khz % 1000;
        out.push_str(&format!(
            "processor\t: {}\nvendor_id\t: GenuineIntel\nmodel name\t: {}\ncpu MHz\t\t: {}.{:03}\ncache size\t: 30720 KB\nphysical id\t: 0\nsiblings\t: {}\ncore id\t\t: {}\ncpu cores\t: {}\nflags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 ss ht syscall nx pdpe1gb rdtscp lm constant_tsc rep_good nopl xtopology nonstop_tsc cpuid tsc_known_freq pni pclmulqdq ssse3 fma cx16 pcid sse4_1 sse4_2 x2apic movbe popcnt tsc_deadline_timer aes xsave avx f16c rdrand hypervisor lahf_lm abm 3dnowprefetch fsgsbase bmi1 avx2 smep bmi2 erms invpcid rdseed adx smap clflushopt clwb sha_ni xsaveopt xsavec xgetbv1 xsaves umip gfni vaes vpclmulqdq rdpid movdiri movdir64b fsrm serialize\nbogomips\t: {}.00\nclflush size\t: 64\ncache_alignment\t: 64\naddress sizes\t: 46 bits physical, 48 bits virtual\n\n",
            c, name, mhz_int, mhz_frac, ncpus, c, ncpus, mhz * 2
        ));
    }
    Ok(out.into_bytes())
}

fn state_char(t: &task::Task) -> char {
    match t.state() { task::State::Running | task::State::Runnable | task::State::New => 'R', task::State::Sleeping => 'S', task::State::Stopped => 'T', task::State::Dead => 'Z' }
}

fn pid_stat(pid: i32, pid_ns: &Arc<crate::ns::PidNs>) -> KResult<Vec<u8>> {
    let t = proc_task(pid);
    let p = process::find_proc(pid).or_else(|| t.as_ref().map(|x| x.proc.clone())).ok_or(ESRCH)?;
    let zinfo = if t.is_none() { zombie_info(pid) } else { None };
    let comm_raw = match (&t, &zinfo) { (Some(t), _) => *t.comm.lock(), (None, Some(z)) => z.comm, _ => [0; 16] };
    let comm = comm_string(&comm_raw);
    let st = match &t { Some(t) => state_char(t), None => 'Z' };
    let vpid = t.as_ref().map(|x| x.tid_in_ns(pid_ns)).unwrap_or_else(|| p.pid_in_ns(pid_ns));
    let ppid = p.inner.lock().parent.upgrade().map(|par| par.pid_in_ns(pid_ns)).unwrap_or(0);
    let (pgid, sid) = (p.pgid_in_ns(pid_ns), p.sid_in_ns(pid_ns));
    let start = t.as_ref().map(|t| t.start_time).or(zinfo.map(|z| z.start_time)).unwrap_or(0) / 10_000_000;
    let (utime, stime, cutime, cstime, minflt, majflt, nthreads) = {
        let pi = p.inner.lock();
        let nt = pi.threads.len().max(1);
        let (mut ut, mut st, mut minf, mut majf) = (0u64, 0u64, 0u64, 0u64);
        if pid == p.pid {
            ut = pi.self_rusage.utime_ns;
            st = pi.self_rusage.stime_ns;
            minf = pi.self_rusage.minflt;
            majf = pi.self_rusage.majflt;
            for th in &pi.threads {
                let (u, s) = th.split_times_ns();
                ut = ut.saturating_add(u);
                st = st.saturating_add(s);
                minf = minf.saturating_add(th.minflt.load(core::sync::atomic::Ordering::Relaxed));
                majf = majf.saturating_add(th.majflt.load(core::sync::atomic::Ordering::Relaxed));
            }
        } else if let Some(ref th) = t {
            let (u, s) = th.split_times_ns();
            ut = u;
            st = s;
            minf = th.minflt.load(core::sync::atomic::Ordering::Relaxed);
            majf = th.majflt.load(core::sync::atomic::Ordering::Relaxed);
        }
        (
            ut / 10_000_000,
            st / 10_000_000,
            pi.child_rusage.utime_ns / 10_000_000,
            pi.child_rusage.stime_ns / 10_000_000,
            minf,
            majf,
            nt,
        )
    };
    let (vp, rss_pages) = t.as_ref().map(|th| th.mm().mem_stats()).unwrap_or((0, 0));
    let vsize_bytes = vp * 4096;
    let last_cpu = t.as_ref().map(|th| th.last_cpu.load(core::sync::atomic::Ordering::Relaxed)).unwrap_or(0);
    let nice = p.nice.load(core::sync::atomic::Ordering::Relaxed);
    let rt_prio = t.as_ref().map(|th| th.rt_prio.load(core::sync::atomic::Ordering::Relaxed)).unwrap_or(0);
    let policy = t.as_ref().map(|th| th.sched_policy.load(core::sync::atomic::Ordering::Relaxed)).unwrap_or(0);
    let priority: i32 = if rt_prio > 0 { -(rt_prio as i32) - 1 } else { 20 + nice };
    Ok(format!("{} ({}) {} {} {} {} 0 -1 4194560 {} 0 {} 0 {} {} {} {} {} {} {} 0 {} {} {} 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 {} {} {} 0 0 0 0 0 0 0 0 0 0 0\n",
        vpid, comm, st, ppid, pgid, sid, minflt, majflt, utime, stime, cutime, cstime, priority, nice, nthreads, start, vsize_bytes, rss_pages, last_cpu, rt_prio, policy).into_bytes())
}

fn pid_status(pid: i32, pid_ns: &Arc<crate::ns::PidNs>) -> KResult<Vec<u8>> {
    let t = proc_task(pid);
    let p = process::find_proc(pid).or_else(|| t.as_ref().map(|x| x.proc.clone())).ok_or(ESRCH)?;
    let zinfo = if t.is_none() { zombie_info(pid) } else { None };
    let comm_raw = match (&t, &zinfo) { (Some(t), _) => *t.comm.lock(), (None, Some(z)) => z.comm, _ => [0; 16] };
    let comm = comm_string(&comm_raw);
    let st = match &t { Some(t) => match state_char(t) { 'R' => "R (running)", 'S' => "S (sleeping)", 'T' => "T (stopped)", _ => "Z (zombie)" }, None => "Z (zombie)" };
    let c = p.creds();
    let viewer_uns = task::current().proc.user_ns();
    let (u, eu, su) = (viewer_uns.from_kuid(c.uid), viewer_uns.from_kuid(c.euid), viewer_uns.from_kuid(c.suid));
    let (g, eg, sg) = (viewer_uns.from_kgid(c.gid), viewer_uns.from_kgid(c.egid), viewer_uns.from_kgid(c.sgid));
    let (mask, pend, nnp, secc) = t.as_ref().map(|t| {
        let s = t.sig.lock();
        (s.mask, s.pending, t.no_new_privs.load(core::sync::atomic::Ordering::Acquire) as u8, t.seccomp_mode.load(core::sync::atomic::Ordering::Acquire))
    }).unwrap_or_else(|| zinfo.map(|z| (z.sig_blocked, 0, z.no_new_privs as u8, z.seccomp_mode)).unwrap_or((0, 0, 0, 0)));
    let (vsize_kb, rss_kb) = t.as_ref().map(|t| { let (v, r) = t.mm().mem_stats(); (v * 4, r * 4) }).unwrap_or((0, 0));
    let (mut sig_ign, mut sig_cgt) = (0u64, 0u64);
    {
        let acts = p.sigactions.lock();
        for i in 0..64 {
            if acts[i].handler == crate::task::signal::SIG_IGN { sig_ign |= 1u64 << i; }
            else if acts[i].handler > 1 { sig_cgt |= 1u64 << i; }
        }
    }
    let (nthreads, groups_str) = {
        let pi = p.inner.lock();
        let mut gids: Vec<u32> = pi.groups.iter().map(|gg| viewer_uns.from_kgid(*gg)).collect();
        gids.sort_unstable();
        gids.dedup();
        let mut gs = String::new();
        for gg in gids {
            gs.push_str(&format!("{} ", gg));
        }
        (pi.threads.len().max(1), gs)
    };
    let ncpus = crate::arch::smp::online_cpus().max(1);
    let cpu_mask = if ncpus >= 64 { u64::MAX } else { (1u64 << ncpus) - 1 };
    let cpu_list = if ncpus == 1 { String::from("0") } else { format!("0-{}", ncpus - 1) };
    let vtgid = p.pid_in_ns(pid_ns);
    let vpid = t.as_ref().map(|x| x.tid_in_ns(pid_ns)).unwrap_or(vtgid);
    let vppid = p.inner.lock().parent.upgrade().map(|par| par.pid_in_ns(pid_ns)).unwrap_or(0);
    let tracer_pid = t.as_ref().map(|x| crate::task::ptrace::tracer_pid_in_ns(x, pid_ns)).unwrap_or(0);
    // NSpid: outer-to-inner starting at viewer's pid_ns level
    let chain = p.ns_pid_chain();
    let start_lvl = (pid_ns.level as usize).min(chain.len().saturating_sub(1));
    let nspid_str: Vec<String> = chain[start_lvl..].iter().map(|x| format!("{}", x)).collect();
    let nspid_line = nspid_str.join("\t");
    let (nvcsw, nivcsw) = if let Some(ref th) = t {
        (
            th.nvcsw.load(core::sync::atomic::Ordering::Relaxed),
            th.nivcsw.load(core::sync::atomic::Ordering::Relaxed),
        )
    } else {
        let pi = p.inner.lock();
        (pi.self_rusage.nvcsw, pi.self_rusage.nivcsw)
    };
    Ok(format!("Name:\t{}\nUmask:\t0022\nState:\t{}\nTgid:\t{}\nNgid:\t0\nPid:\t{}\nPPid:\t{}\nTracerPid:\t{}\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nFDSize:\t64\nGroups:\t{}\nNStgid:\t{}\nNSpid:\t{}\nVmSize:\t{:8} kB\nVmRSS:\t{:8} kB\nThreads:\t{}\nSigPnd:\t{:016x}\nShdPnd:\t{:016x}\nSigBlk:\t{:016x}\nSigIgn:\t{:016x}\nSigCgt:\t{:016x}\nCapInh:\t{:016x}\nCapPrm:\t{:016x}\nCapEff:\t{:016x}\nCapBnd:\t{:016x}\nNoNewPrivs:\t{}\nSeccomp:\t{}\nCpus_allowed:\t{:x}\nCpus_allowed_list:\t{}\nvoluntary_ctxt_switches:\t{}\nnonvoluntary_ctxt_switches:\t{}\n",
        comm, st, vtgid, vpid, vppid, tracer_pid, u, eu, su, eu, g, eg, sg, eg, groups_str, nspid_line, nspid_line, vsize_kb, rss_kb, nthreads, pend,
        p.shared_pending.load(core::sync::atomic::Ordering::Relaxed), mask, sig_ign, sig_cgt,
        c.cap_inheritable, c.cap_permitted, c.cap_effective, c.cap_bounding, nnp, secc, cpu_mask, cpu_list, nvcsw, nivcsw).into_bytes())
}

fn environ(mm: &Mm) -> Vec<u8> {
    let (a, b) = mm.inner.read().env;
    mm.read_bytes(a, (b - a) as usize)
}

fn maps(mm: &Mm) -> Vec<u8> {
    let inner = mm.inner.read();
    let mut s = String::new();
    for v in inner.vmas.values() {
        let r = if v.prot & 1 != 0 { 'r' } else { '-' };
        let w = if v.prot & 2 != 0 { 'w' } else { '-' };
        let x = if v.prot & 4 != 0 { 'x' } else { '-' };
        let p = if v.flags & 1 != 0 { 's' } else { 'p' };
        let (ino, name) = match (&v.file, v.name) {
            (Some(f), _) => (f.stat().ino, if v.pgoff == 0 || true { String::from_utf8_lossy(&inner.exe_path).into_owned() } else { String::new() }),
            (None, crate::mm::vm::VmaName::Heap) => (0, "[heap]".into()),
            (None, crate::mm::vm::VmaName::Stack) => (0, "[stack]".into()),
            (None, crate::mm::vm::VmaName::Vdso) => (0, "[vdso]".into()),
            (None, crate::mm::vm::VmaName::Vvar) => (0, "[vvar]".into()),
            _ => (0, String::new()),
        };
        let line = format!("{:08x}-{:08x} {}{}{}{} {:08x} 00:00 {}", v.start, v.end, r, w, x, p, v.pgoff * 4096, ino);
        if name.is_empty() { s.push_str(&line); s.push('\n'); } else { s.push_str(&format!("{:<73}{}\n", line, name)); }
    }
    s.into_bytes()
}
