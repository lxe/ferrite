//! Intel I225-V and I225-LM (igc) Ethernet: the core needed for internet traffic.
//! One RX/TX queue pair, MSI-X, checksum offload and TSO, 1500 MTU.
//! Register facts and sources: docs/research/igc/research.md; choices:
//! docs/research/igc/design.md.
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::mm::{frame, p2v};
use crate::nic::Nic;
use crate::sync::{Once, SpinLock};

// ---- registers (BAR0) ----
const CTRL: u32 = 0x0000;
const STATUS: u32 = 0x0008;
const EECD: u32 = 0x0010;
const CTRL_EXT: u32 = 0x0018;
const MDIC: u32 = 0x0020;
const ICR: u32 = 0x1500;
const IMS: u32 = 0x1508;
const IMC: u32 = 0x150C;
const EICS: u32 = 0x1520;
const EIMS: u32 = 0x1524;
const EIMC: u32 = 0x1528;
const EIAC: u32 = 0x152C;
const EIAM: u32 = 0x1530;
const GPIE: u32 = 0x1514;
const IVAR0: u32 = 0x1700;
const IVAR_MISC: u32 = 0x1740;
const RCTL: u32 = 0x0100;
const TCTL: u32 = 0x0400;
const PHPM: u32 = 0x0E14;
const EEER: u32 = 0x0E30;
const IPCNFG: u32 = 0x0E38;
const RXPBS: u32 = 0x2404;
const TXPBS: u32 = 0x3404;
const RXCSUM: u32 = 0x5000;
const RFCTL: u32 = 0x5008;
const MTA: u32 = 0x5200;
const RAL0: u32 = 0x5400;
const RAH0: u32 = 0x5404;
const MANC: u32 = 0x5820;
const SWSM: u32 = 0x5B50;
const SW_FW_SYNC: u32 = 0x5B5C;
const FCAL: u32 = 0x0028;
const FCAH: u32 = 0x002C;
const FCT: u32 = 0x0030;
const FCTTV: u32 = 0x0170;
const FCRTL: u32 = 0x2160;
const FCRTH: u32 = 0x2168;
const fn eitr(v: u32) -> u32 { 0x1680 + 4 * v }

// CTRL bits
const CTRL_FD: u32 = 1 << 0;
const CTRL_GIO_MASTER_DISABLE: u32 = 1 << 2;
const CTRL_SLU: u32 = 1 << 6;
const CTRL_SPEED_MASK: u32 = 7 << 8;
const CTRL_FRCSPD: u32 = 1 << 11;
const CTRL_FRCDPX: u32 = 1 << 12;
const CTRL_RST: u32 = 1 << 26;
const CTRL_RFCE: u32 = 1 << 27;
const CTRL_TFCE: u32 = 1 << 28;
const CTRL_PHY_RST: u32 = 1 << 31;
// STATUS bits
const STATUS_FD: u32 = 1 << 0;
const STATUS_LU: u32 = 1 << 1;
const STATUS_SPEED_100: u32 = 1 << 6;
const STATUS_SPEED_1000: u32 = 1 << 7;
const STATUS_GIO_MASTER_ENABLE: u32 = 1 << 19;
const STATUS_SPEED_2500: u32 = 1 << 22;

// PHY (Clause 22 over MDIC, PHY address 0)
const PHY_BMCR: u32 = 0;
const PHY_ANAR: u32 = 4;
const PHY_ANLPAR: u32 = 5;
const PHY_1000T_CTRL: u32 = 9;
const BMCR_PDOWN: u16 = 1 << 11;
const BMCR_AN_RESTART: u16 = 1 << 9;
const BMCR_AN_ENABLE: u16 = 1 << 12;
const MMD_AN: u32 = 7;
const MMD_AN_MGBT_CTRL: u32 = 0x20;

#[derive(Clone, Copy)]
pub struct Regs(u64);
impl Regs {
    #[inline] fn r(&self, off: u32) -> u32 { unsafe { core::ptr::read_volatile((self.0 + off as u64) as *const u32) } }
    #[inline] fn w(&self, off: u32, v: u32) { unsafe { core::ptr::write_volatile((self.0 + off as u64) as *mut u32, v) } }
    fn set(&self, off: u32, bits: u32) { self.w(off, self.r(off) | bits) }
    fn clear(&self, off: u32, bits: u32) { self.w(off, self.r(off) & !bits) }
    fn flush(&self) { let _ = self.r(STATUS); }
}

fn udelay(us: u64) {
    let end = crate::time::now() + us * 1000;
    while crate::time::now() < end { core::hint::spin_loop() }
}

/// Poll `cond` every `step` µs, up to `tries` times.
fn poll(tries: u32, step: u64, mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..tries { if cond() { return true } udelay(step) }
    cond()
}

// ---- software/firmware semaphore (research A.2) ----
const SWSM_SMBI: u32 = 1 << 0;
const SWSM_SWESMBI: u32 = 1 << 1;
const SYNC_PHY0: u32 = 1 << 1;

fn hw_sem_get(r: Regs) -> bool {
    // SMBI: a read that returns 0 means we now own it
    if !poll(2000, 50, || r.r(SWSM) & SWSM_SMBI == 0) {
        // a stuck SMBI left by an earlier driver: clear once and retry (Linux clear_semaphore_once)
        r.clear(SWSM, SWSM_SMBI | SWSM_SWESMBI);
        if !poll(2000, 50, || r.r(SWSM) & SWSM_SMBI == 0) { return false }
    }
    if !poll(2000, 50, || { r.set(SWSM, SWSM_SWESMBI); r.r(SWSM) & SWSM_SWESMBI != 0 }) {
        r.clear(SWSM, SWSM_SMBI | SWSM_SWESMBI);
        return false;
    }
    true
}
fn hw_sem_put(r: Regs) { r.clear(SWSM, SWSM_SMBI | SWSM_SWESMBI) }

fn swfw_acquire(r: Regs, mask: u32) -> bool {
    for _ in 0..200 {
        if !hw_sem_get(r) { return false }
        let s = r.r(SW_FW_SYNC);
        if s & (mask | mask << 16) == 0 {
            r.w(SW_FW_SYNC, s | mask);
            hw_sem_put(r);
            return true;
        }
        hw_sem_put(r);
        udelay(5000);
    }
    false
}
fn swfw_release(r: Regs, mask: u32) {
    // bounded: hw_sem_get retries for ~200 ms; clear our bit regardless
    let got = hw_sem_get(r);
    r.clear(SW_FW_SYNC, mask);
    if got { hw_sem_put(r) }
}

// ---- MDIC (research A.3) ----
const MDIC_OP_WRITE: u32 = 1 << 26;
const MDIC_OP_READ: u32 = 2 << 26;
const MDIC_READY: u32 = 1 << 28;
const MDIC_ERROR: u32 = 1 << 30;

fn mdic(r: Regs, cmd: u32) -> Option<u16> {
    r.w(MDIC, cmd);
    let mut v = 0;
    if !poll(1920, 50, || { v = r.r(MDIC); v & MDIC_READY != 0 }) || v & MDIC_ERROR != 0 { return None }
    Some(v as u16)
}
fn phy_read(r: Regs, reg: u32) -> Option<u16> {
    if !swfw_acquire(r, SYNC_PHY0) { return None }
    let v = mdic(r, MDIC_OP_READ | reg << 16);
    swfw_release(r, SYNC_PHY0);
    v
}
fn phy_write(r: Regs, reg: u32, val: u16) -> bool {
    if !swfw_acquire(r, SYNC_PHY0) { return false }
    let ok = mdic(r, MDIC_OP_WRITE | reg << 16 | val as u32).is_some();
    swfw_release(r, SYNC_PHY0);
    ok
}
/// Clause 45 MMD register through the Clause 22 indirection (regs 13/14).
fn mmd_read(r: Regs, dev: u32, reg: u32) -> Option<u16> {
    phy_write(r, 13, dev as u16).then_some(())?;
    phy_write(r, 14, reg as u16).then_some(())?;
    phy_write(r, 13, 0x4000 | dev as u16).then_some(())?;
    let v = phy_read(r, 14);
    phy_write(r, 13, 0);
    v
}
fn mmd_write(r: Regs, dev: u32, reg: u32, val: u16) -> bool {
    phy_write(r, 13, dev as u16) && phy_write(r, 14, reg as u16) && phy_write(r, 13, 0x4000 | dev as u16)
        && phy_write(r, 14, val) && phy_write(r, 13, 0)
}

/// The device answered all-ones: it fell off the bus (research E.5).
fn gone(r: Regs, v: u32) -> bool { v == u32::MAX && r.r(CTRL) == u32::MAX }

/// Reset the MAC, take control from firmware, set up filters, EEE off,
/// reset and power up the PHY, start autonegotiation (research §G 1-25).
fn reset(r: Regs) -> Result<[u8; 6], &'static str> {
    if gone(r, r.r(STATUS)) { return Err("device not responding") }
    r.w(IMC, u32::MAX);
    r.w(EIMC, u32::MAX);
    // quiesce DMA before reset
    r.set(CTRL, CTRL_GIO_MASTER_DISABLE);
    if !poll(800, 2000, || r.r(STATUS) & STATUS_GIO_MASTER_ENABLE == 0) { crate::println!("igc: master disable timed out") }
    r.w(RCTL, 0);
    r.w(TCTL, 1 << 3); // PSP
    r.flush();
    udelay(10_000);
    r.set(CTRL, CTRL_RST);
    udelay(3_000);
    if !poll(10, 2000, || r.r(EECD) & (1 << 9) != 0) { return Err("NVM auto-read did not finish") }
    r.w(IMC, u32::MAX);
    r.w(EIMC, u32::MAX);
    let _ = r.r(ICR);
    // the driver owns the device now
    r.set(CTRL_EXT, 1 << 28);
    r.w(RXPBS, 0xA2);
    r.w(TXPBS, 0x0400_0014);
    // EEE off before autonegotiation (link drops; research E.1)
    r.clear(IPCNFG, 0x1C);
    r.clear(EEER, 0x7 << 16);
    // MAC address, loaded from NVM at reset
    let (lo, hi) = (r.r(RAL0), r.r(RAH0));
    let mac = [lo as u8, (lo >> 8) as u8, (lo >> 16) as u8, (lo >> 24) as u8, hi as u8, (hi >> 8) as u8];
    if mac == [0; 6] || mac[0] & 1 != 0 { return Err("no valid MAC address") }
    // unicast filter (flush between halves: some bridges merge writes), clear the rest
    r.w(RAL0, lo); r.flush();
    r.w(RAH0, (hi & 0xffff) | 1 << 31); r.flush();
    for i in 1..16 { r.w(RAL0 + 8 * i, 0); r.flush(); r.w(RAH0 + 8 * i, 0); r.flush(); }
    for i in 0..128 { r.w(MTA + 4 * i, 0); }
    r.set(RFCTL, 1 << 16); // IPV6_EX_DIS, hardware erratum
    // PHY reset (unless manageability blocks it), then power-up
    if r.r(MANC) & (1 << 18) == 0 {
        if !swfw_acquire(r, SYNC_PHY0) { return Err("PHY semaphore") }
        let c = r.r(CTRL);
        r.w(CTRL, c | CTRL_PHY_RST); r.flush();
        udelay(100);
        r.w(CTRL, c); r.flush();
        udelay(150);
        // RST_COMPL (PHPM bit 8) is not reported by this part's firmware;
        // Linux also only logs a timeout here, so the poll is a bounded delay
        let _ = poll(10_000, 1, || r.r(PHPM) & (1 << 8) != 0);
        udelay(100);
        swfw_release(r, SYNC_PHY0);
    }
    let bmcr = phy_read(r, PHY_BMCR).ok_or("PHY read")?;
    phy_write(r, PHY_BMCR, bmcr & !BMCR_PDOWN);
    // MAC: speed and duplex from autonegotiation, link up
    r.w(CTRL, (r.r(CTRL) & !(CTRL_FRCSPD | CTRL_FRCDPX | CTRL_SPEED_MASK | CTRL_FD)) | CTRL_SLU);
    // advertise 10/100 half+full, pause (symmetric + asymmetric), 1000 full, 2500 full
    let anar = phy_read(r, PHY_ANAR).ok_or("PHY read")?;
    phy_write(r, PHY_ANAR, (anar & !0x0FE0) | 0x01E0 | 0x0400 | 0x0800);
    let gt = phy_read(r, PHY_1000T_CTRL).ok_or("PHY read")?;
    phy_write(r, PHY_1000T_CTRL, (gt & !0x0100) | 0x0200);
    let mg = mmd_read(r, MMD_AN, MMD_AN_MGBT_CTRL).ok_or("PHY MMD read")?;
    mmd_write(r, MMD_AN, MMD_AN_MGBT_CTRL, mg | 0x0080);
    let bmcr = phy_read(r, PHY_BMCR).ok_or("PHY read")?;
    phy_write(r, PHY_BMCR, bmcr | BMCR_AN_ENABLE | BMCR_AN_RESTART);
    // flow control frame format and thresholds (Linux values for a 34 KB RX buffer)
    r.w(FCAL, 0x00C2_8001);
    r.w(FCAH, 0x0100);
    r.w(FCT, 0x8808);
    r.w(FCTTV, 0xFFFF);
    r.w(FCRTL, 0x5BF0 | 1 << 31);
    r.w(FCRTH, 0x5C00);
    Ok(mac)
}

/// Link state from STATUS: (up, Mb/s, full duplex).
fn link(r: Regs) -> (bool, u32, bool) {
    let s = r.r(STATUS);
    let speed = if s & STATUS_SPEED_2500 != 0 { 2500 } else if s & STATUS_SPEED_1000 != 0 { 1000 } else if s & STATUS_SPEED_100 != 0 { 100 } else { 10 };
    (s & STATUS_LU != 0, speed, s & STATUS_FD != 0)
}


// ---- queues (research B, C) ----
const RDBAL: u32 = 0xC000;
const RDBAH: u32 = 0xC004;
const RDLEN: u32 = 0xC008;
const SRRCTL: u32 = 0xC00C;
const RDH: u32 = 0xC010;
const RDT: u32 = 0xC018;
const RXDCTL: u32 = 0xC028;
const TDBAL: u32 = 0xE000;
const TDBAH: u32 = 0xE004;
const TDLEN: u32 = 0xE008;
const TDH: u32 = 0xE010;
const TDT: u32 = 0xE018;
const TXDCTL: u32 = 0xE028;
const QUEUE_ENABLE: u32 = 1 << 25;

const RXN: usize = 1024;
const TXN: usize = 1024;
const RXBUF: usize = 2048;
const SMALL: usize = 2048;
const NSMALL: usize = 512;
const BIG: usize = 64 * 1024;
const NBIG: usize = 32;
/// Largest frame handed to `send` with TSO: fits one 64 KiB slot.
const TSO_FRAME: usize = BIG;
/// Bytes per TX data descriptor (Linux IGC_MAX_DATA_PER_TXD).
const TXD_MAX: usize = 32 * 1024;

// RX write-back status/errors (dword 2)
const RX_DD: u32 = 1 << 0;
const RX_EOP: u32 = 1 << 1;
const RX_UDPCS: u32 = 1 << 4;
const RX_L4I: u32 = 1 << 5;
const RX_IPCS: u32 = 1 << 6;
const RX_L4E: u32 = 1 << 29;
const RX_IPE: u32 = 1 << 30;
const RX_RXE: u32 = 1 << 31;

// TX descriptors
const TXD_DTYP_CTXT: u32 = 0x2 << 20;
const TXD_DTYP_DATA: u32 = 0x3 << 20;
const TXD_EOP: u32 = 1 << 24;
const TXD_IFCS: u32 = 1 << 25;
const TXD_RS: u32 = 1 << 27;
const TXD_DEXT: u32 = 1 << 29;
const TXD_TSE: u32 = 1 << 31;
const TXD_STAT_DD: u32 = 1 << 0;
const POPTS_IXSM: u32 = 1 << 8;
const POPTS_TXSM: u32 = 1 << 9;
const TUCMD_IPV4: u32 = 1 << 10;
const TUCMD_L4T_TCP: u32 = 1 << 11;

/// Default queue interrupt throttle (µs). The self-test's ping-pong shows a
/// round trip shorter than the throttle waits for it (49 µs, Linux's floor,
/// gives 49 µs); 8 µs costs 0.5 µs over none and caps 125k interrupts/s.
const ITR_US: u32 = 8;
/// RX descriptor write-back threshold (igc.wthresh=N). Measured in MAC loopback
/// at 2.5 Gb/s: 4 gives 2.03 M 64-byte frames/s at 90 ns per receive vs 1.42 M
/// at 174 ns with 1, and the same interrupt ping-pong latency (the interrupt
/// flushes pending write-backs), so Linux's 4 stays.
static WTHRESH: AtomicU32 = AtomicU32::new(4);
const VEC_OTHER: u32 = 0;
const VEC_QUEUE: u32 = 1;

/// Physically contiguous zeroed memory: (physical address, kernel virtual address).
fn dma(bytes: usize) -> Option<(u64, u64)> {
    let order = bytes.div_ceil(4096).next_power_of_two().trailing_zeros() as usize;
    let pfn = frame::alloc_pages(order)?;
    frame::zero_pages(pfn, 1 << order);
    let pa = (pfn as u64) << 12;
    Some((pa, p2v(pa)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Ctx { iplen: u16, ipv4: bool, tcp: bool, tso: bool, l4len: u8, mss: u16 }

#[derive(Clone, Copy)]
struct Pkt { last: u16, ndesc: u16, big: bool, slot: u16 }

struct RxQ {
    ring: *mut u64, // 2 x u64 per descriptor
    buf: Vec<u64>,  // buffer physical address of descriptor i (fixed)
    next: usize,    // next descriptor to complete
    held: usize,    // refilled descriptors not yet given to the hardware via RDT
}
struct TxQ {
    ring: *mut u64,
    tail: usize,               // next free descriptor
    clean: usize,              // first descriptor of the oldest packet in flight
    free: usize,               // free descriptors
    pkts: Vec<Option<Pkt>>,    // by first descriptor
    small: Vec<u64>, small_free: Vec<u16>,
    big: Vec<u64>, big_free: Vec<u16>,
    ctx: Option<Ctx>,
    unflushed: usize,          // descriptors written since the last TDT write
    since_reclaim: usize,      // sends since the last reclaim
}
unsafe impl Send for RxQ {}
unsafe impl Send for TxQ {}

pub struct Igc {
    r: Regs,
    mac: [u8; 6],
    rx: SpinLock<RxQ>,
    tx: SpinLock<TxQ>,
    /// Queue vector unmasked (EIAM masks it on every interrupt).
    armed: AtomicBool,
    dead: AtomicBool,
    pub link_up: AtomicBool,
    /// Set by the link interrupt; drained asynchronously on `kworker` (never under `NET` `SpinLock`).
    link_event: AtomicBool,
    link_busy: AtomicBool,
    /// Self-test: transmit although the link is down (loopback).
    force: AtomicBool,
    /// Self-test: send frames as they are, without offload.
    raw: AtomicBool,
    /// Queue-vector interrupts taken, and the last RX descriptor status seen.
    irqs: AtomicU64,
    last_status: AtomicU32,
}

static DEV: Once<Arc<Igc>> = Once::new();

impl RxQ {
    fn desc(&self, i: usize) -> *mut u64 { unsafe { self.ring.add(2 * i) } }
    fn staterr(&self, i: usize) -> u32 { unsafe { core::ptr::read_volatile((self.desc(i) as *const u32).add(2)) } }
    fn post(&self, i: usize) {
        unsafe {
            core::ptr::write_volatile(self.desc(i), self.buf[i]);
            core::ptr::write_volatile(self.desc(i).add(1), 0); // clears DD of the old write-back
        }
    }
}

impl TxQ {
    fn put(&mut self, lo: u64, hi: u64) -> usize {
        let i = self.tail;
        unsafe {
            core::ptr::write_volatile(self.ring.add(2 * i), lo);
            core::ptr::write_volatile(self.ring.add(2 * i + 1), hi);
        }
        self.tail = (i + 1) % TXN;
        self.free -= 1;
        i
    }
    fn done(&self, i: usize) -> bool {
        unsafe { core::ptr::read_volatile((self.ring.add(2 * i + 1) as *const u32).add(1)) & TXD_STAT_DD != 0 }
    }
    /// Release every finished packet, oldest first.
    fn reclaim(&mut self) {
        while let Some(p) = self.pkts[self.clean] {
            if !self.done(p.last as usize) { break }
            fence(Ordering::Acquire);
            self.pkts[self.clean] = None;
            if p.big { self.big_free.push(p.slot) } else { self.small_free.push(p.slot) }
            self.free += p.ndesc as usize;
            self.clean = (p.last as usize + 1) % TXN;
        }
    }
}

/// An IPv4 fragment (MF set or nonzero offset). ferrite's smoltcp is built
/// without reassembly and would take a fragment for a whole packet.
fn ipv4_fragment(frame: &[u8]) -> bool {
    frame.len() >= 34 && frame[12] == 0x08 && frame[13] == 0x00 && u16::from_be_bytes([frame[20], frame[21]]) & 0x3fff != 0
}

use crate::nic::l4_ok;

impl Igc {
    fn setup(r: Regs, mac: [u8; 6], itr_us: u32) -> Option<Igc> {
        // RX ring: descriptor i owns 2 KiB buffer i for good
        let (rpa, rva) = dma(RXN * 16)?;
        let mut buf = Vec::with_capacity(RXN);
        while buf.len() < RXN {
            let (pa, _) = dma(4096)?;
            buf.push(pa);
            buf.push(pa + RXBUF as u64);
        }
        let rx = RxQ { ring: rva as *mut u64, buf, next: 0, held: 0 };
        // TX ring and packet slots
        let (tpa, tva) = dma(TXN * 16)?;
        let mut small = Vec::with_capacity(NSMALL);
        while small.len() < NSMALL { let (pa, _) = dma(4096)?; small.push(pa); small.push(pa + SMALL as u64); }
        let mut big = Vec::with_capacity(NBIG);
        for _ in 0..NBIG { big.push(dma(BIG)?.0); }
        let tx = TxQ {
            ring: tva as *mut u64, tail: 0, clean: 0, free: TXN - 1, pkts: alloc::vec![None; TXN],
            small_free: (0..NSMALL as u16).rev().collect(), small,
            big_free: (0..NBIG as u16).rev().collect(), big, ctx: None, unflushed: 0, since_reclaim: 0,
        };
        // TX queue 0, then the transmitter
        r.w(TXDCTL, 0); r.flush();
        r.w(TDBAL, tpa as u32); r.w(TDBAH, (tpa >> 32) as u32); r.w(TDLEN, (TXN * 16) as u32);
        r.w(TDH, 0); r.w(TDT, 0);
        // PTHRESH 8, HTHRESH 1, WTHRESH 0: DD is written back for RS descriptors at once
        r.w(TXDCTL, QUEUE_ENABLE | 1 << 8 | 8);
        poll(100, 10, || r.r(TXDCTL) & QUEUE_ENABLE != 0);
        r.w(TCTL, 1 << 1 | 1 << 3 | 15 << 4 | 63 << 12 | 1 << 24); // EN PSP CT=15 COLD=63 RTLC
        // RX queue 0: 2 KiB buffers, advanced one-buffer descriptors
        r.w(RXDCTL, 0); r.flush();
        r.w(RDBAL, rpa as u32); r.w(RDBAH, (rpa >> 32) as u32); r.w(RDLEN, (RXN * 16) as u32);
        r.w(RDH, 0); r.w(RDT, 0);
        r.w(SRRCTL, 1 << 25 | 4 << 8 | (RXBUF / 1024) as u32);
        r.w(RXCSUM, r.r(RXCSUM) | 1 << 8 | 1 << 9); // IPOFL, TUOFL
        r.w(RXDCTL, QUEUE_ENABLE | WTHRESH.load(Ordering::Relaxed) << 16 | 8 << 8 | 8);
        poll(100, 10, || r.r(RXDCTL) & QUEUE_ENABLE != 0);
        // receiver: EN, multicast promiscuous (MPE), broadcast (BAM), strip CRC (SECRC)
        r.w(RCTL, 1 << 1 | 1 << 4 | 1 << 15 | 1 << 26);
        for i in 0..RXN { rx.post(i); }
        fence(Ordering::Release);
        r.w(RDT, (RXN - 1) as u32); // one descriptor always held back
        r.w(eitr(VEC_QUEUE), 1 << 31 | itr_us << 2);
        Some(Igc { r, mac, rx: SpinLock::new(rx), tx: SpinLock::new(tx), armed: AtomicBool::new(false), dead: AtomicBool::new(false),
            link_up: AtomicBool::new(false), link_event: AtomicBool::new(false), link_busy: AtomicBool::new(false), force: AtomicBool::new(false), raw: AtomicBool::new(false),
            irqs: AtomicU64::new(0), last_status: AtomicU32::new(0) })
    }

    /// MSI-X: entry 0 link/errors, entry 1 the queue pair; both auto-clear
    /// and auto-mask. Link-change causes (IMS) are enabled separately.
    fn interrupts(&self) {
        let r = self.r;
        r.w(GPIE, 1 << 0 | 1 << 4 | 1 << 30 | 1 << 31); // NSICR MSIX_MODE EIAME PBA_SUPPORT
        r.w(IVAR_MISC, (VEC_OTHER | 0x80) << 8);
        r.w(IVAR0, (VEC_QUEUE | 0x80) | (VEC_QUEUE | 0x80) << 8); // RX0, TX0
        let _ = r.r(ICR);
        let both = 1 << VEC_OTHER | 1 << VEC_QUEUE;
        r.w(EIAC, both);
        r.w(EIAM, both);
        self.armed.store(true, Ordering::Relaxed);
        r.w(EIMS, both);
    }
    fn link_interrupts(&self) { self.r.w(IMS, 1 << 2 | 1 << 28 | 1 << 30) } // LSC DOUTSYNC DRSTA

    fn check_dead(&self, v: u32) -> bool {
        if gone(self.r, v) {
            if !self.dead.swap(true, Ordering::Relaxed) { crate::println!("igc: device stopped responding (PCIe link lost)") }
            return true;
        }
        false
    }

    /// Link-state change (poller context): log it, apply negotiated pause.
    /// While the link is down `send` discards frames, so the ring never
    /// fills with work the MAC will not fetch.
    fn link_change(&self) {
        let r = self.r;
        let (up, speed, fd) = link(r);
        let was = self.link_up.swap(up, Ordering::Relaxed);
        if up == was { return }
        if up {
            // resolve pause (802.3 Annex 28B) from our and the partner's advertisement
            let (a, p) = (phy_read(r, PHY_ANAR).unwrap_or(0), phy_read(r, PHY_ANLPAR).unwrap_or(0));
            let (ap, aa, pp, pa) = (a & 0x400 != 0, a & 0x800 != 0, p & 0x400 != 0, p & 0x800 != 0);
            let (tx, rx) = if ap && pp { (true, true) } else if !ap && aa && pp && pa { (true, false) } else if ap && aa && !pp && pa { (false, true) } else { (false, false) };
            let mut c = r.r(CTRL) & !(CTRL_TFCE | CTRL_RFCE);
            if tx { c |= CTRL_TFCE } if rx { c |= CTRL_RFCE }
            r.w(CTRL, c);
            crate::println!("igc: link up {} Mb/s {} duplex, pause tx {} rx {}", speed, if fd { "full" } else { "half" }, tx, rx);
            crate::inet::on_link_up();
        } else {
            crate::println!("igc: link down");
        }
    }
    /// A completed RX descriptor is waiting (no side effects).
    fn doorbell(&self, q: &mut TxQ) {
        fence(Ordering::Release);
        self.r.w(TDT, q.tail as u32);
        q.unflushed = 0;
    }
    fn has_rx_raw(&self) -> bool { let q = self.rx.lock(); q.staterr(q.next) & RX_DD != 0 }
    /// Schedule slow MDIO/PHY link-change handling on `kworker` (IRQs enabled,
    /// never under the `NET` `SpinLock`).
    fn schedule_link_poll(&self) {
        self.link_event.store(true, Ordering::Release);
        if !crate::task::kthread::ready() { return }
        if !self.link_busy.swap(true, Ordering::AcqRel) {
            crate::task::kthread::enqueue(|| {
                if let Some(d) = DEV.try_get() {
                    loop {
                        while d.link_event.swap(false, Ordering::AcqRel) {
                            d.link_change();
                        }
                        d.link_busy.store(false, Ordering::Release);
                        if !d.link_event.load(Ordering::Acquire) || d.link_busy.swap(true, Ordering::AcqRel) {
                            break;
                        }
                    }
                }
            });
        }
    }
    /// Frames go to the wire (or loopback); otherwise they are discarded.
    fn tx_on(&self) -> bool { self.link_up.load(Ordering::Relaxed) || self.force.load(Ordering::Relaxed) }
}

fn irq_queue() {
    if let Some(d) = DEV.try_get() {
        d.armed.store(false, Ordering::Relaxed); // EIAM masked the vector
        d.irqs.fetch_add(1, Ordering::Relaxed);
        crate::inet::wake();
    }
}

fn irq_other() {
    if let Some(d) = DEV.try_get() {
        let icr = d.r.r(ICR); // NSICR: reading clears it
        if d.check_dead(icr) { return }
        if icr & (1 << 2) != 0 { d.schedule_link_poll(); }
        if icr & (1 << 30) != 0 { crate::println!("igc: device reset requested (DRSTA); not handled") }
        d.r.w(EIMS, 1 << VEC_OTHER);
    }
}

impl Nic for Igc {
    fn name(&self) -> &'static str { "igc" }
    fn mac(&self) -> [u8; 6] { self.mac }
    fn csum(&self) -> bool { true }
    fn tso_frame(&self) -> Option<usize> { Some(TSO_FRAME) }

    /// Deliver the next good frame; bad ones (CRC/IP errors, failed L4
    /// checksum, fragments) are recycled on the way. False when none is left.
    fn recv(&self, f: &mut dyn FnMut(&[u8])) -> bool {
        loop {
            let (i, se, len, pa) = {
                let mut q = self.rx.lock();
                let i = q.next;
                let se = q.staterr(i);
                if se & RX_DD == 0 { return false }
                fence(Ordering::Acquire);
                let len = unsafe { core::ptr::read_volatile((q.desc(i) as *const u16).add(6)) } as usize;
                q.next = (i + 1) % RXN;
                (i, se, len.min(RXBUF), q.buf[i])
            };
            self.last_status.store(se, Ordering::Relaxed);
            // the buffer is ours until posted again below
            let frame = unsafe { core::slice::from_raw_parts(p2v(pa) as *const u8, len) };
            // the stack verifies no checksums (csum(), ipv4_csum()): the card's
            // verdicts stand, and whatever it did not check, or flagged (IPE/L4E
            // can be false positives; Linux re-verifies), is checked in software
            let ip_good = se & RX_IPCS != 0 && se & RX_IPE == 0 || !crate::nic::ipv4_bad_header(frame);
            let l4_good = se & (RX_L4I | RX_UDPCS) != 0 && se & RX_L4E == 0 || l4_ok(frame);
            let good = se & RX_EOP != 0 && se & RX_RXE == 0 && !ipv4_fragment(frame) && ip_good && l4_good;
            if good { f(frame) }
            let mut q = self.rx.lock();
            q.post(i);
            q.held += 1;
            // give buffers back in batches of 16; descriptor i stays held back
            if q.held >= 16 || q.staterr(q.next) & RX_DD == 0 {
                fence(Ordering::Release);
                self.r.w(RDT, i as u32);
                q.held = 0;
            }
            if good { return true }
        }
    }

    fn send(&self, len: usize, gso: Option<u16>, f: &mut dyn FnMut(&mut [u8])) -> bool {
        if self.dead.load(Ordering::Relaxed) || len > TSO_FRAME { return false }
        if !self.tx_on() {
            // no link: the frame is lost on the wire anyway; never queue work the MAC won't fetch
            let mut scratch = alloc::vec![0u8; len];
            f(&mut scratch);
            return true;
        }
        let raw = self.raw.load(Ordering::Relaxed);
        let mut q = self.tx.lock();
        let big = len > SMALL;
        // reclaim every 8th small send (completed descriptors are read 4 per
        // cache line) and before every large one: freed slots are reused
        // newest-first, so frames are built in cache-hot memory. Reclaiming
        // only when the ring ran low cycled through all slots and made every
        // copy a cache miss (1.1 ns/byte measured).
        q.since_reclaim += 1;
        if big || q.since_reclaim >= 8 || q.small_free.is_empty() { q.reclaim(); q.since_reclaim = 0 }
        let Some(slot) = (if big { q.big_free.pop() } else { q.small_free.pop() }) else {
            if q.unflushed > 0 { self.doorbell(&mut q) }
            return false;
        };
        let ndata = len.div_ceil(TXD_MAX).max(1);
        if q.free < ndata + 1 {
            if big { q.big_free.push(slot) } else { q.small_free.push(slot) }
            if q.unflushed > 0 { self.doorbell(&mut q) }
            return false;
        }
        let pa = if big { q.big[slot as usize] } else { q.small[slot as usize] };
        let frame = unsafe { core::slice::from_raw_parts_mut(p2v(pa) as *mut u8, len) };
        f(frame);
        // offloads: IPv4 header checksum (IXSM), TCP/UDP checksum (TXSM) and
        // TCP segmentation (TSE), for IPv4 and IPv6
        let mut olinfo = (len as u32) << 14;
        let mut cmd = TXD_DTYP_DATA | TXD_DEXT | TXD_IFCS;
        let mut want: Option<Ctx> = None;
        let v4 = !raw && len >= 34 && frame[12] == 0x08 && frame[13] == 0x00;
        let ihl = if v4 { ((frame[14] & 0xf) as u16) * 4 } else { 0 };
        if v4 {
            frame[24] = 0; frame[25] = 0; // the card writes the header checksum
            olinfo |= POPTS_IXSM;
            want = Some(Ctx { iplen: ihl, ipv4: true, tcp: false, tso: false, l4len: 0, mss: 0 });
        }
        if let Some(x) = crate::nic::l4(frame).filter(|_| !raw) {
            let iplen = (x.l4 - x.l3) as u16;
            match (gso, x.proto) {
                // segment whenever the payload exceeds the peer's MSS, whatever the frame size
                (Some(mss), 6) if len > x.hdr_len && len - x.hdr_len > mss as usize && x.l4 + 18 <= frame.len() => {
                    // the card writes each segment's IP length (and IPv4 checksum) and TCP checksum
                    if x.v6 { frame[18] = 0; frame[19] = 0 } else { frame[16] = 0; frame[17] = 0 }
                    let p = crate::nic::pseudo(frame, 6, 0);
                    frame[x.l4 + 16..x.l4 + 18].copy_from_slice(&p.to_be_bytes());
                    let l4len = (x.hdr_len - x.l4) as u8;
                    want = Some(Ctx { iplen, ipv4: !x.v6, tcp: true, tso: true, l4len, mss });
                    cmd |= TXD_TSE;
                    olinfo = ((len - x.hdr_len) as u32) << 14 | POPTS_TXSM | if x.v6 { 0 } else { POPTS_IXSM };
                }
                _ if x.l4 + x.csum_off + 2 <= frame.len() => {
                    let p = crate::nic::pseudo(frame, x.proto, x.l4_len);
                    let at = x.l4 + x.csum_off;
                    frame[at..at + 2].copy_from_slice(&p.to_be_bytes());
                    want = Some(Ctx { iplen, ipv4: !x.v6, tcp: x.proto == 6, tso: false, l4len: 0, mss: 0 });
                    olinfo |= POPTS_TXSM;
                }
                _ => {}
            }
        }
        let first = q.tail;
        let mut ndesc = 0u16;
        if let Some(c) = want {
            if q.ctx != Some(c) {
                let macip = c.iplen as u32 | 14 << 9;
                let tucmd = TXD_DTYP_CTXT | TXD_DEXT | if c.ipv4 { TUCMD_IPV4 } else { 0 } | if c.tcp { TUCMD_L4T_TCP } else { 0 };
                let mss = (c.l4len as u32) << 8 | (c.mss as u32) << 16;
                q.put(macip as u64, tucmd as u64 | (mss as u64) << 32);
                q.ctx = Some(c);
                ndesc += 1;
            }
        }
        let mut off = 0;
        let mut last = first;
        while off < len {
            let n = (len - off).min(TXD_MAX);
            let end = off + n == len;
            let c = cmd | n as u32 | if end { TXD_EOP | TXD_RS } else { 0 };
            last = q.put(pa + off as u64, c as u64 | (olinfo as u64) << 32);
            ndesc += 1;
            off += n;
        }
        q.pkts[first] = Some(Pkt { last: last as u16, ndesc, big, slot });
        q.unflushed += ndesc as usize;
        // the doorbell: batched; the stack calls flush() after each poll pass
        if q.unflushed >= 32 { self.doorbell(&mut q) }
        true
    }

    fn flush(&self) {
        let mut q = self.tx.lock();
        if q.unflushed > 0 { self.doorbell(&mut q) }
    }

    fn ipv4_csum(&self) -> bool { true }
    fn tso_v6(&self) -> bool { true }

    fn has_rx(&self) -> bool {
        if self.dead.load(Ordering::Relaxed) { return false }
        if self.link_event.load(Ordering::Acquire) { self.schedule_link_poll(); }
        let q = self.rx.lock();
        if q.staterr(q.next) & RX_DD != 0 { return true }
        // idle: unmask the queue vector (a completion since then raises it at once)
        if !self.armed.swap(true, Ordering::Relaxed) { self.r.w(EIMS, 1 << VEC_QUEUE) }
        false
    }

    fn can_send(&self) -> bool {
        if self.dead.load(Ordering::Relaxed) { return false }
        if !self.tx_on() { return true } // frames are discarded while the link is down
        let mut q = self.tx.lock();
        q.reclaim();
        q.free > 3 && !q.small_free.is_empty() && !q.big_free.is_empty()
    }

    /// Frames still queued on the card: TCP autocorking holds small writes
    /// back while this is true (inet::cork).
    fn tx_busy(&self) -> bool {
        if self.dead.load(Ordering::Relaxed) || !self.tx_on() { return false }
        let mut q = self.tx.lock();
        q.reclaim();
        q.pkts[q.clean].is_some()
    }
}

/// The cards this driver knows. Linux uses the same base driver for both.
fn model(device: u16) -> Option<&'static str> {
    match device {
        0x15f2 => Some("I225-LM"),
        0x15f3 => Some("I225-V"),
        _ => None,
    }
}

pub fn probe(cmdline: &str) {
    let devs: alloc::vec::Vec<_> = crate::pci::devices()
        .iter()
        .filter(|d| d.vendor == 0x8086 && model(d.device).is_some())
        .cloned()
        .collect();
    if devs.is_empty() { return }

    // Selection order: explicit `igc.bdf=05:00.0`, else first port whose link
    // is already up (STATUS.LU bit 1), else the first port.
    let want_bdf = cmdline.split(' ').find_map(|a| a.strip_prefix("igc.bdf="));
    let (pci, r) = if let Some(bdf) = want_bdf {
        let Some(d) = devs.iter().find(|d| d.name().ends_with(bdf)).cloned() else { return };
        if !d.enable() { return }
        let r = Regs(d.map_bar(0, 0, 128 * 1024));
        (d, r)
    } else if devs.len() > 1 {
        let mut first_pair = None;
        let mut up_pair = None;
        for d in &devs {
            if !d.enable() { continue }
            let r = Regs(d.map_bar(0, 0, 128 * 1024));
            let lu = (r.r(STATUS) & STATUS_LU) != 0;
            crate::println!("igc: candidate {} link={}", d.name(), if lu { "up" } else { "down" });
            if first_pair.is_none() {
                first_pair = Some((d.clone(), r));
            }
            if lu && up_pair.is_none() {
                up_pair = Some((d.clone(), r));
            }
        }
        let Some(p) = up_pair.or(first_pair) else { return };
        p
    } else {
        let d = devs[0].clone();
        if !d.enable() { return }
        let r = Regs(d.map_bar(0, 0, 128 * 1024));
        (d, r)
    };
    let mac = match reset(r) { Ok(m) => m, Err(e) => { crate::println!("igc: {}: {}", pci.name(), e); return } };
    // queue interrupt throttle in microseconds (igc.itr=N); the vector also stays
    // masked while the poller is busy, which coalesces under load
    let itr = cmdline.split(' ').find_map(|a| a.strip_prefix("igc.itr=")).and_then(|v| v.parse().ok()).unwrap_or(ITR_US);
    if let Some(w) = cmdline.split(' ').find_map(|a| a.strip_prefix("igc.wthresh=")).and_then(|v| v.parse().ok()) { WTHRESH.store(w, Ordering::Relaxed) }
    let Some(d) = Igc::setup(r, mac, itr) else { crate::println!("igc: out of memory"); return };
    let (Some(vo), Some(vq)) = (crate::irq::alloc_msi(irq_other), crate::irq::alloc_msi(irq_queue)) else { crate::println!("igc: no MSI vectors"); return };
    if !pci.enable_msix(&[vo, vq]) { crate::println!("igc: no MSI-X"); return }
    DEV.set(Arc::new(d));
    let d = DEV.get();
    d.interrupts();
    crate::println!("igc: {} {} rev {:02x} mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} msi {},{} itr {} us",
        pci.name(), model(pci.device).unwrap_or("?"), pci.rev, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], vo, vq, itr);
    // the self-test forces link state, so it runs before link-change interrupts are on
    if cmdline.split(' ').any(|a| a == "igc.selftest") { selftest::run(d) }
    d.link_interrupts();
    // Run initial link-state probe synchronously during boot (IRQs not holding NET)
    // and arm async kworker dispatch for subsequent link-change interrupts.
    d.link_change();
    crate::nic::register(&**d);
}

/// Boot-time loopback self-test (`igc.selftest`): proves the data path,
/// offloads and interrupts without a cable, and measures the driver.
mod selftest {
    use super::*;

    const LBM_MAC: u32 = 1 << 6;
    const EEER_FRC_AN: u32 = 1 << 28;

    /// Loop transmitted frames back inside the MAC at `speed` (2500 or 1000),
    /// as Intel's DPDK igc MAC loopback does; `None` restores normal operation.
    fn loopback(r: Regs, speed: Option<u32>) {
        let c = r.r(CTRL) & !(CTRL_SPEED_MASK | CTRL_FRCSPD | CTRL_FRCDPX | CTRL_FD);
        match speed {
            Some(s) => {
                let bits = if s == 2500 { 6 << 8 } else { 2 << 8 };
                r.w(CTRL, c | CTRL_SLU | CTRL_FRCSPD | CTRL_FRCDPX | CTRL_FD | bits);
                r.set(EEER, EEER_FRC_AN);
                r.set(RCTL, LBM_MAC);
            }
            None => {
                r.clear(RCTL, 3 << 6);
                r.clear(EEER, EEER_FRC_AN);
                r.w(CTRL, c | CTRL_SLU);
            }
        }
    }

    /// Hardware counters and ring pointers, for a failed step.
    fn counters(r: Regs) {
        crate::println!("igc selftest: GPTC {} GPRC {} TPT {} CRCERRS {} MPC {} RNBC {} TSCTC {} TDH {} TDT {} RDH {} RDT {} STATUS {:#x}",
            r.r(0x4080), r.r(0x4074), r.r(0x40D4), r.r(0x4000), r.r(0x4010), r.r(0x40A0), r.r(0x40F8),
            r.r(TDH), r.r(TDT), r.r(RDH), r.r(RDT), r.r(STATUS));
    }

    struct Rng(u64);
    impl Rng { fn next(&mut self) -> u8 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 as u8 } }

    fn eth(mac: [u8; 6], ty: u16, b: &mut Vec<u8>) { b.extend_from_slice(&mac); b.extend_from_slice(&mac); b.extend_from_slice(&ty.to_be_bytes()); }

    /// IPv4 + TCP/UDP frame with `n` payload bytes; checksum fields left for the card.
    fn ip_frame(mac: [u8; 6], proto: u8, n: usize, rng: &mut Rng) -> Vec<u8> {
        let l4h = if proto == 6 { 20 } else { 8 };
        let mut b = Vec::with_capacity(14 + 20 + l4h + n);
        eth(mac, 0x0800, &mut b);
        let tot = (20 + l4h + n) as u16;
        b.extend_from_slice(&[0x45, 0]);
        b.extend_from_slice(&tot.to_be_bytes());
        b.extend_from_slice(&[0x12, 0x34, 0x40, 0, 64, proto, 0, 0, 10, 0, 0, 1, 10, 0, 0, 2]);
        let c = !crate::nic::fold(crate::nic::sum16(&b[14..34], 0));
        b[24..26].copy_from_slice(&c.to_be_bytes());
        if proto == 6 {
            // ports 12345 -> 80, seq 4096, ack 0, data offset 5, ACK|PSH
            b.extend_from_slice(&[0x30, 0x39, 0x00, 0x50, 0, 0, 0x10, 0, 0, 0, 0, 0, 0x50, 0x18, 0xff, 0xff, 0, 0, 0, 0]);
        } else {
            b.extend_from_slice(&[0x30, 0x39, 0x00, 0x35]);
            b.extend_from_slice(&((8 + n) as u16).to_be_bytes());
            b.extend_from_slice(&[0, 0]);
        }
        for _ in 0..n { b.push(rng.next()) }
        b
    }

    fn ip_ok(f: &[u8]) -> bool { f.len() >= 34 && crate::nic::fold(crate::nic::sum16(&f[14..34], 0)) == 0xffff }

    /// IPv6 + TCP/UDP frame with `n` payload bytes (fd00::1 -> fd00::2).
    fn ip6_frame(mac: [u8; 6], proto: u8, n: usize, rng: &mut Rng) -> Vec<u8> {
        let l4h = if proto == 6 { 20 } else { 8 };
        let mut b = Vec::with_capacity(54 + l4h + n);
        eth(mac, 0x86dd, &mut b);
        b.extend_from_slice(&[0x60, 0, 0, 0]);
        b.extend_from_slice(&((l4h + n) as u16).to_be_bytes());
        b.extend_from_slice(&[proto, 64]);
        b.extend_from_slice(&[0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        b.extend_from_slice(&[0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        if proto == 6 {
            b.extend_from_slice(&[0x30, 0x39, 0x00, 0x50, 0, 0, 0x10, 0, 0, 0, 0, 0, 0x50, 0x18, 0xff, 0xff, 0, 0, 0, 0]);
        } else {
            b.extend_from_slice(&[0x30, 0x39, 0x00, 0x35]);
            b.extend_from_slice(&((8 + n) as u16).to_be_bytes());
            b.extend_from_slice(&[0, 0]);
        }
        for _ in 0..n { b.push(rng.next()) }
        b
    }

    /// Send one frame and collect what comes back within `ms`, with each
    /// frame's descriptor status.
    fn roundtrip(d: &Igc, f: &[u8], gso: Option<u16>, want: usize, ms: u64) -> Vec<(Vec<u8>, u32)> {
        let mut got = Vec::new();
        if !d.send(f.len(), gso, &mut |b| b.copy_from_slice(f)) { return got }
        d.flush();
        let end = crate::time::now() + ms * 1_000_000;
        while got.len() < want && crate::time::now() < end {
            let mut fr = None;
            d.recv(&mut |b| fr = Some(b.to_vec()));
            if let Some(b) = fr { got.push((b, d.last_status.load(Ordering::Relaxed))) }
        }
        got
    }

    fn drain(d: &Igc) { let end = crate::time::now() + 2_000_000; while crate::time::now() < end { d.recv(&mut |_| {}); } }

    /// Wait for the queue interrupt with interrupts on; `sti; hlt` is atomic.
    fn wait_irq(d: &Igc) {
        let saved = crate::arch::cpu::irq_save();
        let seen = d.irqs.load(Ordering::Relaxed);
        let deadline = crate::time::now() + 5_000_000;
        let k = crate::time::add_timer(deadline, alloc::boxed::Box::new(|| {})); // bounds the wait
        while d.irqs.load(Ordering::Relaxed) == seen && !d.has_rx_raw() && crate::time::now() < deadline {
            unsafe { core::arch::asm!("sti; hlt; cli", options(nomem, nostack)) }
        }
        crate::time::cancel_timer(k);
        crate::arch::cpu::irq_restore(saved);
    }

    pub fn run(d: &Igc) {
        let (r, mac) = (d.r, d.mac);
        let mut rng = Rng(0x9e3779b97f4a7c15);
        d.force.store(true, Ordering::Relaxed);
        let probe = { let mut b = Vec::new(); eth(mac, 0x88b5, &mut b); for _ in 0..46 { b.push(rng.next()) } b };
        let mut speed = 0;
        for s in [2500, 1000] {
            loopback(r, Some(s));
            udelay(20_000);
            drain(d);
            if !roundtrip(d, &probe, None, 1, 50).is_empty() { speed = s; break }
            crate::println!("igc selftest: no frames back in MAC loopback at {} Mb/s", s);
            counters(r);
        }
        if speed == 0 { loopback(r, None); d.force.store(false, Ordering::Relaxed); return }
        drain(d);
        let mode = alloc::format!("MAC loopback {} Mb/s", speed);
        let mut fails = 0;
        let mut check = |name: &str, ok: bool| {
            crate::println!("igc selftest [{}]: {} {}", mode, name, if ok { "ok" } else { "FAILED" });
            if !ok { fails += 1; counters(r) }
        };
        // 1. raw frames come back byte-identical (CRC stripped)
        for n in [60usize, 61, 1514] {
            let mut f = Vec::new(); eth(mac, 0x88b5, &mut f);
            while f.len() < n { f.push(rng.next()) }
            let g = roundtrip(d, &f, None, 1, 50);
            check(&alloc::format!("raw {} bytes", n), g.len() == 1 && g[0].0 == f);
        }
        // 2. checksum offload both ways: the card fills TCP/UDP checksums on
        // transmit and reports them verified (L4I / UDPCS) on receive
        for (proto, n) in [(6u8, 1), (6, 1460), (17, 1), (17, 1472)] {
            let f = ip_frame(mac, proto, n, &mut rng);
            let g = roundtrip(d, &f, None, 1, 50);
            let at = f.len() - n;
            let bit = if proto == 6 { RX_L4I } else { RX_UDPCS };
            let ok = g.len() == 1 && g[0].0.len() == f.len().max(60) && ip_ok(&g[0].0) && l4_ok(&g[0].0)
                && g[0].0[at..at + n] == f[at..] && g[0].1 & bit != 0 && g[0].1 & RX_L4E == 0 && g[0].1 & RX_IPCS != 0;
            check(&alloc::format!("IPv4 {} + header checksum offload, {} byte payload, verified by the card", if proto == 6 { "TCP" } else { "UDP" }, n), ok);
        }
        // IPv4 header checksum alone (an ICMP-like frame: protocol 1)
        let mut f = ip_frame(mac, 17, 32, &mut rng);
        f[23] = 1;
        let g = roundtrip(d, &f, None, 1, 50);
        check("IPv4 header checksum offload on a non-TCP/UDP frame", g.len() == 1 && ip_ok(&g[0].0) && g[0].1 & RX_IPCS != 0 && g[0].0[34..] == f[34..]);
        // IPv6 TCP/UDP checksum offload
        for (proto, n) in [(6u8, 1), (6, 1440), (17, 1), (17, 1452)] {
            let f = ip6_frame(mac, proto, n, &mut rng);
            let g = roundtrip(d, &f, None, 1, 50);
            let at = f.len() - n;
            let bit = if proto == 6 { RX_L4I } else { RX_UDPCS };
            let ok = g.len() == 1 && g[0].0.len() == f.len().max(60) && crate::nic::l4_ok(&g[0].0)
                && g[0].0[at..at + n] == f[at..] && g[0].1 & bit != 0 && g[0].1 & RX_L4E == 0;
            check(&alloc::format!("IPv6 {} checksum offload, {} byte payload, verified by the card", if proto == 6 { "TCP" } else { "UDP" }, n), ok);
        }
        // a wrong IPv4 header checksum is flagged (IPE) and dropped
        let mut bad = ip_frame(mac, 17, 20, &mut rng);
        bad[24] ^= 0x55;
        d.raw.store(true, Ordering::Relaxed);
        let g = roundtrip(d, &bad, None, 1, 20);
        d.raw.store(false, Ordering::Relaxed);
        check("bad IPv4 header checksum flagged by the card and dropped", g.is_empty() && d.last_status.load(Ordering::Relaxed) & RX_IPE != 0);
        // 3. a frame with a wrong TCP checksum is flagged (L4E) and dropped, not delivered
        let mut bad = ip_frame(mac, 6, 100, &mut rng);
        bad[50] = 0xde; bad[51] = 0xad;
        d.raw.store(true, Ordering::Relaxed);
        let g = roundtrip(d, &bad, None, 1, 20);
        d.raw.store(false, Ordering::Relaxed);
        check("bad TCP checksum flagged by the card and dropped", g.is_empty() && d.last_status.load(Ordering::Relaxed) & RX_L4E != 0);
        // 4. TSO: one 64 KiB TCP frame comes back as MSS-sized segments, each verified by the card
        let mss = 1448usize;
        let n = TSO_FRAME - 54;
        let f = ip_frame(mac, 6, n, &mut rng);
        let segs = roundtrip(d, &f, Some(mss as u16), n.div_ceil(mss), 200);
        let seq0 = u32::from_be_bytes([f[38], f[39], f[40], f[41]]);
        let mut data = Vec::new();
        let mut ok = segs.len() == n.div_ceil(mss);
        for (k, (s, st)) in segs.iter().enumerate() {
            let seq = u32::from_be_bytes([s[38], s[39], s[40], s[41]]);
            let tot = u16::from_be_bytes([s[16], s[17]]) as usize;
            ok &= ip_ok(s) && l4_ok(s) && tot == s.len() - 14 && seq.wrapping_sub(seq0) as usize == k * mss && st & RX_L4I != 0;
            data.extend_from_slice(&s[54..]);
        }
        ok &= data[..] == f[54..];
        check(&alloc::format!("TSO {} bytes -> {} segments", n, segs.len()), ok);
        // 5. TSO with a small MSS on a frame that fits one MTU (PPPoE/VPN peers)
        let f = ip_frame(mac, 6, 1460, &mut rng);
        let segs = roundtrip(d, &f, Some(1400), 2, 50);
        check("TSO of a 1514-byte frame at MSS 1400 -> 2 segments", segs.len() == 2 && segs.iter().all(|(s, _)| ip_ok(s) && l4_ok(s)) && segs[0].0.len() == 54 + 1400);
        // IPv6 TSO: 64 KiB in MSS 1428 segments (1500 MTU - 40 - 20 - 12 options' worth)
        let mss6 = 1428usize;
        let n = TSO_FRAME - 74;
        let f = ip6_frame(mac, 6, n, &mut rng);
        let segs = roundtrip(d, &f, Some(mss6 as u16), n.div_ceil(mss6), 200);
        let mut data = Vec::new();
        let mut ok = segs.len() == n.div_ceil(mss6);
        for (k, (s, st)) in segs.iter().enumerate() {
            let seq = u32::from_be_bytes([s[58], s[59], s[60], s[61]]);
            let plen = u16::from_be_bytes([s[18], s[19]]) as usize;
            ok &= crate::nic::l4_ok(s) && plen == s.len() - 54 && seq.wrapping_sub(seq0) as usize == k * mss6 && st & RX_L4I != 0;
            data.extend_from_slice(&s[74..]);
        }
        ok &= data[..] == f[74..];
        check(&alloc::format!("IPv6 TSO {} bytes -> {} segments", n, segs.len()), ok);
        drain(d);
        // 6. interrupts: ping-pong one frame at a time, waiting for MSI-X each time
        for itr in [0u32, 4, 8, 12, 49] {
            r.w(eitr(VEC_QUEUE), 1 << 31 | itr << 2);
            let irq0 = d.irqs.load(Ordering::Relaxed);
            let t0 = crate::time::now();
            let mut done = 0;
            for _ in 0..2000 {
                if !d.send(probe.len(), None, &mut |b| b.copy_from_slice(&probe)) { break }
                d.flush();
                let end = crate::time::now() + 5_000_000;
                let mut got = false;
                while !got && crate::time::now() < end {
                    got = d.recv(&mut |_| {});
                    if !got && !d.has_rx() { wait_irq(d) } // has_rx re-armed the vector
                }
                if !got { break }
                done += 1;
            }
            let ns = crate::time::now() - t0;
            let irqs = d.irqs.load(Ordering::Relaxed) - irq0;
            check(&alloc::format!("interrupt ping-pong, throttle {} us: {} round trips, {:.1} us each, {} interrupts", itr, done, ns as f64 / 1000.0 / done.max(1) as f64, irqs),
                done == 2000 && irqs >= 1000);
        }
        r.w(eitr(VEC_QUEUE), 1 << 31 | ITR_US << 2);
        drain(d);
        // 7. speed: up to 256 frames in flight for 300 ms, polling
        for (name, len, gso) in [("64 B frames", 60usize, None), ("1514 B frames", 1514, None), ("TSO 64 KiB", TSO_FRAME, Some(mss as u16))] {
            let f = if gso.is_some() { ip_frame(mac, 6, len - 54, &mut rng) } else { let mut f = Vec::new(); eth(mac, 0x88b5, &mut f); f.resize(len, 0x5a); f };
            let (mut sent, mut got, mut bytes, mut pkts) = (0u64, 0u64, 0u64, 0u64);
            let (mut txc, mut rxc) = (0u64, 0u64);
            let tsc = crate::arch::cpu::rdtsc;
            let t0 = crate::time::now();
            while crate::time::now() - t0 < 300_000_000 {
                // cycles inside the driver only: a frame's copy-in (memcpy) counts toward send
                let burst = pkts;
                while sent - got < 256 {
                    let c = tsc();
                    if !(d.can_send() && d.send(f.len(), gso, &mut |b| b.copy_from_slice(&f))) { break }
                    txc += tsc() - c;
                    pkts += 1;
                    sent += if gso.is_some() { (len - 54).div_ceil(mss) as u64 } else { 1 };
                }
                if pkts > burst {
                    let c = tsc();
                    d.flush();
                    txc += tsc() - c;
                }
                loop {
                    let c = tsc();
                    if !d.recv(&mut |b| bytes += b.len() as u64) { break }
                    rxc += tsc() - c;
                    got += 1;
                }
            }
            let ns = crate::time::now() - t0;
            let khz = crate::time::tsc_khz();
            let (tx_ns, rx_ns) = (txc * 1_000_000 / khz / pkts.max(1), rxc * 1_000_000 / khz / got.max(1));
            crate::println!("igc selftest [{}]: {}: {} frames/s, {:.2} Gbit/s; driver CPU: send {} ns per call, receive {} ns per frame (one-way capacity: send {:.2} M/s, receive {:.2} M/s)",
                mode, name, got * 1_000_000_000 / ns, (bytes * 8) as f64 / ns as f64, tx_ns, rx_ns,
                1000.0 / tx_ns.max(1) as f64, 1000.0 / rx_ns.max(1) as f64);
            drain(d);
        }
        loopback(r, None);
        d.force.store(false, Ordering::Relaxed);
        crate::println!("igc selftest: {} failures", fails);
    }
}
