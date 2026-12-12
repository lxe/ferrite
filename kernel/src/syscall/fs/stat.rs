//! Metadata, permission, timestamp, and sizing syscalls:
//! `fstat`, `fstatat`, `statx`, `statfs`, `fstatfs`, `fchmod*`, `fchown*`,
//! `umask`, `faccessat`, `utimensat`/`utimes`/`utime`, `truncate`/`ftruncate`, `fallocate`.
#![deny(unsafe_code)]

use alloc::sync::Arc;
use crate::errno::*;
use crate::fs::{self, *};
use crate::mm::uaccess;
use crate::task::current;
use crate::uapi::fs::{
    ACCESS_MODE_MASK, AT_EACCESS, AT_EMPTY_PATH, AT_NO_AUTOMOUNT, AT_STATX_SYNC_TYPE,
    AT_SYMLINK_NOFOLLOW, F_OK, PATH_MAX, STATX_BASIC_STATS, STATX_MNT_ID, STATX_MNT_ID_UNIQUE,
    ST_VALID, S_IXUGO, UTIME_NOW, UTIME_OMIT, X_OK,
};
use super::{file, inode_at, lookup_at, path_arg, with_file};
use crate::syscall::R;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KStat {
    dev: u64,
    ino: u64,
    nlink: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    _pad0: u32,
    rdev: u64,
    size: i64,
    blksize: i64,
    blocks: i64,
    atime: i64,
    atime_ns: i64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
    _unused: [i64; 3],
}

fn put_stat(addr: u64, s: &Stat) -> KResult<()> {
    let (uid, gid) = if current().proc.in_init_userns() {
        (s.uid, s.gid)
    } else {
        let uns = current().proc.user_ns();
        (uns.from_kuid(s.uid), uns.from_kgid(s.gid))
    };
    let k = KStat {
        dev: s.dev,
        ino: s.ino,
        nlink: s.nlink as u64,
        mode: s.mode,
        uid,
        gid,
        _pad0: 0,
        rdev: s.rdev,
        size: s.size as i64,
        blksize: s.blksize as i64,
        blocks: s.blocks as i64,
        atime: s.atime.0,
        atime_ns: s.atime.1,
        mtime: s.mtime.0,
        mtime_ns: s.mtime.1,
        ctime: s.ctime.0,
        ctime_ns: s.ctime.1,
        _unused: [0; 3],
    };
    uaccess::write(addr, &k)
}

pub fn sys_fstat(fd: i32, buf: u64) -> R {
    with_file(fd, |f| {
        put_stat(buf, &f.inode.stat())?;
        Ok(0)
    })
}

pub fn sys_fstatat(dirfd: i32, path: u64, buf: u64, flags: u32) -> R {
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | AT_NO_AUTOMOUNT) != 0 {
        return Err(EINVAL);
    }
    let mut storage = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let p = uaccess::read_cstr_into(path, PATH_MAX, &mut storage)?;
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
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | AT_NO_AUTOMOUNT | AT_STATX_SYNC_TYPE) != 0 {
        return Err(EINVAL);
    }
    let mut storage = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let p = uaccess::read_cstr_into(path, PATH_MAX, &mut storage)?;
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
    // Report `STATX_MNT_ID_UNIQUE` if requested, else `STATX_MNT_ID`.
    let mnt_flag = if mask & STATX_MNT_ID_UNIQUE != 0 { STATX_MNT_ID_UNIQUE } else { STATX_MNT_ID };
    w32(&mut b, 0, STATX_BASIC_STATS | mnt_flag);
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
        w64(&mut b, o, t.0 as u64);
        w32(&mut b, o + 8, t.1 as u32);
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
        Some(s) => [
            magic,
            s.bsize,
            s.blocks,
            s.bfree,
            s.bfree,
            s.files,
            s.ffree,
            0,
            255,
            s.bsize,
            ST_VALID | s.read_only as u64,
            0,
            0,
            0,
            0,
        ],
        None => {
            let (total, free) = crate::mm::frame::stats();
            [
                magic,
                4096,
                total as u64,
                free as u64,
                free as u64,
                1 << 20,
                1 << 19,
                0,
                255,
                4096,
                ST_VALID,
                0,
                0,
                0,
                0,
            ]
        }
    };
    uaccess::write(buf, &v)?;
    Ok(0)
}

pub fn sys_statfs(path: u64, buf: u64) -> R {
    let p = path_arg(path)?;
    let (i, _) = fs::resolve(None, &p, true)?;
    statfs_for(&i, buf)
}

pub fn sys_fstatfs(fd: i32, buf: u64) -> R {
    let f = file(fd)?;
    statfs_for(&f.inode, buf)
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
    i.set_mode(mode)?;
    Ok(0)
}

pub fn sys_fchmod(fd: i32, mode: u32) -> R {
    let f = file(fd)?;
    let euid = current().proc.euid();
    if euid != 0 && f.inode.stat().uid != euid { return Err(EPERM) }
    f.inode.set_mode(mode)?;
    Ok(0)
}

pub fn sys_fchownat(dirfd: i32, path: u64, uid: u32, gid: u32, flags: u32) -> R {
    let p = path_arg(path)?;
    let i = inode_at(dirfd, &p, flags)?;
    if current().proc.euid() != 0 { return Err(EPERM) }
    i.set_owner(uid, gid)?;
    Ok(0)
}

pub fn sys_fchown(fd: i32, uid: u32, gid: u32) -> R {
    let f = file(fd)?;
    if current().proc.euid() != 0 { return Err(EPERM) }
    f.inode.set_owner(uid, gid)?;
    Ok(0)
}

pub fn sys_umask(m: u32) -> R {
    let fsc = current().fs.lock().clone();
    let mut g = fsc.lock();
    let old = g.umask;
    g.umask = m & 0o777;
    Ok(old as i64)
}

pub fn sys_faccessat(dirfd: i32, path: u64, mode: u32, flags: u32) -> R {
    if mode & !ACCESS_MODE_MASK != 0 { return Err(EINVAL) }
    if flags & !(AT_EACCESS | AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 { return Err(EINVAL) }
    let p = path_arg(path)?;
    let (i, _) = lookup_at(dirfd, &p, flags & (AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH))?;
    if mode == F_OK { return Ok(0) }
    let st = i.stat();
    let use_real = (flags & AT_EACCESS) == 0;
    let c = current().proc.creds();
    let uid = if use_real { c.uid } else { c.euid };
    if uid == 0 {
        if mode & X_OK != 0 && st.mode & S_IXUGO == 0 && st.mode & S_IFMT != S_IFDIR {
            return Err(EACCES);
        }
        return Ok(0);
    }
    let bits = current().proc.perm_bits(st.uid, st.gid, st.mode, use_real);
    if mode & bits != mode { return Err(EACCES) }
    Ok(0)
}

fn ts_arg(addr: u64, idx: usize) -> KResult<Option<(i64, i64)>> {
    let t: [i64; 2] = uaccess::read(addr + idx as u64 * 16)?;
    if t[1] == UTIME_OMIT { return Ok(None) }
    if t[1] == UTIME_NOW { return Ok(Some(now_pair())) }
    if t[1] < 0 || t[1] >= 1_000_000_000 { return Err(EINVAL) }
    Ok(Some((t[0], t[1])))
}

fn now_pair() -> (i64, i64) {
    let n = crate::time::realtime();
    ((n / 1_000_000_000) as i64, (n % 1_000_000_000) as i64)
}

pub fn sys_utimensat(dirfd: i32, path: u64, times: u64, flags: u32) -> R {
    let i = if path == 0 {
        file(dirfd)?.inode.clone()
    } else {
        let p = path_arg(path)?;
        lookup_at(dirfd, &p, flags)?.0
    };
    let (a, m) = if times == 0 {
        (Some(now_pair()), Some(now_pair()))
    } else {
        (ts_arg(times, 0)?, ts_arg(times, 1)?)
    };
    i.set_times(a, m)?;
    Ok(0)
}

pub fn sys_utimes(dirfd: i32, path: u64, tv: u64) -> R {
    let p = path_arg(path)?;
    let (i, _) = lookup_at(dirfd, &p, 0)?;
    if tv == 0 {
        i.set_times(Some(now_pair()), Some(now_pair()))?;
        return Ok(0);
    }
    let t: [i64; 4] = uaccess::read(tv)?;
    i.set_times(Some((t[0], t[1] * 1000)), Some((t[2], t[3] * 1000)))?;
    Ok(0)
}

pub fn sys_utime(path: u64, buf: u64) -> R {
    let p = path_arg(path)?;
    let (i, _) = fs::resolve(None, &p, true)?;
    if buf == 0 {
        i.set_times(Some(now_pair()), Some(now_pair()))?;
        return Ok(0);
    }
    let t: [i64; 2] = uaccess::read(buf)?;
    i.set_times(Some((t[0], 0)), Some((t[1], 0)))?;
    Ok(0)
}

pub fn sys_truncate(path: u64, len: i64) -> R {
    if len < 0 { return Err(EINVAL) }
    let p = path_arg(path)?;
    let (i, _) = fs::resolve(None, &p, true)?;
    if i.is_dir() { return Err(EISDIR) }
    i.truncate(len as u64)?;
    Ok(0)
}

pub fn sys_ftruncate(fd: i32, len: i64) -> R {
    if len < 0 { return Err(EINVAL) }
    let f = file(fd)?;
    if !f.writable() { return Err(EINVAL) }
    f.inode.truncate(len as u64)?;
    Ok(0)
}

pub fn sys_fallocate(fd: i32, mode: u32, off: i64, len: i64) -> R {
    let f = file(fd)?;
    if off < 0 || len <= 0 { return Err(EINVAL) }
    if mode != 0 { return Err(EOPNOTSUPP) }
    let end = (off + len) as u64;
    if end > f.inode.stat().size { f.inode.truncate(end)?; }
    Ok(0)
}
