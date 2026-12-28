//! VFS core: inode trait, open files, fd tables, path resolution, mounts.
pub mod tmpfs;
pub mod crc32;
pub mod cpio;
pub mod dev;
pub mod ext4;
pub mod jbd2;
pub mod fat32;
pub mod pipe;
pub mod proc;
pub mod locks;
pub mod inotify;
pub mod fuse;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use crate::errno::*;
use crate::mm::uaccess;
use crate::sync::{SleepMutex, SleepMutexGuard};
use crate::task::wait::WaitQueue;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFSOCK: u32 = 0o140000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFIFO: u32 = 0o010000;

pub const O_ACCMODE: u32 = 3;
pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 0o100;
pub const O_EXCL: u32 = 0o200;
pub const O_NOCTTY: u32 = 0o400;
pub const O_TRUNC: u32 = 0o1000;
pub const O_APPEND: u32 = 0o2000;
pub const O_NONBLOCK: u32 = 0o4000;
pub const O_DIRECTORY: u32 = 0o200000;
pub const O_NOFOLLOW: u32 = 0o400000;
pub const O_CLOEXEC: u32 = 0o2000000;
pub const O_PATH: u32 = 0o10000000;

pub const POLLIN: u32 = 0x1;
pub const POLLPRI: u32 = 0x2;
pub const POLLOUT: u32 = 0x4;
pub const POLLERR: u32 = 0x8;
pub const POLLHUP: u32 = 0x10;
pub const POLLNVAL: u32 = 0x20;
pub const POLLRDNORM: u32 = 0x40;
pub const POLLWRNORM: u32 = 0x100;

#[derive(Clone, Copy, Default, Debug)]
pub struct Stat {
    pub dev: u64, pub ino: u64, pub mode: u32, pub nlink: u32, pub uid: u32, pub gid: u32,
    pub rdev: u64, pub size: u64, pub blksize: u32, pub blocks: u64,
    pub atime: (i64, i64), pub mtime: (i64, i64), pub ctime: (i64, i64),
}

/// Destination buffer for reads: kernel memory or a user address.
pub enum IoBuf<'a> { K(&'a mut [u8]), U(u64, usize) }
/// Source buffer for writes.
pub enum IoSrc<'a> { K(&'a [u8]), U(u64, usize) }

impl IoBuf<'_> {
    #[inline] pub fn len(&self) -> usize { match self { IoBuf::K(b) => b.len(), IoBuf::U(_, l) => *l } }
    /// Copy `src` into the buffer at offset `off`.
    #[inline]
    pub fn put(&mut self, off: usize, src: &[u8]) -> KResult<()> {
        match self {
            IoBuf::K(b) => { b[off..off + src.len()].copy_from_slice(src); Ok(()) }
            IoBuf::U(a, _) => uaccess::copy_to_user(*a + off as u64, src),
        }
    }
    #[inline]
    pub fn put_partial(&mut self, off: usize, src: &[u8]) -> KResult<usize> {
        match self {
            IoBuf::K(b) => { b[off..off + src.len()].copy_from_slice(src); Ok(src.len()) }
            IoBuf::U(a, _) => uaccess::copy_to_user_partial(*a + off as u64, src),
        }
    }
    /// Copy `src` into the buffer at `off` without invoking demand-paging (`false` on fault).
    #[inline]
    pub fn put_nofault(&mut self, off: usize, src: &[u8]) -> bool {
        match self {
            IoBuf::K(b) => { b[off..off + src.len()].copy_from_slice(src); true }
            IoBuf::U(a, _) => uaccess::copy_to_user_nofault(*a + off as u64, src),
        }
    }
    /// Copy scatter `runs` (summing to `total` bytes) into the buffer at `off` under
    /// a single `stac`/`clac` without invoking demand-paging (returns `false` on fault).
    #[inline]
    pub fn put_runs_nofault(&mut self, off: usize, runs: &[uaccess::CopyRun], total: usize) -> bool {
        match self {
            IoBuf::K(b) => {
                let mut pos = off;
                for r in runs {
                    let s = unsafe { core::slice::from_raw_parts(r.src, r.len) };
                    b[pos..pos + r.len].copy_from_slice(s);
                    pos += r.len;
                }
                true
            }
            IoBuf::U(a, _) => uaccess::copy_runs_to_user_nofault(*a + off as u64, runs, total),
        }
    }
}
impl IoSrc<'_> {
    #[inline] pub fn len(&self) -> usize { match self { IoSrc::K(b) => b.len(), IoSrc::U(_, l) => *l } }
    #[inline]
    pub fn get(&self, off: usize, dst: &mut [u8]) -> KResult<()> {
        match self {
            IoSrc::K(b) => { dst.copy_from_slice(&b[off..off + dst.len()]); Ok(()) }
            IoSrc::U(a, _) => uaccess::copy_from_user(dst, *a + off as u64),
        }
    }
    #[inline]
    pub fn get_partial(&self, off: usize, dst: &mut [u8]) -> KResult<usize> {
        match self {
            IoSrc::K(b) => { dst.copy_from_slice(&b[off..off + dst.len()]); Ok(dst.len()) }
            IoSrc::U(a, _) => uaccess::copy_from_user_partial(dst, *a + off as u64),
        }
    }
    /// Copy from the source buffer at `off` without invoking demand-paging (`false` on fault).
    #[inline]
    pub fn get_nofault(&self, off: usize, dst: &mut [u8]) -> bool {
        match self {
            IoSrc::K(b) => { dst.copy_from_slice(&b[off..off + dst.len()]); true }
            IoSrc::U(a, _) => uaccess::copy_from_user_nofault(dst, *a + off as u64),
        }
    }
}

pub struct DirEntry { pub ino: u64, pub typ: u8, pub name: Vec<u8> }

pub const DT_UNKNOWN: u8 = 0;
pub const DT_FIFO: u8 = 1;
pub const DT_CHR: u8 = 2;
pub const DT_DIR: u8 = 4;
pub const DT_BLK: u8 = 6;
pub const DT_REG: u8 = 8;
pub const DT_LNK: u8 = 10;
pub const DT_SOCK: u8 = 12;
pub fn dt_of(mode: u32) -> u8 {
    match mode & S_IFMT {
        S_IFDIR => DT_DIR, S_IFREG => DT_REG, S_IFLNK => DT_LNK, S_IFCHR => DT_CHR,
        S_IFBLK => DT_BLK, S_IFIFO => DT_FIFO, S_IFSOCK => DT_SOCK, _ => DT_UNKNOWN,
    }
}

/// Everything in the filesystem namespace and everything an fd can point at.
#[allow(unused_variables)]
pub trait Inode: Send + Sync + Any {
    fn stat(&self) -> Stat;
    fn mode(&self) -> u32 { self.stat().mode }
    /// File type bits (S_IFMT); never changes over an inode's life.
    fn kind(&self) -> u32 { self.mode() & S_IFMT }
    fn is_dir(&self) -> bool { self.kind() == S_IFDIR }

    fn read_at(&self, off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        if self.is_dir() { Err(EISDIR) } else { Err(EINVAL) }
    }
    fn write_at(&self, off: u64, src: &IoSrc, file: Option<&File>) -> KResult<usize> { Err(EINVAL) }
    fn truncate(&self, len: u64) -> KResult<()> { Err(EINVAL) }
    fn seekable(&self) -> bool { true }
    /// Page frame backing file page `idx` (with a reference taken), for mmap.
    fn get_page(&self, idx: u64) -> KResult<usize> { Err(ENODEV) }
    /// Non-blocking, non-allocating batch lookup of already-cached RAM page frames
    /// for file pages `[start_idx .. start_idx + out.len()]`.
    /// Only populates `out` if `start_idx + req_off` is currently resident in cache;
    /// otherwise returns `0` without taking any frame references. For each cached
    /// slot `i`, takes a frame reference (`frame::get`) and writes `out[i] = pfn`,
    /// leaving uncached/out-of-bounds slots as `0`. Must NOT sleep or acquire `Mm`.
    fn get_cached_pages(&self, _start_idx: u64, _req_off: usize, _out: &mut [usize]) -> usize { 0 }
    /// Flush dirty `MAP_SHARED` page-cache pages `(page_idx, pfn)` back to storage.
    /// No-op for RAM-backed filesystems (`tmpfs`, devices).
    fn writeback_pages(&self, _pages: &[(u64, usize)]) -> KResult<()> { Ok(()) }
    /// Direct MMIO physical address + write-combining flag for device `mmap`
    /// (e.g. `/dev/fb0` or PCI BARs). Returns `None` for normal RAM-backed files.
    fn mmio_page(&self, _idx: u64) -> Option<(u64, bool)> { None }
    /// Extra PTE cacheability bits (`0` = WB, `PWT` = WC, `PCD|PWT` = UC) for
    /// RAM-backed `get_page` mappings (e.g. GPU coherent/WC system-memory BOs).
    fn page_cache(&self, _idx: u64) -> u64 { 0 }
    /// Character devices that track their mappings (ALSA PCM): the object a
    /// new mapping of `len` bytes at `off` should hold instead of this
    /// inode; it serves `get_page` and is dropped with the last VMA piece.
    /// `None` maps this inode itself.
    fn mmap_object(&self, _off: u64, _len: u64, _prot: u32) -> Option<KResult<Arc<dyn Inode>>> { None }

    // directories
    fn lookup(&self, name: &[u8]) -> KResult<Arc<dyn Inode>> { Err(ENOTDIR) }
    fn create(&self, name: &[u8], mode: u32, rdev: u64) -> KResult<Arc<dyn Inode>> { Err(ENOTDIR) }
    fn link(&self, name: &[u8], target: &Arc<dyn Inode>) -> KResult<()> { Err(EPERM) }
    fn unlink(&self, name: &[u8], dir: bool) -> KResult<()> { Err(ENOTDIR) }
    fn rename(&self, old: &[u8], newdir: &Arc<dyn Inode>, new: &[u8]) -> KResult<()> { Err(EXDEV) }
    fn rename_exchange(&self, old: &[u8], newdir: &Arc<dyn Inode>, new: &[u8]) -> KResult<()> { Err(EINVAL) }
    fn symlink(&self, name: &[u8], target: &[u8]) -> KResult<Arc<dyn Inode>> { Err(EPERM) }
    fn readlink(&self) -> KResult<Vec<u8>> { Err(EINVAL) }
    /// Entry at cursor position `pos`; returns the entry and the next cursor.
    fn readdir(&self, pos: u64) -> KResult<Option<(DirEntry, u64)>> { Err(ENOTDIR) }
    /// Optional zero-allocation batched directory fill into `dst` (Linux dirent/dirent64 layout).
    /// Returns `Some(Ok((bytes_written, next_pos)))` or `Some(Err(e))` if supported.
    fn readdir_batch(&self, _pos: u64, _is64: bool, _dst: &mut [u8]) -> Option<KResult<(usize, u64)>> { None }
    fn parent(&self) -> Option<Arc<dyn Inode>> { None }

    fn set_mode(&self, mode: u32) -> KResult<()> { Ok(()) }
    fn set_owner(&self, uid: u32, gid: u32) -> KResult<()> { Ok(()) }
    fn set_times(&self, atime: Option<(i64, i64)>, mtime: Option<(i64, i64)>) -> KResult<()> { Ok(()) }
    /// Synchronize dirty data and metadata for this inode to durable storage (`fsync`/`fdatasync`).
    fn sync(&self) -> KResult<()> { Ok(()) }

    // files of special kinds
    fn ioctl(&self, file: &File, cmd: u32, arg: u64) -> KResult<i64> { Err(ENOTTY) }
    fn poll(&self, file: &File) -> u32 { POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM }
    fn wait_queue(&self) -> Option<&WaitQueue> { None }
    /// Called when an open file description is created / destroyed.
    fn on_open(&self, flags: u32) -> KResult<()> { Ok(()) }
    fn on_close(&self, flags: u32) {}
    /// Device nodes: produce the inode that actually serves opens.
    fn open_target(self: Arc<Self>) -> Option<KResult<Arc<dyn Inode>>> { None }
    fn as_any(&self) -> &dyn Any;
    fn fs_magic(&self) -> u64 { 0x01021994 }
    /// Block and inode counts for statfs; None reports RAM (tmpfs and friends).
    fn fs_stats(&self) -> Option<FsStats> { None }
}

pub struct FsStats { pub bsize: u64, pub blocks: u64, pub bfree: u64, pub files: u64, pub ffree: u64, pub read_only: bool }

static NEXT_INO: AtomicU64 = AtomicU64::new(2);
pub fn alloc_ino() -> u64 { NEXT_INO.fetch_add(1, Ordering::Relaxed) }

/// Small-buffer path storage: avoids heap allocation for paths <= 63 bytes.
#[derive(Clone)]
pub enum SmallPath {
    Inline { len: u8, buf: [u8; 63] },
    Heap(Vec<u8>),
}
impl SmallPath {
    #[inline]
    pub fn from_slice(s: &[u8]) -> Self {
        if s.len() <= 63 {
            let mut buf = [0u8; 63];
            buf[..s.len()].copy_from_slice(s);
            SmallPath::Inline { len: s.len() as u8, buf }
        } else {
            SmallPath::Heap(s.to_vec())
        }
    }
    #[inline]
    pub fn to_vec(&self) -> Vec<u8> {
        match self {
            SmallPath::Inline { len, buf } => buf[..*len as usize].to_vec(),
            SmallPath::Heap(v) => v.clone(),
        }
    }
}
impl From<Vec<u8>> for SmallPath {
    #[inline]
    fn from(v: Vec<u8>) -> Self {
        if v.is_empty() { SmallPath::Inline { len: 0, buf: [0; 63] } }
        else { SmallPath::Heap(v) }
    }
}
impl core::ops::Deref for SmallPath {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            SmallPath::Inline { len, buf } => &buf[..*len as usize],
            SmallPath::Heap(v) => v,
        }
    }
}

/// A file description's position: a sleeping lock for whoever reads or moves it, and a copy of its value, which
/// every holder leaves behind as it lets go. The copy is read without the lock (procfs `fdinfo`), so a reader
/// that holds the lock, such as a copy whose source is the `fdinfo` of its own destination, never waits for itself.
pub struct FilePos {
    lock: SleepMutex<u64>,
    snapshot: AtomicU64,
}
impl FilePos {
    const fn new() -> Self { Self { lock: SleepMutex::new(0), snapshot: AtomicU64::new(0) } }
    #[inline] pub fn lock(&self) -> PosGuard<'_> { PosGuard { pos: self.lock.lock(), snapshot: &self.snapshot } }
    /// The position as its last holder left it, without the lock.
    #[inline] pub fn get(&self) -> u64 { self.snapshot.load(Ordering::Acquire) }
}
pub struct PosGuard<'a> {
    pos: SleepMutexGuard<'a, u64>,
    snapshot: &'a AtomicU64,
}
impl core::ops::Deref for PosGuard<'_> {
    type Target = u64;
    fn deref(&self) -> &u64 { &self.pos }
}
impl core::ops::DerefMut for PosGuard<'_> {
    fn deref_mut(&mut self) -> &mut u64 { &mut self.pos }
}
impl Drop for PosGuard<'_> {
    /// Before the lock goes: every change is in the copy by the time anyone else can make another.
    fn drop(&mut self) { self.snapshot.store(*self.pos, Ordering::Release) }
}

/// An open file description.
pub struct File {
    pub inode: Arc<dyn Inode>,
    pub pos: FilePos,
    pub flags: AtomicU32,
    pub path: SmallPath,
    pub kind: u32,
    pub seekable: bool,
    pub(crate) no_pos: bool,
}

impl File {
    #[inline] pub fn inode_key(&self) -> usize { Arc::as_ptr(&self.inode) as *const u8 as usize }
    #[inline] pub fn file_id(&self) -> usize { self as *const File as usize }
    pub fn new(inode: Arc<dyn Inode>, flags: u32, path: impl Into<SmallPath>) -> KResult<Arc<File>> {
        inode.on_open(flags)?;
        let kind = inode.kind();
        let seekable = inode.seekable();
        let no_pos = kind == S_IFCHR || !seekable;
        Ok(Arc::new(File { inode, pos: FilePos::new(), flags: AtomicU32::new(flags & !O_CLOEXEC), path: path.into(), kind, seekable, no_pos }))
    }
    /// Fast path for `S_IFREG` opens where `kind` is already known and seekable.
    #[inline]
    pub fn new_reg(inode: Arc<dyn Inode>, flags: u32, path: SmallPath) -> KResult<Arc<File>> {
        if flags & O_PATH == 0 {
            inode.on_open(flags)?;
        }
        Ok(Arc::new(File { inode, pos: FilePos::new(), flags: AtomicU32::new(flags & !O_CLOEXEC), path, kind: S_IFREG, seekable: true, no_pos: false }))
    }
    #[inline] pub fn flags(&self) -> u32 { self.flags.load(Ordering::Relaxed) }
    // Access mode 3 (both bits set) opens a descriptor for ioctl only: neither readable nor writable.
    #[inline] pub fn readable(&self) -> bool { matches!(self.flags() & O_ACCMODE, O_RDONLY | O_RDWR) && self.flags() & O_PATH == 0 }
    #[inline] pub fn writable(&self) -> bool { matches!(self.flags() & O_ACCMODE, O_WRONLY | O_RDWR) && self.flags() & O_PATH == 0 }
    #[inline] pub fn nonblock(&self) -> bool { self.flags() & O_NONBLOCK != 0 }

    #[inline]
    pub fn read(&self, buf: &mut IoBuf) -> KResult<usize> {
        if !self.readable() { return Err(EBADF) }
        // character devices and non-seekables ignore the file position
        if self.no_pos { return self.inode.read_at(0, buf, Some(self)) }
        let mut pos = self.pos.lock();
        let n = self.inode.read_at(*pos, buf, Some(self))?;
        *pos += n as u64;
        Ok(n)
    }
    #[inline]
    pub fn write(&self, src: &IoSrc) -> KResult<usize> {
        if !self.writable() { return Err(EBADF) }
        if self.no_pos { return self.inode.write_at(0, src, Some(self)) }
        let mut pos = self.pos.lock();
        if self.flags() & O_APPEND != 0 { *pos = self.inode.stat().size; }
        let n = self.inode.write_at(*pos, src, Some(self))?;
        *pos += n as u64;
        if n > 0 && inotify::has_watches() {
            inotify::notify_inode(&self.inode, inotify::IN_MODIFY, 0, &[]);
        }
        Ok(n)
    }

    /// Copy up to `count` bytes from this file to `out`, a piece at a time (`sendfile`, `copy_file_range`).
    /// Each side reads or writes from the offset given for it, or else from its file's position, and moves on
    /// only by the bytes that reached `out`. The positions in use are held for the whole copy, two of them in
    /// one order whichever file is which; a file on both sides has one position, which ends after the bytes
    /// written, as on Linux. An error after some bytes were copied ends the copy, which returns their count.
    pub fn copy_to(&self, at: Option<&mut i64>, out: &File, to: Option<&mut i64>, count: usize) -> KResult<usize> {
        if !self.readable() || !out.writable() { return Err(EBADF) }
        if at.as_deref().is_some_and(|&o| o < 0) || to.as_deref().is_some_and(|&o| o < 0) { return Err(EINVAL) }
        let same = core::ptr::eq(self, out);
        let in_pos = at.is_none() && !self.no_pos;
        let out_pos = to.is_none() && !out.no_pos;
        let (gi, go) = match (in_pos, out_pos && !(same && in_pos)) {
            (true, true) if (self as *const File) < (out as *const File) => {
                let a = self.pos.lock();
                (Some(a), Some(out.pos.lock()))
            }
            (true, true) => {
                let b = out.pos.lock();
                (Some(self.pos.lock()), Some(b))
            }
            (true, false) => (Some(self.pos.lock()), None),
            (false, true) => (None, Some(out.pos.lock())),
            (false, false) => (None, None),
        };
        let mut icur = match (&at, &gi) { (Some(o), _) => **o as u64, (None, Some(g)) => **g, _ => 0 };
        let mut ocur = match (&to, &go) {
            (Some(o), _) => **o as u64,
            (None, Some(g)) => **g,
            _ if same && in_pos && out_pos => icur,
            _ => 0,
        };
        // A side with neither an offset nor a position (a pipe, a device) reads or writes at 0.
        let (in_fixed, out_fixed) = (at.is_none() && !in_pos, to.is_none() && !out_pos);
        let append = out_pos && out.flags() & O_APPEND != 0;
        let mut buf = alloc::vec![0u8; count.min(65536)];
        let mut total = 0usize;
        let mut err = None;
        while total < count {
            let want = (count - total).min(buf.len());
            let n = match self.inode.read_at(if in_fixed { 0 } else { icur }, &mut IoBuf::K(&mut buf[..want]), Some(self)) {
                Ok(n) => n,
                Err(e) => { err = Some(e); break }
            };
            if n == 0 { break }
            if append { ocur = out.inode.stat().size; }
            let w = match out.inode.write_at(if out_fixed { 0 } else { ocur }, &IoSrc::K(&buf[..n]), Some(out)) {
                Ok(w) => w,
                Err(e) => { err = Some(e); break }
            };
            if w > 0 && inotify::has_watches() {
                inotify::notify_inode(&out.inode, inotify::IN_MODIFY, 0, &[]);
            }
            total += w;
            ocur += w as u64;
            // One description on both sides in append mode has one position, now past the bytes just written:
            // the next read starts there, not at the bytes this copy appended.
            icur = if same && in_pos && append { ocur } else { icur + w as u64 };
            if w < n { break }
        }
        if let Some(mut g) = gi { *g = if go.is_none() && same && out_pos { ocur } else { icur }; }
        if let Some(mut g) = go { *g = ocur; }
        if let Some(o) = at { *o = icur as i64; }
        if let Some(o) = to { *o = ocur as i64; }
        match err {
            Some(e) if total == 0 => Err(e),
            _ => Ok(total),
        }
    }
}
impl Drop for File {
    fn drop(&mut self) {
        locks::release_file(self.file_id(), self.inode_key());
        if inotify::has_watches() {
            let ev = if self.writable() { inotify::IN_CLOSE_WRITE } else { inotify::IN_CLOSE_NOWRITE };
            inotify::notify_inode(&self.inode, ev, 0, &[]);
        }
        self.inode.on_close(self.flags());
    }
}

#[derive(Clone)]
pub struct FdEntry { pub file: Arc<File>, pub cloexec: bool }

pub struct FdTable {
    pub fds: Vec<Option<FdEntry>>,
    pub limit: usize,
    pub posix_owner: locks::TableOwner,
    /// The tasks using this table (Linux `files_struct.count`): 1 for a new table or a
    /// copy, one more per `clone(CLONE_FILES)`, one less per task that leaves it (exit,
    /// `unshare`, `execve`, `CLOSE_RANGE_UNSHARE`). Unlike the table's `Arc` count, it
    /// leaves out passing references such as a read of `/proc/<pid>/fd`.
    tasks: AtomicUsize,
}

/// A copy is a new table: it owns none of this one's record locks (Linux `dup_fd()`).
impl Clone for FdTable {
    fn clone(&self) -> Self {
        Self { fds: self.fds.clone(), limit: self.limit, posix_owner: locks::TableOwner::new(), tasks: AtomicUsize::new(1) }
    }
}

impl FdTable {
    pub fn new() -> Self {
        Self { fds: Vec::new(), limit: 1024, posix_owner: locks::TableOwner::new(), tasks: AtomicUsize::new(1) }
    }
    /// `clone()` that fails with ENOMEM instead of panicking when the copy cannot be allocated.
    pub fn try_clone(&self) -> KResult<Self> {
        let mut fds = Vec::new();
        fds.try_reserve_exact(self.fds.len()).map_err(|_| ENOMEM)?;
        fds.extend(self.fds.iter().cloned());
        Ok(Self { fds, limit: self.limit, posix_owner: locks::TableOwner::new(), tasks: AtomicUsize::new(1) })
    }
    /// Another task uses this table too.
    pub fn shared(&self) -> bool { self.tasks.load(Ordering::Acquire) > 1 }
    /// A task created by `clone(CLONE_FILES)` uses this table.
    pub fn attach(&self) { self.tasks.fetch_add(1, Ordering::AcqRel); }
    /// A task stops using this table. The last one to leave releases the record locks
    /// taken through it (Linux `put_files_struct()`), even while a passing reference such
    /// as a `/proc/<pid>/fd` read still holds the table.
    pub fn detach(&self) {
        if self.tasks.fetch_sub(1, Ordering::AcqRel) == 1 { self.posix_owner.release() }
    }
    pub fn get(&self, fd: i32) -> KResult<Arc<File>> {
        if fd < 0 { return Err(EBADF) }
        self.fds.get(fd as usize).and_then(|e| e.as_ref()).map(|e| e.file.clone()).ok_or(EBADF)
    }
    #[inline]
    pub fn get_ref(&self, fd: i32) -> KResult<&File> {
        if fd < 0 { return Err(EBADF) }
        self.fds.get(fd as usize).and_then(|e| e.as_ref()).map(|e| &*e.file).ok_or(EBADF)
    }
    pub fn alloc_from(&mut self, min: usize, file: Arc<File>, cloexec: bool) -> KResult<i32> {
        let mut i = min;
        while i < self.fds.len() && self.fds[i].is_some() { i += 1 }
        if i >= self.limit { return Err(EMFILE) }
        if i >= self.fds.len() { self.fds.resize(i + 1, None); }
        self.fds[i] = Some(FdEntry { file, cloexec });
        Ok(i as i32)
    }
    pub fn alloc(&mut self, file: Arc<File>, cloexec: bool) -> KResult<i32> { self.alloc_from(0, file, cloexec) }
    pub fn set(&mut self, fd: usize, file: Arc<File>, cloexec: bool) -> Option<FdEntry> {
        if fd >= self.fds.len() { self.fds.resize(fd + 1, None); }
        self.fds[fd].replace(FdEntry { file, cloexec })
    }
    pub fn close(&mut self, fd: i32) -> KResult<FdEntry> {
        if fd < 0 { return Err(EBADF) }
        self.fds.get_mut(fd as usize).and_then(|e| e.take()).ok_or(EBADF)
    }
    pub fn close_on_exec(&mut self) {
        for e in self.fds.iter_mut() { if e.as_ref().map(|x| x.cloexec).unwrap_or(false) { *e = None; } }
    }
}

// ---------------- namespace ----------------

#[derive(Clone)]
pub struct Mount {
    pub root: Arc<dyn Inode>,
    pub mountpoint: Arc<dyn Inode>,
    pub path: Vec<u8>,
    pub fstype: &'static str,
    pub source: Vec<u8>,
}
struct SyncMounts(core::cell::UnsafeCell<Vec<Mount>>);
unsafe impl Sync for SyncMounts {}
/// Per-CPU read-biased lock guarding BOTH `MOUNTS` and `tmpfs::TmpDir::entries`.
/// Concurrent path walks (`stat`/`open`) across N cores acquire `VFS_BRLOCK.read()`
/// once on their own CPU's L1 cache line with zero cross-CPU cache-line bouncing.
pub(super) static VFS_BRLOCK: crate::sync::BrLock = crate::sync::BrLock::new();
static MOUNTS: SyncMounts = SyncMounts(core::cell::UnsafeCell::new(Vec::new()));
static ROOT: crate::sync::Once<Arc<dyn Inode>> = crate::sync::Once::new();
static ROOT_INFO: crate::sync::SpinLock<(Vec<u8>, &'static str)> = crate::sync::SpinLock::new((Vec::new(), "rootfs"));

#[inline] pub fn root() -> Arc<dyn Inode> { ROOT.get().clone() }
pub fn set_root(r: Arc<dyn Inode>) { ROOT.set(r); }
pub fn set_root_mount_info(source: &[u8], fstype: &'static str) {
    let mut g = ROOT_INFO.lock();
    g.0 = source.to_vec();
    g.1 = fstype;
}

pub fn snapshot_init_mounts() -> Vec<Mount> {
    let _g = VFS_BRLOCK.read();
    unsafe { (&*MOUNTS.0.get()).clone() }
}

fn same(a: &Arc<dyn Inode>, b: &Arc<dyn Inode>) -> bool { Arc::as_ptr(a) as *const u8 == Arc::as_ptr(b) as *const u8 }

pub fn mount(path: &[u8], root: Arc<dyn Inode>, fstype: &'static str, source: &[u8]) -> KResult<()> {
    let (mp, canon) = resolve(None, path, true)?;
    if !mp.is_dir() && fstype != "bind" { return Err(ENOTDIR) }
    if same(&root, &mp) { return Ok(()) }
    if crate::arch::gdt::current_ptr() != 0 {
        let mnt_ns = crate::task::current().ns().mnt_ns.clone();
        if !mnt_ns.is_init {
            let mut m = mnt_ns.mounts.lock();
            m.push(Mount { root, mountpoint: mp, path: canon, fstype, source: source.to_vec() });
            return Ok(());
        }
    }
    let _g = VFS_BRLOCK.write();
    let m = unsafe { &mut *MOUNTS.0.get() };
    m.push(Mount { root, mountpoint: mp, path: canon, fstype, source: source.to_vec() });
    publish_mountpoints(m);
    Ok(())
}
pub fn umount(path: &[u8]) -> KResult<()> {
    let (target, canon) = resolve(None, path, true)?;
    let find_idx = |m: &[Mount]| -> Option<usize> {
        m.iter()
            .rposition(|x| x.path == canon)
            .or_else(|| m.iter().rposition(|x| same(&x.root, &target)))
    };
    if crate::arch::gdt::current_ptr() != 0 {
        let mnt_ns = crate::task::current().ns().mnt_ns.clone();
        if !mnt_ns.is_init {
            let removed = {
                let mut m = mnt_ns.mounts.lock();
                let i = find_idx(&m).ok_or(EINVAL)?;
                m.remove(i)
            };
            fuse::on_umount(&removed.root);
            drop(removed);
            return Ok(());
        }
    }
    let removed = {
        let _g = VFS_BRLOCK.write();
        let m = unsafe { &mut *MOUNTS.0.get() };
        let i = find_idx(m).ok_or(EINVAL)?;
        let r = m.remove(i);
        publish_mountpoints(m);
        r
    };
    fuse::on_umount(&removed.root);
    drop(removed);
    Ok(())
}

/// Linux `pivot_root(new_root, put_old)`: swap the calling mount namespace's root
/// to `new_root` and move the old root onto `put_old` (supporting both distinct
/// paths like `pivot_root("/tmp", "oldroot")` and Linux 3.19+ `pivot_root(".", ".")`).
pub fn pivot_root(new_root: &[u8], put_old: &[u8]) -> KResult<()> {
    let cur = crate::task::current();
    let mnt_ns = cur.ns().mnt_ns.clone();
    let (new_inode, new_canon) = resolve(None, new_root, true)?;
    let (old_mp, old_canon) = resolve(None, put_old, true)?;
    if !new_inode.is_dir() || !old_mp.is_dir() {
        return Err(ENOTDIR);
    }
    let cur_root = cur.root().0;
    let rebase = |p: &[u8]| -> Option<Vec<u8>> {
        if new_canon == b"/" {
            return Some(p.to_vec());
        }
        if p == new_canon.as_slice() {
            return Some(b"/".to_vec());
        }
        if p.starts_with(&new_canon) && p.get(new_canon.len()) == Some(&b'/') {
            return Some(p[new_canon.len()..].to_vec());
        }
        None
    };
    let old_rebased = if same(&new_inode, &old_mp) {
        b"/".to_vec()
    } else {
        rebase(&old_canon).unwrap_or(old_canon)
    };
    if !mnt_ns.is_init {
        let mut m = mnt_ns.mounts.lock();
        for ent in m.iter_mut() {
            if let Some(np) = rebase(&ent.path) {
                ent.path = np;
            }
        }
        // Only stack old_root onto old_mp when they differ from cur_root
        if !same(&cur_root, &old_mp) {
            m.push(Mount {
                root: cur_root.clone(),
                mountpoint: old_mp,
                path: old_rebased,
                fstype: "oldroot",
                source: b"oldroot".to_vec(),
            });
        }
    }
    let fsc = cur.fs.lock().clone();
    {
        let mut g = fsc.lock();
        if same(&g.cwd, &cur_root) || same(&g.cwd, &new_inode) {
            g.cwd = new_inode.clone();
            g.cwd_path = b"/".to_vec();
        }
        g.root = new_inode;
        g.root_path = b"/".to_vec();
        // Linux `current_chrooted()` is false after `pivot_root` because `new_root`
        // IS the mount namespace root; `bwrap` relies on this before calling a
        // second `unshare(CLONE_NEWUSER)`. Keep `cur.custom_vfs = true` so VFS walks
        // honor `g.root` and `mnt_ns`.
        g.chrooted.store(false, core::sync::atomic::Ordering::Release);
    }
    cur.custom_vfs.store(true, core::sync::atomic::Ordering::Release);
    Ok(())
}
pub fn mounts_text() -> Vec<u8> {
    if crate::arch::gdt::current_ptr() != 0 {
        let mnt_ns = crate::task::current().ns().mnt_ns.clone();
        if !mnt_ns.is_init {
            let m = mnt_ns.mounts.lock().clone();
            return format_mounts(&m);
        }
    }
    let m = snapshot_init_mounts();
    format_mounts(&m)
}
pub fn mounts_text_for(mnt_ns: &Arc<crate::ns::MountNs>) -> Vec<u8> {
    let m = if mnt_ns.is_init { snapshot_init_mounts() } else { mnt_ns.mounts.lock().clone() };
    format_mounts(&m)
}
fn format_mounts(mounts: &[Mount]) -> Vec<u8> {
    let mut s = Vec::new();
    {
        let ri = ROOT_INFO.lock();
        if ri.0.is_empty() {
            s.extend_from_slice(b"rootfs / rootfs rw 0 0\n");
        } else {
            s.extend_from_slice(&ri.0);
            s.extend_from_slice(b" / ");
            s.extend_from_slice(ri.1.as_bytes());
            s.extend_from_slice(b" rw 0 0\n");
        }
    }
    for m in mounts.iter() {
        s.extend_from_slice(&m.source); s.push(b' ');
        s.extend_from_slice(&m.path); s.push(b' ');
        s.extend_from_slice(m.fstype.as_bytes());
        s.extend_from_slice(b" rw 0 0\n");
    }
    s
}
/// Addresses of every mountpoint inode, readable without the mount lock:
/// most lookups hit no mountpoint and skip MOUNTS entirely.
static MP_SET: [core::sync::atomic::AtomicUsize; 64] = [const { core::sync::atomic::AtomicUsize::new(0) }; 64];
static MP_COUNT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
fn publish_mountpoints(m: &[Mount]) {
    use core::sync::atomic::Ordering::Release;
    let n = m.len().min(MP_SET.len());
    for (i, slot) in MP_SET.iter().enumerate() {
        let v = if m.len() > MP_SET.len() { usize::MAX } else { m.get(i).map(|x| Arc::as_ptr(&x.mountpoint) as *const u8 as usize).unwrap_or(0) };
        slot.store(v, Release);
    }
    MP_COUNT.store(if m.len() > MP_SET.len() { usize::MAX } else { n }, Release);
}
#[inline]
pub(super) fn is_mountpoint_ptr(me: usize) -> bool {
    use core::sync::atomic::Ordering::Acquire;
    let n = MP_COUNT.load(Acquire);
    if n == 0 { return false }
    if n > MP_SET.len() { return true }
    for slot in &MP_SET[..n] {
        if slot.load(Acquire) == me { return true }
    }
    false
}
/// Zero-copy, zero-Arc-bump mountpoint lookup while caller holds `VFS_BRLOCK.read()`.
#[inline]
pub(super) unsafe fn mounted_on_ref<'a>(i: &Arc<dyn Inode>) -> Option<&'a Arc<dyn Inode>> {
    if !is_mountpoint_ptr(Arc::as_ptr(i) as *const u8 as usize) { return None }
    let mounts = unsafe { &*MOUNTS.0.get() };
    mounts.iter().rev().find(|m| same(&m.mountpoint, i)).map(|m| &m.root)
}
#[inline]
pub(super) fn mounted_on(i: &Arc<dyn Inode>) -> Option<Arc<dyn Inode>> {
    if !is_mountpoint_ptr(Arc::as_ptr(i) as *const u8 as usize) { return None }
    let _g = VFS_BRLOCK.read();
    unsafe { mounted_on_ref(i).cloned() }
}
fn mountpoint_of(root: &Arc<dyn Inode>) -> Option<Arc<dyn Inode>> {
    let _g = VFS_BRLOCK.read();
    let mounts = unsafe { &*MOUNTS.0.get() };
    mounts.iter().rev().find(|m| same(&m.root, root)).map(|m| m.mountpoint.clone())
}

/// Starting directory for a lookup: `dirfd` relative or cwd.
pub struct Start { pub inode: Arc<dyn Inode>, pub path: Vec<u8> }

pub const AT_FDCWD: i32 = -100;

#[inline(always)]
fn cur_has_custom_vfs() -> bool {
    crate::arch::gdt::current_ptr() != 0 && crate::task::current().has_custom_vfs()
}

fn mounted_on_ns(mnt_ns: Option<&Arc<crate::ns::MountNs>>, i: &Arc<dyn Inode>) -> Option<Arc<dyn Inode>> {
    match mnt_ns {
        Some(ns) if !ns.is_init => {
            let m = ns.mounts.lock();
            m.iter().rev().find(|x| same(&x.mountpoint, i)).map(|x| x.root.clone())
        }
        _ => mounted_on(i),
    }
}

/// Follow stacked mounts (e.g. a private tmpfs mounted over an existing /tmp mount)
/// up to a bounded depth to avoid cycles.
fn follow_mounts_ns(mnt_ns: Option<&Arc<crate::ns::MountNs>>, mut i: Arc<dyn Inode>) -> Arc<dyn Inode> {
    for _ in 0..16 {
        match mounted_on_ns(mnt_ns, &i) {
            Some(r) if !same(&r, &i) => i = r,
            _ => break,
        }
    }
    i
}

fn mountpoint_of_ns(mnt_ns: Option<&Arc<crate::ns::MountNs>>, i: &Arc<dyn Inode>) -> Option<Arc<dyn Inode>> {
    match mnt_ns {
        Some(ns) if !ns.is_init => {
            let m = ns.mounts.lock();
            m.iter().rev().find(|x| same(&x.root, i)).map(|x| x.mountpoint.clone())
        }
        _ => mountpoint_of(i),
    }
}

/// Resolve flags for `openat2(2)` (`RESOLVE_*` from `<linux/openat2.h>`).
pub const RESOLVE_NO_XDEV: u64 = 0x01;
pub const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
pub const RESOLVE_NO_SYMLINKS: u64 = 0x04;
pub const RESOLVE_BENEATH: u64 = 0x08;
pub const RESOLVE_IN_ROOT: u64 = 0x10;
pub const RESOLVE_CACHED: u64 = 0x20;

/// Resolve `path` with optional `openat2` resolve flags and scoped root directory.
pub fn resolve_at_ex(
    start: Option<Start>,
    path: &[u8],
    follow: bool,
    root_override: Option<Arc<dyn Inode>>,
    resolve_flags: u64,
) -> KResult<(Arc<dyn Inode>, Vec<u8>)> {
    let _p = crate::prof::span(crate::prof::P::VfsResolve);
    resolve_depth_ex(start, path, follow, true, root_override, resolve_flags)
}

/// Resolve `path`. Returns the inode and its canonical absolute path.
pub fn resolve(start: Option<Start>, path: &[u8], follow: bool) -> KResult<(Arc<dyn Inode>, Vec<u8>)> {
    let _p = crate::prof::span(crate::prof::P::VfsResolve);
    let (i, p) = resolve_depth(start, path, follow, 0, true)?;
    Ok((i, p))
}
/// Resolve without building the canonical path (stat, access, ...).
pub fn resolve_inode(start: Option<Start>, path: &[u8], follow: bool) -> KResult<Arc<dyn Inode>> {
    let _p = crate::prof::span(crate::prof::P::VfsResolve);
    if !cur_has_custom_vfs() && !path.is_empty() && path[path.len() - 1] != b'/' {
        if path[0] == b'/' {
            if path.len() >= 2 {
                if let Some(root) = ROOT.get().as_any().downcast_ref::<tmpfs::TmpDir>() {
                    if let Some(inode) = root.walk_fast(&path[1..], follow, 16, |i| i.clone())? {
                        return Ok(inode);
                    }
                } else if let Some(root) = ROOT.get().as_any().downcast_ref::<ext4::Ext4Inode>() {
                    if let Some(inode) = root.walk_fast(&path[1..], follow, 16, |i| i.clone() as Arc<dyn Inode>)? {
                        return Ok(inode);
                    }
                }
            }
        } else {
            let base = match &start {
                Some(s) => s.inode.clone(),
                None => crate::task::current().cwd_inode(),
            };
            if let Some(d) = base.as_any().downcast_ref::<tmpfs::TmpDir>() {
                if let Some(inode) = d.walk_fast(path, follow, 16, |i| i.clone())? {
                    return Ok(inode);
                }
            } else if let Some(d) = base.as_any().downcast_ref::<ext4::Ext4Inode>() {
                if let Some(inode) = d.walk_fast(path, follow, 16, |i| i.clone() as Arc<dyn Inode>)? {
                    return Ok(inode);
                }
            }
        }
    }
    Ok(resolve_depth(start, path, follow, 0, false)?.0)
}
/// Stat an absolute or relative path in-place without cloning or dropping intermediate
/// `Arc<dyn Inode>`s when the path stays within tmpfs or cached ext4 dentries.
pub fn stat_path_fast(path: &[u8], follow: bool) -> KResult<Option<Stat>> {
    if cur_has_custom_vfs() || path.is_empty() || path[path.len() - 1] == b'/' {
        return Ok(None);
    }
    if path[0] == b'/' {
        if path.len() >= 2 {
            if let Some(root) = ROOT.get().as_any().downcast_ref::<tmpfs::TmpDir>() {
                return root.walk_fast(&path[1..], follow, 16, |i| i.stat());
            }
            if let Some(root) = ROOT.get().as_any().downcast_ref::<ext4::Ext4Inode>() {
                return root.walk_fast(&path[1..], follow, 16, |i| i.stat());
            }
        }
        return Ok(None);
    }
    let cwd = crate::task::current().cwd_inode();
    if let Some(d) = cwd.as_any().downcast_ref::<tmpfs::TmpDir>() {
        return d.walk_fast(path, follow, 16, |i| i.stat());
    }
    if let Some(d) = cwd.as_any().downcast_ref::<ext4::Ext4Inode>() {
        return d.walk_fast(path, follow, 16, |i| i.stat());
    }
    Ok(None)
}
/// Resolve `path`, returning a stack-backed `SmallPath` with zero heap allocation
/// and zero intermediate `Arc` refcount churn in the common tmpfs / cached ext4 cases.
pub fn resolve_small(start: Option<Start>, path: &[u8], follow: bool) -> KResult<(Arc<dyn Inode>, SmallPath)> {
    if !cur_has_custom_vfs() && start.is_none() && path.len() >= 2 && path[0] == b'/' && path[path.len() - 1] != b'/' {
        if let Some(root) = ROOT.get().as_any().downcast_ref::<tmpfs::TmpDir>() {
            if let Some(inode) = root.walk_fast(&path[1..], follow, 16, |i| i.clone())? {
                return Ok((inode, SmallPath::from_slice(path)));
            }
        } else if let Some(root) = ROOT.get().as_any().downcast_ref::<ext4::Ext4Inode>() {
            if let Some(inode) = root.walk_fast(&path[1..], follow, 16, |i| i.clone() as Arc<dyn Inode>)? {
                return Ok((inode, SmallPath::from_slice(path)));
            }
        }
        let mut cur = ROOT.get().clone();
        let mut rest = &path[1..];
        let mut clean = true;
        while !rest.is_empty() {
            let end = rest.iter().position(|&c| c == b'/').unwrap_or(rest.len());
            let comp = &rest[..end];
            if comp.is_empty() || comp == b"." || comp == b".." { clean = false; break }
            if comp.len() > 255 { return Err(ENAMETOOLONG) }
            if !cur.is_dir() { return Err(ENOTDIR) }
            let mut next = cur.lookup(comp)?;
            for _ in 0..16 {
                match mounted_on(&next) {
                    Some(r) if !same(&r, &next) => next = r,
                    _ => break,
                }
            }
            let at_end = end == rest.len();
            if next.kind() == S_IFLNK && (!at_end || follow) { clean = false; break }
            cur = next;
            rest = if at_end { &[] } else { &rest[end + 1..] };
        }
        if clean {
            return Ok((cur, SmallPath::from_slice(path)));
        }
    }
    let (i, p) = resolve(start, path, follow)?;
    Ok((i, SmallPath::from(p)))
}

/// Iterative path + symlink resolution (Linux `fs/namei.c` style): uses O(1)
/// kernel stack regardless of symlink nesting depth (up to 40 hops), preventing
/// symlink-loop kernel stack overflow.
fn resolve_depth(start: Option<Start>, path: &[u8], follow: bool, _depth: u32, want_path: bool) -> KResult<(Arc<dyn Inode>, Vec<u8>)> {
    resolve_depth_ex(start, path, follow, want_path, None, 0)
}

fn resolve_depth_ex(
    start: Option<Start>,
    path: &[u8],
    follow: bool,
    want_path: bool,
    root_override: Option<Arc<dyn Inode>>,
    resolve_flags: u64,
) -> KResult<(Arc<dyn Inode>, Vec<u8>)> {
    if path.is_empty() { return Err(ENOENT) }
    let in_root = (resolve_flags & RESOLVE_IN_ROOT) != 0;
    let beneath = (resolve_flags & RESOLVE_BENEATH) != 0;
    let no_symlinks = (resolve_flags & RESOLVE_NO_SYMLINKS) != 0;
    let no_magiclinks = (resolve_flags & RESOLVE_NO_MAGICLINKS) != 0;
    if beneath && path[0] == b'/' { return Err(EXDEV) }
    let custom = cur_has_custom_vfs();
    let (proc_root, mnt_ns) = if custom {
        let cur_t = crate::task::current();
        (cur_t.root().0, Some(cur_t.ns().mnt_ns.clone()))
    } else {
        (ROOT.get().clone(), None)
    };
    let root = root_override.unwrap_or(proc_root);
    let (mut cur, mut cpath) = if in_root {
        let base_path = match &start {
            Some(s) if want_path => s.path.clone(),
            _ if want_path => b"/".to_vec(),
            _ => Vec::new(),
        };
        let start_root = follow_mounts_ns(mnt_ns.as_ref(), root.clone());
        (start_root, base_path)
    } else if path[0] == b'/' {
        let start_root = follow_mounts_ns(mnt_ns.as_ref(), root.clone());
        (start_root, if want_path { let mut v = Vec::with_capacity(path.len() + 1); v.push(b'/'); v } else { Vec::new() })
    } else {
        match start {
            Some(s) => (s.inode, if want_path { s.path } else { Vec::new() }),
            None => { let (i, p) = crate::task::current().cwd(); (i, if want_path { p } else { Vec::new() }) }
        }
    };
    let mut trailing_slash = path.ends_with(b"/");
    // Stack of remaining (owned_buf, offset) slices for active symlink expansions.
    let mut owned_stack: Vec<(Vec<u8>, usize)> = Vec::new();
    let mut cur_buf: Option<(Vec<u8>, usize)> = None;
    let mut base_off = 0usize;
    let mut symlinks = 0u32;

    loop {
        let slice: &[u8] = match &cur_buf {
            Some((v, o)) => &v[*o..],
            None => &path[base_off..],
        };
        let mut skip = 0usize;
        while skip < slice.len() && slice[skip] == b'/' { skip += 1; }
        let rem = &slice[skip..];
        if rem.is_empty() {
            if let Some(prev) = owned_stack.pop() {
                cur_buf = Some(prev);
                continue;
            }
            if cur_buf.is_some() {
                cur_buf = None;
                continue;
            }
            break;
        }
        let end = rem.iter().position(|&c| c == b'/').unwrap_or(rem.len());
        let comp_start = skip;
        let comp_end = skip + end;
        // Advance current cursor past `comp`.
        match &mut cur_buf {
            Some((_, o)) => *o += comp_end,
            None => base_off += comp_end,
        }
        // Check if any non-slash component remains in this or outer frames.
        let has_more_in_cur = match &cur_buf {
            Some((v, o)) => v[*o..].iter().any(|&c| c != b'/'),
            None => path[base_off..].iter().any(|&c| c != b'/'),
        };
        let has_more_outer = !owned_stack.is_empty() || (cur_buf.is_some() && path[base_off..].iter().any(|&c| c != b'/'));
        let has_more_slashes = match &cur_buf {
            Some((v, o)) => !v[*o..].is_empty(),
            None => !path[base_off..].is_empty(),
        };
        let comp_owned;
        let comp: &[u8] = match &cur_buf {
            Some((v, o)) => { comp_owned = v[*o - end..*o].to_vec(); &comp_owned }
            None => &path[base_off - end..base_off],
        };
        let _ = comp_start;

        if !cur.is_dir() { return Err(ENOTDIR) }
        if comp == b"." { continue }
        if comp == b".." {
            if same(&cur, &root) {
                if beneath { return Err(EXDEV) }
                continue;
            }
            let mut c = cur.clone();
            while let Some(mp) = mountpoint_of_ns(mnt_ns.as_ref(), &c) {
                if same(&mp, &c) { break }
                c = mp;
            }
            cur = c.parent().unwrap_or_else(|| root.clone());
            if want_path { if let Some(p) = cpath.iter().rposition(|&b| b == b'/') { cpath.truncate(p.max(1)); } }
            continue;
        }
        if comp.len() > 255 { return Err(ENAMETOOLONG) }
        let next = cur.lookup(comp)?;
        let next = follow_mounts_ns(mnt_ns.as_ref(), next);
        let must_follow = has_more_in_cur || has_more_outer || has_more_slashes || follow;
        if next.kind() == S_IFLNK && must_follow {
            if no_symlinks { return Err(ELOOP) }
            // Magic procfs links (/proc/pid/fd/N and /proc/pid/ns/*) jump directly to
            // their target inode rather than re-walking their display readlink string.
            if let Some(fdl) = next.as_any().downcast_ref::<proc::FdLink>() {
                if no_magiclinks { return Err(ELOOP) }
                cur = follow_mounts_ns(mnt_ns.as_ref(), fdl.file.inode.clone());
                if want_path {
                    cpath = fdl.file.path.to_vec();
                }
                continue;
            }
            if let Some(nsl) = next.as_any().downcast_ref::<proc::NsLink>() {
                if no_magiclinks { return Err(ELOOP) }
                cur = nsl.target_inode()?;
                if want_path {
                    if cpath.len() > 1 { cpath.push(b'/'); }
                    cpath.extend_from_slice(comp);
                }
                continue;
            }
            symlinks += 1;
            if symlinks > 40 { return Err(ELOOP) }
            let target = next.readlink()?;
            if target.is_empty() { return Err(ENOENT) }
            // Save remaining tail of current buffer if any
            if let Some(prev) = cur_buf.take() {
                if prev.1 < prev.0.len() { owned_stack.push(prev); }
            }
            if target[0] == b'/' {
                if beneath { return Err(EXDEV) }
                cur = follow_mounts_ns(mnt_ns.as_ref(), root.clone());
                if want_path { cpath.clear(); cpath.push(b'/'); }
            }
            if !has_more_in_cur && !has_more_outer && target.ends_with(b"/") {
                trailing_slash = true;
            }
            cur_buf = Some((target, 0));
            continue;
        }
        cur = next;
        if want_path {
            if cpath.len() > 1 { cpath.push(b'/'); }
            cpath.extend_from_slice(comp);
        }
    }
    if trailing_slash && !cur.is_dir() { return Err(ENOTDIR) }
    Ok((cur, cpath))
}

/// Resolve everything but the last component. Returns (parent dir, its path, last name).
pub fn resolve_parent(start: Option<Start>, path: &[u8]) -> KResult<(Arc<dyn Inode>, Vec<u8>, Vec<u8>)> {
    if path.is_empty() { return Err(ENOENT) }
    let trimmed = { let mut p = path; while p.len() > 1 && p.ends_with(b"/") { p = &p[..p.len() - 1]; } p };
    let (dir, name) = match trimmed.iter().rposition(|&c| c == b'/') {
        Some(0) => (&b"/"[..], &trimmed[1..]),
        Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
        None => (&b"."[..], trimmed),
    };
    if name.len() > 255 { return Err(ENAMETOOLONG) }
    if !cur_has_custom_vfs() && !dir.is_empty() && !dir.ends_with(b"/") {
        if dir[0] == b'/' {
            if dir.len() >= 2 {
                if let Some(root) = ROOT.get().as_any().downcast_ref::<tmpfs::TmpDir>() {
                    if let Some(d) = root.walk_fast(&dir[1..], true, 16, |i| i.clone())? {
                        if !d.is_dir() { return Err(ENOTDIR) }
                        return Ok((d, dir.to_vec(), name.to_vec()));
                    }
                } else if let Some(root) = ROOT.get().as_any().downcast_ref::<ext4::Ext4Inode>() {
                    if let Some(d) = root.walk_fast(&dir[1..], true, 16, |i| i.clone() as Arc<dyn Inode>)? {
                        if !d.is_dir() { return Err(ENOTDIR) }
                        return Ok((d, dir.to_vec(), name.to_vec()));
                    }
                }
            }
        } else if dir == b"." {
            let (d, dp) = match start {
                Some(s) => (s.inode, s.path),
                None => crate::task::current().cwd(),
            };
            if !d.is_dir() { return Err(ENOTDIR) }
            return Ok((d, dp, name.to_vec()));
        } else {
            let (base, base_path) = match &start {
                Some(s) => (s.inode.clone(), s.path.clone()),
                None => crate::task::current().cwd(),
            };
            let found = if let Some(td) = base.as_any().downcast_ref::<tmpfs::TmpDir>() {
                td.walk_fast(dir, true, 16, |i| i.clone())?
            } else if let Some(ed) = base.as_any().downcast_ref::<ext4::Ext4Inode>() {
                ed.walk_fast(dir, true, 16, |i| i.clone() as Arc<dyn Inode>)?
            } else {
                None
            };
            if let Some(d) = found {
                if !d.is_dir() { return Err(ENOTDIR) }
                return Ok((d, join(&base_path, dir), name.to_vec()));
            }
        }
    }
    let (d, dp) = resolve(start, dir, true)?;
    if !d.is_dir() { return Err(ENOTDIR) }
    Ok((d, dp, name.to_vec()))
}

pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = dir.to_vec();
    if p.last() != Some(&b'/') { p.push(b'/'); }
    p.extend_from_slice(name);
    p
}

/// Generic directory-entry map shared by tmpfs and friends.
pub type DirMap = BTreeMap<Vec<u8>, Arc<dyn Inode>>;
