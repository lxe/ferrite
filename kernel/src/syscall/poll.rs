//! poll/select/epoll, eventfd, timerfd, signalfd.
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::Ordering;
use crate::errno::*;
use crate::fs::*;
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::{current, current_arc, wait::{wait_until, WaitQueue}};
use super::fs::{file, with_file};
use super::R;

/// Woken whenever a signal is sent (signalfd readiness).
pub static SIGNAL_WQ: WaitQueue = WaitQueue::new();
static NEVER: WaitQueue = WaitQueue::new();

fn timeout_deadline(ms: i64) -> Option<u64> { if ms < 0 { None } else { Some(crate::time::now() + ms as u64 * 1_000_000) } }
fn ts_deadline(addr: u64) -> KResult<Option<u64>> {
    if addr == 0 { return Ok(None) }
    let t: [i64; 2] = uaccess::read(addr)?;
    if t[0] < 0 || t[1] < 0 || t[1] >= 1_000_000_000 { return Err(EINVAL) }
    Ok(Some(crate::time::now().saturating_add(t[0] as u64 * 1_000_000_000 + t[1] as u64)))
}

/// Core wait: returns per-entry revents once any is ready, the deadline passes, or a signal arrives.
fn wait_ready(files: &[Option<Arc<File>>], events: &[u32], deadline: Option<u64>) -> KResult<Vec<u32>> {
    let mut wqs: Vec<&WaitQueue> = Vec::new();
    for f in files.iter().flatten() { if let Some(q) = f.inode.wait_queue() { wqs.push(q); } }
    if wqs.is_empty() { wqs.push(&NEVER); }
    let check = || {
        let mut any = false;
        let r: Vec<u32> = files.iter().zip(events).map(|(f, &ev)| match f {
            None => POLLNVAL,
            Some(f) => { let m = f.inode.poll(f) & (ev | POLLERR | POLLHUP | POLLNVAL); if m != 0 { any = true; } m }
        }).collect();
        (any, r)
    };
    let (any, r) = check();
    if any { return Ok(r) }
    if current().signal_pending() { return Err(ERESTARTNOHAND) }
    if deadline.map(|d| d <= crate::time::now()).unwrap_or(false) { return Ok(r) }
    match wait_until(&wqs, deadline, || { let (a, r) = check(); if a { Some(r) } else { None } }) {
        Ok(r) => Ok(r),
        Err(ETIMEDOUT) => Ok(check().1),
        Err(_) => Err(ERESTARTNOHAND),
    }
}

fn do_poll(fds: u64, n: u32, deadline: Option<u64>) -> R {
    if n > 65536 { return Err(EINVAL) }
    let nu = n as usize;
    // Fast zero-alloc stack path for <= 128 fds when the task's FdTable is unshared:
    // single copy_from_user, lock-free `&File` poll, single copy_to_user when ready or non-blocking.
    let cur = current();
    if nu > 0 && nu <= 128 && !cur.files_shared.load(Ordering::Acquire) {
        let mut raw_uninit = core::mem::MaybeUninit::<[u8; 1024]>::uninit();
        let raw = unsafe { &mut (&mut *raw_uninit.as_mut_ptr())[..nu * 8] };
        uaccess::copy_from_user(raw, fds)?;
        let tbl = unsafe { &*cur.fdt().data_ptr() };
        let mut cnt = 0i64;
        for i in 0..nu {
            let off = i * 8;
            let fd = i32::from_ne_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
            let ev = u16::from_ne_bytes([raw[off + 4], raw[off + 5]]) as u32;
            let rev: u16 = if fd < 0 {
                0
            } else {
                match tbl.get_ref(fd) {
                    Ok(f) => (f.inode.poll(f) & (ev | POLLERR | POLLHUP | POLLNVAL)) as u16,
                    Err(_) => POLLNVAL as u16,
                }
            };
            if rev != 0 { cnt += 1; }
            raw[off + 6..off + 8].copy_from_slice(&rev.to_ne_bytes());
        }
        if cnt > 0 || deadline.map(|d| d <= crate::time::now()).unwrap_or(false) {
            uaccess::copy_to_user(fds, raw)?;
            return Ok(cnt);
        }
        if cur.signal_pending() { return Err(ERESTARTNOHAND) }
    }
    let mut ents: Vec<(i32, u16, u16)> = Vec::with_capacity(nu);
    if nu > 0 {
        let mut raw = alloc::vec![0u8; nu * 8];
        uaccess::copy_from_user(&mut raw, fds)?;
        for i in 0..nu {
            let off = i * 8;
            ents.push((
                i32::from_ne_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]),
                u16::from_ne_bytes([raw[off + 4], raw[off + 5]]),
                0,
            ));
        }
    }
    let files: Vec<Option<Arc<File>>> = ents.iter().map(|e| if e.0 < 0 { None } else { file(e.0).ok() }).collect();
    let events: Vec<u32> = ents.iter().map(|e| e.1 as u32).collect();
    // negative fds are ignored (revents 0), not POLLNVAL
    let r = wait_ready(&files, &events, deadline)?;
    let mut cnt = 0;
    if nu > 0 {
        let mut raw = alloc::vec![0u8; nu * 8];
        for (i, e) in ents.iter().enumerate() {
            let rev = if e.0 < 0 { 0 } else { r[i] } as u16;
            if rev != 0 { cnt += 1; }
            let off = i * 8;
            raw[off..off + 4].copy_from_slice(&e.0.to_ne_bytes());
            raw[off + 4..off + 6].copy_from_slice(&e.1.to_ne_bytes());
            raw[off + 6..off + 8].copy_from_slice(&rev.to_ne_bytes());
        }
        uaccess::copy_to_user(fds, &raw)?;
    }
    Ok(cnt)
}

pub fn sys_poll(fds: u64, n: u32, ms: i64) -> R { do_poll(fds, n, timeout_deadline(ms)) }

fn with_sigmask<T>(mask: u64, f: impl FnOnce() -> KResult<T>) -> KResult<T> {
    let cur = current();
    if mask == 0 { return f() }
    let m: u64 = uaccess::read(mask)?;
    let old = { let mut g = cur.sig.lock(); let o = g.mask; g.mask = m & !crate::task::signal::UNBLOCKABLE; o };
    cur.kick_signals();
    let r = f();
    let mut g = cur.sig.lock();
    if matches!(r, Err(ERESTARTNOHAND) | Err(EINTR)) { g.saved_mask = Some(old); } else { g.mask = old; }
    r
}

pub fn sys_ppoll(fds: u64, n: u32, tmo: u64, mask: u64, _sz: u64) -> R {
    let d = ts_deadline(tmo)?;
    with_sigmask(mask, || do_poll(fds, n, d))
}

fn do_select(n: i32, rd: u64, wr: u64, ex: u64, deadline: Option<u64>) -> R {
    if n < 0 || n > 1024 { return Err(EINVAL) }
    let words = (n as usize).div_ceil(64);
    let load = |a: u64| -> KResult<Vec<u64>> { let mut v = alloc::vec![0u64; words]; if a != 0 { for i in 0..words { v[i] = uaccess::read(a + i as u64 * 8)?; } } Ok(v) };
    let (r, w, e) = (load(rd)?, load(wr)?, load(ex)?);
    let mut fds = Vec::new(); let mut files = Vec::new(); let mut evs = Vec::new();
    for fd in 0..n as usize {
        let (bi, bb) = (fd / 64, 1u64 << (fd % 64));
        let mut ev = 0;
        if r[bi] & bb != 0 { ev |= POLLIN | POLLHUP; }
        if w[bi] & bb != 0 { ev |= POLLOUT; }
        if e[bi] & bb != 0 { ev |= POLLPRI; }
        if ev == 0 { continue }
        let f = file(fd as i32).map_err(|_| EBADF)?;
        fds.push(fd); files.push(Some(f)); evs.push(ev);
    }
    let res = wait_ready(&files, &evs, deadline)?;
    let (mut ro, mut wo, mut eo) = (alloc::vec![0u64; words], alloc::vec![0u64; words], alloc::vec![0u64; words]);
    let mut cnt = 0;
    for (i, &fd) in fds.iter().enumerate() {
        let (bi, bb) = (fd / 64, 1u64 << (fd % 64));
        let m = res[i];
        if r[bi] & bb != 0 && m & (POLLIN | POLLHUP | POLLERR) != 0 { ro[bi] |= bb; cnt += 1; }
        if w[bi] & bb != 0 && m & (POLLOUT | POLLERR) != 0 { wo[bi] |= bb; cnt += 1; }
        if e[bi] & bb != 0 && m & POLLPRI != 0 { eo[bi] |= bb; cnt += 1; }
    }
    let store = |a: u64, v: &Vec<u64>| -> KResult<()> { if a != 0 { for i in 0..words { uaccess::write(a + i as u64 * 8, &v[i])?; } } Ok(()) };
    store(rd, &ro)?; store(wr, &wo)?; store(ex, &eo)?;
    Ok(cnt)
}

pub fn sys_select(n: i32, rd: u64, wr: u64, ex: u64, tv: u64) -> R {
    let d = if tv == 0 { None } else { let t: [i64; 2] = uaccess::read(tv)?; if t[0] < 0 || t[1] < 0 { return Err(EINVAL) } Some(crate::time::now() + t[0] as u64 * 1_000_000_000 + t[1] as u64 * 1000) };
    let r = do_select(n, rd, wr, ex, d);
    if let (Some(d), true) = (d, tv != 0) { let left = d.saturating_sub(crate::time::now()); let _ = uaccess::write(tv, &[(left / 1_000_000_000) as i64, ((left % 1_000_000_000) / 1000) as i64]); }
    r
}
pub fn sys_pselect6(n: i32, rd: u64, wr: u64, ex: u64, tmo: u64, sig: u64) -> R {
    let d = ts_deadline(tmo)?;
    let mask = if sig != 0 { let s: [u64; 2] = uaccess::read(sig)?; s[0] } else { 0 };
    with_sigmask(mask, || do_select(n, rd, wr, ex, d))
}

// ---------------- epoll ----------------

/// An epoll registration. It holds the file weakly, like Linux: closing the
/// last descriptor of a watched file closes it and drops the registration.
struct Interest { file: Weak<File>, events: u32, data: u64, disabled: bool, seen: u64, in_ready: bool }
struct EpollInner {
    items: BTreeMap<i32, Interest>,
    ready: VecDeque<i32>,
    /// Watched fds whose inode has no WaitQueue (polled directly; empty in the common case).
    always_poll: Vec<i32>,
}
const EPOLLET: u32 = 1 << 31;
pub struct Epoll { inner: SpinLock<EpollInner>, wq: WaitQueue, ino: u64, me: Weak<Epoll> }

impl Epoll {
    /// Called by a watched inode's `WaitQueue` when its readiness changes.
    pub fn notify_ready(&self, fd: i32) {
        let found = {
            let mut st = self.inner.lock();
            if let Some(it) = st.items.get_mut(&fd) {
                if !it.in_ready {
                    it.in_ready = true;
                    st.ready.push_back(fd);
                }
                true
            } else {
                false
            }
        };
        if found { self.wq.wake_all(); }
    }
    fn arc(&self) -> Option<Arc<Epoll>> { self.me.upgrade() }
}

impl Inode for Epoll {
    fn stat(&self) -> Stat { Stat { dev: 11, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn poll(&self, _f: &File) -> u32 {
        // Snapshot candidate files under `inner`, then drop the lock before calling
        // `inode.poll()` to avoid AB-BA deadlocks with `WaitQueue::wake_all -> Epoll::notify_ready`.
        let mut stack: [Option<(Arc<File>, u32)>; 32] = [const { None }; 32];
        let mut nstack = 0usize;
        let mut heap: Vec<(Arc<File>, u32)> = Vec::new();
        {
            let st = self.inner.lock();
            for &fd in st.ready.iter().chain(st.always_poll.iter()) {
                if let Some(it) = st.items.get(&fd) {
                    if it.disabled { continue }
                    if let Some(f) = it.file.upgrade() {
                        if nstack < stack.len() {
                            stack[nstack] = Some((f, it.events));
                            nstack += 1;
                        } else {
                            heap.push((f, it.events));
                        }
                    }
                }
            }
        }
        for slot in &mut stack[..nstack] {
            if let Some((f, ev)) = slot.take() {
                if f.inode.poll(&f) & ev != 0 { return POLLIN }
            }
        }
        for (f, ev) in heap {
            if f.inode.poll(&f) & ev != 0 { return POLLIN }
        }
        0
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn as_any(&self) -> &dyn Any { self }
}

pub fn sys_epoll_create1(flags: u32) -> R {
    if flags & !O_CLOEXEC != 0 { return Err(EINVAL) }
    let e = Arc::new_cyclic(|me: &Weak<Epoll>| Epoll {
        inner: SpinLock::new(EpollInner { items: BTreeMap::new(), ready: VecDeque::new(), always_poll: Vec::new() }),
        wq: WaitQueue::new(),
        ino: alloc_ino(),
        me: me.clone(),
    });
    let f = File::new(e, O_RDWR, b"anon_inode:[eventpoll]".to_vec())?;
    Ok(current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)? as i64)
}

fn epoll_of(fd: i32) -> KResult<Arc<File>> {
    let f = file(fd)?;
    if f.inode.as_any().downcast_ref::<Epoll>().is_none() { return Err(EINVAL) }
    Ok(f)
}

/// Check if adding `target` into `root_ino` would form a cycle or exceed Linux's max nesting depth (5).
fn epoll_would_loop(root_ino: u64, target: &Epoll, depth: u32) -> bool {
    if target.ino == root_ino || depth >= 5 { return true }
    let children: Vec<Arc<File>> = target.inner.lock().items.values().filter_map(|it| it.file.upgrade()).collect();
    for f in children {
        if let Some(sub) = f.inode.as_any().downcast_ref::<Epoll>() {
            if epoll_would_loop(root_ino, sub, depth + 1) { return true }
        }
    }
    false
}

pub fn sys_epoll_ctl(epfd: i32, op: i32, fd: i32, ev: u64) -> R {
    let ef = epoll_of(epfd)?;
    let ep = ef.inode.as_any().downcast_ref::<Epoll>().ok_or(EINVAL)?;
    let target = file(fd)?;
    if fd == epfd || Arc::ptr_eq(&ef.inode, &target.inode) { return Err(EINVAL) }
    if target.inode.mode() & S_IFMT == S_IFREG || target.inode.is_dir() { return Err(EPERM) }
    if op == 1 {
        if let Some(sub) = target.inode.as_any().downcast_ref::<Epoll>() {
            if epoll_would_loop(ep.ino, sub, 1) { return Err(ELOOP) }
        }
    }
    match op {
        1 | 3 => {
            let e: [u8; 12] = uaccess::read(ev)?;
            let events = u32::from_ne_bytes([e[0], e[1], e[2], e[3]]);
            let data = u64::from_ne_bytes([e[4], e[5], e[6], e[7], e[8], e[9], e[10], e[11]]);
            let seen = target.inode.wait_queue().map(|w| w.generation().wrapping_sub(1)).unwrap_or(0);
            {
                let mut st = ep.inner.lock();
                if let Some(existing) = st.items.get(&fd) {
                    if existing.file.strong_count() == 0 { st.items.remove(&fd); }
                }
                if op == 1 && st.items.contains_key(&fd) { return Err(EEXIST) }
                if op == 3 && !st.items.contains_key(&fd) { return Err(ENOENT) }
                let was_ready = st.items.get(&fd).map(|it| it.in_ready).unwrap_or(false);
                st.items.insert(fd, Interest {
                    file: Arc::downgrade(&target),
                    events: events | POLLERR | POLLHUP,
                    data,
                    disabled: false,
                    seen,
                    in_ready: true,
                });
                if !was_ready && !st.ready.contains(&fd) { st.ready.push_back(fd); }
                if target.inode.wait_queue().is_none() && !st.always_poll.contains(&fd) {
                    st.always_poll.push(fd);
                }
            }
            if op == 1 {
                if let (Some(wq), Some(ep_arc)) = (target.inode.wait_queue(), ep.arc()) {
                    wq.add_epoll(&ep_arc, fd);
                }
            }
        }
        2 => {
            let removed = {
                let mut st = ep.inner.lock();
                st.always_poll.retain(|&x| x != fd);
                st.ready.retain(|&x| x != fd);
                st.items.remove(&fd)
            };
            let old = removed.ok_or(ENOENT)?;
            if let Some(f) = old.file.upgrade() {
                if let Some(wq) = f.inode.wait_queue() { wq.remove_epoll(ep, fd); }
            }
        }
        _ => return Err(EINVAL),
    }
    ep.wq.wake_all();
    Ok(0)
}

pub fn sys_epoll_pwait(epfd: i32, evs: u64, max: i32, ms: i64, mask: u64) -> R {
    epoll_wait_deadline(epfd, evs, max, timeout_deadline(ms), mask)
}
pub fn sys_epoll_pwait2(epfd: i32, evs: u64, max: i32, tmo: u64, mask: u64) -> R {
    let d = ts_deadline(tmo)?;
    epoll_wait_deadline(epfd, evs, max, d, mask)
}

fn epoll_collect_into(ep: &Epoll, max: usize, out: &mut [(u32, u64)]) -> usize {
    const EPOLLONESHOT: u32 = 1 << 30;
    let limit = max.min(out.len());
    // Phase 1: pop ready candidates under `ep.inner.lock()` and clear `in_ready`.
    // Any concurrent `notify_ready(fd)` while we poll without the lock will see
    // `!in_ready` and re-queue `fd`, so no wakeup can be lost and we never hold
    // `ep.inner` across `f.inode.poll(&f)` (preventing AB-BA deadlocks with
    // `NET.lock()`, pipe/socket locks, etc.).
    type Cand = (i32, Arc<File>, u32, u64, u64);
    let mut cand_stack: [Option<Cand>; 64] = [const { None }; 64];
    let mut ncand = 0usize;
    let mut cand_heap: Vec<Cand> = Vec::new();
    {
        let mut st = ep.inner.lock();
        if !st.always_poll.is_empty() {
            let mut i = 0;
            while i < st.always_poll.len() {
                let fd = st.always_poll[i];
                let keep = if let Some(it) = st.items.get_mut(&fd) {
                    if it.file.strong_count() == 0 {
                        false
                    } else {
                        if !it.in_ready { it.in_ready = true; st.ready.push_back(fd); }
                        true
                    }
                } else { false };
                if keep { i += 1; } else { st.always_poll.swap_remove(i); st.items.remove(&fd); }
            }
        }
        let to_scan = st.ready.len();
        for _ in 0..to_scan {
            let Some(fd) = st.ready.pop_front() else { break };
            let Some(it) = st.items.get_mut(&fd) else { continue };
            it.in_ready = false;
            let Some(f) = it.file.upgrade() else {
                st.items.remove(&fd);
                continue;
            };
            if it.disabled { continue }
            let item = (fd, f, it.events, it.data, it.seen);
            if ncand < cand_stack.len() {
                cand_stack[ncand] = Some(item);
                ncand += 1;
            } else {
                cand_heap.push(item);
            }
        }
    }
    if ncand == 0 && cand_heap.is_empty() {
        return 0;
    }

    // Phase 2: poll each candidate WITHOUT holding `ep.inner.lock()`.
    // Store poll results without writing to `out` yet; Phase 3 commits to `out`
    // only for items that are still live (not deleted/modified concurrently) and
    // deduplicates per-fd so `epoll_wait` never returns the same fd twice in one batch.
    type Polled = (i32, Arc<File>, u32, u64, u32, u64); // (fd, file, events, data, ready_mask, new_seen)
    let mut polled_stack: [Option<Polled>; 64] = [const { None }; 64];
    let mut npolled = 0usize;
    let mut polled_heap: Vec<Polled> = Vec::new();
    let mut requeue_stack = [0i32; 64];
    let mut nreq = 0usize;
    let mut requeue_heap: Vec<i32> = Vec::new();
    let mut push_requeue = |fd: i32| {
        if nreq < requeue_stack.len() { requeue_stack[nreq] = fd; nreq += 1; } else { requeue_heap.push(fd); }
    };

    let mut ready_count = 0usize;
    let mut process = |cand: Cand| {
        let (fd, f, events, data, seen) = cand;
        if ready_count >= limit {
            push_requeue(fd);
            return;
        }
        let r = f.inode.poll(&f) & events;
        if r == 0 { return }
        let mut new_seen = seen;
        if events & EPOLLET != 0 {
            let g = f.inode.wait_queue().map(|w| w.generation()).unwrap_or(seen.wrapping_add(1));
            if g == seen { return }
            new_seen = g;
        }
        ready_count += 1;
        let item = (fd, f, events, data, r, new_seen);
        if npolled < polled_stack.len() {
            polled_stack[npolled] = Some(item);
            npolled += 1;
        } else {
            polled_heap.push(item);
        }
    };
    for slot in &mut cand_stack[..ncand] {
        if let Some(c) = slot.take() { process(c); }
    }
    for c in cand_heap {
        process(c);
    }

    // Phase 3: under `ep.inner.lock()`, commit only still-live entries to `out`
    // and re-arm level-triggered / overflow items without duplicates.
    let mut n = 0usize;
    if npolled > 0 || !polled_heap.is_empty() || nreq > 0 || !requeue_heap.is_empty() {
        let mut st = ep.inner.lock();
        let mut commit = |(fd, f, events, data, r, new_seen): Polled| {
            if n >= limit {
                if let Some(it) = st.items.get_mut(&fd) {
                    if !it.disabled && !it.in_ready {
                        it.in_ready = true;
                        st.ready.push_back(fd);
                    }
                }
                return;
            }
            let Some(it) = st.items.get_mut(&fd) else { return };
            if it.disabled || it.data != data { return }
            let Some(cur_f) = it.file.upgrade() else {
                st.items.remove(&fd);
                return;
            };
            if !Arc::ptr_eq(&cur_f, &f) { return }
            if events & EPOLLET != 0 {
                it.seen = new_seen;
            }
            out[n] = (r, it.data);
            n += 1;
            if it.events & EPOLLONESHOT != 0 {
                it.disabled = true;
            } else if it.events & EPOLLET == 0 && !it.in_ready {
                it.in_ready = true;
                st.ready.push_back(fd);
            }
        };
        for slot in &mut polled_stack[..npolled] {
            if let Some(p) = slot.take() { commit(p); }
        }
        for p in polled_heap { commit(p); }
        for &fd in &requeue_stack[..nreq] {
            if let Some(it) = st.items.get_mut(&fd) {
                if !it.disabled && !it.in_ready {
                    it.in_ready = true;
                    st.ready.push_back(fd);
                }
            }
        }
        for fd in requeue_heap {
            if let Some(it) = st.items.get_mut(&fd) {
                if !it.disabled && !it.in_ready {
                    it.in_ready = true;
                    st.ready.push_back(fd);
                }
            }
        }
    }
    n
}

fn epoll_wait_deadline(epfd: i32, evs: u64, max: i32, deadline: Option<u64>, mask: u64) -> R {
    if max <= 0 { return Err(EINVAL) }
    let maxu = (max as usize).min(4096);
    // Fast zero-alloc path when mask == 0 and maxu <= 64 and ready immediately (O(ready), zero heap alloc!)
    if mask == 0 && maxu <= 64 {
        let fast = with_file(epfd, |ef| {
            let ep = ef.inode.as_any().downcast_ref::<Epoll>().ok_or(EINVAL)?;
            let mut out_uninit = core::mem::MaybeUninit::<[(u32, u64); 64]>::uninit();
            let out = unsafe { &mut (&mut *out_uninit.as_mut_ptr())[..maxu] };
            let n = epoll_collect_into(ep, maxu, out);
            if n > 0 {
                let mut raw_uninit = core::mem::MaybeUninit::<[u8; 64 * 12]>::uninit();
                let raw = unsafe { &mut (&mut *raw_uninit.as_mut_ptr())[..n * 12] };
                for i in 0..n {
                    let off = i * 12;
                    raw[off..off + 4].copy_from_slice(&out[i].0.to_ne_bytes());
                    raw[off + 4..off + 12].copy_from_slice(&out[i].1.to_ne_bytes());
                }
                uaccess::copy_to_user(evs, raw)?;
                return Ok(Some(n as i64));
            }
            if deadline.map(|d| d <= crate::time::now()).unwrap_or(false) {
                return Ok(Some(0));
            }
            Ok(None)
        })?;
        if let Some(n) = fast { return Ok(n) }
    }
    let ef = epoll_of(epfd)?;
    let ep = ef.inode.as_any().downcast_ref::<Epoll>().ok_or(EINVAL)?;
    let collect_vec = || -> Vec<(u32, u64)> {
        let mut buf = alloc::vec![(0u32, 0u64); maxu];
        let n = epoll_collect_into(ep, maxu, &mut buf);
        buf.truncate(n);
        buf
    };
    let ready = with_sigmask(mask, || {
        let ready = collect_vec();
        if !ready.is_empty() { return Ok(ready) }
        if current().signal_pending() { return Err(EINTR) }
        if deadline.map(|d| d <= crate::time::now()).unwrap_or(false) { return Ok(ready) }
        match wait_until(&[&ep.wq], deadline, || { let v = collect_vec(); if v.is_empty() { None } else { Some(v) } }) {
            Ok(v) => Ok(v), Err(ETIMEDOUT) => Ok(Vec::new()), Err(_) => Err(EINTR),
        }
    })?;
    if !ready.is_empty() {
        let mut raw = alloc::vec![0u8; ready.len() * 12];
        for (i, &(r, d)) in ready.iter().enumerate() {
            let off = i * 12;
            raw[off..off + 4].copy_from_slice(&r.to_ne_bytes());
            raw[off + 4..off + 12].copy_from_slice(&d.to_ne_bytes());
        }
        uaccess::copy_to_user(evs, &raw)?;
    }
    Ok(ready.len() as i64)
}

// ---------------- eventfd ----------------

pub struct EventFd { count: SpinLock<u64>, sem: bool, wq: WaitQueue, ino: u64 }
impl Inode for EventFd {
    fn stat(&self) -> Stat { Stat { dev: 11, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _o: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        if buf.len() < 8 { return Err(EINVAL) }
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        let v = wait_until(&[&self.wq], None, || {
            let mut c = self.count.lock();
            if *c > 0 { let v = if self.sem { 1 } else { *c }; *c -= v; Some(Ok(v)) } else if nb { Some(Err(EAGAIN)) } else { None }
        })??;
        self.wq.wake_all();
        buf.put(0, &v.to_ne_bytes())?;
        Ok(8)
    }
    fn write_at(&self, _o: u64, src: &IoSrc, f: Option<&File>) -> KResult<usize> {
        if src.len() < 8 { return Err(EINVAL) }
        let mut b = [0u8; 8]; src.get(0, &mut b)?;
        let v = u64::from_ne_bytes(b);
        if v == u64::MAX { return Err(EINVAL) }
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        wait_until(&[&self.wq], None, || {
            let mut c = self.count.lock();
            if u64::MAX - 1 - *c >= v { *c += v; Some(Ok(())) } else if nb { Some(Err(EAGAIN)) } else { None }
        })??;
        self.wq.wake_all();
        Ok(8)
    }
    fn poll(&self, _f: &File) -> u32 {
        let c = *self.count.lock();
        (if c > 0 { POLLIN | POLLRDNORM } else { 0 }) | (if c < u64::MAX - 1 { POLLOUT | POLLWRNORM } else { 0 })
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn as_any(&self) -> &dyn Any { self }
}
pub fn sys_eventfd2(init: u32, flags: u32) -> R {
    if flags & !(O_NONBLOCK | O_CLOEXEC | 1) != 0 { return Err(EINVAL) }
    let e = Arc::new(EventFd { count: SpinLock::new(init as u64), sem: flags & 1 != 0, wq: WaitQueue::new(), ino: alloc_ino() });
    let f = File::new(e, O_RDWR | (flags & O_NONBLOCK), b"anon_inode:[eventfd]".to_vec())?;
    Ok(current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)? as i64)
}

// ---------------- timerfd ----------------

const TFD_TIMER_ABSTIME: u32 = 1;
const TFD_TIMER_CANCEL_ON_SET: u32 = 2;

pub struct TimerFd {
    clockid: i32,
    st: SpinLock<TfState>,
    wq: Arc<WaitQueue>,
    ino: u64,
}

struct TfState {
    expirations: u64,
    deadline: u64,        // monotonic ns deadline (0 = disarmed)
    abs_realtime_ns: u64, // absolute CLOCK_REALTIME target when armed with TFD_TIMER_ABSTIME
    interval: u64,
    epoch: u64,
    cancel_on_set: bool,
    canceled: bool,
    key: Option<crate::time::TimerKey>,
}

impl Drop for TimerFd {
    fn drop(&mut self) {
        let old = self.st.lock().key.take();
        if let Some(k) = old {
            crate::time::cancel_timer(k);
        }
        TIMERFDS.lock().remove(&self.ino);
    }
}

impl TimerFd {
    fn arm(self: &Arc<Self>, deadline: u64, epoch: u64) {
        let me = Arc::downgrade(self);
        let k = crate::time::add_timer(deadline, alloc::boxed::Box::new(move || {
            let Some(t) = me.upgrade() else { return };
            let rearm = {
                let mut s = t.st.lock();
                if s.epoch != epoch || s.deadline != deadline {
                    return;
                }
                s.key = None;
                s.expirations = s.expirations.saturating_add(1);
                if s.interval > 0 {
                    let now_mono = crate::time::now();
                    let mut next = s.deadline.saturating_add(s.interval);
                    if next <= now_mono {
                        // Catch up missed intervals in O(1) so timer_irq() never loops repeatedly.
                        let missed = (now_mono - next) / s.interval + 1;
                        s.expirations = s.expirations.saturating_add(missed);
                        let step = (missed + 1).saturating_mul(s.interval);
                        next = s.deadline.saturating_add(step);
                        if s.abs_realtime_ns != 0 {
                            s.abs_realtime_ns = s.abs_realtime_ns.saturating_add(step);
                        }
                    } else if s.abs_realtime_ns != 0 {
                        s.abs_realtime_ns = s.abs_realtime_ns.saturating_add(s.interval);
                    }
                    s.deadline = next;
                    Some((next, epoch))
                } else {
                    s.deadline = 0;
                    s.abs_realtime_ns = 0;
                    None
                }
            };
            t.wq.wake_all();
            if let Some((d, ep)) = rearm { t.arm(d, ep); }
        }));
        let stale = {
            let mut s = self.st.lock();
            if s.epoch == epoch && s.deadline == deadline {
                s.key = Some(k);
                false
            } else {
                true
            }
        };
        if stale {
            crate::time::cancel_timer(k);
        }
    }
}

impl Inode for TimerFd {
    fn stat(&self) -> Stat { Stat { dev: 11, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _o: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        if buf.len() < 8 { return Err(EINVAL) }
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        let v = wait_until(&[&*self.wq], None, || {
            let mut s = self.st.lock();
            if s.canceled {
                s.canceled = false;
                Some(Err(ECANCELED))
            } else if s.expirations > 0 {
                let v = s.expirations;
                s.expirations = 0;
                Some(Ok(v))
            } else if nb {
                Some(Err(EAGAIN))
            } else {
                None
            }
        })??;
        buf.put(0, &v.to_ne_bytes())?;
        Ok(8)
    }
    fn poll(&self, _f: &File) -> u32 {
        let s = self.st.lock();
        if s.expirations > 0 || s.canceled { POLLIN | POLLRDNORM } else { 0 }
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn as_any(&self) -> &dyn Any { self }
}

static TIMERFDS: SpinLock<BTreeMap<u64, alloc::sync::Weak<TimerFd>>> = SpinLock::new(BTreeMap::new());

/// Called from `sys_clock_settime(CLOCK_REALTIME, ...)` to cancel or reschedule
/// armed absolute `CLOCK_REALTIME` timerfds cleanly.
pub fn on_realtime_change() {
    let fds: Vec<Arc<TimerFd>> = {
        let g = TIMERFDS.lock();
        g.values().filter_map(|w| w.upgrade()).collect()
    };
    let now_mono = crate::time::now();
    let now_rt = crate::time::realtime();
    for t in fds {
        if t.clockid != 0 { continue }
        let mut wake = false;
        let mut rearm_at: Option<(u64, u64)> = None;
        let old_key = {
            let mut s = t.st.lock();
            if s.abs_realtime_ns == 0 { continue }
            s.epoch = s.epoch.wrapping_add(1);
            let old = s.key.take();
            if s.cancel_on_set {
                s.deadline = 0;
                s.abs_realtime_ns = 0;
                s.canceled = true;
                wake = true;
            } else if s.abs_realtime_ns <= now_rt {
                let past = now_rt - s.abs_realtime_ns;
                if s.interval > 0 {
                    let hits = 1 + past / s.interval;
                    s.expirations = s.expirations.saturating_add(hits);
                    let rem = s.interval - (past % s.interval);
                    s.deadline = now_mono.saturating_add(rem);
                    s.abs_realtime_ns = now_rt.saturating_add(rem);
                    rearm_at = Some((s.deadline, s.epoch));
                } else {
                    s.expirations = s.expirations.saturating_add(1);
                    s.deadline = 0;
                    s.abs_realtime_ns = 0;
                }
                wake = true;
            } else {
                let delta = s.abs_realtime_ns - now_rt;
                s.deadline = now_mono.saturating_add(delta);
                rearm_at = Some((s.deadline, s.epoch));
            }
            old
        };
        if let Some(k) = old_key { crate::time::cancel_timer(k); }
        if let Some((d, ep)) = rearm_at { t.arm(d, ep); }
        if wake { t.wq.wake_all(); }
    }
}

pub fn sys_timerfd_create(clk: i32, flags: u32) -> R {
    if clk != 0 && clk != 1 && clk != 7 { return Err(EINVAL) }
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 { return Err(EINVAL) }
    let t = Arc::new(TimerFd {
        clockid: clk,
        st: SpinLock::new(TfState {
            expirations: 0,
            deadline: 0,
            abs_realtime_ns: 0,
            interval: 0,
            epoch: 0,
            cancel_on_set: false,
            canceled: false,
            key: None,
        }),
        wq: Arc::new(WaitQueue::new()),
        ino: alloc_ino(),
    });
    TIMERFDS.lock().insert(t.ino, Arc::downgrade(&t));
    let f = File::new(t, O_RDWR | (flags & O_NONBLOCK), b"anon_inode:[timerfd]".to_vec())?;
    Ok(current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)? as i64)
}

fn timerfd_of(fd: i32) -> KResult<Arc<TimerFd>> {
    let f = file(fd)?;
    let ino = f.inode.as_any().downcast_ref::<TimerFd>().ok_or(EINVAL)?.ino;
    TIMERFDS.lock().get(&ino).and_then(|w| w.upgrade()).ok_or(EINVAL)
}

pub fn sys_timerfd_settime(fd: i32, flags: u32, new: u64, old: u64) -> R {
    if flags & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 { return Err(EINVAL) }
    let t = timerfd_of(fd)?;
    let v: [i64; 4] = uaccess::read(new)?;
    if v[0] < 0 || v[1] < 0 || v[1] >= 1_000_000_000 || v[2] < 0 || v[3] < 0 || v[3] >= 1_000_000_000 {
        return Err(EINVAL);
    }
    if old != 0 { sys_timerfd_gettime(fd, old)?; }
    let interval = (v[0] as u64).saturating_mul(1_000_000_000).saturating_add(v[1] as u64);
    let value = (v[2] as u64).saturating_mul(1_000_000_000).saturating_add(v[3] as u64);
    let abstime = (flags & TFD_TIMER_ABSTIME) != 0;
    let cancel_on_set = abstime && (flags & TFD_TIMER_CANCEL_ON_SET) != 0 && t.clockid == 0;

    let mut wake = false;
    let mut arm_deadline: Option<(u64, u64)> = None;
    let old_key = {
        let mut s = t.st.lock();
        s.epoch = s.epoch.wrapping_add(1);
        let old = s.key.take();
        s.expirations = 0;
        s.interval = if value != 0 { interval } else { 0 };
        s.deadline = 0;
        s.abs_realtime_ns = 0;
        s.cancel_on_set = cancel_on_set;
        s.canceled = false;

        if value != 0 {
            let now_mono = crate::time::now();
            if abstime {
                let now_clk = if t.clockid == 0 { crate::time::realtime() } else { now_mono };
                if value <= now_clk {
                    // Already-elapsed absolute deadline expires immediately (matching Linux).
                    let past = now_clk - value;
                    if interval > 0 {
                        s.expirations = 1 + past / interval;
                        let rem = interval - (past % interval);
                        s.deadline = now_mono.saturating_add(rem);
                        if t.clockid == 0 { s.abs_realtime_ns = now_clk.saturating_add(rem); }
                        arm_deadline = Some((s.deadline, s.epoch));
                    } else {
                        s.expirations = 1;
                    }
                    wake = true;
                } else {
                    let delta = value - now_clk;
                    s.deadline = now_mono.saturating_add(delta);
                    if t.clockid == 0 { s.abs_realtime_ns = value; }
                    arm_deadline = Some((s.deadline, s.epoch));
                }
            } else {
                s.deadline = now_mono.saturating_add(value);
                arm_deadline = Some((s.deadline, s.epoch));
            }
        }
        old
    };
    if let Some(k) = old_key { crate::time::cancel_timer(k); }
    if let Some((d, ep)) = arm_deadline { t.arm(d, ep); }
    if wake { t.wq.wake_all(); }
    Ok(0)
}
pub fn sys_timerfd_gettime(fd: i32, cur: u64) -> R {
    let t = timerfd_of(fd)?;
    let s = t.st.lock();
    let left = if s.deadline == 0 { 0 } else { s.deadline.saturating_sub(crate::time::now()) };
    let v = [(s.interval / 1_000_000_000) as i64, (s.interval % 1_000_000_000) as i64, (left / 1_000_000_000) as i64, (left % 1_000_000_000) as i64];
    drop(s);
    uaccess::write(cur, &v)?;
    Ok(0)
}

// ---------------- signalfd ----------------

pub struct SignalFd { mask: SpinLock<u64>, ino: u64 }
impl Inode for SignalFd {
    fn stat(&self) -> Stat { Stat { dev: 11, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _o: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        if buf.len() < 128 { return Err(EINVAL) }
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        let cur = current_arc();
        let mask = *self.mask.lock();
        let si = wait_until(&[&SIGNAL_WQ], None, || {
            let mut g = cur.sig.lock();
            let shared = cur.proc.shared_pending.load(Ordering::Acquire);
            let ready = (g.pending | shared) & mask;
            if ready == 0 { return if nb { Some(Err(EAGAIN)) } else { None } }
            let sig = ready.trailing_zeros() + 1;
            let si = if sig >= 32 {
                if let Some(idx) = g.rt_queue.iter().position(|(x, _)| *x == sig) {
                    let (_, info) = g.rt_queue.remove(idx);
                    if !g.rt_queue.iter().any(|(x, _)| *x == sig) {
                        if g.pending & (1 << (sig - 1)) != 0 { g.pending &= !(1 << (sig - 1)); } else { cur.proc.shared_pending.fetch_and(!(1 << (sig - 1)), Ordering::AcqRel); }
                    }
                    info
                } else {
                    if g.pending & (1 << (sig - 1)) != 0 { g.pending &= !(1 << (sig - 1)); } else { cur.proc.shared_pending.fetch_and(!(1 << (sig - 1)), Ordering::AcqRel); }
                    g.take_info(sig)
                }
            } else {
                if g.pending & (1 << (sig - 1)) != 0 { g.pending &= !(1 << (sig - 1)); } else { cur.proc.shared_pending.fetch_and(!(1 << (sig - 1)), Ordering::AcqRel); }
                g.take_info(sig)
            };
            Some(Ok(si))
        })??;
        let mut b = [0u8; 128];
        b[0..4].copy_from_slice(&(si.signo as u32).to_ne_bytes());
        b[4..8].copy_from_slice(&si.errno.to_ne_bytes());
        b[8..12].copy_from_slice(&si.code.to_ne_bytes());
        b[12..16].copy_from_slice(&(si.pid as u32).to_ne_bytes());
        b[16..20].copy_from_slice(&si.uid.to_ne_bytes());
        b[40..44].copy_from_slice(&si.status.to_ne_bytes());
        b[44..48].copy_from_slice(&(si.value as i32).to_ne_bytes());
        b[48..56].copy_from_slice(&si.value.to_ne_bytes());
        buf.put(0, &b)?;
        Ok(128)
    }
    fn poll(&self, _f: &File) -> u32 {
        let cur = current();
        let p = cur.sig.lock().pending | cur.proc.shared_pending.load(Ordering::Acquire);
        if p & *self.mask.lock() != 0 { POLLIN | POLLRDNORM } else { 0 }
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&SIGNAL_WQ) }
    fn as_any(&self) -> &dyn Any { self }
}
pub fn sys_signalfd4(fd: i32, mask: u64, size: usize, flags: u32) -> R {
    if size != 8 || flags & !(O_NONBLOCK | O_CLOEXEC) != 0 { return Err(EINVAL) }
    let m: u64 = uaccess::read::<u64>(mask)? & !crate::task::signal::UNBLOCKABLE;
    if fd != -1 {
        let f = file(fd)?;
        let s = f.inode.as_any().downcast_ref::<SignalFd>().ok_or(EINVAL)?;
        *s.mask.lock() = m;
        return Ok(fd as i64);
    }
    let s = Arc::new(SignalFd { mask: SpinLock::new(m), ino: alloc_ino() });
    let f = File::new(s, O_RDWR | (flags & O_NONBLOCK), b"anon_inode:[signalfd]".to_vec())?;
    Ok(current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)? as i64)
}
