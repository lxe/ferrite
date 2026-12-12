//! Linux x86-64 filesystem & file-descriptor UAPI constants.
//!
//! References:
//! - `<uapi/linux/fcntl.h>`, `<uapi/asm-generic/fcntl.h>`
//! - `<uapi/linux/fs.h>`, `<uapi/linux/stat.h>`, `<uapi/linux/limits.h>`
//! - `<uapi/linux/close_range.h>`, `<uapi/linux/memfd.h>`, `<uapi/linux/mount.h>`
//! - POSIX.1-2017 (`open(2)`, `fcntl(2)`, `stat(2)`, `unlink(2)`, `rename(2)`)
#![allow(dead_code)]

/// Maximum path length (`<uapi/linux/limits.h>`).
pub const PATH_MAX: usize = 4096;

/// Maximum symlink traversal depth (`include/linux/namei.h` `MAXSYMLINKS` = 40).
pub const MAXSYMLINKS: u32 = 40;

/// Maximum iovecs accepted by `readv`/`writev` (`<uapi/linux/uio.h>` `UIO_MAXIOV`).
pub const UIO_MAXIOV: usize = 1024;

/// Permission + special-mode bitmask (`S_ISUID | S_ISGID | S_ISVTX | 0o777`).
pub const ALLPERMS: u32 = 0o7777;
/// Sticky bit (`S_ISVTX`, `<uapi/linux/stat.h>`).
pub const S_ISVTX: u32 = 0o1000;
/// Execute permission bits across user/group/other.
pub const S_IXUGO: u32 = 0o111;

// ---- `*at(2)` flags (`<uapi/linux/fcntl.h>`) ----
pub const AT_SYMLINK_NOFOLLOW: u32 = 0x0100;
pub const AT_REMOVEDIR: u32 = 0x0200;
pub const AT_EACCESS: u32 = 0x0200;
pub const AT_SYMLINK_FOLLOW: u32 = 0x0400;
pub const AT_NO_AUTOMOUNT: u32 = 0x0800;
pub const AT_EMPTY_PATH: u32 = 0x1000;
pub const AT_STATX_SYNC_TYPE: u32 = 0x6000;

// ---- `open(2)` / `fcntl(2)` status flags (`<uapi/asm-generic/fcntl.h>`) ----
pub const O_ASYNC: u32 = 0o00020000;
pub const O_DIRECT: u32 = 0o00040000;
pub const O_LARGEFILE: u32 = 0o00100000;
pub const O_NOATIME: u32 = 0o01000000;
/// `O_TMPFILE` high bit (`__O_TMPFILE = 0o20000000`, combined with `O_DIRECTORY`).
pub const O_TMPFILE_BIT: u32 = 0o20000000;
/// Flags modifiable via `fcntl(F_SETFL)` (Linux `SETFL_MASK` subset).
pub const SETFL_MASK: u32 =
    crate::fs::O_APPEND | crate::fs::O_NONBLOCK | O_ASYNC | O_DIRECT | O_NOATIME;

// ---- `preadv2` / `pwritev2` flags (`<uapi/linux/fs.h>`) ----
pub const RWF_APPEND: u32 = 0x10;
pub const RWF_NOAPPEND: u32 = 0x20;

// ---- `lseek(2)` whence (`<uapi/linux/fs.h>`) ----
pub const SEEK_SET: u32 = 0;
pub const SEEK_CUR: u32 = 1;
pub const SEEK_END: u32 = 2;
pub const SEEK_DATA: u32 = 3;
pub const SEEK_HOLE: u32 = 4;

// ---- `fcntl(2)` commands (`<uapi/linux/fcntl.h>`) ----
pub const F_DUPFD: u32 = 0;
pub const F_GETFD: u32 = 1;
pub const F_SETFD: u32 = 2;
pub const F_GETFL: u32 = 3;
pub const F_SETFL: u32 = 4;
pub const F_GETLK: u32 = 5;
pub const F_SETLK: u32 = 6;
pub const F_SETLKW: u32 = 7;
pub const F_SETOWN: u32 = 8;
pub const F_GETOWN: u32 = 9;
pub const F_OFD_GETLK: u32 = 36;
pub const F_OFD_SETLK: u32 = 37;
pub const F_OFD_SETLKW: u32 = 38;
pub const F_DUPFD_CLOEXEC: u32 = 1030;
pub const F_SETPIPE_SZ: u32 = 1031;
pub const F_GETPIPE_SZ: u32 = 1032;
pub const F_ADD_SEALS: u32 = 1033;
pub const F_GET_SEALS: u32 = 1034;

pub const FD_CLOEXEC: u64 = 1;

// ---- `close_range(2)` flags (`<uapi/linux/close_range.h>`) ----
pub const CLOSE_RANGE_UNSHARE: u32 = 1 << 1;
pub const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;
pub const CLOSE_RANGE_VALID: u32 = CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC;

// ---- `renameat2(2)` flags (`<uapi/linux/fs.h>`) ----
pub const RENAME_NOREPLACE: u32 = 1 << 0;
pub const RENAME_EXCHANGE: u32 = 1 << 1;
pub const RENAME_VALID: u32 = RENAME_NOREPLACE | RENAME_EXCHANGE;

// ---- `statx(2)` mask flags (`<uapi/linux/stat.h>`) ----
pub const STATX_BASIC_STATS: u32 = 0x07ff;
pub const STATX_MNT_ID: u32 = 0x1000;
pub const STATX_MNT_ID_UNIQUE: u32 = 0x4000;

/// `statfs.f_flags` valid bit (`ST_VALID`, `<linux/statfs.h>`).
pub const ST_VALID: u64 = 0x20;

// ---- `utimensat(2)` sentinel tv_nsec values (`<uapi/linux/stat.h>`) ----
pub const UTIME_NOW: i64 = (1 << 30) - 1;
pub const UTIME_OMIT: i64 = (1 << 30) - 2;

// ---- `memfd_create(2)` flags (`<uapi/linux/memfd.h>`) ----
pub const MFD_CLOEXEC: u32 = 0x0001;
pub const MFD_HUGETLB: u32 = 0x0004;
pub const MFD_KNOWN_BASE: u32 = 0x001f;
pub const MFD_HUGE_MASK: u32 = 0x3f << 26;
pub const MFD_NAME_MAX: usize = 249;

// ---- `mount(2)` flags (`<uapi/linux/mount.h>`) ----
pub const MS_BIND: u64 = 0x1000;

// ---- `faccessat(2)` mode bits (`POSIX.1-2017 access(2)`) ----
pub const F_OK: u32 = 0;
pub const X_OK: u32 = 1;
pub const W_OK: u32 = 2;
pub const R_OK: u32 = 4;
pub const ACCESS_MODE_MASK: u32 = R_OK | W_OK | X_OK;

/// Controlling tty character device number `(major=4, minor=64)` (`/dev/ttyS0`).
pub const DEV_TTYS0_RDEV: u64 = (4 << 8) | 64;
