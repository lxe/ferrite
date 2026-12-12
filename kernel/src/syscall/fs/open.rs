//! File opening, closing, duplication, pipe creation, and memfd syscalls.
//!
//! References:
//! - POSIX.1-2017 `open(2)`, `close(2)`, `dup(2)`, `pipe(2)`
//! - Linux `fs/namei.c` (`open_last_lookups`, `MAXSYMLINKS` = 40)
//! - Linux `close_range(2)`, `memfd_create(2)`

use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::errno::*;
use crate::fs::{self, *};
use crate::mm::uaccess::{self, read_cstr};
use crate::task::{self, current};
use crate::uapi::fs::{
    ALLPERMS, CLOSE_RANGE_CLOEXEC, CLOSE_RANGE_VALID, DEV_TTYS0_RDEV, MAXSYMLINKS, MFD_CLOEXEC,
    MFD_HUGETLB, MFD_HUGE_MASK, MFD_KNOWN_BASE, MFD_NAME_MAX, O_DIRECT, O_TMPFILE_BIT, PATH_MAX,
    R_OK, W_OK,
};
use crate::uapi::ioctl::TIOCSCTTY;
use super::{check_dir_write, file, start_at};
use crate::syscall::R;

pub fn sys_openat(dirfd: i32, path: u64, flags: u32, mode: u32) -> R {
    let mut storage = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let p = uaccess::read_cstr_into(path, PATH_MAX, &mut storage)?;
    let f = open_path(dirfd, &p, flags, mode)?;
    let fd = current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)?;
    Ok(fd as i64)
}

/// Linux `openat2(2)` (`struct open_how { u64 flags, mode, resolve }`, 24 bytes).
pub fn sys_openat2(dirfd: i32, path: u64, how_ptr: u64, size: usize) -> R {
    if size < 24 || size > 4096 { return Err(EINVAL) }
    let mut raw = [0u8; 24];
    uaccess::copy_from_user(&mut raw, how_ptr)?;
    let flags_u64 = u64::from_le_bytes([raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7]]);
    let mode_u64 = u64::from_le_bytes([raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15]]);
    let resolve = u64::from_le_bytes([raw[16], raw[17], raw[18], raw[19], raw[20], raw[21], raw[22], raw[23]]);
    // Extra trailing bytes (if size > 24) must be zeroed per Linux copy_struct_from_user.
    if size > 24 {
        let mut extra = alloc::vec![0u8; size - 24];
        uaccess::copy_from_user(&mut extra, how_ptr + 24)?;
        if extra.iter().any(|&b| b != 0) { return Err(E2BIG) }
    }
    let valid_resolve = fs::RESOLVE_NO_XDEV
        | fs::RESOLVE_NO_MAGICLINKS
        | fs::RESOLVE_NO_SYMLINKS
        | fs::RESOLVE_BENEATH
        | fs::RESOLVE_IN_ROOT
        | fs::RESOLVE_CACHED;
    if resolve & !valid_resolve != 0 { return Err(EINVAL) }
    let flags = flags_u64 as u32;
    if flags & (O_CREAT | O_TMPFILE_BIT) == 0 && mode_u64 != 0 { return Err(EINVAL) }
    if mode_u64 & !0o7777 != 0 { return Err(EINVAL) }
    let mut storage = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let p = uaccess::read_cstr_into(path, PATH_MAX, &mut storage)?;
    let f = if resolve & (fs::RESOLVE_IN_ROOT | fs::RESOLVE_BENEATH | fs::RESOLVE_NO_SYMLINKS | fs::RESOLVE_NO_MAGICLINKS) != 0
        && flags & O_CREAT == 0
    {
        open_path_resolve(dirfd, &p, flags, resolve)?
    } else {
        open_path(dirfd, &p, flags, mode_u64 as u32)?
    };
    let fd = current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)?;
    Ok(fd as i64)
}

fn open_path_resolve(dirfd: i32, p: &[u8], flags: u32, resolve: u64) -> KResult<Arc<File>> {
    if p.is_empty() { return Err(ENOENT) }
    let follow = flags & O_NOFOLLOW == 0;
    let scoped = (resolve & (fs::RESOLVE_IN_ROOT | fs::RESOLVE_BENEATH)) != 0;
    let (start, root_override) = if scoped {
        let (base_inode, base_path) = if dirfd == AT_FDCWD {
            current().cwd()
        } else {
            let f = file(dirfd)?;
            if !f.inode.is_dir() { return Err(ENOTDIR) }
            (f.inode.clone(), f.path.to_vec())
        };
        (Some(Start { inode: base_inode.clone(), path: base_path }), Some(base_inode))
    } else {
        (start_at(dirfd, p)?, None)
    };
    let (inode, canon_vec) = fs::resolve_at_ex(start, p, follow, root_override, resolve)?;
    let canon: SmallPath = canon_vec.into();
    let m = inode.kind();
    if m == S_IFLNK && flags & O_PATH == 0 { return Err(ELOOP) }
    if flags & O_DIRECTORY != 0 && m != S_IFDIR { return Err(ENOTDIR) }
    let acc = flags & O_ACCMODE;
    if m == S_IFDIR && (acc != O_RDONLY || flags & O_CREAT != 0) && flags & O_PATH == 0 {
        return Err(EISDIR);
    }
    if flags & O_PATH != 0 { return File::new(inode, flags, canon) }
    if current().proc.keuid() != 0 {
        let st = inode.stat();
        let bits = current().proc.perm_bits(st.uid, st.gid, st.mode, false);
        if (acc != O_WRONLY && bits & R_OK == 0) || (acc != O_RDONLY && bits & W_OK == 0) {
            return Err(EACCES);
        }
    }
    if m == S_IFREG {
        let f = File::new_reg(inode, flags, canon)?;
        if flags & O_TRUNC != 0 && acc != O_RDONLY { f.inode.truncate(0)?; }
        return Ok(f);
    }
    if let Some(l) = inode.as_any().downcast_ref::<fs::proc::FdLink>() {
        if resolve & fs::RESOLVE_NO_MAGICLINKS != 0 { return Err(ELOOP) }
        return File::new(l.file.inode.clone(), flags, l.file.path.clone());
    }
    let target = match inode.clone().open_target() { Some(r) => r?, None => inode };
    File::new(target, flags, canon)
}

pub fn open_path(dirfd: i32, p: &[u8], flags: u32, mode: u32) -> KResult<Arc<File>> {
    if p.is_empty() { return Err(ENOENT) }
    // Linux `open(2)`: `O_TMPFILE` requires `O_WRONLY` or `O_RDWR`.
    if flags & O_TMPFILE_BIT != 0 {
        let acc = flags & O_ACCMODE;
        if acc != O_WRONLY && acc != O_RDWR { return Err(EINVAL) }
    }
    let start = start_at(dirfd, p)?;
    let follow = flags & O_NOFOLLOW == 0;
    let mut created = false;
    let (inode, canon): (Arc<dyn Inode>, SmallPath) = if flags & O_CREAT != 0 {
        let (dir, dpath, name) = fs::resolve_parent(start, p)?;
        // POSIX.1-2017 `open(2)` / Linux `fs/namei.c` (`open_last_lookups`):
        // `.`, `..`, or a trailing `/` names a directory and cannot be created
        // as a regular file with `O_CREAT`.
        if name == b"." || name == b".." || p.ends_with(b"/") { return Err(EISDIR) }
        match dir.lookup(&name) {
            Ok(i) => {
                if flags & O_EXCL != 0 { return Err(EEXIST) }
                if i.kind() == S_IFLNK {
                    if !follow { return Err(ELOOP) }
                    match fs::resolve(Some(Start { inode: dir.clone(), path: dpath.clone() }), &name, true) {
                        Ok((ti, tp)) => (ti, tp.into()),
                        Err(ENOENT) => {
                            // POSIX.1-2017 `open(2)`: `O_CREAT` without `O_EXCL` through a
                            // dangling symlink creates the symlink's target file (up to `MAXSYMLINKS`).
                            let mut cur_dir = dir.clone();
                            let mut cur_path = dpath.clone();
                            let mut target = i.readlink()?;
                            let mut depth = 0u32;
                            loop {
                                if depth > MAXSYMLINKS { return Err(ELOOP) }
                                let (td, tdp, tname) = fs::resolve_parent(
                                    Some(Start { inode: cur_dir, path: cur_path }),
                                    &target,
                                )?;
                                match td.lookup(&tname) {
                                    Ok(li) if li.kind() == S_IFLNK => {
                                        cur_dir = td;
                                        cur_path = tdp;
                                        target = li.readlink()?;
                                        depth += 1;
                                    }
                                    Ok(li) => break (li, fs::join(&tdp, &tname).into()),
                                    Err(ENOENT) => {
                                        check_dir_write(&td)?;
                                        let um = task::current().umask();
                                        created = true;
                                        let node = td.create(&tname, S_IFREG | (mode & ALLPERMS & !um), 0)?;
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
                } else {
                    (i, fs::join(&dpath, &name).into())
                }
            }
            Err(ENOENT) => {
                check_dir_write(&dir)?;
                let um = task::current().umask();
                created = true;
                let node = dir.create(&name, S_IFREG | (mode & ALLPERMS & !um), 0)?;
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
    if m == S_IFDIR && (acc != O_RDONLY || flags & O_CREAT != 0) && flags & O_PATH == 0 {
        return Err(EISDIR);
    }
    if flags & O_PATH != 0 { return File::new(inode, flags, canon) }
    // Permission check (host root bypasses all; POSIX: mode on `O_CREAT` applies only to future opens).
    if !created && current().proc.keuid() != 0 {
        let st = inode.stat();
        let bits = current().proc.perm_bits(st.uid, st.gid, st.mode, false);
        if (acc != O_WRONLY && bits & R_OK == 0) || (acc != O_RDONLY && bits & W_OK == 0) {
            return Err(EACCES);
        }
    }
    if m == S_IFREG {
        let f = File::new_reg(inode, flags, canon)?;
        if flags & O_TRUNC != 0 && acc != O_RDONLY { f.inode.truncate(0)?; }
        return Ok(f);
    }
    // Magic `/proc/self/fd` links reopen the underlying file object directly.
    if let Some(l) = inode.as_any().downcast_ref::<fs::proc::FdLink>() {
        let target = l.file.inode.clone();
        return File::new(target, flags, l.file.path.clone());
    }
    let is_chr = m == S_IFCHR;
    let rdev = if is_chr { inode.stat().rdev } else { 0 };
    let target = match inode.clone().open_target() { Some(r) => r?, None => inode };
    let f = File::new(target, flags, canon)?;
    // Acquire controlling terminal on session leader open (never via `/dev/console`, matching Linux).
    if is_chr && rdev == DEV_TTYS0_RDEV && flags & O_NOCTTY == 0 {
        let cur = current();
        let leader = { let pi = cur.proc.inner.lock(); pi.sid == cur.proc.pid && pi.ctty.is_none() };
        if leader { let _ = f.inode.ioctl(&f, TIOCSCTTY, 0); }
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
    if first > last || flags & !CLOSE_RANGE_VALID != 0 { return Err(EINVAL) }
    let ft = current().files();
    let mut closed = Vec::new();
    {
        let mut t = ft.lock();
        let end = (last as usize).min(t.fds.len().saturating_sub(1));
        for fd in first as usize..=end {
            if fd >= t.fds.len() { break }
            if flags & CLOSE_RANGE_CLOEXEC != 0 {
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
    if flags & !(O_CLOEXEC | O_NONBLOCK | O_DIRECT) != 0 { return Err(EINVAL) }
    let p = pipe::Pipe::new();
    let r = File::new(p.clone(), O_RDONLY | (flags & O_NONBLOCK), Vec::new())?;
    let w = File::new(p, O_WRONLY | (flags & O_NONBLOCK), Vec::new())?;
    let ft = current().files();
    let mut t = ft.lock();
    let a = t.alloc(r, flags & O_CLOEXEC != 0)?;
    let b = match t.alloc(w, flags & O_CLOEXEC != 0) {
        Ok(b) => b,
        Err(e) => { let _ = t.close(a); return Err(e) }
    };
    drop(t);
    if let Err(e) = uaccess::write(fds, &[a, b]) {
        let mut t = ft.lock();
        let _ = t.close(a);
        let _ = t.close(b);
        return Err(e);
    }
    Ok(0)
}

pub fn sys_memfd_create(name: u64, flags: u32) -> R {
    let known = if flags & MFD_HUGETLB != 0 { MFD_KNOWN_BASE | MFD_HUGE_MASK } else { MFD_KNOWN_BASE };
    if flags & !known != 0 { return Err(EINVAL) }
    let n = read_cstr(name, MFD_NAME_MAX)?;
    let f = tmpfs::TmpFile::new(0o777);
    let mut path = b"/memfd:".to_vec();
    path.extend_from_slice(&n);
    path.extend_from_slice(b" (deleted)");
    let file = File::new(f, O_RDWR, path)?;
    Ok(current().fdt().lock().alloc(file, flags & MFD_CLOEXEC != 0)? as i64)
}
