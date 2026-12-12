//! Native USB Audio Class (UAC1 & UAC2) ALSA driver.
//!
//! Supports both Isochronous OUT (playback, e.g. MSI USB Audio DAC `0db0:124b` UAC2)
//! and Isochronous IN (capture, e.g. Logitech Blue Microphones `046d:0ab7` UAC1,
//! Lumina Camera mic `0c45:0415` UAC1) with exact Bresenham fractional packet sizing,
//! UAC1 endpoint / UAC2 clock-source sample rate control, Feature Unit unmute, and
//! dynamic async/hotplug registration into ALSA (`/dev/snd/pcmC*D*{p,c}`).
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use crate::errno::*;
use crate::mm::{frame, p2v};
use crate::sync::{Once, SpinLock};
use crate::usb::xhci::{
    Xhci, CC_MISSED_SERVICE, CC_RING_OVERRUN, CC_RING_UNDERRUN, CC_SHORT_PKT, CC_SUCCESS,
    EP_ISOCH_IN, EP_ISOCH_OUT,
};
use crate::usb::{self, UsbDeviceInfo};
use super::params::{
    self, Constraints, Hw, FORMAT_S16_LE, FORMAT_S32_LE, INFO_BATCH, INFO_INTERLEAVED,
    INFO_MMAP, INFO_MMAP_VALID, INFO_PAUSE, KNOWN_RATES,
};
use super::pcm::{Backend, Meta, Ring, Setup, Substream, Trigger};
use super::{Card, Pcm, CAPTURE, PLAYBACK};

const FORMAT_S24_3LE: u32 = 32;

const DMA_ORDER: usize = 4; // 16 pages = 64 KiB
const DMA_SLOT_BYTES: usize = 1024;
const DMA_SLOTS: usize = ((1usize << DMA_ORDER) * 4096) / DMA_SLOT_BYTES; // 64 slots

#[derive(Clone, Debug)]
struct AudioAlt {
    alt: u8,
    ep_addr: u8,
    raw_max_pkt: u16,
    interval: u8,
    channels: u8,
    subslot_bytes: u8,
    bit_res: u8,
    alsa_fmt: u32,
    terminal_link: u8,
    ep_freq_ctrl: bool, // UAC1 CS_ENDPOINT bmAttributes bit 0
    rates: Vec<u32>,    // discrete UAC1 rates (empty if continuous or UAC2)
    rate_min: u32,
    rate_max: u32,
}

impl AudioAlt {
    fn pkt_size(&self) -> u16 { self.raw_max_pkt & 0x7ff }
    fn max_esit(&self, speed: u8) -> usize {
        let pkt = (self.raw_max_pkt & 0x7ff) as usize;
        let mult = if speed == 3 { (((self.raw_max_pkt >> 11) & 3) as usize) + 1 } else { 1 };
        (pkt * mult).min(DMA_SLOT_BYTES)
    }
    fn supports_rate(&self, rate: u32) -> bool {
        if !self.rates.is_empty() {
            self.rates.contains(&rate)
        } else if self.rate_min > 0 && self.rate_max >= self.rate_min {
            rate >= self.rate_min && rate <= self.rate_max
        } else {
            true
        }
    }
}

#[derive(Clone)]
struct StreamConfig {
    xhci: Arc<Xhci>,
    slot: u8,
    speed: u8,
    vid: u16,
    pid: u16,
    is_uac2: bool,
    ctrl_iface: u8,
    stream_iface: u8,
    is_capture: bool,
    clock_id: u8,
    feature_units: Vec<FuInfo>,
    terminal_type: u16,
    alts: Vec<AudioAlt>,
    hw: Hw,
}

struct DmaPool {
    pfn: usize,
    pa: u64,
    va: *mut u8,
}
unsafe impl Send for DmaPool {}
unsafe impl Sync for DmaPool {}

impl DmaPool {
    fn alloc() -> Option<Self> {
        let pfn = frame::alloc_pages(DMA_ORDER)?;
        frame::zero_pages(pfn, 1 << DMA_ORDER);
        for i in 1..(1usize << DMA_ORDER) {
            frame::meta(pfn + i).refcount.store(1, Ordering::Relaxed);
        }
        let pa = (pfn as u64) << 12;
        Some(Self { pfn, pa, va: p2v(pa) as *mut u8 })
    }
}

impl Drop for DmaPool {
    fn drop(&mut self) {
        for i in 0..(1usize << DMA_ORDER) {
            frame::put(self.pfn + i);
        }
    }
}

struct InFlight {
    trb_pa: u64,
    slot_idx: usize,
    req_len: usize,
}

struct RunState {
    running: bool,
    dci: u8,
    alt_idx: usize,
    setup: Option<Setup>,
    dma: Option<DmaPool>,
    pkt_rate_hz: u32,
    pkt_size: u16,
    max_esit: usize,
    ioc_every: usize,
    ioc_ctr: usize,
    bres_acc: u64,
    submit_byte_pos: usize,
    hw_byte_pos: usize,
    period_acc: usize,
    inflight: VecDeque<InFlight>,
    logged_err_cc: bool,
}

impl RunState {
    fn new() -> Self {
        Self {
            running: false,
            dci: 0,
            alt_idx: 0,
            setup: None,
            dma: None,
            pkt_rate_hz: 1000,
            pkt_size: 0,
            max_esit: 0,
            ioc_every: 1,
            ioc_ctr: 0,
            bres_acc: 0,
            submit_byte_pos: 0,
            hw_byte_pos: 0,
            period_acc: 0,
            inflight: VecDeque::new(),
            logged_err_cc: false,
        }
    }

    fn next_playback_bytes(&mut self, rate: u32, frame_bytes: usize) -> usize {
        self.bres_acc += rate as u64;
        let frames = (self.bres_acc / self.pkt_rate_hz as u64) as usize;
        self.bres_acc %= self.pkt_rate_hz as u64;
        let bytes = frames * frame_bytes;
        let max_aligned = (self.max_esit / frame_bytes) * frame_bytes;
        bytes.clamp(frame_bytes, max_aligned.max(frame_bytes))
    }
}

struct UsbAudioStream {
    card_no: u32,
    cfg: StreamConfig,
    sub: Once<Arc<Substream>>,
    run: SpinLock<RunState>,
    hw_ptr_frames: AtomicUsize,
    disconnected: AtomicBool,
}

static ACTIVE_STREAMS: SpinLock<Vec<Arc<UsbAudioStream>>> = SpinLock::new(Vec::new());
static PROBED_SLOTS: SpinLock<Vec<u8>> = SpinLock::new(Vec::new());

fn ep_to_dci(ep_addr: u8) -> u8 {
    let num = ep_addr & 0x0f;
    let dir_in = (ep_addr >> 7) & 1;
    num * 2 + dir_in
}

fn pkt_rate_for_ep(speed: u8, interval: u8) -> u32 {
    if speed == 1 || speed == 2 {
        let shift = interval.saturating_sub(1).min(15);
        (1000u32 >> shift).max(1)
    } else {
        let shift = interval.saturating_sub(1).min(15);
        (8000u32 >> shift).max(1)
    }
}

fn copy_from_ring(ring: &Ring, pos: usize, dst: &mut [u8]) -> usize {
    let total = ring.bytes();
    let len = dst.len();
    if total == 0 || len == 0 { return pos }
    let va = p2v(ring.pa()) as *const u8;
    let first = (total - pos).min(len);
    unsafe { core::ptr::copy_nonoverlapping(va.add(pos), dst.as_mut_ptr(), first); }
    if first < len {
        unsafe { core::ptr::copy_nonoverlapping(va, dst.as_mut_ptr().add(first), len - first); }
    }
    (pos + len) % total
}

fn copy_to_ring(ring: &Ring, pos: usize, src: &[u8]) -> usize {
    let total = ring.bytes();
    let len = src.len();
    if total == 0 || len == 0 { return pos }
    let va = p2v(ring.pa()) as *mut u8;
    let first = (total - pos).min(len);
    unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), va.add(pos), first); }
    if first < len {
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr().add(first), va, len - first); }
    }
    (pos + len) % total
}

impl UsbAudioStream {
    fn pick_alt(&self, format: u32, channels: u32, rate: u32) -> Option<usize> {
        self.cfg.alts.iter().position(|a| {
            a.alsa_fmt == format && a.channels as u32 == channels && a.supports_rate(rate)
        }).or_else(|| {
            self.cfg.alts.iter().position(|a| a.alsa_fmt == format && a.channels as u32 == channels)
        })
    }

    /// Logitech/Blue UAC1 firmware (e.g. `046d:0ab7` Blue Microphones rev 0.20) drops or
    /// stalls back-to-back class control requests without a ~1-2 ms inter-message gap
    /// (Linux `QUIRK_FLAG_CTL_MSG_DELAY_1M`).
    #[inline]
    fn ctl_delay(&self) {
        if self.cfg.vid == 0x046d {
            self.cfg.xhci.sleep_ms(2);
        }
    }

    fn set_sample_rate(&self, alt: &AudioAlt, rate: u32) {
        if self.cfg.is_uac2 {
            if self.cfg.clock_id != 0 {
                let mut data = rate.to_le_bytes();
                let windex = ((self.cfg.clock_id as u16) << 8) | (self.cfg.ctrl_iface as u16);
                let setup = [
                    0x21, 0x01, // Host->Dev Class Interface, CUR
                    0x00, 0x01, // CS_SAM_FREQ_CONTROL (1) << 8
                    windex as u8, (windex >> 8) as u8,
                    4, 0,
                ];
                let _ = self.cfg.xhci.control_xfer(self.cfg.slot, setup, false, &mut data);
            }
        } else if alt.ep_freq_ctrl {
            let b = rate.to_le_bytes();
            let mut data = [b[0], b[1], b[2]];
            let setup = [
                0x22, 0x01, // Host->Dev Class Endpoint, SET_CUR
                0x00, 0x01, // SAMPLING_FREQ_CONTROL (1) << 8
                alt.ep_addr, 0x00,
                3, 0,
            ];
            let _ = self.cfg.xhci.control_xfer(self.cfg.slot, setup, false, &mut data);
            self.ctl_delay();
        }
    }

    fn unmute_units(&self) {
        for fu in &self.cfg.feature_units {
            let windex = ((fu.id as u16) << 8) | (self.cfg.ctrl_iface as u16);
            if self.cfg.is_uac2 {
                // UAC2 bmaControls(ch): bits 1:0 = Mute (3=RW), bits 3:2 = Volume (3=RW).
                // On Realtek ALC4080 (0db0:124b), ch 0 has Mute RW only and ch 1..=8 have Volume RW only.
                let mut mute_chs: Vec<u8> = Vec::new();
                let mut vol_chs: Vec<u8> = Vec::new();
                for (ch, &ctrl) in fu.controls.iter().enumerate() {
                    if ch > 16 { break }
                    if (ctrl & 0x03) == 0x03 { mute_chs.push(ch as u8); }
                    if ((ctrl >> 2) & 0x03) == 0x03 { vol_chs.push(ch as u8); }
                }
                if mute_chs.is_empty() && fu.controls.is_empty() {
                    mute_chs.extend_from_slice(&[0, 1, 2]);
                }
                for ch in mute_chs {
                    let mut mute = [0u8; 1];
                    let setup = [
                        0x21, 0x01, // Host->Dev Class Interface, CUR
                        ch, 0x01,   // FU_MUTE_CONTROL (1) << 8 | ch
                        windex as u8, (windex >> 8) as u8,
                        1, 0,
                    ];
                    let _ = self.cfg.xhci.control_xfer(self.cfg.slot, setup, false, &mut mute);
                }
                if vol_chs.is_empty() && fu.controls.is_empty() {
                    vol_chs.extend_from_slice(&[0, 1, 2]);
                }
                if let Some(&rng_ch) = vol_chs.first() {
                    let mut range = [0u8; 14];
                    let get_rng = [
                        0xA1, 0x02, // Dev->Host Class Interface, RANGE
                        rng_ch, 0x02, // FU_VOLUME_CONTROL (2) << 8 | rng_ch
                        windex as u8, (windex >> 8) as u8,
                        14, 0,
                    ];
                    if let Ok(n) = self.cfg.xhci.control_xfer(self.cfg.slot, get_rng, true, &mut range) {
                        if n >= 8 && u16::from_le_bytes([range[0], range[1]]) >= 1 {
                            let vmin = i16::from_le_bytes([range[2], range[3]]);
                            let vmax = i16::from_le_bytes([range[4], range[5]]);
                            // Target -10 dB below max (256 units/dB -> 2560), clamped within [vmin, vmax]
                            let floor = vmax.saturating_sub(5120).max(vmin);
                            let target = vmax.saturating_sub(2560).clamp(vmin, vmax);
                            for ch in vol_chs {
                                let mut cur = [0u8; 2];
                                let get_cur = [0xA1, 0x01, ch, 0x02, windex as u8, (windex >> 8) as u8, 2, 0];
                                if let Ok(2) = self.cfg.xhci.control_xfer(self.cfg.slot, get_cur, true, &mut cur) {
                                    let vcur = i16::from_le_bytes(cur);
                                    if (vcur <= vmin || vcur == i16::MIN || vcur < floor) && vmax > vmin {
                                        let mut val = target.to_le_bytes();
                                        let set_cur = [0x21, 0x01, ch, 0x02, windex as u8, (windex >> 8) as u8, 2, 0];
                                        let _ = self.cfg.xhci.control_xfer(self.cfg.slot, set_cur, false, &mut val);
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                // UAC1: bit 0 = Mute, bit 1 = Volume
                let mut mute_chs: Vec<u8> = Vec::new();
                let mut vol_chs: Vec<u8> = Vec::new();
                for (ch, &ctrl) in fu.controls.iter().enumerate() {
                    if ch > 16 { break }
                    if (ctrl & 0x01) != 0 { mute_chs.push(ch as u8); }
                    if (ctrl & 0x02) != 0 { vol_chs.push(ch as u8); }
                }
                if mute_chs.is_empty() && fu.controls.is_empty() {
                    mute_chs.extend_from_slice(&[0, 1, 2]);
                }
                for ch in mute_chs {
                    let mut mute = [0u8; 1];
                    let setup = [0x21, 0x01, ch, 0x01, windex as u8, (windex >> 8) as u8, 1, 0];
                    let _ = self.cfg.xhci.control_xfer(self.cfg.slot, setup, false, &mut mute);
                    self.ctl_delay();
                }
                for ch in vol_chs {
                    let mut bmin = [0u8; 2];
                    let mut bmax = [0u8; 2];
                    let mut bcur = [0u8; 2];
                    let gmin = [0xA1, 0x82, ch, 0x02, windex as u8, (windex >> 8) as u8, 2, 0];
                    let gmax = [0xA1, 0x83, ch, 0x02, windex as u8, (windex >> 8) as u8, 2, 0];
                    let gcur = [0xA1, 0x81, ch, 0x02, windex as u8, (windex >> 8) as u8, 2, 0];
                    let rmin = self.cfg.xhci.control_xfer(self.cfg.slot, gmin, true, &mut bmin);
                    self.ctl_delay();
                    let rmax = self.cfg.xhci.control_xfer(self.cfg.slot, gmax, true, &mut bmax);
                    self.ctl_delay();
                    let rcur = self.cfg.xhci.control_xfer(self.cfg.slot, gcur, true, &mut bcur);
                    self.ctl_delay();
                    if let (Ok(2), Ok(2), Ok(2)) = (rmin, rmax, rcur) {
                        let vmin = i16::from_le_bytes(bmin);
                        let vmax = i16::from_le_bytes(bmax);
                        let vcur = i16::from_le_bytes(bcur);
                        if vmax > vmin {
                            let target = if self.cfg.is_capture {
                                // Healthy mid-range capture gain (e.g. +4.5 dB on Blue Yeti -12..+21 dB)
                                ((vmin as i32 + vmax as i32) / 2)
                                    .max(0)
                                    .clamp(vmin as i32, vmax as i32) as i16
                            } else {
                                vmax.saturating_sub(2560).clamp(vmin, vmax)
                            };
                            let too_low = if self.cfg.is_capture {
                                vcur <= vmin || vcur == i16::MIN || vcur < target
                            } else {
                                vcur <= vmin || vcur == i16::MIN
                            };
                            if too_low {
                                let mut val = target.to_le_bytes();
                                let scur = [0x21, 0x01, ch, 0x02, windex as u8, (windex >> 8) as u8, 2, 0];
                                let _ = self.cfg.xhci.control_xfer(self.cfg.slot, scur, false, &mut val);
                                self.ctl_delay();
                            }
                        }
                    }
                }
            }
        }
    }

    fn on_xfer(&self, trb_pa: u64, cc: u8, residual: u32) {
        let mut notify = false;
        let mut need_db = false;
        let dci_to_ring: u8;
        {
            let mut r = self.run.lock();
            if !r.running || self.disconnected.load(Ordering::Acquire) {
                return;
            }
            dci_to_ring = r.dci;
            // Ring Underrun (25) / Ring Overrun (26) deliver trb_pa == 0 without consuming a TRB.
            if trb_pa == 0 {
                if r.inflight.is_empty() && (cc == CC_RING_OVERRUN || cc == CC_RING_UNDERRUN) {
                    if let (Some(setup), Some(dma)) = (r.setup.clone(), r.dma.as_ref()) {
                        let dma_pa = dma.pa;
                        let dma_va = dma.va;
                        let is_capture = self.cfg.is_capture;
                        let pkt_size = r.pkt_size;
                        let max_esit = r.max_esit;
                        let ioc_every = r.ioc_every;
                        let frame_bytes = setup.frame_bytes.max(1);
                        let active_slots = if r.pkt_rate_hz >= 4000 { DMA_SLOTS.min(64) } else { DMA_SLOTS.min(16) };
                        for slot_idx in 0..active_slots {
                            let req_len = if is_capture {
                                max_esit
                            } else {
                                let len = r.next_playback_bytes(setup.rate, frame_bytes);
                                let dst = unsafe {
                                    core::slice::from_raw_parts_mut(dma_va.add(slot_idx * DMA_SLOT_BYTES), len)
                                };
                                r.submit_byte_pos = copy_from_ring(&setup.ring, r.submit_byte_pos, dst);
                                len
                            };
                            r.ioc_ctr += 1;
                            let ioc = is_capture || (r.ioc_ctr >= ioc_every) || (slot_idx + 1 == active_slots);
                            if ioc { r.ioc_ctr = 0; }
                            let slot_pa = dma_pa + (slot_idx * DMA_SLOT_BYTES) as u64;
                            if let Some(new_trb) = self.cfg.xhci.submit_isoch(
                                self.cfg.slot, dci_to_ring, slot_pa, req_len as u32, pkt_size, ioc, is_capture, false,
                            ) {
                                r.inflight.push_back(InFlight { trb_pa: new_trb, slot_idx, req_len });
                                need_db = true;
                            }
                        }
                    }
                } else if !r.inflight.is_empty() {
                    need_db = true;
                }
            } else if let Some(pos) = r.inflight.iter().position(|e| e.trb_pa == trb_pa) {
                if self.cfg.is_capture && cc != CC_SUCCESS && cc != CC_SHORT_PKT && cc != CC_MISSED_SERVICE && !r.logged_err_cc {
                    r.logged_err_cc = true;
                    crate::println!(
                        "usb-audio: capture xfer err slot {} dci {} cc={} residual={}",
                        self.cfg.slot, dci_to_ring, cc, residual
                    );
                }
                let Some(setup) = r.setup.clone() else { return };
                let Some(dma) = r.dma.as_ref() else { return };
                let dma_pa = dma.pa;
                let dma_va = dma.va;
                let frame_bytes = setup.frame_bytes.max(1);
                let buffer_bytes = setup.buffer_bytes.max(frame_bytes);
                let period_bytes = setup.period_bytes.max(frame_bytes);
                let is_capture = self.cfg.is_capture;
                let pkt_size = r.pkt_size;
                let max_esit = r.max_esit;
                let ioc_every = r.ioc_every;

                let mut to_resubmit: Vec<usize> = Vec::with_capacity(pos + 1);
                for idx_in_batch in 0..=pos {
                    let Some(done) = r.inflight.pop_front() else { break };
                    let is_last = idx_in_batch == pos;
                    if is_capture {
                        let got_raw = if is_last {
                            if cc == CC_SUCCESS || cc == CC_SHORT_PKT {
                                done.req_len.saturating_sub(residual as usize)
                            } else {
                                0
                            }
                        } else {
                            // Earlier TRBs without event completed cleanly or were short-skipped
                            0
                        };
                        let got = (got_raw / frame_bytes) * frame_bytes;
                        if got > 0 {
                            let src = unsafe {
                                core::slice::from_raw_parts(dma_va.add(done.slot_idx * DMA_SLOT_BYTES), got)
                            };
                            r.hw_byte_pos = copy_to_ring(&setup.ring, r.hw_byte_pos, src);
                            r.period_acc += got;
                        }
                    } else {
                        r.hw_byte_pos = (r.hw_byte_pos + done.req_len) % buffer_bytes;
                        r.period_acc += done.req_len;
                    }
                    to_resubmit.push(done.slot_idx);
                }

                // Re-submit all completed slots in one batch
                for slot_idx in to_resubmit {
                    let req_len = if is_capture {
                        max_esit
                    } else {
                        let len = r.next_playback_bytes(setup.rate, frame_bytes);
                        let dst = unsafe {
                            core::slice::from_raw_parts_mut(dma_va.add(slot_idx * DMA_SLOT_BYTES), len)
                        };
                        r.submit_byte_pos = copy_from_ring(&setup.ring, r.submit_byte_pos, dst);
                        len
                    };
                    r.ioc_ctr += 1;
                    let ioc = is_capture || (r.ioc_ctr >= ioc_every);
                    if ioc { r.ioc_ctr = 0; }
                    let slot_pa = dma_pa + (slot_idx * DMA_SLOT_BYTES) as u64;
                    if let Some(new_trb) = self.cfg.xhci.submit_isoch(
                        self.cfg.slot,
                        dci_to_ring,
                        slot_pa,
                        req_len as u32,
                        pkt_size,
                        ioc,
                        is_capture,
                        false,
                    ) {
                        r.inflight.push_back(InFlight { trb_pa: new_trb, slot_idx, req_len });
                        need_db = true;
                    }
                }

                self.hw_ptr_frames.store(r.hw_byte_pos / frame_bytes, Ordering::Release);
                if r.period_acc >= period_bytes {
                    r.period_acc %= period_bytes;
                    notify = true;
                }
            }
        }
        if need_db && dci_to_ring != 0 {
            self.cfg.xhci.ring_doorbell(self.cfg.slot, dci_to_ring);
        }
        if notify {
            if let Some(sub) = self.sub.try_get() {
                sub.period_elapsed();
            }
        }
    }
}

fn usb_audio_irq_cb(slot: u8, dci: u8, trb_pa: u64, cc: u8, residual: u32) {
    let target = {
        let g = ACTIVE_STREAMS.lock();
        g.iter().find(|s| {
            s.cfg.slot == slot && s.cfg.alts.iter().any(|a| ep_to_dci(a.ep_addr) == dci)
        }).cloned()
    };
    if let Some(st) = target {
        st.on_xfer(trb_pa, cc, residual);
    }
}

impl Backend for UsbAudioStream {
    fn hw(&self) -> Hw { self.cfg.hw }
    fn nonatomic(&self) -> bool { true }

    fn constrain(&self, c: &mut Constraints) {
        c.integer(params::PERIODS);
    }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        if self.disconnected.load(Ordering::Acquire) { return Err(ENODEV) }
        let alt_idx = self.pick_alt(s.format, s.channels, s.rate).ok_or(EINVAL)?;
        let mut r = self.run.lock();
        if r.dma.is_none() {
            r.dma = Some(DmaPool::alloc().ok_or(ENOMEM)?);
        }
        r.alt_idx = alt_idx;
        r.setup = Some(s.clone());
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        let dci = {
            let mut r = self.run.lock();
            r.running = false;
            r.inflight.clear();
            r.setup = None;
            r.dma = None;
            let d = r.dci;
            r.dci = 0;
            d
        };
        if !self.disconnected.load(Ordering::Acquire) {
            if dci != 0 {
                self.cfg.xhci.unregister_async_cb(self.cfg.slot, dci);
                let _ = self.cfg.xhci.stop_endpoint(self.cfg.slot, dci);
            }
            let _ = usb::set_interface(&self.cfg.xhci, self.cfg.slot, self.cfg.stream_iface, 0);
        }
        self.hw_ptr_frames.store(0, Ordering::Release);
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        if self.disconnected.load(Ordering::Acquire) { return Err(ENODEV) }
        let (alt, rate, prev_dci) = {
            let mut r = self.run.lock();
            let rate = r.setup.as_ref().ok_or(EBADFD)?.rate;
            let alt = self.cfg.alts.get(r.alt_idx).ok_or(EINVAL)?.clone();
            let prev = r.dci;
            r.running = false;
            r.inflight.clear();
            r.hw_byte_pos = 0;
            r.submit_byte_pos = 0;
            r.period_acc = 0;
            r.bres_acc = 0;
            r.ioc_ctr = 0;
            r.logged_err_cc = false;
            (alt, rate, prev)
        };
        self.hw_ptr_frames.store(0, Ordering::Release);

        let dci = ep_to_dci(alt.ep_addr);
        if prev_dci != 0 {
            self.cfg.xhci.unregister_async_cb(self.cfg.slot, prev_dci);
            let _ = self.cfg.xhci.stop_endpoint(self.cfg.slot, prev_dci);
        }

        // Reset to alt 0 first (clean device FIFO state), then select active alt
        let _ = usb::set_interface(&self.cfg.xhci, self.cfg.slot, self.cfg.stream_iface, 0);
        self.ctl_delay();
        if let Err(cc) = usb::set_interface(&self.cfg.xhci, self.cfg.slot, self.cfg.stream_iface, alt.alt) {
            crate::println!(
                "usb-audio: slot {} SET_INTERFACE({}, {}) failed (cc={})",
                self.cfg.slot, self.cfg.stream_iface, alt.alt, cc
            );
            return Err(EIO);
        }
        self.ctl_delay();

        self.set_sample_rate(&alt, rate);
        self.unmute_units();

        let ep_type = if self.cfg.is_capture { EP_ISOCH_IN } else { EP_ISOCH_OUT };
        if !self.cfg.xhci.configure_endpoint(
            self.cfg.slot,
            dci,
            ep_type,
            alt.raw_max_pkt,
            alt.interval,
            self.cfg.speed,
        ) {
            crate::println!(
                "usb-audio: slot {} configure_endpoint(dci={}, type={}, mps={:#x}, int={}) failed",
                self.cfg.slot, dci, ep_type, alt.raw_max_pkt, alt.interval
            );
            return Err(EIO);
        }

        let pkt_rate_hz = pkt_rate_for_ep(self.cfg.speed, alt.interval);
        let max_esit = alt.max_esit(self.cfg.speed);
        let mut r = self.run.lock();
        r.dci = dci;
        r.pkt_rate_hz = pkt_rate_hz;
        r.pkt_size = alt.pkt_size();
        r.max_esit = max_esit;
        // For HS 125us playback (8000 pkt/s), fire IOC once per 1 ms (8 packets); for capture/1ms, every packet.
        r.ioc_every = if !self.cfg.is_capture && pkt_rate_hz >= 4000 { 8 } else { 1 };
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                if self.disconnected.load(Ordering::Acquire) { return Err(ENODEV) }
                let dci = {
                    let mut r = self.run.lock();
                    let Some(setup) = r.setup.clone() else { return Err(EBADFD) };
                    let Some(dma) = r.dma.as_ref() else { return Err(EBADFD) };
                    let dma_pa = dma.pa;
                    let dma_va = dma.va;
                    let dci = r.dci;
                    if dci == 0 { return Err(EBADFD) }
                    let pkt_size = r.pkt_size;
                    let max_esit = r.max_esit;
                    let is_capture = self.cfg.is_capture;
                    let ioc_every = r.ioc_every;
                    let frame_bytes = setup.frame_bytes.max(1);

                    // Keep ~8-16 ms of isoch packets in flight
                    let active_slots = if r.pkt_rate_hz >= 4000 {
                        DMA_SLOTS.min(64) // 64 * 125us = 8 ms
                    } else {
                        DMA_SLOTS.min(16) // 16 * 1ms = 16 ms
                    };

                    r.inflight.clear();
                    r.ioc_ctr = 0;
                    r.running = true;

                    self.cfg.xhci.register_async_cb(self.cfg.slot, dci, usb_audio_irq_cb);

                    for slot_idx in 0..active_slots {
                        let req_len = if is_capture {
                            max_esit
                        } else {
                            let len = r.next_playback_bytes(setup.rate, frame_bytes);
                            let dst = unsafe {
                                core::slice::from_raw_parts_mut(dma_va.add(slot_idx * DMA_SLOT_BYTES), len)
                            };
                            r.submit_byte_pos = copy_from_ring(&setup.ring, r.submit_byte_pos, dst);
                            len
                        };
                        r.ioc_ctr += 1;
                        let ioc = is_capture || (r.ioc_ctr >= ioc_every) || (slot_idx + 1 == active_slots);
                        if ioc { r.ioc_ctr = 0; }
                        let slot_pa = dma_pa + (slot_idx * DMA_SLOT_BYTES) as u64;
                        if let Some(trb_pa) = self.cfg.xhci.submit_isoch(
                            self.cfg.slot,
                            dci,
                            slot_pa,
                            req_len as u32,
                            pkt_size,
                            ioc,
                            is_capture,
                            false,
                        ) {
                            r.inflight.push_back(InFlight { trb_pa, slot_idx, req_len });
                        }
                    }
                    dci
                };
                self.cfg.xhci.ring_doorbell(self.cfg.slot, dci);
                Ok(())
            }
            Trigger::Stop | Trigger::PausePush => {
                let dci = {
                    let mut r = self.run.lock();
                    r.running = false;
                    r.inflight.clear();
                    r.dci
                };
                if dci != 0 && !self.disconnected.load(Ordering::Acquire) {
                    self.cfg.xhci.unregister_async_cb(self.cfg.slot, dci);
                    let _ = self.cfg.xhci.stop_endpoint(self.cfg.slot, dci);
                }
                Ok(())
            }
        }
    }

    fn pointer(&self) -> usize {
        self.hw_ptr_frames.load(Ordering::Acquire)
    }
}

// ---------------- Descriptor Parsing (UAC1 + UAC2) ----------------

struct TermInfo {
    id: u8,
    is_input: bool,
    term_type: u16,
    source_id: u8,
    clock_id: u8,
}

#[derive(Clone)]
struct FuInfo {
    id: u8,
    source_id: u8,
    controls: Vec<u32>,
}

fn alsa_fmt_from_pcm(subslot_bytes: u8, bit_res: u8) -> Option<u32> {
    match (subslot_bytes, bit_res) {
        (2, 16) => Some(FORMAT_S16_LE),
        (3, 24) => Some(FORMAT_S24_3LE),
        (4, 24) | (4, 32) => Some(FORMAT_S32_LE),
        _ => None,
    }
}

fn rates_mask_from_list(rates: &[u32]) -> (u32, u32, u32) {
    let mut mask = 0u32;
    let mut rmin = u32::MAX;
    let mut rmax = 0u32;
    for &r in rates {
        if let Some(idx) = KNOWN_RATES.iter().position(|&k| k == r) {
            mask |= 1u32 << idx;
            rmin = rmin.min(r);
            rmax = rmax.max(r);
        }
    }
    if mask == 0 {
        // Fallback to 48000 Hz
        let idx = KNOWN_RATES.iter().position(|&k| k == 48000).unwrap_or(7);
        (1u32 << idx, 48000, 48000)
    } else {
        (mask, rmin, rmax)
    }
}

fn query_uac2_clock_rates(xhci: &Arc<Xhci>, slot: u8, ctrl_iface: u8, clock_id: u8) -> Vec<u32> {
    if clock_id == 0 {
        return alloc::vec![48000, 44100];
    }
    let mut buf = [0u8; 256];
    let windex = ((clock_id as u16) << 8) | (ctrl_iface as u16);
    let setup = [
        0xA1, 0x02, // Dev->Host Class Interface, RANGE
        0x00, 0x01, // CS_SAM_FREQ_CONTROL (1) << 8
        windex as u8, (windex >> 8) as u8,
        0x00, 0x01, // wLength = 256
    ];
    let Ok(got) = xhci.control_xfer(slot, setup, true, &mut buf) else {
        return alloc::vec![48000, 44100];
    };
    if got < 2 {
        return alloc::vec![48000, 44100];
    }
    let nranges = u16::from_le_bytes([buf[0], buf[1]]) as usize;
    let mut out = Vec::new();
    for i in 0..nranges {
        let off = 2 + i * 12;
        if off + 12 > got { break }
        let rmin = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        let rmax = u32::from_le_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]);
        for &k in &KNOWN_RATES {
            if k >= rmin && k <= rmax && k >= 8000 && k <= 192000 && !out.contains(&k) {
                out.push(k);
            }
        }
    }
    if out.is_empty() { alloc::vec![48000, 44100] } else { out }
}

fn resolve_terminal_and_units(
    term_link: u8,
    is_capture: bool,
    terms: &[TermInfo],
    fus: &[FuInfo],
    passthrough: &[(u8, u8)],
    clock_sel: &[(u8, u8)],
) -> (u16, u8, Vec<FuInfo>) {
    let mut clock_id = terms.iter().find(|t| t.id == term_link).map(|t| t.clock_id).unwrap_or(0);
    // Resolve clock selector -> first clock source
    if let Some(&(_, src_clk)) = clock_sel.iter().find(|&&(sel, _)| sel == clock_id) {
        clock_id = src_clk;
    }

    let mut found_fus: Vec<FuInfo> = Vec::new();
    let mut peer_type = if is_capture { 0x0201 } else { 0x0301 };

    if is_capture {
        // Walk backwards from USB Output Terminal (term_link) -> FUs / Extension / Mixer / Selector Units -> Input Terminal
        let mut cur = terms.iter().find(|t| t.id == term_link).map(|t| t.source_id).unwrap_or(0);
        for _ in 0..12 {
            if cur == 0 { break }
            if let Some(fu) = fus.iter().find(|f| f.id == cur) {
                if !found_fus.iter().any(|x| x.id == fu.id) { found_fus.push(fu.clone()); }
                cur = fu.source_id;
                continue;
            }
            if let Some(&(_, src)) = passthrough.iter().find(|&&(id, _)| id == cur) {
                cur = src;
                continue;
            }
            if let Some(t) = terms.iter().find(|t| t.id == cur && t.is_input) {
                peer_type = t.term_type;
                if clock_id == 0 { clock_id = t.clock_id; }
                break;
            }
            break;
        }
    } else {
        // Walk forwards from USB Input Terminal (term_link) -> FUs / Extension / Mixer / Selector Units -> Output Terminal
        let mut cur = term_link;
        for _ in 0..12 {
            if let Some(fu) = fus.iter().find(|f| f.source_id == cur) {
                if !found_fus.iter().any(|x| x.id == fu.id) { found_fus.push(fu.clone()); }
                cur = fu.id;
                continue;
            }
            if let Some(&(id, _)) = passthrough.iter().find(|&&(_, src)| src == cur) {
                cur = id;
                continue;
            }
            if let Some(t) = terms.iter().find(|t| !t.is_input && t.source_id == cur) {
                peer_type = t.term_type;
                if clock_id == 0 { clock_id = t.clock_id; }
                break;
            }
            break;
        }
    }
    if let Some(&(_, src_clk)) = clock_sel.iter().find(|&&(sel, _)| sel == clock_id) {
        clock_id = src_clk;
    }
    (peer_type, clock_id, found_fus)
}

fn playback_priority(term_type: u16) -> u8 {
    match term_type {
        0x0301 | 0x0304 => 0, // Speaker / Desktop Speaker (highest priority -> device 0)
        0x0302 | 0x0402 => 1, // Headphones / Headset
        0x0300..=0x03ff => 2, // Other Output
        _ => 3,               // SPDIF / Digital / Generic
    }
}

fn terminal_label(term_type: u16, is_capture: bool) -> &'static str {
    match term_type {
        0x0301 | 0x0304 => "Speaker",
        0x0302 => "Headphones",
        0x0402 => "Headset",
        0x0605 => "SPDIF",
        0x0201 | 0x0202 | 0x0203 => "Microphone",
        0x0603 => "Line",
        _ => if is_capture { "Capture" } else { "Playback" },
    }
}

fn unique_card_id(base: &str) -> String {
    let mut id = super::card_id_from_name(base);
    if id.is_empty() { id = "USBAudio".into(); }
    let exists = |cand: &str| {
        for n in 0..16 {
            if let Some(c) = super::card(n) {
                if c.id == cand { return true }
            }
        }
        false
    };
    if !exists(&id) { return id }
    for suffix in 2..16 {
        let mut cand = id.clone();
        cand.truncate(13);
        cand.push_str(&format!("{}", suffix));
        if !exists(&cand) { return cand }
    }
    id
}

/// Probe a newly enumerated USB device for UAC1 or UAC2 audio interfaces and register an ALSA card.
pub fn probe_device(dev: &UsbDeviceInfo) {
    {
        let mut probed = PROBED_SLOTS.lock();
        if probed.contains(&dev.slot) { return }
        // Quick scan for Audio Control interface (class 1, subclass 1) before claiming slot
        let mut has_ac = false;
        let cfg = &dev.config_desc;
        let mut pos = 0usize;
        while pos + 2 <= cfg.len() {
            let dlen = cfg[pos] as usize;
            let dtype = cfg[pos + 1];
            if dlen < 2 || pos + dlen > cfg.len() { break }
            if dtype == 4 && dlen >= 9 && cfg[pos + 5] == 0x01 && cfg[pos + 6] == 0x01 {
                has_ac = true;
                break;
            }
            pos += dlen;
        }
        if !has_ac { return }
        probed.push(dev.slot);
    }

    let cfg = &dev.config_desc;
    let mut ctrl_iface: u8 = 0;
    let mut is_uac2 = false;
    let mut terms: Vec<TermInfo> = Vec::new();
    let mut fus: Vec<FuInfo> = Vec::new();
    let mut passthrough: Vec<(u8, u8)> = Vec::new(); // (unit_id, source_id) for Mixer/Selector/Extension units
    let mut clock_sel: Vec<(u8, u8)> = Vec::new();

    // Per streaming interface: (iface_num, is_uac2, Vec<AudioAlt>)
    struct RawIf {
        iface: u8,
        alts: Vec<AudioAlt>,
    }
    let mut raw_ifs: Vec<RawIf> = Vec::new();

    // Parser state for current interface/alt
    let mut cur_cls: u8 = 0;
    let mut cur_sub: u8 = 0;

    // Pending alt-setting fields (flushed on next interface descriptor or EOF)
    struct PendingAlt {
        iface: u8,
        alt: u8,
        is_uac2: bool,
        term_link: u8,
        pcm_ok: bool,
        channels: u8,
        subslot: u8,
        bit_res: u8,
        rates: Vec<u32>,
        rate_min: u32,
        rate_max: u32,
        ep_addr: u8,
        raw_max_pkt: u16,
        interval: u8,
        ep_freq_ctrl: bool,
    }
    let mut pending: Option<PendingAlt> = None;

    let flush_pending = |pending: &mut Option<PendingAlt>, raw_ifs: &mut Vec<RawIf>| {
        let Some(p) = pending.take() else { return };
        if p.alt == 0 || !p.pcm_ok || p.ep_addr == 0 || p.channels == 0 || p.channels > 2 {
            return;
        }
        let Some(alsa_fmt) = alsa_fmt_from_pcm(p.subslot, p.bit_res) else { return };
        let a = AudioAlt {
            alt: p.alt,
            ep_addr: p.ep_addr,
            raw_max_pkt: p.raw_max_pkt,
            interval: p.interval,
            channels: p.channels,
            subslot_bytes: p.subslot,
            bit_res: p.bit_res,
            alsa_fmt,
            terminal_link: p.term_link,
            ep_freq_ctrl: p.ep_freq_ctrl,
            rates: p.rates,
            rate_min: p.rate_min,
            rate_max: p.rate_max,
        };
        if let Some(rif) = raw_ifs.iter_mut().find(|x| x.iface == p.iface) {
            rif.alts.push(a);
        } else {
            raw_ifs.push(RawIf { iface: p.iface, alts: alloc::vec![a] });
        }
    };

    let mut pos = 0usize;
    while pos + 2 <= cfg.len() {
        let dlen = cfg[pos] as usize;
        let dtype = cfg[pos + 1];
        if dlen < 2 || pos + dlen > cfg.len() { break }
        let d = &cfg[pos..pos + dlen];

        match dtype {
            4 if dlen >= 9 => {
                flush_pending(&mut pending, &mut raw_ifs);
                let cur_ifnum = d[2];
                let cur_alt = d[3];
                cur_cls = d[5];
                cur_sub = d[6];
                let cur_proto = d[7];
                if cur_cls == 0x01 && cur_sub == 0x01 {
                    ctrl_iface = cur_ifnum;
                    is_uac2 = cur_proto == 0x20;
                } else if cur_cls == 0x01 && cur_sub == 0x02 && cur_alt > 0 {
                    pending = Some(PendingAlt {
                        iface: cur_ifnum,
                        alt: cur_alt,
                        is_uac2: cur_proto == 0x20,
                        term_link: 0,
                        pcm_ok: false,
                        channels: 0,
                        subslot: 0,
                        bit_res: 0,
                        rates: Vec::new(),
                        rate_min: 0,
                        rate_max: 0,
                        ep_addr: 0,
                        raw_max_pkt: 0,
                        interval: 1,
                        ep_freq_ctrl: false,
                    });
                }
            }
            0x24 if cur_cls == 0x01 && cur_sub == 0x01 && dlen >= 4 => {
                let sub = d[2];
                if is_uac2 {
                    match sub {
                        0x02 if dlen >= 12 => {
                            // UAC2 INPUT_TERMINAL
                            terms.push(TermInfo {
                                id: d[3],
                                is_input: true,
                                term_type: u16::from_le_bytes([d[4], d[5]]),
                                source_id: 0,
                                clock_id: d[7],
                            });
                        }
                        0x03 if dlen >= 10 => {
                            // UAC2 OUTPUT_TERMINAL
                            terms.push(TermInfo {
                                id: d[3],
                                is_input: false,
                                term_type: u16::from_le_bytes([d[4], d[5]]),
                                source_id: d[7],
                                clock_id: d[8],
                            });
                        }
                        0x06 if dlen >= 6 => {
                            // UAC2 FEATURE_UNIT: bUnitID=d[3], bSourceID=d[4], bmaControls[0..n] = 4B each, iFeature=d[dlen-1]
                            let nch = (dlen - 6) / 4;
                            let mut controls = Vec::with_capacity(nch);
                            for i in 0..nch {
                                let o = 5 + i * 4;
                                controls.push(u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]));
                            }
                            fus.push(FuInfo { id: d[3], source_id: d[4], controls });
                        }
                        0x0B if dlen >= 6 && d[4] >= 1 => {
                            // UAC2 CLOCK_SELECTOR: bClockID=d[3], baCSourceID[0]=d[5]
                            clock_sel.push((d[3], d[5]));
                        }
                        0x04 | 0x05 if dlen >= 6 && d[4] >= 1 => {
                            // UAC1 MIXER_UNIT (4) / SELECTOR_UNIT (5): bUnitID=d[3], bNrInPins=d[4], baSourceID[0]=d[5]
                            passthrough.push((d[3], d[5]));
                        }
                        0x08 if dlen >= 8 && d[6] >= 1 => {
                            // UAC1 EXTENSION_UNIT (8): bUnitID=d[3], wExtCode=d[4..6], bNrInPins=d[6], baSourceID[0]=d[7]
                            passthrough.push((d[3], d[7]));
                        }
                        _ => {}
                    }
                } else {
                    match sub {
                        0x02 if dlen >= 12 => {
                            // UAC1 INPUT_TERMINAL
                            terms.push(TermInfo {
                                id: d[3],
                                is_input: true,
                                term_type: u16::from_le_bytes([d[4], d[5]]),
                                source_id: 0,
                                clock_id: 0,
                            });
                        }
                        0x03 if dlen >= 9 => {
                            // UAC1 OUTPUT_TERMINAL
                            terms.push(TermInfo {
                                id: d[3],
                                is_input: false,
                                term_type: u16::from_le_bytes([d[4], d[5]]),
                                source_id: d[7],
                                clock_id: 0,
                            });
                        }
                        0x06 if dlen >= 7 => {
                            // UAC1 FEATURE_UNIT: bUnitID=d[3], bSourceID=d[4], bControlSize=d[5], bmaControls[0..n], iFeature
                            let csz = (d[5] as usize).max(1);
                            let nch = (dlen - 7) / csz;
                            let mut controls = Vec::with_capacity(nch);
                            for i in 0..nch {
                                let o = 6 + i * csz;
                                let mut v = 0u32;
                                for b in 0..csz.min(4) {
                                    v |= (d[o + b] as u32) << (b * 8);
                                }
                                controls.push(v);
                            }
                            fus.push(FuInfo { id: d[3], source_id: d[4], controls });
                        }
                        0x04 | 0x05 if dlen >= 6 && d[4] >= 1 => {
                            // UAC1 MIXER_UNIT (4) / SELECTOR_UNIT (5): bUnitID=d[3], bNrInPins=d[4], baSourceID[0]=d[5]
                            passthrough.push((d[3], d[5]));
                        }
                        0x08 if dlen >= 8 && d[6] >= 1 => {
                            // UAC1 EXTENSION_UNIT (8): bUnitID=d[3], wExtCode=d[4..6], bNrInPins=d[6], baSourceID[0]=d[7]
                            passthrough.push((d[3], d[7]));
                        }
                        _ => {}
                    }
                }
            }
            0x24 if cur_cls == 0x01 && cur_sub == 0x02 && dlen >= 4 => {
                if let Some(p) = pending.as_mut() {
                    let sub = d[2];
                    if p.is_uac2 {
                        if sub == 0x01 && dlen >= 16 {
                            // UAC2 AS_GENERAL
                            p.term_link = d[3];
                            let fmt_type = d[5];
                            let bm_formats = u32::from_le_bytes([d[6], d[7], d[8], d[9]]);
                            p.pcm_ok = fmt_type == 1 && (bm_formats & 1) != 0;
                            p.channels = d[10];
                        } else if sub == 0x02 && dlen >= 6 && d[3] == 1 {
                            // UAC2 FORMAT_TYPE_I
                            p.subslot = d[4];
                            p.bit_res = d[5];
                        }
                    } else {
                        if sub == 0x01 && dlen >= 7 {
                            // UAC1 AS_GENERAL
                            p.term_link = d[3];
                            let fmt_tag = u16::from_le_bytes([d[5], d[6]]);
                            p.pcm_ok = fmt_tag == 0x0001;
                        } else if sub == 0x02 && dlen >= 11 && d[3] == 1 {
                            // UAC1 FORMAT_TYPE_I
                            p.channels = d[4];
                            p.subslot = d[5];
                            p.bit_res = d[6];
                            let nfreq = d[7];
                            if nfreq == 0 && dlen >= 14 {
                                p.rate_min = u32::from_le_bytes([d[8], d[9], d[10], 0]);
                                p.rate_max = u32::from_le_bytes([d[11], d[12], d[13], 0]);
                            } else {
                                for i in 0..nfreq as usize {
                                    let o = 8 + i * 3;
                                    if o + 3 <= dlen {
                                        let r = u32::from_le_bytes([d[o], d[o + 1], d[o + 2], 0]);
                                        if r > 0 && !p.rates.contains(&r) { p.rates.push(r); }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            5 if cur_cls == 0x01 && cur_sub == 0x02 && dlen >= 7 => {
                if let Some(p) = pending.as_mut() {
                    let attrs = d[3];
                    // Isochronous (bits 1:0 == 1) and NOT an explicit feedback endpoint (bits 5:4 != 1)
                    if (attrs & 0x03) == 1 && (attrs & 0x30) != 0x10 && p.ep_addr == 0 {
                        p.ep_addr = d[2];
                        p.raw_max_pkt = u16::from_le_bytes([d[4], d[5]]);
                        p.interval = d[6];
                    }
                }
            }
            0x25 if cur_cls == 0x01 && cur_sub == 0x02 && dlen >= 4 => {
                if let Some(p) = pending.as_mut() {
                    if d[2] == 0x01 {
                        p.ep_freq_ctrl = (d[3] & 1) != 0;
                    }
                }
            }
            _ => {}
        }
        pos += dlen;
    }
    flush_pending(&mut pending, &mut raw_ifs);

    if raw_ifs.is_empty() { return }

    // Build StreamConfigs separated into playback and capture
    let mut playbacks: Vec<StreamConfig> = Vec::new();
    let mut captures: Vec<StreamConfig> = Vec::new();

    for rif in raw_ifs {
        if rif.alts.is_empty() { continue }
        let is_capture = (rif.alts[0].ep_addr & 0x80) != 0;
        let term_link = rif.alts[0].terminal_link;
        let (term_type, clock_id, feature_units) = resolve_terminal_and_units(
            term_link, is_capture, &terms, &fus, &passthrough, &clock_sel,
        );

        let supported_rates: Vec<u32> = if is_uac2 {
            query_uac2_clock_rates(&dev.xhci, dev.slot, ctrl_iface, clock_id)
        } else {
            let mut rs = Vec::new();
            for a in &rif.alts {
                if !a.rates.is_empty() {
                    for &r in &a.rates {
                        if !rs.contains(&r) { rs.push(r); }
                    }
                } else if a.rate_min > 0 && a.rate_max >= a.rate_min {
                    for &k in &KNOWN_RATES {
                        if k >= a.rate_min && k <= a.rate_max && !rs.contains(&k) { rs.push(k); }
                    }
                }
            }
            if rs.is_empty() { alloc::vec![48000, 44100] } else { rs }
        };

        let mut fmts: u64 = 0;
        let mut ch_min = u32::MAX;
        let mut ch_max = 0u32;
        for a in &rif.alts {
            fmts |= 1u64 << a.alsa_fmt;
            ch_min = ch_min.min(a.channels as u32);
            ch_max = ch_max.max(a.channels as u32);
        }
        let (rate_mask, rate_min, rate_max) = rates_mask_from_list(&supported_rates);
        let hw = Hw {
            info: INFO_MMAP | INFO_MMAP_VALID | INFO_INTERLEAVED | INFO_BATCH | INFO_PAUSE,
            formats: fmts,
            subformats: 0,
            rates: rate_mask,
            rate_min,
            rate_max,
            channels_min: ch_min,
            channels_max: ch_max,
            buffer_bytes_max: 256 * 1024,
            period_bytes_min: 192,
            period_bytes_max: 64 * 1024,
            periods_min: 2,
            periods_max: 64,
            fifo_size: 0,
        };

        let sc = StreamConfig {
            xhci: dev.xhci.clone(),
            slot: dev.slot,
            speed: dev.speed,
            vid: dev.vid,
            pid: dev.pid,
            is_uac2,
            ctrl_iface,
            stream_iface: rif.iface,
            is_capture,
            clock_id,
            feature_units,
            terminal_type: term_type,
            alts: rif.alts,
            hw,
        };
        if is_capture { captures.push(sc); } else { playbacks.push(sc); }
    }

    // Prioritize Speaker -> Headphones -> SPDIF so device 0 is always the main DAC output
    playbacks.sort_by_key(|s| (playback_priority(s.terminal_type), s.stream_iface));

    let npcms = playbacks.len().max(captures.len()).min(8);
    if npcms == 0 { return }

    let card_no = super::next_card_number();
    let card_id = unique_card_id(&dev.name);
    let mut pcms = Vec::with_capacity(npcms);

    for idx in 0..npcms {
        let pb_cfg = playbacks.get(idx).cloned();
        let cap_cfg = captures.get(idx).cloned();
        let pcm_label = pb_cfg.as_ref()
            .map(|c| terminal_label(c.terminal_type, false))
            .or_else(|| cap_cfg.as_ref().map(|c| terminal_label(c.terminal_type, true)))
            .unwrap_or("USB Audio");
        let pcm_name = format!("USB Audio ({})", pcm_label);

        let mut streams: [Vec<Arc<Substream>>; 2] = [Vec::new(), Vec::new()];
        for (dir, maybe_cfg) in [(PLAYBACK, pb_cfg), (CAPTURE, cap_cfg)] {
            let Some(sc) = maybe_cfg else { continue };
            let dir_str = if dir == PLAYBACK { "Playback" } else { "Capture" };
            let st = Arc::new(UsbAudioStream {
                card_no,
                cfg: sc,
                sub: Once::new(),
                run: SpinLock::new(RunState::new()),
                hw_ptr_frames: AtomicUsize::new(0),
                disconnected: AtomicBool::new(false),
            });
            let meta = Meta {
                card: card_no,
                device: idx as u32,
                subdevice: 0,
                subdevices_count: 1,
                stream: dir,
                id: format!("USB Audio #{}", idx),
                name: format!("{} {}", pcm_name, dir_str),
                subname: "subdevice #0".into(),
                dev_class: 0,
                dev_subclass: 0,
            };
            let sub = Substream::new(meta, st.clone());
            st.sub.set(sub.clone());
            ACTIVE_STREAMS.lock().push(st);
            streams[dir].push(sub);
        }

        pcms.push(Pcm {
            device: idx as u32,
            id: format!("USB Audio #{}", idx),
            name: pcm_name,
            dev_class: 0,
            dev_subclass: 0,
            streams,
        });
    }

    let uac_ver = if is_uac2 { "UAC2" } else { "UAC1" };
    let shortname = if dev.name.len() > 31 { dev.name[..31].into() } else { dev.name.clone() };
    let longname = format!("{} ({:04x}:{:04x} {} slot {})", dev.name, dev.vid, dev.pid, uac_ver, dev.slot);
    super::register_card(Card {
        number: card_no,
        id: card_id.clone(),
        driver: "USB-Audio".into(),
        shortname,
        longname,
        mixername: "USB Mixer".into(),
        components: format!("USB{:04x}:{:04x}", dev.vid, dev.pid),
        pcms,
    });
    crate::println!(
        "usb-audio: card {} [{}] {:04x}:{:04x} \"{}\" ({}, {} pb, {} cap)",
        card_no, card_id, dev.vid, dev.pid, dev.name, uac_ver, playbacks.len(), captures.len()
    );
}

/// Probe any USB devices already enumerated before `sound::init()`.
pub fn probe() {
    for dev in usb::devices() {
        probe_device(&dev);
    }
}

/// Cleanly tear down streams and unregister the ALSA card for a hot-unplugged USB slot.
pub fn disconnect(slot: u8) {
    PROBED_SLOTS.lock().retain(|&s| s != slot);
    let mut removed: Vec<Arc<UsbAudioStream>> = Vec::new();
    {
        let mut active = ACTIVE_STREAMS.lock();
        let mut i = 0;
        while i < active.len() {
            if active[i].cfg.slot == slot {
                removed.push(active.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }
    let mut cards_to_remove: Vec<u32> = Vec::new();
    for st in removed {
        st.disconnected.store(true, Ordering::Release);
        let dci = {
            let mut r = st.run.lock();
            r.running = false;
            r.inflight.clear();
            let d = r.dci;
            r.dci = 0;
            d
        };
        if dci != 0 {
            st.cfg.xhci.unregister_async_cb(slot, dci);
        }
        if let Some(sub) = st.sub.try_get() {
            sub.disconnect();
        }
        if !cards_to_remove.contains(&st.card_no) {
            cards_to_remove.push(st.card_no);
        }
    }
    for card_no in cards_to_remove {
        super::unregister_card(card_no);
        crate::println!("usb-audio: unregistered card {} (slot {})", card_no, slot);
    }
}
