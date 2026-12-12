//! File I/O syscalls: `read`, `write`, `pread64`, `pwrite64`, `readv`/`writev`,
//! `lseek`, `sendfile`, `copy_file_range`.

use alloc::vec::Vec;
use crate::errno::*;
use crate::fs::*;
use crate::mm::uaccess;
use crate::uapi::fs::{
    RWF_APPEND, RWF_NOAPPEND, SEEK_CUR, SEEK_DATA, SEEK_END, SEEK_HOLE, SEEK_SET, UIO_MAXIOV,
};
use super::{file, with_file};
use crate::syscall::R;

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

pub fn sys_pwrite(fd: i32, buf: u64, len: usize, off: i64) -> R {
    if off < 0 { return Err(EINVAL) }
    uaccess::check(buf, len)?;
    with_file(fd, |f| {
        if !f.seekable { return Err(ESPIPE) }
        if !f.writable() { return Err(EBADF) }
        // Linux `pwrite64(2)` honors `O_APPEND` (appending at EOF without moving
        // the file offset); callers wanting positional writes on `O_APPEND` fds
        // use `pwritev2(..., RWF_NOAPPEND)`.
        let pos = if f.flags() & O_APPEND != 0 { f.inode.stat().size } else { off as u64 };
        Ok(f.inode.write_at(pos, &IoSrc::U(buf, len), Some(f))? as i64)
    })
}

fn iovecs(iov: u64, cnt: usize) -> KResult<Vec<(u64, usize)>> {
    if cnt > UIO_MAXIOV { return Err(EINVAL) }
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
        match n {
            Ok(n) => {
                total += n as i64;
                if n < l { break }
            }
            Err(e) => {
                if total == 0 { return Err(e) }
                break;
            }
        }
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
    // POSIX.1-2017 requires `writev()` of <= `PIPE_BUF` (4096) bytes to be a
    // single atomic write (critical for musl stdio, which flushes line + '\n'
    // via a 2-iov `writev`).
    if off.is_none() && rwf == 0 && vecs.len() > 1 {
        let sum: usize = vecs.iter().map(|&(_, l)| l).fold(0usize, usize::saturating_add);
        if sum > 0 && sum <= crate::fs::pipe::PIPE_BUF {
            let mut storage = core::mem::MaybeUninit::<[u8; 4096]>::uninit();
            // SAFETY: `sum <= PIPE_BUF == 4096`; every byte in `0..sum` is written by
            // `copy_from_user` before `buf` is read by `f.write`.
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
        match n {
            Ok(n) => {
                total += n as i64;
                if n < l { break }
            }
            Err(e) => {
                if total == 0 { return Err(e) }
                break;
            }
        }
    }
    Ok(total)
}

pub fn sys_lseek(fd: i32, off: i64, whence: u32) -> R {
    with_file(fd, |f| {
        if !f.seekable { return Err(ESPIPE) }
        if f.kind == S_IFCHR { return Ok(0) }
        let file_size = if whence >= SEEK_END { f.inode.stat().size } else { 0 };
        let mut pos = f.pos.lock();
        let new = match whence {
            SEEK_SET => off,
            SEEK_CUR => *pos as i64 + off,
            SEEK_END => file_size as i64 + off,
            SEEK_DATA => {
                if off as u64 >= file_size { return Err(ENXIO) }
                off
            }
            SEEK_HOLE => {
                let s = file_size as i64;
                if off >= s { return Err(ENXIO) }
                s
            }
            _ => return Err(EINVAL),
        };
        if new < 0 { return Err(EINVAL) }
        *pos = new as u64;
        Ok(new)
    })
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
        let n = match oi {
            Some(o) => fi.inode.read_at(o as u64, &mut IoBuf::K(&mut buf[..want]), Some(&fi))?,
            None => fi.read(&mut IoBuf::K(&mut buf[..want]))?,
        };
        if n == 0 { break }
        let w = match oo {
            Some(o) => fo.inode.write_at(o as u64, &IoSrc::K(&buf[..n]), Some(&fo))?,
            None => fo.write(&IoSrc::K(&buf[..n]))?,
        };
        total += w;
        if let Some(o) = oi.as_mut() { *o += w as i64; }
        if let Some(o) = oo.as_mut() { *o += w as i64; }
        if w < n { break }
    }
    if let Some(o) = oi { uaccess::write(offin, &o)?; }
    if let Some(o) = oo { uaccess::write(offout, &o)?; }
    Ok(total as i64)
}
