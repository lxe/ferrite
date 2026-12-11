//! File and filesystem syscalls.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use crate::errno::*;
use crate::fs::{self, *};
use crate::mm::uaccess::{self, read_cstr};
use crate::task::{self, current};
use super::R;

pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
pub const AT_REMOVEDIR: u32 = 0x200;
pub const AT_SYMLINK_FOLLOW: u32 = 0x400;
pub const AT_EMPTY_PATH: u32 = 0x1000;

pub fn file(fd: i32) -> KResult<Arc<File>> { current().fdt().read().get(fd) }

/// Borrow `&File` without locking or refcounting when the task's FdTable is
/// unshared (Linux `__fget_light`); uses zero-bounce per-CPU read lock for CLONE_FILES.
#[inline(always)]
pub(super) fn with_file<T>(fd: i32, f: impl FnOnce(&File) -> KResult<T>) -> KResult<T> {
    let cur = current();
    if !cur.files_shared.load(core::sync::atomic::Ordering::Acquire) {
        let tbl = unsafe { &*cur.fdt().data_ptr() };
        return f(tbl.get_ref(fd)?);
    }
    let arc = cur.fdt().read().get(fd)?;
    f(&arc)
}

fn path_arg(p: u64) -> KResult<Vec<u8>> { read_cstr(p, 4096) }

/// Lookup base for *at() calls.
pub fn start_at(dirfd: i32, path: &[u8]) -> KResult<Option<Start>> {
    if dirfd == AT_FDCWD || path.first() == Some(&b'/') { return Ok(None) }
    let f = file(dirfd)?;
    if !f.inode.is_dir() { return Err(ENOTDIR) }
    Ok(Some(Start { inode: f.inode.clone(), path: f.path.to_vec() }))
}

/// Like `lookup_at` without the canonical path.
fn inode_at(dirfd: i32, path: &[u8], flags: u32) -> KResult<Arc<dyn Inode>> {
    if path.is_empty() || (dirfd != AT_FDCWD && path.first() != Some(&b'/')) { return Ok(lookup_at(dirfd, path, flags)?.0) }
    fs::resolve_inode(None, path, flags & AT_SYMLINK_NOFOLLOW == 0)
}

/// Resolve (dirfd, path) honoring AT_EMPTY_PATH.
fn lookup_at(dirfd: i32, path: &[u8], flags: u32) -> KResult<(Arc<dyn Inode>, Vec<u8>)> {
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 { return Err(ENOENT) }
        if dirfd == AT_FDCWD { return Ok(current().cwd()) }
        let f = file(dirfd)?;
        return Ok((f.inode.clone(), f.path.to_vec()));
    }
    let start = start_at(dirfd, path)?;
    fs::resolve(start, path, flags & AT_SYMLINK_NOFOLLOW == 0)
}

#[inline(always)]
pub fn sys_read(fd: i32, buf: u64, len: usize) -> R {
    uaccess::check(buf, len)?;
    with_file(fd, |f| Ok(f.read(&mut IoBuf::U(buf, len))? as i64))
}
#[inline(always)]
pub fn sys_write(fd: i32, buf: u64, len: usize) -> R {
    uaccess::check(buf, len)?;
    with_file(fd, |f| Ok(f.write(&IoSrc::U(buf, len))? as i64))
}
pub fn sys_pread(fd: i32, buf: u64, len: usize, off: i64) -> R {
    if off < 0 { return Err(EINVAL) }
    uaccess::check(buf, len)?;
    with_file(fd, |f| {
        if !f.seekable { return Err(ESPIPE) }
        if !f.readable() { return Err(EBADF) }
        if f.kind == S_IFDIR { return Err(EISDIR) }
        Ok(f.inode.read_at(off as u64, &mut IoBuf::U(buf, len), Some(f))? as i64)
    })
}
const RWF_APPEND: u32 = 0x10;
const RWF_NOAPPEND: u32 = 0x20;

pub fn sys_pwrite(fd: i32, buf: u64, len: usize, off: i64) -> R {
    if off < 0 { return Err(EINVAL) }
    uaccess::check(buf, len)?;
    with_file(fd, |f| {
        if !f.seekable { return Err(ESPIPE) }
        if !f.writable() { return Err(EBADF) }
        // Linux pwrite64(2) honors O_APPEND (appending at EOF without moving
        // the file offset); callers that want positional writes on O_APPEND
        // fds use pwritev2(..., RWF_NOAPPEND).
        let pos = if f.flags() & O_APPEND != 0 { f.inode.stat().size } else { off as u64 };
        Ok(f.inode.write_at(pos, &IoSrc::U(buf, len), Some(f))? as i64)
    })
}

fn iovecs(iov: u64, cnt: usize) -> KResult<Vec<(u64, usize)>> {
    if cnt > 1024 { return Err(EINVAL) }
    let mut v = Vec::with_capacity(cnt);
    for i in 0..cnt {
        let e: [u64; 2] = uaccess::read(iov + i as u64 * 16)?;
        if (e[1] as isize) < 0 { return Err(EINVAL) }
        v.push((e[0], e[1] as usize));
    }
    Ok(v)
}
pub fn sys_readv(fd: i32, iov: u64, cnt: usize, off: Option<i64>) -> R {
    let f = file(fd)?;
    if let Some(o) = off {
        if o < 0 { return Err(EINVAL) }
        if !f.seekable { return Err(ESPIPE) }
    }
    let mut total = 0i64;
    for (b, l) in iovecs(iov, cnt)? {
        if l == 0 { continue }
        let n = match off {
            Some(o) => f.inode.read_at(o as u64 + total as u64, &mut IoBuf::U(b, l), Some(&f)),
            None => f.read(&mut IoBuf::U(b, l)),
        };
        match n { Ok(n) => { total += n as i64; if n < l { break } } Err(e) => { if total == 0 { return Err(e) } break } }
    }
    Ok(total)
}
pub fn sys_writev(fd: i32, iov: u64, cnt: usize, off: Option<i64>, rwf: u32) -> R {
    let f = file(fd)?;
    if let Some(o) = off {
        if o < 0 { return Err(EINVAL) }
        if !f.seekable { return Err(ESPIPE) }
        if !f.writable() { return Err(EBADF) }
    }
    let vecs = iovecs(iov, cnt)?;
    let force_append = ((f.flags() & O_APPEND != 0) || (rwf & RWF_APPEND != 0))
        && (rwf & RWF_NOAPPEND == 0);
    // POSIX requires writev() of <= PIPE_BUF (4096) bytes to be a single atomic
    // write (critical for musl stdio, which flushes line + '\n' via 2-iov writev).
    if off.is_none() && rwf == 0 && vecs.len() > 1 {
        let sum: usize = vecs.iter().map(|&(_, l)| l).fold(0usize, usize::saturating_add);
        if sum > 0 && sum <= crate::fs::pipe::PIPE_BUF {
            let mut storage = core::mem::MaybeUninit::<[u8; 4096]>::uninit();
            let buf = unsafe { core::slice::from_raw_parts_mut(storage.as_mut_ptr() as *mut u8, sum) };
            let mut pos = 0;
            for &(b, l) in &vecs {
                if l == 0 { continue }
                uaccess::copy_from_user(&mut buf[pos..pos + l], b)?;
                pos += l;
            }
            return Ok(f.write(&IoSrc::K(buf))? as i64);
        }
    }
    let mut total = 0i64;
    for (b, l) in vecs {
        if l == 0 { continue }
        let n = match off {
            Some(o) => {
                let pos = if force_append { f.inode.stat().size } else { o as u64 + total as u64 };
                f.inode.write_at(pos, &IoSrc::U(b, l), Some(&f))
            }
            None => f.write(&IoSrc::U(b, l)),
        };
        match n { Ok(n) => { total += n as i64; if n < l { break } } Err(e) => { if total == 0 { return Err(e) } break } }
    }
    Ok(total)
}

pub fn sys_openat(dirfd: i32, path: u64, flags: u32, mode: u32) -> R {
    let mut storage = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let p = uaccess::read_cstr_into(path, 4096, &mut storage)?;
    let f = open_path(dirfd, &p, flags, mode)?;
    let fd = current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)?;
    Ok(fd as i64)
}

fn check_dir_write(dir: &Arc<dyn Inode>) -> KResult<()> {
    if current().proc.keuid() == 0 { return Ok(()) }
    let st = dir.stat();
    let bits = current().proc.perm_bits(st.uid, st.gid, st.mode, false);
    if bits & 3 != 3 { return Err(EACCES) }
    Ok(())
}

pub fn open_path(dirfd: i32, p: &[u8], flags: u32, mode: u32) -> KResult<Arc<File>> {
    if p.is_empty() { return Err(ENOENT) }
    // O_TMPFILE (0o20200000) requires O_WRONLY or O_RDWR
    if flags & 0o20000000 != 0 {
        let acc = flags & O_ACCMODE;
        if acc != O_WRONLY && acc != O_RDWR { return Err(EINVAL) }
    }
    let start = start_at(dirfd, p)?;
    let follow = flags & O_NOFOLLOW == 0;
    let mut created = false;
    let (inode, canon): (Arc<dyn Inode>, SmallPath) = if flags & O_CREAT != 0 {
        let (dir, dpath, name) = fs::resolve_parent(start, p)?;
        if name == b"." || name == b".." || p.ends_with(b"/") { return Err(EISDIR) }
        match dir.lookup(&name) {
            Ok(i) => {
                if flags & O_EXCL != 0 { return Err(EEXIST) }
                if i.kind() == S_IFLNK {
                    if !follow { return Err(ELOOP) }
                    match fs::resolve(Some(Start { inode: dir.clone(), path: dpath.clone() }), &name, true) {
                        Ok((ti, tp)) => (ti, tp.into()),
                        Err(ENOENT) => {
                            // O_CREAT through a dangling symlink creates the symlink's target
                            let mut cur_dir = dir.clone();
                            let mut cur_path = dpath.clone();
                            let mut target = i.readlink()?;
                            let mut depth = 0u32;
                            loop {
                                if depth > 40 { return Err(ELOOP) }
                                let (td, tdp, tname) = fs::resolve_parent(Some(Start { inode: cur_dir, path: cur_path }), &target)?;
                                match td.lookup(&tname) {
                                    Ok(li) if li.kind() == S_IFLNK => {
                                        cur_dir = td; cur_path = tdp; target = li.readlink()?; depth += 1;
                                    }
                                    Ok(li) => break (li, fs::join(&tdp, &tname).into()),
                                    Err(ENOENT) => {
                                        check_dir_write(&td)?;
                                        let um = task::current().umask();
                                        created = true;
                                        let node = td.create(&tname, S_IFREG | (mode & 0o7777 & !um), 0)?;
                                        if fs::inotify::has_watches() {
                                            fs::inotify::notify_inode(&td, fs::inotify::IN_CREATE, 0, &tname);
                                        }
                                        break (node, fs::join(&tdp, &tname).into());
                                    }
                                    Err(e) => return Err(e),
                                }
                            }
                        }
                        Err(e) => return Err(e),
                    }
                } else { (i, fs::join(&dpath, &name).into()) }
            }
            Err(ENOENT) => {
                check_dir_write(&dir)?;
                let um = task::current().umask();
                created = true;
                let node = dir.create(&name, S_IFREG | (mode & 0o7777 & !um), 0)?;
                if fs::inotify::has_watches() {
                    fs::inotify::notify_inode(&dir, fs::inotify::IN_CREATE, 0, &name);
                }
                (node, fs::join(&dpath, &name).into())
            }
            Err(e) => return Err(e),
        }
    } else {
        fs::resolve_small(start, p, follow)?
    };
    let m = inode.kind();
    if m == S_IFLNK && flags & O_PATH == 0 { return Err(ELOOP) }
    if flags & O_DIRECTORY != 0 && m != S_IFDIR { return Err(ENOTDIR) }
    let acc = flags & O_ACCMODE;
    if m == S_IFDIR && (acc != O_RDONLY || flags & O_CREAT != 0) && flags & O_PATH == 0 { return Err(EISDIR) }
    if flags & O_PATH != 0 { return File::new(inode, flags, canon) }
    // permission check (host root bypasses all; POSIX: mode on O_CREAT applies only to future opens)
    if !created && current().proc.keuid() != 0 {
        let st = inode.stat();
        let bits = current().proc.perm_bits(st.uid, st.gid, st.mode, false);
        if (acc != O_WRONLY && bits & 4 == 0) || (acc != O_RDONLY && bits & 2 == 0) { return Err(EACCES) }
    }
    if m == S_IFREG {
        let f = File::new_reg(inode, flags, canon)?;
        if flags & O_TRUNC != 0 && acc != O_RDONLY { f.inode.truncate(0)?; }
        return Ok(f);
    }
    // magic /proc/self/fd links reopen the same object
    if let Some(l) = inode.as_any().downcast_ref::<fs::proc::FdLink>() {
        let target = l.file.inode.clone();
        return File::new(target, flags, l.file.path.clone());
    }
    let is_chr = m == S_IFCHR;
    let rdev = if is_chr { inode.stat().rdev } else { 0 };
    let target = match inode.clone().open_target() { Some(r) => r?, None => inode };
    let f = File::new(target, flags, canon)?;
    // acquiring a controlling terminal (never via /dev/console, like Linux)
    if is_chr && rdev == ((4 << 8) | 64) && flags & O_NOCTTY == 0 {
        let cur = current();
        let leader = { let pi = cur.proc.inner.lock(); pi.sid == cur.proc.pid && pi.ctty.is_none() };
        if leader { let _ = f.inode.ioctl(&f, 0x540E, 0); }
    }
    Ok(f)
}

pub fn sys_close(fd: i32) -> R {
    let e = current().fdt().lock().close(fd)?;
    fs::locks::release_posix_on_close(current().pid(), e.file.inode_key());
    drop(e);
    Ok(0)
}

pub fn sys_close_range(first: u32, last: u32, flags: u32) -> R {
    if first > last || flags & !6 != 0 { return Err(EINVAL) }
    let ft = current().files();
    let mut closed = Vec::new();
    {
        let mut t = ft.lock();
        let end = (last as usize).min(t.fds.len().saturating_sub(1));
        for fd in first as usize..=end {
            if fd >= t.fds.len() { break }
            if flags & 4 != 0 {
                if let Some(e) = t.fds[fd].as_mut() { e.cloexec = true; }
            } else if let Some(e) = t.fds[fd].take() {
                closed.push(e);
            }
        }
    }
    let pid = current().pid();
    for e in closed {
        fs::locks::release_posix_on_close(pid, e.file.inode_key());
        drop(e);
    }
    Ok(0)
}

pub fn sys_lseek(fd: i32, off: i64, whence: u32) -> R {
    with_file(fd, |f| {
        if !f.seekable { return Err(ESPIPE) }
        if f.kind == S_IFCHR { return Ok(0) }
        let file_size = if whence >= 2 { f.inode.stat().size } else { 0 };
        let mut pos = f.pos.lock();
        let new = match whence {
            0 => off,
            1 => *pos as i64 + off,
            2 => file_size as i64 + off,
            3 => { if off as u64 >= file_size { return Err(ENXIO) } off } // SEEK_DATA
            4 => { let s = file_size as i64; if off >= s { return Err(ENXIO) } s } // SEEK_HOLE
            _ => return Err(EINVAL),
        };
        if new < 0 { return Err(EINVAL) }
        *pos = new as u64;
        Ok(new)
    })
}

pub fn sys_dup(fd: i32) -> R {
    let ft = current().files();
    let mut t = ft.lock();
    let f = t.get(fd)?;
    Ok(t.alloc(f, false)? as i64)
}
pub fn sys_dup3(old: i32, new: i32, flags: u32, dup2: bool) -> R {
    if !dup2 && flags & !O_CLOEXEC != 0 { return Err(EINVAL) }
    let ft = current().files();
    let mut t = ft.lock();
    let f = t.get(old)?;
    if old == new { return if dup2 { Ok(new as i64) } else { Err(EINVAL) } }
    if new < 0 || new as usize >= t.limit { return Err(EBADF) }
    let prev = t.set(new as usize, f, flags & O_CLOEXEC != 0);
    drop(t);
    drop(prev);
    Ok(new as i64)
}

pub fn sys_pipe2(fds: u64, flags: u32) -> R {
    if flags & !(O_CLOEXEC | O_NONBLOCK | 0o40000) != 0 { return Err(EINVAL) }
    let p = pipe::Pipe::new();
    let r = File::new(p.clone(), O_RDONLY | (flags & O_NONBLOCK), Vec::new())?;
    let w = File::new(p, O_WRONLY | (flags & O_NONBLOCK), Vec::new())?;
    let ft = current().files();
    let mut t = ft.lock();
    let a = t.alloc(r, flags & O_CLOEXEC != 0)?;
    let b = match t.alloc(w, flags & O_CLOEXEC != 0) { Ok(b) => b, Err(e) => { let _ = t.close(a); return Err(e) } };
    drop(t);
    if let Err(e) = uaccess::write(fds, &[a, b]) {
        let mut t = ft.lock(); let _ = t.close(a); let _ = t.close(b);
        return Err(e);
    }
    Ok(0)
}

const F_DUPFD: u32 = 0; const F_GETFD: u32 = 1; const F_SETFD: u32 = 2; const F_GETFL: u32 = 3; const F_SETFL: u32 = 4;
const F_GETLK: u32 = 5; const F_SETLK: u32 = 6; const F_SETLKW: u32 = 7; const F_SETOWN: u32 = 8; const F_GETOWN: u32 = 9;
const F_DUPFD_CLOEXEC: u32 = 1030; const F_SETPIPE_SZ: u32 = 1031; const F_GETPIPE_SZ: u32 = 1032;
const F_ADD_SEALS: u32 = 1033; const F_GET_SEALS: u32 = 1034; const F_OFD_GETLK: u32 = 36; const F_OFD_SETLK: u32 = 37; const F_OFD_SETLKW: u32 = 38;

pub fn sys_fcntl(fd: i32, cmd: u32, arg: u64) -> R {
    // Fast lock-free / single-lock paths avoiding `current().files()` Arc clone.
    match cmd {
        F_GETFL => return with_file(fd, |f| Ok(f.flags() as i64 | 0o100000)), // O_LARGEFILE
        F_SETFL => {
            return with_file(fd, |f| {
                let keep = f.flags() & !(O_APPEND | O_NONBLOCK | 0o20000 | 0o40000 | 0o1000000);
                f.flags.store(keep | (arg as u32 & (O_APPEND | O_NONBLOCK | 0o20000 | 0o40000 | 0o1000000)), core::sync::atomic::Ordering::Relaxed);
                Ok(0)
            });
        }
        F_GETFD => {
            let t = current().fdt().lock();
            if fd < 0 { return Err(EBADF) }
            let e = t.fds.get(fd as usize).and_then(|e| e.as_ref()).ok_or(EBADF)?;
            return Ok(e.cloexec as i64);
        }
        F_SETFD => {
            let mut t = current().fdt().lock();
            if fd < 0 { return Err(EBADF) }
            let e = t.fds.get_mut(fd as usize).and_then(|e| e.as_mut()).ok_or(EBADF)?;
            e.cloexec = arg & 1 != 0;
            return Ok(0);
        }
        _ => {}
    }
    let ft = current().files();
    match cmd {
        F_DUPFD | F_DUPFD_CLOEXEC => {
            let mut t = ft.lock();
            let f = t.get(fd)?;
            if arg as usize >= t.limit { return Err(EINVAL) }
            Ok(t.alloc_from(arg as usize, f, cmd == F_DUPFD_CLOEXEC)? as i64)
        }
        F_GETFD => {
            let t = ft.lock();
            let ent = usize::try_from(fd).ok().and_then(|i| t.fds.get(i)).and_then(|e| e.as_ref()).ok_or(EBADF)?;
            Ok(ent.cloexec as i64)
        }
        F_SETFD => {
            let mut t = ft.lock();
            let ent = usize::try_from(fd).ok().and_then(|i| t.fds.get_mut(i)).and_then(|e| e.as_mut()).ok_or(EBADF)?;
            ent.cloexec = arg & 1 != 0;
            Ok(0)
        }
        F_GETFL => { let f = file(fd)?; Ok(f.flags() as i64 | 0o100000) } // O_LARGEFILE
        F_SETFL => {
            let f = file(fd)?;
            let keep = f.flags() & !(O_APPEND | O_NONBLOCK | 0o20000 | 0o40000 | 0o1000000);
            f.flags.store(keep | (arg as u32 & (O_APPEND | O_NONBLOCK | 0o20000 | 0o40000 | 0o1000000)), core::sync::atomic::Ordering::Relaxed);
            Ok(0)
        }
        F_GETLK | F_OFD_GETLK => {
            let f = file(fd)?;
            let mut l: [u8; 32] = uaccess::read(arg)?;
            let (ltype, whence, start, len, lpid) = parse_flock(&l);
            if !matches!(ltype, fs::locks::F_RDLCK | fs::locks::F_WRLCK) { return Err(EINVAL) }
            if cmd == F_OFD_GETLK && lpid != 0 { return Err(EINVAL) }
            let (s, e) = flock_range(&f, whence, start, len)?;
            let owner = if cmd == F_OFD_GETLK { fs::locks::Owner::Ofd(f.file_id()) } else { fs::locks::Owner::Pid(current().pid()) };
            if let Some((ct, cs, cl, cp)) = fs::locks::get_range_lock(f.inode_key(), owner, ltype == fs::locks::F_WRLCK, s, e) {
                l[0..2].copy_from_slice(&ct.to_ne_bytes());
                l[2..4].copy_from_slice(&0u16.to_ne_bytes());
                l[8..16].copy_from_slice(&cs.to_ne_bytes());
                l[16..24].copy_from_slice(&cl.to_ne_bytes());
                l[24..28].copy_from_slice(&cp.to_ne_bytes());
            } else {
                l[0..2].copy_from_slice(&fs::locks::F_UNLCK.to_ne_bytes());
            }
            uaccess::write(arg, &l)?;
            Ok(0)
        }
        F_SETLK | F_SETLKW | F_OFD_SETLK | F_OFD_SETLKW => {
            let f = file(fd)?;
            let l: [u8; 32] = uaccess::read(arg)?;
            let (ltype, whence, start, len, lpid) = parse_flock(&l);
            if !matches!(ltype, fs::locks::F_RDLCK | fs::locks::F_WRLCK | fs::locks::F_UNLCK) { return Err(EINVAL) }
            let ofd = matches!(cmd, F_OFD_SETLK | F_OFD_SETLKW);
            if ofd && lpid != 0 { return Err(EINVAL) }
            if ltype == fs::locks::F_RDLCK && !f.readable() { return Err(EBADF) }
            if ltype == fs::locks::F_WRLCK && !f.writable() { return Err(EBADF) }
            let (s, e) = flock_range(&f, whence, start, len)?;
            let pid = current().pid();
            let owner = if ofd { fs::locks::Owner::Ofd(f.file_id()) } else { fs::locks::Owner::Pid(pid) };
            let blocking = matches!(cmd, F_SETLKW | F_OFD_SETLKW);
            fs::locks::set_range_lock(f.inode_key(), owner, if ofd { -1 } else { pid }, ltype, s, e, blocking)?;
            Ok(0)
        }
        F_SETOWN | F_GETOWN => { file(fd)?; Ok(0) }
        F_GETPIPE_SZ | F_SETPIPE_SZ => {
            let f = file(fd)?;
            let p = f.inode.as_any().downcast_ref::<pipe::Pipe>().ok_or(EBADF)?;
            if cmd == F_SETPIPE_SZ { if arg > 1 << 20 { return Err(EPERM) } Ok(p.set_cap((arg as usize).next_power_of_two()) as i64) } else { Ok(p.cap() as i64) }
        }
        F_ADD_SEALS => { file(fd)?; Ok(0) }
        F_GET_SEALS => { file(fd)?; Ok(0) }
        _ => Err(EINVAL),
    }
}

fn parse_flock(l: &[u8; 32]) -> (u16, u16, i64, i64, i32) {
    let ltype = u16::from_ne_bytes([l[0], l[1]]);
    let whence = u16::from_ne_bytes([l[2], l[3]]);
    let start = i64::from_ne_bytes([l[8], l[9], l[10], l[11], l[12], l[13], l[14], l[15]]);
    let len = i64::from_ne_bytes([l[16], l[17], l[18], l[19], l[20], l[21], l[22], l[23]]);
    let lpid = i32::from_ne_bytes([l[24], l[25], l[26], l[27]]);
    (ltype, whence, start, len, lpid)
}

fn flock_range(f: &File, whence: u16, start: i64, len: i64) -> KResult<(u64, u64)> {
    let base: i64 = match whence {
        0 => 0,
        1 => *f.pos.lock() as i64,
        2 => f.inode.stat().size as i64,
        _ => return Err(EINVAL),
    };
    let mut s = base.checked_add(start).ok_or(EINVAL)?;
    let e = if len == 0 {
        u64::MAX
    } else if len > 0 {
        if s < 0 { return Err(EINVAL) }
        (s as u64).saturating_add(len as u64 - 1)
    } else {
        let end = s - 1;
        s = s.checked_add(len).ok_or(EINVAL)?;
        if s < 0 || end < 0 { return Err(EINVAL) }
        end as u64
    };
    if s < 0 { return Err(EINVAL) }
    Ok((s as u64, e))
}

pub fn sys_flock(fd: i32, op: u32) -> R {
    let f = file(fd)?;
    fs::locks::do_flock(f.inode_key(), f.file_id(), op)?;
    Ok(0)
}

pub fn sys_ioctl(fd: i32, cmd: u32, arg: u64) -> R {
    let f = file(fd)?;
    match cmd {
        0x5421 => { // FIONBIO
            let v: i32 = uaccess::read(arg)?;
            let fl = f.flags();
            f.flags.store(if v != 0 { fl | O_NONBLOCK } else { fl & !O_NONBLOCK }, core::sync::atomic::Ordering::Relaxed);
            Ok(0)
        }
        0x5451 | 0x5450 => {
            let ft = current().files();
            let mut t = ft.lock();
            let ent = usize::try_from(fd).ok().and_then(|i| t.fds.get_mut(i)).and_then(|e| e.as_mut()).ok_or(EBADF)?;
            ent.cloexec = cmd == 0x5451;
            Ok(0)
        }
        0x541B if f.inode.mode() & S_IFMT == S_IFREG => {
            let pos = *f.pos.lock();
            let n = f.inode.stat().size.saturating_sub(pos) as i32;
            uaccess::write(arg, &n)?; Ok(0)
        }
        _ => f.inode.ioctl(&f, cmd, arg),
    }
}

// ---------------- stat ----------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KStat { dev: u64, ino: u64, nlink: u64, mode: u32, uid: u32, gid: u32, _pad0: u32, rdev: u64, size: i64, blksize: i64, blocks: i64, atime: i64, atime_ns: i64, mtime: i64, mtime_ns: i64, ctime: i64, ctime_ns: i64, _unused: [i64; 3] }

fn put_stat(addr: u64, s: &Stat) -> KResult<()> {
    let (uid, gid) = if current().proc.in_init_userns() {
        (s.uid, s.gid)
    } else {
        let uns = current().proc.user_ns();
        (uns.from_kuid(s.uid), uns.from_kgid(s.gid))
    };
    let k = KStat { dev: s.dev, ino: s.ino, nlink: s.nlink as u64, mode: s.mode, uid, gid, _pad0: 0, rdev: s.rdev, size: s.size as i64,
        blksize: s.blksize as i64, blocks: s.blocks as i64, atime: s.atime.0, atime_ns: s.atime.1, mtime: s.mtime.0, mtime_ns: s.mtime.1,
        ctime: s.ctime.0, ctime_ns: s.ctime.1, _unused: [0; 3] };
    uaccess::write(addr, &k)
}

pub fn sys_fstat(fd: i32, buf: u64) -> R { with_file(fd, |f| { put_stat(buf, &f.inode.stat())?; Ok(0) }) }

pub fn sys_fstatat(dirfd: i32, path: u64, buf: u64, flags: u32) -> R {
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | 0x800) != 0 { return Err(EINVAL) }
    let mut storage = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let p = uaccess::read_cstr_into(path, 4096, &mut storage)?;
    if dirfd == AT_FDCWD || p.first() == Some(&b'/') {
        if let Some(st) = fs::stat_path_fast(&p, flags & AT_SYMLINK_NOFOLLOW == 0)? {
            put_stat(buf, &st)?;
            return Ok(0);
        }
    }
    let i = inode_at(dirfd, &p, flags)?;
    put_stat(buf, &i.stat())?;
    Ok(0)
}

pub fn sys_statx(dirfd: i32, path: u64, flags: u32, mask: u32, buf: u64) -> R {
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | 0x800 | 0x6000) != 0 { return Err(EINVAL) }
    let mut storage = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let p = uaccess::read_cstr_into(path, 4096, &mut storage)?;
    let s = if dirfd == AT_FDCWD || p.first() == Some(&b'/') {
        match fs::stat_path_fast(&p, flags & AT_SYMLINK_NOFOLLOW == 0)? {
            Some(st) => st,
            None => inode_at(dirfd, &p, flags)?.stat(),
        }
    } else {
        inode_at(dirfd, &p, flags)?.stat()
    };
    let mut b = [0u8; 256];
    let w32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_ne_bytes());
    let w64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_ne_bytes());
    // Report STATX_MNT_ID_UNIQUE (0x4000) if requested, else STATX_MNT_ID (0x1000).
    let mnt_flag = if mask & 0x4000 != 0 { 0x4000 } else { 0x1000 };
    w32(&mut b, 0, 0x7ff | mnt_flag); // STATX_BASIC_STATS | STATX_MNT_ID[_UNIQUE]
    w32(&mut b, 4, s.blksize);
    let (uid, gid) = if current().proc.in_init_userns() {
        (s.uid, s.gid)
    } else {
        let uns = current().proc.user_ns();
        (uns.from_kuid(s.uid), uns.from_kgid(s.gid))
    };
    w32(&mut b, 16, s.nlink);
    w32(&mut b, 20, uid);
    w32(&mut b, 24, gid);
    b[28..30].copy_from_slice(&(s.mode as u16).to_ne_bytes());
    w64(&mut b, 32, s.ino);
    w64(&mut b, 40, s.size);
    w64(&mut b, 48, s.blocks);
    for (o, t) in [(64, s.atime), (96, s.ctime), (112, s.mtime), (80, s.ctime)] {
        w64(&mut b, o, t.0 as u64); w32(&mut b, o + 8, t.1 as u32);
    }
    w32(&mut b, 128, (s.rdev >> 8) as u32 & 0xfff);
    w32(&mut b, 132, (s.rdev & 0xff) as u32);
    w32(&mut b, 136, (s.dev >> 8) as u32);
    w32(&mut b, 140, (s.dev & 0xff) as u32);
    w64(&mut b, 144, s.dev.max(1)); // stx_mnt_id
    uaccess::copy_to_user(buf, &b)?;
    Ok(0)
}

fn statfs_for(i: &Arc<dyn Inode>, buf: u64) -> R {
    let magic = i.fs_magic();
    let v: [u64; 15] = match i.fs_stats() {
        Some(s) => [magic, s.bsize, s.blocks, s.bfree, s.bfree, s.files, s.ffree, 0, 255, s.bsize, 0x20 | s.read_only as u64, 0, 0, 0, 0],
        None => {
            let (total, free) = crate::mm::frame::stats();
            [magic, 4096, total as u64, free as u64, free as u64, 1 << 20, 1 << 19, 0, 255, 4096, 0x20, 0, 0, 0, 0]
        }
    };
    uaccess::write(buf, &v)?;
    Ok(0)
}
pub fn sys_statfs(path: u64, buf: u64) -> R { let p = path_arg(path)?; let (i, _) = fs::resolve(None, &p, true)?; statfs_for(&i, buf) }
pub fn sys_fstatfs(fd: i32, buf: u64) -> R { let f = file(fd)?; statfs_for(&f.inode, buf) }

// ---------------- directories ----------------

pub fn sys_getdents(fd: i32, buf: u64, len: usize, is64: bool) -> R {
    with_file(fd, |f| {
        if f.kind != S_IFDIR { return Err(ENOTDIR) }
        if f.inode.stat().nlink == 0 { return Err(ENOENT) }
        let mut cur_pos = *f.pos.lock();
        // Use an uninitialized 4 KiB stack buffer for batched dir reads (avoids
        // heap alloc + full-buffer zeroing; Linux allows returning <= len bytes).
        // Never hold `f.pos` across `readdir` (may sleep on disk I/O) or
        // `copy_to_user` (may take a blocking page fault).
        let batch_cap = len.min(4096);
        let mut stack_uninit = core::mem::MaybeUninit::<[u8; 4096]>::uninit();
        let stack_buf = unsafe { &mut (&mut *stack_uninit.as_mut_ptr())[..batch_cap] };
        if let Some(res) = f.inode.readdir_batch(cur_pos, is64, stack_buf) {
            let (written, next_pos) = res?;
            if written > 0 { uaccess::copy_to_user(buf, &stack_buf[..written])?; }
            *f.pos.lock() = next_pos;
            return Ok(written as i64);
        }
        let cap = len.min(32768);
        let mut out: Vec<u8> = Vec::with_capacity(cap);
        loop {
            let Some((e, next)) = f.inode.readdir(cur_pos)? else { break };
            let nl = e.name.len();
            let reclen = if is64 { (19 + nl + 1 + 7) & !7 } else { (18 + nl + 2 + 7) & !7 };
            if out.len() + reclen > len { if out.is_empty() { return Err(EINVAL) } break }
            let start = out.len();
            out.resize(start + reclen, 0);
            let r = &mut out[start..];
            r[0..8].copy_from_slice(&e.ino.to_ne_bytes());
            r[8..16].copy_from_slice(&next.to_ne_bytes());
            r[16..18].copy_from_slice(&(reclen as u16).to_ne_bytes());
            if is64 {
                r[18] = e.typ;
                r[19..19 + nl].copy_from_slice(&e.name);
            } else {
                r[18..18 + nl].copy_from_slice(&e.name);
                r[reclen - 1] = e.typ;
            }
            cur_pos = next;
        }
        uaccess::copy_to_user(buf, &out)?;
        *f.pos.lock() = cur_pos;
        Ok(out.len() as i64)
    })
}

pub fn sys_getcwd(buf: u64, size: usize) -> R {
    let cur = current();
    let (cwd, p, root_path, chrooted) = {
        let fsc = cur.fs.lock().clone();
        let g = fsc.lock();
        (g.cwd.clone(), g.cwd_path.clone(), g.root_path.clone(), g.chrooted.load(Ordering::Acquire))
    };
    if cwd.stat().nlink == 0 { return Err(ENOENT) }
    let out: Vec<u8> = if !chrooted || root_path == b"/" {
        p
    } else if p == root_path {
        b"/".to_vec()
    } else if p.starts_with(&root_path) && p.get(root_path.len()) == Some(&b'/') {
        p[root_path.len()..].to_vec()
    } else if p == b"/" {
        // After chdir("/") inside chroot, cwd_path was stored as "/" relative to chroot
        p
    } else {
        return Err(ENOENT);
    };
    if out.len() + 1 > size { return Err(ERANGE) }
    uaccess::copy_to_user(buf, &out)?;
    uaccess::copy_to_user(buf + out.len() as u64, &[0])?;
    Ok(out.len() as i64 + 1)
}

fn set_cwd(i: Arc<dyn Inode>, p: Vec<u8>) -> R {
    if !i.is_dir() { return Err(ENOTDIR) }
    let fsc = current().fs.lock().clone();
    let mut g = fsc.lock();
    g.cwd = i; g.cwd_path = p;
    Ok(0)
}
pub fn sys_chdir(path: u64) -> R { let p = path_arg(path)?; let (i, c) = fs::resolve(None, &p, true)?; set_cwd(i, c) }
pub fn sys_fchdir(fd: i32) -> R { let f = file(fd)?; set_cwd(f.inode.clone(), f.path.to_vec()) }
pub fn sys_chroot(path: u64) -> R {
    let cur = current();
    let uns = cur.proc.user_ns();
    if !crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &uns, crate::ns::CAP_SYS_CHROOT) {
        return Err(EPERM);
    }
    let p = path_arg(path)?;
    let (i, canon) = fs::resolve(None, &p, true)?;
    if !i.is_dir() { return Err(ENOTDIR) }
    let is_chrooted = Arc::as_ptr(&i) as *const u8 != Arc::as_ptr(&fs::root()) as *const u8;
    let fsc = cur.fs.lock().clone();
    {
        let mut g = fsc.lock();
        let full_root = if g.chrooted.load(Ordering::Acquire) && g.root_path != b"/" {
            if canon == b"/" { g.root_path.clone() } else { fs::join(&g.root_path, canon.strip_prefix(b"/").unwrap_or(&canon)) }
        } else {
            canon
        };
        g.root = i;
        g.root_path = full_root;
        g.chrooted.store(is_chrooted, Ordering::Release);
    }
    if is_chrooted {
        cur.custom_vfs.store(true, Ordering::Release);
    }
    Ok(0)
}

pub fn sys_mkdirat(dirfd: i32, path: u64, mode: u32) -> R {
    let p = path_arg(path)?;
    let (d, _, name) = fs::resolve_parent(start_at(dirfd, &p)?, &p)?;
    if name.is_empty() || name == b"." || name == b".." { return Err(EEXIST) }
    check_dir_write(&d)?;
    let um = current().umask();
    d.create(&name, S_IFDIR | (mode & 0o7777 & !um), 0)?;
    if fs::inotify::has_watches() {
        fs::inotify::notify_inode(&d, fs::inotify::IN_CREATE | fs::inotify::IN_ISDIR, 0, &name);
    }
    Ok(0)
}

pub fn sys_mknodat(dirfd: i32, path: u64, mode: u32, dev: u64) -> R {
    let p = path_arg(path)?;
    let typ = if mode & S_IFMT == 0 { S_IFREG } else { mode & S_IFMT };
    if matches!(typ, S_IFCHR | S_IFBLK) && current().proc.euid() != 0 { return Err(EPERM) }
    let (d, _, name) = fs::resolve_parent(start_at(dirfd, &p)?, &p)?;
    check_dir_write(&d)?;
    let um = current().umask();
    d.create(&name, typ | (mode & 0o7777 & !um), dev)?;
    if fs::inotify::has_watches() {
        let isdir = if typ == S_IFDIR { fs::inotify::IN_ISDIR } else { 0 };
        fs::inotify::notify_inode(&d, fs::inotify::IN_CREATE | isdir, 0, &name);
    }
    Ok(0)
}

pub fn sys_unlinkat(dirfd: i32, path: u64, flags: u32) -> R {
    if flags & !AT_REMOVEDIR != 0 { return Err(EINVAL) }
    let p = path_arg(path)?;
    if flags & AT_REMOVEDIR != 0 && !p.is_empty() && p.iter().all(|&c| c == b'/') { return Err(EBUSY) }
    let (d, _, name) = fs::resolve_parent(start_at(dirfd, &p)?, &p)?;
    if flags & AT_REMOVEDIR != 0 {
        if name == b"." { return Err(EINVAL) }
        if name == b".." { return Err(ENOTEMPTY) }
    } else if name == b"." || name == b".." {
        return Err(EISDIR);
    }
    check_dir_write(&d)?;
    let euid = current().proc.euid();
    if euid != 0 {
        let dst = d.stat();
        if dst.mode & 0o1000 != 0 && dst.uid != euid {
            if let Ok(target) = d.lookup(&name) {
                if target.stat().uid != euid { return Err(EPERM) }
            }
        }
    }
    d.unlink(&name, flags & AT_REMOVEDIR != 0)?;
    if fs::inotify::has_watches() {
        let isdir = if flags & AT_REMOVEDIR != 0 { fs::inotify::IN_ISDIR } else { 0 };
        fs::inotify::notify_inode(&d, fs::inotify::IN_DELETE | isdir, 0, &name);
    }
    Ok(0)
}

pub fn sys_renameat2(od: i32, op: u64, nd: i32, np: u64, flags: u32) -> R {
    if flags & !3 != 0 || (flags & 3) == 3 { return Err(EINVAL) }
    let o = path_arg(op)?;
    let n = path_arg(np)?;
    let (odir, _, oname) = fs::resolve_parent(start_at(od, &o)?, &o)?;
    let (ndir, _, nname) = fs::resolve_parent(start_at(nd, &n)?, &n)?;
    if oname == b"." || oname == b".." || nname == b"." || nname == b".." { return Err(EBUSY) }
    if flags & 2 != 0 {
        odir.rename_exchange(&oname, &ndir, &nname)?;
        return Ok(0);
    }
    if flags & 1 != 0 && ndir.lookup(&nname).is_ok() { return Err(EEXIST) }
    odir.rename(&oname, &ndir, &nname)?;
    if fs::inotify::has_watches() {
        let cookie = fs::inotify::next_cookie();
        fs::inotify::notify_inode(&odir, fs::inotify::IN_MOVED_FROM, cookie, &oname);
        fs::inotify::notify_inode(&ndir, fs::inotify::IN_MOVED_TO, cookie, &nname);
    }
    Ok(0)
}

pub fn sys_linkat(od: i32, op: u64, nd: i32, np: u64, flags: u32) -> R {
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 { return Err(EINVAL) }
    let o = path_arg(op)?;
    let n = path_arg(np)?;
    let (target, _) = lookup_at(od, &o, if flags & AT_SYMLINK_FOLLOW != 0 { flags & AT_EMPTY_PATH } else { AT_SYMLINK_NOFOLLOW | (flags & AT_EMPTY_PATH) })?;
    if target.is_dir() { return Err(EPERM) }
    let (d, _, name) = fs::resolve_parent(start_at(nd, &n)?, &n)?;
    d.link(&name, &target)?;
    Ok(0)
}

pub fn sys_symlinkat(target: u64, nd: i32, np: u64) -> R {
    let t = path_arg(target)?;
    let n = path_arg(np)?;
    if t.is_empty() { return Err(ENOENT) }
    let (d, _, name) = fs::resolve_parent(start_at(nd, &n)?, &n)?;
    d.symlink(&name, &t)?;
    Ok(0)
}

pub fn sys_readlinkat(dirfd: i32, path: u64, buf: u64, size: usize) -> R {
    let p = path_arg(path)?;
    if size == 0 { return Err(EINVAL) }
    let (i, _) = lookup_at(dirfd, &p, AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH)?;
    if i.mode() & S_IFMT != S_IFLNK { return Err(EINVAL) }
    let t = i.readlink()?;
    let n = t.len().min(size);
    uaccess::copy_to_user(buf, &t[..n])?;
    Ok(n as i64)
}

pub fn sys_fchmodat(dirfd: i32, path: u64, mode: u32) -> R {
    sys_fchmodat2(dirfd, path, mode, 0)
}
pub fn sys_fchmodat2(dirfd: i32, path: u64, mode: u32, flags: u32) -> R {
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 { return Err(EINVAL) }
    let p = path_arg(path)?;
    let (i, _) = lookup_at(dirfd, &p, flags)?;
    if flags & AT_SYMLINK_NOFOLLOW != 0 && i.kind() == S_IFLNK { return Err(EOPNOTSUPP) }
    let euid = current().proc.euid();
    if euid != 0 && i.stat().uid != euid { return Err(EPERM) }
    i.set_mode(mode)?; Ok(0)
}
pub fn sys_fchmod(fd: i32, mode: u32) -> R {
    let f = file(fd)?;
    let euid = current().proc.euid();
    if euid != 0 && f.inode.stat().uid != euid { return Err(EPERM) }
    f.inode.set_mode(mode)?; Ok(0)
}
pub fn sys_fchownat(dirfd: i32, path: u64, uid: u32, gid: u32, flags: u32) -> R {
    let p = path_arg(path)?;
    let i = inode_at(dirfd, &p, flags)?;
    if current().proc.euid() != 0 { return Err(EPERM) }
    i.set_owner(uid, gid)?; Ok(0)
}
pub fn sys_fchown(fd: i32, uid: u32, gid: u32) -> R {
    let f = file(fd)?;
    if current().proc.euid() != 0 { return Err(EPERM) }
    f.inode.set_owner(uid, gid)?; Ok(0)
}
pub fn sys_umask(m: u32) -> R {
    let fsc = current().fs.lock().clone();
    let mut g = fsc.lock();
    let old = g.umask;
    g.umask = m & 0o777;
    Ok(old as i64)
}

pub fn sys_faccessat(dirfd: i32, path: u64, mode: u32, flags: u32) -> R {
    if mode & !7 != 0 { return Err(EINVAL) }
    if flags & !(0x200 | AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 { return Err(EINVAL) }
    let p = path_arg(path)?;
    let (i, _) = lookup_at(dirfd, &p, flags & (AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH))?;
    if mode == 0 { return Ok(0) }
    let st = i.stat();
    let use_real = (flags & 0x200) == 0; // AT_EACCESS = 0x200
    let c = current().proc.creds();
    let uid = if use_real { c.uid } else { c.euid };
    if uid == 0 {
        if mode & 1 != 0 && st.mode & 0o111 == 0 && st.mode & S_IFMT != S_IFDIR { return Err(EACCES) }
        return Ok(0);
    }
    let bits = current().proc.perm_bits(st.uid, st.gid, st.mode, use_real);
    if mode & bits != mode { return Err(EACCES) }
    Ok(0)
}

fn ts_arg(addr: u64, idx: usize) -> KResult<Option<(i64, i64)>> {
    let t: [i64; 2] = uaccess::read(addr + idx as u64 * 16)?;
    const UTIME_NOW: i64 = (1 << 30) - 1;
    const UTIME_OMIT: i64 = (1 << 30) - 2;
    if t[1] == UTIME_OMIT { return Ok(None) }
    if t[1] == UTIME_NOW { let n = crate::time::realtime(); return Ok(Some(((n / 1_000_000_000) as i64, (n % 1_000_000_000) as i64))) }
    if t[1] < 0 || t[1] >= 1_000_000_000 { return Err(EINVAL) }
    Ok(Some((t[0], t[1])))
}
fn now_pair() -> (i64, i64) { let n = crate::time::realtime(); ((n / 1_000_000_000) as i64, (n % 1_000_000_000) as i64) }

pub fn sys_utimensat(dirfd: i32, path: u64, times: u64, flags: u32) -> R {
    let i = if path == 0 { file(dirfd)?.inode.clone() } else { let p = path_arg(path)?; lookup_at(dirfd, &p, flags)?.0 };
    let (a, m) = if times == 0 { (Some(now_pair()), Some(now_pair())) } else { (ts_arg(times, 0)?, ts_arg(times, 1)?) };
    i.set_times(a, m)?;
    Ok(0)
}
pub fn sys_utimes(dirfd: i32, path: u64, tv: u64) -> R {
    let p = path_arg(path)?;
    let (i, _) = lookup_at(dirfd, &p, 0)?;
    if tv == 0 { i.set_times(Some(now_pair()), Some(now_pair()))?; return Ok(0) }
    let t: [i64; 4] = uaccess::read(tv)?;
    i.set_times(Some((t[0], t[1] * 1000)), Some((t[2], t[3] * 1000)))?;
    Ok(0)
}
pub fn sys_utime(path: u64, buf: u64) -> R {
    let p = path_arg(path)?;
    let (i, _) = fs::resolve(None, &p, true)?;
    if buf == 0 { i.set_times(Some(now_pair()), Some(now_pair()))?; return Ok(0) }
    let t: [i64; 2] = uaccess::read(buf)?;
    i.set_times(Some((t[0], 0)), Some((t[1], 0)))?;
    Ok(0)
}

pub fn sys_truncate(path: u64, len: i64) -> R {
    if len < 0 { return Err(EINVAL) }
    let p = path_arg(path)?;
    let (i, _) = fs::resolve(None, &p, true)?;
    if i.is_dir() { return Err(EISDIR) }
    i.truncate(len as u64)?; Ok(0)
}
pub fn sys_ftruncate(fd: i32, len: i64) -> R {
    if len < 0 { return Err(EINVAL) }
    let f = file(fd)?;
    if !f.writable() { return Err(EINVAL) }
    f.inode.truncate(len as u64)?; Ok(0)
}
pub fn sys_fallocate(fd: i32, mode: u32, off: i64, len: i64) -> R {
    let f = file(fd)?;
    if off < 0 || len <= 0 { return Err(EINVAL) }
    if mode != 0 { return Err(EOPNOTSUPP) }
    let end = (off + len) as u64;
    if end > f.inode.stat().size { f.inode.truncate(end)?; }
    Ok(0)
}

pub fn sys_sendfile(out: i32, inp: i32, offp: u64, count: usize) -> R {
    let fi = file(inp)?;
    let fo = file(out)?;
    let mut off: Option<i64> = if offp != 0 { Some(uaccess::read(offp)?) } else { None };
    let mut buf = alloc::vec![0u8; count.min(65536)];
    let mut total = 0usize;
    while total < count {
        let want = (count - total).min(buf.len());
        let n = match off {
            Some(o) => fi.inode.read_at(o as u64, &mut IoBuf::K(&mut buf[..want]), Some(&fi))?,
            None => fi.read(&mut IoBuf::K(&mut buf[..want]))?,
        };
        if n == 0 { break }
        let w = fo.write(&IoSrc::K(&buf[..n]))?;
        total += w;
        if let Some(o) = off.as_mut() { *o += w as i64; }
        if w < n { break }
    }
    if let Some(o) = off { uaccess::write(offp, &o)?; }
    Ok(total as i64)
}

pub fn sys_copy_file_range(fdin: i32, offin: u64, fdout: i32, offout: u64, len: usize) -> R {
    let fi = file(fdin)?;
    let fo = file(fdout)?;
    let mut oi: Option<i64> = if offin != 0 { Some(uaccess::read(offin)?) } else { None };
    let mut oo: Option<i64> = if offout != 0 { Some(uaccess::read(offout)?) } else { None };
    let mut buf = alloc::vec![0u8; len.min(65536)];
    let mut total = 0;
    while total < len {
        let want = (len - total).min(buf.len());
        let n = match oi { Some(o) => fi.inode.read_at(o as u64, &mut IoBuf::K(&mut buf[..want]), Some(&fi))?, None => fi.read(&mut IoBuf::K(&mut buf[..want]))? };
        if n == 0 { break }
        let w = match oo { Some(o) => fo.inode.write_at(o as u64, &IoSrc::K(&buf[..n]), Some(&fo))?, None => fo.write(&IoSrc::K(&buf[..n]))? };
        total += w;
        if let Some(o) = oi.as_mut() { *o += w as i64; }
        if let Some(o) = oo.as_mut() { *o += w as i64; }
        if w < n { break }
    }
    if let Some(o) = oi { uaccess::write(offin, &o)?; }
    if let Some(o) = oo { uaccess::write(offout, &o)?; }
    Ok(total as i64)
}

pub fn sys_memfd_create(name: u64, flags: u32) -> R {
    let known = if flags & 4 != 0 { 0x1f | (0x3f << 26) } else { 0x1f };
    if flags & !known != 0 { return Err(EINVAL) }
    let n = read_cstr(name, 249)?;
    let f = tmpfs::TmpFile::new(0o777);
    let mut path = b"/memfd:".to_vec();
    path.extend_from_slice(&n);
    path.extend_from_slice(b" (deleted)");
    let file = File::new(f, O_RDWR, path)?;
    Ok(current().fdt().lock().alloc(file, flags & 1 != 0)? as i64)
}

// ---------------- mounts ----------------

static DEVTMPFS: crate::sync::Once<Arc<dyn Inode>> = crate::sync::Once::new();
pub fn set_devtmpfs(d: Arc<dyn Inode>) { DEVTMPFS.set(d); }

pub fn sys_mount(src: u64, target: u64, fstype: u64, flags: u64, _data: u64) -> R {
    let cur = current();
    let mnt_ns = cur.ns().mnt_ns.clone();
    let uns = cur.proc.user_ns();
    if !crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &mnt_ns.user_ns, crate::ns::CAP_SYS_ADMIN) {
        return Err(EPERM);
    }
    let t = path_arg(target)?;
    // MS_BIND (0x1000): bind-mount an existing file/directory onto target
    if flags & 0x1000 != 0 {
        let source = path_arg(src)?;
        let (inode, _) = fs::resolve(None, &source, true)?;
        fs::mount(&t, inode, "bind", &source)?;
        return Ok(0);
    }
    // Propagation flags (MS_SHARED/PRIVATE/SLAVE/UNBINDABLE/REMOUNT) without fstype
    let typ = if fstype != 0 { read_cstr(fstype, 64)? } else { Vec::new() };
    let source = if src != 0 { read_cstr(src, 4096)? } else { b"none".to_vec() };
    let (root, name): (Arc<dyn Inode>, &'static str) = match &typ[..] {
        b"proc" => (fs::proc::new_root_for(cur.proc.pid_ns.clone()), "proc"),
        b"tmpfs" | b"ramfs" => (tmpfs::TmpDir::new_root_mode(0o1777), "tmpfs"),
        b"devtmpfs" => (DEVTMPFS.get().clone(), "devtmpfs"),
        b"sysfs" => (crate::sysfs::root(), "sysfs"),
        b"devpts" => (tmpfs::TmpDir::new_root(), "devpts"),
        b"ext4" => {
            let dev = crate::blk::lookup_by_path(&source)?;
            (fs::ext4::mount(dev)?, "ext4")
        }
        b"vfat" | b"fat32" => {
            let dev = crate::blk::lookup_by_path(&source)?;
            (fs::fat32::mount(dev)?, "vfat")
        }
        b"cgroup2" | b"cgroup" | b"mqueue" | b"debugfs" | b"securityfs" | b"pstore" | b"bpf" | b"tracefs" | b"configfs" | b"fusectl" | b"hugetlbfs" =>
            (tmpfs::TmpDir::new_root(), "tmpfs"),
        b"" => return Ok(0), // remount / propagation change: accept
        _ => return Err(ENODEV),
    };
    fs::mount(&t, root, name, &source)?;
    Ok(0)
}
pub fn sys_umount(target: u64, _flags: u32) -> R {
    let cur = current();
    let mnt_ns = cur.ns().mnt_ns.clone();
    let uns = cur.proc.user_ns();
    if !crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &mnt_ns.user_ns, crate::ns::CAP_SYS_ADMIN) {
        return Err(EPERM);
    }
    let t = path_arg(target)?;
    if mnt_ns.is_init {
        crate::fs::ext4::sync_all(true);
    }
    fs::umount(&t)?;
    Ok(0)
}
