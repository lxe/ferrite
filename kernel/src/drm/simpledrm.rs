//! DRM/KMS on the firmware framebuffer (`/dev/dri/card0`), what Linux's
//! `simpledrm` offers: one CRTC, primary plane, encoder and connector with
//! native + sub-resolution modes at 120 Hz and 60 Hz, dumb buffers, PRIME
//! export/import, legacy modeset/mode-switching/page-flip ioctls and
//! flip-complete events paced to the active mode's refresh rate. A flip
//! copies the buffer into the framebuffer (centered when smaller than the
//! hardware scanout). Compositors (wlroots, Smithay) drive it like any KMS
//! device; `nvidia-drm` replaces it on card0 when an NVIDIA GPU comes up.
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{dev::mkdev, File, Inode, IoBuf, Stat, S_IFCHR};
use crate::mm::{frame, page_ptr, uaccess};
use crate::sync::{Once, SpinLock};
use crate::task::wait::WaitQueue;
use super::*;

// object ids
const PLANE: u32 = 31;
const CRTC: u32 = 32;
const ENCODER: u32 = 33;
const CONNECTOR: u32 = 34;
/// simpledrm's properties: the legacy ones, no atomic.
const SIMPLE_PROPS: &[PropDef] = PROPS.split_at(5).0;
const DEFAULT_HZ: u32 = 120;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Mode { w: u32, h: u32, hz: u32, preferred: bool }
impl Mode {
    fn frame_ns(self) -> u64 { 1_000_000_000u64 / self.hz.max(1) as u64 }
    fn info(self) -> [u8; MODE_INFO_SIZE] {
        let clock = ((self.w as u64 * self.h as u64 * self.hz as u64 + 500) / 1000) as u32;
        let (w, h) = (self.w as u16, self.h as u16);
        mode_info(clock, [w, w, w, w, 0], [h, h, h, h, 0], self.hz, 0, self.preferred)
    }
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
impl DmaBufOps for Bo {
    fn size(&self) -> usize { self.size }
    fn get_page(&self, idx: u64) -> KResult<usize> {
        let p = *self.pages.get(idx as usize).ok_or(EFAULT)?;
        frame::get(p);
        Ok(p)
    }
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> { self }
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
}
struct Dev { w: u32, h: u32, modes: Vec<Mode>, auth: Auth, kms: SpinLock<Kms> }
static DEV: Once<Dev> = Once::new();

struct DrmFile {
    ino: u64,
    handles: Handles<Bo>,
    ev: Arc<EventQ>,
    syncobjs: crate::drm_sync::SyncObjTable,
}

fn dev() -> &'static Dev { DEV.get() }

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
    fn is_master(&self) -> bool { dev().auth.is_master(self.ino) }
    fn add_fb(&self, w: u32, h: u32, format: u32, handle: u32, pitch: u32, offset: u32) -> KResult<u32> {
        if format != XR24 && format != AR24 { return Err(EINVAL) }
        let bo = self.handles.get(handle)?;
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
            if let Some(q) = Weak::upgrade(&q) { q.push_flip(CRTC, user_data, at, (at / frame_ns) as u32) }
        }));
    }

    fn mode_ioctl(&self, nr: u32, b: &mut [u8]) -> KResult<()> {
        let d = dev();
        match nr {
            0xA0 => { // GETRESOURCES
                let fbs: Vec<u32> = d.kms.lock().fbs.values().filter(|x| x.owner == self.ino).map(|x| x.id).collect();
                put_ids(b, 0, 32, &fbs)?;
                put_ids(b, 8, 36, &[CRTC])?;
                put_ids(b, 16, 40, &[CONNECTOR])?;
                put_ids(b, 24, 44, &[ENCODER])?;
                for (o, v) in [(48, 1), (52, 8192), (56, 1), (60, 8192)] { p32(b, o, v) }
            }
            0xA1 => { // GETCRTC
                if g32(b, 12) != CRTC { return Err(ENOENT) }
                let k = d.kms.lock();
                p32(b, 16, k.scanout.as_ref().filter(|_| k.active).map(|x| x.id).unwrap_or(0));
                p32(b, 20, 0); p32(b, 24, 0); p32(b, 28, 0);
                p32(b, 32, k.active as u32);
                b[36..104].copy_from_slice(&if k.active { k.cur_mode.info() } else { [0; MODE_INFO_SIZE] });
            }
            0xA2 => { // SETCRTC
                if !self.is_master() { return Err(EACCES) }
                if g32(b, 12) != CRTC { return Err(ENOENT) }
                let fb_id = g32(b, 16);
                if g32(b, 32) == 0 {
                    let mut k = d.kms.lock();
                    k.active = false;
                    k.scanout = None;
                    return Ok(());
                }
                let mode = &b[36..104];
                let (mw, mh, clock) = mode_size_clock(mode);
                if mw == 0 || mh == 0 || mw > d.w || mh > d.h { return Err(EINVAL) }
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
                p32(b, 4, 0); // DRM_MODE_ENCODER_NONE
                p32(b, 8, if d.kms.lock().active { CRTC } else { 0 });
                p32(b, 12, 1);
                p32(b, 16, 0);
            }
            0xA7 => { // GETCONNECTOR
                if g32(b, 48) != CONNECTOR { return Err(ENOENT) }
                put_ids(b, 0, 40, &[ENCODER])?;
                if g32(b, 32) as usize >= d.modes.len() && !d.modes.is_empty() {
                    let raw: Vec<u8> = d.modes.iter().flat_map(|m| m.info()).collect();
                    uaccess::copy_to_user(g64(b, 8), &raw)?;
                }
                p32(b, 32, d.modes.len() as u32);
                put_props(b, 16, 24, 36, &obj_props(CONNECTOR)?)?;
                p32(b, 44, ENCODER);
                p32(b, 52, 0); // DRM_MODE_CONNECTOR_Unknown, as simpledrm
                p32(b, 56, 1);
                p32(b, 60, 1); // connected
                p32(b, 64, 0); p32(b, 68, 0);
                p32(b, 72, 5); // DRM_MODE_SUBPIXEL_NONE (prevents RGB LCD color fringing)
            }
            0xAA => get_property(b, SIMPLE_PROPS)?, // GETPROPERTY
            0xAB | 0xBA => { // SETPROPERTY (connector) / OBJ_SETPROPERTY
                let (val, prop, obj) = (g64(b, 0), g32(b, 8), g32(b, 12)); // same layout up to obj_type
                if !self.is_master() { return Err(EACCES) }
                if obj != CONNECTOR || prop != P_DPMS || val > 3 { return Err(EINVAL) }
                d.kms.lock().dpms = val;
            }
            0xAC => { // GETPROPBLOB
                let blob = d.kms.lock().blobs.get(&g32(b, 0)).ok_or(ENOENT)?.clone();
                if g32(b, 4) as usize >= blob.len() { uaccess::copy_to_user(g64(b, 8), &blob)?; }
                p32(b, 4, blob.len() as u32);
            }
            0xAD => { // GETFB
                let fb = d.kms.lock().fbs.get(&g32(b, 0)).cloned().ok_or(ENOENT)?;
                for (o, v) in [(4, fb.w), (8, fb.h), (12, fb.pitch), (16, 32), (20, 24), (24, 0)] { p32(b, o, v) }
            }
            0xAE => { // ADDFB
                let fmt = match (g32(b, 16), g32(b, 20)) { (32, 24) => XR24, (32, 32) => AR24, _ => return Err(EINVAL) };
                let id = self.add_fb(g32(b, 4), g32(b, 8), fmt, g32(b, 24), g32(b, 12), 0)?;
                p32(b, 0, id);
            }
            0xAF | 0xD0 => self.rm_fb(g32(b, 0))?, // RMFB / CLOSEFB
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
                let handle = self.handles.add(Bo::new(size)?);
                p32(b, 16, handle);
                p32(b, 20, pitch);
                p64(b, 24, size as u64);
            }
            0xB3 => p64(b, 8, map_offset(self.handles.get(g32(b, 0))?.id)), // MAP_DUMB
            0xB4 | 0x09 => self.handles.close(g32(b, 0))?, // DESTROY_DUMB / GEM_CLOSE
            0xB5 => put_ids(b, 0, 8, &[PLANE])?, // GETPLANERESOURCES
            0xB6 => { // GETPLANE
                if g32(b, 0) != PLANE { return Err(ENOENT) }
                let k = d.kms.lock();
                p32(b, 4, if k.active { CRTC } else { 0 });
                p32(b, 8, k.scanout.as_ref().filter(|_| k.active).map(|x| x.id).unwrap_or(0));
                drop(k);
                p32(b, 12, 1);
                p32(b, 16, 0);
                put_ids(b, 24, 20, &[XR24, AR24])?;
            }
            0xB8 => { // ADDFB2
                if g32(b, 16) & 2 != 0 && g64(b, 72) != 0 { return Err(EINVAL) } // modifiers: LINEAR only
                if g32(b, 24) != 0 { return Err(EINVAL) } // single plane
                let id = self.add_fb(g32(b, 4), g32(b, 8), g32(b, 12), g32(b, 20), g32(b, 36), g32(b, 52))?;
                p32(b, 0, id);
            }
            0xB9 => { // OBJ_GETPROPERTIES
                let (obj, ty) = (g32(b, 20), g32(b, 24));
                let want = match obj { PLANE => OBJ_PLANE, CRTC => OBJ_CRTC, CONNECTOR => OBJ_CONNECTOR, ENCODER => OBJ_ENCODER, _ => return Err(ENOENT) };
                if ty != 0 && ty != want { return Err(ENOENT) }
                put_props(b, 0, 8, 16, &obj_props(obj)?)?;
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
                p32(b, 12, id);
            }
            0xBE => { d.kms.lock().blobs.remove(&g32(b, 0)).ok_or(ENOENT)?; } // DESTROYPROPBLOB
            _ => return Err(EINVAL),
        }
        Ok(())
    }
}

impl Drop for DrmFile {
    fn drop(&mut self) {
        let d = dev();
        let was_master = d.auth.close(self.ino);
        let mut k = d.kms.lock();
        k.fbs.retain(|_, f| f.owner != self.ino);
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

impl Inode for DrmFile {
    fn stat(&self) -> Stat { chr_stat(self.ino, mkdev(MAJOR, 0)) }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> { self.ev.read(buf, file) }
    fn poll(&self, _f: &File) -> u32 { self.ev.poll() }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(self.ev.wait_queue()) }
    fn mmap_object(&self, off: u64, len: u64, _prot: u32) -> Option<KResult<Arc<dyn Inode>>> {
        Some(match self.handles.find(|b| map_offset(b.id) == off & !0xffff_ffff) {
            Some(bo) => { let id = bo.id; BufMap::new(bo, id, off, len, self.ino, mkdev(MAJOR, 0)) }
            None => Err(EINVAL),
        })
    }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(ENXIO) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        let d = dev();
        super::ioctl(cmd, arg, |nr, b| {
            match nr {
                0x00 => version(b, (1, 0, 0), "simpledrm", "20260101", "Ferrite firmware framebuffer")?,
                0x01 => unique(b, "")?, // GET_UNIQUE: no bus id
                0x02 => p32(b, 0, d.auth.magic(self.ino)), // GET_MAGIC
                0x11 => { // AUTH_MAGIC
                    if !self.is_master() { return Err(EACCES) }
                    d.auth.auth(g32(b, 0))?;
                }
                0x0c => { // GET_CAP
                    let v = match g64(b, 0) {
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
                    p64(b, 8, v);
                }
                0x0d => match g64(b, 0) { 1 | 2 => {} 3 => return Err(EOPNOTSUPP), _ => return Err(EINVAL) }, // SET_CLIENT_CAP
                0x1e => d.auth.set_master(self.ino)?,
                0x1f => d.auth.drop_master(self.ino)?,
                0x2d => { // PRIME_HANDLE_TO_FD
                    let fd = DmaBuf::create_fd(self.handles.get(g32(b, 0))?, g32(b, 4) & crate::fs::O_CLOEXEC != 0)?;
                    p32(b, 8, fd as u32);
                }
                0x2e => p32(b, 0, self.handles.add(DmaBuf::import::<Bo>(g32(b, 8) as i32)?)), // PRIME_FD_TO_HANDLE
                0xBF..=0xC5 | 0xCA..=0xCD => { self.syncobjs.ioctl(nr, b)?; }
                0xC6..=0xC9 | 0xCF => return Err(EOPNOTSUPP), // MODE_*_LEASE / SYNCOBJ_EVENTFD
                _ => self.mode_ioctl(nr, b)?,
            }
            Ok(0)
        })
    }
    fn as_any(&self) -> &dyn Any { self }
}

fn open_card(rdev: u64) -> KResult<Arc<dyn Inode>> {
    if rdev & 0xff != 0 || DEV.try_get().is_none() { return Err(ENXIO) }
    let f = DrmFile {
        ino: crate::fs::alloc_ino(),
        handles: Handles::new(),
        ev: EventQ::new(),
        syncobjs: crate::drm_sync::SyncObjTable::new(),
    };
    dev().auth.take_if_free(f.ino);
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
        auth: Auth::new(),
        kms: SpinLock::new(Kms {
            fbs: BTreeMap::new(), next_fb: 100, scanout: None, cur_mode, active: false, flip_pending: false, dpms: 0,
            blobs: BTreeMap::new(), next_blob: 200,
        }),
    });
    let bdf = crate::pci::boot_vga();
    register_minor(0, open_card, bdf.as_deref());
    let pname = bdf.as_deref().unwrap_or("simple-framebuffer.0");
    crate::println!("drm: /dev/dri/card0 -> simpledrm {}x{}@{}Hz ({} modes) on {}", w, h, pref_hz, nmodes, pname);
}
