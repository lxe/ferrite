//! Futexes: 64-bucket cache-line-padded hash table keyed by (address space, user address).
//! Zero global waitqueue lock: `futex::wake` wakes waiting tasks directly via `sched::wake`.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::errno::*;
use crate::mm::{paging, uaccess};
use crate::sync::{CachePadded, RawSpinLock};
use super::wait::wait_until;
use super::*;

struct Waiter { task: Arc<Task>, bitset: u32, woken: AtomicBool }

const NBUCKETS: usize = 64;
type Bucket = Vec<((u64, u64), Vec<Arc<Waiter>>)>;
static BUCKETS: [CachePadded<RawSpinLock<Bucket>>; NBUCKETS] =
    [const { CachePadded::new(RawSpinLock::new(Vec::new())) }; NBUCKETS];

#[inline(always)]
fn bucket_idx(k: (u64, u64)) -> usize {
    let h = k.0.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (k.1 >> 2).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    ((h ^ (h >> 32)) as usize) & (NBUCKETS - 1)
}

#[inline]
fn bucket_push(b: &mut Bucket, k: (u64, u64), w: Arc<Waiter>) {
    for (ek, v) in b.iter_mut() {
        if *ek == k {
            v.push(w);
            return;
        }
    }
    b.push((k, alloc::vec![w]));
}

fn key(addr: u64, private: bool) -> KResult<(u64, u64)> {
    if addr & 3 != 0 { return Err(EINVAL) }
    let cur = current();
    if private { return Ok((cur.mm_pml4(), addr)) }
    // shared: physical address so different mappings meet (walk under mm.inner lock for SMP safety)
    let _ = uaccess::read::<u32>(addr)?; // fault it in
    let mm = cur.mm_ref();
    let _g = mm.inner.read();
    let pte = paging::walk(mm.pml4, addr & !4095, false).ok_or(EFAULT)?;
    if *pte & paging::P == 0 { return Err(EFAULT) }
    Ok((0, (*pte & paging::ADDR_MASK) | (addr & 4095)))
}

pub fn wait(addr: u64, val: u32, deadline: Option<u64>, bitset: u32, private: bool) -> KResult<i64> {
    if bitset == 0 { return Err(EINVAL) }
    let k = key(addr, private)?;
    // Pre-fault `addr` outside bucket lock so #PF/mm.inner cannot nest under it.
    let _ = uaccess::read::<u32>(addr)?;
    let w = Arc::new(Waiter { task: current_arc(), bitset, woken: AtomicBool::new(false) });
    let bi = bucket_idx(k);
    loop {
        let mut faulted = false;
        {
            let mut b = BUCKETS[bi].0.lock();
            // Compare under bucket lock with NOFAULT copy so #PF/mm.inner can NEVER run with IRQs off.
            let mut raw = [0u8; 4];
            if !uaccess::copy_from_user_nofault(&mut raw, addr) {
                faulted = true;
            } else {
                let cur = u32::from_ne_bytes(raw);
                if cur != val { return Err(EAGAIN) }
                bucket_push(&mut b, k, w.clone());
            }
        }
        if !faulted { break }
        // Page was concurrently evicted/COWed: re-fault with IRQs enabled and retry.
        let _ = uaccess::read::<u32>(addr)?;
    }
    // No shared WaitQueue needed: `wake_key` wakes `w.task` directly via `sched::wake`.
    let r = wait_until(&[], deadline, || if w.woken.load(Ordering::Acquire) { Some(()) } else { None });
    if r.is_err() {
        let mut b = BUCKETS[bi].0.lock();
        if let Some(pos) = b.iter().position(|(ek, _)| *ek == k) {
            b[pos].1.retain(|x| !Arc::ptr_eq(x, &w));
            if b[pos].1.is_empty() { b.swap_remove(pos); }
        }
        if w.woken.load(Ordering::Acquire) { return Ok(0) }
    }
    match r {
        Ok(()) => Ok(0),
        Err(ETIMEDOUT) => Err(ETIMEDOUT),
        // Timed FUTEX_WAIT must not silently restart with the full relative timeout under SA_RESTART.
        Err(_) => if deadline.is_some() { Err(ERESTART_RESTARTBLOCK) } else { Err(ERESTARTSYS) },
    }
}

fn wake_key(k: (u64, u64), n: u32, bitset: u32) -> usize {
    if n == 0 { return 0 }
    let bi = bucket_idx(k);
    // Fast path for the 99% common case (n == 1): zero Vec heap allocation!
    if n == 1 {
        let single = {
            let mut b = BUCKETS[bi].0.lock();
            if let Some(pos) = b.iter().position(|(ek, _)| *ek == k) {
                let v = &mut b[pos].1;
                let found = v.iter().position(|w| w.bitset & bitset != 0).map(|i| v.remove(i));
                if v.is_empty() { b.swap_remove(pos); }
                found
            } else {
                None
            }
        };
        return if let Some(w) = single {
            w.woken.store(true, Ordering::Release);
            sched::wake(&w.task);
            1
        } else {
            0
        };
    }
    let mut woken = Vec::new();
    {
        let mut b = BUCKETS[bi].0.lock();
        if let Some(pos) = b.iter().position(|(ek, _)| *ek == k) {
            let v = &mut b[pos].1;
            let mut i = 0;
            while i < v.len() && (woken.len() as u32) < n {
                if v[i].bitset & bitset != 0 { woken.push(v.remove(i)); } else { i += 1; }
            }
            if v.is_empty() { b.swap_remove(pos); }
        }
    }
    for w in &woken { w.woken.store(true, Ordering::Release); sched::wake(&w.task); }
    woken.len()
}

pub fn wake(addr: u64, n: u32, bitset: u32) -> KResult<i64> {
    let k = key(addr, true)?;
    let mut c = wake_key(k, n, bitset);
    if c == 0 { if let Ok(k2) = key(addr, false) { c = wake_key(k2, n, bitset); } }
    Ok(c as i64)
}
pub fn wake_shared(addr: u64, n: u32, bitset: u32, private: bool) -> KResult<i64> {
    Ok(wake_key(key(addr, private)?, n, bitset) as i64)
}

pub fn requeue(addr: u64, n_wake: u32, n_requeue: u32, addr2: u64, cmp: Option<u32>, private: bool) -> KResult<i64> {
    let k1 = key(addr, private)?;
    let k2 = key(addr2, private)?;
    if cmp.is_some() { let _ = uaccess::read::<u32>(addr)?; }
    let bi1 = bucket_idx(k1);
    let bi2 = bucket_idx(k2);
    let mut woken = Vec::new();
    let mut moved_cnt = 0usize;
    loop {
        let mut faulted = false;
        if bi1 == bi2 {
            let mut b = BUCKETS[bi1].0.lock();
            if let Some(c) = cmp {
                let mut raw = [0u8; 4];
                if !uaccess::copy_from_user_nofault(&mut raw, addr) {
                    faulted = true;
                } else if u32::from_ne_bytes(raw) != c {
                    return Err(EAGAIN);
                }
            }
            if !faulted {
                let mut moved = Vec::new();
                if let Some(pos) = b.iter().position(|(ek, _)| *ek == k1) {
                    let v = &mut b[pos].1;
                    let nw = (n_wake as usize).min(v.len());
                    woken.extend(v.drain(..nw));
                    let nr = (n_requeue as usize).min(v.len());
                    moved.extend(v.drain(..nr));
                    if v.is_empty() { b.swap_remove(pos); }
                }
                moved_cnt = moved.len();
                if moved_cnt > 0 {
                    if let Some(pos) = b.iter().position(|(ek, _)| *ek == k2) {
                        b[pos].1.extend(moved);
                    } else {
                        b.push((k2, moved));
                    }
                }
            }
        } else {
            // Lock in canonical bucket index order to prevent AB-BA deadlocks.
            let (lo, hi) = if bi1 < bi2 { (bi1, bi2) } else { (bi2, bi1) };
            let mut g_lo = BUCKETS[lo].0.lock();
            let mut g_hi = BUCKETS[hi].0.lock();
            let (b1, b2) = if bi1 < bi2 { (&mut *g_lo, &mut *g_hi) } else { (&mut *g_hi, &mut *g_lo) };
            if let Some(c) = cmp {
                let mut raw = [0u8; 4];
                if !uaccess::copy_from_user_nofault(&mut raw, addr) {
                    faulted = true;
                } else if u32::from_ne_bytes(raw) != c {
                    return Err(EAGAIN);
                }
            }
            if !faulted {
                let mut moved = Vec::new();
                if let Some(pos) = b1.iter().position(|(ek, _)| *ek == k1) {
                    let v = &mut b1[pos].1;
                    let nw = (n_wake as usize).min(v.len());
                    woken.extend(v.drain(..nw));
                    let nr = (n_requeue as usize).min(v.len());
                    moved.extend(v.drain(..nr));
                    if v.is_empty() { b1.swap_remove(pos); }
                }
                moved_cnt = moved.len();
                if moved_cnt > 0 {
                    if let Some(pos) = b2.iter().position(|(ek, _)| *ek == k2) {
                        b2[pos].1.extend(moved);
                    } else {
                        b2.push((k2, moved));
                    }
                }
            }
        }
        if !faulted { break }
        let _ = uaccess::read::<u32>(addr)?;
    }
    let woke = woken.len();
    for w in &woken { w.woken.store(true, Ordering::Release); sched::wake(&w.task); }
    Ok((woke + moved_cnt) as i64)
}

pub fn wake_op(addr: u64, n: u32, addr2: u64, n2: u32, op: u32, private: bool) -> KResult<i64> {
    let opn = (op >> 28) & 7;
    let cmp = (op >> 24) & 15;
    let mut oparg = (op >> 12) & 0xfff;
    let cmparg = op & 0xfff;
    if (op >> 31) & 1 != 0 { oparg = 1 << oparg; }
    let old: u32 = loop {
        let old: u32 = uaccess::read(addr2)?;
        let new = match opn { 0 => oparg, 1 => old.wrapping_add(oparg), 2 => old | oparg, 3 => old & !oparg, 4 => old ^ oparg, _ => return Err(ENOSYS) };
        if uaccess::cmpxchg32(addr2, old, new)? == old { break old }
    };
    let mut r = wake_key(key(addr, private)?, n, u32::MAX);
    let c = match cmp { 0 => old == cmparg, 1 => old != cmparg, 2 => old < cmparg, 3 => old <= cmparg, 4 => old > cmparg, 5 => old >= cmparg, _ => false };
    if c { r += wake_key(key(addr2, private)?, n2, u32::MAX); }
    Ok(r as i64)
}

/// Walk the robust futex list at thread exit.
pub fn exit_robust_list(t: &Task) {
    let head = t.robust_list.load(Ordering::Relaxed);
    if head == 0 { return }
    let Ok(first) = uaccess::read::<u64>(head) else { return };
    let Ok(off) = uaccess::read::<i64>(head + 8) else { return };
    let pending = uaccess::read::<u64>(head + 16).unwrap_or(0);
    let mut e = first;
    let mut n = 0;
    let handle = |entry: u64| {
        let fa = (entry as i64 + off) as u64;
        if let Ok(v) = uaccess::read::<u32>(fa) {
            if v & 0x3fff_ffff == t.tid as u32 {
                let nv = (v & 0x8000_0000) | 0x4000_0000;
                let _ = uaccess::cmpxchg32(fa, v, nv);
                if v & 0x8000_0000 != 0 { let _ = wake(fa, 1, u32::MAX); }
            }
        }
    };
    while e != head && e != 0 && n < 2048 {
        let next = uaccess::read::<u64>(e).unwrap_or(0);
        if e != pending { handle(e); }
        e = next; n += 1;
    }
    if pending != 0 { handle(pending); }
}
