//! Native USB Video Class (UVC 1.0/1.1/1.5) driver with Linux V4L2 `/dev/video*` (major 81).
//!
//! Supports Isochronous IN high-speed multi-packet streams (e.g. Microdia Lumina Camera
//! `0c45:0415` MJPEG up to 4K/1080p@30fps and YUYV 720p), UVC Probe/Commit negotiation,
//! UVC payload header reassembly (FID/EOF/ERR + MJPEG SOI validation), and standard
//! Linux V4L2 ioctls + `mmap` + `poll` for Chromium/Helium and native V4L2 clients.
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::errno::*;
use crate::fs::{
    self, dev::mkdev, File, Inode, Stat, POLLERR, POLLIN, POLLRDNORM, S_IFCHR,
};
use crate::mm::{frame, p2v, uaccess};
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};
use crate::time;
use crate::usb::xhci::{Xhci, CC_SHORT_PKT, CC_SUCCESS, EP_ISOCH_IN};
use crate::usb::{self, UsbDeviceInfo};

const V4L2_MAJOR: u64 = 81;
const O_NONBLOCK: u32 = 0o4000;

// V4L2 fourcc codes
const V4L2_PIX_FMT_YUYV: u32 = u32::from_le_bytes(*b"YUYV");
const V4L2_PIX_FMT_MJPEG: u32 = u32::from_le_bytes(*b"MJPG");
const V4L2_PIX_FMT_NV12: u32 = u32::from_le_bytes(*b"NV12");

// V4L2 capability bits
const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
const V4L2_CAP_STREAMING: u32 = 0x0400_0000;
const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

// V4L2 buffer / format constants
const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
const V4L2_MEMORY_MMAP: u32 = 1;
const V4L2_FIELD_NONE: u32 = 1;
const V4L2_COLORSPACE_SRGB: u32 = 8;
const V4L2_FMT_FLAG_COMPRESSED: u32 = 1;
const V4L2_FRMSIZE_TYPE_DISCRETE: u32 = 1;
const V4L2_FRMIVAL_TYPE_DISCRETE: u32 = 1;
const V4L2_CAP_TIMEPERFRAME: u32 = 0x1000;
const V4L2_INPUT_TYPE_CAMERA: u32 = 2;

const V4L2_BUF_FLAG_MAPPED: u32 = 0x0001;
const V4L2_BUF_FLAG_QUEUED: u32 = 0x0002;
const V4L2_BUF_FLAG_DONE: u32 = 0x0004;
const V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC: u32 = 0x2000;

// Exact x86_64 Linux V4L2 ioctl numbers (verified against <linux/videodev2.h>)
const VIDIOC_QUERYCAP: u32 = 0x8068_5600;
const VIDIOC_ENUM_FMT: u32 = 0xc040_5602;
const VIDIOC_G_FMT: u32 = 0xc0d0_5604;
const VIDIOC_S_FMT: u32 = 0xc0d0_5605;
const VIDIOC_TRY_FMT: u32 = 0xc0d0_5640;
const VIDIOC_REQBUFS: u32 = 0xc014_5608;
const VIDIOC_QUERYBUF: u32 = 0xc058_5609;
const VIDIOC_QBUF: u32 = 0xc058_560f;
const VIDIOC_DQBUF: u32 = 0xc058_5611;
const VIDIOC_STREAMON: u32 = 0x4004_5612;
const VIDIOC_STREAMOFF: u32 = 0x4004_5613;
const VIDIOC_G_PARM: u32 = 0xc0cc_5615;
const VIDIOC_S_PARM: u32 = 0xc0cc_5616;
const VIDIOC_ENUMINPUT: u32 = 0xc050_561a;
const VIDIOC_G_INPUT: u32 = 0x8004_5626;
const VIDIOC_S_INPUT: u32 = 0xc004_5627;
const VIDIOC_ENUM_FRAMESIZES: u32 = 0xc02c_564a;
const VIDIOC_ENUM_FRAMEINTERVALS: u32 = 0xc034_564b;
const VIDIOC_QUERYCTRL: u32 = 0xc044_5624;

// Isoch IN DMA ring: 128 individual 4 KiB pages (16 ms of HS 125us uframes, each up to 3072 B)
const ISOCH_SLOTS: usize = 128;
const MAX_V4L2_BUFS: usize = 8;

#[derive(Clone, Debug)]
struct UvcFrame {
    frame_idx: u8,
    width: u16,
    height: u16,
    max_frame_size: u32,
    default_interval: u32, // 100 ns units
    intervals: Vec<u32>,
}

#[derive(Clone, Debug)]
struct UvcFormat {
    format_idx: u8,
    fourcc: u32,
    compressed: bool,
    bpp: u8,
    name: &'static str,
    frames: Vec<UvcFrame>,
}

#[derive(Clone, Copy, Debug)]
struct UvcAlt {
    alt: u8,
    ep_addr: u8,
    raw_max_pkt: u16,
    interval: u8,
    max_esit: u32,
}

impl UvcAlt {
    fn pkt_size(&self) -> u16 { self.raw_max_pkt & 0x7ff }
}

/// Page-backed V4L2 video frame buffer (non-contiguous 4 KiB frames -> zero fragmentation risk).
struct FramePages {
    pfns: Vec<usize>,
    size: usize,
}

impl FramePages {
    fn alloc(size: usize) -> Option<Arc<Self>> {
        let npages = size.div_ceil(4096).max(1);
        let mut pfns = Vec::with_capacity(npages);
        for _ in 0..npages {
            let Some(pfn) = frame::alloc_zeroed() else {
                for p in pfns { frame::put(p); }
                return None;
            };
            pfns.push(pfn);
        }
        Some(Arc::new(Self { pfns, size: npages * 4096 }))
    }

    fn write_at(&self, offset: usize, src: &[u8]) -> usize {
        if offset >= self.size || src.is_empty() { return 0 }
        let mut written = 0usize;
        let max_write = (self.size - offset).min(src.len());
        while written < max_write {
            let cur = offset + written;
            let page_idx = cur >> 12;
            let page_off = cur & 0xfff;
            let chunk = (4096 - page_off).min(max_write - written);
            let dst_va = p2v((self.pfns[page_idx] as u64) << 12) as *mut u8;
            unsafe {
                core::ptr::copy_nonoverlapping(src.as_ptr().add(written), dst_va.add(page_off), chunk);
            }
            written += chunk;
        }
        written
    }

    fn read_prefix(&self, out: &mut [u8]) -> usize {
        if self.pfns.is_empty() || out.is_empty() { return 0 }
        let n = out.len().min(4096).min(self.size);
        let src_va = p2v((self.pfns[0] as u64) << 12) as *const u8;
        unsafe { core::ptr::copy_nonoverlapping(src_va, out.as_mut_ptr(), n); }
        n
    }

    fn has_jpeg_eoi(&self, len: usize) -> bool {
        if len < 4 || len > self.size { return false }
        let start = len.saturating_sub(64);
        let mut tail = [0u8; 64];
        let count = len - start;
        let mut done = 0usize;
        while done < count {
            let cur = start + done;
            let page_idx = cur >> 12;
            let page_off = cur & 0xfff;
            let chunk = (4096 - page_off).min(count - done);
            let src_va = p2v((self.pfns[page_idx] as u64) << 12) as *const u8;
            unsafe {
                core::ptr::copy_nonoverlapping(src_va.add(page_off), tail.as_mut_ptr().add(done), chunk);
            }
            done += chunk;
        }
        tail[..count].windows(2).any(|w| w == [0xFF, 0xD9])
    }

    fn get_page(&self, idx: u64) -> KResult<usize> {
        let pfn = *self.pfns.get(idx as usize).ok_or(EFAULT)?;
        frame::get(pfn);
        Ok(pfn)
    }
}

impl Drop for FramePages {
    fn drop(&mut self) {
        for &pfn in &self.pfns {
            frame::put(pfn);
        }
    }
}

struct V4l2Buffer {
    index: u32,
    pages: Arc<FramePages>,
    mmap_offset: u64,
    bytesused: u32,
    flags: u32,
    sequence: u32,
    timestamp_ns: u64,
}

struct IsochPool {
    pfns: Vec<usize>,
}

impl IsochPool {
    fn alloc(n: usize) -> Option<Self> {
        let mut pfns = Vec::with_capacity(n);
        for _ in 0..n {
            let Some(p) = frame::alloc_zeroed() else {
                for x in pfns { frame::put(x); }
                return None;
            };
            pfns.push(p);
        }
        Some(Self { pfns })
    }
    #[inline]
    fn pa(&self, idx: usize) -> u64 { (self.pfns[idx] as u64) << 12 }
}

impl Drop for IsochPool {
    fn drop(&mut self) {
        for &p in &self.pfns {
            frame::put(p);
        }
    }
}

struct IsochInFlight {
    trb_pa: u64,
    slot_idx: usize,
    req_len: usize,
}

struct UvcState {
    fmt_idx: usize,
    frame_idx: usize,
    interval_100ns: u32,
    buffers: Vec<V4l2Buffer>,
    queued: VecDeque<usize>,
    done: VecDeque<usize>,
    active_buf: Option<usize>,
    active_len: usize,
    cur_fid: Option<u8>,
    cur_eof: bool,
    cur_err: bool,
    sequence: u32,
    streaming: bool,
    dci: u8,
    pkt_size: u16,
    max_esit: usize,
    isoch_pool: Option<IsochPool>,
    inflight: VecDeque<IsochInFlight>,
}

struct UvcDevice {
    minor: u32,
    xhci: Arc<Xhci>,
    slot: u8,
    speed: u8,
    vid: u16,
    pid: u16,
    bcd_uvc: u16,
    vs_iface: u8,
    name: String,
    formats: Vec<UvcFormat>,
    alts: Vec<UvcAlt>,
    st: SpinLock<UvcState>,
    wq: WaitQueue,
    disconnected: AtomicBool,
}

static UVC_DEVS: SpinLock<Vec<Arc<UvcDevice>>> = SpinLock::new(Vec::new());
static PROBED_UVC_SLOTS: SpinLock<Vec<u8>> = SpinLock::new(Vec::new());
static CHRDEV_REGISTERED: AtomicBool = AtomicBool::new(false);

fn ep_to_dci(ep_addr: u8) -> u8 {
    let num = ep_addr & 0x0f;
    let dir_in = (ep_addr >> 7) & 1;
    num * 2 + dir_in
}

impl UvcDevice {
    fn current_fmt_frame(&self, st: &UvcState) -> (&UvcFormat, &UvcFrame) {
        let fmt = &self.formats[st.fmt_idx.min(self.formats.len() - 1)];
        let frm = &fmt.frames[st.frame_idx.min(fmt.frames.len() - 1)];
        (fmt, frm)
    }

    fn sizeimage(fmt: &UvcFormat, frm: &UvcFrame) -> u32 {
        let raw = (frm.width as u32) * (frm.height as u32) * (fmt.bpp.max(16) as u32) / 8;
        let cand = if fmt.compressed {
            frm.max_frame_size.max(raw / 2).max(256 * 1024)
        } else {
            frm.max_frame_size.max(raw)
        };
        cand.clamp(64 * 1024, 8 * 1024 * 1024)
    }

    fn bytesperline(fmt: &UvcFormat, frm: &UvcFrame) -> u32 {
        if fmt.compressed { 0 } else { (frm.width as u32) * (fmt.bpp.max(16) as u32) / 8 }
    }

    fn match_format(&self, req_fourcc: u32, req_w: u32, req_h: u32) -> (usize, usize) {
        let fi = self.formats.iter().position(|f| f.fourcc == req_fourcc).unwrap_or(0);
        let fmt = &self.formats[fi];
        let mut best_idx = 0usize;
        let mut best_dist = u64::MAX;
        for (i, fr) in fmt.frames.iter().enumerate() {
            let dw = (fr.width as i64 - req_w as i64).unsigned_abs();
            let dh = (fr.height as i64 - req_h as i64).unsigned_abs();
            let dist = dw * dw + dh * dh;
            if dist < best_dist {
                best_dist = dist;
                best_idx = i;
            }
        }
        (fi, best_idx)
    }

    fn uvc_probe_commit(&self, fmt_idx: u8, frame_idx: u8, interval: u32) -> KResult<u32> {
        let probe_len: usize = if self.bcd_uvc >= 0x0150 {
            48
        } else if self.bcd_uvc >= 0x0110 {
            34
        } else {
            26
        };
        let mut ctrl = vec![0u8; probe_len];
        ctrl[0..2].copy_from_slice(&1u16.to_le_bytes()); // bmHint: dwFrameInterval
        ctrl[2] = fmt_idx;
        ctrl[3] = frame_idx;
        ctrl[4..8].copy_from_slice(&interval.to_le_bytes());

        // 1) SET_CUR VS_PROBE_CONTROL (0x01)
        let set_probe = [0x21, 0x01, 0x00, 0x01, self.vs_iface, 0x00, probe_len as u8, 0x00];
        if self.xhci.control_xfer(self.slot, set_probe, false, &mut ctrl).is_err() {
            // Some UVC 1.1 cameras accept 26-byte probe if 34 fails
            if probe_len != 26 {
                let mut ctrl26 = ctrl[..26].to_vec();
                let sp26 = [0x21, 0x01, 0x00, 0x01, self.vs_iface, 0x00, 26, 0x00];
                self.xhci.control_xfer(self.slot, sp26, false, &mut ctrl26).map_err(|_| EIO)?;
                let gp26 = [0xA1, 0x81, 0x00, 0x01, self.vs_iface, 0x00, 26, 0x00];
                self.xhci.control_xfer(self.slot, gp26, true, &mut ctrl26).map_err(|_| EIO)?;
                let sc26 = [0x21, 0x01, 0x00, 0x02, self.vs_iface, 0x00, 26, 0x00];
                self.xhci.control_xfer(self.slot, sc26, false, &mut ctrl26).map_err(|_| EIO)?;
                return Ok(u32::from_le_bytes([ctrl26[22], ctrl26[23], ctrl26[24], ctrl26[25]]));
            }
            return Err(EIO);
        }

        // 2) GET_CUR VS_PROBE_CONTROL (0x01)
        let get_probe = [0xA1, 0x81, 0x00, 0x01, self.vs_iface, 0x00, probe_len as u8, 0x00];
        self.xhci.control_xfer(self.slot, get_probe, true, &mut ctrl).map_err(|_| EIO)?;

        // 3) SET_CUR VS_COMMIT_CONTROL (0x02)
        let set_commit = [0x21, 0x01, 0x00, 0x02, self.vs_iface, 0x00, probe_len as u8, 0x00];
        self.xhci.control_xfer(self.slot, set_commit, false, &mut ctrl).map_err(|_| EIO)?;

        let max_payload = u32::from_le_bytes([ctrl[22], ctrl[23], ctrl[24], ctrl[25]]);
        Ok(max_payload)
    }

    fn start_streaming(&self) -> KResult<()> {
        if self.disconnected.load(Ordering::Acquire) { return Err(ENODEV) }
        let (fmt_u_idx, frm_u_idx, interval) = {
            let st = self.st.lock();
            if st.streaming { return Ok(()) }
            let (fmt, frm) = self.current_fmt_frame(&st);
            (fmt.format_idx, frm.frame_idx, st.interval_100ns)
        };

        // Reset alt setting to 0 before probe/commit
        let _ = usb::set_interface(&self.xhci, self.slot, self.vs_iface, 0);
        let max_payload = self.uvc_probe_commit(fmt_u_idx, frm_u_idx, interval)?;

        // Choose smallest alt setting whose max_esit >= max_payload (fallback to largest alt)
        let alt = self.alts.iter()
            .filter(|a| a.max_esit >= max_payload)
            .min_by_key(|a| a.max_esit)
            .or_else(|| self.alts.iter().max_by_key(|a| a.max_esit))
            .copied()
            .ok_or(EIO)?;

        if usb::set_interface(&self.xhci, self.slot, self.vs_iface, alt.alt).is_err() {
            return Err(EIO);
        }

        let dci = ep_to_dci(alt.ep_addr);
        if !self.xhci.configure_endpoint(
            self.slot,
            dci,
            EP_ISOCH_IN,
            alt.raw_max_pkt,
            alt.interval,
            self.speed,
        ) {
            let _ = usb::set_interface(&self.xhci, self.slot, self.vs_iface, 0);
            return Err(EIO);
        }

        let pool = IsochPool::alloc(ISOCH_SLOTS).ok_or(ENOMEM)?;
        let req_len = (alt.max_esit as usize).clamp(64, 4096);
        let pkt_size = alt.pkt_size();

        {
            let mut st = self.st.lock();
            st.streaming = true;
            st.dci = dci;
            st.pkt_size = pkt_size;
            st.max_esit = req_len;
            st.active_buf = None;
            st.active_len = 0;
            st.cur_fid = None;
            st.cur_eof = false;
            st.cur_err = false;
            st.inflight.clear();
            self.xhci.register_async_cb(self.slot, dci, uvc_irq_cb);
            for slot_idx in 0..ISOCH_SLOTS {
                let pa = pool.pa(slot_idx);
                if let Some(trb_pa) = self.xhci.submit_isoch(
                    self.slot,
                    dci,
                    pa,
                    req_len as u32,
                    pkt_size,
                    true,
                    true,
                    false,
                ) {
                    st.inflight.push_back(IsochInFlight { trb_pa, slot_idx, req_len });
                }
            }
            st.isoch_pool = Some(pool);
        }
        self.xhci.ring_doorbell(self.slot, dci);
        Ok(())
    }

    fn stop_streaming(&self) {
        let dci = {
            let mut st = self.st.lock();
            if !st.streaming { return }
            st.streaming = false;
            st.inflight.clear();
            st.isoch_pool = None;
            st.active_buf = None;
            st.active_len = 0;
            st.cur_fid = None;
            st.cur_eof = false;
            st.cur_err = false;
            st.queued.clear();
            st.done.clear();
            for b in &mut st.buffers {
                b.flags &= !(V4L2_BUF_FLAG_QUEUED | V4L2_BUF_FLAG_DONE);
                b.bytesused = 0;
            }
            let d = st.dci;
            st.dci = 0;
            d
        };
        if !self.disconnected.load(Ordering::Acquire) {
            if dci != 0 {
                self.xhci.unregister_async_cb(self.slot, dci);
                let _ = self.xhci.stop_endpoint(self.slot, dci);
            }
            let _ = usb::set_interface(&self.xhci, self.slot, self.vs_iface, 0);
        }
        self.wq.wake_all();
    }

    fn finish_active_frame(
        st: &mut UvcState,
        is_mjpeg: bool,
        wake: &mut bool,
    ) {
        let Some(bidx) = st.active_buf.take() else { return };
        let len = st.active_len;
        let err = st.cur_err;
        st.active_len = 0;
        st.cur_err = false;

        let mut valid = !err && len > 0;
        if valid && is_mjpeg {
            if let Some(buf) = st.buffers.get(bidx) {
                let mut hdr = [0u8; 2];
                buf.pages.read_prefix(&mut hdr);
                if hdr != [0xFF, 0xD8] || !buf.pages.has_jpeg_eoi(len) {
                    valid = false; // Drop partial/truncated MJPEG frame without SOI+EOI
                }
            }
        }

        if valid {
            if let Some(buf) = st.buffers.get_mut(bidx) {
                buf.bytesused = len as u32;
                buf.flags = (buf.flags & !V4L2_BUF_FLAG_QUEUED) | V4L2_BUF_FLAG_DONE;
                buf.sequence = st.sequence;
                buf.timestamp_ns = time::now();
                st.sequence = st.sequence.wrapping_add(1);
                st.done.push_back(bidx);
                *wake = true;
            }
        } else {
            // Re-queue the buffer internally for the next clean frame
            st.queued.push_front(bidx);
        }
    }

    fn on_xfer(&self, trb_pa: u64, cc: u8, residual: u32) {
        let mut wake = false;
        let mut need_db = false;
        let dci_to_ring: u8;
        {
            let mut st = self.st.lock();
            if !st.streaming || self.disconnected.load(Ordering::Acquire) {
                return;
            }
            dci_to_ring = st.dci;
            if trb_pa == 0 {
                if !st.inflight.is_empty() {
                    need_db = true;
                }
            } else if let Some(pos) = st.inflight.iter().position(|e| e.trb_pa == trb_pa) {
                let is_mjpeg = self.formats[st.fmt_idx.min(self.formats.len() - 1)].fourcc == V4L2_PIX_FMT_MJPEG;
                let pkt_size = st.pkt_size;
                let req_len = st.max_esit;
                let mut resubmit: Vec<usize> = Vec::with_capacity(pos + 1);

                for idx_in_batch in 0..=pos {
                    let Some(done) = st.inflight.pop_front() else { break };
                    let is_last = idx_in_batch == pos;
                    if is_last && !(cc == CC_SUCCESS || cc == CC_SHORT_PKT) {
                        st.cur_err = true;
                    } else if is_last {
                        let got = done.req_len.saturating_sub(residual as usize);
                        if got >= 2 {
                            // Copy packet header & payload from DMA page (avoid holding borrow on st.isoch_pool)
                            let pfn = st.isoch_pool.as_ref().map(|p| p.pfns[done.slot_idx]);
                            if let Some(pfn) = pfn {
                                let pkt = unsafe {
                                    core::slice::from_raw_parts(p2v((pfn as u64) << 12) as *const u8, got.min(4096))
                                };
                                let hlen = pkt[0] as usize;
                                let hinfo = pkt[1];
                                if hlen >= 2 && hlen <= pkt.len() {
                                    let fid = hinfo & 0x01;
                                    let eof = (hinfo & 0x02) != 0;
                                    let err = (hinfo & 0x40) != 0;
                                    let payload = &pkt[hlen..];

                                    // FID toggle finishes any previously active frame and starts a new frame
                                    if let Some(prev_fid) = st.cur_fid {
                                        if prev_fid != fid {
                                            if st.active_buf.is_some() {
                                                Self::finish_active_frame(&mut st, is_mjpeg, &mut wake);
                                            }
                                            st.cur_fid = Some(fid);
                                            st.cur_eof = false;
                                            st.cur_err = false;
                                        }
                                    } else {
                                        st.cur_fid = Some(fid);
                                        st.cur_eof = false;
                                    }

                                    if err {
                                        st.cur_err = true;
                                    }

                                    // Ignore any trailing packets after EOF until FID toggles
                                    if !st.cur_eof {
                                        if !st.cur_err && !payload.is_empty() {
                                            if st.active_buf.is_none() {
                                                if let Some(bidx) = st.queued.pop_front() {
                                                    st.active_buf = Some(bidx);
                                                    st.active_len = 0;
                                                }
                                            }
                                            if let Some(bidx) = st.active_buf {
                                                let off = st.active_len;
                                                if let Some(buf) = st.buffers.get(bidx) {
                                                    let w = buf.pages.write_at(off, payload);
                                                    st.active_len += w;
                                                }
                                            }
                                        }

                                        if eof {
                                            st.cur_eof = true;
                                            if st.active_buf.is_some() {
                                                Self::finish_active_frame(&mut st, is_mjpeg, &mut wake);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    resubmit.push(done.slot_idx);
                }

                // Re-arm all completed DMA pages
                for slot_idx in resubmit {
                    let Some(pa) = st.isoch_pool.as_ref().map(|p| p.pa(slot_idx)) else { break };
                    if let Some(new_trb) = self.xhci.submit_isoch(
                        self.slot,
                        dci_to_ring,
                        pa,
                        req_len as u32,
                        pkt_size,
                        true,
                        true,
                        false,
                    ) {
                        st.inflight.push_back(IsochInFlight { trb_pa: new_trb, slot_idx, req_len });
                        need_db = true;
                    }
                }
            }
        }
        if need_db && dci_to_ring != 0 {
            self.xhci.ring_doorbell(self.slot, dci_to_ring);
        }
        if wake {
            self.wq.wake_all();
        }
    }
}

fn uvc_irq_cb(slot: u8, dci: u8, trb_pa: u64, cc: u8, residual: u32) {
    let target = {
        let g = UVC_DEVS.lock();
        g.iter().find(|d| d.slot == slot && d.alts.iter().any(|a| ep_to_dci(a.ep_addr) == dci)).cloned()
    };
    if let Some(dev) = target {
        dev.on_xfer(trb_pa, cc, residual);
    }
}

// ---------------- V4L2 File & Mmap Inode ----------------

struct V4l2BufMap {
    base_page: u64,
    pages: Arc<FramePages>,
    ino: u64,
    rdev: u64,
}

impl Inode for V4l2BufMap {
    fn stat(&self) -> Stat {
        Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn get_page(&self, idx: u64) -> KResult<usize> {
        let rel = idx.checked_sub(self.base_page).ok_or(EFAULT)?;
        self.pages.get_page(rel)
    }
    fn as_any(&self) -> &dyn Any { self }
}

struct UvcFile {
    dev: Arc<UvcDevice>,
    ino: u64,
    rdev: u64,
}

fn put_cstr(dst: &mut [u8], s: &str) {
    dst.fill(0);
    let b = s.as_bytes();
    let n = b.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&b[..n]);
}

fn write_v4l2_buf(out: &mut [u8; 88], b: &V4l2Buffer) {
    out.fill(0);
    out[0..4].copy_from_slice(&b.index.to_le_bytes());
    out[4..8].copy_from_slice(&V4L2_BUF_TYPE_VIDEO_CAPTURE.to_le_bytes());
    out[8..12].copy_from_slice(&b.bytesused.to_le_bytes());
    let flags = b.flags | V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC;
    out[12..16].copy_from_slice(&flags.to_le_bytes());
    out[16..20].copy_from_slice(&V4L2_FIELD_NONE.to_le_bytes());
    // timestamp (struct timeval at offset 24: tv_sec i64, tv_usec i64)
    let sec = (b.timestamp_ns / 1_000_000_000) as i64;
    let usec = ((b.timestamp_ns % 1_000_000_000) / 1000) as i64;
    out[24..32].copy_from_slice(&sec.to_le_bytes());
    out[32..40].copy_from_slice(&usec.to_le_bytes());
    out[56..60].copy_from_slice(&b.sequence.to_le_bytes());
    out[60..64].copy_from_slice(&V4L2_MEMORY_MMAP.to_le_bytes());
    out[64..68].copy_from_slice(&(b.mmap_offset as u32).to_le_bytes());
    out[72..76].copy_from_slice(&(b.pages.size as u32).to_le_bytes());
}

fn write_pix_format(out: &mut [u8; 208], fmt: &UvcFormat, frm: &UvcFrame) {
    out.fill(0);
    out[0..4].copy_from_slice(&V4L2_BUF_TYPE_VIDEO_CAPTURE.to_le_bytes());
    // fmt.pix starts at offset 8 on x86_64
    let p = &mut out[8..56];
    p[0..4].copy_from_slice(&(frm.width as u32).to_le_bytes());
    p[4..8].copy_from_slice(&(frm.height as u32).to_le_bytes());
    p[8..12].copy_from_slice(&fmt.fourcc.to_le_bytes());
    p[12..16].copy_from_slice(&V4L2_FIELD_NONE.to_le_bytes());
    p[16..20].copy_from_slice(&UvcDevice::bytesperline(fmt, frm).to_le_bytes());
    p[20..24].copy_from_slice(&UvcDevice::sizeimage(fmt, frm).to_le_bytes());
    p[24..28].copy_from_slice(&V4L2_COLORSPACE_SRGB.to_le_bytes());
}

impl Inode for UvcFile {
    fn stat(&self) -> Stat {
        Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }

    fn on_close(&self, _flags: u32) {
        self.dev.stop_streaming();
    }

    fn poll(&self, _f: &File) -> u32 {
        if self.dev.disconnected.load(Ordering::Acquire) { return POLLERR }
        let st = self.dev.st.lock();
        if !st.done.is_empty() { POLLIN | POLLRDNORM } else { 0 }
    }

    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.dev.wq) }

    fn mmap_object(&self, off: u64, len: u64, _prot: u32) -> Option<KResult<Arc<dyn Inode>>> {
        let mut st = self.dev.st.lock();
        for b in &mut st.buffers {
            if b.mmap_offset == off && len <= b.pages.size as u64 {
                b.flags |= V4L2_BUF_FLAG_MAPPED;
                return Some(Ok(Arc::new(V4l2BufMap {
                    base_page: off >> 12,
                    pages: b.pages.clone(),
                    ino: self.ino,
                    rdev: self.rdev,
                })));
            }
        }
        Some(Err(EINVAL))
    }

    fn ioctl(&self, f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if self.dev.disconnected.load(Ordering::Acquire) { return Err(ENODEV) }
        match cmd {
            VIDIOC_QUERYCAP => {
                let mut cap = [0u8; 104];
                put_cstr(&mut cap[0..16], "uvcvideo");
                put_cstr(&mut cap[16..48], &self.dev.name);
                put_cstr(&mut cap[48..80], &format!("usb-xhci-slot{}", self.dev.slot));
                let ver: u32 = (6 << 16) | (12 << 8);
                cap[80..84].copy_from_slice(&ver.to_le_bytes());
                let caps = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING | V4L2_CAP_DEVICE_CAPS;
                let dev_caps = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING;
                cap[84..88].copy_from_slice(&caps.to_le_bytes());
                cap[88..92].copy_from_slice(&dev_caps.to_le_bytes());
                uaccess::copy_to_user(arg, &cap)?;
                Ok(0)
            }
            VIDIOC_ENUM_FMT => {
                let mut desc = [0u8; 64];
                uaccess::copy_from_user(&mut desc, arg)?;
                let idx = u32::from_le_bytes(desc[0..4].try_into().unwrap()) as usize;
                let typ = u32::from_le_bytes(desc[4..8].try_into().unwrap());
                if typ != V4L2_BUF_TYPE_VIDEO_CAPTURE { return Err(EINVAL) }
                let fmt = self.dev.formats.get(idx).ok_or(EINVAL)?;
                let flags = if fmt.compressed { V4L2_FMT_FLAG_COMPRESSED } else { 0 };
                desc[8..12].copy_from_slice(&flags.to_le_bytes());
                put_cstr(&mut desc[12..44], fmt.name);
                desc[44..48].copy_from_slice(&fmt.fourcc.to_le_bytes());
                uaccess::copy_to_user(arg, &desc)?;
                Ok(0)
            }
            VIDIOC_ENUM_FRAMESIZES => {
                let mut fs = [0u8; 44];
                uaccess::copy_from_user(&mut fs, arg)?;
                let idx = u32::from_le_bytes(fs[0..4].try_into().unwrap()) as usize;
                let pixfmt = u32::from_le_bytes(fs[4..8].try_into().unwrap());
                let fmt = self.dev.formats.iter().find(|f| f.fourcc == pixfmt).ok_or(EINVAL)?;
                let frm = fmt.frames.get(idx).ok_or(EINVAL)?;
                fs[8..12].copy_from_slice(&V4L2_FRMSIZE_TYPE_DISCRETE.to_le_bytes());
                fs[12..16].copy_from_slice(&(frm.width as u32).to_le_bytes());
                fs[16..20].copy_from_slice(&(frm.height as u32).to_le_bytes());
                uaccess::copy_to_user(arg, &fs)?;
                Ok(0)
            }
            VIDIOC_ENUM_FRAMEINTERVALS => {
                let mut fi = [0u8; 52];
                uaccess::copy_from_user(&mut fi, arg)?;
                let idx = u32::from_le_bytes(fi[0..4].try_into().unwrap()) as usize;
                let pixfmt = u32::from_le_bytes(fi[4..8].try_into().unwrap());
                let w = u32::from_le_bytes(fi[8..12].try_into().unwrap()) as u16;
                let h = u32::from_le_bytes(fi[12..16].try_into().unwrap()) as u16;
                let fmt = self.dev.formats.iter().find(|f| f.fourcc == pixfmt).ok_or(EINVAL)?;
                let frm = fmt.frames.iter().find(|fr| fr.width == w && fr.height == h).ok_or(EINVAL)?;
                let ival = *frm.intervals.get(idx).ok_or(EINVAL)?;
                fi[16..20].copy_from_slice(&V4L2_FRMIVAL_TYPE_DISCRETE.to_le_bytes());
                // Convert 100 ns units -> numerator / 10_000_000 (simplified nicely for 30/60/15/10 fps)
                let (num, den) = interval_to_fract(ival);
                fi[20..24].copy_from_slice(&num.to_le_bytes());
                fi[24..28].copy_from_slice(&den.to_le_bytes());
                uaccess::copy_to_user(arg, &fi)?;
                Ok(0)
            }
            VIDIOC_G_FMT => {
                let mut raw = [0u8; 208];
                uaccess::copy_from_user(&mut raw, arg)?;
                let typ = u32::from_le_bytes(raw[0..4].try_into().unwrap());
                if typ != V4L2_BUF_TYPE_VIDEO_CAPTURE { return Err(EINVAL) }
                let st = self.dev.st.lock();
                let (fmt, frm) = self.dev.current_fmt_frame(&st);
                write_pix_format(&mut raw, fmt, frm);
                drop(st);
                uaccess::copy_to_user(arg, &raw)?;
                Ok(0)
            }
            VIDIOC_TRY_FMT | VIDIOC_S_FMT => {
                let mut raw = [0u8; 208];
                uaccess::copy_from_user(&mut raw, arg)?;
                let typ = u32::from_le_bytes(raw[0..4].try_into().unwrap());
                if typ != V4L2_BUF_TYPE_VIDEO_CAPTURE { return Err(EINVAL) }
                let req_w = u32::from_le_bytes(raw[8..12].try_into().unwrap());
                let req_h = u32::from_le_bytes(raw[12..16].try_into().unwrap());
                let req_fcc = u32::from_le_bytes(raw[16..20].try_into().unwrap());
                let (fi, fri) = self.dev.match_format(req_fcc, req_w, req_h);
                if cmd == VIDIOC_S_FMT {
                    let mut st = self.dev.st.lock();
                    if st.streaming { return Err(EBUSY) }
                    st.fmt_idx = fi;
                    st.frame_idx = fri;
                    st.interval_100ns = self.dev.formats[fi].frames[fri].default_interval;
                }
                let fmt = &self.dev.formats[fi];
                let frm = &fmt.frames[fri];
                write_pix_format(&mut raw, fmt, frm);
                uaccess::copy_to_user(arg, &raw)?;
                Ok(0)
            }
            VIDIOC_G_PARM | VIDIOC_S_PARM => {
                let mut sp = [0u8; 204];
                uaccess::copy_from_user(&mut sp, arg)?;
                let typ = u32::from_le_bytes(sp[0..4].try_into().unwrap());
                if typ != V4L2_BUF_TYPE_VIDEO_CAPTURE { return Err(EINVAL) }
                let mut st = self.dev.st.lock();
                if cmd == VIDIOC_S_PARM {
                    let num = u32::from_le_bytes(sp[12..16].try_into().unwrap());
                    let den = u32::from_le_bytes(sp[16..20].try_into().unwrap());
                    if num > 0 && den > 0 {
                        let req_ival = ((num as u64) * 10_000_000 / (den as u64)) as u32;
                        let (_, frm) = self.dev.current_fmt_frame(&st);
                        if let Some(&best) = frm.intervals.iter().min_by_key(|&&iv| (iv as i64 - req_ival as i64).abs()) {
                            st.interval_100ns = best;
                        }
                    }
                }
                let (num, den) = interval_to_fract(st.interval_100ns);
                drop(st);
                sp[4..8].copy_from_slice(&V4L2_CAP_TIMEPERFRAME.to_le_bytes()); // capability
                sp[12..16].copy_from_slice(&num.to_le_bytes());
                sp[16..20].copy_from_slice(&den.to_le_bytes());
                sp[24..28].copy_from_slice(&4u32.to_le_bytes()); // readbuffers
                uaccess::copy_to_user(arg, &sp)?;
                Ok(0)
            }
            VIDIOC_REQBUFS => {
                let mut rb = [0u8; 20];
                uaccess::copy_from_user(&mut rb, arg)?;
                let count = u32::from_le_bytes(rb[0..4].try_into().unwrap());
                let typ = u32::from_le_bytes(rb[4..8].try_into().unwrap());
                let mem = u32::from_le_bytes(rb[8..12].try_into().unwrap());
                if typ != V4L2_BUF_TYPE_VIDEO_CAPTURE || mem != V4L2_MEMORY_MMAP { return Err(EINVAL) }
                let mut st = self.dev.st.lock();
                if st.streaming { return Err(EBUSY) }
                st.buffers.clear();
                st.queued.clear();
                st.done.clear();
                st.active_buf = None;
                let actual = if count == 0 { 0 } else { (count as usize).clamp(2, MAX_V4L2_BUFS) };
                if actual > 0 {
                    let (fmt, frm) = self.dev.current_fmt_frame(&st);
                    let bsz = (UvcDevice::sizeimage(fmt, frm) as usize).next_multiple_of(4096);
                    for i in 0..actual {
                        let pages = FramePages::alloc(bsz).ok_or(ENOMEM)?;
                        let mmap_offset = (i as u64) * (bsz as u64);
                        st.buffers.push(V4l2Buffer {
                            index: i as u32,
                            pages,
                            mmap_offset,
                            bytesused: 0,
                            flags: 0,
                            sequence: 0,
                            timestamp_ns: 0,
                        });
                    }
                }
                rb[0..4].copy_from_slice(&(actual as u32).to_le_bytes());
                drop(st);
                uaccess::copy_to_user(arg, &rb)?;
                Ok(0)
            }
            VIDIOC_QUERYBUF => {
                let mut raw = [0u8; 88];
                uaccess::copy_from_user(&mut raw, arg)?;
                let idx = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
                let st = self.dev.st.lock();
                let b = st.buffers.get(idx).ok_or(EINVAL)?;
                write_v4l2_buf(&mut raw, b);
                drop(st);
                uaccess::copy_to_user(arg, &raw)?;
                Ok(0)
            }
            VIDIOC_QBUF => {
                let mut raw = [0u8; 88];
                uaccess::copy_from_user(&mut raw, arg)?;
                let idx = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
                let mut st = self.dev.st.lock();
                let b = st.buffers.get_mut(idx).ok_or(EINVAL)?;
                if (b.flags & V4L2_BUF_FLAG_QUEUED) != 0 { return Err(EINVAL) }
                b.flags = (b.flags & !V4L2_BUF_FLAG_DONE) | V4L2_BUF_FLAG_QUEUED;
                b.bytesused = 0;
                write_v4l2_buf(&mut raw, b);
                st.queued.push_back(idx);
                drop(st);
                uaccess::copy_to_user(arg, &raw)?;
                Ok(0)
            }
            VIDIOC_DQBUF => {
                let mut raw = [0u8; 88];
                uaccess::copy_from_user(&mut raw, arg)?;
                let nonblock = (f.flags() & O_NONBLOCK) != 0;
                let bidx = loop {
                    if self.dev.disconnected.load(Ordering::Acquire) { return Err(ENODEV) }
                    {
                        let mut st = self.dev.st.lock();
                        if !st.streaming { return Err(EINVAL) }
                        if let Some(i) = st.done.pop_front() {
                            break i;
                        }
                    }
                    if nonblock { return Err(EAGAIN) }
                    let dl = time::now() + 5_000_000_000; // 5 s safety timeout
                    let res = wait_until(&[&self.dev.wq], Some(dl), || {
                        if self.dev.disconnected.load(Ordering::Acquire) { return Some(Err(ENODEV)) }
                        let mut st = self.dev.st.lock();
                        if !st.streaming { return Some(Err(EINVAL)) }
                        st.done.pop_front().map(Ok)
                    });
                    match res {
                        Ok(Ok(i)) => break i,
                        Ok(Err(e)) => return Err(e),
                        Err(ETIMEDOUT) => return Err(EAGAIN),
                        Err(e) => return Err(e),
                    }
                };
                {
                    let mut st = self.dev.st.lock();
                    let b = st.buffers.get_mut(bidx).ok_or(EINVAL)?;
                    b.flags &= !(V4L2_BUF_FLAG_QUEUED | V4L2_BUF_FLAG_DONE);
                    write_v4l2_buf(&mut raw, b);
                }
                uaccess::copy_to_user(arg, &raw)?;
                Ok(0)
            }
            VIDIOC_STREAMON => {
                let mut typ = [0u8; 4];
                uaccess::copy_from_user(&mut typ, arg)?;
                if u32::from_le_bytes(typ) != V4L2_BUF_TYPE_VIDEO_CAPTURE { return Err(EINVAL) }
                self.dev.start_streaming()?;
                Ok(0)
            }
            VIDIOC_STREAMOFF => {
                let mut typ = [0u8; 4];
                uaccess::copy_from_user(&mut typ, arg)?;
                if u32::from_le_bytes(typ) != V4L2_BUF_TYPE_VIDEO_CAPTURE { return Err(EINVAL) }
                self.dev.stop_streaming();
                Ok(0)
            }
            VIDIOC_ENUMINPUT => {
                let mut inp = [0u8; 80];
                uaccess::copy_from_user(&mut inp, arg)?;
                let idx = u32::from_le_bytes(inp[0..4].try_into().unwrap());
                if idx != 0 { return Err(EINVAL) }
                put_cstr(&mut inp[4..36], "Camera 1");
                inp[36..40].copy_from_slice(&V4L2_INPUT_TYPE_CAMERA.to_le_bytes());
                uaccess::copy_to_user(arg, &inp)?;
                Ok(0)
            }
            VIDIOC_G_INPUT => {
                uaccess::copy_to_user(arg, &0u32.to_le_bytes())?;
                Ok(0)
            }
            VIDIOC_S_INPUT => {
                let mut idx = [0u8; 4];
                uaccess::copy_from_user(&mut idx, arg)?;
                if u32::from_le_bytes(idx) != 0 { return Err(EINVAL) }
                Ok(0)
            }
            VIDIOC_QUERYCTRL => Err(EINVAL),
            _ => Err(ENOTTY),
        }
    }

    fn as_any(&self) -> &dyn Any { self }
}

fn interval_to_fract(ival_100ns: u32) -> (u32, u32) {
    let iv = ival_100ns.max(1);
    match iv {
        166_666 | 166_667 => (1, 60),
        333_333 | 333_334 => (1, 30),
        400_000 => (1, 25),
        500_000 => (1, 20),
        666_666 | 666_667 => (1, 15),
        1_000_000 => (1, 10),
        2_000_000 => (1, 5),
        _ => (iv, 10_000_000),
    }
}

fn open_v4l2(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let minor = (rdev & 0xff) as u32;
    let dev = UVC_DEVS.lock().iter().find(|d| d.minor == minor).cloned().ok_or(ENODEV)?;
    Ok(Arc::new(UvcFile { dev, ino: fs::alloc_ino(), rdev }))
}

fn register_sysfs_video(minor: u32, name: &str) {
    let vname = format!("video{}", minor);
    let real_dir = crate::sysfs::mkdirs(&format!("devices/virtual/video4linux/{}", vname));
    crate::sysfs::put_file(&real_dir, b"name", format!("{}\n", name).as_bytes());
    crate::sysfs::put_file(&real_dir, b"index", b"0\n");
    crate::sysfs::put_file(&real_dir, b"dev", format!("{}:{}\n", V4L2_MAJOR, minor).as_bytes());
    let _ = real_dir.unlink(b"subsystem", false);
    let _ = real_dir.symlink(b"subsystem", b"../../../../class/video4linux");
    let class_dir = crate::sysfs::mkdirs("class/video4linux");
    let link_target = format!("../../devices/virtual/video4linux/{}", vname);
    let _ = class_dir.unlink(vname.as_bytes(), false);
    let _ = class_dir.symlink(vname.as_bytes(), link_target.as_bytes());
    // Also expose /sys/dev/char/81:<minor> for libudev
    let char_dir = crate::sysfs::mkdirs("dev/char");
    let char_name = format!("{}:{}", V4L2_MAJOR, minor);
    let char_target = format!("../../devices/virtual/video4linux/{}", vname);
    let _ = char_dir.unlink(char_name.as_bytes(), false);
    let _ = char_dir.symlink(char_name.as_bytes(), char_target.as_bytes());
    let major_s = format!("{}", V4L2_MAJOR);
    let minor_s = format!("{}", minor);
    crate::sysfs::put_uevent(
        &real_dir,
        &format!("/devices/virtual/video4linux/{}", vname),
        "video4linux",
        &[("MAJOR", major_s.as_str()), ("MINOR", minor_s.as_str()), ("DEVNAME", vname.as_str())],
    );
}

// ---------------- UVC Descriptor Parser & Probe ----------------

pub fn probe_device(dev: &UsbDeviceInfo) {
    {
        let mut probed = PROBED_UVC_SLOTS.lock();
        if probed.contains(&dev.slot) { return }
        let mut has_vc = false;
        let cfg = &dev.config_desc;
        let mut pos = 0usize;
        while pos + 2 <= cfg.len() {
            let dlen = cfg[pos] as usize;
            let dtype = cfg[pos + 1];
            if dlen < 2 || pos + dlen > cfg.len() { break }
            if dtype == 4 && dlen >= 9 && cfg[pos + 5] == 0x0e && cfg[pos + 6] == 0x01 {
                has_vc = true;
                break;
            }
            pos += dlen;
        }
        if !has_vc { return }
        probed.push(dev.slot);
    }

    let cfg = &dev.config_desc;
    let mut bcd_uvc: u16 = 0x0100;
    let mut vs_iface: Option<u8> = None;
    let mut formats: Vec<UvcFormat> = Vec::new();
    let mut alts: Vec<UvcAlt> = Vec::new();

    let mut cur_cls: u8 = 0;
    let mut cur_sub: u8 = 0;
    let mut cur_ifnum: u8 = 0;
    let mut cur_alt: u8 = 0;

    let mut pos = 0usize;
    while pos + 2 <= cfg.len() {
        let dlen = cfg[pos] as usize;
        let dtype = cfg[pos + 1];
        if dlen < 2 || pos + dlen > cfg.len() { break }
        let d = &cfg[pos..pos + dlen];

        match dtype {
            4 if dlen >= 9 => {
                cur_ifnum = d[2];
                cur_alt = d[3];
                cur_cls = d[5];
                cur_sub = d[6];
                if cur_cls == 0x0e && cur_sub == 0x02 && vs_iface.is_none() {
                    vs_iface = Some(cur_ifnum);
                }
            }
            0x24 if cur_cls == 0x0e && cur_sub == 0x01 && dlen >= 5 => {
                if d[2] == 0x01 {
                    bcd_uvc = u16::from_le_bytes([d[3], d[4]]);
                }
            }
            0x24 if cur_cls == 0x0e && cur_sub == 0x02 && vs_iface == Some(cur_ifnum) && dlen >= 4 => {
                let sub = d[2];
                match sub {
                    0x06 if dlen >= 11 => {
                        // VS_FORMAT_MJPEG
                        formats.push(UvcFormat {
                            format_idx: d[3],
                            fourcc: V4L2_PIX_FMT_MJPEG,
                            compressed: true,
                            bpp: 16,
                            name: "Motion-JPEG",
                            frames: Vec::new(),
                        });
                    }
                    0x04 if dlen >= 22 => {
                        // VS_FORMAT_UNCOMPRESSED
                        let tag = &d[5..9];
                        let (fourcc, name) = if tag == b"YUY2" || tag == b"YUYV" {
                            (V4L2_PIX_FMT_YUYV, "YUYV 4:2:2")
                        } else if tag == b"NV12" {
                            (V4L2_PIX_FMT_NV12, "Y/UV 4:2:0")
                        } else {
                            (V4L2_PIX_FMT_YUYV, "YUYV 4:2:2")
                        };
                        formats.push(UvcFormat {
                            format_idx: d[3],
                            fourcc,
                            compressed: false,
                            bpp: d[21],
                            name,
                            frames: Vec::new(),
                        });
                    }
                    0x05 | 0x07 if dlen >= 26 => {
                        // VS_FRAME_UNCOMPRESSED / VS_FRAME_MJPEG
                        if let Some(cur_fmt) = formats.last_mut() {
                            let frame_idx = d[3];
                            let width = u16::from_le_bytes([d[5], d[6]]);
                            let height = u16::from_le_bytes([d[7], d[8]]);
                            let max_frame_size = u32::from_le_bytes([d[17], d[18], d[19], d[20]]);
                            let default_interval = u32::from_le_bytes([d[21], d[22], d[23], d[24]]).max(166_666);
                            let nival = d[25];
                            let mut intervals = Vec::new();
                            if nival > 0 {
                                for i in 0..nival as usize {
                                    let o = 26 + i * 4;
                                    if o + 4 <= dlen {
                                        let iv = u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
                                        if iv > 0 && !intervals.contains(&iv) { intervals.push(iv); }
                                    }
                                }
                            }
                            if intervals.is_empty() { intervals.push(default_interval); }
                            cur_fmt.frames.push(UvcFrame {
                                frame_idx,
                                width,
                                height,
                                max_frame_size,
                                default_interval,
                                intervals,
                            });
                        }
                    }
                    _ => {}
                }
            }
            5 if cur_cls == 0x0e && cur_sub == 0x02 && vs_iface == Some(cur_ifnum) && cur_alt > 0 && dlen >= 7 => {
                let ep_addr = d[2];
                let attrs = d[3] & 0x03;
                if attrs == 1 && (ep_addr & 0x80) != 0 {
                    let raw_max_pkt = u16::from_le_bytes([d[4], d[5]]);
                    let pkt = (raw_max_pkt & 0x7ff) as u32;
                    let mult = if dev.speed == 3 { (((raw_max_pkt >> 11) & 3) as u32) + 1 } else { 1 };
                    alts.push(UvcAlt {
                        alt: cur_alt,
                        ep_addr,
                        raw_max_pkt,
                        interval: d[6],
                        max_esit: pkt * mult,
                    });
                }
            }
            _ => {}
        }
        pos += dlen;
    }

    formats.retain(|f| !f.frames.is_empty());
    let Some(vs_if) = vs_iface else { return };
    if formats.is_empty() || alts.is_empty() { return }

    // Default to 1280x720 or 1920x1080 MJPEG if available, else first format/frame
    let default_fmt_idx = 0usize;
    let default_frame_idx = formats[0].frames.iter()
        .position(|fr| fr.width == 1280 && fr.height == 720)
        .or_else(|| formats[0].frames.iter().position(|fr| fr.width == 1920 && fr.height == 1080))
        .unwrap_or(0);
    let default_ival = formats[default_fmt_idx].frames[default_frame_idx].default_interval;

    if !CHRDEV_REGISTERED.swap(true, Ordering::AcqRel) {
        fs::dev::register_chrdev(V4L2_MAJOR, "video4linux", open_v4l2);
    }

    let minor = {
        let g = UVC_DEVS.lock();
        g.len() as u32
    };

    let uvc_dev = Arc::new(UvcDevice {
        minor,
        xhci: dev.xhci.clone(),
        slot: dev.slot,
        speed: dev.speed,
        vid: dev.vid,
        pid: dev.pid,
        bcd_uvc,
        vs_iface: vs_if,
        name: dev.name.clone(),
        formats,
        alts,
        st: SpinLock::new(UvcState {
            fmt_idx: default_fmt_idx,
            frame_idx: default_frame_idx,
            interval_100ns: default_ival,
            buffers: Vec::new(),
            queued: VecDeque::new(),
            done: VecDeque::new(),
            active_buf: None,
            active_len: 0,
            cur_fid: None,
            cur_eof: false,
            cur_err: false,
            sequence: 0,
            streaming: false,
            dci: 0,
            pkt_size: 0,
            max_esit: 0,
            isoch_pool: None,
            inflight: VecDeque::new(),
        }),
        wq: WaitQueue::new(),
        disconnected: AtomicBool::new(false),
    });

    let nfmts = uvc_dev.formats.len();
    let nframes: usize = uvc_dev.formats.iter().map(|f| f.frames.len()).sum();
    let max_esit = uvc_dev.alts.iter().map(|a| a.max_esit).max().unwrap_or(0);

    UVC_DEVS.lock().push(uvc_dev);
    let dev_path = format!("video{}", minor);
    let _ = fs::dev::mknod(dev_path.as_bytes(), S_IFCHR | 0o666, mkdev(V4L2_MAJOR, minor as u64));
    register_sysfs_video(minor, &dev.name);

    crate::println!(
        "uvc: /dev/video{} {:04x}:{:04x} \"{}\" (UVC {:x}.{:02x}, {} fmts, {} sizes, max {} B/uframe)",
        minor, dev.vid, dev.pid, dev.name, bcd_uvc >> 8, bcd_uvc & 0xff, nfmts, nframes, max_esit
    );
}

pub fn disconnect(slot: u8) {
    PROBED_UVC_SLOTS.lock().retain(|&s| s != slot);
    let devs = UVC_DEVS.lock().clone();
    for d in devs {
        if d.slot == slot {
            d.disconnected.store(true, Ordering::Release);
            d.stop_streaming();
        }
    }
}
