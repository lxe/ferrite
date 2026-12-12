//! Intel High Definition Audio (HDA 1.0a) driver plugging into `sound::pcm::Backend`.
//!
//! Works on both QEMU (`-device ich9-intel-hda -device hda-output/hda-duplex`)
//! and bare-metal Intel chipsets (e.g. Intel 600-Series Z690 `8086:7ad0`):
//! - GCTL reset + STATESTS codec discovery + CORB/RIRB verb engine
//! - AFG widget graph walk (Output Pin Complex -> Mixer/Selector -> Audio Output DAC)
//!   with D0 power-on, amp unmute, Pin OUT_EN/HP_EN, and EAPD enable
//! - Cyclic BDL DMA + LPIB `pointer()` + MSI IOC period interrupts
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicUsize, Ordering};
use crate::errno::*;
use crate::mm::{frame, p2v};
use crate::sync::{Once, SleepMutex, SpinLock};
use super::params::{self, Constraints, Hw};
use super::pcm::{Backend, Meta, Ring, Setup, Substream, Trigger};
use super::{Card, Pcm, PLAYBACK};

// HDA Controller Registers (BAR0)
const REG_GCAP: usize = 0x00;
const REG_GCTL: usize = 0x08;
const REG_STATESTS: usize = 0x0E;
const REG_INTCTL: usize = 0x20;
const REG_INTSTS: usize = 0x24;
const REG_CORBLBASE: usize = 0x40;
const REG_CORBUBASE: usize = 0x44;
const REG_CORBWP: usize = 0x48;
const REG_CORBRP: usize = 0x4A;
const REG_CORBCTL: usize = 0x4C;
const REG_CORBSIZE: usize = 0x4E;
const REG_RIRBLBASE: usize = 0x50;
const REG_RIRBUBASE: usize = 0x54;
const REG_RIRBWP: usize = 0x58;
const REG_RINTCNT: usize = 0x5A;
const REG_RIRBCTL: usize = 0x5C;
const REG_RIRBSIZE: usize = 0x5E;

// Stream Descriptor offsets (base = 0x80 + idx * 0x20)
const SD_CTL: usize = 0x00;
const SD_STS: usize = 0x03;
const SD_LPIB: usize = 0x04;
const SD_CBL: usize = 0x08;
const SD_LVI: usize = 0x0C;
const SD_FMT: usize = 0x12;
const SD_BDPL: usize = 0x18;
const SD_BDPU: usize = 0x1C;

const SD_CTL_SRST: u32 = 1 << 0;
const SD_CTL_RUN: u32 = 1 << 1;
const SD_CTL_IOCE: u32 = 1 << 2;
const SD_CTL_FEIE: u32 = 1 << 3;
const SD_CTL_DEIE: u32 = 1 << 4;
const SD_STS_BCIS: u8 = 1 << 2;

const STREAM_TAG: u32 = 1;
const MAX_BDL: usize = 256;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BdlEntry {
    addr: u64,
    len: u32,
    ioc: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RirbEntry {
    resp: u32,
    resp_ex: u32,
}

#[inline] fn r8(base: u64, off: usize) -> u8 { unsafe { core::ptr::read_volatile((base + off as u64) as *const u8) } }
#[inline] fn w8(base: u64, off: usize, v: u8) { unsafe { core::ptr::write_volatile((base + off as u64) as *mut u8, v) } }
#[inline] fn r16(base: u64, off: usize) -> u16 { unsafe { core::ptr::read_volatile((base + off as u64) as *const u16) } }
#[inline] fn w16(base: u64, off: usize, v: u16) { unsafe { core::ptr::write_volatile((base + off as u64) as *mut u16, v) } }
#[inline] fn r32(base: u64, off: usize) -> u32 { unsafe { core::ptr::read_volatile((base + off as u64) as *const u32) } }
#[inline] fn w32(base: u64, off: usize, v: u32) { unsafe { core::ptr::write_volatile((base + off as u64) as *mut u32, v) } }

fn delay_us(us: u64) {
    let end = crate::time::now() + us * 1000;
    while crate::time::now() < end { core::hint::spin_loop(); }
}

struct CorbRirb {
    bar: u64,
    corb_va: *mut u32,
    rirb_va: *const RirbEntry,
    corb_entries: u16,
    rirb_entries: u16,
    corb_wp: u16,
    rirb_rp: u16,
}
unsafe impl Send for CorbRirb {}

impl CorbRirb {
    fn init(bar: u64) -> Option<Self> {
        // Stop CORB and RIRB DMA engines before reprogramming
        w8(bar, REG_CORBCTL, 0);
        w8(bar, REG_RIRBCTL, 0);
        for _ in 0..10_000 {
            if (r8(bar, REG_CORBCTL) & 2) == 0 && (r8(bar, REG_RIRBCTL) & 2) == 0 { break; }
            core::hint::spin_loop();
        }

        let corb_pfn = frame::alloc_zeroed()?;
        let rirb_pfn = frame::alloc_zeroed()?;
        let corb_pa = (corb_pfn as u64) << 12;
        let rirb_pa = (rirb_pfn as u64) << 12;

        let pick_sz = |cap: u8| -> (u8, u16) {
            if (cap & 0x40) != 0 { (2, 256) }
            else if (cap & 0x20) != 0 { (1, 16) }
            else { (0, 2) }
        };
        let (csel, corb_entries) = pick_sz(r8(bar, REG_CORBSIZE));
        let (rsel, rirb_entries) = pick_sz(r8(bar, REG_RIRBSIZE));

        // Program CORB
        w8(bar, REG_CORBSIZE, (r8(bar, REG_CORBSIZE) & 0xfc) | csel);
        w32(bar, REG_CORBLBASE, corb_pa as u32);
        w32(bar, REG_CORBUBASE, (corb_pa >> 32) as u32);
        w16(bar, REG_CORBRP, 0x8000);
        for _ in 0..10_000 { if (r16(bar, REG_CORBRP) & 0x8000) != 0 { break; } delay_us(1); }
        w16(bar, REG_CORBRP, 0x0000);
        for _ in 0..10_000 { if (r16(bar, REG_CORBRP) & 0x8000) == 0 { break; } delay_us(1); }
        w16(bar, REG_CORBWP, 0);

        // Program RIRB
        w8(bar, REG_RIRBSIZE, (r8(bar, REG_RIRBSIZE) & 0xfc) | rsel);
        w32(bar, REG_RIRBLBASE, rirb_pa as u32);
        w32(bar, REG_RIRBUBASE, (rirb_pa >> 32) as u32);
        w16(bar, REG_RIRBWP, 0x8000); // reset WP to 0
        w16(bar, REG_RINTCNT, 0xFF);
        w8(bar, 0x5D, 0x05); // W1C RIRBSTS (RINTFL | RIRBOIS)

        // Start DMA
        w8(bar, REG_CORBCTL, 0x02);
        w8(bar, REG_RIRBCTL, 0x02);

        Some(Self {
            bar,
            corb_va: p2v(corb_pa) as *mut u32,
            rirb_va: p2v(rirb_pa) as *const RirbEntry,
            corb_entries,
            rirb_entries,
            corb_wp: 0,
            rirb_rp: 0,
        })
    }

    fn send_raw(&mut self, cmd: u32) -> Option<u32> {
        self.corb_wp = (self.corb_wp + 1) % self.corb_entries;
        unsafe { core::ptr::write_volatile(self.corb_va.add(self.corb_wp as usize), cmd) };
        fence(Ordering::Release);
        w16(self.bar, REG_CORBWP, self.corb_wp);

        let deadline = crate::time::now() + 50_000_000; // 50 ms
        while crate::time::now() < deadline {
            let wp = r16(self.bar, REG_RIRBWP) & 0xff;
            if wp != self.rirb_rp {
                self.rirb_rp = (self.rirb_rp + 1) % self.rirb_entries;
                fence(Ordering::Acquire);
                let ent = unsafe { core::ptr::read_volatile(self.rirb_va.add(self.rirb_rp as usize)) };
                w8(self.bar, 0x5D, 0x05); // clear RIRBSTS so controller resets response counter
                // Skip unsolicited responses (bit 4 of resp_ex)
                if (ent.resp_ex & (1 << 4)) != 0 {
                    continue;
                }
                return Some(ent.resp);
            }
            core::hint::spin_loop();
        }
        None
    }

    /// 12-bit verb + 8-bit payload.
    fn verb(&mut self, cad: u8, nid: u16, verb: u16, payload: u8) -> Option<u32> {
        let cmd = ((cad as u32) << 28) | ((nid as u32) << 20) | ((verb as u32) << 8) | (payload as u32);
        self.send_raw(cmd)
    }

    /// 4-bit verb (e.g. 0x2 = Set Converter Format, 0x3 = Set Amp Gain/Mute) + 16-bit payload.
    fn verb4(&mut self, cad: u8, nid: u16, verb: u8, payload: u16) -> Option<u32> {
        let cmd = ((cad as u32) << 28) | ((nid as u32) << 20) | ((verb as u32) << 16) | (payload as u32);
        self.send_raw(cmd)
    }

    fn get_param(&mut self, cad: u8, nid: u16, param: u8) -> u32 {
        self.verb(cad, nid, 0xF00, param).unwrap_or(0)
    }

    fn conn_list(&mut self, cad: u8, nid: u16) -> Vec<u16> {
        let clen = self.get_param(cad, nid, 0x0E);
        let long = (clen & 0x80) != 0;
        let count = (clen & 0x7f) as usize;
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < count {
            let word = self.verb(cad, nid, 0xF02, i as u8).unwrap_or(0);
            if long {
                for j in 0..2 {
                    if i + j >= count { break; }
                    let raw = ((word >> (j * 16)) & 0xffff) as u16;
                    if (raw & 0x8000) != 0 {
                        if let Some(&prev) = out.last() {
                            for n in (prev + 1)..=(raw & 0x7fff) { out.push(n); }
                        }
                    } else {
                        out.push(raw & 0x7fff);
                    }
                }
                i += 2;
            } else {
                for j in 0..4 {
                    if i + j >= count { break; }
                    let raw = ((word >> (j * 8)) & 0xff) as u16;
                    if (raw & 0x80) != 0 {
                        if let Some(&prev) = out.last() {
                            for n in (prev + 1)..=(raw & 0x7f) { out.push(n); }
                        }
                    } else {
                        out.push(raw & 0x7f);
                    }
                }
                i += 4;
            }
        }
        out
    }
}

struct Widget {
    nid: u16,
    wtype: u8,
    wcap: u32,
    pincap: u32,
    cfg: u32,
    conns: Vec<u16>,
}

fn unmute_widget(cr: &mut CorbRirb, cad: u8, w: &Widget, afg_out_amp: u32, afg_in_amp: u32) {
    // Power widget to D0 if power control is supported
    if (w.wcap & (1 << 10)) != 0 {
        let _ = cr.verb(cad, w.nid, 0x705, 0x00);
    }
    // Output amp: unmute & set 0 dB gain (bits 6:0 of amp cap)
    if (w.wcap & (1 << 2)) != 0 {
        let cap = if (w.wcap & (1 << 3)) != 0 { cr.get_param(cad, w.nid, 0x12) } else { afg_out_amp };
        let gain = (cap & 0x7f) as u16;
        // verb 0x3: set_out (1<<15) | set_left (1<<13) | set_right (1<<12) | gain
        let _ = cr.verb4(cad, w.nid, 0x3, 0xB000 | gain);
    }
    // Input amp(s): unmute all inputs at 0 dB
    if (w.wcap & (1 << 1)) != 0 {
        let cap = if (w.wcap & (1 << 3)) != 0 { cr.get_param(cad, w.nid, 0x0D) } else { afg_in_amp };
        let gain = (cap & 0x7f) as u16;
        let n_in = w.conns.len().max(1).min(16);
        for idx in 0..n_in {
            // set_in (1<<14) | set_left (1<<13) | set_right (1<<12) | (idx << 8) | gain
            let _ = cr.verb4(cad, w.nid, 0x3, 0x7000 | ((idx as u16) << 8) | gain);
        }
    }
}

/// Encode ALSA `(rate, format, channels)` into Intel HDA 16-bit stream format word.
fn encode_hda_fmt(rate: u32, format: u32, channels: u32) -> KResult<u16> {
    let rate_bits: u16 = match rate {
        8000 => (0 << 14) | (0 << 11) | (5 << 8),
        11025 => (1 << 14) | (0 << 11) | (3 << 8),
        16000 => (0 << 14) | (0 << 11) | (2 << 8),
        22050 => (1 << 14) | (0 << 11) | (1 << 8),
        24000 => (0 << 14) | (0 << 11) | (1 << 8),
        32000 => (0 << 14) | (1 << 11) | (2 << 8),
        44100 => (1 << 14) | (0 << 11) | (0 << 8),
        48000 => (0 << 14) | (0 << 11) | (0 << 8),
        88200 => (1 << 14) | (1 << 11) | (0 << 8),
        96000 => (0 << 14) | (1 << 11) | (0 << 8),
        176400 => (1 << 14) | (3 << 11) | (0 << 8),
        192000 => (0 << 14) | (3 << 11) | (0 << 8),
        _ => return Err(EINVAL),
    };
    let bits: u16 = match format {
        0 | 1 => 0 << 4,                  // S8/U8 -> 8-bit
        params::FORMAT_S16_LE => 1 << 4,  // S16_LE -> 16-bit
        params::FORMAT_S32_LE => 4 << 4,  // S32_LE -> 32-bit
        _ => return Err(EINVAL),
    };
    if channels == 0 || channels > 16 { return Err(EINVAL); }
    Ok(rate_bits | bits | ((channels - 1) as u16))
}

fn build_hw(pcm_cap: u32) -> Hw {
    // Decode HDA Supported PCM Size, Rates (param 0x0A)
    let mut formats = 0u64;
    if (pcm_cap & (1 << 17)) != 0 || (pcm_cap >> 16) == 0 {
        formats |= 1u64 << params::FORMAT_S16_LE;
    }
    if (pcm_cap & (1 << 20)) != 0 {
        formats |= 1u64 << params::FORMAT_S32_LE;
    }
    if formats == 0 { formats = 1u64 << params::FORMAT_S16_LE; }

    // Map HDA rate bits R1..R11 to ALSA KNOWN_RATES indices
    const HDA_RATES: [(u32, usize, u32); 11] = [
        (1 << 0, 1, 8000),
        (1 << 1, 2, 11025),
        (1 << 2, 3, 16000),
        (1 << 3, 4, 22050),
        (1 << 4, 5, 32000),
        (1 << 5, 6, 44100),
        (1 << 6, 7, 48000),
        (1 << 7, 9, 88200),
        (1 << 8, 10, 96000),
        (1 << 9, 11, 176400),
        (1 << 10, 12, 192000),
    ];
    let mut rates = 0u32;
    let mut rmin = u32::MAX;
    let mut rmax = 0u32;
    for &(bit, idx, hz) in &HDA_RATES {
        if (pcm_cap & bit) != 0 {
            rates |= 1 << idx;
            rmin = rmin.min(hz);
            rmax = rmax.max(hz);
        }
    }
    if rates == 0 {
        rates = (1 << 6) | (1 << 7); // 44100, 48000 fallback
        rmin = 44100;
        rmax = 48000;
    }
    Hw {
        info: params::INFO_MMAP | params::INFO_MMAP_VALID | params::INFO_INTERLEAVED | params::INFO_PAUSE | params::INFO_BLOCK_TRANSFER,
        formats,
        subformats: 1 << params::SUBFORMAT_STD,
        rates,
        rate_min: rmin,
        rate_max: rmax,
        channels_min: 1,
        channels_max: 2,
        buffer_bytes_max: 1024 * 1024,
        period_bytes_min: 128,
        period_bytes_max: 512 * 1024,
        periods_min: 2,
        periods_max: MAX_BDL as u32,
        fifo_size: 0,
    }
}

struct HdaStream {
    bar: u64,
    sd_idx: usize,
    sd_base: u64,
    cad: u8,
    dac_nids: Vec<u16>,
    corb: Arc<SleepMutex<CorbRirb>>,
    bdl_pa: u64,
    bdl_va: *mut BdlEntry,
    hw: Hw,
    sub: Once<Arc<Substream>>,
    setup: SpinLock<Option<(Setup, Arc<Ring>)>>,
    buffer_bytes: AtomicUsize,
    frame_bytes: AtomicUsize,
}
unsafe impl Send for HdaStream {}
unsafe impl Sync for HdaStream {}

impl HdaStream {
    fn reset_sd(&self) {
        // Stop DMA first
        let mut ctl = r32(self.sd_base, SD_CTL);
        ctl &= !(SD_CTL_RUN | SD_CTL_IOCE | SD_CTL_FEIE | SD_CTL_DEIE);
        w32(self.sd_base, SD_CTL, ctl);
        for _ in 0..10_000 {
            if (r32(self.sd_base, SD_CTL) & SD_CTL_RUN) == 0 { break; }
            delay_us(1);
        }
        // Assert SRST
        w32(self.sd_base, SD_CTL, SD_CTL_SRST);
        for _ in 0..10_000 {
            if (r32(self.sd_base, SD_CTL) & SD_CTL_SRST) != 0 { break; }
            delay_us(1);
        }
        // Deassert SRST
        w32(self.sd_base, SD_CTL, 0);
        for _ in 0..10_000 {
            if (r32(self.sd_base, SD_CTL) & SD_CTL_SRST) == 0 { break; }
            delay_us(1);
        }
        // Clear pending status bits (BCIS | FIFOE | DESE)
        w8(self.sd_base, SD_STS, 0x1C);
    }
}

impl Backend for HdaStream {
    fn hw(&self) -> Hw { self.hw }
    fn constrain(&self, c: &mut Constraints) {
        c.integer(params::PERIODS);
    }
    fn nonatomic(&self) -> bool { false }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        let _fmt = encode_hda_fmt(s.rate, s.format, s.channels)?;
        if s.periods < 2 || (s.periods as usize) > MAX_BDL || s.frame_bytes == 0 || s.buffer_bytes == 0 {
            return Err(EINVAL);
        }
        self.buffer_bytes.store(s.buffer_bytes, Ordering::Relaxed);
        self.frame_bytes.store(s.frame_bytes, Ordering::Relaxed);
        *self.setup.lock() = Some((s.clone(), s.ring.clone()));
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        self.reset_sd();
        *self.setup.lock() = None;
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        let (s, ring) = self.setup.lock().clone().ok_or(EBADFD)?;
        let fmt = encode_hda_fmt(s.rate, s.format, s.channels)?;
        self.reset_sd();

        // Populate BDL (1 entry per period, IOC=1 on every entry)
        let periods = s.periods as usize;
        let base_pa = ring.pa();
        for i in 0..periods {
            let ent = BdlEntry {
                addr: base_pa + (i * s.period_bytes) as u64,
                len: s.period_bytes as u32,
                ioc: 1,
            };
            unsafe { core::ptr::write_volatile(self.bdl_va.add(i), ent) };
        }
        fence(Ordering::Release);

        w32(self.sd_base, SD_CBL, s.buffer_bytes as u32);
        w16(self.sd_base, SD_LVI, (periods - 1) as u16);
        w16(self.sd_base, SD_FMT, fmt);
        w32(self.sd_base, SD_BDPL, self.bdl_pa as u32);
        w32(self.sd_base, SD_BDPU, (self.bdl_pa >> 32) as u32);
        // Set stream tag (bits 23:20)
        w32(self.sd_base, SD_CTL, STREAM_TAG << 20);
        w8(self.sd_base, SD_STS, 0x1C);

        // Program codec DAC stream/channel & converter format
        let mut cr = self.corb.lock();
        for &dac in &self.dac_nids {
            let _ = cr.verb(self.cad, dac, 0x706, ((STREAM_TAG as u8) << 4) | 0);
            let _ = cr.verb4(self.cad, dac, 0x2, fmt);
        }
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                fence(Ordering::Release);
                let ctl = (STREAM_TAG << 20) | SD_CTL_RUN | SD_CTL_IOCE | SD_CTL_FEIE | SD_CTL_DEIE;
                w32(self.sd_base, SD_CTL, ctl);
            }
            Trigger::Stop | Trigger::PausePush => {
                let ctl = STREAM_TAG << 20;
                w32(self.sd_base, SD_CTL, ctl);
            }
        }
        Ok(())
    }

    fn sync_stop(&self) {
        for _ in 0..20_000 {
            if (r32(self.sd_base, SD_CTL) & SD_CTL_RUN) == 0 { break; }
            delay_us(1);
        }
        w8(self.sd_base, SD_STS, 0x1C);
    }

    fn pointer(&self) -> usize {
        let bbytes = self.buffer_bytes.load(Ordering::Relaxed);
        let fbytes = self.frame_bytes.load(Ordering::Relaxed);
        if bbytes == 0 || fbytes == 0 { return 0; }
        let lpib = r32(self.sd_base, SD_LPIB) as usize;
        (lpib % bbytes) / fbytes
    }
}

static STREAMS: SpinLock<Vec<Arc<HdaStream>>> = SpinLock::new(Vec::new());

fn hda_irq() {
    let list = STREAMS.lock().clone();
    for st in list {
        let intsts = r32(st.bar, REG_INTSTS);
        if (intsts & (1 << st.sd_idx)) == 0 { continue; }
        let sdsts = r8(st.sd_base, SD_STS);
        if (sdsts & 0x1C) != 0 {
            w8(st.sd_base, SD_STS, sdsts & 0x1C);
        }
        if (sdsts & SD_STS_BCIS) != 0 {
            if let Some(sub) = st.sub.try_get() {
                sub.period_elapsed();
            }
        }
    }
}

fn probe_one(pci: &crate::pci::Dev) {
    if !pci.bars[0].mmio || pci.bars[0].addr == 0 { return; }
    pci.enable();
    let bar = pci.map_bar(0, 0, pci.bars[0].size.max(0x4000).min(0x10000));

    let gcap = r16(bar, REG_GCAP);
    let iss = ((gcap >> 8) & 0x0f) as usize;
    let oss = ((gcap >> 12) & 0x0f) as usize;
    if oss == 0 { return; }

    // Controller Reset
    w32(bar, REG_GCTL, r32(bar, REG_GCTL) & !1);
    for _ in 0..100_000 { if (r32(bar, REG_GCTL) & 1) == 0 { break; } delay_us(1); }
    w32(bar, REG_GCTL, r32(bar, REG_GCTL) | 1);
    for _ in 0..100_000 { if (r32(bar, REG_GCTL) & 1) != 0 { break; } delay_us(1); }
    delay_us(2_000); // >= 521 us for codecs to report presence

    let statests = r16(bar, REG_STATESTS) & 0x7fff;
    if statests == 0 { return; }
    w16(bar, REG_STATESTS, statests);

    let Some(mut cr) = CorbRirb::init(bar) else { return };

    // Discover first codec with an Audio Function Group + usable Output Pin -> DAC path
    let mut found: Option<(u8, Vec<u16>, u32)> = None;
    for cad in 0..15u8 {
        if (statests & (1 << cad)) == 0 { continue; }
        let root_sub = cr.get_param(cad, 0, 0x04);
        let fg_start = ((root_sub >> 16) & 0xff) as u16;
        let fg_count = (root_sub & 0xff) as u16;
        let mut afg_nid = None;
        for fg in fg_start..fg_start + fg_count {
            if (cr.get_param(cad, fg, 0x05) & 0xff) == 0x01 {
                afg_nid = Some(fg);
                break;
            }
        }
        let Some(afg) = afg_nid else { continue };
        // Power AFG to D0
        let _ = cr.verb(cad, afg, 0x705, 0x00);
        delay_us(1_000);
        let afg_pcm = cr.get_param(cad, afg, 0x0A);
        let afg_out_amp = cr.get_param(cad, afg, 0x12);
        let afg_in_amp = cr.get_param(cad, afg, 0x0D);
        let wsub = cr.get_param(cad, afg, 0x04);
        let wstart = ((wsub >> 16) & 0xff) as u16;
        let wcount = (wsub & 0xff) as u16;

        let mut widgets: Vec<Widget> = Vec::new();
        for nid in wstart..wstart + wcount {
            let wcap = cr.get_param(cad, nid, 0x09);
            let wtype = ((wcap >> 20) & 0xf) as u8;
            let pincap = if wtype == 0x4 { cr.get_param(cad, nid, 0x0C) } else { 0 };
            let cfg = if wtype == 0x4 { cr.verb(cad, nid, 0xF1C, 0).unwrap_or(0) } else { 0 };
            let conns = if (wcap & (1 << 8)) != 0 { cr.conn_list(cad, nid) } else { Vec::new() };
            widgets.push(Widget { nid, wtype, wcap, pincap, cfg, conns });
        }

        // Find all output-capable Pin Complexes (excluding No-Connection pins) and trace to DACs
        let mut dacs: Vec<u16> = Vec::new();
        let mut pcm_cap = afg_pcm;
        for w in &widgets {
            if w.wtype != 0x4 { continue; }
            if (w.pincap & (1 << 4)) == 0 { continue; } // not output capable
            if ((w.cfg >> 30) & 3) == 1 { continue; }   // No physical connection
            // BFS backwards through Mixers/Selectors to an Audio Output DAC (wtype == 0)
            let mut stack: Vec<(u16, Vec<(u16, usize)>)> = alloc::vec![(w.nid, Vec::new())];
            let mut visited: Vec<u16> = alloc::vec![w.nid];
            let mut path_dac: Option<(u16, Vec<(u16, usize)>)> = None;
            while let Some((cur_nid, path)) = stack.pop() {
                let Some(cw) = widgets.iter().find(|x| x.nid == cur_nid) else { continue };
                if cw.wtype == 0x0 {
                    path_dac = Some((cur_nid, path));
                    break;
                }
                for (ci, &src) in cw.conns.iter().enumerate() {
                    if visited.contains(&src) { continue; }
                    visited.push(src);
                    let mut next_path = path.clone();
                    next_path.push((cur_nid, ci));
                    stack.push((src, next_path));
                }
            }
            if let Some((dac_nid, hops)) = path_dac {
                // Enable and unmute every node along the path
                if let Some(dw) = widgets.iter().find(|x| x.nid == dac_nid) {
                    unmute_widget(&mut cr, cad, dw, afg_out_amp, afg_in_amp);
                    if (dw.wcap & (1 << 4)) != 0 {
                        let dcap = cr.get_param(cad, dac_nid, 0x0A);
                        if dcap != 0 { pcm_cap = dcap; }
                    }
                }
                for (hop_nid, conn_idx) in hops {
                    if let Some(hw) = widgets.iter().find(|x| x.nid == hop_nid) {
                        unmute_widget(&mut cr, cad, hw, afg_out_amp, afg_in_amp);
                        if hw.conns.len() > 1 && hw.wtype != 0x2 {
                            let _ = cr.verb(cad, hop_nid, 0x701, conn_idx as u8);
                        }
                    }
                }
                // Enable Pin Output (bit 6) + Headphone Amp (bit 7 if supported) + EAPD (bit 1)
                let pin_ctl = 0x40u8 | if (w.pincap & (1 << 3)) != 0 { 0x80 } else { 0 };
                let _ = cr.verb(cad, w.nid, 0x707, pin_ctl);
                if (w.pincap & (1 << 16)) != 0 {
                    let _ = cr.verb(cad, w.nid, 0x70C, 0x02);
                }
                if !dacs.contains(&dac_nid) {
                    dacs.push(dac_nid);
                }
            }
        }
        if !dacs.is_empty() {
            found = Some((cad, dacs, pcm_cap));
            break;
        }
    }

    let Some((cad, dac_nids, pcm_cap)) = found else {
        crate::println!("hda: {} no active output DAC/pin path", pci.name());
        return;
    };

    let Some(vec) = crate::irq::alloc_msi(hda_irq) else { return };
    if !pci.enable_msi(vec) && !pci.enable_msix(&[vec]) {
        crate::println!("hda: {} failed to enable MSI", pci.name());
        return;
    }

    let sd_idx = iss; // First output stream descriptor
    let sd_base = bar + 0x80 + (sd_idx as u64) * 0x20;
    // Enable Global Interrupt Enable (bit 31) + Stream sd_idx interrupt
    w32(bar, REG_INTCTL, (1 << 31) | (1 << sd_idx));

    let Some(bdl_pfn) = frame::alloc_zeroed() else { return };
    let bdl_pa = (bdl_pfn as u64) << 12;
    let hw = build_hw(pcm_cap);

    let stream = Arc::new(HdaStream {
        bar,
        sd_idx,
        sd_base,
        cad,
        dac_nids: dac_nids.clone(),
        corb: Arc::new(SleepMutex::new(cr)),
        bdl_pa,
        bdl_va: p2v(bdl_pa) as *mut BdlEntry,
        hw,
        sub: Once::new(),
        setup: SpinLock::new(None),
        buffer_bytes: AtomicUsize::new(0),
        frame_bytes: AtomicUsize::new(0),
    });
    stream.reset_sd();
    STREAMS.lock().push(stream.clone());

    let (card_id, shortname) = match pci.vendor {
        0x10de => ("NVidia", "HDA NVidia"),
        0x1002 => ("Generic", "HD-Audio Generic"),
        _ => ("Intel", "HDA Intel PCH"),
    };
    let card_no = super::next_card_number();
    let meta = Meta {
        card: card_no,
        device: 0,
        subdevice: 0,
        subdevices_count: 1,
        stream: PLAYBACK,
        id: "HDA Generic".into(),
        name: "HDA Generic Analog".into(),
        subname: "subdevice #0".into(),
        dev_class: 0,
        dev_subclass: 0,
    };
    let sub = Substream::new(meta, stream.clone());
    stream.sub.set(sub.clone());

    let pcm = Pcm {
        device: 0,
        id: "HDA Generic".into(),
        name: "HDA Generic Analog".into(),
        dev_class: 0,
        dev_subclass: 0,
        streams: [alloc::vec![sub], Vec::new()],
    };
    super::register_card(Card {
        number: card_no,
        id: card_id.into(),
        driver: "HDA-Intel".into(),
        shortname: shortname.into(),
        longname: format!("{} at {:#x} irq {}", shortname, pci.bars[0].addr, vec),
        mixername: String::new(),
        components: String::new(),
        pcms: alloc::vec![pcm],
    });
    crate::println!(
        "hda: {} codec {} dac(s) {:?} sd={} msi={} card={} formats={:#x} rates={:#x}",
        pci.name(), cad, dac_nids, sd_idx, vec, card_no, hw.formats, hw.rates
    );
}

pub fn probe() {
    for pci in crate::pci::devices() {
        if pci.class == 0x040300 {
            probe_one(pci);
        }
    }
}
