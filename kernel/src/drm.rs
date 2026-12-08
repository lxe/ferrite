//! DRM/KMS on the firmware framebuffer (`/dev/dri/card0`, char major 226),
//! what Linux's `simpledrm` offers: one CRTC, primary plane, encoder and
//! connector with native + sub-resolution modes at 120 Hz and 60 Hz, dumb
//! buffers, PRIME export/import, legacy modeset/mode-switching/page-flip
//! ioctls and flip-complete events paced to the active mode's refresh rate.
//! A flip copies the buffer into the framebuffer (centered when smaller than
//! the hardware scanout). Compositors (wlroots, Smithay) drive it like any
//! KMS device; a GPU driver's display engine can later take its place.
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{self, dev::mkdev, File, Inode, IoBuf, Stat, POLLIN, POLLRDNORM, S_IFCHR, S_IFREG};
use crate::mm::{frame, page_ptr, uaccess};
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};

const MAJOR: u64 = 226;

/// Pluggable DRM minor registry (`minor -> open_fn`) so GPU drivers like
/// `nvidia-drm` can register `/dev/dri/card0` (taking over from `simpledrm`)
/// and `/dev/dri/renderD128` (`minor 128`).
type OpenMinorFn = fn(u64) -> KResult<Arc<dyn Inode>>;
static MINORS: SpinLock<BTreeMap<u8, OpenMinorFn>> = SpinLock::new(BTreeMap::new());
static CHRDEV_REGISTERED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn ensure_chrdev() {
    if !CHRDEV_REGISTERED.swap(true, Ordering::AcqRel) {
        fs::dev::register_chrdev(MAJOR, "drm", open_drm_minor);
    }
}

fn open_drm_minor(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let minor = (rdev & 0xff) as u8;
    let f = MINORS.lock().get(&minor).copied().ok_or(ENXIO)?;
    f(rdev)
}

/// Register (or replace) a DRM minor node (`/dev/dri/cardN` or `/dev/dri/renderDN`)
/// and populate its sysfs entries under the PCI device so `libdrm`, `libgbm`,
/// `libEGL_nvidia`, Vulkan ICD, and `wlroots` discover it.
pub fn register_minor(minor: u8, open_fn: OpenMinorFn, pci_bdf: Option<&str>) {
    ensure_chrdev();
    MINORS.lock().insert(minor, open_fn);
    let devname = if minor >= 128 {
        format!("renderD{minor}")
    } else {
        format!("card{minor}")
    };
    let devpath = format!("dri/{devname}");
    let _ = fs::dev::mknod(devpath.as_bytes(), S_IFCHR | 0o666, mkdev(MAJOR, minor as u64));
    let parent = match pci_bdf {
        Some(n) => format!("devices/pci0000:00/{n}"),
        None => "devices/platform/simple-framebuffer.0".into(),
    };
    let node_dir = crate::sysfs::mkdirs(&format!("{parent}/drm/{devname}"));
    let dev_str = format!("{MAJOR}:{minor}\n");
    let major_s = format!("{MAJOR}");
    let minor_s = format!("{minor}");
    let devname_prop = format!("dri/{devname}");
    crate::sysfs::put_file(&node_dir, b"dev", dev_str.as_bytes());
    let _ = node_dir.unlink(b"subsystem", false);
    let _ = node_dir.symlink(b"subsystem", b"../../../../../class/drm");
    let pname = parent.rsplit('/').next().unwrap_or("");
    let _ = node_dir.unlink(b"device", false);
    let _ = node_dir.symlink(b"device", format!("../../../{pname}").as_bytes());
    let class_drm = crate::sysfs::mkdirs("class/drm");
    let _ = class_drm.unlink(devname.as_bytes(), false);
    let _ = class_drm.symlink(devname.as_bytes(), format!("../../{parent}/drm/{devname}").as_bytes());
    let dev_char = crate::sysfs::mkdirs("dev/char");
    let dev_key = format!("{MAJOR}:{minor}");
    let _ = dev_char.unlink(dev_key.as_bytes(), false);
    let _ = dev_char.symlink(dev_key.as_bytes(), format!("../../{parent}/drm/{devname}").as_bytes());
    crate::sysfs::put_uevent(
        &node_dir,
        &format!("/{parent}/drm/{devname}"),
        "drm",
        &[("MAJOR", major_s.as_str()), ("MINOR", minor_s.as_str()), ("DEVNAME", devname_prop.as_str()), ("DEVTYPE", "drm_minor")],
    );
}

/// Shared PRIME DMA-BUF backing interface usable by both `simpledrm` and `nvidia-drm`.
pub trait DmaBufOps: Send + Sync + Any {
    fn size(&self) -> usize;
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(ENODEV) }
    fn mmio_page(&self, _idx: u64) -> Option<(u64, bool)> { None }
    fn page_cache(&self, _idx: u64) -> u64 { 0 }
    fn get_fence(&self) -> Option<Arc<crate::drm_sync::DrmFence>> { None }
    fn set_fence(&self, _fence: Arc<crate::drm_sync::DrmFence>) {}
    fn as_any(&self) -> &dyn Any;
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;
}

/// Shared Linux `dma-buf` inode (`anon_inode:dmabuf`) supporting `mmap` and `DMA_BUF_IOCTL_SYNC`.
pub struct SharedDmaBuf {
    pub ops: Arc<dyn DmaBufOps>,
    ino: u64,
}
impl SharedDmaBuf {
    pub fn new(ops: Arc<dyn DmaBufOps>) -> Arc<Self> {
        Arc::new(Self { ops, ino: fs::alloc_ino() })
    }
    pub fn create_fd(ops: Arc<dyn DmaBufOps>, cloexec: bool) -> KResult<i32> {
        let file = File::new(Self::new(ops), fs::O_RDWR, b"anon_inode:dmabuf".to_vec())?;
        crate::task::current().fdt().lock().alloc(file, cloexec)
    }
}
impl Inode for SharedDmaBuf {
    fn stat(&self) -> Stat {
        Stat { dev: 12, ino: self.ino, mode: S_IFREG | 0o600, nlink: 1, size: self.ops.size() as u64, blksize: 4096, ..Default::default() }
    }
    fn get_page(&self, idx: u64) -> KResult<usize> { self.ops.get_page(idx) }
    fn mmio_page(&self, idx: u64) -> Option<(u64, bool)> { self.ops.mmio_page(idx) }
    fn page_cache(&self, idx: u64) -> u64 { self.ops.page_cache(idx) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        const DMA_BUF_IOCTL_SYNC: u32 = 0x4008_6200;
        const DMA_BUF_SET_NAME_A: u32 = 0x4004_6201;
        const DMA_BUF_SET_NAME_B: u32 = 0x4008_6201;
        const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: u32 = 0xc008_6202;
        const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: u32 = 0x4008_6203;
        match cmd {
            DMA_BUF_IOCTL_SYNC => {
                // x86-64 PCIe is cache-coherent; flush WC store buffer.
                unsafe { core::arch::asm!("sfence") };
                Ok(0)
            }
            DMA_BUF_SET_NAME_A | DMA_BUF_SET_NAME_B => Ok(0),
            DMA_BUF_IOCTL_EXPORT_SYNC_FILE => {
                // struct dma_buf_export_sync_file { u32 flags; s32 fd; }
                let mut b = [0u8; 8];
                uaccess::copy_from_user(&mut b, arg)?;
                let flags = u32::from_ne_bytes(b[0..4].try_into().unwrap());
                if (flags & 3) == 0 || (flags & !3) != 0 { return Err(EINVAL) }
                let fence = self.ops.get_fence().unwrap_or_else(|| crate::drm_sync::DrmFence::new(true));
                let fd = crate::drm_sync::SyncFile::create_fd(fence, true)?;
                b[4..8].copy_from_slice(&fd.to_ne_bytes());
                uaccess::copy_to_user(arg, &b)?;
                Ok(0)
            }
            DMA_BUF_IOCTL_IMPORT_SYNC_FILE => {
                // struct dma_buf_import_sync_file { u32 flags; s32 fd; }
                let mut b = [0u8; 8];
                uaccess::copy_from_user(&mut b, arg)?;
                let flags = u32::from_ne_bytes(b[0..4].try_into().unwrap());
                let fd = i32::from_ne_bytes(b[4..8].try_into().unwrap());
                if (flags & 3) == 0 || (flags & !3) != 0 { return Err(EINVAL) }
                let fence = crate::drm_sync::SyncFile::from_fd(fd)?;
                self.ops.set_fence(fence);
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}
// object ids
const PLANE: u32 = 31;
const CRTC: u32 = 32;
const ENCODER: u32 = 33;
const CONNECTOR: u32 = 34;
const OBJ_CRTC: u32 = 0xcccc_cccc;
const OBJ_CONNECTOR: u32 = 0xc0c0_c0c0;
const OBJ_ENCODER: u32 = 0xe0e0_e0e0;
const OBJ_PLANE: u32 = 0xeeee_eeee;
// properties: (id, name, flags, enum names or range)
const P_TYPE: u32 = 1;
const P_DPMS: u32 = 2;
const P_EDID: u32 = 3;
const P_LINK: u32 = 4;
const P_NONDESKTOP: u32 = 5;
const RANGE: u32 = 1 << 1;
const IMMUTABLE: u32 = 1 << 2;
const ENUM: u32 = 1 << 3;
const BLOB: u32 = 1 << 4;
struct Prop { id: u32, name: &'static str, flags: u32, enums: &'static [&'static str] }
const PROPS: [Prop; 5] = [
    Prop { id: P_TYPE, name: "type", flags: ENUM | IMMUTABLE, enums: &["Overlay", "Primary", "Cursor"] },
    Prop { id: P_DPMS, name: "DPMS", flags: ENUM, enums: &["On", "Standby", "Suspend", "Off"] },
    Prop { id: P_EDID, name: "EDID", flags: BLOB | IMMUTABLE, enums: &[] },
    Prop { id: P_LINK, name: "link-status", flags: ENUM, enums: &["Good", "Bad"] },
    Prop { id: P_NONDESKTOP, name: "non-desktop", flags: RANGE | IMMUTABLE, enums: &[] },
];
const XR24: u32 = 0x3432_5258;
const AR24: u32 = 0x3432_5241;
const DEFAULT_HZ: u32 = 120;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Mode { w: u32, h: u32, hz: u32, preferred: bool }
impl Mode {
    fn frame_ns(self) -> u64 { 1_000_000_000u64 / self.hz.max(1) as u64 }
}

/// Standard modes offered alongside the native scanout mode when they fit
/// inside the hardware framebuffer (centered on mode switch).
const STD_MODES: [(u32, u32); 11] = [
    (7680, 2160), (5120, 2160), (5120, 1440), (3840, 2160), (3840, 1080),
    (2560, 1440), (2560, 1080), (1920, 1080), (1280, 800), (1280, 720), (1024, 768),
];

/// A dumb buffer: zeroed pages, mapped by user space and copied out on flip.
struct Bo { pages: Vec<usize>, size: usize, id: u64 }
impl Bo {
    fn new(size: usize) -> KResult<Arc<Bo>> {
        let mut pages = Vec::with_capacity(size.div_ceil(4096));
        for _ in 0..size.div_ceil(4096) {
            match frame::alloc_zeroed() { Some(p) => pages.push(p), None => { pages.into_iter().for_each(frame::put); return Err(ENOMEM) } }
        }
        static ID: AtomicU64 = AtomicU64::new(1);
        Ok(Arc::new(Bo { pages, size, id: ID.fetch_add(1, Ordering::Relaxed) }))
    }
    fn page(&self, idx: u64) -> KResult<usize> {
        let p = *self.pages.get(idx as usize).ok_or(EFAULT)?;
        frame::get(p);
        Ok(p)
    }
    /// Copy `len` bytes at byte offset `off` (may cross pages) to `dst`.
    unsafe fn copy_out(&self, mut off: usize, dst: *mut u8, len: usize) {
        let mut done = 0;
        while done < len {
            let (pg, po) = (off / 4096, off % 4096);
            let n = (4096 - po).min(len - done);
            unsafe { core::ptr::copy_nonoverlapping(page_ptr(self.pages[pg]).add(po), dst.add(done), n) };
            done += n;
            off += n;
        }
    }
}
impl Drop for Bo {
    fn drop(&mut self) { self.pages.iter().for_each(|&p| frame::put(p)) }
}

struct Fb { id: u32, bo: Arc<Bo>, w: u32, h: u32, pitch: u32, offset: u32, owner: u64 }

struct Kms {
    fbs: BTreeMap<u32, Arc<Fb>>,
    next_fb: u32,
    scanout: Option<Arc<Fb>>,
    cur_mode: Mode,
    active: bool,
    flip_pending: bool,
    dpms: u64,
    blobs: BTreeMap<u32, Vec<u8>>,
    next_blob: u32,
    magics: BTreeMap<u32, u64>, // magic -> file ino
}
struct Dev { w: u32, h: u32, modes: Vec<Mode>, master: AtomicU64, kms: SpinLock<Kms> }
static DEV: crate::sync::Once<Dev> = crate::sync::Once::new();

/// Flip-complete events of one open file; the vblank timer holds it weakly.
struct EventQ { q: SpinLock<VecDeque<[u8; 32]>>, wq: WaitQueue }

struct DrmFile {
    ino: u64,
    handles: SpinLock<BTreeMap<u32, Arc<Bo>>>,
    next_handle: AtomicU32,
    ev: Arc<EventQ>,
    syncobjs: crate::drm_sync::SyncObjTable,
}

fn dev() -> &'static Dev { DEV.get() }

fn mode_info(m: Mode) -> [u8; 68] {
    let mut out = [0u8; 68];
    let clock = ((m.w as u64 * m.h as u64 * m.hz as u64 + 500) / 1000) as u32;
    put32(&mut out, 0, clock);
    for (i, v) in [m.w, m.w, m.w, m.w, 0, m.h, m.h, m.h, m.h, 0].iter().enumerate() {
        out[4 + i * 2..6 + i * 2].copy_from_slice(&(*v as u16).to_ne_bytes());
    }
    put32(&mut out, 24, m.hz);
    let ty = (1 << 6) | if m.preferred { 1 << 3 } else { 0 }; // DRIVER | [PREFERRED]
    put32(&mut out, 32, ty);
    let name = format!("{}x{}", m.w, m.h);
    out[36..36 + name.len().min(31)].copy_from_slice(&name.as_bytes()[..name.len().min(31)]);
    out
}

fn parse_pref_hz(cmdline: &str) -> u32 {
    cmdline.split_ascii_whitespace()
        .find_map(|t| t.strip_prefix("drm.hz="))
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&hz| (30..=240).contains(&hz))
        .unwrap_or(DEFAULT_HZ)
}

fn build_modes(w: u32, h: u32, pref_hz: u32) -> Vec<Mode> {
    let mut rates = Vec::new();
    rates.push(pref_hz);
    for r in [120, 60] {
        if !rates.contains(&r) { rates.push(r); }
    }
    let mut modes = Vec::new();
    for (i, &hz) in rates.iter().enumerate() {
        modes.push(Mode { w, h, hz, preferred: i == 0 });
    }
    for &(mw, mh) in &STD_MODES {
        if mw <= w && mh <= h && (mw, mh) != (w, h) {
            for &hz in &rates {
                modes.push(Mode { w: mw, h: mh, hz, preferred: false });
            }
        }
    }
    modes
}

fn g32(b: &[u8], o: usize) -> u32 { u32::from_ne_bytes(b[o..o + 4].try_into().unwrap()) }
fn g64(b: &[u8], o: usize) -> u64 { u64::from_ne_bytes(b[o..o + 8].try_into().unwrap()) }
fn put32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_ne_bytes()) }
fn put64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_ne_bytes()) }

/// Copy an id list to user space if the caller made room; always report the count.
fn put_ids(b: &mut [u8], ptr_off: usize, count_off: usize, ids: &[u32]) -> KResult<()> {
    if g32(b, count_off) as usize >= ids.len() && !ids.is_empty() {
        let bytes: Vec<u8> = ids.iter().flat_map(|v| v.to_ne_bytes()).collect();
        uaccess::copy_to_user(g64(b, ptr_off), &bytes)?;
    }
    put32(b, count_off, ids.len() as u32);
    Ok(())
}

fn obj_props(obj: u32) -> KResult<Vec<(u32, u64)>> {
    let k = dev().kms.lock();
    Ok(match obj {
        PLANE => alloc::vec![(P_TYPE, 1)],
        CONNECTOR => alloc::vec![(P_DPMS, k.dpms), (P_EDID, 0), (P_LINK, 0), (P_NONDESKTOP, 0)],
        CRTC | ENCODER => Vec::new(),
        _ => return Err(ENOENT),
    })
}

/// Clear the entire hardware framebuffer to black (used on mode/viewport change).
fn clear_scanout() {
    let Some((va, sw, sh, stride)) = crate::fb::scanout() else { return };
    for y in 0..sh as usize {
        unsafe { core::ptr::write_bytes((va + (y * stride as usize) as u64) as *mut u8, 0, sw as usize * 4) };
    }
}

/// Copy `fb` into the framebuffer, centered if `mode` is smaller than the hardware scanout.
fn present(fb: &Fb, mode: Mode) {
    let Some((va, sw, sh, stride)) = crate::fb::scanout() else { return };
    let (w, h) = (fb.w.min(mode.w).min(sw) as usize, fb.h.min(mode.h).min(sh) as usize);
    let ox = (sw as usize).saturating_sub(w) / 2;
    let oy = (sh as usize).saturating_sub(h) / 2;
    for y in 0..h {
        // add_fb checked that every row lies inside the buffer
        let dst = (va + ((oy + y) * stride as usize + ox * 4) as u64) as *mut u8;
        unsafe { fb.bo.copy_out(fb.offset as usize + y * fb.pitch as usize, dst, w * 4) };
    }
}

impl DrmFile {
    fn is_master(&self) -> bool { dev().master.load(Ordering::Acquire) == self.ino }
    fn bo(&self, h: u32) -> KResult<Arc<Bo>> { self.handles.lock().get(&h).cloned().ok_or(ENOENT) }
    fn add_handle(&self, bo: Arc<Bo>) -> u32 {
        let mut hs = self.handles.lock();
        if let Some((&h, _)) = hs.iter().find(|(_, b)| Arc::ptr_eq(b, &bo)) { return h }
        let h = self.next_handle.fetch_add(1, Ordering::Relaxed);
        hs.insert(h, bo);
        h
    }
    fn add_fb(&self, w: u32, h: u32, format: u32, handle: u32, pitch: u32, offset: u32) -> KResult<u32> {
        if format != XR24 && format != AR24 { return Err(EINVAL) }
        let bo = self.bo(handle)?;
        let (w64, h64, pitch64) = (w as u64, h as u64, pitch as u64);
        if w == 0 || h == 0 || w > 8192 || h > 8192 || pitch64 < w64 * 4 || offset as u64 + pitch64 * (h64 - 1) + w64 * 4 > bo.size as u64 { return Err(EINVAL) }
        let mut k = dev().kms.lock();
        k.next_fb += 1;
        let id = k.next_fb;
        k.fbs.insert(id, Arc::new(Fb { id, bo, w, h, pitch, offset, owner: self.ino }));
        Ok(id)
    }
    fn rm_fb(&self, id: u32) -> KResult<()> {
        let mut k = dev().kms.lock();
        match k.fbs.get(&id) { Some(f) if f.owner == self.ino => {}, Some(_) => return Err(EPERM), None => return Err(ENOENT) }
        k.fbs.remove(&id);
        Ok(())
    }
    /// Queue a flip-complete event for the next refresh tick at `frame_ns`.
    fn queue_flip_event(&self, user_data: u64, frame_ns: u64) {
        let now = crate::time::now();
        let at = (now / frame_ns + 1) * frame_ns;
        let q = Arc::downgrade(&self.ev);
        crate::time::add_timer(at, alloc::boxed::Box::new(move || {
            dev().kms.lock().flip_pending = false;
            let Some(q) = Weak::upgrade(&q) else { return };
            let mut e = [0u8; 32];
            put32(&mut e, 0, 2); // DRM_EVENT_FLIP_COMPLETE
            put32(&mut e, 4, 32);
            put64(&mut e, 8, user_data);
            put32(&mut e, 16, (at / 1_000_000_000) as u32);
            put32(&mut e, 20, ((at % 1_000_000_000) / 1000) as u32);
            put32(&mut e, 24, (at / frame_ns) as u32);
            put32(&mut e, 28, CRTC);
            q.q.lock().push_back(e);
            q.wq.wake_all();
        }));
    }

    fn mode_ioctl(&self, f: &File, nr: u32, b: &mut [u8]) -> KResult<i64> {
        let d = dev();
        match nr {
            0xA0 => { // GETRESOURCES
                let fbs: Vec<u32> = d.kms.lock().fbs.values().filter(|x| x.owner == self.ino).map(|x| x.id).collect();
                put_ids(b, 0, 32, &fbs)?;
                put_ids(b, 8, 36, &[CRTC])?;
                put_ids(b, 16, 40, &[CONNECTOR])?;
                put_ids(b, 24, 44, &[ENCODER])?;
                for (o, v) in [(48, 1), (52, 8192), (56, 1), (60, 8192)] { put32(b, o, v) }
            }
            0xA1 => { // GETCRTC
                if g32(b, 12) != CRTC { return Err(ENOENT) }
                let k = d.kms.lock();
                put32(b, 16, k.scanout.as_ref().filter(|_| k.active).map(|x| x.id).unwrap_or(0));
                put32(b, 20, 0); put32(b, 24, 0); put32(b, 28, 0);
                put32(b, 32, k.active as u32);
                b[36..104].copy_from_slice(&if k.active { mode_info(k.cur_mode) } else { [0; 68] });
            }
            0xA2 => { // SETCRTC
                if !self.is_master() { return Err(EACCES) }
                if g32(b, 12) != CRTC { return Err(ENOENT) }
                let fb_id = g32(b, 16);
                if g32(b, 32) == 0 {
                    let mut k = d.kms.lock();
                    k.active = false;
                    k.scanout = None;
                    return Ok(0);
                }
                let mode = &b[36..104];
                let mw = u16::from_ne_bytes([mode[4], mode[5]]) as u32;
                let mh = u16::from_ne_bytes([mode[14], mode[15]]) as u32;
                if mw == 0 || mh == 0 || mw > d.w || mh > d.h { return Err(EINVAL) }
                let clock = g32(mode, 0);
                let htotal = u16::from_ne_bytes([mode[10], mode[11]]) as u32;
                let vtotal = u16::from_ne_bytes([mode[20], mode[21]]) as u32;
                let vrefresh = g32(mode, 24);
                let calc_hz = if clock > 0 && htotal > 0 && vtotal > 0 {
                    let px = htotal as u64 * vtotal as u64;
                    ((clock as u64 * 1000 + px / 2) / px) as u32
                } else { 0 };
                let hz = if (30..=240).contains(&calc_hz) {
                    calc_hz
                } else if (30..=240).contains(&vrefresh) {
                    vrefresh
                } else {
                    d.modes[0].hz
                };
                let new_mode = d.modes.iter().copied()
                    .find(|m| m.w == mw && m.h == mh && m.hz == hz)
                    .unwrap_or(Mode { w: mw, h: mh, hz, preferred: false });
                let (fb, need_clear, changed) = {
                    let mut k = d.kms.lock();
                    let fb = if fb_id == u32::MAX { k.scanout.clone().ok_or(EINVAL)? } else { k.fbs.get(&fb_id).cloned().ok_or(ENOENT)? };
                    let need_clear = !k.active || k.cur_mode.w != new_mode.w || k.cur_mode.h != new_mode.h;
                    let changed = !k.active || k.cur_mode != new_mode;
                    k.cur_mode = new_mode;
                    k.scanout = Some(fb.clone());
                    k.active = true;
                    (fb, need_clear, changed)
                };
                if changed {
                    crate::println!("drm: mode set {}x{}@{}Hz", new_mode.w, new_mode.h, new_mode.hz);
                }
                crate::fb::fbcon_set_text(false);
                if need_clear { clear_scanout(); }
                present(&fb, new_mode);
            }
            0xA3 | 0xBB => { // CURSOR / CURSOR2: no cursor plane; "off" and moves are no-ops
                if g32(b, 4) != CRTC { return Err(ENOENT) }
                if g32(b, 0) & 1 != 0 && g32(b, 24) != 0 { return Err(ENXIO) }
            }
            0xA6 => { // GETENCODER
                if g32(b, 0) != ENCODER { return Err(ENOENT) }
                put32(b, 4, 0); // DRM_MODE_ENCODER_NONE
                put32(b, 8, if d.kms.lock().active { CRTC } else { 0 });
                put32(b, 12, 1);
                put32(b, 16, 0);
            }
            0xA7 => { // GETCONNECTOR
                if g32(b, 48) != CONNECTOR { return Err(ENOENT) }
                put_ids(b, 0, 40, &[ENCODER])?;
                if g32(b, 32) as usize >= d.modes.len() && !d.modes.is_empty() {
                    let mut raw = Vec::with_capacity(d.modes.len() * 68);
                    for &m in &d.modes { raw.extend_from_slice(&mode_info(m)); }
                    uaccess::copy_to_user(g64(b, 8), &raw)?;
                }
                put32(b, 32, d.modes.len() as u32);
                let props = obj_props(CONNECTOR)?;
                if g32(b, 36) as usize >= props.len() {
                    let ids: Vec<u8> = props.iter().flat_map(|p| p.0.to_ne_bytes()).collect();
                    let vals: Vec<u8> = props.iter().flat_map(|p| p.1.to_ne_bytes()).collect();
                    uaccess::copy_to_user(g64(b, 16), &ids)?;
                    uaccess::copy_to_user(g64(b, 24), &vals)?;
                }
                put32(b, 36, props.len() as u32);
                put32(b, 44, ENCODER);
                put32(b, 52, 0); // DRM_MODE_CONNECTOR_Unknown, as simpledrm
                put32(b, 56, 1);
                put32(b, 60, 1); // connected
                put32(b, 64, 0); put32(b, 68, 0);
                put32(b, 72, 1); // subpixel unknown
            }
            0xAA => { // GETPROPERTY
                let p = PROPS.iter().find(|p| p.id == g32(b, 16)).ok_or(ENOENT)?;
                put32(b, 20, p.flags);
                b[24..56].fill(0);
                b[24..24 + p.name.len()].copy_from_slice(p.name.as_bytes());
                let values: Vec<u64> = if p.flags & RANGE != 0 { alloc::vec![0, 1] } else { (0..p.enums.len() as u64).collect() };
                if g32(b, 56) as usize >= values.len() && !values.is_empty() {
                    let v: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
                    uaccess::copy_to_user(g64(b, 0), &v)?;
                }
                if p.flags & ENUM != 0 && g32(b, 60) as usize >= p.enums.len() {
                    let mut v = alloc::vec![0u8; 40 * p.enums.len()];
                    for (i, e) in p.enums.iter().enumerate() {
                        put64(&mut v, i * 40, i as u64);
                        v[i * 40 + 8..i * 40 + 8 + e.len()].copy_from_slice(e.as_bytes());
                    }
                    uaccess::copy_to_user(g64(b, 8), &v)?;
                }
                put32(b, 56, values.len() as u32);
                put32(b, 60, if p.flags & ENUM != 0 { p.enums.len() as u32 } else { 0 });
            }
            0xAB | 0xBA => { // SETPROPERTY (connector) / OBJ_SETPROPERTY
                let (val, prop, obj) = (g64(b, 0), g32(b, 8), g32(b, 12)); // same layout up to obj_type
                if !self.is_master() { return Err(EACCES) }
                if obj != CONNECTOR || prop != P_DPMS || val > 3 { return Err(EINVAL) }
                d.kms.lock().dpms = val;
            }
            0xAC => { // GETPROPBLOB
                let k = d.kms.lock();
                let blob = k.blobs.get(&g32(b, 0)).ok_or(ENOENT)?.clone();
                drop(k);
                if g32(b, 4) as usize >= blob.len() { uaccess::copy_to_user(g64(b, 8), &blob)?; }
                put32(b, 4, blob.len() as u32);
            }
            0xAD => { // GETFB
                let fb = d.kms.lock().fbs.get(&g32(b, 0)).cloned().ok_or(ENOENT)?;
                for (o, v) in [(4, fb.w), (8, fb.h), (12, fb.pitch), (16, 32), (20, 24), (24, 0)] { put32(b, o, v) }
            }
            0xAE => { // ADDFB
                let fmt = match (g32(b, 16), g32(b, 20)) { (32, 24) => XR24, (32, 32) => AR24, _ => return Err(EINVAL) };
                let id = self.add_fb(g32(b, 4), g32(b, 8), fmt, g32(b, 24), g32(b, 12), 0)?;
                put32(b, 0, id);
            }
            0xAF => self.rm_fb(g32(b, 0))?, // RMFB
            0xD0 => self.rm_fb(g32(b, 0))?, // CLOSEFB
            0xB0 => { // PAGE_FLIP
                if !self.is_master() { return Err(EACCES) }
                let (crtc, fb_id, flags, user_data) = (g32(b, 0), g32(b, 4), g32(b, 8), g64(b, 16));
                if crtc != CRTC { return Err(ENOENT) }
                if flags & !1 != 0 { return Err(EINVAL) }
                let (fb, mode) = {
                    let mut k = d.kms.lock();
                    if !k.active { return Err(EINVAL) }
                    if k.flip_pending { return Err(EBUSY) }
                    let fb = k.fbs.get(&fb_id).cloned().ok_or(ENOENT)?;
                    k.scanout = Some(fb.clone());
                    k.flip_pending = flags & 1 != 0;
                    (fb, k.cur_mode)
                };
                present(&fb, mode);
                if flags & 1 != 0 { self.queue_flip_event(user_data, mode.frame_ns()) }
            }
            0xB1 => { // DIRTYFB
                let k = d.kms.lock();
                let fb = k.scanout.clone().filter(|s| s.id == g32(b, 0) && k.active);
                let mode = k.cur_mode;
                drop(k);
                if let Some(fb) = fb { present(&fb, mode) }
            }
            0xB2 => { // CREATE_DUMB
                let (h, w, bpp) = (g32(b, 0), g32(b, 4), g32(b, 8));
                if w == 0 || h == 0 || w > 8192 || h > 8192 || bpp == 0 || bpp > 32 { return Err(EINVAL) }
                let pitch = (w * bpp.div_ceil(8)).next_multiple_of(64);
                let size = (pitch as usize * h as usize).next_multiple_of(4096);
                let handle = self.add_handle(Bo::new(size)?);
                put32(b, 16, handle);
                put32(b, 20, pitch);
                put64(b, 24, size as u64);
            }
            0xB3 => { put64(b, 8, self.bo(g32(b, 0))?.id << 32) } // MAP_DUMB: a fake mmap offset
            0xB4 | 0x09 => { self.handles.lock().remove(&g32(b, 0)).ok_or(EINVAL)?; } // DESTROY_DUMB / GEM_CLOSE
            0xB5 => put_ids(b, 0, 8, &[PLANE])?, // GETPLANERESOURCES
            0xB6 => { // GETPLANE
                if g32(b, 0) != PLANE { return Err(ENOENT) }
                let k = d.kms.lock();
                put32(b, 4, if k.active { CRTC } else { 0 });
                put32(b, 8, k.scanout.as_ref().filter(|_| k.active).map(|x| x.id).unwrap_or(0));
                drop(k);
                put32(b, 12, 1);
                put32(b, 16, 0);
                put_ids(b, 24, 20, &[XR24, AR24])?;
            }
            0xB8 => { // ADDFB2
                if g32(b, 16) & 2 != 0 && g64(b, 72) != 0 { return Err(EINVAL) } // modifiers: LINEAR only
                if g32(b, 24) != 0 { return Err(EINVAL) } // single plane
                let id = self.add_fb(g32(b, 4), g32(b, 8), g32(b, 12), g32(b, 20), g32(b, 36), g32(b, 52))?;
                put32(b, 0, id);
            }
            0xB9 => { // OBJ_GETPROPERTIES
                let (obj, ty) = (g32(b, 20), g32(b, 24));
                let want = match obj { PLANE => OBJ_PLANE, CRTC => OBJ_CRTC, CONNECTOR => OBJ_CONNECTOR, ENCODER => OBJ_ENCODER, _ => return Err(ENOENT) };
                if ty != 0 && ty != want { return Err(ENOENT) }
                let props = obj_props(obj)?;
                if g32(b, 16) as usize >= props.len() && !props.is_empty() {
                    let ids: Vec<u8> = props.iter().flat_map(|p| p.0.to_ne_bytes()).collect();
                    let vals: Vec<u8> = props.iter().flat_map(|p| p.1.to_ne_bytes()).collect();
                    uaccess::copy_to_user(g64(b, 0), &ids)?;
                    uaccess::copy_to_user(g64(b, 8), &vals)?;
                }
                put32(b, 16, props.len() as u32);
            }
            0xBD => { // CREATEPROPBLOB
                let len = g32(b, 8) as usize;
                if len == 0 || len > 65536 { return Err(EINVAL) }
                let mut data = alloc::vec![0u8; len];
                uaccess::copy_from_user(&mut data, g64(b, 0))?;
                let mut k = d.kms.lock();
                k.next_blob += 1;
                let id = k.next_blob;
                k.blobs.insert(id, data);
                put32(b, 12, id);
            }
            0xBE => { d.kms.lock().blobs.remove(&g32(b, 0)).ok_or(ENOENT)?; } // DESTROYPROPBLOB
            _ => { let _ = f; return Err(EINVAL) }
        }
        Ok(0)
    }
}

impl Drop for DrmFile {
    fn drop(&mut self) {
        let d = dev();
        let was_master = d.master.compare_exchange(self.ino, 0, Ordering::AcqRel, Ordering::Acquire).is_ok();
        let mut k = d.kms.lock();
        k.fbs.retain(|_, f| f.owner != self.ino);
        k.magics.retain(|_, &mut ino| ino != self.ino);
        let shown = k.scanout.as_ref().is_some_and(|f| f.owner == self.ino);
        if was_master || shown {
            // the compositor is gone: the text console takes the screen back
            k.scanout = None;
            k.active = false;
            k.flip_pending = false;
            drop(k);
            crate::fb::fbcon_set_text(true);
        }
    }
}

/// A PRIME export of a dumb buffer (a dma-buf file).
struct DmaBuf { bo: Arc<Bo>, ino: u64 }
impl Inode for DmaBuf {
    fn stat(&self) -> Stat { Stat { dev: 12, ino: self.ino, mode: S_IFREG | 0o600, nlink: 1, size: self.bo.size as u64, blksize: 4096, ..Default::default() } }
    fn get_page(&self, idx: u64) -> KResult<usize> { self.bo.page(idx) }
    fn as_any(&self) -> &dyn Any { self }
}

/// One mmap of a dumb buffer at its fake offset.
struct BoMap { bo: Arc<Bo>, base: u64, ino: u64 }
impl Inode for BoMap {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: mkdev(MAJOR, 0), blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn get_page(&self, idx: u64) -> KResult<usize> { self.bo.page(idx.checked_sub(self.base).ok_or(EFAULT)?) }
    fn as_any(&self) -> &dyn Any { self }
}

impl Inode for DrmFile {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: mkdev(MAJOR, 0), blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        if buf.len() < 32 { return Err(EINVAL) }
        let nonblock = file.map(|f| f.nonblock()).unwrap_or(false);
        let evs: Vec<[u8; 32]> = wait_until(&[&self.ev.wq], None, || {
            let mut q = self.ev.q.lock();
            if q.is_empty() { return if nonblock { Some(Err(EAGAIN)) } else { None } }
            let n = (buf.len() / 32).min(q.len());
            Some(Ok(q.drain(..n).collect()))
        })??;
        for (i, e) in evs.iter().enumerate() { buf.put(i * 32, e)?; }
        Ok(evs.len() * 32)
    }
    fn poll(&self, _f: &File) -> u32 { if self.ev.q.lock().is_empty() { 0 } else { POLLIN | POLLRDNORM } }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.ev.wq) }
    fn mmap_object(&self, off: u64, len: u64, _prot: u32) -> Option<KResult<Arc<dyn Inode>>> {
        let bo = self.handles.lock().values().find(|b| b.id == off >> 32).cloned();
        Some(match bo {
            // the BO's fake offset is id << 32: its page 0 is mmap page (id << 20)
            Some(bo) if (off & 0xffff_ffff) + len <= bo.size as u64 => Ok(Arc::new(BoMap { base: bo.id << 20, bo, ino: self.ino }) as Arc<dyn Inode>),
            _ => Err(EINVAL),
        })
    }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(ENXIO) }
    fn ioctl(&self, f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if (cmd >> 8) & 0xff != b'd' as u32 { return Err(ENOTTY) }
        let (nr, size, dir) = (cmd & 0xff, ((cmd >> 16) & 0x3fff) as usize, cmd >> 30);
        let mut b = [0u8; 128];
        let size = size.min(b.len());
        if dir & 1 != 0 { uaccess::copy_from_user(&mut b[..size], arg)?; }
        let d = dev();
        let r = match nr {
            0x00 => { // VERSION
                put32(&mut b, 0, 1);
                for (lo, po, s) in [(16, 24, "simpledrm"), (32, 40, "20260101"), (48, 56, "Ferrite firmware framebuffer")] {
                    let n = (g64(&b, lo) as usize).min(s.len());
                    if n > 0 && g64(&b, po) != 0 { uaccess::copy_to_user(g64(&b, po), &s.as_bytes()[..n])?; }
                    put64(&mut b, lo, s.len() as u64);
                }
                Ok(0)
            }
            0x01 => { put64(&mut b, 0, 0); Ok(0) } // GET_UNIQUE: no bus id
            0x02 => { // GET_MAGIC
                let mut k = d.kms.lock();
                let m = k.magics.iter().find(|(_, i)| **i == self.ino).map(|(&m, _)| m).unwrap_or_else(|| {
                    let m = k.magics.keys().next_back().copied().unwrap_or(0) + 1;
                    k.magics.insert(m, self.ino);
                    m
                });
                put32(&mut b, 0, m);
                Ok(0)
            }
            0x11 => { // AUTH_MAGIC
                if !self.is_master() { return Err(EACCES) }
                let m = g32(&b, 0);
                if m == 0 || !d.kms.lock().magics.contains_key(&m) { return Err(EINVAL) }
                Ok(0)
            }
            0x0c => { // GET_CAP
                let v = match g64(&b, 0) {
                    1 => 1,           // DUMB_BUFFER
                    3 => 24,          // DUMB_PREFERRED_DEPTH
                    4 => 0,           // DUMB_PREFER_SHADOW
                    5 => 3,           // PRIME: import | export
                    6 => 1,           // TIMESTAMP_MONOTONIC
                    7 | 0x10 | 0x11 | 0x15 => 0,
                    8 | 9 => 64,      // CURSOR_WIDTH/HEIGHT
                    0x12 => 1,        // CRTC_IN_VBLANK_EVENT
                    0x13 | 0x14 => 1, // SYNCOBJ | SYNCOBJ_TIMELINE
                    _ => return Err(EINVAL),
                };
                put64(&mut b, 8, v);
                Ok(0)
            }
            0x0d => match g64(&b, 0) { 1 | 2 => Ok(0), 3 => Err(EOPNOTSUPP), _ => Err(EINVAL) }, // SET_CLIENT_CAP
            0x1e => d.master.compare_exchange(0, self.ino, Ordering::AcqRel, Ordering::Acquire).map(|_| 0).or_else(|m| if m == self.ino { Ok(0) } else { Err(EBUSY) }),
            0x1f => d.master.compare_exchange(self.ino, 0, Ordering::AcqRel, Ordering::Acquire).map(|_| 0).map_err(|_| EINVAL),
            0x2d => { // PRIME_HANDLE_TO_FD
                let bo = self.bo(g32(&b, 0))?;
                let flags = g32(&b, 4);
                let file = File::new(Arc::new(DmaBuf { bo, ino: fs::alloc_ino() }), fs::O_RDWR, b"anon_inode:dmabuf".to_vec())?;
                let fd = crate::task::current().fdt().lock().alloc(file, flags & fs::O_CLOEXEC != 0)?;
                put32(&mut b, 8, fd as u32);
                Ok(0)
            }
            0x2e => { // PRIME_FD_TO_HANDLE
                let file = crate::syscall::fs::file(g32(&b, 8) as i32)?;
                let bo = file.inode.as_any().downcast_ref::<DmaBuf>().ok_or(EINVAL)?.bo.clone();
                put32(&mut b, 0, self.add_handle(bo));
                Ok(0)
            }
            0xBF..=0xC5 | 0xCA..=0xCD => self.syncobjs.ioctl(nr, &mut b),
            0xC6..=0xC9 | 0xCF => Err(EOPNOTSUPP), // MODE_*_LEASE / SYNCOBJ_EVENTFD
            _ => self.mode_ioctl(f, nr, &mut b),
        };
        r?;
        if dir & 2 != 0 { uaccess::copy_to_user(arg, &b[..size])?; }
        Ok(0)
    }
    fn as_any(&self) -> &dyn Any { self }
}

fn open_card(rdev: u64) -> KResult<Arc<dyn Inode>> {
    if rdev & 0xff != 0 || DEV.try_get().is_none() { return Err(ENXIO) }
    let f = DrmFile {
        ino: fs::alloc_ino(),
        handles: SpinLock::new(BTreeMap::new()),
        next_handle: AtomicU32::new(1),
        ev: Arc::new(EventQ { q: SpinLock::new(VecDeque::new()), wq: WaitQueue::new() }),
        syncobjs: crate::drm_sync::SyncObjTable::new(),
    };
    // as on Linux, the first opener of a device without a master becomes it
    let _ = dev().master.compare_exchange(0, f.ino, Ordering::AcqRel, Ordering::Acquire);
    Ok(Arc::new(f))
}

/// Register card0 over the firmware framebuffer: /dev/dri/card0 and its sysfs
/// entries (/sys/class/drm/card0, /sys/dev/char/226:0), under the boot VGA
/// PCI device when there is one, the way libdrm and libudev look for them.
pub fn init(cmdline: &str) {
    let Some((_, w, h, _)) = crate::fb::scanout() else { return };
    let pref_hz = parse_pref_hz(cmdline);
    let modes = build_modes(w, h, pref_hz);
    let cur_mode = modes[0];
    let nmodes = modes.len();
    DEV.set(Dev {
        w, h, modes,
        master: AtomicU64::new(0),
        kms: SpinLock::new(Kms {
            fbs: BTreeMap::new(), next_fb: 100, scanout: None, cur_mode, active: false, flip_pending: false, dpms: 0,
            blobs: BTreeMap::new(), next_blob: 200, magics: BTreeMap::new(),
        }),
    });
    let bdf = crate::pci::boot_vga();
    register_minor(0, open_card, bdf.as_deref());
    let pname = bdf.as_deref().unwrap_or("simple-framebuffer.0");
    crate::println!("drm: /dev/dri/card0 -> simpledrm {}x{}@{}Hz ({} modes) on {}", w, h, pref_hz, nmodes, pname);
}
