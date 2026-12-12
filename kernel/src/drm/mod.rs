//! DRM core shared by Ferrite's two DRM drivers, `simpledrm` (the firmware
//! framebuffer, `simpledrm.rs`) and `nvidia-drm` (`nvidia/drm_nv/`):
#![deny(unsafe_code)]
//!
//! - the char-major-226 minor registry and the sysfs nodes libdrm and libudev
//!   look for (`register_minor`);
//! - ioctl argument copy-in/out (`ioctl`) and `struct drm_*` field access;
//! - per-file event queues for `DRM_EVENT_FLIP_COMPLETE` (`EventQ`);
//! - master and auth-magic state (`Auth`) and GEM handle tables (`Handles`);
//! - mode-object property tables, `drm_mode_modeinfo` encoding, and
//!   `DRM_IOCTL_VERSION` replies;
//! - PRIME `dma-buf` files (`DmaBuf`) and fake-offset buffer mmaps (`BufMap`).
//!
//! The ioctl structs are Linux's stable DRM UAPI (`<drm/drm.h>`,
//! `<drm/drm_mode.h>`), so their offsets are written here directly.
#[allow(unsafe_code)]
mod simpledrm;
pub use simpledrm::init;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{self, dev::mkdev, File, Inode, IoBuf, Stat, POLLIN, POLLRDNORM, S_IFCHR, S_IFREG};
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};

pub const MAJOR: u64 = 226;

// ---------------------------------------------------------------------------
// Minor registry
// ---------------------------------------------------------------------------

/// Opens one DRM minor; gets the full `rdev` (minor 0..127 is `cardN`,
/// 128.. is `renderDN`).
pub type OpenMinorFn = fn(u64) -> KResult<Arc<dyn Inode>>;
static MINORS: SpinLock<BTreeMap<u8, OpenMinorFn>> = SpinLock::new(BTreeMap::new());
static CHRDEV_REGISTERED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn open_minor(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let f = MINORS.lock().get(&((rdev & 0xff) as u8)).copied().ok_or(ENXIO)?;
    f(rdev)
}

/// Whether `rdev` is a render node (`/dev/dri/renderDN`, minor 128 and up).
pub fn is_render(rdev: u64) -> bool { rdev & 0xff >= 128 }

/// Register (or replace) a DRM minor node (`/dev/dri/cardN` or `/dev/dri/renderDN`)
/// and populate its sysfs entries under the PCI device so `libdrm`, `libgbm`,
/// `libEGL_nvidia`, Vulkan ICD, and `wlroots` discover it.
pub fn register_minor(minor: u8, open_fn: OpenMinorFn, pci_bdf: Option<&str>) {
    if !CHRDEV_REGISTERED.swap(true, Ordering::AcqRel) {
        fs::dev::register_chrdev(MAJOR, "drm", open_minor);
    }
    MINORS.lock().insert(minor, open_fn);
    let devname = if minor >= 128 { format!("renderD{minor}") } else { format!("card{minor}") };
    let _ = fs::dev::mknod(format!("dri/{devname}").as_bytes(), S_IFCHR | 0o666, mkdev(MAJOR, minor as u64));
    let parent = match pci_bdf {
        Some(n) => format!("devices/pci0000:00/{n}"),
        None => "devices/platform/simple-framebuffer.0".into(),
    };
    let node_dir = crate::sysfs::mkdirs(&format!("{parent}/drm/{devname}"));
    crate::sysfs::put_file(&node_dir, b"dev", format!("{MAJOR}:{minor}\n").as_bytes());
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
        &[("MAJOR", &format!("{MAJOR}")), ("MINOR", &format!("{minor}")), ("DEVNAME", &format!("dri/{devname}")), ("DEVTYPE", "drm_minor")],
    );
}

/// `stat` of an open DRM node, or of a buffer mapping made through one.
pub fn chr_stat(ino: u64, rdev: u64) -> Stat {
    Stat { dev: 5, ino, mode: S_IFCHR | 0o666, nlink: 1, rdev, blksize: 4096, ..Default::default() }
}

// ---------------------------------------------------------------------------
// ioctl plumbing and struct field access
// ---------------------------------------------------------------------------

/// Decode a DRM ioctl (type `'d'`), copy its argument in, run `f(nr, arg)`,
/// and copy the argument back out when the ioctl direction says so.
pub fn ioctl(cmd: u32, arg: u64, f: impl FnOnce(u32, &mut [u8]) -> KResult<i64>) -> KResult<i64> {
    if (cmd >> 8) & 0xff != b'd' as u32 { return Err(ENOTTY) }
    let (nr, size, dir) = (cmd & 0xff, ((cmd >> 16) & 0x3fff) as usize, cmd >> 30);
    // Handlers index fixed offsets, so the buffer is never shorter than 128 bytes.
    let mut stack = [0u8; 128];
    let mut heap = Vec::new();
    let b: &mut [u8] = if size <= stack.len() { &mut stack } else { heap.resize(size, 0); &mut heap };
    if dir & 1 != 0 && size > 0 { uaccess::copy_from_user(&mut b[..size], arg)?; }
    f(nr, b)?;
    if dir & 2 != 0 && size > 0 { uaccess::copy_to_user(arg, &b[..size])?; }
    Ok(0)
}

pub fn g32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map(u32::from_ne_bytes).unwrap_or(0)
}
pub fn g64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).and_then(|s| <[u8; 8]>::try_from(s).ok()).map(u64::from_ne_bytes).unwrap_or(0)
}
pub fn p32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_ne_bytes()) }
pub fn p64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_ne_bytes()) }

/// Copy an id list to user space if the caller made room; always report the count.
pub fn put_ids(b: &mut [u8], ptr_off: usize, count_off: usize, ids: &[u32]) -> KResult<()> {
    if g32(b, count_off) as usize >= ids.len() && !ids.is_empty() {
        let bytes: Vec<u8> = ids.iter().flat_map(|v| v.to_ne_bytes()).collect();
        uaccess::copy_to_user(g64(b, ptr_off), &bytes)?;
    }
    p32(b, count_off, ids.len() as u32);
    Ok(())
}

/// Copy `(property id, value)` pairs to two user arrays if the caller made
/// room; always report the count.
pub fn put_props(b: &mut [u8], ids_off: usize, vals_off: usize, count_off: usize, props: &[(u32, u64)]) -> KResult<()> {
    if g32(b, count_off) as usize >= props.len() && !props.is_empty() {
        let ids: Vec<u8> = props.iter().flat_map(|p| p.0.to_ne_bytes()).collect();
        let vals: Vec<u8> = props.iter().flat_map(|p| p.1.to_ne_bytes()).collect();
        uaccess::copy_to_user(g64(b, ids_off), &ids)?;
        uaccess::copy_to_user(g64(b, vals_off), &vals)?;
    }
    p32(b, count_off, props.len() as u32);
    Ok(())
}

/// Copy a string into a `(len, ptr)` pair of a DRM struct, truncated to the
/// caller's buffer, and report its full length.
fn put_str(b: &mut [u8], len_off: usize, ptr_off: usize, s: &str) -> KResult<()> {
    let n = (g64(b, len_off) as usize).min(s.len());
    if n > 0 && g64(b, ptr_off) != 0 { uaccess::copy_to_user(g64(b, ptr_off), &s.as_bytes()[..n])?; }
    p64(b, len_off, s.len() as u64);
    Ok(())
}

/// `DRM_IOCTL_VERSION`: version numbers and the driver's name, date and description.
pub fn version(b: &mut [u8], (major, minor, patch): (u32, u32, u32), name: &str, date: &str, desc: &str) -> KResult<()> {
    p32(b, 0, major);
    p32(b, 4, minor);
    p32(b, 8, patch);
    put_str(b, 16, 24, name)?;
    put_str(b, 32, 40, date)?;
    put_str(b, 48, 56, desc)
}

/// `DRM_IOCTL_GET_UNIQUE`: the bus id (`pci:0000:01:00.0`, or empty).
pub fn unique(b: &mut [u8], id: &str) -> KResult<()> { put_str(b, 0, 8, id) }

// ---------------------------------------------------------------------------
// Mode objects, properties and modes
// ---------------------------------------------------------------------------

// DRM_MODE_OBJECT_*
pub const OBJ_CRTC: u32 = 0xcccc_cccc;
pub const OBJ_CONNECTOR: u32 = 0xc0c0_c0c0;
pub const OBJ_ENCODER: u32 = 0xe0e0_e0e0;
pub const OBJ_PLANE: u32 = 0xeeee_eeee;
pub const OBJ_FB: u32 = 0xfbfb_fbfb;

// DRM fourcc formats
pub const XR24: u32 = 0x3432_5258; // XRGB8888
pub const AR24: u32 = 0x3432_5241; // ARGB8888
pub const XB24: u32 = 0x3432_4258; // XBGR8888
pub const AB24: u32 = 0x3432_4241; // ABGR8888
pub const XB30: u32 = 0x3033_4258; // XBGR2101010
pub const AB30: u32 = 0x3033_4241; // ABGR2101010

// DRM_MODE_PROP_* flags
pub const PROP_RANGE: u32 = 1 << 1;
pub const PROP_IMMUTABLE: u32 = 1 << 2;
pub const PROP_ENUM: u32 = 1 << 3;
pub const PROP_BLOB: u32 = 1 << 4;
pub const PROP_OBJECT: u32 = 1 << 6;
pub const PROP_SIGNED_RANGE: u32 = 1 << 5;
pub const PROP_ATOMIC: u32 = 0x8000_0000;

// Property ids, the same in both drivers.
pub const P_TYPE: u32 = 1;
pub const P_DPMS: u32 = 2;
pub const P_EDID: u32 = 3;
pub const P_LINK: u32 = 4;
pub const P_NONDESKTOP: u32 = 5;
pub const P_CRTC_ID: u32 = 6;
pub const P_ACTIVE: u32 = 7;
pub const P_MODE_ID: u32 = 8;
pub const P_FB_ID: u32 = 9;
pub const P_SRC_X: u32 = 10;
pub const P_SRC_Y: u32 = 11;
pub const P_SRC_W: u32 = 12;
pub const P_SRC_H: u32 = 13;
pub const P_CRTC_X: u32 = 14;
pub const P_CRTC_Y: u32 = 15;
pub const P_CRTC_W: u32 = 16;
pub const P_CRTC_H: u32 = 17;
pub const P_IN_FORMATS: u32 = 18;
pub const P_IN_FENCE_FD: u32 = 19;
pub const P_OUT_FENCE_PTR: u32 = 20;

pub struct PropDef {
    pub id: u32,
    pub name: &'static str,
    pub flags: u32,
    /// Min and max of a (signed) range property.
    pub range: (u64, u64),
    pub enums: &'static [&'static str],
    /// The `DRM_MODE_OBJECT_*` an object property points at.
    pub obj_type: u32,
}

const fn prop(id: u32, name: &'static str, flags: u32) -> PropDef {
    PropDef { id, name, flags, range: (0, 0), enums: &[], obj_type: 0 }
}
const fn range(id: u32, name: &'static str, flags: u32, min: u64, max: u64) -> PropDef {
    PropDef { id, name, flags, range: (min, max), enums: &[], obj_type: 0 }
}
const fn enumeration(id: u32, name: &'static str, flags: u32, enums: &'static [&'static str]) -> PropDef {
    PropDef { id, name, flags: flags | PROP_ENUM, range: (0, 0), enums, obj_type: 0 }
}
const fn object(id: u32, name: &'static str, obj_type: u32) -> PropDef {
    PropDef { id, name, flags: PROP_OBJECT | PROP_ATOMIC, range: (0, 0), enums: &[], obj_type }
}

/// Every property either driver exposes. The first five are the legacy
/// connector and plane properties `simpledrm` offers; `nvidia-drm` adds the
/// atomic ones.
pub const PROPS: [PropDef; 20] = [
    enumeration(P_TYPE, "type", PROP_IMMUTABLE, &["Overlay", "Primary", "Cursor"]),
    enumeration(P_DPMS, "DPMS", 0, &["On", "Standby", "Suspend", "Off"]),
    prop(P_EDID, "EDID", PROP_BLOB | PROP_IMMUTABLE),
    enumeration(P_LINK, "link-status", 0, &["Good", "Bad"]),
    range(P_NONDESKTOP, "non-desktop", PROP_RANGE | PROP_IMMUTABLE, 0, 1),
    object(P_CRTC_ID, "CRTC_ID", OBJ_CRTC),
    range(P_ACTIVE, "ACTIVE", PROP_RANGE | PROP_ATOMIC, 0, 1),
    prop(P_MODE_ID, "MODE_ID", PROP_BLOB | PROP_ATOMIC),
    object(P_FB_ID, "FB_ID", OBJ_FB),
    range(P_SRC_X, "SRC_X", PROP_RANGE | PROP_ATOMIC, 0, u32::MAX as u64),
    range(P_SRC_Y, "SRC_Y", PROP_RANGE | PROP_ATOMIC, 0, u32::MAX as u64),
    range(P_SRC_W, "SRC_W", PROP_RANGE | PROP_ATOMIC, 0, u32::MAX as u64),
    range(P_SRC_H, "SRC_H", PROP_RANGE | PROP_ATOMIC, 0, u32::MAX as u64),
    range(P_CRTC_X, "CRTC_X", PROP_SIGNED_RANGE | PROP_ATOMIC, i32::MIN as i64 as u64, i32::MAX as u64),
    range(P_CRTC_Y, "CRTC_Y", PROP_SIGNED_RANGE | PROP_ATOMIC, i32::MIN as i64 as u64, i32::MAX as u64),
    range(P_CRTC_W, "CRTC_W", PROP_RANGE | PROP_ATOMIC, 0, i32::MAX as u64),
    range(P_CRTC_H, "CRTC_H", PROP_RANGE | PROP_ATOMIC, 0, i32::MAX as u64),
    prop(P_IN_FORMATS, "IN_FORMATS", PROP_BLOB | PROP_IMMUTABLE),
    range(P_IN_FENCE_FD, "IN_FENCE_FD", PROP_SIGNED_RANGE | PROP_ATOMIC, -1i64 as u64, i32::MAX as u64),
    range(P_OUT_FENCE_PTR, "OUT_FENCE_PTR", PROP_RANGE | PROP_ATOMIC, 0, u64::MAX),
];

/// `DRM_IOCTL_MODE_GETPROPERTY` (`struct drm_mode_get_property`) for one of `props`.
pub fn get_property(b: &mut [u8], props: &[PropDef]) -> KResult<()> {
    let p = props.iter().find(|p| p.id == g32(b, 16)).ok_or(ENOENT)?;
    p32(b, 20, p.flags);
    b[24..56].fill(0);
    b[24..24 + p.name.len()].copy_from_slice(p.name.as_bytes());
    let values: Vec<u64> = if p.flags & PROP_OBJECT != 0 {
        vec![p.obj_type as u64]
    } else if p.flags & (PROP_RANGE | PROP_SIGNED_RANGE) != 0 {
        vec![p.range.0, p.range.1]
    } else if p.flags & PROP_ENUM != 0 {
        (0..p.enums.len() as u64).collect()
    } else {
        Vec::new()
    };
    if g32(b, 56) as usize >= values.len() && !values.is_empty() {
        let v: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
        uaccess::copy_to_user(g64(b, 0), &v)?;
    }
    let nenums = if p.flags & PROP_ENUM != 0 { p.enums.len() } else { 0 };
    if nenums > 0 && g32(b, 60) as usize >= nenums {
        // struct drm_mode_property_enum { u64 value; char name[32]; }
        let mut v = vec![0u8; 40 * nenums];
        for (i, e) in p.enums.iter().enumerate() {
            p64(&mut v, i * 40, i as u64);
            v[i * 40 + 8..i * 40 + 8 + e.len()].copy_from_slice(e.as_bytes());
        }
        uaccess::copy_to_user(g64(b, 8), &v)?;
    }
    p32(b, 56, values.len() as u32);
    p32(b, 60, nenums as u32);
    Ok(())
}

pub const MODE_INFO_SIZE: usize = 68;
const MODE_TYPE_PREFERRED: u32 = 1 << 3;
const MODE_TYPE_DRIVER: u32 = 1 << 6;

/// Encode a `struct drm_mode_modeinfo`: `h` is (hdisplay, hsync_start,
/// hsync_end, htotal, hskew), `v` is (vdisplay, vsync_start, vsync_end,
/// vtotal, vscan), `flags` is `DRM_MODE_FLAG_*`.
pub fn mode_info(clock_khz: u32, h: [u16; 5], v: [u16; 5], vrefresh: u32, flags: u32, preferred: bool) -> [u8; MODE_INFO_SIZE] {
    let mut out = [0u8; MODE_INFO_SIZE];
    p32(&mut out, 0, clock_khz);
    for (i, t) in h.iter().chain(v.iter()).enumerate() {
        out[4 + i * 2..6 + i * 2].copy_from_slice(&t.to_ne_bytes());
    }
    p32(&mut out, 24, vrefresh);
    p32(&mut out, 28, flags);
    set_mode_preferred(&mut out, preferred);
    let name = format!("{}x{}", h[0], v[0]);
    let n = name.len().min(31);
    out[36..36 + n].copy_from_slice(&name.as_bytes()[..n]);
    out
}

/// Set a `drm_mode_modeinfo`'s type to driver-provided, preferred or not.
pub fn set_mode_preferred(m: &mut [u8; MODE_INFO_SIZE], preferred: bool) {
    p32(m, 32, MODE_TYPE_DRIVER | if preferred { MODE_TYPE_PREFERRED } else { 0 });
}

/// The hdisplay, vdisplay and clock (kHz) of a user `drm_mode_modeinfo`.
pub fn mode_size_clock(m: &[u8]) -> (u32, u32, u32) {
    let u16_at = |o: usize| u16::from_ne_bytes([m[o], m[o + 1]]) as u32;
    (u16_at(4), u16_at(14), g32(m, 0))
}

// ---------------------------------------------------------------------------
// Per-file state: events, master/auth, GEM handles
// ---------------------------------------------------------------------------

/// The `DRM_EVENT_*` records waiting to be `read` from one open DRM file.
/// Completion paths (timers, NVKMS callbacks) hold it weakly, so a closed
/// file's late events are dropped.
pub struct EventQ { q: SpinLock<VecDeque<[u8; 32]>>, wq: WaitQueue }

impl EventQ {
    pub fn new() -> Arc<Self> { Arc::new(Self { q: SpinLock::new(VecDeque::new()), wq: WaitQueue::new() }) }

    /// Queue a `DRM_EVENT_FLIP_COMPLETE` (`struct drm_event_vblank`) stamped `at_ns`.
    pub fn push_flip(&self, crtc_id: u32, user_data: u64, at_ns: u64, sequence: u32) {
        let mut e = [0u8; 32];
        p32(&mut e, 0, 2); // DRM_EVENT_FLIP_COMPLETE
        p32(&mut e, 4, 32);
        p64(&mut e, 8, user_data);
        p32(&mut e, 16, (at_ns / 1_000_000_000) as u32);
        p32(&mut e, 20, ((at_ns % 1_000_000_000) / 1000) as u32);
        p32(&mut e, 24, sequence);
        p32(&mut e, 28, crtc_id);
        self.q.lock().push_back(e);
        self.wq.wake_all();
    }

    /// `read(2)` on the DRM file: whole events, blocking unless `O_NONBLOCK`.
    pub fn read(&self, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        if buf.len() < 32 { return Err(EINVAL) }
        let nonblock = file.map(|f| f.nonblock()).unwrap_or(false);
        let evs: Vec<[u8; 32]> = wait_until(&[&self.wq], None, || {
            let mut q = self.q.lock();
            if q.is_empty() { return if nonblock { Some(Err(EAGAIN)) } else { None } }
            let n = (buf.len() / 32).min(q.len());
            Some(Ok(q.drain(..n).collect()))
        })??;
        for (i, e) in evs.iter().enumerate() { buf.put(i * 32, e)?; }
        Ok(evs.len() * 32)
    }

    pub fn poll(&self) -> u32 { if self.q.lock().is_empty() { 0 } else { POLLIN | POLLRDNORM } }
    pub fn wait_queue(&self) -> &WaitQueue { &self.wq }
}

/// A device's DRM master (the file inode number holding it, or 0) and the
/// auth magics handed out by `GET_MAGIC`.
pub struct Auth { master: AtomicU64, magics: SpinLock<BTreeMap<u32, u64>> }

impl Auth {
    pub fn new() -> Self { Self { master: AtomicU64::new(0), magics: SpinLock::new(BTreeMap::new()) } }
    pub fn is_master(&self, ino: u64) -> bool { self.master.load(Ordering::Acquire) == ino }
    /// Make `ino` master if there is none (as on Linux, the first opener of a
    /// primary node becomes it); true if it did.
    pub fn take_if_free(&self, ino: u64) -> bool {
        self.master.compare_exchange(0, ino, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }
    /// `DRM_IOCTL_SET_MASTER`.
    pub fn set_master(&self, ino: u64) -> KResult<()> {
        if self.take_if_free(ino) || self.is_master(ino) { Ok(()) } else { Err(EBUSY) }
    }
    /// `DRM_IOCTL_DROP_MASTER`.
    pub fn drop_master(&self, ino: u64) -> KResult<()> {
        self.master.compare_exchange(ino, 0, Ordering::AcqRel, Ordering::Acquire).map(|_| ()).map_err(|_| EINVAL)
    }
    /// `DRM_IOCTL_GET_MAGIC`: this file's magic, made on first use.
    pub fn magic(&self, ino: u64) -> u32 {
        let mut m = self.magics.lock();
        if let Some((&k, _)) = m.iter().find(|&(_, &i)| i == ino) { return k }
        let k = m.keys().next_back().copied().unwrap_or(0) + 1;
        m.insert(k, ino);
        k
    }
    /// `DRM_IOCTL_AUTH_MAGIC`, called by the master.
    pub fn auth(&self, magic: u32) -> KResult<()> {
        if magic == 0 || !self.magics.lock().contains_key(&magic) { return Err(EINVAL) }
        Ok(())
    }
    /// Forget a closing file; true if it was master (and no longer is).
    pub fn close(&self, ino: u64) -> bool {
        self.magics.lock().retain(|_, &mut i| i != ino);
        self.drop_master(ino).is_ok()
    }
}

/// A file's GEM handles. Handles are released outside the table lock, so a
/// buffer's `Drop` can call into a driver.
pub struct Handles<T> { map: SpinLock<BTreeMap<u32, Arc<T>>>, next: AtomicU32 }

impl<T> Handles<T> {
    pub fn new() -> Self { Self { map: SpinLock::new(BTreeMap::new()), next: AtomicU32::new(1) } }
    pub fn get(&self, h: u32) -> KResult<Arc<T>> { self.map.lock().get(&h).cloned().ok_or(ENOENT) }
    /// The handle for `obj`, reusing an existing one (as PRIME import must).
    pub fn add(&self, obj: Arc<T>) -> u32 {
        let mut m = self.map.lock();
        if let Some((&h, _)) = m.iter().find(|(_, x)| Arc::ptr_eq(x, &obj)) { return h }
        let h = self.next.fetch_add(1, Ordering::Relaxed);
        m.insert(h, obj);
        h
    }
    /// `GEM_CLOSE` / `MODE_DESTROY_DUMB`.
    pub fn close(&self, h: u32) -> KResult<()> {
        let obj = self.map.lock().remove(&h).ok_or(EINVAL)?;
        drop(obj);
        Ok(())
    }
    pub fn find(&self, f: impl Fn(&T) -> bool) -> Option<Arc<T>> { self.map.lock().values().find(|x| f(x)).cloned() }
}

// ---------------------------------------------------------------------------
// Buffers: PRIME dma-buf files and fake-offset mmaps
// ---------------------------------------------------------------------------

/// A buffer object either driver can export as a `dma-buf` and map.
pub trait DmaBufOps: Send + Sync + Any {
    fn size(&self) -> usize;
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(ENODEV) }
    fn mmio_page(&self, _idx: u64) -> Option<(u64, bool)> { None }
    fn page_cache(&self, _idx: u64) -> u64 { 0 }
    fn get_fence(&self) -> Option<Arc<crate::drm_sync::DrmFence>> { None }
    fn set_fence(&self, _fence: Arc<crate::drm_sync::DrmFence>) {}
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;
}

/// A Linux `dma-buf` file (`anon_inode:dmabuf`): `mmap`, `DMA_BUF_IOCTL_SYNC`
/// and sync-file export/import.
pub struct DmaBuf {
    pub ops: Arc<dyn DmaBufOps>,
    ino: u64,
}
impl DmaBuf {
    /// `PRIME_HANDLE_TO_FD`: a new dma-buf fd for `ops`.
    pub fn create_fd(ops: Arc<dyn DmaBufOps>, cloexec: bool) -> KResult<i32> {
        let file = File::new(Arc::new(Self { ops, ino: fs::alloc_ino() }), fs::O_RDWR, b"anon_inode:dmabuf".to_vec())?;
        crate::task::current().fdt().lock().alloc(file, cloexec)
    }
    /// `PRIME_FD_TO_HANDLE`: the buffer behind dma-buf `fd`, if it is a `T`.
    pub fn import<T: DmaBufOps>(fd: i32) -> KResult<Arc<T>> {
        let file = crate::syscall::fs::file(fd)?;
        let buf = file.inode.as_any().downcast_ref::<Self>().ok_or(EINVAL)?;
        buf.ops.clone().as_any_arc().downcast::<T>().map_err(|_| EINVAL)
    }
}
impl Inode for DmaBuf {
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
        // struct dma_buf_{export,import}_sync_file { u32 flags; s32 fd; }
        let sync_file_arg = || -> KResult<[u8; 8]> {
            let mut b = [0u8; 8];
            uaccess::copy_from_user(&mut b, arg)?;
            let flags = g32(&b, 0);
            if flags & 3 == 0 || flags & !3 != 0 { return Err(EINVAL) }
            Ok(b)
        };
        match cmd {
            DMA_BUF_IOCTL_SYNC => {
                // x86-64 PCIe is cache-coherent; flush WC store buffer.
                crate::arch::cpu::sfence();
                Ok(0)
            }
            DMA_BUF_SET_NAME_A | DMA_BUF_SET_NAME_B => Ok(0),
            DMA_BUF_IOCTL_EXPORT_SYNC_FILE => {
                let mut b = sync_file_arg()?;
                let fence = self.ops.get_fence().unwrap_or_else(|| crate::drm_sync::DrmFence::new(true));
                let fd = crate::drm_sync::SyncFile::create_fd(fence, true)?;
                b[4..8].copy_from_slice(&fd.to_ne_bytes());
                uaccess::copy_to_user(arg, &b)?;
                Ok(0)
            }
            DMA_BUF_IOCTL_IMPORT_SYNC_FILE => {
                let b = sync_file_arg()?;
                self.ops.set_fence(crate::drm_sync::SyncFile::from_fd(g32(&b, 4) as i32)?);
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

/// The fake `mmap` offset of buffer `id` (`MAP_DUMB` / `GEM_MAP_OFFSET`).
pub fn map_offset(id: u64) -> u64 { id << 32 }

/// One `mmap` of a buffer through the DRM node at its fake offset.
pub struct BufMap { buf: Arc<dyn DmaBufOps>, base_pgoff: u64, ino: u64, rdev: u64 }
impl BufMap {
    /// The mapping of `buf` (id `id`) for an `mmap` at byte offset `off` of
    /// length `len`, or `EINVAL` if that runs past the buffer.
    pub fn new(buf: Arc<dyn DmaBufOps>, id: u64, off: u64, len: u64, ino: u64, rdev: u64) -> KResult<Arc<dyn Inode>> {
        if (off & 0xffff_ffff) + len > buf.size() as u64 { return Err(EINVAL) }
        // the fake offset is id << 32, so the buffer's page 0 is mmap page id << 20
        Ok(Arc::new(Self { buf, base_pgoff: map_offset(id) >> 12, ino, rdev }))
    }
}
impl Inode for BufMap {
    fn stat(&self) -> Stat { chr_stat(self.ino, self.rdev) }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn get_page(&self, idx: u64) -> KResult<usize> { self.buf.get_page(idx.checked_sub(self.base_pgoff).ok_or(EFAULT)?) }
    fn mmio_page(&self, idx: u64) -> Option<(u64, bool)> { self.buf.mmio_page(idx.checked_sub(self.base_pgoff)?) }
    fn page_cache(&self, idx: u64) -> u64 { self.buf.page_cache(idx.saturating_sub(self.base_pgoff)) }
    fn as_any(&self) -> &dyn Any { self }
}
