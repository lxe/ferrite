//! virtio-sound (PCI 1af4:1059): PCM playback and capture streams.
//!
//! At probe the driver asks the device for its streams (R_PCM_INFO) and
//! turns each into a PCM substream with Linux's virtio-snd capabilities, so
//! alsa-lib sees the same configuration space as on Linux.
//!
//! Data moves the way Linux's driver moves it: the ring buffer is split into
//! periods and each period is one I/O message on the tx (rx) queue: a
//! virtio_snd_pcm_xfer header, the period's bytes, a status word. START
//! queues every period in ring order; each completion advances the
//! hardware position by one period, tells the PCM core, and queues the next
//! period again while the stream runs. The device reports nothing finer than
//! completed periods, so the position moves in period steps. QEMU copies a
//! message's data when it starts playing it, not when it is queued, so a
//! period re-queued right after it completed carries whatever the
//! application writes into it before the device gets round to it.
//!
//! Memory safety against the device: every queued message holds a
//! reference to the ring it points into (`Tok::ring`), so a ring cannot be
//! freed while the device may still read or write it. Whether a stream may
//! queue (`xfer`) is changed and tested under the queue's lock, so once a
//! stop has been issued no further message reaches the device.
//!
//! No interrupt-context path waits for the device: STOP (the only request
//! sent from interrupt context) is queued without waiting, and synchronous
//! control requests poll for their answer with no spinlock held.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use crate::errno::*;
use crate::mm::{frame, p2v};
use crate::sync::{Once, SpinLock};
use crate::task::wait::{wait_until, WaitQueue};
use crate::virtio::{Queue, Transport, F_VERSION_1};
use super::params::{self, Constraints, Hw};
use super::pcm::{Backend, Meta, Ring, Setup, Substream, Trigger};
use super::{Card, Mutex, Pcm, CAPTURE, PLAYBACK};

const R_PCM_INFO: u32 = 0x0100;
const R_PCM_SET_PARAMS: u32 = 0x0101;
const R_PCM_PREPARE: u32 = 0x0102;
const R_PCM_RELEASE: u32 = 0x0103;
const R_PCM_START: u32 = 0x0104;
const R_PCM_STOP: u32 = 0x0105;
const S_OK: u32 = 0x8000;
const S_IO_ERR: u32 = 0x8003;

const Q_CONTROL: u16 = 0;
const Q_TX: u16 = 2;
const Q_RX: u16 = 3;
const NO_VECTOR: u16 = 0xffff;
/// offset of the asynchronous STOP request in a stream's header page
const STOP_SLOT: u64 = 2048;
/// PCM device numbers that fit Linux's static minors (8 per direction per card)
const MAX_PCM_DEVICES: u32 = 8;

/// VIRTIO_SND_PCM_FMT_* -> ALSA format
const V2A_FORMAT: [u32; 25] = [22, 20, 21, 0, 1, 2, 4, 40, 42, 36, 38, 32, 34, 25, 27, 6, 8, 10, 12, 14, 16, 48, 49, 50, 18];
/// VIRTIO_SND_PCM_RATE_* -> (SNDRV_PCM_RATE_* bit, rate)
const V2A_RATE: [(u32, u32); 14] = [(0, 5512), (1, 8000), (2, 11025), (3, 16000), (4, 22050), (5, 32000), (6, 44100), (7, 48000),
    (8, 64000), (9, 88200), (10, 96000), (11, 176400), (12, 192000), (14, 384000)];

// Linux's virtio-snd module defaults (pcm_buffer_ms, pcm_periods_min/max, pcm_period_ms_min/max)
const BUFFER_MS: u32 = 160;
const PERIODS_MIN: u32 = 2;
const PERIODS_MAX: u32 = 16;
const PERIOD_MS_MIN: u32 = 10;
const PERIOD_MS_MAX: u32 = 80;

/// What a queued I/O message carries: its stream, its period, and a
/// reference to the ring its data descriptor points into.
struct Tok { stream: u16, period: u16, ring: Arc<Ring> }

/// One I/O virtqueue and, per descriptor head, the message it carries.
struct IoQueue { q: Queue, tok: Vec<Option<Tok>> }

/// The control virtqueue. `sync` is the synchronous request in flight
/// (its buffers belong to the device until `sync_done`).
struct Ctrl { q: Queue, sync: Option<u16>, sync_done: bool }
impl Ctrl {
    /// Collect answered requests: the synchronous one is marked done,
    /// asynchronous ones (STOP) need nothing more.
    fn reap(&mut self) {
        while let Some((id, _)) = self.q.pop() {
            if self.sync == Some(id) { self.sync_done = true; }
        }
    }
}

struct Dev {
    _t: Transport,
    ctrl: SpinLock<Ctrl>,
    /// serialises synchronous control requests (process context only)
    ctl_mutex: Mutex,
    /// one page: synchronous request at 0, its response at 2048
    ctrl_pa: u64,
    tx: SpinLock<IoQueue>,
    rx: SpinLock<IoQueue>,
    streams: Once<Vec<Arc<VStream>>>,
}

fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map(u32::from_le_bytes).unwrap_or(0)
}
fn le64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).and_then(|s| <[u8; 8]>::try_from(s).ok()).map(u64::from_le_bytes).unwrap_or(0)
}

static DEV: Once<Arc<Dev>> = Once::new();
static BAD_COMPLETION: AtomicBool = AtomicBool::new(false);

impl Dev {
    /// Send a control request and wait for the device's answer. Process
    /// context only. The answer is polled for (QEMU answers at once) with no
    /// spinlock held and interrupts enabled.
    fn ctl(&self, req: &[u8], resp_len: usize) -> KResult<Vec<u8>> {
        let _m = self.ctl_mutex.lock();
        let va = p2v(self.ctrl_pa);
        {
            let mut c = self.ctrl.lock();
            c.reap();
            // an earlier request never came back: its buffers are still the device's
            if c.sync.is_some() && !c.sync_done { return Err(EIO) }
            unsafe {
                core::ptr::copy_nonoverlapping(req.as_ptr(), va as *mut u8, req.len());
                core::ptr::write_bytes((va + 2048) as *mut u8, 0, resp_len);
            }
            let id = c.q.push(&[(self.ctrl_pa, req.len() as u32)], &[(self.ctrl_pa + 2048, resp_len as u32)]).ok_or(EBUSY)?;
            c.sync = Some(id);
            c.sync_done = false;
            c.q.kick();
        }
        let deadline = crate::time::now() + 1_000_000_000;
        loop {
            {
                let mut c = self.ctrl.lock();
                c.reap();
                if c.sync_done { c.sync = None; break }
            }
            if crate::time::now() > deadline {
                crate::println!("virtio-snd: control request {:#x} timed out", le32(req, 0));
                return Err(EIO);
            }
            core::hint::spin_loop();
        }
        let resp = unsafe { core::slice::from_raw_parts((va + 2048) as *const u8, resp_len) }.to_vec();
        match le32(&resp, 0) {
            S_OK => Ok(resp),
            S_IO_ERR => Err(EIO),
            _ => Err(EINVAL),
        }
    }
    /// Queue a request without waiting for the answer (any context, like
    /// Linux's virtsnd_ctl_msg_send_async). The device works through the
    /// control queue in order, so a later synchronous request is answered
    /// after this one has taken effect. `slot_pa` holds 8 request bytes and
    /// 4 response bytes that only this stream's STOP uses.
    fn ctl_async(&self, slot_pa: u64, req: [u8; 8]) -> KResult<()> {
        let mut c = self.ctrl.lock();
        c.reap();
        unsafe { core::ptr::copy_nonoverlapping(req.as_ptr(), p2v(slot_pa) as *mut u8, 8) };
        c.q.push(&[(slot_pa, 8)], &[(slot_pa + 8, 4)]).ok_or(EBUSY)?;
        c.q.kick();
        Ok(())
    }
    fn pcm_cmd(&self, code: u32, sid: u32) -> KResult<()> {
        let mut r = [0u8; 8];
        r[0..4].copy_from_slice(&code.to_le_bytes());
        r[4..8].copy_from_slice(&sid.to_le_bytes());
        self.ctl(&r, 4).map(|_| ())
    }
}

/// One device stream: the PCM core's backend.
struct VStream {
    idx: usize,
    sid: u32,
    dir: usize,
    hw: Hw,
    sub: Once<Arc<Substream>>,
    setup: SpinLock<Option<Setup>>,
    /// hardware position in bytes inside the ring
    pos: AtomicUsize,
    frame_bytes: AtomicUsize,
    /// next period to queue, and messages the device holds
    tail: AtomicU32,
    inflight: AtomicU32,
    /// completions feed the PCM core and re-queue periods; changed and
    /// tested only under this stream's queue lock
    xfer: AtomicBool,
    /// stopped by a trigger: RELEASE is due before the next prepare/hw_params;
    /// cleared only once the device has handed every message back
    stopped: AtomicBool,
    paused: AtomicBool,
    msg_empty: WaitQueue,
    /// per period: xfer header (stream id) at i*16, status at i*16+8;
    /// the asynchronous STOP request at STOP_SLOT
    hdr_pa: u64,
}

fn dev() -> &'static Arc<Dev> { DEV.get() }

impl VStream {
    fn queue(&self) -> &SpinLock<IoQueue> { if self.dir == PLAYBACK { &dev().tx } else { &dev().rx } }

    /// Queue periods until the device holds all of them, in ring order.
    /// Called with the queue lock held, so `xfer` cannot change meanwhile.
    fn top_up(&self, q: &mut IoQueue) {
        if !self.xfer.load(Ordering::Acquire) { return }
        let Some(s) = self.setup.lock().clone() else { return };
        let mut pushed = false;
        while self.inflight.load(Ordering::Acquire) < s.periods && q.q.num_free >= 3 {
            let i = self.tail.load(Ordering::Relaxed);
            let hdr = self.hdr_pa + i as u64 * 16;
            unsafe { core::ptr::write_volatile(p2v(hdr) as *mut u32, self.sid) };
            let data = (s.ring.pa() + i as u64 * s.period_bytes as u64, s.period_bytes as u32);
            let id = if self.dir == PLAYBACK { q.q.push(&[(hdr, 4), data], &[(hdr + 8, 8)]) } else { q.q.push(&[(hdr, 4)], &[data, (hdr + 8, 8)]) };
            let Some(id) = id else { break };
            let Some(slot) = q.tok.get_mut(id as usize) else { break };
            *slot = Some(Tok { stream: self.idx as u16, period: i as u16, ring: s.ring.clone() });
            self.inflight.fetch_add(1, Ordering::AcqRel);
            self.tail.store((i + 1) % s.periods, Ordering::Relaxed);
            pushed = true;
        }
        if pushed { q.q.kick(); }
    }

    /// A message came back from the device (interrupt context, no locks held).
    /// `written` is what the device wrote: the status, plus data for capture.
    fn complete(&self, tok: Tok, written: u32) {
        let status = unsafe { core::ptr::read_volatile(p2v(self.hdr_pa + tok.period as u64 * 16 + 8) as *const u32) };
        if status != S_OK && !BAD_COMPLETION.swap(true, Ordering::Relaxed) {
            crate::println!("virtio-snd: SID {}: I/O message status {:#x}", self.sid, status);
        }
        if let Some(s) = self.setup.lock().as_ref().filter(|s| Arc::ptr_eq(&s.ring, &tok.ring)) {
            // capture: the device says how much it wrote (virtsnd_pcm_msg_complete)
            let bytes = if self.dir == CAPTURE && written > 8 { (written as usize - 8).min(s.period_bytes) } else { s.period_bytes };
            let p = (self.pos.load(Ordering::Relaxed) + bytes) % s.buffer_bytes.max(1);
            self.pos.store(p, Ordering::Release);
        }
        drop(tok);
        let left = self.inflight.fetch_sub(1, Ordering::AcqRel) - 1;
        if self.xfer.load(Ordering::Acquire) {
            let running = self.sub.try_get().map(|sub| sub.period_elapsed()).unwrap_or(false);
            if running { self.top_up(&mut self.queue().lock()); }
        }
        if left == 0 { self.msg_empty.wake_all(); }
    }
    fn set_xfer(&self, on: bool) {
        let mut q = self.queue().lock();
        self.xfer.store(on, Ordering::Release);
        if on { self.top_up(&mut q); }
    }
}

impl Backend for VStream {
    fn hw(&self) -> Hw { self.hw }
    fn constrain(&self, c: &mut Constraints) { c.integer(params::PERIODS) }
    /// STOP goes out without waiting for the device, so the core may stop
    /// the stream from the interrupt handler the moment it finds an xrun or
    /// the end of a drain (Linux gets the same promptness from a work item).
    fn nonatomic(&self) -> bool { false }
    fn hw_params(&self, s: &Setup) -> KResult<()> {
        if self.inflight.load(Ordering::Acquire) != 0 {
            crate::println!("virtio-snd: SID {}: invalid I/O queue state", self.sid);
            return Err(EBADFD);
        }
        let vfmt = V2A_FORMAT.iter().position(|&f| f == s.format).ok_or(EINVAL)?;
        let vrate = V2A_RATE.iter().position(|&(_, r)| r == s.rate).ok_or(EINVAL)?;
        if s.frame_bytes == 0 { return Err(EINVAL) }
        let mut r = [0u8; 24];
        r[0..4].copy_from_slice(&R_PCM_SET_PARAMS.to_le_bytes());
        r[4..8].copy_from_slice(&self.sid.to_le_bytes());
        r[8..12].copy_from_slice(&(s.buffer_bytes as u32).to_le_bytes());
        r[12..16].copy_from_slice(&(s.period_bytes as u32).to_le_bytes());
        r[20] = s.channels as u8;
        r[21] = vfmt as u8;
        r[22] = vrate as u8;
        dev().ctl(&r, 4)?;
        self.frame_bytes.store(s.frame_bytes, Ordering::Relaxed);
        *self.setup.lock() = Some(s.clone());
        Ok(())
    }
    /// Messages still queued keep their own reference to the ring.
    fn hw_free(&self) -> KResult<()> {
        *self.setup.lock() = None;
        Ok(())
    }
    fn prepare(&self) -> KResult<()> {
        if self.inflight.load(Ordering::Acquire) != 0 {
            crate::println!("virtio-snd: SID {}: invalid I/O queue state", self.sid);
            return Err(EBADFD);
        }
        self.pos.store(0, Ordering::Relaxed);
        self.tail.store(0, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        dev().pcm_cmd(R_PCM_PREPARE, self.sid)
    }
    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                self.paused.store(false, Ordering::Relaxed);
                self.set_xfer(true);
                let r = dev().pcm_cmd(R_PCM_START, self.sid);
                if r.is_err() { self.set_xfer(false); }
                r
            }
            Trigger::Stop | Trigger::PausePush => {
                // after this no message is queued again until the next start
                self.set_xfer(false);
                let was_paused = self.paused.swap(t == Trigger::PausePush, Ordering::Relaxed);
                if t == Trigger::Stop { self.stopped.store(true, Ordering::Release); }
                // a paused stream is already stopped on the device
                if was_paused { return Ok(()) }
                let mut r = [0u8; 8];
                r[0..4].copy_from_slice(&R_PCM_STOP.to_le_bytes());
                r[4..8].copy_from_slice(&self.sid.to_le_bytes());
                dev().ctl_async(self.hdr_pa + STOP_SLOT, r)
            }
        }
    }
    /// virtsnd_pcm_sync_stop: RELEASE makes the device hand back every queued
    /// message. `stopped` stays set until that has happened, so a failed
    /// flush is retried by the next prepare, hw_params or close.
    ///
    /// RELEASE is sent again while messages are still out. A period re-queued
    /// by a completion just before the stop is kicked on the tx queue, and
    /// QEMU may handle the control queue's RELEASE before it takes that
    /// message off the tx queue; RELEASE flushes only what the device has
    /// taken, so the late message would sit on the stopped stream until the
    /// next RELEASE. Without the retry, every PREPARE that followed a DROP
    /// right after a period completion failed with EBADFD after waiting 1 s.
    fn sync_stop(&self) {
        if !self.stopped.load(Ordering::Acquire) { return }
        let deadline = crate::time::now() + 1_000_000_000;
        let empty = || if self.inflight.load(Ordering::Acquire) == 0 { Some(()) } else { None };
        loop {
            if let Err(e) = dev().pcm_cmd(R_PCM_RELEASE, self.sid) {
                crate::println!("virtio-snd: SID {}: RELEASE failed: {:?}", self.sid, e);
                return;
            }
            let now = crate::time::now();
            match wait_until(&[&self.msg_empty], Some((now + 20_000_000).min(deadline)), empty) {
                Ok(()) => break,
                Err(ETIMEDOUT) if now < deadline => continue,
                Err(_) => {
                    crate::println!("virtio-snd: SID {}: failed to flush I/O queue", self.sid);
                    return;
                }
            }
        }
        self.stopped.store(false, Ordering::Release);
    }
    fn pointer(&self) -> usize { self.pos.load(Ordering::Acquire) / self.frame_bytes.load(Ordering::Relaxed).max(1) }
}

fn irq() {
    let Some(d) = DEV.try_get() else { return };
    let Some(streams) = d.streams.try_get() else { return };
    for q in [&d.tx, &d.rx] {
        loop {
            let (id, written, tok) = {
                let mut g = q.lock();
                let Some((id, written)) = g.q.pop() else { break };
                // the device names the descriptor: never trust it as an index
                (id, written, g.tok.get_mut(id as usize).and_then(Option::take))
            };
            let Some(tok) = tok else {
                if !BAD_COMPLETION.swap(true, Ordering::Relaxed) { crate::println!("virtio-snd: completion for unknown descriptor {}", id); }
                continue;
            };
            match streams.get(tok.stream as usize) {
                Some(s) => s.complete(tok, written),
                None => drop(tok),
            }
        }
    }
}

/// virtsnd_pcm_build_hw. Formats with frames smaller than a byte (IMA ADPCM)
/// are left out: the byte-addressed ring cannot hold them.
fn build_hw(info: &[u8]) -> Option<Hw> {
    let formats = le64(info, 8);
    let rates = le64(info, 16);
    let (ch_min, ch_max) = (info[25] as u32, info[26] as u32);
    if ch_min == 0 || ch_min > ch_max { return None }
    let mut hw = Hw {
        info: params::INFO_MMAP | params::INFO_MMAP_VALID | params::INFO_BATCH | params::INFO_BLOCK_TRANSFER
            | params::INFO_INTERLEAVED | params::INFO_PAUSE | params::INFO_NO_REWINDS | params::INFO_SYNC_APPLPTR,
        channels_min: ch_min, channels_max: ch_max, periods_min: PERIODS_MIN, periods_max: PERIODS_MAX, ..Default::default()
    };
    let (mut smin, mut smax) = (0u32, 0u32);
    for (i, &f) in V2A_FORMAT.iter().enumerate() {
        if formats & (1 << i) == 0 { continue }
        let bits = params::phys_width(f).unwrap_or(0);
        if bits == 0 || bits % 8 != 0 { continue }
        let bytes = bits / 8;
        if smin == 0 || smin > bytes { smin = bytes; }
        if smax < bytes { smax = bytes; }
        hw.formats |= 1 << f;
    }
    for (i, &(bit, rate)) in V2A_RATE.iter().enumerate() {
        if rates & (1 << i) == 0 { continue }
        if hw.rate_min == 0 || hw.rate_min > rate { hw.rate_min = rate; }
        if hw.rate_max < rate { hw.rate_max = rate; }
        hw.rates |= 1 << bit;
    }
    if hw.formats == 0 || hw.rates == 0 { return None }
    hw.buffer_bytes_max = (smax * ch_max * BUFFER_MS * (hw.rate_max / 1000)).next_multiple_of(4096);
    hw.period_bytes_min = smin * ch_min * PERIOD_MS_MIN * (hw.rate_min / 1000);
    hw.period_bytes_max = smax * ch_max * PERIOD_MS_MAX * (hw.rate_max / 1000);
    Some(hw)
}

pub fn probe() {
    let devs = crate::pci::devices();
    let Some(pci) = devs.iter().find(|d| d.vendor == 0x1af4 && d.device == 0x1059).cloned() else { return };
    // Linux names virtio devices virtio0, virtio1, ... in probe order
    let vidx = devs.iter().take_while(|d| !Arc::ptr_eq(d, &pci)).filter(|d| d.vendor == 0x1af4 && (0x1000..0x107f).contains(&d.device)).count();
    let Some(t) = Transport::new(pci.clone()) else { crate::println!("virtio-snd: no modern interface"); return };
    if t.negotiate(F_VERSION_1).is_none() { crate::println!("virtio-snd: feature negotiation failed"); return }
    let nstreams = unsafe { core::ptr::read_volatile((t.device + 4) as *const u32) } as usize;
    let Some(vec) = crate::irq::alloc_msi(irq) else { return };
    if !pci.enable_msix(&[vec]) { crate::println!("virtio-snd: no MSI-X"); return }
    t.config_msix(NO_VECTOR);
    let (Some(ctrl), Some(tx), Some(rx)) = (t.queue(Q_CONTROL, 64, NO_VECTOR), t.queue(Q_TX, 256, 0), t.queue(Q_RX, 256, 0)) else {
        crate::println!("virtio-snd: queue setup failed"); return
    };
    let Some(cpfn) = frame::alloc_zeroed() else { return };
    let (txn, rxn) = (tx.size() as usize, rx.size() as usize);
    t.ready();
    let none = |n: usize| (0..n).map(|_| None).collect::<Vec<Option<Tok>>>();
    let d = Arc::new(Dev { _t: t, ctrl: SpinLock::new(Ctrl { q: ctrl, sync: None, sync_done: false }), ctl_mutex: Mutex::new(),
        ctrl_pa: (cpfn as u64) << 12, tx: SpinLock::new(IoQueue { q: tx, tok: none(txn) }), rx: SpinLock::new(IoQueue { q: rx, tok: none(rxn) }),
        streams: Once::new() });
    DEV.set(d.clone());

    // R_PCM_INFO for all streams (32 bytes each; the response page holds 63)
    let n = nstreams.min(63);
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&R_PCM_INFO.to_le_bytes());
    req[8..12].copy_from_slice(&(n as u32).to_le_bytes());
    req[12..16].copy_from_slice(&32u32.to_le_bytes());
    let info = match d.ctl(&req, 4 + 32 * n) { Ok(r) => r, Err(e) => { crate::println!("virtio-snd: PCM_INFO failed: {:?}", e); return } };
    let card_no = super::next_card_number();
    let mut streams = Vec::new();
    let mut pcms: Vec<Pcm> = Vec::new();
    for i in 0..n {
        let inf = &info[4 + 32 * i..4 + 32 * (i + 1)];
        let Some(hw) = build_hw(inf) else { crate::println!("virtio-snd: SID {}: unusable stream", i); continue };
        let nid = le32(inf, 0);
        if nid >= MAX_PCM_DEVICES { crate::println!("virtio-snd: SID {}: PCM device {} has no minor number", i, nid); continue }
        let dir = if inf[24] == 0 { PLAYBACK } else { CAPTURE };
        let Some(hpfn) = frame::alloc_zeroed() else { return };
        let vs = Arc::new(VStream { idx: streams.len(), sid: i as u32, dir, hw, sub: Once::new(), setup: SpinLock::new(None),
            pos: AtomicUsize::new(0), frame_bytes: AtomicUsize::new(1), tail: AtomicU32::new(0), inflight: AtomicU32::new(0),
            xfer: AtomicBool::new(false), stopped: AtomicBool::new(false), paused: AtomicBool::new(false), msg_empty: WaitQueue::new(),
            hdr_pa: (hpfn as u64) << 12 });
        // one PCM device per HDA function node id, numbered by it (snd_pcm_new(card, id, nid, ...))
        let pi = match pcms.iter().position(|p| p.device == nid) {
            Some(x) => x,
            None => {
                pcms.push(Pcm { device: nid, id: "virtio-snd".into(), name: alloc::format!("VirtIO PCM {}", nid), dev_class: 0, dev_subclass: 0, streams: [Vec::new(), Vec::new()] });
                pcms.len() - 1
            }
        };
        if !pcms[pi].streams[dir].is_empty() { crate::println!("virtio-snd: SID {}: only one substream per direction", i); continue }
        let meta = Meta { card: card_no, device: nid, subdevice: 0, subdevices_count: 1, stream: dir, id: "virtio-snd".into(), name: alloc::format!("VirtIO PCM {}", nid),
            subname: "subdevice #0".into(), dev_class: 0, dev_subclass: 0 };
        let sub = Substream::new(meta, vs.clone());
        vs.sub.set(sub.clone());
        pcms[pi].streams[dir].push(sub);
        crate::println!("virtio-snd: SID {} {} nid {} formats {:#x} rates {:#x} channels {}-{}", i,
            if dir == PLAYBACK { "playback" } else { "capture" }, nid, hw.formats, hw.rates, hw.channels_min, hw.channels_max);
        streams.push(vs);
    }
    d.streams.set(streams);
    let shortname = "VirtIO SoundCard";
    super::register_card(Card {
        number: card_no,
        id: super::card_id_from_name(shortname),
        driver: "virtio-snd".into(),
        shortname: shortname.into(),
        longname: alloc::format!("{} at pci/{}/virtio{}", shortname, pci.name(), vidx),
        mixername: alloc::string::String::new(),
        components: alloc::string::String::new(),
        pcms,
    });
    crate::println!("virtio-snd: {} msi {} card {}", pci.name(), vec, card_no);
}
