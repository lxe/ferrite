//! uname, time, randomness, itimers.
use alloc::vec::Vec;
use crate::errno::*;
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::{self, current, current_arc, signal};
use super::R;

pub const RELEASE: &str = "7.3.6-ferrite";
pub const VERSION: &str = concat!("#1 SMP PREEMPT_DYNAMIC ferrite ", env!("FERRITE_GIT_HASH"));
static HOSTNAME: SpinLock<Vec<u8>> = SpinLock::new(Vec::new());
static DOMAIN: SpinLock<Vec<u8>> = SpinLock::new(Vec::new());
pub fn hostname() -> Vec<u8> { let h = HOSTNAME.lock(); if h.is_empty() { b"(none)".to_vec() } else { h.clone() } }

pub fn sys_uname(buf: u64) -> R {
    let mut u = [0u8; 65 * 6];
    let fields: [&[u8]; 6] = [b"Linux", &hostname(), RELEASE.as_bytes(), VERSION.as_bytes(), b"x86_64", &{ let d = DOMAIN.lock(); if d.is_empty() { b"(none)".to_vec() } else { d.clone() } }];
    for (i, f) in fields.iter().enumerate() { let n = f.len().min(64); u[i * 65..i * 65 + n].copy_from_slice(&f[..n]); }
    uaccess::copy_to_user(buf, &u)?;
    Ok(0)
}
pub fn sys_sethostname(name: u64, len: usize) -> R {
    if current().proc.euid() != 0 { return Err(EPERM) }
    if len > 64 { return Err(EINVAL) }
    let mut b = alloc::vec![0u8; len];
    uaccess::copy_from_user(&mut b, name)?;
    *HOSTNAME.lock() = b;
    Ok(0)
}
pub fn sys_setdomainname(name: u64, len: usize) -> R {
    if current().proc.euid() != 0 { return Err(EPERM) }
    if len > 64 { return Err(EINVAL) }
    let mut b = alloc::vec![0u8; len];
    uaccess::copy_from_user(&mut b, name)?;
    *DOMAIN.lock() = b;
    Ok(0)
}

fn ts(ns: u64) -> [i64; 2] { [(ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as i64] }

pub fn clock_ns(clk: i32) -> KResult<u64> {
    Ok(match clk {
        0 | 8 | 11 => crate::time::realtime(),           // REALTIME, REALTIME_ALARM, TAI
        1 | 4 | 7 | 9 => crate::time::now(),             // MONOTONIC(_RAW), BOOTTIME(_ALARM)
        5 => crate::time::now() / 4_000_000 * 4_000_000, // REALTIME_COARSE approx
        6 => crate::time::now() / 4_000_000 * 4_000_000,
        2 => {
            let p = &current().proc;
            let threads = p.inner.lock().threads.clone();
            threads.iter().map(|t| t.cpu_time_ns()).sum()
        }
        3 => current().cpu_time_ns(),
        c if c < 0 => current().cpu_time_ns(),
        _ => return Err(EINVAL),
    })
}

pub fn sys_clock_gettime(clk: i32, tp: u64) -> R {
    let v = if clk == 5 { crate::time::realtime() } else { clock_ns(clk)? };
    uaccess::write(tp, &ts(v))?;
    Ok(0)
}
pub fn sys_clock_getres(clk: i32, tp: u64) -> R {
    clock_ns(clk)?;
    if tp != 0 { uaccess::write(tp, &[0i64, if clk == 5 || clk == 6 { 4_000_000 } else { 1 }])?; }
    Ok(0)
}
pub fn sys_clock_settime(clk: i32, tp: u64) -> R {
    if current().proc.euid() != 0 { return Err(EPERM) }
    if clk != 0 { return Err(EINVAL) }
    let ns = read_ts(tp)?;
    crate::time::set_realtime(ns);
    super::poll::on_realtime_change();
    Ok(0)
}
pub fn sys_gettimeofday(tv: u64, tz: u64) -> R {
    let n = crate::time::realtime();
    if tv != 0 { uaccess::write(tv, &[(n / 1_000_000_000) as i64, ((n % 1_000_000_000) / 1000) as i64])?; }
    if tz != 0 { uaccess::write(tz, &[0i32, 0])?; }
    Ok(0)
}
pub fn sys_time(t: u64) -> R {
    let s = (crate::time::realtime() / 1_000_000_000) as i64;
    if t != 0 { uaccess::write(t, &s)?; }
    Ok(s)
}

fn read_ts(addr: u64) -> KResult<u64> {
    let t: [i64; 2] = uaccess::read(addr)?;
    if t[0] < 0 || t[1] < 0 || t[1] >= 1_000_000_000 { return Err(EINVAL) }
    Ok((t[0] as u64).saturating_mul(1_000_000_000).saturating_add(t[1] as u64))
}

fn do_sleep(deadline: u64, rem: u64) -> R {
    match task::wait::sleep_until(deadline) {
        Ok(()) => Ok(0),
        Err(_) => {
            if rem != 0 { let left = deadline.saturating_sub(crate::time::now()); uaccess::write(rem, &ts(left))?; }
            Err(EINTR)
        }
    }
}
pub fn sys_nanosleep(req: u64, rem: u64) -> R {
    let ns = read_ts(req)?;
    do_sleep(crate::time::now().saturating_add(ns), rem)
}
pub fn sys_clock_nanosleep(clk: i32, flags: u32, req: u64, rem: u64) -> R {
    let ns = read_ts(req)?;
    clock_ns(clk)?;
    let deadline = if flags & 1 != 0 {
        if clk == 0 { ns.saturating_sub(crate::time::realtime()).saturating_add(crate::time::now()) } else { ns }
    } else { crate::time::now().saturating_add(ns) };
    do_sleep(deadline, if flags & 1 != 0 { 0 } else { rem })
}

pub fn sys_sysinfo(buf: u64) -> R {
    let (total, free) = crate::mm::frame::stats();
    let mut b = [0u8; 112];
    let up = (crate::time::now() / 1_000_000_000) as i64;
    b[0..8].copy_from_slice(&up.to_ne_bytes());
    b[32..40].copy_from_slice(&((total * 4096) as u64).to_ne_bytes());
    b[40..48].copy_from_slice(&((free * 4096) as u64).to_ne_bytes());
    b[80..82].copy_from_slice(&(task::all_tids().len() as u16).to_ne_bytes());
    b[104..108].copy_from_slice(&1u32.to_ne_bytes()); // mem_unit
    uaccess::copy_to_user(buf, &b)?;
    Ok(0)
}

pub fn sys_getrandom(buf: u64, len: usize, flags: u32) -> R {
    if flags & !7 != 0 { return Err(EINVAL) }
    let mut tmp = [0u8; 256];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(256);
        crate::random::fill(&mut tmp[..n]);
        uaccess::copy_to_user(buf + done as u64, &tmp[..n])?;
        done += n;
    }
    Ok(len as i64)
}

// ---- ITIMER_REAL / alarm ----
struct RealTimer { key: Option<crate::time::TimerKey>, deadline: u64, interval: u64 }
static ITIMERS: SpinLock<alloc::collections::BTreeMap<i32, RealTimer>> = SpinLock::new(alloc::collections::BTreeMap::new());

fn arm(pid: i32, deadline: u64, interval: u64) {
    let mut t = ITIMERS.lock();
    if let Some(old) = t.remove(&pid) { if let Some(k) = old.key { crate::time::cancel_timer(k); } }
    if deadline == 0 { return }
    let key = crate::time::add_timer(deadline, alloc::boxed::Box::new(move || fire(pid)));
    t.insert(pid, RealTimer { key: Some(key), deadline, interval });
}
fn fire(pid: i32) {
    let interval = ITIMERS.lock().get(&pid).map(|t| t.interval).unwrap_or(0);
    if let Some(p) = crate::task::process::find_proc(pid) {
        signal::send_proc(&p, signal::SIGALRM, None);
        if interval > 0 { arm(pid, crate::time::now() + interval, interval); return }
    }
    ITIMERS.lock().remove(&pid);
}
fn remaining(pid: i32) -> (u64, u64) {
    ITIMERS.lock().get(&pid).map(|t| (t.deadline.saturating_sub(crate::time::now()), t.interval)).unwrap_or((0, 0))
}
pub fn sys_alarm(secs: u32) -> R {
    let pid = current().pid();
    let (left, _) = remaining(pid);
    arm(pid, if secs == 0 { 0 } else { crate::time::now() + secs as u64 * 1_000_000_000 }, 0);
    Ok(((left + 999_999_999) / 1_000_000_000) as i64)
}
pub fn sys_setitimer(which: i32, new: u64, old: u64) -> R {
    if which != 0 { return if which == 1 || which == 2 { Ok(0) } else { Err(EINVAL) } }
    let pid = current().pid();
    if old != 0 { let (l, i) = remaining(pid); uaccess::write(old, &[(i / 1_000_000_000) as i64, ((i % 1_000_000_000) / 1000) as i64, (l / 1_000_000_000) as i64, ((l % 1_000_000_000) / 1000) as i64])?; }
    if new != 0 {
        let v: [i64; 4] = uaccess::read(new)?;
        let interval = v[0] as u64 * 1_000_000_000 + v[1] as u64 * 1000;
        let value = v[2] as u64 * 1_000_000_000 + v[3] as u64 * 1000;
        arm(pid, if value == 0 { 0 } else { crate::time::now() + value }, interval);
    }
    Ok(0)
}
pub fn sys_getitimer(which: i32, cur: u64) -> R {
    if which != 0 { uaccess::write(cur, &[0i64; 4])?; return Ok(0) }
    let (l, i) = remaining(current().pid());
    uaccess::write(cur, &[(i / 1_000_000_000) as i64, ((i % 1_000_000_000) / 1000) as i64, (l / 1_000_000_000) as i64, ((l % 1_000_000_000) / 1000) as i64])?;
    Ok(0)
}

// ---- POSIX interval timers (timer_create / settime / gettime / getoverrun / delete) ----

struct PosixTimer {
    pid: i32,
    clk: i32,
    signo: u32,
    notify: i32,
    value: u64,
    deadline: u64,
    interval: u64,
    overrun: i32,
    key: Option<crate::time::TimerKey>,
}
static POSIX_TIMERS: SpinLock<alloc::collections::BTreeMap<(i32, i32), PosixTimer>> = SpinLock::new(alloc::collections::BTreeMap::new());
static NEXT_TIMER_ID: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(1);

fn fire_posix_timer(pid: i32, tid: i32) {
    let info = {
        let mut map = POSIX_TIMERS.lock();
        let Some(t) = map.get_mut(&(pid, tid)) else { return };
        let res = (t.notify, t.signo, t.value, t.overrun, t.interval);
        if t.interval > 0 {
            let next = crate::time::now() + t.interval;
            t.deadline = next;
            t.key = Some(crate::time::add_timer(next, alloc::boxed::Box::new(move || fire_posix_timer(pid, tid))));
        } else {
            t.deadline = 0;
            t.key = None;
        }
        res
    };
    if info.0 == 0 /* SIGEV_SIGNAL */ && info.1 > 0 {
        if let Some(p) = crate::task::process::find_proc(pid) {
            let si = signal::SigInfo { signo: info.1 as i32, code: -2 /* SI_TIMER */, timerid: tid, overrun: info.3, value: info.2, ..Default::default() };
            signal::send_proc(&p, info.1, Some(si));
        }
    }
}

pub fn sys_timer(nr: u64, a: [u64; 6]) -> R {
    let _ = current_arc();
    let pid = current().pid();
    match nr {
        222 => { // timer_create(clk, sigevent, timerid_out)
            let clk = a[0] as i32;
            if !matches!(clk, 0 | 1 | 2 | 3 | 7 | 8 | 9) { return Err(EINVAL) }
            let (mut signo, mut notify, mut value) = (signal::SIGALRM, 0i32, 0u64);
            if a[1] != 0 {
                let mut sev = [0u8; 64];
                uaccess::copy_from_user(&mut sev, a[1])?;
                value = u64::from_ne_bytes([sev[0], sev[1], sev[2], sev[3], sev[4], sev[5], sev[6], sev[7]]);
                signo = i32::from_ne_bytes([sev[8], sev[9], sev[10], sev[11]]) as u32;
                notify = i32::from_ne_bytes([sev[12], sev[13], sev[14], sev[15]]);
                if notify == 0 && (signo == 0 || signo > 64) { return Err(EINVAL) }
            }
            let tid = NEXT_TIMER_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            uaccess::write(a[2], &tid)?;
            POSIX_TIMERS.lock().insert((pid, tid), PosixTimer {
                pid, clk, signo, notify, value, deadline: 0, interval: 0, overrun: 0, key: None,
            });
            Ok(0)
        }
        223 => { // timer_settime(tid, flags, new, old)
            let tid = a[0] as i32;
            let flags = a[1] as u32;
            let new = a[2];
            let old = a[3];
            let v: [i64; 4] = uaccess::read(new)?;
            if v[0] < 0 || v[1] < 0 || v[1] >= 1_000_000_000 || v[2] < 0 || v[3] < 0 || v[3] >= 1_000_000_000 {
                return Err(EINVAL);
            }
            if old != 0 {
                let _ = sys_timer(224, [a[0], old, 0, 0, 0, 0])?;
            }
            let interval = (v[0] as u64).saturating_mul(1_000_000_000).saturating_add(v[1] as u64);
            let value = (v[2] as u64).saturating_mul(1_000_000_000).saturating_add(v[3] as u64);
            let mut map = POSIX_TIMERS.lock();
            let t = map.get_mut(&(pid, tid)).ok_or(EINVAL)?;
            if let Some(k) = t.key.take() { crate::time::cancel_timer(k); }
            t.interval = interval;
            t.overrun = 0;
            if value == 0 {
                t.deadline = 0;
            } else {
                let d = if flags & 1 != 0 {
                    if t.clk == 0 { value.saturating_sub(crate::time::realtime()).saturating_add(crate::time::now()) } else { value }
                } else {
                    crate::time::now().saturating_add(value)
                };
                t.deadline = d;
                let p2 = t.pid;
                t.key = Some(crate::time::add_timer(d, alloc::boxed::Box::new(move || fire_posix_timer(p2, tid))));
            }
            Ok(0)
        }
        224 => { // timer_gettime(tid, cur)
            let tid = a[0] as i32;
            let map = POSIX_TIMERS.lock();
            let t = map.get(&(pid, tid)).ok_or(EINVAL)?;
            let left = if t.deadline == 0 { 0 } else { t.deadline.saturating_sub(crate::time::now()) };
            let out = [
                (t.interval / 1_000_000_000) as i64, (t.interval % 1_000_000_000) as i64,
                (left / 1_000_000_000) as i64, (left % 1_000_000_000) as i64,
            ];
            drop(map);
            uaccess::write(a[1], &out)?;
            Ok(0)
        }
        225 => { // timer_getoverrun(tid)
            let tid = a[0] as i32;
            let map = POSIX_TIMERS.lock();
            let t = map.get(&(pid, tid)).ok_or(EINVAL)?;
            Ok(t.overrun as i64)
        }
        226 => { // timer_delete(tid)
            let tid = a[0] as i32;
            let mut map = POSIX_TIMERS.lock();
            let t = map.remove(&(pid, tid)).ok_or(EINVAL)?;
            if let Some(k) = t.key { crate::time::cancel_timer(k); }
            Ok(0)
        }
        _ => Err(ENOSYS),
    }
}
