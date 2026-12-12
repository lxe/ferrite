//! tmpfs: the root filesystem. File data lives directly in page frames so
//! mmap/execve map them without copying.
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use crate::errno::*;
use crate::mm::{frame, page_ptr};
use crate::sync::{RawRwLock, RawSpinLock};
use crate::fs::Inode as _;
use super::*;

pub struct Meta { pub dev: u64, pub magic: u64, pub ino: u64, pub mode: u32, pub uid: u32, pub gid: u32, pub nlink: u32, pub atime: (i64, i64), pub mtime: (i64, i64), pub ctime: (i64, i64), pub rdev: u64 }

fn now_ts() -> (i64, i64) { let t = crate::time::realtime(); ((t / 1_000_000_000) as i64, (t % 1_000_000_000) as i64) }

impl Meta {
    pub fn new(mode: u32) -> Self {
        Self::new_fs(mode, 1, 0x0102_1994)
    }
    pub fn new_fs(mode: u32, dev: u64, magic: u64) -> Self {
        let t = now_ts();
        let (uid, gid) = if crate::arch::gdt::current_ptr() != 0 {
            let c = crate::task::current().proc.creds();
            (c.euid, c.egid)
        } else {
            (0, 0)
        };
        Meta { dev, magic, ino: alloc_ino(), mode, uid, gid, nlink: 1, atime: t, mtime: t, ctime: t, rdev: 0 }
    }
    fn stat(&self, size: u64) -> Stat {
        Stat { dev: self.dev, ino: self.ino, mode: self.mode, nlink: self.nlink, uid: self.uid, gid: self.gid, rdev: self.rdev,
               size, blksize: 4096, blocks: size.div_ceil(512), atime: self.atime, mtime: self.mtime, ctime: self.ctime }
    }
}

macro_rules! meta_ops {
    () => {
        fn set_mode(&self, mode: u32) -> KResult<()> { let mut m = self.meta.write(); m.mode = (m.mode & S_IFMT) | (mode & 0o7777); m.ctime = now_ts(); Ok(()) }
        fn set_owner(&self, uid: u32, gid: u32) -> KResult<()> {
            let mut m = self.meta.write();
            if uid != u32::MAX { m.uid = uid } if gid != u32::MAX { m.gid = gid } m.ctime = now_ts(); Ok(())
        }
        fn set_times(&self, a: Option<(i64, i64)>, mt: Option<(i64, i64)>) -> KResult<()> {
            let mut m = self.meta.write();
            if let Some(a) = a { m.atime = a } if let Some(t) = mt { m.mtime = t } m.ctime = now_ts(); Ok(())
        }
        fn fs_magic(&self) -> u64 { self.meta.read().magic }
        fn as_any(&self) -> &dyn Any { self }
    };
}

// ---------------- regular files ----------------

pub struct TmpFile {
    pub ino: u64,
    pub meta: RawRwLock<Meta>,
    data: RawRwLock<FileData>,
    size: AtomicU64,
    writers: AtomicU32,
    exec_count: AtomicU32,
}
struct FileData { pages: Vec<usize>, size: u64 }

impl TmpFile {
    pub fn new(mode: u32) -> Arc<Self> {
        Self::new_fs(mode, 1, 0x0102_1994)
    }
    pub fn new_fs(mode: u32, dev: u64, magic: u64) -> Arc<Self> {
        let m = Meta::new_fs(S_IFREG | (mode & 0o7777), dev, magic);
        let ino = m.ino;
        Arc::new(TmpFile {
            ino,
            meta: RawRwLock::new(m),
            data: RawRwLock::new(FileData { pages: Vec::new(), size: 0 }),
            size: AtomicU64::new(0),
            writers: AtomicU32::new(0),
            exec_count: AtomicU32::new(0),
        })
    }
    pub fn deny_write(&self) -> KResult<()> {
        if self.writers.load(Ordering::Acquire) > 0 { return Err(ETXTBSY) }
        self.exec_count.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    pub fn allow_write(&self) {
        self.exec_count.fetch_sub(1, Ordering::AcqRel);
    }
    /// Fill from a kernel buffer (initramfs unpack).
    pub fn set_contents(&self, bytes: &[u8]) {
        let _ = self.write_at(0, &IoSrc::K(bytes), None);
    }
}

impl Drop for TmpFile {
    fn drop(&mut self) {
        let mut batch = frame::FreeBatch::new();
        for &p in self.data.get_mut().pages.iter() { if p != 0 { batch.put(p) } }
    }
}

impl Inode for TmpFile {
    fn stat(&self) -> Stat { let size = self.size.load(Ordering::Relaxed); self.meta.read().stat(size) }
    fn mode(&self) -> u32 { self.meta.read().mode }
    fn kind(&self) -> u32 { S_IFREG }

    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let mut done = 0usize;
        let want = buf.len();
        // Fast path (Linux filemap_read / copy_page_to_iter_nofault): copy
        // directly to a resident user buffer under `self.data.read()`, avoiding two
        // atomic frame refcount ops per page and allowing parallel readers on SMP.
        if let IoBuf::U(uaddr, _) = *buf {
            if want > 0 {
                uaccess::check(uaddr, want)?;
                let mut need_fault = false;
                {
                    let d = self.data.read();
                    while done < want {
                        let pos = off + done as u64;
                        if pos >= d.size { break }
                        let idx = (pos / 4096) as usize;
                        let pfn = d.pages.get(idx).copied().unwrap_or(0);
                        let in_page = (pos % 4096) as usize;
                        let n = (want - done).min(4096 - in_page).min((d.size - pos) as usize);
                        let s = if pfn == 0 {
                            static Z: [u8; 4096] = [0; 4096];
                            &Z[..n]
                        } else {
                            unsafe { core::slice::from_raw_parts(page_ptr(pfn).add(in_page), n) }
                        };
                        if uaccess::copy_to_user_nofault(uaddr + done as u64, s) {
                            done += n;
                        } else {
                            need_fault = true;
                            break;
                        }
                    }
                }
                if !need_fault { return Ok(done) }
            }
        }
        while done < want {
            let pos = off + done as u64;
            let (pfn, avail) = {
                let d = self.data.read();
                if pos >= d.size { break }
                let idx = (pos / 4096) as usize;
                let pfn = d.pages.get(idx).copied().unwrap_or(0);
                if pfn != 0 { frame::get(pfn) }
                (pfn, d.size - pos)
            };
            let in_page = (pos % 4096) as usize;
            let n = (want - done).min(4096 - in_page).min(avail as usize);
            let r = if pfn == 0 {
                static Z: [u8; 4096] = [0; 4096];
                buf.put_partial(done, &Z[..n])
            } else {
                let s = unsafe { core::slice::from_raw_parts(page_ptr(pfn).add(in_page), n) };
                let r = buf.put_partial(done, s);
                frame::put(pfn);
                r
            };
            match r {
                Ok(c) => { done += c; if c < n { break } }
                Err(e) => { if done == 0 { return Err(e) } else { break } }
            }
        }
        Ok(done)
    }

    fn write_at(&self, off: u64, src: &IoSrc, f: Option<&File>) -> KResult<usize> {
        let mut want = src.len();
        if f.is_some() && want > 0 {
            let lim = crate::task::current().proc.fsize_limit();
            if lim != u64::MAX {
                if off >= lim {
                    crate::task::signal::send_task(&crate::task::current_arc(), crate::task::signal::SIGXFSZ, None);
                    return Err(EFBIG);
                }
                want = want.min((lim - off) as usize);
            }
        }
        let mut done = 0usize;
        while done < want {
            let pos = off + done as u64;
            let idx = (pos / 4096) as usize;
            let in_page = (pos % 4096) as usize;
            let n = (want - done).min(4096 - in_page);
            let pfn = {
                let mut d = self.data.write();
                if d.pages.len() <= idx { d.pages.resize(idx + 1, 0); }
                if d.pages[idx] == 0 {
                    let p = frame::alloc_zeroed().ok_or(ENOSPC)?;
                    d.pages[idx] = p;
                }
                let p = d.pages[idx];
                frame::get(p);
                p
            };
            let dst = unsafe { core::slice::from_raw_parts_mut(page_ptr(pfn).add(in_page), n) };
            let r = src.get_partial(done, dst);
            frame::put(pfn);
            match r {
                Ok(c) => {
                    done += c;
                    let mut d = self.data.write();
                    if pos + c as u64 > d.size {
                        d.size = pos + c as u64;
                        self.size.store(d.size, Ordering::Relaxed);
                    }
                    if c < n { break }
                }
                Err(e) => { if done == 0 { return Err(e) } else { break } }
            }
        }
        let t = now_ts();
        let mut m = self.meta.write();
        m.mtime = t; m.ctime = t;
        Ok(done)
    }

    fn truncate(&self, len: u64) -> KResult<()> {
        let mut d = self.data.write();
        let keep = len.div_ceil(4096) as usize;
        if d.pages.len() > keep {
            let mut batch = frame::FreeBatch::new();
            for p in d.pages.drain(keep..) { if p != 0 { batch.put(p) } }
        }
        // zero the tail of the last partial page
        if len % 4096 != 0 {
            if let Some(&p) = d.pages.get(keep - 1) {
                if p != 0 {
                    let o = (len % 4096) as usize;
                    unsafe { core::ptr::write_bytes(page_ptr(p).add(o), 0, 4096 - o) };
                }
            }
        }
        d.size = len;
        self.size.store(len, Ordering::Relaxed);
        drop(d);
        let t = now_ts();
        let mut m = self.meta.write(); m.mtime = t; m.ctime = t;
        Ok(())
    }

    fn get_cached_pages(&self, start_idx: u64, req_off: usize, out: &mut [usize]) -> usize {
        let d = self.data.read();
        if d.size == 0 {
            return 0;
        }
        let max_pages = d.size.div_ceil(4096) as usize;
        let Ok(s) = usize::try_from(start_idx) else { return 0 };
        let Some(req) = s.checked_add(req_off) else { return 0 };
        if req >= max_pages || d.pages.get(req).copied().unwrap_or(0) == 0 {
            return 0;
        }
        let end = s.saturating_add(out.len()).min(max_pages).min(d.pages.len());
        let mut count = 0usize;
        for i in s..end {
            let pfn = d.pages[i];
            if pfn != 0 {
                frame::get(pfn);
                out[i - s] = pfn;
                count += 1;
            }
        }
        count
    }

    fn get_page(&self, idx: u64) -> KResult<usize> {
        {
            let d = self.data.read();
            if d.size == 0 || idx >= d.size.div_ceil(4096) { return Err(ENXIO) }
            if let Some(&p) = d.pages.get(idx as usize) {
                if p != 0 {
                    frame::get(p);
                    return Ok(p);
                }
            }
        }
        let mut d = self.data.write();
        if d.size == 0 || idx >= d.size.div_ceil(4096) { return Err(ENXIO) }
        let idx = idx as usize;
        if d.pages.len() <= idx { d.pages.resize(idx + 1, 0); }
        if d.pages[idx] == 0 { d.pages[idx] = frame::alloc_zeroed().ok_or(ENOMEM)?; }
        let p = d.pages[idx];
        frame::get(p);
        Ok(p)
    }
    fn on_open(&self, flags: u32) -> KResult<()> {
        if flags & O_ACCMODE != O_RDONLY && flags & O_PATH == 0 {
            if self.exec_count.load(core::sync::atomic::Ordering::Acquire) > 0 { return Err(ETXTBSY) }
            self.writers.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        }
        Ok(())
    }
    fn on_close(&self, flags: u32) {
        if flags & O_ACCMODE != O_RDONLY && flags & O_PATH == 0 {
            self.writers.fetch_sub(1, core::sync::atomic::Ordering::AcqRel);
        }
    }
    meta_ops!();
}

// ---------------- directories ----------------

struct TmpDirEntries {
    by_name: BTreeMap<Vec<u8>, (u64, Arc<dyn Inode>)>,
    by_cookie: BTreeMap<u64, (Vec<u8>, Arc<dyn Inode>)>,
    next_cookie: u64,
}
impl TmpDirEntries {
    fn new() -> Self { Self { by_name: BTreeMap::new(), by_cookie: BTreeMap::new(), next_cookie: 2 } }
    fn insert(&mut self, name: Vec<u8>, i: Arc<dyn Inode>) {
        if let Some((old_c, _)) = self.by_name.remove(&name) { self.by_cookie.remove(&old_c); }
        let c = self.next_cookie;
        self.next_cookie += 1;
        self.by_cookie.insert(c, (name.clone(), i.clone()));
        self.by_name.insert(name, (c, i));
    }
    fn remove(&mut self, name: &[u8]) -> Option<Arc<dyn Inode>> {
        let (c, i) = self.by_name.remove(name)?;
        self.by_cookie.remove(&c);
        Some(i)
    }
    fn get(&self, name: &[u8]) -> Option<&Arc<dyn Inode>> { self.by_name.get(name).map(|(_, i)| i) }
    fn contains_key(&self, name: &[u8]) -> bool { self.by_name.contains_key(name) }
    fn is_empty(&self) -> bool { self.by_name.is_empty() }
}

pub struct TmpDir {
    pub ino: u64,
    pub meta: RawRwLock<Meta>,
    /// Directory entries guarded by `super::VFS_BRLOCK` (zero-bounce per-CPU read lock).
    entries: UnsafeCell<TmpDirEntries>,
    len: AtomicUsize,
    parent: RawSpinLock<Weak<dyn Inode>>,
    unlinked: AtomicBool,
    me: Weak<TmpDir>,
}
unsafe impl Sync for TmpDir {}
unsafe impl Send for TmpDir {}

impl TmpDir {
    pub fn new_root() -> Arc<Self> { Self::new_root_mode(0o755) }
    pub fn new_root_mode(mode: u32) -> Arc<Self> { Self::new_root_fs(mode, 1, 0x0102_1994) }
    pub fn new_root_fs(mode: u32, dev: u64, magic: u64) -> Arc<Self> {
        let m = Meta { nlink: 2, ..Meta::new_fs(S_IFDIR | (mode & 0o7777), dev, magic) };
        let ino = m.ino;
        let d = Arc::new_cyclic(|me: &Weak<TmpDir>| TmpDir {
            ino,
            meta: RawRwLock::new(m),
            entries: UnsafeCell::new(TmpDirEntries::new()),
            len: AtomicUsize::new(0),
            parent: RawSpinLock::new(Weak::<TmpDir>::new()),
            unlinked: AtomicBool::new(false),
            me: me.clone(),
        });
        d
    }
    fn new_child(parent: &Arc<TmpDir>, mode: u32) -> Arc<Self> {
        let (dev, magic) = { let pm = parent.meta.read(); (pm.dev, pm.magic) };
        let w: Weak<dyn Inode> = Arc::downgrade(parent) as Weak<dyn Inode>;
        let m = Meta { nlink: 2, ..Meta::new_fs(S_IFDIR | (mode & 0o7777), dev, magic) };
        let ino = m.ino;
        Arc::new_cyclic(|me: &Weak<TmpDir>| TmpDir {
            ino,
            meta: RawRwLock::new(m),
            entries: UnsafeCell::new(TmpDirEntries::new()),
            len: AtomicUsize::new(0),
            parent: RawSpinLock::new(w),
            unlinked: AtomicBool::new(false),
            me: me.clone(),
        })
    }
    fn arc(&self) -> KResult<Arc<TmpDir>> { self.me.upgrade().ok_or(ENOENT) }
    #[inline] unsafe fn entries_ref(&self) -> &TmpDirEntries { unsafe { &*self.entries.get() } }
    #[inline] unsafe fn entries_mut(&self) -> &mut TmpDirEntries { unsafe { &mut *self.entries.get() } }
    /// Insert an arbitrary inode (device nodes, mount helpers).
    pub fn insert(&self, name: &[u8], i: Arc<dyn Inode>) {
        let _vfs = super::VFS_BRLOCK.write();
        let e = unsafe { self.entries_mut() };
        e.insert(name.to_vec(), i);
        self.len.store(e.by_name.len(), Ordering::Relaxed);
    }
    /// Remove any entry (file, symlink, or populated subtree) from a kernel-managed tmpfs dir.
    pub fn remove_entry(&self, name: &[u8]) {
        let _vfs = super::VFS_BRLOCK.write();
        let e = unsafe { self.entries_mut() };
        e.remove(name);
        self.len.store(e.by_name.len(), Ordering::Relaxed);
    }
    fn touch(&self) { let t = now_ts(); let mut m = self.meta.write(); m.mtime = t; m.ctime = t; }
    /// Walk a clean relative sub-path of `TmpDir`s under ONE per-CPU `VFS_BRLOCK.read()`
    /// guard — zero intermediate `Arc` refcount bumps, zero `MOUNTS` locks, and zero
    /// cross-CPU cache-line bouncing across all cores.
    pub fn walk_fast<R>(&self, rest: &[u8], follow: bool, depth: u8, f: impl FnOnce(&Arc<dyn Inode>) -> R) -> KResult<Option<R>> {
        let _vfs = super::VFS_BRLOCK.read();
        self.walk_fast_locked(rest, follow, depth, f)
    }
    fn walk_fast_locked<R>(&self, mut rest: &[u8], follow: bool, mut depth: u8, f: impl FnOnce(&Arc<dyn Inode>) -> R) -> KResult<Option<R>> {
        let mut dir = self;
        loop {
            if depth == 0 || dir.unlinked.load(Ordering::Relaxed) { return Ok(None) }
            let end = rest.iter().position(|&c| c == b'/').unwrap_or(rest.len());
            let comp = &rest[..end];
            if comp.is_empty() || comp == b"." || comp == b".." { return Ok(None) }
            if comp.len() > 255 { return Err(ENAMETOOLONG) }
            let e = unsafe { dir.entries_ref() };
            let Some(mut next) = e.get(comp) else { return Err(ENOENT) };
            if let Some(mroot) = unsafe { super::mounted_on_ref(next) } {
                next = mroot;
            }
            let at_end = end == rest.len();
            if at_end {
                if follow && next.kind() == S_IFLNK { return Ok(None) }
                return Ok(Some(f(next)));
            }
            if let Some(sub) = next.as_any().downcast_ref::<TmpDir>() {
                dir = sub;
                rest = &rest[end + 1..];
                depth -= 1;
            } else if !next.is_dir() {
                return if next.kind() == S_IFLNK { Ok(None) } else { Err(ENOTDIR) };
            } else {
                return Ok(None);
            }
        }
    }
}

impl Inode for TmpDir {
    fn stat(&self) -> Stat {
        let sz = (2 + self.len.load(Ordering::Relaxed)) as u64 * 20;
        self.meta.read().stat(sz)
    }
    fn mode(&self) -> u32 { self.meta.read().mode }
    fn kind(&self) -> u32 { S_IFDIR }
    fn seekable(&self) -> bool { true }
    fn lookup(&self, name: &[u8]) -> KResult<Arc<dyn Inode>> {
        if self.unlinked.load(Ordering::Relaxed) { return Err(ENOENT) }
        let _vfs = super::VFS_BRLOCK.read();
        unsafe { self.entries_ref() }.get(name).cloned().ok_or(ENOENT)
    }
    fn create(&self, name: &[u8], mode: u32, rdev: u64) -> KResult<Arc<dyn Inode>> {
        if self.unlinked.load(Ordering::Relaxed) { return Err(ENOENT) }
        let i = {
            let _vfs = super::VFS_BRLOCK.write();
            if self.unlinked.load(Ordering::Relaxed) { return Err(ENOENT) }
            let e = unsafe { self.entries_mut() };
            if e.contains_key(name) { return Err(EEXIST) }
            let (dev, magic) = { let pm = self.meta.read(); (pm.dev, pm.magic) };
            let i: Arc<dyn Inode> = match mode & S_IFMT {
                S_IFDIR => { let me = self.arc()?; self.meta.write().nlink += 1; TmpDir::new_child(&me, mode) }
                S_IFREG | 0 => TmpFile::new_fs(mode, dev, magic),
                S_IFCHR | S_IFBLK => Arc::new(DevNode { meta: RawRwLock::new(Meta { rdev, ..Meta::new_fs(mode, dev, magic) }) }),
                S_IFIFO => super::pipe::Fifo::new(mode),
                S_IFSOCK => Arc::new(DevNode { meta: RawRwLock::new(Meta::new_fs(mode, dev, magic)) }),
                _ => return Err(EINVAL),
            };
            e.insert(name.to_vec(), i.clone());
            self.len.store(e.by_name.len(), Ordering::Relaxed);
            i
        };
        self.touch();
        Ok(i)
    }
    fn link(&self, name: &[u8], target: &Arc<dyn Inode>) -> KResult<()> {
        if self.unlinked.load(Ordering::Relaxed) { return Err(ENOENT) }
        {
            let _vfs = super::VFS_BRLOCK.write();
            if self.unlinked.load(Ordering::Relaxed) { return Err(ENOENT) }
            let e = unsafe { self.entries_mut() };
            if e.contains_key(name) { return Err(EEXIST) }
            if let Some(f) = target.as_any().downcast_ref::<TmpFile>() { f.meta.write().nlink += 1; }
            else if let Some(f) = target.as_any().downcast_ref::<Symlink>() { f.meta.write().nlink += 1; }
            else if target.is_dir() { return Err(EPERM) }
            e.insert(name.to_vec(), target.clone());
            self.len.store(e.by_name.len(), Ordering::Relaxed);
        }
        self.touch();
        Ok(())
    }
    fn unlink(&self, name: &[u8], dir: bool) -> KResult<()> {
        let removed = {
            let _vfs = super::VFS_BRLOCK.write();
            let e = unsafe { self.entries_mut() };
            let i = e.get(name).ok_or(ENOENT)?.clone();
            if dir {
                let d = i.as_any().downcast_ref::<TmpDir>().ok_or(ENOTDIR)?;
                if !unsafe { d.entries_ref() }.is_empty() { return Err(ENOTEMPTY) }
                self.meta.write().nlink -= 1;
                d.meta.write().nlink = 0;
                d.unlinked.store(true, Ordering::Relaxed);
            } else {
                if i.is_dir() { return Err(EISDIR) }
                if let Some(f) = i.as_any().downcast_ref::<TmpFile>() { let mut m = f.meta.write(); m.nlink = m.nlink.saturating_sub(1); m.ctime = now_ts(); }
                if let Some(f) = i.as_any().downcast_ref::<Symlink>() { let mut m = f.meta.write(); m.nlink = m.nlink.saturating_sub(1); }
            }
            let r = e.remove(name);
            self.len.store(e.by_name.len(), Ordering::Relaxed);
            r
        };
        drop(removed);
        self.touch();
        Ok(())
    }
    fn rename(&self, old: &[u8], newdir: &Arc<dyn Inode>, new: &[u8]) -> KResult<()> {
        let nd = newdir.as_any().downcast_ref::<TmpDir>().ok_or(EXDEV)?;
        let same = core::ptr::eq(self, nd);
        let replaced = {
            let _vfs = super::VFS_BRLOCK.write();
            let i = unsafe { self.entries_ref() }.get(old).cloned().ok_or(ENOENT)?;
            if same && old == new { return Ok(()) }
            // target checks
            let mut replaced = None;
            if let Some(t) = unsafe { nd.entries_ref() }.get(new).cloned() {
                if Arc::ptr_eq(&t, &i) { return Ok(()) }
                if i.is_dir() {
                    let td = t.as_any().downcast_ref::<TmpDir>().ok_or(ENOTDIR)?;
                    if !unsafe { td.entries_ref() }.is_empty() { return Err(ENOTEMPTY) }
                    nd.meta.write().nlink -= 1;
                    td.meta.write().nlink = 0;
                    td.unlinked.store(true, Ordering::Relaxed);
                } else if t.is_dir() { return Err(EISDIR) }
                replaced = Some(t);
            }
            // refuse moving a directory into its own subtree
            if let Some(d) = i.as_any().downcast_ref::<TmpDir>() {
                let mut p: Option<Arc<dyn Inode>> = Some(newdir.clone());
                while let Some(x) = p {
                    if core::ptr::eq(Arc::as_ptr(&x) as *const u8, d as *const TmpDir as *const u8) { return Err(EINVAL) }
                    p = x.parent();
                }
                if !same {
                    *d.parent.lock() = Arc::downgrade(newdir);
                    self.meta.write().nlink -= 1;
                    nd.meta.write().nlink += 1;
                }
            }
            let se = unsafe { self.entries_mut() };
            se.remove(old);
            self.len.store(se.by_name.len(), Ordering::Relaxed);
            let ne = unsafe { nd.entries_mut() };
            ne.insert(new.to_vec(), i);
            nd.len.store(ne.by_name.len(), Ordering::Relaxed);
            replaced
        };
        drop(replaced);
        self.touch();
        if !same { nd.touch(); }
        Ok(())
    }
    fn rename_exchange(&self, old: &[u8], newdir: &Arc<dyn Inode>, new: &[u8]) -> KResult<()> {
        let nd = newdir.as_any().downcast_ref::<TmpDir>().ok_or(EXDEV)?;
        let same = core::ptr::eq(self, nd);
        {
            let _vfs = super::VFS_BRLOCK.write();
            let a = unsafe { self.entries_ref() }.get(old).cloned().ok_or(ENOENT)?;
            let b = unsafe { nd.entries_ref() }.get(new).cloned().ok_or(ENOENT)?;
            if same && old == new { return Ok(()) }
            if !same {
                if let Some(da) = a.as_any().downcast_ref::<TmpDir>() {
                    let mut p: Option<Arc<dyn Inode>> = Some(newdir.clone());
                    while let Some(x) = p {
                        if core::ptr::eq(Arc::as_ptr(&x) as *const u8, da as *const TmpDir as *const u8) { return Err(EINVAL) }
                        p = x.parent();
                    }
                }
                if let Some(db) = b.as_any().downcast_ref::<TmpDir>() {
                    let mut p: Option<Arc<dyn Inode>> = Some(self.arc()? as Arc<dyn Inode>);
                    while let Some(x) = p {
                        if core::ptr::eq(Arc::as_ptr(&x) as *const u8, db as *const TmpDir as *const u8) { return Err(EINVAL) }
                        p = x.parent();
                    }
                }
                if let Some(da) = a.as_any().downcast_ref::<TmpDir>() {
                    *da.parent.lock() = Arc::downgrade(newdir);
                    self.meta.write().nlink -= 1;
                    nd.meta.write().nlink += 1;
                }
                if let Some(db) = b.as_any().downcast_ref::<TmpDir>() {
                    let s_arc: Arc<dyn Inode> = self.arc()?;
                    *db.parent.lock() = Arc::downgrade(&s_arc);
                    nd.meta.write().nlink -= 1;
                    self.meta.write().nlink += 1;
                }
            }
            let se = unsafe { self.entries_mut() };
            se.insert(old.to_vec(), b);
            self.len.store(se.by_name.len(), Ordering::Relaxed);
            let ne = unsafe { nd.entries_mut() };
            ne.insert(new.to_vec(), a);
            nd.len.store(ne.by_name.len(), Ordering::Relaxed);
        }
        self.touch();
        if !same { nd.touch(); }
        Ok(())
    }
    fn symlink(&self, name: &[u8], target: &[u8]) -> KResult<Arc<dyn Inode>> {
        if self.unlinked.load(Ordering::Relaxed) { return Err(ENOENT) }
        let s = {
            let _vfs = super::VFS_BRLOCK.write();
            if self.unlinked.load(Ordering::Relaxed) { return Err(ENOENT) }
            let e = unsafe { self.entries_mut() };
            if e.contains_key(name) { return Err(EEXIST) }
            let (dev, magic) = { let pm = self.meta.read(); (pm.dev, pm.magic) };
            let s: Arc<dyn Inode> = Arc::new(Symlink { meta: RawRwLock::new(Meta::new_fs(S_IFLNK | 0o777, dev, magic)), target: target.to_vec() });
            e.insert(name.to_vec(), s.clone());
            self.len.store(e.by_name.len(), Ordering::Relaxed);
            s
        };
        self.touch();
        Ok(s)
    }
    fn readdir(&self, pos: u64) -> KResult<Option<(DirEntry, u64)>> {
        if self.unlinked.load(Ordering::Relaxed) { return Ok(None) }
        match pos {
            0 => return Ok(Some((DirEntry { ino: self.ino, typ: DT_DIR, name: b".".to_vec() }, 1))),
            1 => {
                let ino = self.parent().map(|p| p.stat().ino).unwrap_or(self.ino);
                return Ok(Some((DirEntry { ino, typ: DT_DIR, name: b"..".to_vec() }, 2)));
            }
            _ => {}
        }
        let _vfs = super::VFS_BRLOCK.read();
        let e = unsafe { self.entries_ref() };
        match e.by_cookie.range(pos..).next() {
            Some((&cookie, (name, i))) => {
                let st = i.stat();
                Ok(Some((DirEntry { ino: st.ino, typ: dt_of(st.mode), name: name.clone() }, cookie + 1)))
            }
            None => Ok(None),
        }
    }
    fn readdir_batch(&self, mut pos: u64, is64: bool, dst: &mut [u8]) -> Option<KResult<(usize, u64)>> {
        if self.unlinked.load(Ordering::Relaxed) { return Some(Ok((0, pos))) }
        let mut off = 0usize;
        let emit = |dst: &mut [u8], off: &mut usize, ino: u64, next: u64, typ: u8, name: &[u8]| -> Option<()> {
            let nl = name.len();
            let reclen = if is64 { (19 + nl + 1 + 7) & !7 } else { (18 + nl + 2 + 7) & !7 };
            if *off + reclen > dst.len() { return None }
            let r = &mut dst[*off..*off + reclen];
            r[0..8].copy_from_slice(&ino.to_ne_bytes());
            r[8..16].copy_from_slice(&next.to_ne_bytes());
            r[16..18].copy_from_slice(&(reclen as u16).to_ne_bytes());
            if is64 {
                r[18] = typ;
                r[19..19 + nl].copy_from_slice(name);
                r[19 + nl..reclen].fill(0);
            } else {
                r[18..18 + nl].copy_from_slice(name);
                r[18 + nl..reclen - 1].fill(0);
                r[reclen - 1] = typ;
            }
            *off += reclen;
            Some(())
        };
        if pos == 0 {
            if emit(dst, &mut off, self.ino, 1, DT_DIR, b".").is_none() {
                return Some(Err(EINVAL));
            }
            pos = 1;
        }
        if pos == 1 {
            let ino = self.parent().map(|p| {
                if let Some(td) = p.as_any().downcast_ref::<TmpDir>() { td.ino } else { p.stat().ino }
            }).unwrap_or(self.ino);
            if emit(dst, &mut off, ino, 2, DT_DIR, b"..").is_none() {
                return Some(if off == 0 { Err(EINVAL) } else { Ok((off, pos)) });
            }
            pos = 2;
        }
        let _vfs = super::VFS_BRLOCK.read();
        let e = unsafe { self.entries_ref() };
        for (&cookie, (name, i)) in e.by_cookie.range(pos..) {
            let (ino, typ) = if let Some(tf) = i.as_any().downcast_ref::<TmpFile>() {
                (tf.ino, DT_REG)
            } else if let Some(td) = i.as_any().downcast_ref::<TmpDir>() {
                (td.ino, DT_DIR)
            } else {
                let st = i.stat();
                (st.ino, dt_of(st.mode))
            };
            if emit(dst, &mut off, ino, cookie + 1, typ, name).is_none() {
                return Some(if off == 0 { Err(EINVAL) } else { Ok((off, pos)) });
            }
            pos = cookie + 1;
        }
        Some(Ok((off, pos)))
    }
    fn parent(&self) -> Option<Arc<dyn Inode>> { self.parent.lock().upgrade() }
    meta_ops!();
}

// ---------------- symlinks ----------------

pub struct Symlink { pub meta: RawRwLock<Meta>, target: Vec<u8> }
impl Symlink {
    pub fn new(target: &[u8]) -> Arc<Self> { Arc::new(Symlink { meta: RawRwLock::new(Meta::new(S_IFLNK | 0o777)), target: target.to_vec() }) }
}
impl Inode for Symlink {
    fn stat(&self) -> Stat { self.meta.read().stat(self.target.len() as u64) }
    fn readlink(&self) -> KResult<Vec<u8>> { Ok(self.target.clone()) }
    fn kind(&self) -> u32 { S_IFLNK }
    meta_ops!();
}

// ---------------- device nodes (mknod) ----------------

pub struct DevNode { pub meta: RawRwLock<Meta> }
impl Inode for DevNode {
    fn stat(&self) -> Stat { self.meta.read().stat(0) }
    fn open_target(self: Arc<Self>) -> Option<KResult<Arc<dyn Inode>>> {
        let m = self.meta.read();
        match m.mode & S_IFMT {
            S_IFCHR => Some(super::dev::open_chr(m.rdev)),
            S_IFBLK => Some(crate::blk::open_blk(m.rdev)),
            _ => Some(Err(ENXIO)),
        }
    }
    meta_ops!();
}
