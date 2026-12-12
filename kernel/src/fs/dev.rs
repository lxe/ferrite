//! Character devices and /dev population.
#![deny(unsafe_code)]
use alloc::sync::Arc;
use core::any::Any;
use crate::errno::*;
use super::*;
use super::tmpfs::TmpDir;

pub const fn mkdev(major: u64, minor: u64) -> u64 { (major << 8) | minor }

#[cold]
#[inline(never)]
fn read_random(buf: &mut IoBuf) -> KResult<usize> {
    let mut tmp = [0u8; 256];
    let mut done = 0;
    let n = buf.len();
    while done < n {
        let c = (n - done).min(256);
        crate::random::fill(&mut tmp[..c]);
        buf.put(done, &tmp[..c])?;
        done += c;
    }
    Ok(n)
}

#[cold]
#[inline(never)]
fn read_zero_kbuf(buf: &mut IoBuf) -> KResult<usize> {
    static Z: [u8; 4096] = [0; 4096];
    let n = buf.len();
    let mut done = 0;
    while done < n { let c = (n - done).min(4096); buf.put(done, &Z[..c])?; done += c; }
    Ok(n)
}

pub struct Mem { kind: u8, ino: u64 }
impl Inode for Mem {
    fn stat(&self) -> Stat {
        let minor = match self.kind { 0 => 3, 1 => 5, 2 => 7, 3 => 8, _ => 9 };
        Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: mkdev(1, minor), blksize: 4096, ..Default::default() }
    }
    fn seekable(&self) -> bool { true }
    fn kind(&self) -> u32 { S_IFCHR }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        if let (1 | 2, IoBuf::U(a, n)) = (self.kind, &*buf) {
            crate::mm::uaccess::clear_user_checked(*a, *n)?;
            return Ok(*n);
        }
        match self.kind {
            0 => Ok(0),
            3 | 4 => read_random(buf),
            _ => read_zero_kbuf(buf),
        }
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        if self.kind == 2 { return Err(ENOSPC) }
        Ok(src.len())
    }
    fn as_any(&self) -> &dyn Any { self }
}

static MEMDEVS: crate::sync::Once<[Arc<dyn Inode>; 5]> = crate::sync::Once::new();

pub fn open_chr(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let (maj, min) = (rdev >> 8, rdev & 0xff);
    match (maj, min) {
        (1, 3) => Ok(MEMDEVS.get()[0].clone()),
        (1, 5) => Ok(MEMDEVS.get()[1].clone()),
        (1, 7) => Ok(MEMDEVS.get()[2].clone()),
        (1, 8) => Ok(MEMDEVS.get()[3].clone()),
        (1, 9) => Ok(MEMDEVS.get()[4].clone()),
        (5, 0) => crate::tty::open_ctty(),
        (5, 1) | (4, 64) => Ok(crate::tty::console()),
        (5, 2) => crate::tty::open_ptmx(),
        (136..=143, min) => crate::tty::open_pts((((maj - 136) << 8) | min) as u32),
        _ => {
            let open = CHRDEVS.lock().iter().find(|c| c.0 == maj).map(|c| c.2);
            match open { Some(f) => f(rdev), None => Err(ENXIO) }
        }
    }
}

/// Character-device majors registered by drivers outside fs/ (Linux's
/// register_chrdev): (major, name for /proc/devices, open: rdev -> inode).
pub type ChrOpen = fn(u64) -> KResult<Arc<dyn Inode>>;
static CHRDEVS: crate::sync::SpinLock<alloc::vec::Vec<(u64, &'static str, ChrOpen)>> = crate::sync::SpinLock::new(alloc::vec::Vec::new());
static DEVDIR: crate::sync::Once<Arc<TmpDir>> = crate::sync::Once::new();
pub fn register_chrdev(major: u64, name: &'static str, open: ChrOpen) { CHRDEVS.lock().push((major, name, open)); }
/// "major name" lines for /proc/devices.
pub fn chrdev_lines() -> alloc::string::String {
    CHRDEVS.lock().iter().map(|c| alloc::format!("{:3} {}\n", c.0, c.1)).collect()
}
/// Create a node in devtmpfs, supporting subdirectories (e.g. `b"snd/pcmC0D0p"`, `b"input/event0"`).
pub fn mknod(name: &[u8], mode: u32, rdev: u64) -> KResult<()> {
    let mut dir: Arc<dyn Inode> = DEVDIR.get().clone();
    let mut parts = name.split(|&b| b == b'/').filter(|c| !c.is_empty()).peekable();
    while let Some(comp) = parts.next() {
        if parts.peek().is_some() {
            dir = match dir.lookup(comp) {
                Ok(i) => i,
                Err(_) => dir.create(comp, S_IFDIR | 0o755, 0)?,
            };
        } else {
            return dir.create(comp, mode, rdev).map(|_| ());
        }
    }
    Err(EINVAL)
}
/// Remove a node from devtmpfs (supporting subdirectories like `b"snd/pcmC2D0c"`).
pub fn unlink(name: &[u8]) -> KResult<()> {
    let mut dir: Arc<dyn Inode> = DEVDIR.get().clone();
    let mut parts = name.split(|&b| b == b'/').filter(|c| !c.is_empty()).peekable();
    while let Some(comp) = parts.next() {
        if parts.peek().is_some() {
            dir = dir.lookup(comp)?;
        } else {
            return dir.unlink(comp, false);
        }
    }
    Err(EINVAL)
}

/// `/dev/console` alias wrapping `tty::console()` with its own (dev, ino, rdev=5:1)
/// so `stat("/dev/console")` matches `fstat(open("/dev/console"))` (needed by `ttyname(3)`).
struct ConsoleDev(u64);
impl Inode for ConsoleDev {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.0, mode: S_IFCHR | 0o600, nlink: 1, rdev: mkdev(5, 1), blksize: 1024, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, off: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> { crate::tty::console().read_at(off, buf, f) }
    fn write_at(&self, off: u64, src: &IoSrc, f: Option<&File>) -> KResult<usize> { crate::tty::console().write_at(off, src, f) }
    fn ioctl(&self, f: &File, cmd: u32, arg: u64) -> KResult<i64> { crate::tty::console().ioctl(f, cmd, arg) }
    fn poll(&self, f: &File) -> u32 { crate::tty::console().poll(f) }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(crate::tty::console_wq()) }
    fn as_any(&self) -> &dyn Any { self }
}

pub fn init(devdir: &Arc<TmpDir>) {
    DEVDIR.set(devdir.clone());
    MEMDEVS.set([0u8, 1, 2, 3, 4].map(|k| Arc::new(Mem { kind: k, ino: alloc_ino() }) as Arc<dyn Inode>));
    for (name, rdev) in [("null", mkdev(1, 3)), ("zero", mkdev(1, 5)), ("full", mkdev(1, 7)), ("random", mkdev(1, 8)),
                         ("urandom", mkdev(1, 9)), ("tty", mkdev(5, 0)), ("ptmx", mkdev(5, 2)), ("ttyS0", mkdev(4, 64))] {
        let _ = devdir.create(name.as_bytes(), S_IFCHR | 0o666, rdev);
    }
    devdir.insert(b"console", Arc::new(ConsoleDev(alloc_ino())));
    let _ = devdir.symlink(b"fd", b"/proc/self/fd");
    let _ = devdir.symlink(b"stdin", b"/proc/self/fd/0");
    let _ = devdir.symlink(b"stdout", b"/proc/self/fd/1");
    let _ = devdir.symlink(b"stderr", b"/proc/self/fd/2");
    let _ = devdir.create(b"shm", S_IFDIR | 0o1777, 0);
    if let Ok(pts) = devdir.create(b"pts", S_IFDIR | 0o755, 0) {
        crate::tty::set_pts_dir(pts);
    }
}
