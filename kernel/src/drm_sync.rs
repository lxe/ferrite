//! Linux DRM Syncobj + Timeline Syncobj (`DRM_IOCTL_SYNCOBJ_*`, `0xC0..=0xCA`)
//! and `sync_file` FD (`poll`, `SYNC_IOC_MERGE`, `SYNC_IOC_FILE_INFO`) for modern
//! explicit synchronization (`wlroots` / Wayland `linux-drm-syncobj-v1`, Vulkan,
#![deny(unsafe_code)]
//! `libEGL_nvidia`, and `nvidia-drm`).
use alloc::{
    collections::BTreeMap,
    sync::Arc,
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use crate::{
    errno::*,
    fs::{alloc_ino, File, Inode, Stat, O_RDWR, POLLIN, POLLRDNORM, S_IFREG},
    mm::uaccess,
    sync::SpinLock,
    task::{current, wait::{wait_until, WaitQueue}},
};

/// A fence that can transition once from unsignaled -> signaled and wake waiters.
pub struct DrmFence {
    signaled: AtomicBool,
    signaled_ns: AtomicU64,
    wq: WaitQueue,
    callbacks: SpinLock<Vec<alloc::boxed::Box<dyn FnOnce() + Send>>>,
}

impl DrmFence {
    pub fn new(signaled: bool) -> Arc<Self> {
        Arc::new(Self {
            signaled: AtomicBool::new(signaled),
            signaled_ns: AtomicU64::new(if signaled { crate::time::now() } else { 0 }),
            wq: WaitQueue::new(),
            callbacks: SpinLock::new(Vec::new()),
        })
    }
    #[inline]
    pub fn is_signaled(&self) -> bool {
        self.signaled.load(Ordering::Acquire)
    }
    #[inline]
    pub fn timestamp_ns(&self) -> u64 {
        self.signaled_ns.load(Ordering::Acquire)
    }
    pub fn signal(&self) {
        if !self.signaled.swap(true, Ordering::AcqRel) {
            self.signaled_ns.store(crate::time::now(), Ordering::Release);
            let cbs = core::mem::take(&mut *self.callbacks.lock());
            for cb in cbs { cb(); }
            self.wq.wake_all();
        }
    }
    pub fn add_callback<F: FnOnce() + Send + 'static>(&self, cb: F) {
        if self.is_signaled() {
            cb();
            return;
        }
        let mut list = self.callbacks.lock();
        if self.is_signaled() {
            drop(list);
            cb();
        } else {
            list.push(alloc::boxed::Box::new(cb));
        }
    }
    pub fn wait(&self, deadline_ns: Option<u64>) -> KResult<bool> {
        if self.is_signaled() { return Ok(true) }
        match wait_until(&[&self.wq], deadline_ns, || if self.is_signaled() { Some(()) } else { None }) {
            Ok(()) => Ok(true),
            Err(ETIMEDOUT) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// A `sync_file` file descriptor wrapping a `DrmFence` (pollable with `POLLIN`).
pub struct SyncFile {
    pub fence: Arc<DrmFence>,
    ino: u64,
}

impl SyncFile {
    pub fn create_fd(fence: Arc<DrmFence>, cloexec: bool) -> KResult<i32> {
        let node = Arc::new(Self { fence, ino: alloc_ino() });
        let f = File::new(node, O_RDWR, b"anon_inode:sync_file".to_vec())?;
        current().fdt().lock().alloc(f, cloexec)
    }
    pub fn from_fd(fd: i32) -> KResult<Arc<DrmFence>> {
        let f = crate::syscall::fs::file(fd)?;
        let sf = f.inode.as_any().downcast_ref::<SyncFile>().ok_or(EINVAL)?;
        Ok(sf.fence.clone())
    }
}

fn ne_u32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map(u32::from_ne_bytes).unwrap_or(0)
}
fn ne_u64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).and_then(|s| <[u8; 8]>::try_from(s).ok()).map(u64::from_ne_bytes).unwrap_or(0)
}

impl Inode for SyncFile {
    fn stat(&self) -> Stat { Stat { dev: 12, ino: self.ino, mode: S_IFREG | 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn poll(&self, _f: &File) -> u32 { if self.fence.is_signaled() { POLLIN | POLLRDNORM } else { 0 } }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.fence.wq) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        const SYNC_IOC_MERGE: u32 = 0xc030_3e03;
        const SYNC_IOC_FILE_INFO: u32 = 0xc038_3e04;
        const SYNC_IOC_SET_DEADLINE: u32 = 0x4010_3e05;
        match cmd {
            SYNC_IOC_SET_DEADLINE => Ok(0),
            SYNC_IOC_MERGE => {
                // struct sync_merge_data { char name[32]; s32 fd2; s32 fence; u32 flags; u32 pad; }
                let mut b = [0u8; 48];
                uaccess::copy_from_user(&mut b, arg)?;
                let fd2 = ne_u32(&b, 32) as i32;
                let f2 = SyncFile::from_fd(fd2)?;
                let merged = DrmFence::new(self.fence.is_signaled() && f2.is_signaled());
                if !merged.is_signaled() {
                    let rem = Arc::new(AtomicU32::new((!self.fence.is_signaled()) as u32 + (!f2.is_signaled()) as u32));
                    if !self.fence.is_signaled() {
                        let m = merged.clone(); let r = rem.clone();
                        self.fence.add_callback(move || { if r.fetch_sub(1, Ordering::AcqRel) == 1 { m.signal(); } });
                    }
                    if !f2.is_signaled() {
                        let m = merged.clone(); let r = rem.clone();
                        f2.add_callback(move || { if r.fetch_sub(1, Ordering::AcqRel) == 1 { m.signal(); } });
                    }
                }
                let out_fd = SyncFile::create_fd(merged, true)?;
                b[36..40].copy_from_slice(&out_fd.to_ne_bytes());
                uaccess::copy_to_user(arg, &b)?;
                Ok(0)
            }
            SYNC_IOC_FILE_INFO => {
                // struct sync_file_info { char name[32]; s32 status; u32 flags; u32 num_fences; u32 pad; u64 sync_fence_info; }
                let mut b = [0u8; 56];
                uaccess::copy_from_user(&mut b, arg)?;
                b[0..9].copy_from_slice(b"ferrite\0\0");
                let status: i32 = if self.fence.is_signaled() { 1 } else { 0 };
                b[32..36].copy_from_slice(&status.to_ne_bytes());
                b[36..40].copy_from_slice(&0u32.to_ne_bytes());
                let num_fences = ne_u32(&b, 40);
                b[40..44].copy_from_slice(&1u32.to_ne_bytes());
                let ptr = ne_u64(&b, 48);
                if num_fences >= 1 && ptr != 0 {
                    // struct sync_fence_info (linux/sync_file.h): 32+32+4+4+8 = 80 bytes!
                    let mut fi = [0u8; 80];
                    fi[0..7].copy_from_slice(b"nvidia\0");
                    fi[32..39].copy_from_slice(b"nvidia\0");
                    fi[64..68].copy_from_slice(&status.to_ne_bytes());
                    let ts = if status > 0 { self.fence.timestamp_ns().max(1) } else { 0 };
                    fi[72..80].copy_from_slice(&ts.to_ne_bytes());
                    uaccess::copy_to_user(ptr, &fi)?;
                }
                uaccess::copy_to_user(arg, &b)?;
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

struct SyncObjState {
    /// Binary fence (point 0) + timeline points (`point -> fence`).
    binary: Option<Arc<DrmFence>>,
    timeline: BTreeMap<u64, Arc<DrmFence>>,
    signaled_point: u64,
}

/// Kernel DRM SyncObj supporting both binary and 64-bit timeline points.
pub struct SyncObj {
    st: SpinLock<SyncObjState>,
    wq: WaitQueue,
}

impl SyncObj {
    pub fn new(signaled: bool) -> Arc<Self> {
        Arc::new(Self {
            st: SpinLock::new(SyncObjState {
                binary: if signaled { Some(DrmFence::new(true)) } else { None },
                timeline: BTreeMap::new(),
                signaled_point: 0,
            }),
            wq: WaitQueue::new(),
        })
    }

    pub fn add_point(self: &Arc<Self>, point: u64, fence: Arc<DrmFence>) {
        let already = fence.is_signaled();
        let replaced = {
            let mut s = self.st.lock();
            if point == 0 {
                s.binary.replace(fence.clone())
            } else {
                if already && point > s.signaled_point {
                    s.signaled_point = point;
                }
                s.timeline.insert(point, fence.clone())
            }
        };
        drop(replaced);
        if already {
            self.wq.wake_all();
        } else {
            let weak = Arc::downgrade(self);
            fence.add_callback(move || {
                if let Some(so) = weak.upgrade() {
                    if point != 0 {
                        let mut s = so.st.lock();
                        if point > s.signaled_point { s.signaled_point = point; }
                    }
                    so.wq.wake_all();
                }
            });
            self.wq.wake_all();
        }
    }

    pub fn signal_point(&self, point: u64) {
        // Collect fences to signal and replaced fences while holding `st`, then
        // drop `st` BEFORE signaling or dropping old fences.
        let mut to_signal: Vec<Arc<DrmFence>> = Vec::new();
        let mut replaced: Option<Arc<DrmFence>> = None;
        {
            let mut s = self.st.lock();
            if point == 0 {
                if let Some(f) = &s.binary {
                    to_signal.push(f.clone());
                } else {
                    s.binary = Some(DrmFence::new(true));
                }
            } else {
                if point > s.signaled_point { s.signaled_point = point; }
                for (&pt, f) in s.timeline.iter() {
                    if pt <= point && !f.is_signaled() {
                        to_signal.push(f.clone());
                    }
                }
                replaced = s.timeline.insert(point, DrmFence::new(true));
            }
        }
        drop(replaced);
        for f in to_signal {
            f.signal();
        }
        self.wq.wake_all();
    }

    pub fn reset(&self) {
        let (old_bin, old_tl) = {
            let mut s = self.st.lock();
            s.signaled_point = 0;
            (s.binary.take(), core::mem::take(&mut s.timeline))
        };
        drop(old_bin);
        drop(old_tl);
    }

    pub fn find_fence(&self, point: u64) -> Option<Arc<DrmFence>> {
        let s = self.st.lock();
        if point == 0 {
            if let Some(f) = &s.binary { return Some(f.clone()) }
            return s.timeline.values().next_back().cloned();
        }
        if s.signaled_point >= point {
            return Some(DrmFence::new(true));
        }
        if let Some(f) = s.timeline.get(&point) {
            return Some(f.clone());
        }
        s.timeline.range(point..).next().map(|(_, f)| f.clone())
    }

    pub fn query_point(&self, last_submitted: bool) -> u64 {
        let s = self.st.lock();
        if last_submitted {
            return s.timeline.keys().next_back().copied().unwrap_or(s.signaled_point).max(s.signaled_point);
        }
        let mut best = s.signaled_point;
        for (&pt, f) in &s.timeline {
            if f.is_signaled() {
                if pt > best { best = pt; }
            } else {
                break;
            }
        }
        best
    }

    pub fn is_point_available(&self, point: u64) -> bool {
        let s = self.st.lock();
        if point == 0 {
            s.binary.is_some() || !s.timeline.is_empty()
        } else {
            s.signaled_point >= point || s.timeline.range(point..).next().is_some()
        }
    }

    pub fn is_point_signaled(&self, point: u64) -> bool {
        let s = self.st.lock();
        if point == 0 {
            s.binary.as_ref().map(|f| f.is_signaled()).unwrap_or(false)
                || s.timeline.values().next_back().map(|f| f.is_signaled()).unwrap_or(false)
        } else {
            s.signaled_point >= point
                || s.timeline.range(point..).next().map(|(_, f)| f.is_signaled()).unwrap_or(false)
        }
    }
}

/// Exported syncobj file (`DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD` without `EXPORT_SYNC_FILE`).
struct SyncObjFile {
    obj: Arc<SyncObj>,
    ino: u64,
}
impl Inode for SyncObjFile {
    fn stat(&self) -> Stat { Stat { dev: 12, ino: self.ino, mode: S_IFREG | 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn as_any(&self) -> &dyn Any { self }
}

/// Per-DRM-file syncobj handle table (`handle: u32 -> Arc<SyncObj>`).
pub struct SyncObjTable {
    map: SpinLock<BTreeMap<u32, Arc<SyncObj>>>,
    next: AtomicU32,
}

impl SyncObjTable {
    pub fn new() -> Self {
        Self { map: SpinLock::new(BTreeMap::new()), next: AtomicU32::new(1) }
    }
    pub fn get(&self, h: u32) -> KResult<Arc<SyncObj>> {
        self.map.lock().get(&h).cloned().ok_or(ENOENT)
    }
    fn insert(&self, obj: Arc<SyncObj>) -> u32 {
        let h = self.next.fetch_add(1, Ordering::Relaxed);
        self.map.lock().insert(h, obj);
        h
    }

    /// Dispatch `DRM_IOCTL_SYNCOBJ_*` (`nr = 0xBF..=0xC5 | 0xCA..=0xCD`).
    pub fn ioctl(&self, nr: u32, b: &mut [u8]) -> KResult<i64> {
        let g32 = |o: usize| ne_u32(b, o);
        let g64 = |o: usize| ne_u64(b, o);
        let p32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_ne_bytes());
        match nr {
            0xBF => { // DRM_IOCTL_SYNCOBJ_CREATE { u32 handle; u32 flags; }
                let flags = g32(4);
                let h = self.insert(SyncObj::new((flags & 1) != 0));
                p32(b, 0, h);
            }
            0xC0 => { // DRM_IOCTL_SYNCOBJ_DESTROY { u32 handle; u32 pad; }
                self.map.lock().remove(&g32(0)).ok_or(ENOENT)?;
            }
            0xC1 => { // DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD { u32 handle; u32 flags; s32 fd; u32 pad; [u64 point;] }
                let obj = self.get(g32(0))?;
                let flags = g32(4);
                let point = if (flags & 2) != 0 && b.len() >= 24 { g64(16) } else { 0 };
                let fd = if (flags & 1) != 0 {
                    // DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE
                    let fence = obj.find_fence(point).ok_or(EINVAL)?;
                    SyncFile::create_fd(fence, true)?
                } else {
                    let f = File::new(Arc::new(SyncObjFile { obj, ino: alloc_ino() }), O_RDWR, b"anon_inode:syncobj".to_vec())?;
                    current().fdt().lock().alloc(f, true)?
                };
                p32(b, 8, fd as u32);
            }
            0xC2 => { // DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE { u32 handle; u32 flags; s32 fd; u32 pad; [u64 point;] }
                let handle = g32(0);
                let flags = g32(4);
                let fd = g32(8) as i32;
                let point = if (flags & 2) != 0 && b.len() >= 24 { g64(16) } else { 0 };
                let h = if (flags & 1) != 0 {
                    // DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE
                    let fence = SyncFile::from_fd(fd)?;
                    let obj = self.get(handle)?;
                    obj.add_point(point, fence);
                    handle
                } else {
                    let f = crate::syscall::fs::file(fd)?;
                    let obj = f.inode.as_any().downcast_ref::<SyncObjFile>().ok_or(EINVAL)?.obj.clone();
                    self.insert(obj)
                };
                p32(b, 0, h);
            }
            0xC3 => { // DRM_IOCTL_SYNCOBJ_WAIT { u64 handles; s64 timeout_nsec; u32 count_handles; u32 flags; u32 first_signaled; u32 pad; [u64 deadline_nsec;] }
                let h_ptr = g64(0);
                let timeout = g64(8) as i64;
                let count = g32(16) as usize;
                let flags = g32(20);
                if count == 0 || count > 1024 { return Err(EINVAL) }
                let mut hbytes = alloc::vec![0u8; count * 4];
                uaccess::copy_from_user(&mut hbytes, h_ptr)?;
                let mut objs = Vec::with_capacity(count);
                for c in hbytes.chunks_exact(4) {
                    objs.push(self.get(ne_u32(c, 0))?);
                }
                let first = wait_syncobjs(&objs, None, timeout, flags)?;
                p32(b, 24, first);
            }
            0xC4 => { // DRM_IOCTL_SYNCOBJ_RESET { u64 handles; u32 count_handles; u32 pad; }
                let count = g32(8) as usize;
                if count > 1024 { return Err(EINVAL) }
                let mut hbytes = alloc::vec![0u8; count * 4];
                uaccess::copy_from_user(&mut hbytes, g64(0))?;
                for c in hbytes.chunks_exact(4) {
                    self.get(ne_u32(c, 0))?.reset();
                }
            }
            0xC5 => { // DRM_IOCTL_SYNCOBJ_SIGNAL { u64 handles; u32 count_handles; u32 pad; }
                let count = g32(8) as usize;
                if count > 1024 { return Err(EINVAL) }
                let mut hbytes = alloc::vec![0u8; count * 4];
                uaccess::copy_from_user(&mut hbytes, g64(0))?;
                for c in hbytes.chunks_exact(4) {
                    self.get(ne_u32(c, 0))?.signal_point(0);
                }
            }
            0xCA => { // DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT { u64 handles; u64 points; s64 timeout_nsec; u32 count_handles; u32 flags; u32 first_signaled; u32 pad; [u64 deadline_nsec;] }
                let h_ptr = g64(0);
                let p_ptr = g64(8);
                let timeout = g64(16) as i64;
                let count = g32(24) as usize;
                let flags = g32(28);
                if count == 0 || count > 1024 { return Err(EINVAL) }
                let mut hbytes = alloc::vec![0u8; count * 4];
                let mut pbytes = alloc::vec![0u8; count * 8];
                uaccess::copy_from_user(&mut hbytes, h_ptr)?;
                uaccess::copy_from_user(&mut pbytes, p_ptr)?;
                let mut objs = Vec::with_capacity(count);
                let mut pts = Vec::with_capacity(count);
                for i in 0..count {
                    objs.push(self.get(ne_u32(&hbytes, i * 4))?);
                    pts.push(ne_u64(&pbytes, i * 8));
                }
                let first = wait_syncobjs(&objs, Some(&pts), timeout, flags)?;
                p32(b, 32, first);
            }
            0xCB => { // DRM_IOCTL_SYNCOBJ_QUERY { u64 handles; u64 points; u32 handle_count; u32 flags; }
                let count = g32(16) as usize;
                let flags = g32(20);
                if count > 1024 { return Err(EINVAL) }
                let mut hbytes = alloc::vec![0u8; count * 4];
                uaccess::copy_from_user(&mut hbytes, g64(0))?;
                let mut out = Vec::with_capacity(count * 8);
                let last_sub = (flags & 1) != 0;
                for c in hbytes.chunks_exact(4) {
                    let pt = self.get(ne_u32(c, 0))?.query_point(last_sub);
                    out.extend_from_slice(&pt.to_ne_bytes());
                }
                uaccess::copy_to_user(g64(8), &out)?;
            }
            0xCC => { // DRM_IOCTL_SYNCOBJ_TRANSFER { u32 src_handle; u32 dst_handle; u64 src_point; u64 dst_point; u32 flags; u32 pad; }
                let src = self.get(g32(0))?;
                let dst = self.get(g32(4))?;
                let src_pt = g64(8);
                let dst_pt = g64(16);
                let fence = src.find_fence(src_pt).ok_or(EINVAL)?;
                dst.add_point(dst_pt, fence);
            }
            0xCD => { // DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL { u64 handles; u64 points; u32 count_handles; u32 flags; }
                let count = g32(16) as usize;
                if count > 1024 { return Err(EINVAL) }
                let mut hbytes = alloc::vec![0u8; count * 4];
                let mut pbytes = alloc::vec![0u8; count * 8];
                uaccess::copy_from_user(&mut hbytes, g64(0))?;
                uaccess::copy_from_user(&mut pbytes, g64(8))?;
                for i in 0..count {
                    let obj = self.get(ne_u32(&hbytes, i * 4))?;
                    let pt = ne_u64(&pbytes, i * 8);
                    obj.signal_point(pt);
                }
            }
            _ => return Err(EINVAL),
        }
        Ok(0)
    }
}

fn wait_syncobjs(objs: &[Arc<SyncObj>], points: Option<&[u64]>, timeout_abs_ns: i64, flags: u32) -> KResult<u32> {
    let wait_all = (flags & 1) != 0;
    let wait_avail = (flags & 4) != 0; // DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE
    let deadline = if timeout_abs_ns <= 0 {
        Some(0u64)
    } else {
        Some(timeout_abs_ns as u64)
    };
    let ready = |o: &Arc<SyncObj>, pt: u64| -> bool {
        if wait_avail { o.is_point_available(pt) } else { o.is_point_signaled(pt) }
    };
    let check = || -> Option<u32> {
        if wait_all {
            let mut all = true;
            for (i, o) in objs.iter().enumerate() {
                let pt = points.map(|p| p[i]).unwrap_or(0);
                if !ready(o, pt) { all = false; break }
            }
            if all { Some(0) } else { None }
        } else {
            for (i, o) in objs.iter().enumerate() {
                let pt = points.map(|p| p[i]).unwrap_or(0);
                if ready(o, pt) { return Some(i as u32) }
            }
            None
        }
    };
    if let Some(idx) = check() { return Ok(idx) }
    if timeout_abs_ns == 0 { return Err(ETIME) }
    let wqs: Vec<&WaitQueue> = objs.iter().map(|o| &o.wq).collect();
    match wait_until(&wqs, deadline, check) {
        Ok(idx) => Ok(idx),
        Err(ETIMEDOUT) => Err(ETIME),
        Err(e) => Err(e),
    }
}

const ETIME: Errno = Errno(62);
static NEXT_UNIQUE_ID: AtomicU64 = AtomicU64::new(1);
pub fn next_drm_file_id() -> u64 { NEXT_UNIQUE_ID.fetch_add(1, Ordering::Relaxed) }
