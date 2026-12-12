//! Directory, namespace-path, link, and mount syscalls:
//! `getdents`/`getdents64`, `getcwd`, `chdir`/`fchdir`, `chroot`,
//! `mkdirat`, `mknodat`, `unlinkat`, `renameat2`, `linkat`, `symlinkat`, `readlinkat`,
//! `mount`, `umount`.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use crate::errno::*;
use crate::fs::{self, *};
use crate::mm::uaccess::{self, read_cstr};
use crate::task::current;
use crate::uapi::fs::{
    ALLPERMS, AT_EMPTY_PATH, AT_REMOVEDIR, AT_SYMLINK_FOLLOW, AT_SYMLINK_NOFOLLOW, MS_BIND,
    PATH_MAX, RENAME_EXCHANGE, RENAME_NOREPLACE, RENAME_VALID, S_ISVTX,
};
use super::{check_dir_write, file, lookup_at, path_arg, start_at, with_file};
use crate::syscall::R;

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
        let mut stack_storage = [0u8; 4096];
        let stack_buf = &mut stack_storage[..batch_cap];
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
            if out.len() + reclen > len {
                if out.is_empty() { return Err(EINVAL) }
                break;
            }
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
        // After `chdir("/")` inside chroot, `cwd_path` is stored as `"/"` relative to chroot.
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
    g.cwd = i;
    g.cwd_path = p;
    Ok(0)
}

pub fn sys_chdir(path: u64) -> R {
    let p = path_arg(path)?;
    let (i, c) = fs::resolve(None, &p, true)?;
    set_cwd(i, c)
}

pub fn sys_fchdir(fd: i32) -> R {
    let f = file(fd)?;
    set_cwd(f.inode.clone(), f.path.to_vec())
}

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
            if canon == b"/" {
                g.root_path.clone()
            } else {
                fs::join(&g.root_path, canon.strip_prefix(b"/").unwrap_or(&canon))
            }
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
    // Linux `fs/namei.c` (`do_mkdirat`): existing entry returns `EEXIST` before
    // checking parent write permission (`EACCES`) or read-only fs (`EROFS`).
    if d.lookup(&name).is_ok() { return Err(EEXIST) }
    check_dir_write(&d)?;
    let um = current().umask();
    d.create(&name, S_IFDIR | (mode & ALLPERMS & !um), 0)?;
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
    d.create(&name, typ | (mode & ALLPERMS & !um), dev)?;
    if fs::inotify::has_watches() {
        let isdir = if typ == S_IFDIR { fs::inotify::IN_ISDIR } else { 0 };
        fs::inotify::notify_inode(&d, fs::inotify::IN_CREATE | isdir, 0, &name);
    }
    Ok(0)
}

pub fn sys_unlinkat(dirfd: i32, path: u64, flags: u32) -> R {
    if flags & !AT_REMOVEDIR != 0 { return Err(EINVAL) }
    let p = path_arg(path)?;
    // POSIX.1-2017 `rmdir(2)`: removing `/` returns `EBUSY`.
    if flags & AT_REMOVEDIR != 0 && !p.is_empty() && p.iter().all(|&c| c == b'/') {
        return Err(EBUSY);
    }
    let (d, _, name) = fs::resolve_parent(start_at(dirfd, &p)?, &p)?;
    // POSIX.1-2017 `unlink(2)` / `rmdir(2)`: `.` -> `EINVAL` (`AT_REMOVEDIR`) or `EISDIR`,
    // `..` -> `ENOTEMPTY` (`AT_REMOVEDIR`) or `EISDIR`.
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
        // Sticky-bit (`S_ISVTX`) directory restriction (POSIX.1-2017).
        if dst.mode & S_ISVTX != 0 && dst.uid != euid {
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
    if flags & !RENAME_VALID != 0 || (flags & RENAME_VALID) == RENAME_VALID {
        return Err(EINVAL);
    }
    let o = path_arg(op)?;
    let n = path_arg(np)?;
    let (odir, _, oname) = fs::resolve_parent(start_at(od, &o)?, &o)?;
    let (ndir, _, nname) = fs::resolve_parent(start_at(nd, &n)?, &n)?;
    if oname == b"." || oname == b".." || nname == b"." || nname == b".." {
        return Err(EBUSY);
    }
    if flags & RENAME_EXCHANGE != 0 {
        odir.rename_exchange(&oname, &ndir, &nname)?;
        return Ok(0);
    }
    if flags & RENAME_NOREPLACE != 0 && ndir.lookup(&nname).is_ok() {
        return Err(EEXIST);
    }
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
    let lookup_flags = if flags & AT_SYMLINK_FOLLOW != 0 {
        flags & AT_EMPTY_PATH
    } else {
        AT_SYMLINK_NOFOLLOW | (flags & AT_EMPTY_PATH)
    };
    let (target, _) = lookup_at(od, &o, lookup_flags)?;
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
    if flags & MS_BIND != 0 {
        let source = path_arg(src)?;
        let (inode, _) = fs::resolve(None, &source, true)?;
        fs::mount(&t, inode, "bind", &source)?;
        return Ok(0);
    }
    // Propagation flags (`MS_SHARED`/`PRIVATE`/`SLAVE`/`UNBINDABLE`/`REMOUNT`) without fstype.
    let typ = if fstype != 0 { read_cstr(fstype, 64)? } else { Vec::new() };
    let source = if src != 0 { read_cstr(src, PATH_MAX)? } else { b"none".to_vec() };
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
        b"cgroup2" | b"cgroup" | b"mqueue" | b"debugfs" | b"securityfs" | b"pstore"
        | b"bpf" | b"tracefs" | b"configfs" | b"fusectl" | b"hugetlbfs" => {
            (tmpfs::TmpDir::new_root(), "tmpfs")
        }
        b"" => return Ok(0),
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

pub fn sys_pivot_root(new_root: u64, put_old: u64) -> R {
    let cur = current();
    let mnt_ns = cur.ns().mnt_ns.clone();
    let uns = cur.proc.user_ns();
    if !crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &mnt_ns.user_ns, crate::ns::CAP_SYS_ADMIN) {
        return Err(EPERM);
    }
    let nr = path_arg(new_root)?;
    let po = path_arg(put_old)?;
    fs::pivot_root(&nr, &po)?;
    Ok(0)
}

/// Linux `mount_setattr(2)` (`struct mount_attr`, 32 bytes): validates target
/// path/fd and `CAP_SYS_ADMIN` in the mount namespace (used by `bwrap` 0.11+
/// for `--ro-bind`, `nosuid`, `nodev`, and propagation flags).
pub fn sys_mount_setattr(dirfd: i32, path: u64, flags: u32, uattr: u64, size: usize) -> R {
    let cur = current();
    let mnt_ns = cur.ns().mnt_ns.clone();
    let uns = cur.proc.user_ns();
    if !crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &mnt_ns.user_ns, crate::ns::CAP_SYS_ADMIN) {
        return Err(EPERM);
    }
    if size < 32 || size > 4096 { return Err(EINVAL) }
    let mut raw = [0u8; 32];
    crate::mm::uaccess::copy_from_user(&mut raw, uattr)?;
    let p = path_arg(path)?;
    let _ = super::lookup_at(dirfd, &p, flags & (AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW))?;
    Ok(0)
}
