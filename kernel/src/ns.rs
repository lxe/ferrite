//! Linux-compatible namespaces (`UserNs`, `PidNs`, `MountNs`, `NetNs`) and
//! POSIX capabilities.
#![deny(unsafe_code)]
//!
//! Fast-path guarantee: every namespace carries `is_init: bool` (`level == 0`).
//! Unsandboxed processes live in the static `INIT_*` singletons and bypass all
//! namespace translation tables, locks, and extra heap allocations.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};

use crate::errno::*;
use crate::sync::{Once, SpinLock};
use crate::task::{process::Process, Task};

// ---- Linux capability numbers (uapi/linux/capability.h) ----

pub const CAP_CHOWN: u32 = 0;
pub const CAP_DAC_OVERRIDE: u32 = 1;
pub const CAP_DAC_READ_SEARCH: u32 = 2;
pub const CAP_FOWNER: u32 = 3;
pub const CAP_FSETID: u32 = 4;
pub const CAP_KILL: u32 = 5;
pub const CAP_SETGID: u32 = 6;
pub const CAP_SETUID: u32 = 7;
pub const CAP_SETPCAP: u32 = 8;
pub const CAP_NET_BIND_SERVICE: u32 = 10;
pub const CAP_NET_ADMIN: u32 = 12;
pub const CAP_NET_RAW: u32 = 13;
pub const CAP_SYS_CHROOT: u32 = 18;
pub const CAP_SYS_PTRACE: u32 = 19;
pub const CAP_SYS_ADMIN: u32 = 21;
pub const CAP_SYS_BOOT: u32 = 22;
pub const CAP_SYS_NICE: u32 = 23;
pub const CAP_SYS_RESOURCE: u32 = 24;
pub const CAP_MKNOD: u32 = 27;
pub const CAP_LAST_CAP: u32 = 40;
pub const CAP_FULL_SET: u64 = (1u64 << (CAP_LAST_CAP + 1)) - 1;

pub const OVERFLOW_ID: u32 = 65534;
pub const MAX_NS_DEPTH: u32 = 32;

#[inline]
pub const fn cap_bit(cap: u32) -> u64 {
    if cap <= CAP_LAST_CAP { 1u64 << cap } else { 0 }
}

static NEXT_NS_ID: AtomicU64 = AtomicU64::new(0xF000_0001);
fn alloc_ns_id() -> u64 {
    NEXT_NS_ID.fetch_add(1, Ordering::Relaxed)
}

// ---- User Namespace ----

#[derive(Clone, Copy, Debug)]
pub struct IdExtent {
    pub ns_id: u32,
    pub host_id: u32,
    pub count: u32,
}

pub struct UserNs {
    pub id: u64,
    pub level: u32,
    pub is_init: bool,
    pub parent: Option<Arc<UserNs>>,
    pub owner_kuid: u32,
    pub owner_kgid: u32,
    // Lock-free single-extent cache (write-once; 0=unmapped, 1=single extent, 2=multi-extent).
    uid_fast_state: AtomicU8,
    uid_fast_ns: AtomicU32,
    uid_fast_host: AtomicU32,
    uid_fast_cnt: AtomicU32,
    gid_fast_state: AtomicU8,
    gid_fast_ns: AtomicU32,
    gid_fast_host: AtomicU32,
    gid_fast_cnt: AtomicU32,
    uid_map: SpinLock<Option<Vec<IdExtent>>>,
    gid_map: SpinLock<Option<Vec<IdExtent>>>,
    setgroups_denied: AtomicBool,
}

impl UserNs {
    fn new_init() -> Arc<Self> {
        Arc::new(Self {
            id: alloc_ns_id(),
            level: 0,
            is_init: true,
            parent: None,
            owner_kuid: 0,
            owner_kgid: 0,
            uid_fast_state: AtomicU8::new(0),
            uid_fast_ns: AtomicU32::new(0),
            uid_fast_host: AtomicU32::new(0),
            uid_fast_cnt: AtomicU32::new(0),
            gid_fast_state: AtomicU8::new(0),
            gid_fast_ns: AtomicU32::new(0),
            gid_fast_host: AtomicU32::new(0),
            gid_fast_cnt: AtomicU32::new(0),
            uid_map: SpinLock::new(None),
            gid_map: SpinLock::new(None),
            setgroups_denied: AtomicBool::new(false),
        })
    }

    pub fn new_child(parent: Arc<UserNs>, owner_kuid: u32, owner_kgid: u32) -> KResult<Arc<Self>> {
        if parent.level >= MAX_NS_DEPTH {
            return Err(Errno(87)); // EUSERS
        }
        // Linux `kernel/user_namespace.c` (`create_user_ns`): child inherits parent's
        // `USERNS_SETGROUPS_ALLOWED` flag (once denied, descendants stay denied).
        let parent_denied = !parent.setgroups_allowed();
        Ok(Arc::new(Self {
            id: alloc_ns_id(),
            level: parent.level + 1,
            is_init: false,
            parent: Some(parent),
            owner_kuid,
            owner_kgid,
            uid_fast_state: AtomicU8::new(0),
            uid_fast_ns: AtomicU32::new(0),
            uid_fast_host: AtomicU32::new(0),
            uid_fast_cnt: AtomicU32::new(0),
            gid_fast_state: AtomicU8::new(0),
            gid_fast_ns: AtomicU32::new(0),
            gid_fast_host: AtomicU32::new(0),
            gid_fast_cnt: AtomicU32::new(0),
            uid_map: SpinLock::new(None),
            gid_map: SpinLock::new(None),
            setgroups_denied: AtomicBool::new(parent_denied),
        }))
    }

    #[inline]
    pub fn from_kuid(&self, kuid: u32) -> u32 {
        if self.is_init {
            return kuid;
        }
        match self.uid_fast_state.load(Ordering::Acquire) {
            0 => OVERFLOW_ID,
            1 => {
                let h = self.uid_fast_host.load(Ordering::Relaxed);
                let c = self.uid_fast_cnt.load(Ordering::Relaxed);
                if kuid >= h && (kuid - h) < c {
                    self.uid_fast_ns.load(Ordering::Relaxed) + (kuid - h)
                } else {
                    OVERFLOW_ID
                }
            }
            _ => Self::map_from_host(&self.uid_map, kuid),
        }
    }

    #[inline]
    pub fn from_kgid(&self, kgid: u32) -> u32 {
        if self.is_init {
            return kgid;
        }
        match self.gid_fast_state.load(Ordering::Acquire) {
            0 => OVERFLOW_ID,
            1 => {
                let h = self.gid_fast_host.load(Ordering::Relaxed);
                let c = self.gid_fast_cnt.load(Ordering::Relaxed);
                if kgid >= h && (kgid - h) < c {
                    self.gid_fast_ns.load(Ordering::Relaxed) + (kgid - h)
                } else {
                    OVERFLOW_ID
                }
            }
            _ => Self::map_from_host(&self.gid_map, kgid),
        }
    }

    #[inline]
    pub fn to_kuid(&self, ns_uid: u32) -> Option<u32> {
        if self.is_init {
            return Some(ns_uid);
        }
        match self.uid_fast_state.load(Ordering::Acquire) {
            0 => None,
            1 => {
                let n = self.uid_fast_ns.load(Ordering::Relaxed);
                let c = self.uid_fast_cnt.load(Ordering::Relaxed);
                if ns_uid >= n && (ns_uid - n) < c {
                    Some(self.uid_fast_host.load(Ordering::Relaxed) + (ns_uid - n))
                } else {
                    None
                }
            }
            _ => Self::map_to_host(&self.uid_map, ns_uid),
        }
    }

    #[inline]
    pub fn to_kgid(&self, ns_gid: u32) -> Option<u32> {
        if self.is_init {
            return Some(ns_gid);
        }
        match self.gid_fast_state.load(Ordering::Acquire) {
            0 => None,
            1 => {
                let n = self.gid_fast_ns.load(Ordering::Relaxed);
                let c = self.gid_fast_cnt.load(Ordering::Relaxed);
                if ns_gid >= n && (ns_gid - n) < c {
                    Some(self.gid_fast_host.load(Ordering::Relaxed) + (ns_gid - n))
                } else {
                    None
                }
            }
            _ => Self::map_to_host(&self.gid_map, ns_gid),
        }
    }

    #[inline]
    pub fn kuid_mapped(&self, kuid: u32) -> bool {
        if self.is_init {
            return true;
        }
        match self.uid_fast_state.load(Ordering::Acquire) {
            0 => false,
            1 => {
                let h = self.uid_fast_host.load(Ordering::Relaxed);
                let c = self.uid_fast_cnt.load(Ordering::Relaxed);
                kuid >= h && (kuid - h) < c
            }
            _ => self.uid_map.lock().as_ref().map_or(false, |v| {
                v.iter().any(|e| kuid >= e.host_id && (kuid - e.host_id) < e.count)
            }),
        }
    }

    fn map_from_host(lock: &SpinLock<Option<Vec<IdExtent>>>, host_id: u32) -> u32 {
        let g = lock.lock();
        if let Some(extents) = g.as_ref() {
            for e in extents {
                if host_id >= e.host_id && (host_id - e.host_id) < e.count {
                    return e.ns_id + (host_id - e.host_id);
                }
            }
        }
        OVERFLOW_ID
    }

    fn map_to_host(lock: &SpinLock<Option<Vec<IdExtent>>>, ns_id: u32) -> Option<u32> {
        let g = lock.lock();
        if let Some(extents) = g.as_ref() {
            for e in extents {
                if ns_id >= e.ns_id && (ns_id - e.ns_id) < e.count {
                    return Some(e.host_id + (ns_id - e.ns_id));
                }
            }
        }
        None
    }

    pub fn setgroups_allowed(&self) -> bool {
        !self.setgroups_denied.load(Ordering::Acquire)
    }

    pub fn format_setgroups(&self) -> Vec<u8> {
        if self.setgroups_allowed() { b"allow\n".to_vec() } else { b"deny\n".to_vec() }
    }

    pub fn write_setgroups(&self, data: &[u8]) -> KResult<()> {
        if self.is_init {
            return Err(EPERM);
        }
        let s = core::str::from_utf8(data).map_err(|_| EINVAL)?.trim();
        match s {
            "deny" => {
                // Once gid_map is written, setgroups cannot be switched to deny.
                if self.gid_map.lock().is_some() {
                    return Err(EPERM);
                }
                self.setgroups_denied.store(true, Ordering::Release);
                Ok(())
            }
            "allow" => {
                if self.setgroups_denied.load(Ordering::Acquire) {
                    return Err(EPERM);
                }
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    pub fn format_map(&self, is_gid: bool) -> Vec<u8> {
        if self.is_init {
            return format!("{:>10} {:>10} {:>10}\n", 0u32, 0u32, u32::MAX).into_bytes();
        }
        let lock = if is_gid { &self.gid_map } else { &self.uid_map };
        let g = lock.lock();
        let Some(extents) = g.as_ref() else {
            return Vec::new();
        };
        let Some(parent) = self.parent.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for e in extents {
            let outside = if is_gid { parent.from_kgid(e.host_id) } else { parent.from_kuid(e.host_id) };
            out.extend_from_slice(format!("{:>10} {:>10} {:>10}\n", e.ns_id, outside, e.count).as_bytes());
        }
        out
    }

    /// Write `/proc/<pid>/uid_map` or `gid_map` (write-once, Linux semantics).
    pub fn write_map(
        &self,
        is_gid: bool,
        data: &[u8],
        writer_user_ns: &Arc<UserNs>,
        writer_keuid: u32,
        writer_kegid: u32,
        writer_cap_eff: u64,
    ) -> KResult<()> {
        if self.is_init {
            return Err(EPERM);
        }
        let parent = self.parent.as_ref().ok_or(EPERM)?;
        // Linux: only from the namespace itself or its parent
        if !core::ptr::eq(Arc::as_ptr(writer_user_ns), self) && !Arc::ptr_eq(writer_user_ns, parent) { return Err(EPERM) }
        let text = core::str::from_utf8(data).map_err(|_| EINVAL)?;
        let mut raw: Vec<(u32, u32, u32)> = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let mut it = line.split_ascii_whitespace();
            let ns_id: u32 = it.next().ok_or(EINVAL)?.parse().map_err(|_| EINVAL)?;
            let outside_id: u32 = it.next().ok_or(EINVAL)?.parse().map_err(|_| EINVAL)?;
            let count: u32 = it.next().ok_or(EINVAL)?.parse().map_err(|_| EINVAL)?;
            if it.next().is_some() || count == 0 {
                return Err(EINVAL);
            }
            if ns_id.checked_add(count - 1).is_none() || outside_id.checked_add(count - 1).is_none() {
                return Err(EINVAL);
            }
            // Reject u32::MAX (INVALID_UID/GID)
            if ns_id == u32::MAX || outside_id == u32::MAX || ns_id + (count - 1) == u32::MAX || outside_id + (count - 1) == u32::MAX {
                return Err(EINVAL);
            }
            raw.push((ns_id, outside_id, count));
            if raw.len() > 340 {
                return Err(EINVAL);
            }
        }
        if raw.is_empty() {
            return Err(EINVAL);
        }
        // Check overlaps in both ns_id and outside_id
        for i in 0..raw.len() {
            for j in (i + 1)..raw.len() {
                let (a0, b0, c0) = raw[i];
                let (a1, b1, c1) = raw[j];
                let ov = |x0: u32, l0: u32, x1: u32, l1: u32| {
                    (x0 as u64) < (x1 as u64 + l1 as u64) && (x1 as u64) < (x0 as u64 + l0 as u64)
                };
                if ov(a0, c0, a1, c1) || ov(b0, c0, b1, c1) {
                    return Err(EINVAL);
                }
            }
        }

        // Translate outside_id through parent UserNs into host kuid/kgid
        let mut translated = Vec::with_capacity(raw.len());
        for (ns_id, outside_id, count) in raw {
            let host_start = if is_gid {
                parent.to_kgid(outside_id)
            } else {
                parent.to_kuid(outside_id)
            }
            .ok_or(EPERM)?;
            // Verify entire extent is mapped contiguously in parent
            if count > 1 {
                let host_end = if is_gid {
                    parent.to_kgid(outside_id + count - 1)
                } else {
                    parent.to_kuid(outside_id + count - 1)
                }
                .ok_or(EPERM)?;
                if host_end != host_start + count - 1 {
                    return Err(EPERM);
                }
            }
            translated.push(IdExtent { ns_id, host_id: host_start, count });
        }

        // Privilege check: CAP_SETUID/CAP_SETGID in parent UserNs OR unprivileged self-mapping
        let need_cap = if is_gid { CAP_SETGID } else { CAP_SETUID };
        let parent_priv = ns_capable(writer_user_ns, writer_keuid, writer_cap_eff, parent, need_cap);
        if !parent_priv {
            // Unprivileged self-mapping: single extent of length 1 matching writer's own keuid/kegid
            // and writer must own this namespace (and for gid_map, setgroups must be "deny").
            if translated.len() != 1 || translated[0].count != 1 {
                return Err(EPERM);
            }
            if is_gid {
                if self.setgroups_allowed() {
                    return Err(EPERM);
                }
                if translated[0].host_id != writer_kegid || self.owner_kuid != writer_keuid {
                    return Err(EPERM);
                }
            } else if translated[0].host_id != writer_keuid || self.owner_kuid != writer_keuid {
                return Err(EPERM);
            }
        }

        let lock = if is_gid { &self.gid_map } else { &self.uid_map };
        let mut g = lock.lock();
        if g.is_some() {
            return Err(EPERM);
        }
        let fast_single = if translated.len() == 1 { Some(translated[0]) } else { None };
        *g = Some(translated);
        if is_gid {
            if let Some(e) = fast_single {
                self.gid_fast_ns.store(e.ns_id, Ordering::Relaxed);
                self.gid_fast_host.store(e.host_id, Ordering::Relaxed);
                self.gid_fast_cnt.store(e.count, Ordering::Relaxed);
                self.gid_fast_state.store(1, Ordering::Release);
            } else {
                self.gid_fast_state.store(2, Ordering::Release);
            }
        } else if let Some(e) = fast_single {
            self.uid_fast_ns.store(e.ns_id, Ordering::Relaxed);
            self.uid_fast_host.store(e.host_id, Ordering::Relaxed);
            self.uid_fast_cnt.store(e.count, Ordering::Relaxed);
            self.uid_fast_state.store(1, Ordering::Release);
        } else {
            self.uid_fast_state.store(2, Ordering::Release);
        }
        Ok(())
    }
}

/// Linux `cap_capable` semantics: does a credential `(proc_user_ns, proc_keuid, proc_cap_eff)`
/// hold `cap` over `target_ns`?
#[inline]
pub fn ns_capable(
    proc_user_ns: &Arc<UserNs>,
    proc_keuid: u32,
    proc_cap_eff: u64,
    target_ns: &Arc<UserNs>,
    cap: u32,
) -> bool {
    if Arc::ptr_eq(proc_user_ns, target_ns) {
        return (proc_cap_eff & cap_bit(cap)) != 0;
    }
    ns_capable_slow(proc_user_ns, proc_keuid, proc_cap_eff & cap_bit(cap) != 0, target_ns)
}

#[cold]
#[inline(never)]
fn ns_capable_slow(proc_user_ns: &Arc<UserNs>, proc_keuid: u32, has_cap: bool, target_ns: &Arc<UserNs>) -> bool {
    let mut cur = target_ns;
    while let Some(parent) = cur.parent.as_ref() {
        if Arc::ptr_eq(parent, proc_user_ns) {
            // a capability in a namespace holds over those below it, as the owner's does
            return has_cap || cur.owner_kuid == proc_keuid;
        }
        cur = parent;
    }
    false
}

// ---- PID Namespace ----

pub struct PidNs {
    pub id: u64,
    pub level: u32,
    pub is_init: bool,
    pub parent: Option<Arc<PidNs>>,
    pub user_ns: Arc<UserNs>,
    pub next_pid: AtomicI32,
    pub reaper: SpinLock<Weak<Process>>,
    pub dead: AtomicBool,
    pub procs: SpinLock<BTreeMap<i32, Weak<Process>>>,
    pub tasks: SpinLock<BTreeMap<i32, Weak<Task>>>,
}

impl PidNs {
    fn new_init(user_ns: Arc<UserNs>) -> Arc<Self> {
        Arc::new(Self {
            id: alloc_ns_id(),
            level: 0,
            is_init: true,
            parent: None,
            user_ns,
            next_pid: AtomicI32::new(1),
            reaper: SpinLock::new(Weak::new()),
            dead: AtomicBool::new(false),
            procs: SpinLock::new(BTreeMap::new()),
            tasks: SpinLock::new(BTreeMap::new()),
        })
    }

    pub fn new_child(parent: Arc<PidNs>, user_ns: Arc<UserNs>) -> KResult<Arc<Self>> {
        if parent.level >= MAX_NS_DEPTH {
            return Err(EINVAL);
        }
        Ok(Arc::new(Self {
            id: alloc_ns_id(),
            level: parent.level + 1,
            is_init: false,
            parent: Some(parent),
            user_ns,
            next_pid: AtomicI32::new(1),
            reaper: SpinLock::new(Weak::new()),
            dead: AtomicBool::new(false),
            procs: SpinLock::new(BTreeMap::new()),
            tasks: SpinLock::new(BTreeMap::new()),
        }))
    }

    pub fn alloc_local_id(&self) -> KResult<i32> {
        if self.dead.load(Ordering::Acquire) {
            return Err(ENOMEM);
        }
        let id = self.next_pid.fetch_add(1, Ordering::Relaxed);
        if id <= 0 {
            return Err(EAGAIN);
        }
        Ok(id)
    }

    pub fn register_proc(&self, vpid: i32, p: &Arc<Process>) {
        if !self.is_init {
            if vpid == 1 {
                *self.reaper.lock() = Arc::downgrade(p);
            }
            self.procs.lock().insert(vpid, Arc::downgrade(p));
        }
    }

    pub fn register_task(&self, vtid: i32, t: &Arc<Task>) {
        if !self.is_init {
            self.tasks.lock().insert(vtid, Arc::downgrade(t));
        }
    }

    pub fn unregister_proc(&self, vpid: i32) {
        if !self.is_init {
            self.procs.lock().remove(&vpid);
        }
    }

    pub fn unregister_task(&self, vtid: i32) {
        if !self.is_init {
            self.tasks.lock().remove(&vtid);
        }
    }

    pub fn find_proc(&self, vpid: i32) -> Option<Arc<Process>> {
        if self.is_init {
            return crate::task::process::find_proc(vpid);
        }
        self.procs.lock().get(&vpid).and_then(|w| w.upgrade())
    }

    pub fn find_task(&self, vtid: i32) -> Option<Arc<Task>> {
        if self.is_init {
            return crate::task::find_task(vtid);
        }
        self.tasks.lock().get(&vtid).and_then(|w| w.upgrade())
    }

    pub fn all_procs(&self) -> Vec<(i32, Arc<Process>)> {
        if self.is_init {
            return crate::task::process::all_procs().into_iter().map(|p| (p.pid, p)).collect();
        }
        self.procs
            .lock()
            .iter()
            .filter_map(|(&vpid, w)| w.upgrade().map(|p| (vpid, p)))
            .collect()
    }

    pub fn is_ancestor_of(ancestor: &Arc<PidNs>, mut descendant: &Arc<PidNs>) -> bool {
        while descendant.level > ancestor.level {
            if let Some(p) = descendant.parent.as_ref() {
                if Arc::ptr_eq(p, ancestor) {
                    return true;
                }
                descendant = p;
            } else {
                break;
            }
        }
        false
    }
}

// ---- Mount Namespace ----

pub struct MountNs {
    pub id: u64,
    pub is_init: bool,
    pub user_ns: Arc<UserNs>,
    pub mounts: SpinLock<Vec<crate::fs::Mount>>,
}

impl MountNs {
    fn new_init(user_ns: Arc<UserNs>) -> Arc<Self> {
        Arc::new(Self {
            id: alloc_ns_id(),
            is_init: true,
            user_ns,
            mounts: SpinLock::new(Vec::new()),
        })
    }

    pub fn new_child(parent: &Arc<MountNs>, user_ns: Arc<UserNs>) -> Arc<Self> {
        let cloned = if parent.is_init {
            crate::fs::snapshot_init_mounts()
        } else {
            parent.mounts.lock().clone()
        };
        Arc::new(Self {
            id: alloc_ns_id(),
            is_init: false,
            user_ns,
            mounts: SpinLock::new(cloned),
        })
    }
}

// ---- Network Namespace ----

pub struct NetNs {
    pub id: u64,
    pub is_init: bool,
    pub user_ns: Arc<UserNs>,
    pub lo_up: AtomicBool,
    pub inet: Option<crate::inet::NetNsState>,
    pub abstract_unix: SpinLock<BTreeMap<Vec<u8>, Weak<crate::net::Socket>>>,
}

impl NetNs {
    fn new_init(user_ns: Arc<UserNs>) -> Arc<Self> {
        Arc::new(Self {
            id: alloc_ns_id(),
            is_init: true,
            user_ns,
            lo_up: AtomicBool::new(true),
            inet: None,
            abstract_unix: SpinLock::new(BTreeMap::new()),
        })
    }

    pub fn new_child(user_ns: Arc<UserNs>) -> Arc<Self> {
        Arc::new(Self {
            id: alloc_ns_id(),
            is_init: false,
            user_ns,
            lo_up: AtomicBool::new(false),
            inet: Some(crate::inet::NetNsState::new()),
            abstract_unix: SpinLock::new(BTreeMap::new()),
        })
    }
}

// ---- Unified NsProxy ----

pub struct NsProxy {
    pub mnt_ns: Arc<MountNs>,
    pub pid_ns_for_children: Arc<PidNs>,
    pub net_ns: Arc<NetNs>,
}

static INIT_USER_NS: Once<Arc<UserNs>> = Once::new();
static INIT_PID_NS: Once<Arc<PidNs>> = Once::new();
static INIT_MNT_NS: Once<Arc<MountNs>> = Once::new();
static INIT_NET_NS: Once<Arc<NetNs>> = Once::new();
static INIT_NSPROXY: Once<Arc<NsProxy>> = Once::new();

pub fn init() {
    let u = UserNs::new_init();
    let p = PidNs::new_init(u.clone());
    let m = MountNs::new_init(u.clone());
    let n = NetNs::new_init(u.clone());
    let proxy = Arc::new(NsProxy {
        mnt_ns: m.clone(),
        pid_ns_for_children: p.clone(),
        net_ns: n.clone(),
    });
    INIT_USER_NS.set(u);
    INIT_PID_NS.set(p);
    INIT_MNT_NS.set(m);
    INIT_NET_NS.set(n);
    INIT_NSPROXY.set(proxy);
}

#[inline] pub fn init_user_ns() -> &'static Arc<UserNs> { INIT_USER_NS.get() }
#[inline] pub fn init_pid_ns() -> &'static Arc<PidNs> { INIT_PID_NS.get() }
#[inline] pub fn init_mnt_ns() -> &'static Arc<MountNs> { INIT_MNT_NS.get() }
#[inline] pub fn init_net_ns() -> &'static Arc<NetNs> { INIT_NET_NS.get() }
#[inline] pub fn init_nsproxy() -> &'static Arc<NsProxy> { INIT_NSPROXY.get() }
