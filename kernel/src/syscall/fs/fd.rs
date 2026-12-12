//! File-descriptor control syscalls: `fcntl(2)`, `flock(2)`, `ioctl(2)`.
#![deny(unsafe_code)]

use core::sync::atomic::Ordering;
use crate::errno::*;
use crate::fs::{self, *};
use crate::mm::uaccess;
use crate::task::current;
use crate::uapi::fs::{
    FD_CLOEXEC, F_ADD_SEALS, F_DUPFD, F_DUPFD_CLOEXEC, F_GETFD, F_GETFL, F_GETLK, F_GETOWN,
    F_GETPIPE_SZ, F_GET_SEALS, F_OFD_GETLK, F_OFD_SETLK, F_OFD_SETLKW, F_SETFD, F_SETFL, F_SETLK,
    F_SETLKW, F_SETOWN, F_SETPIPE_SZ, O_LARGEFILE, SEEK_CUR, SEEK_END, SEEK_SET, SETFL_MASK,
};
use crate::uapi::ioctl::{FIOCLEX, FIONBIO, FIONCLEX, FIONREAD};
use super::{file, with_file};
use crate::syscall::R;

pub fn sys_fcntl(fd: i32, cmd: u32, arg: u64) -> R {
    // Fast lock-free / single-lock paths avoiding `current().files()` Arc clone.
    match cmd {
        F_GETFL => return with_file(fd, |f| Ok(f.flags() as i64 | O_LARGEFILE as i64)),
        F_SETFL => {
            return with_file(fd, |f| {
                let keep = f.flags() & !SETFL_MASK;
                f.flags.store(keep | (arg as u32 & SETFL_MASK), Ordering::Relaxed);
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
            e.cloexec = arg & FD_CLOEXEC != 0;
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
        F_GETLK | F_OFD_GETLK => {
            let f = file(fd)?;
            let mut l: [u8; 32] = uaccess::read(arg)?;
            let (ltype, whence, start, len, lpid) = parse_flock(&l);
            if !matches!(ltype, fs::locks::F_RDLCK | fs::locks::F_WRLCK) { return Err(EINVAL) }
            if cmd == F_OFD_GETLK && lpid != 0 { return Err(EINVAL) }
            let (s, e) = flock_range(&f, whence, start, len)?;
            let owner = if cmd == F_OFD_GETLK {
                fs::locks::Owner::Ofd(f.file_id())
            } else {
                fs::locks::Owner::Pid(current().pid())
            };
            if let Some((ct, cs, cl, cp)) = fs::locks::get_range_lock(
                f.inode_key(),
                owner,
                ltype == fs::locks::F_WRLCK,
                s,
                e,
            ) {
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
            if !matches!(ltype, fs::locks::F_RDLCK | fs::locks::F_WRLCK | fs::locks::F_UNLCK) {
                return Err(EINVAL);
            }
            let ofd = matches!(cmd, F_OFD_SETLK | F_OFD_SETLKW);
            if ofd && lpid != 0 { return Err(EINVAL) }
            if ltype == fs::locks::F_RDLCK && !f.readable() { return Err(EBADF) }
            if ltype == fs::locks::F_WRLCK && !f.writable() { return Err(EBADF) }
            let (s, e) = flock_range(&f, whence, start, len)?;
            let pid = current().pid();
            let owner = if ofd {
                fs::locks::Owner::Ofd(f.file_id())
            } else {
                fs::locks::Owner::Pid(pid)
            };
            let blocking = matches!(cmd, F_SETLKW | F_OFD_SETLKW);
            fs::locks::set_range_lock(
                f.inode_key(),
                owner,
                if ofd { -1 } else { pid },
                ltype,
                s,
                e,
                blocking,
            )?;
            Ok(0)
        }
        F_SETOWN | F_GETOWN => { file(fd)?; Ok(0) }
        F_GETPIPE_SZ | F_SETPIPE_SZ => {
            let f = file(fd)?;
            let p = f.inode.as_any().downcast_ref::<pipe::Pipe>().ok_or(EBADF)?;
            if cmd == F_SETPIPE_SZ {
                if arg > 1 << 20 { return Err(EPERM) }
                Ok(p.set_cap((arg as usize).next_power_of_two()) as i64)
            } else {
                Ok(p.cap() as i64)
            }
        }
        F_ADD_SEALS | F_GET_SEALS => { file(fd)?; Ok(0) }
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
    let base: i64 = match whence as u32 {
        SEEK_SET => 0,
        SEEK_CUR => *f.pos.lock() as i64,
        SEEK_END => f.inode.stat().size as i64,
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
        FIONBIO => {
            let v: i32 = uaccess::read(arg)?;
            let fl = f.flags();
            f.flags.store(
                if v != 0 { fl | O_NONBLOCK } else { fl & !O_NONBLOCK },
                Ordering::Relaxed,
            );
            Ok(0)
        }
        FIOCLEX | FIONCLEX => {
            let ft = current().files();
            let mut t = ft.lock();
            let ent = usize::try_from(fd)
                .ok()
                .and_then(|i| t.fds.get_mut(i))
                .and_then(|e| e.as_mut())
                .ok_or(EBADF)?;
            ent.cloexec = cmd == FIOCLEX;
            Ok(0)
        }
        FIONREAD if f.inode.mode() & S_IFMT == S_IFREG => {
            let pos = *f.pos.lock();
            let n = f.inode.stat().size.saturating_sub(pos) as i32;
            uaccess::write(arg, &n)?;
            Ok(0)
        }
        _ => f.inode.ioctl(&f, cmd, arg),
    }
}
