//! Advisory file locks: POSIX (fcntl F_SETLK/F_GETLK), OFD (F_OFD_*), and BSD flock().
#![deny(unsafe_code)]
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use crate::errno::*;
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};

pub const F_RDLCK: u16 = 0;
pub const F_WRLCK: u16 = 1;
pub const F_UNLCK: u16 = 2;

pub const LOCK_SH: u32 = 1;
pub const LOCK_EX: u32 = 2;
pub const LOCK_NB: u32 = 4;
pub const LOCK_UN: u32 = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Pid(i32),
    Ofd(usize),
}

#[derive(Clone, Copy)]
struct RangeLock {
    owner: Owner,
    pid: i32, // reported in F_GETLK (0 for OFD)
    exclusive: bool,
    start: u64,
    end: u64, // inclusive upper bound (u64::MAX = EOF)
}

#[derive(Clone, Copy)]
struct FlockEntry {
    file_id: usize,
    exclusive: bool,
}

static RANGE_LOCKS: SpinLock<BTreeMap<usize, Vec<RangeLock>>> = SpinLock::new(BTreeMap::new());
static FLOCKS: SpinLock<BTreeMap<usize, Vec<FlockEntry>>> = SpinLock::new(BTreeMap::new());
static ACTIVE_LOCKS: AtomicUsize = AtomicUsize::new(0);
static LOCK_WQ: WaitQueue = WaitQueue::new();

#[inline]
fn overlaps(a_s: u64, a_e: u64, b_s: u64, b_e: u64) -> bool {
    a_s <= b_e && b_s <= a_e
}

/// Check for a conflicting range lock. Returns `Some((l_type, start, len, pid))`.
pub fn get_range_lock(inode_key: usize, owner: Owner, exclusive: bool, start: u64, end: u64) -> Option<(u16, i64, i64, i32)> {
    let map = RANGE_LOCKS.lock();
    let list = map.get(&inode_key)?;
    for l in list {
        if l.owner == owner { continue }
        if !overlaps(start, end, l.start, l.end) { continue }
        if exclusive || l.exclusive {
            let len = if l.end == u64::MAX { 0 } else { (l.end - l.start + 1) as i64 };
            return Some((if l.exclusive { F_WRLCK } else { F_RDLCK }, l.start as i64, len, l.pid));
        }
    }
    None
}

/// Set or unlock a POSIX or OFD byte-range lock.
pub fn set_range_lock(inode_key: usize, owner: Owner, pid: i32, ltype: u16, start: u64, end: u64, blocking: bool) -> KResult<()> {
    if ltype == F_UNLCK {
        let mut map = RANGE_LOCKS.lock();
        if let Some(list) = map.get_mut(&inode_key) {
            let before = list.len();
            remove_range(list, owner, start, end);
            let after = list.len();
            if after < before { ACTIVE_LOCKS.fetch_sub(before - after, Ordering::Release); }
            else if after > before { ACTIVE_LOCKS.fetch_add(after - before, Ordering::Release); }
            if list.is_empty() { map.remove(&inode_key); }
        }
        drop(map);
        LOCK_WQ.wake_all();
        return Ok(());
    }
    let exclusive = ltype == F_WRLCK;
    let try_acquire = || -> Option<KResult<()>> {
        let mut map = RANGE_LOCKS.lock();
        let list = map.entry(inode_key).or_default();
        for l in list.iter() {
            if l.owner == owner { continue }
            if overlaps(start, end, l.start, l.end) && (exclusive || l.exclusive) {
                return if blocking { None } else { Some(Err(EAGAIN)) };
            }
        }
        let before = list.len();
        remove_range(list, owner, start, end);
        list.push(RangeLock { owner, pid, exclusive, start, end });
        let after = list.len();
        if after >= before { ACTIVE_LOCKS.fetch_add(after - before, Ordering::Release); }
        else { ACTIVE_LOCKS.fetch_sub(before - after, Ordering::Release); }
        Some(Ok(()))
    };
    let r = if blocking {
        wait_until(&[&LOCK_WQ], None, try_acquire)?
    } else {
        try_acquire().unwrap_or(Err(EAGAIN))
    };
    if r.is_ok() { LOCK_WQ.wake_all(); }
    r
}

fn remove_range(list: &mut Vec<RangeLock>, owner: Owner, start: u64, end: u64) {
    let mut next = Vec::with_capacity(list.len());
    for l in list.drain(..) {
        if l.owner != owner || !overlaps(start, end, l.start, l.end) {
            next.push(l);
            continue;
        }
        if l.start < start {
            next.push(RangeLock { end: start - 1, ..l });
        }
        if l.end > end {
            next.push(RangeLock { start: end + 1, ..l });
        }
    }
    *list = next;
}

/// BSD `flock(2)`.
pub fn do_flock(inode_key: usize, file_id: usize, op: u32) -> KResult<()> {
    if op & !(LOCK_SH | LOCK_EX | LOCK_NB | LOCK_UN) != 0 { return Err(EINVAL) }
    let mode = op & (LOCK_SH | LOCK_EX | LOCK_UN);
    if !matches!(mode, LOCK_SH | LOCK_EX | LOCK_UN) { return Err(EINVAL) }
    let nonblock = op & LOCK_NB != 0;
    if mode == LOCK_UN {
        let mut map = FLOCKS.lock();
        if let Some(list) = map.get_mut(&inode_key) {
            let before = list.len();
            list.retain(|e| e.file_id != file_id);
            let after = list.len();
            if after < before { ACTIVE_LOCKS.fetch_sub(before - after, Ordering::Release); }
            if list.is_empty() { map.remove(&inode_key); }
        }
        drop(map);
        LOCK_WQ.wake_all();
        return Ok(());
    }
    let exclusive = mode == LOCK_EX;
    let try_acquire = || -> Option<KResult<()>> {
        let mut map = FLOCKS.lock();
        let list = map.entry(inode_key).or_default();
        for e in list.iter() {
            if e.file_id == file_id { continue }
            if exclusive || e.exclusive {
                return if nonblock { Some(Err(EAGAIN)) } else { None };
            }
        }
        let before = list.len();
        list.retain(|e| e.file_id != file_id);
        list.push(FlockEntry { file_id, exclusive });
        let after = list.len();
        if after >= before { ACTIVE_LOCKS.fetch_add(after - before, Ordering::Release); }
        else { ACTIVE_LOCKS.fetch_sub(before - after, Ordering::Release); }
        Some(Ok(()))
    };
    let r = if nonblock {
        try_acquire().unwrap_or(Err(EAGAIN))
    } else {
        wait_until(&[&LOCK_WQ], None, try_acquire)?
    };
    if r.is_ok() { LOCK_WQ.wake_all(); }
    r
}

/// Release all POSIX locks held by `pid` across all inodes (on process exit).
#[inline]
pub fn release_all_posix(pid: i32) {
    if ACTIVE_LOCKS.load(Ordering::Acquire) == 0 { return }
    let mut woke = false;
    {
        let mut map = RANGE_LOCKS.lock();
        map.retain(|_, list| {
            let before = list.len();
            list.retain(|l| l.owner != Owner::Pid(pid));
            let after = list.len();
            if after < before {
                ACTIVE_LOCKS.fetch_sub(before - after, Ordering::Release);
                woke = true;
            }
            !list.is_empty()
        });
    }
    if woke { LOCK_WQ.wake_all(); }
}

/// Release all POSIX locks held by `pid` on `inode_key` (Linux semantics: closing
/// any fd to the inode drops all POSIX locks of the process on that inode).
#[inline]
pub fn release_posix_on_close(pid: i32, inode_key: usize) {
    if ACTIVE_LOCKS.load(Ordering::Acquire) == 0 { return }
    let mut woke = false;
    {
        let mut map = RANGE_LOCKS.lock();
        if let Some(list) = map.get_mut(&inode_key) {
            let before = list.len();
            list.retain(|l| l.owner != Owner::Pid(pid));
            let after = list.len();
            if after < before {
                ACTIVE_LOCKS.fetch_sub(before - after, Ordering::Release);
                woke = true;
            }
            if list.is_empty() { map.remove(&inode_key); }
        }
    }
    if woke { LOCK_WQ.wake_all(); }
}

/// Release all OFD and flock locks owned by `file_id` (called on `File::drop`,
/// when the last dup'd fd referencing this open file description is closed).
#[inline]
pub fn release_file(file_id: usize, inode_key: usize) {
    if ACTIVE_LOCKS.load(Ordering::Acquire) == 0 { return }
    let mut woke = false;
    {
        let mut map = RANGE_LOCKS.lock();
        if let Some(list) = map.get_mut(&inode_key) {
            let before = list.len();
            list.retain(|l| l.owner != Owner::Ofd(file_id));
            let after = list.len();
            if after < before {
                ACTIVE_LOCKS.fetch_sub(before - after, Ordering::Release);
                woke = true;
            }
            if list.is_empty() { map.remove(&inode_key); }
        }
    }
    {
        let mut map = FLOCKS.lock();
        if let Some(list) = map.get_mut(&inode_key) {
            let before = list.len();
            list.retain(|e| e.file_id != file_id);
            let after = list.len();
            if after < before {
                ACTIVE_LOCKS.fetch_sub(before - after, Ordering::Release);
                woke = true;
            }
            if list.is_empty() { map.remove(&inode_key); }
        }
    }
    if woke { LOCK_WQ.wake_all(); }
}
