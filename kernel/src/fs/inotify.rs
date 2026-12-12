//! Linux `inotify` implementation (`inotify_init`, `inotify_init1`,
//! `inotify_add_watch`, `inotify_rm_watch`) with zero-overhead fast path when
//! no watches exist (`ACTIVE_WATCHES == 0`).
#![deny(unsafe_code)]
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
};
use crate::{
    errno::*,
    fs::{
        alloc_ino, File, Inode, IoBuf, Stat, O_CLOEXEC, O_NONBLOCK, O_RDONLY,
        POLLIN, POLLRDNORM, S_IFDIR, S_IFMT,
    },
    mm::uaccess::{copy_to_user, read_cstr},
    sync::SpinLock,
    task::{current, wait::{wait_until, WaitQueue}},
};

pub const IN_ACCESS: u32        = 0x0000_0001;
pub const IN_MODIFY: u32        = 0x0000_0002;
pub const IN_ATTRIB: u32        = 0x0000_0004;
pub const IN_CLOSE_WRITE: u32   = 0x0000_0008;
pub const IN_CLOSE_NOWRITE: u32 = 0x0000_0010;
pub const IN_OPEN: u32          = 0x0000_0020;
pub const IN_MOVED_FROM: u32    = 0x0000_0040;
pub const IN_MOVED_TO: u32      = 0x0000_0080;
pub const IN_CREATE: u32        = 0x0000_0100;
pub const IN_DELETE: u32        = 0x0000_0200;
pub const IN_DELETE_SELF: u32   = 0x0000_0400;
pub const IN_MOVE_SELF: u32     = 0x0000_0800;
pub const IN_Q_OVERFLOW: u32    = 0x0000_4000;
pub const IN_IGNORED: u32       = 0x0000_8000;
pub const IN_ONLYDIR: u32       = 0x0100_0000;
pub const IN_DONT_FOLLOW: u32   = 0x0200_0000;
pub const IN_EXCL_UNLINK: u32   = 0x0400_0000;
pub const IN_MASK_CREATE: u32   = 0x1000_0000;
pub const IN_MASK_ADD: u32      = 0x2000_0000;
pub const IN_ISDIR: u32         = 0x4000_0000;
pub const IN_ONESHOT: u32       = 0x8000_0000;

const IN_ALL_EVENTS: u32 = 0x0000_0fff;
const MAX_QUEUED_EVENTS: usize = 16384;
const FIONREAD: u32 = 0x541B;

/// Global count of active watches; VFS hot paths skip locking when 0.
static ACTIVE_WATCHES: AtomicUsize = AtomicUsize::new(0);
static NEXT_COOKIE: AtomicU32 = AtomicU32::new(1);

#[inline]
pub fn has_watches() -> bool {
    ACTIVE_WATCHES.load(Ordering::Relaxed) != 0
}

#[inline]
pub fn next_cookie() -> u32 {
    let c = NEXT_COOKIE.fetch_add(1, Ordering::Relaxed);
    if c == 0 { NEXT_COOKIE.fetch_add(1, Ordering::Relaxed) } else { c }
}

type Key = (u64, u64); // (dev, ino)

struct WatchEntry {
    fd: Weak<InotifyFd>,
    wd: i32,
    mask: u32,
}

static REGISTRY: SpinLock<BTreeMap<Key, Vec<WatchEntry>>> = SpinLock::new(BTreeMap::new());

struct Event {
    wd: i32,
    mask: u32,
    cookie: u32,
    name: Vec<u8>,
}

impl Event {
    fn padded_name_len(&self) -> usize {
        if self.name.is_empty() { 0 } else { (self.name.len() + 1 + 15) & !15 }
    }
    fn wire_len(&self) -> usize {
        16 + self.padded_name_len()
    }
    fn encode(&self, out: &mut Vec<u8>) {
        let len = self.padded_name_len() as u32;
        out.extend_from_slice(&self.wd.to_ne_bytes());
        out.extend_from_slice(&self.mask.to_ne_bytes());
        out.extend_from_slice(&self.cookie.to_ne_bytes());
        out.extend_from_slice(&len.to_ne_bytes());
        if len > 0 {
            out.extend_from_slice(&self.name);
            let pad = len as usize - self.name.len();
            out.resize(out.len() + pad, 0);
        }
    }
}

struct State {
    next_wd: i32,
    watches: BTreeMap<i32, (Key, u32)>,
    key_to_wd: BTreeMap<Key, i32>,
    queue: VecDeque<Event>,
    queued_bytes: usize,
}

pub struct InotifyFd {
    self_weak: Weak<InotifyFd>,
    st: SpinLock<State>,
    wq: WaitQueue,
    ino: u64,
}

impl InotifyFd {
    fn push_event(&self, ev: Event) {
        let mut s = self.st.lock();
        if s.queue.len() >= MAX_QUEUED_EVENTS {
            if s.queue.back().map(|e| e.mask != IN_Q_OVERFLOW).unwrap_or(true) {
                let ov = Event { wd: -1, mask: IN_Q_OVERFLOW, cookie: 0, name: Vec::new() };
                s.queued_bytes += ov.wire_len();
                s.queue.push_back(ov);
            }
        } else {
            s.queued_bytes += ev.wire_len();
            s.queue.push_back(ev);
        }
        drop(s);
        self.wq.wake_all();
    }
}

impl Drop for InotifyFd {
    fn drop(&mut self) {
        let keys: Vec<(Key, i32)> = {
            let s = self.st.lock();
            s.watches.iter().map(|(&wd, &(k, _))| (k, wd)).collect()
        };
        if keys.is_empty() { return }
        let mut reg = REGISTRY.lock();
        let mut removed = 0usize;
        for (k, wd) in keys {
            if let Some(list) = reg.get_mut(&k) {
                let before = list.len();
                list.retain(|e| e.wd != wd || e.fd.strong_count() > 0);
                removed += before - list.len();
                if list.is_empty() { reg.remove(&k); }
            }
        }
        if removed > 0 {
            ACTIVE_WATCHES.fetch_sub(removed, Ordering::Relaxed);
        }
    }
}

impl Inode for InotifyFd {
    fn stat(&self) -> Stat {
        Stat { dev: 11, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() }
    }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        let cap = buf.len();
        let out: Vec<u8> = wait_until(&[&self.wq], None, || {
            let mut s = self.st.lock();
            if let Some(front) = s.queue.front() {
                if front.wire_len() > cap {
                    return Some(Err(EINVAL));
                }
                let mut bytes = Vec::new();
                while let Some(ev) = s.queue.front() {
                    if bytes.len() + ev.wire_len() > cap { break }
                    let Some(ev) = s.queue.pop_front() else { break };
                    s.queued_bytes = s.queued_bytes.saturating_sub(ev.wire_len());
                    ev.encode(&mut bytes);
                }
                Some(Ok(bytes))
            } else if nb {
                Some(Err(EAGAIN))
            } else {
                None
            }
        })??;
        buf.put(0, &out)?;
        Ok(out.len())
    }
    fn poll(&self, _f: &File) -> u32 {
        if !self.st.lock().queue.is_empty() { POLLIN | POLLRDNORM } else { 0 }
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if cmd == FIONREAD {
            let n = self.st.lock().queued_bytes.min(i32::MAX as usize) as i32;
            copy_to_user(arg, &n.to_ne_bytes())?;
            return Ok(0);
        }
        Err(ENOTTY)
    }
    fn as_any(&self) -> &dyn Any { self }
}

/// Emit an inotify event on the inode identified by `key = (dev, ino)`.
pub fn notify(key: Key, mask: u32, cookie: u32, name: &[u8]) {
    if !has_watches() { return }
    let targets: Vec<(Arc<InotifyFd>, i32, bool)> = {
        let mut reg = REGISTRY.lock();
        let Some(list) = reg.get_mut(&key) else { return };
        let mut out = Vec::new();
        let mut removed = 0usize;
        list.retain(|w| {
            let Some(fd) = w.fd.upgrade() else {
                removed += 1;
                return false;
            };
            if (w.mask & mask & IN_ALL_EVENTS) != 0 {
                let oneshot = (w.mask & IN_ONESHOT) != 0;
                out.push((fd, w.wd, oneshot));
                if oneshot {
                    removed += 1;
                    return false;
                }
            }
            true
        });
        if list.is_empty() { reg.remove(&key); }
        if removed > 0 { ACTIVE_WATCHES.fetch_sub(removed, Ordering::Relaxed); }
        out
    };
    for (fd, wd, oneshot) in targets {
        fd.push_event(Event { wd, mask, cookie, name: name.to_vec() });
        if oneshot {
            let mut s = fd.st.lock();
            if let Some((k, _)) = s.watches.remove(&wd) {
                s.key_to_wd.remove(&k);
            }
            drop(s);
            fd.push_event(Event { wd, mask: IN_IGNORED, cookie: 0, name: Vec::new() });
        }
    }
}

pub fn notify_inode(inode: &Arc<dyn Inode>, mask: u32, cookie: u32, name: &[u8]) {
    if !has_watches() { return }
    let st = inode.stat();
    notify((st.dev, st.ino), mask, cookie, name);
}

pub fn sys_inotify_init1(flags: u32) -> KResult<i64> {
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 { return Err(EINVAL) }
    let node = Arc::new_cyclic(|w| InotifyFd {
        self_weak: w.clone(),
        st: SpinLock::new(State {
            next_wd: 1,
            watches: BTreeMap::new(),
            key_to_wd: BTreeMap::new(),
            queue: VecDeque::new(),
            queued_bytes: 0,
        }),
        wq: WaitQueue::new(),
        ino: alloc_ino(),
    });
    let f = File::new(node, O_RDONLY | (flags & O_NONBLOCK), b"anon_inode:inotify".to_vec())?;
    Ok(current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)? as i64)
}

pub fn sys_inotify_add_watch(fd: i32, pathname: u64, mask: u32) -> KResult<i64> {
    if (mask & IN_ALL_EVENTS) == 0 { return Err(EINVAL) }
    if (mask & IN_MASK_ADD) != 0 && (mask & IN_MASK_CREATE) != 0 { return Err(EINVAL) }
    let file = current().fdt().lock().get(fd)?;
    let inotify = file.inode.as_any().downcast_ref::<InotifyFd>().ok_or(EINVAL)?;
    let path = read_cstr(pathname, 4096)?;
    let follow = (mask & IN_DONT_FOLLOW) == 0;
    let (target, _) = crate::fs::resolve(None, &path, follow)?;
    let st = target.stat();
    if (mask & IN_ONLYDIR) != 0 && (st.mode & S_IFMT) != S_IFDIR {
        return Err(ENOTDIR);
    }
    let key = (st.dev, st.ino);
    let mut s = inotify.st.lock();
    let (wd, new_mask, is_new) = if let Some(&existing_wd) = s.key_to_wd.get(&key) {
        if (mask & IN_MASK_CREATE) != 0 { return Err(EEXIST) }
        let entry = s.watches.get_mut(&existing_wd).ok_or(ENOENT)?;
        let m = if (mask & IN_MASK_ADD) != 0 { entry.1 | mask } else { mask };
        entry.1 = m;
        (existing_wd, m, false)
    } else {
        let wd = s.next_wd;
        s.next_wd = s.next_wd.wrapping_add(1).max(1);
        s.watches.insert(wd, (key, mask));
        s.key_to_wd.insert(key, wd);
        (wd, mask, true)
    };
    drop(s);

    let mut reg = REGISTRY.lock();
    let list = reg.entry(key).or_default();
    if is_new {
        list.push(WatchEntry { fd: inotify.self_weak.clone(), wd, mask: new_mask });
        ACTIVE_WATCHES.fetch_add(1, Ordering::Relaxed);
    } else {
        for e in list.iter_mut() {
            if e.wd == wd && Weak::ptr_eq(&e.fd, &inotify.self_weak) {
                e.mask = new_mask;
            }
        }
    }
    Ok(wd as i64)
}

pub fn sys_inotify_rm_watch(fd: i32, wd: i32) -> KResult<i64> {
    let file = current().fdt().lock().get(fd)?;
    let inotify = file.inode.as_any().downcast_ref::<InotifyFd>().ok_or(EINVAL)?;
    let key = {
        let mut s = inotify.st.lock();
        let Some((k, _)) = s.watches.remove(&wd) else { return Err(EINVAL) };
        s.key_to_wd.remove(&k);
        k
    };
    let mut reg = REGISTRY.lock();
    if let Some(list) = reg.get_mut(&key) {
        let before = list.len();
        list.retain(|e| !(e.wd == wd && Weak::ptr_eq(&e.fd, &inotify.self_weak)));
        let removed = before - list.len();
        if removed > 0 { ACTIVE_WATCHES.fetch_sub(removed, Ordering::Relaxed); }
        if list.is_empty() { reg.remove(&key); }
    }
    drop(reg);
    inotify.push_event(Event { wd, mask: IN_IGNORED, cookie: 0, name: Vec::new() });
    Ok(0)
}
