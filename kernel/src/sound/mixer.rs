//! Kernel software PCM mixer (`FerriteMix`), providing multi-client playback
//! mixing over any single-substream hardware ALSA device (USB Audio, HDA,
//! virtio-snd) without breaking Linux's exclusive-open ABI on hardware nodes.
//!
//! Exposes 8 concurrent playback subdevices (`48000 Hz`, 2ch, `S16_LE`) on
//! card `[FerriteMix]`. When one or more subdevices are active, a dedicated
//! `ferrite-mix` kthread acquires the target hardware playback substream,
//! mixes all running clients in `i32` with saturation clamping, and releases
//! the hardware stream after a short idle grace period.
#![deny(unsafe_code)]

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use crate::errno::*;
use crate::fs::{alloc_ino, File, Inode, IoBuf, IoSrc, Stat, S_IFREG};
use crate::sync::{Once, SpinLock};
use crate::task::wait::{wait_until, WaitQueue};
use super::params::{
    self, Constraints, Hw, FORMAT_S16_LE, FORMAT_S32_LE, INFO_INTERLEAVED, INFO_MMAP,
    INFO_MMAP_VALID, INFO_PAUSE, KNOWN_RATES,
};
use super::pcm::{Backend, Meta, Ring, Setup, Substream, Trigger};
use super::{Card, Pcm, PLAYBACK};

const MIX_CHANNELS: usize = 8;
const MIX_RATE: u32 = 48_000;
const MIX_CH: u32 = 2;
const MIX_FRAME_BYTES: usize = 4; // S16_LE * 2ch
const HW_PERIOD_FRAMES: usize = 512; // 10.67 ms at 48 kHz
const HW_PERIODS: u32 = 4; // 42.67 ms hardware ring
const IDLE_GRACE_NS: u64 = 150_000_000; // 150 ms before releasing HW stream

struct ChanState {
    running: bool,
    ring: Option<Arc<Ring>>,
    buffer_frames: usize,
    period_frames: usize,
    hw_frame_pos: usize,
    period_acc: usize,
}

impl ChanState {
    const fn new() -> Self {
        Self {
            running: false,
            ring: None,
            buffer_frames: 0,
            period_frames: 0,
            hw_frame_pos: 0,
            period_acc: 0,
        }
    }
}

struct MixChannel {
    sub: Once<Arc<Substream>>,
    st: SpinLock<ChanState>,
    ptr_frames: AtomicUsize,
}

impl MixChannel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sub: Once::new(),
            st: SpinLock::new(ChanState::new()),
            ptr_frames: AtomicUsize::new(0),
        })
    }
}

static CHANNELS: Once<Vec<Arc<MixChannel>>> = Once::new();
static ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
static MIX_WQ: WaitQueue = WaitQueue::new();
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
/// Optional manual override `(card, device)` set via `/proc/asound/mix_target`.
static TARGET_OVERRIDE: SpinLock<Option<(u32, u32)>> = SpinLock::new(None);
/// Generation bumped whenever `/proc/asound/mix_target` changes so the worker re-targets.
static TARGET_GEN: AtomicUsize = AtomicUsize::new(0);
/// Master playback volume (`0..=100` percent) and mute flag for `FerriteMix`.
static MASTER_VOL: AtomicUsize = AtomicUsize::new(100);
static MASTER_MUTED: AtomicBool = AtomicBool::new(false);

pub fn master_volume() -> u32 {
    MASTER_VOL.load(Ordering::Acquire).min(100) as u32
}

pub fn set_master_volume(pct: u32) {
    MASTER_VOL.store(pct.min(100) as usize, Ordering::Release);
}

pub fn master_muted() -> bool {
    MASTER_MUTED.load(Ordering::Acquire)
}

pub fn set_master_muted(muted: bool) {
    MASTER_MUTED.store(muted, Ordering::Release);
}

/// Convert master percentage (`0..=100`) and mute flag to Q16 linear gain (`0..=65536`)
/// using a natural perceptual quadratic taper (`(pct/100)^2`).
fn master_gain_q16() -> u32 {
    if MASTER_MUTED.load(Ordering::Acquire) {
        return 0;
    }
    let pct = MASTER_VOL.load(Ordering::Acquire).min(100) as u64;
    if pct == 0 {
        0
    } else if pct >= 100 {
        65_536
    } else {
        ((pct * pct * 65_536 + 5_000) / 10_000) as u32
    }
}

fn rate_48k_mask() -> u32 {
    let idx = KNOWN_RATES.iter().position(|&r| r == MIX_RATE).unwrap_or(7);
    1u32 << idx
}

fn ensure_worker() {
    if WORKER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        crate::task::kthread::spawn("ferrite-mix", mixer_worker);
    }
}

impl Backend for MixChannel {
    fn hw(&self) -> Hw {
        Hw {
            info: INFO_MMAP | INFO_MMAP_VALID | INFO_INTERLEAVED | INFO_PAUSE,
            formats: 1u64 << FORMAT_S16_LE,
            subformats: 0,
            rates: rate_48k_mask(),
            rate_min: MIX_RATE,
            rate_max: MIX_RATE,
            channels_min: MIX_CH,
            channels_max: MIX_CH,
            buffer_bytes_max: 128 * 1024,
            period_bytes_min: 1024,
            period_bytes_max: 32 * 1024,
            periods_min: 2,
            periods_max: 32,
            fifo_size: 0,
        }
    }

    fn nonatomic(&self) -> bool { false }

    fn constrain(&self, c: &mut Constraints) {
        c.integer(params::PERIODS);
    }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        if s.format != FORMAT_S16_LE || s.channels != MIX_CH || s.rate != MIX_RATE {
            return Err(EINVAL);
        }
        let mut g = self.st.lock();
        g.ring = Some(s.ring.clone());
        g.buffer_frames = s.buffer_bytes / MIX_FRAME_BYTES;
        g.period_frames = (s.period_bytes / MIX_FRAME_BYTES).max(1);
        g.hw_frame_pos = 0;
        g.period_acc = 0;
        self.ptr_frames.store(0, Ordering::Release);
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        let was_running = {
            let mut g = self.st.lock();
            let r = core::mem::replace(&mut g.running, false);
            g.ring = None;
            g.buffer_frames = 0;
            g.period_frames = 0;
            g.hw_frame_pos = 0;
            g.period_acc = 0;
            r
        };
        if was_running {
            ACTIVE_COUNT.fetch_sub(1, Ordering::AcqRel);
            MIX_WQ.wake_all();
        }
        self.ptr_frames.store(0, Ordering::Release);
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        let was_running = {
            let mut g = self.st.lock();
            let r = core::mem::replace(&mut g.running, false);
            g.hw_frame_pos = 0;
            g.period_acc = 0;
            r
        };
        if was_running {
            ACTIVE_COUNT.fetch_sub(1, Ordering::AcqRel);
        }
        self.ptr_frames.store(0, Ordering::Release);
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                ensure_worker();
                let mut g = self.st.lock();
                if !g.running {
                    g.running = true;
                    ACTIVE_COUNT.fetch_add(1, Ordering::AcqRel);
                    drop(g);
                    MIX_WQ.wake_all();
                }
            }
            Trigger::Stop | Trigger::PausePush => {
                let mut g = self.st.lock();
                if g.running {
                    g.running = false;
                    ACTIVE_COUNT.fetch_sub(1, Ordering::AcqRel);
                    drop(g);
                    MIX_WQ.wake_all();
                }
            }
        }
        Ok(())
    }

    fn pointer(&self) -> usize {
        self.ptr_frames.load(Ordering::Acquire)
    }
}

fn contains_icase(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() { return false }
    h.windows(n.len()).any(|w| {
        w.iter().zip(n.iter()).all(|(&a, &b)| a.to_ascii_lowercase() == b.to_ascii_lowercase())
    })
}

fn target_rank(card: &Card, pcm: &Pcm) -> u32 {
    if card.driver == "FerriteMix" { return 0 }
    if pcm.streams[PLAYBACK].is_empty() { return 0 }
    let is_mic_or_cam = contains_icase(&card.id, "mic")
        || contains_icase(&card.shortname, "mic")
        || contains_icase(&card.shortname, "camera")
        || contains_icase(&card.shortname, "webcam");
    let mut rank = if card.driver == "USB-Audio" {
        if is_mic_or_cam { 20 } else { 40 }
    } else if card.driver == "virtio-snd" {
        35
    } else if card.driver == "HDA-Intel" {
        if card.id == "NVidia" { 10 } else { 30 }
    } else {
        15
    };
    // Prefer Speaker device 0 over Headphones/SPDIF on multi-PCM cards
    if pcm.device == 0 { rank += 5; }
    if contains_icase(&pcm.name, "speaker") { rank += 3; }
    rank
}

fn pick_target_substream() -> Option<(u32, u32, Arc<Substream>)> {
    let cards = super::cards_snapshot();
    if let Some((want_c, want_d)) = *TARGET_OVERRIDE.lock() {
        for c in &cards {
            if c.number == want_c && c.driver != "FerriteMix" {
                for p in &c.pcms {
                    if p.device == want_d {
                        if let Some(sub) = p.streams[PLAYBACK].first() {
                            return Some((c.number, p.device, sub.clone()));
                        }
                    }
                }
            }
        }
    }
    let mut best: Option<(u32, u32, u32, Arc<Substream>)> = None;
    for c in &cards {
        for p in &c.pcms {
            let r = target_rank(c, p);
            if r == 0 { continue }
            let Some(sub) = p.streams[PLAYBACK].first() else { continue };
            let replace = match &best {
                None => true,
                Some((br, _, _, _)) => r > *br,
            };
            if replace {
                best = Some((r, c.number, p.device, sub.clone()));
            }
        }
    }
    best.map(|(_, c, d, s)| (c, d, s))
}

fn mix_chunk_into(accum: &mut [i32], frames: usize) {
    let samples = frames * MIX_CH as usize;
    accum[..samples].fill(0);
    let mut tmp = [0u8; HW_PERIOD_FRAMES * MIX_FRAME_BYTES];
    let mut to_notify: Vec<Arc<Substream>> = Vec::new();
    let Some(chans) = CHANNELS.try_get() else { return };

    for ch in chans.iter() {
        let (ring, buf_frames, read_pos, period_frames) = {
            let g = ch.st.lock();
            if !g.running || g.buffer_frames == 0 { continue }
            let Some(ring) = g.ring.clone() else { continue };
            (ring, g.buffer_frames, g.hw_frame_pos, g.period_frames)
        };
        let queued = ch
            .sub
            .try_get()
            .map(|s| s.mix_client_queued() as usize)
            .unwrap_or(0);
        let valid = queued.min(frames);
        if valid > 0 {
            let nbytes = valid * MIX_FRAME_BYTES;
            ring.read_wrap(read_pos * MIX_FRAME_BYTES, &mut tmp[..nbytes]);
            for i in 0..(valid * MIX_CH as usize) {
                let s = i16::from_le_bytes([tmp[i * 2], tmp[i * 2 + 1]]) as i32;
                accum[i] += s;
            }
        }
        let notify = {
            let mut g = ch.st.lock();
            if !g.running || g.buffer_frames != buf_frames { continue }
            g.hw_frame_pos = (g.hw_frame_pos + frames) % buf_frames;
            ch.ptr_frames.store(g.hw_frame_pos, Ordering::Release);
            g.period_acc += frames;
            if g.period_acc >= period_frames {
                g.period_acc %= period_frames;
                true
            } else {
                false
            }
        };
        if notify {
            if let Some(sub) = ch.sub.try_get() {
                to_notify.push(sub.clone());
            }
        }
    }

    for sub in to_notify {
        sub.period_elapsed();
    }
}

fn encode_mixed(accum: &[i32], frames: usize, hw_fmt: u32, out: &mut [u8]) -> usize {
    let samples = frames * MIX_CH as usize;
    let gain = master_gain_q16() as i64;
    if hw_fmt == FORMAT_S32_LE {
        for i in 0..samples {
            let scaled = if gain == 0 {
                0
            } else if gain == 65_536 {
                accum[i]
            } else {
                ((accum[i] as i64 * gain) >> 16) as i32
            };
            let clamped = scaled.clamp(i16::MIN as i32, i16::MAX as i32);
            let s32 = clamped << 16;
            out[i * 4..i * 4 + 4].copy_from_slice(&s32.to_le_bytes());
        }
        samples * 4
    } else {
        for i in 0..samples {
            let scaled = if gain == 0 {
                0
            } else if gain == 65_536 {
                accum[i]
            } else {
                ((accum[i] as i64 * gain) >> 16) as i32
            };
            let clamped = scaled.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            out[i * 2..i * 2 + 2].copy_from_slice(&clamped.to_le_bytes());
        }
        samples * 2
    }
}

fn mixer_worker() {
    let mut accum = [0i32; HW_PERIOD_FRAMES * MIX_CH as usize];
    let mut out_buf = [0u8; HW_PERIOD_FRAMES * MIX_CH as usize * 4];

    loop {
        let _ = wait_until(&[&MIX_WQ], None, || {
            if ACTIVE_COUNT.load(Ordering::Acquire) > 0 { Some(()) } else { None }
        });

        let gen_start = TARGET_GEN.load(Ordering::Acquire);
        let Some((_card, _dev, hw_sub)) = pick_target_substream() else {
            // No hardware playback target yet: pace virtual channels on the system clock
            // so clients do not hang even in headless environments.
            let dl = crate::time::now() + 10_666_667;
            let _ = wait_until(&[&MIX_WQ], Some(dl), || None::<()>);
            mix_chunk_into(&mut accum, HW_PERIOD_FRAMES);
            continue;
        };

        if hw_sub.mix_open().is_err() {
            // Hardware busy (direct hw:C,D user): wait briefly and retry
            let dl = crate::time::now() + 20_000_000;
            let _ = wait_until(&[&MIX_WQ], Some(dl), || None::<()>);
            continue;
        }

        let hw_caps = hw_sub.mix_hw();
        let hw_fmt = if (hw_caps.formats & (1u64 << FORMAT_S16_LE)) != 0 {
            FORMAT_S16_LE
        } else if (hw_caps.formats & (1u64 << FORMAT_S32_LE)) != 0 {
            FORMAT_S32_LE
        } else {
            hw_sub.mix_close();
            let dl = crate::time::now() + 50_000_000;
            let _ = wait_until(&[&MIX_WQ], Some(dl), || None::<()>);
            continue;
        };

        if hw_sub
            .mix_setup(hw_fmt, MIX_CH, MIX_RATE, HW_PERIOD_FRAMES as u64, HW_PERIODS)
            .is_err()
        {
            hw_sub.mix_close();
            let dl = crate::time::now() + 50_000_000;
            let _ = wait_until(&[&MIX_WQ], Some(dl), || None::<()>);
            continue;
        }

        // Prime two periods so the hardware DMA starts smoothly immediately
        for _ in 0..2 {
            mix_chunk_into(&mut accum, HW_PERIOD_FRAMES);
            let nbytes = encode_mixed(&accum, HW_PERIOD_FRAMES, hw_fmt, &mut out_buf);
            if hw_sub.mix_write(&out_buf[..nbytes], HW_PERIOD_FRAMES as u64).is_err() {
                break;
            }
        }

        let mut idle_since: Option<u64> = None;
        loop {
            if TARGET_GEN.load(Ordering::Acquire) != gen_start {
                break;
            }
            if ACTIVE_COUNT.load(Ordering::Acquire) == 0 {
                let now = crate::time::now();
                let start = *idle_since.get_or_insert(now);
                if now.saturating_sub(start) >= IDLE_GRACE_NS {
                    break;
                }
            } else {
                idle_since = None;
            }

            let avail = hw_sub.mix_wait_space(HW_PERIOD_FRAMES as u64, 25_000_000);
            if avail == 0 {
                continue;
            }
            let mut left = avail.min(HW_PERIOD_FRAMES as u64 * 2) as usize;
            let mut failed = false;
            while left >= HW_PERIOD_FRAMES {
                mix_chunk_into(&mut accum, HW_PERIOD_FRAMES);
                let nbytes = encode_mixed(&accum, HW_PERIOD_FRAMES, hw_fmt, &mut out_buf);
                match hw_sub.mix_write(&out_buf[..nbytes], HW_PERIOD_FRAMES as u64) {
                    Ok(0) => break,
                    Ok(_) => left -= HW_PERIOD_FRAMES,
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if failed {
                break;
            }
        }

        hw_sub.mix_close();
    }
}

/// Writable `/proc/asound/mix_target` (`"auto"` or `"<card>,<dev>"`).
struct MixTargetFile {
    ino: u64,
}

impl Inode for MixTargetFile {
    fn stat(&self) -> Stat {
        Stat { dev: 4, ino: self.ino, mode: S_IFREG | 0o666, nlink: 1, blksize: 4096, ..Default::default() }
    }
    fn kind(&self) -> u32 { S_IFREG }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let ov = *TARGET_OVERRIDE.lock();
        let s = match ov {
            Some((c, d)) => format!("{},{}\n", c, d),
            None => match pick_target_substream() {
                Some((c, d, _)) => format!("auto ({},{})\n", c, d),
                None => String::from("auto (none)\n"),
            },
        };
        let b = s.as_bytes();
        if off as usize >= b.len() { return Ok(0) }
        let slice = &b[off as usize..];
        let n = slice.len().min(buf.len());
        buf.put(0, &slice[..n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        let mut raw = [0u8; 64];
        let n = src.len().min(raw.len());
        src.get(0, &mut raw[..n])?;
        let text = core::str::from_utf8(&raw[..n]).map_err(|_| EINVAL)?.trim();
        if text.is_empty() || text == "auto" {
            *TARGET_OVERRIDE.lock() = None;
            TARGET_GEN.fetch_add(1, Ordering::AcqRel);
            MIX_WQ.wake_all();
            return Ok(n);
        }
        let Some((cs, ds)) = text.split_once(',') else { return Err(EINVAL) };
        let c: u32 = cs.trim().parse().map_err(|_| EINVAL)?;
        let d: u32 = ds.trim().parse().map_err(|_| EINVAL)?;
        *TARGET_OVERRIDE.lock() = Some((c, d));
        TARGET_GEN.fetch_add(1, Ordering::AcqRel);
        MIX_WQ.wake_all();
        Ok(n)
    }
    fn truncate(&self, _size: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
}

/// Writable `/proc/asound/mix_volume` (`"<0..100> [muted]"`, `"mute"`, `"unmute"`, `"toggle"`, `"+N"`, `"-N"`).
struct MixVolumeFile {
    ino: u64,
}

impl Inode for MixVolumeFile {
    fn stat(&self) -> Stat {
        Stat { dev: 4, ino: self.ino, mode: S_IFREG | 0o666, nlink: 1, blksize: 4096, ..Default::default() }
    }
    fn kind(&self) -> u32 { S_IFREG }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let vol = master_volume();
        let muted = master_muted();
        let s = if muted {
            format!("{} muted\n", vol)
        } else {
            format!("{}\n", vol)
        };
        let b = s.as_bytes();
        if off as usize >= b.len() { return Ok(0) }
        let slice = &b[off as usize..];
        let n = slice.len().min(buf.len());
        buf.put(0, &slice[..n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        let mut raw = [0u8; 64];
        let n = src.len().min(raw.len());
        src.get(0, &mut raw[..n])?;
        let text = core::str::from_utf8(&raw[..n]).map_err(|_| EINVAL)?.trim();
        if text.is_empty() {
            return Ok(n);
        }
        let mut parts = text.split_whitespace();
        let first = parts.next().ok_or(EINVAL)?;
        if first.eq_ignore_ascii_case("mute") || first.eq_ignore_ascii_case("off") {
            set_master_muted(true);
            return Ok(n);
        }
        if first.eq_ignore_ascii_case("unmute") || first.eq_ignore_ascii_case("on") {
            set_master_muted(false);
            return Ok(n);
        }
        if first.eq_ignore_ascii_case("toggle") {
            set_master_muted(!master_muted());
            return Ok(n);
        }
        let next_vol = if let Some(rest) = first.strip_prefix('+') {
            let delta: u32 = rest.trim_end_matches('%').parse().map_err(|_| EINVAL)?;
            master_volume().saturating_add(delta).min(100)
        } else if let Some(rest) = first.strip_prefix('-') {
            let delta: u32 = rest.trim_end_matches('%').parse().map_err(|_| EINVAL)?;
            master_volume().saturating_sub(delta)
        } else {
            let v: u32 = first.trim_end_matches('%').parse().map_err(|_| EINVAL)?;
            v.min(100)
        };
        set_master_volume(next_vol);
        if let Some(flag) = parts.next() {
            if flag.eq_ignore_ascii_case("mute")
                || flag.eq_ignore_ascii_case("muted")
                || flag.eq_ignore_ascii_case("off")
            {
                set_master_muted(true);
            } else if flag.eq_ignore_ascii_case("unmute") || flag.eq_ignore_ascii_case("on") {
                set_master_muted(false);
            }
        } else {
            set_master_muted(false);
        }
        Ok(n)
    }
    fn truncate(&self, _size: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
}

/// Register the virtual `[FerriteMix]` card with 8 concurrent playback subdevices.
pub fn init() {
    let card_no = super::next_card_number();
    let mut chans = Vec::with_capacity(MIX_CHANNELS);
    let mut subs = Vec::with_capacity(MIX_CHANNELS);

    for i in 0..MIX_CHANNELS {
        let ch = MixChannel::new();
        let meta = Meta {
            card: card_no,
            device: 0,
            subdevice: i as u32,
            subdevices_count: MIX_CHANNELS as u32,
            stream: PLAYBACK,
            id: "FerriteMix".into(),
            name: "Ferrite Software Mixer".into(),
            subname: format!("subdevice #{}", i),
            dev_class: 0,
            dev_subclass: 0,
        };
        let sub = Substream::new(meta, ch.clone());
        ch.sub.set(sub.clone());
        chans.push(ch);
        subs.push(sub);
    }

    CHANNELS.set(chans);
    let pcm = Pcm {
        device: 0,
        id: "FerriteMix".into(),
        name: "Ferrite Software Mixer".into(),
        dev_class: 0,
        dev_subclass: 0,
        streams: [subs, Vec::new()],
    };
    super::register_card(Card {
        number: card_no,
        id: "FerriteMix".into(),
        driver: "FerriteMix".into(),
        shortname: "Ferrite Software Mixer".into(),
        longname: "Ferrite Kernel Software PCM Mixer (8 channels)".into(),
        mixername: "FerriteMix Software Master".into(),
        components: String::new(),
        pcms: alloc::vec![pcm],
    });
    super::register_asound_entry(b"mix_target", Arc::new(MixTargetFile { ino: alloc_ino() }));
    super::register_asound_entry(b"mix_volume", Arc::new(MixVolumeFile { ino: alloc_ino() }));
}
