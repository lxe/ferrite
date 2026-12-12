//! File and filesystem syscalls, split by responsibility:
//! - [`io`]: read/write, pread/pwrite, readv/writev, lseek, sendfile, copy_file_range
//! - [`open`]: openat, close, close_range, dup/dup3, pipe2, memfd_create
//! - [`fd`]: fcntl, flock, ioctl
//! - [`stat`]: stat/fstatat/statx/statfs, chmod/chown/umask, access, utimens, truncate/fallocate
//! - [`dir`]: getdents, getcwd/chdir/chroot, mkdir/mknod/unlink/rename/link/symlink/readlink, mount/umount

mod dir;
mod fd;
mod io;
mod open;
mod stat;

use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::errno::*;
use crate::fs::{self, *};
use crate::mm::uaccess::read_cstr;
use crate::task::current;
use crate::uapi::fs::PATH_MAX;
pub use crate::uapi::fs::{AT_EMPTY_PATH, AT_REMOVEDIR, AT_SYMLINK_NOFOLLOW};

pub use dir::{
    set_devtmpfs, sys_chdir, sys_chroot, sys_fchdir, sys_getcwd, sys_getdents, sys_linkat,
    sys_mkdirat, sys_mknodat, sys_mount, sys_readlinkat, sys_renameat2, sys_symlinkat,
    sys_umount, sys_unlinkat,
};
pub use fd::{sys_fcntl, sys_flock, sys_ioctl};
pub use io::{
    sys_copy_file_range, sys_lseek, sys_pread, sys_pwrite, sys_read, sys_readv, sys_sendfile,
    sys_write, sys_writev,
};
pub use open::{
    sys_close, sys_close_range, sys_dup, sys_dup3, sys_memfd_create, sys_openat, sys_pipe2,
};
pub use stat::{
    sys_faccessat, sys_fallocate, sys_fchmod, sys_fchmodat, sys_fchmodat2, sys_fchown,
    sys_fchownat, sys_fstat, sys_fstatat, sys_fstatfs, sys_ftruncate, sys_statfs, sys_statx,
    sys_truncate, sys_umask, sys_utime, sys_utimensat, sys_utimes,
};

pub fn file(fd: i32) -> KResult<Arc<File>> {
    current().fdt().read().get(fd)
}

/// Borrow `&File` without locking or refcounting when the task's FdTable is
/// unshared (Linux `__fget_light`); uses zero-bounce per-CPU read lock for `CLONE_FILES`.
#[inline(always)]
pub(super) fn with_file<T>(fd: i32, f: impl FnOnce(&File) -> KResult<T>) -> KResult<T> {
    let cur = current();
    if !cur.files_shared.load(core::sync::atomic::Ordering::Acquire) {
        // SAFETY: `files_shared == false` means no sibling thread shares this `FdTable`,
        // so the current task has exclusive access without acquiring the lock.
        let tbl = unsafe { &*cur.fdt().data_ptr() };
        return f(tbl.get_ref(fd)?);
    }
    let arc = cur.fdt().read().get(fd)?;
    f(&arc)
}

pub(self) fn path_arg(p: u64) -> KResult<Vec<u8>> {
    read_cstr(p, PATH_MAX)
}

/// Lookup base directory for `*at(2)` syscalls (`POSIX.1-2017 openat(2)`).
pub fn start_at(dirfd: i32, path: &[u8]) -> KResult<Option<Start>> {
    if dirfd == AT_FDCWD || path.first() == Some(&b'/') {
        return Ok(None);
    }
    let f = file(dirfd)?;
    if !f.inode.is_dir() {
        return Err(ENOTDIR);
    }
    Ok(Some(Start { inode: f.inode.clone(), path: f.path.to_vec() }))
}

/// Like `lookup_at` without allocating the canonical path.
pub(self) fn inode_at(dirfd: i32, path: &[u8], flags: u32) -> KResult<Arc<dyn Inode>> {
    if path.is_empty() || (dirfd != AT_FDCWD && path.first() != Some(&b'/')) {
        return Ok(lookup_at(dirfd, path, flags)?.0);
    }
    fs::resolve_inode(None, path, flags & AT_SYMLINK_NOFOLLOW == 0)
}

/// Resolve `(dirfd, path)` honoring `AT_EMPTY_PATH` and `AT_SYMLINK_NOFOLLOW`.
pub(self) fn lookup_at(dirfd: i32, path: &[u8], flags: u32) -> KResult<(Arc<dyn Inode>, Vec<u8>)> {
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Err(ENOENT);
        }
        if dirfd == AT_FDCWD {
            return Ok(current().cwd());
        }
        let f = file(dirfd)?;
        return Ok((f.inode.clone(), f.path.to_vec()));
    }
    let start = start_at(dirfd, path)?;
    fs::resolve(start, path, flags & AT_SYMLINK_NOFOLLOW == 0)
}

/// Check directory write+search (`W_OK | X_OK` = bits `0b11`) permission for mutations.
pub(self) fn check_dir_write(dir: &Arc<dyn Inode>) -> KResult<()> {
    if current().proc.keuid() == 0 {
        return Ok(());
    }
    let st = dir.stat();
    let bits = current().proc.perm_bits(st.uid, st.gid, st.mode, false);
    if bits & 3 != 3 {
        return Err(EACCES);
    }
    Ok(())
}
