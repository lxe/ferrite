//! AF_INET/AF_INET6 sockets over smoltcp, on the virtio-net interface.
//!
//! One stack lock guards the interface, device and socket set. Polling runs
//! inline after socket operations, and for received packets and smoltcp
//! timers in `softirq()` on return to user mode and in the idle loop, never
//! in the interrupt handler itself (see docs/research/net-plan.md).
use alloc::{collections::{BTreeMap, VecDeque}, sync::{Arc, Weak}, vec, vec::Vec};
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{dhcpv4, tcp, udp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpListenEndpoint, Ipv4Address};
use crate::errno::*;
use crate::fs::{File, Inode, IoBuf, IoSrc, Stat, S_IFSOCK};
use crate::mm::uaccess;
use crate::net::{In, Iov, Out};
use crate::sync::{RawSpinLock, SpinLock};
use crate::task::wait::{wait_until, WaitQueue};
use crate::nic::Nic;
use super::netconsole::{self, Netconsole};

pub const AF_INET: u16 = 2;
pub const AF_INET6: u16 = 10;
const SOCK_STREAM: u32 = 1;
const SOCK_DGRAM: u32 = 2;
const MSG_PEEK: u32 = 2;
const MSG_TRUNC: u32 = 0x20;
const MSG_DONTWAIT: u32 = 0x40;
const MSG_WAITALL: u32 = 0x100;
const MSG_NOSIGNAL: u32 = 0x4000;
const POLLIN: u32 = 1; const POLLOUT: u32 = 4; const POLLERR: u32 = 8; const POLLHUP: u32 = 0x10;
const POLLRDNORM: u32 = 0x40; const POLLWRNORM: u32 = 0x100; const POLLRDHUP: u32 = 0x2000;

/// Default TCP buffer per direction. 256 KiB capped vhost throughput at
/// ~60 Gbit/s (window-limited); 1 MiB reached ~87 and 4 MiB gave no more.
const TCP_BUF: usize = 1024 * 1024;
/// Receive buffer per connection (the window a peer can fill).
const TCP_RCVBUF: usize = 1024 * 1024;
const UDP_PKTS: usize = 256;
const UDP_BUF: usize = 256 * 1024;
const LISTEN_POOL: usize = 8;
const LISTEN_BUF: usize = 64 * 1024;
/// Direct 2-copy loopback TCP ring size (256 KiB per direction = 512 KiB/pair,
/// staying hot in L2 cache instead of thrashing 2 MiB across 3 copies in smoltcp).
const LOOP_RING_CAP: usize = 256 * 1024;
const LOOP_RING_POOL_MAX: usize = 16;

struct LoopBuf {
    buf: Vec<u8>,
    head: usize,
    len: usize,
    wr_closed: bool,
    rd_closed: bool,
}

static LOOP_RING_POOL: RawSpinLock<Vec<Vec<u8>>> = RawSpinLock::new(Vec::new());

impl LoopBuf {
    fn new() -> Self {
        let buf = LOOP_RING_POOL.lock().pop().unwrap_or_else(|| vec![0u8; LOOP_RING_CAP]);
        Self { buf, head: 0, len: 0, wr_closed: false, rd_closed: false }
    }
}

impl Drop for LoopBuf {
    fn drop(&mut self) {
        if self.buf.len() == LOOP_RING_CAP {
            let mut pool = LOOP_RING_POOL.lock();
            if pool.len() < LOOP_RING_POOL_MAX {
                pool.push(core::mem::take(&mut self.buf));
            }
        }
    }
}

struct LoopChan {
    st: RawSpinLock<LoopBuf>,
    wr_wq: Arc<WaitQueue>,
    rd_wq: Arc<WaitQueue>,
}

#[derive(Clone)]
struct LoopEnd {
    tx: Arc<LoopChan>,
    rx: Arc<LoopChan>,
    local: IpEndpoint,
    remote: IpEndpoint,
}

static LOOP_LISTENERS: RawSpinLock<Vec<(IpListenEndpoint, Weak<Sock>)>> = RawSpinLock::new(Vec::new());

/// Per-non-init `NetNs` IP/loopback state (loopback-only, no NIC, no default route).
pub struct NetNsState {
    loop_listeners: RawSpinLock<Vec<(IpListenEndpoint, Weak<Sock>)>>,
    net: SpinLock<Option<Net>>,
}

impl NetNsState {
    pub fn new() -> Self {
        Self {
            loop_listeners: RawSpinLock::new(Vec::new()),
            net: SpinLock::new(None),
        }
    }

    fn ensure_net(slot: &mut Option<Net>) -> &mut Net {
        slot.get_or_insert_with(|| {
            let lq = Arc::new(SpinLock::new(Loop { q: VecDeque::new(), free: Vec::new() }));
            let mut virt = Virt(None, lq);
            let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress([0x02, 0, 0, 0, 0, 1])));
            cfg.random_seed = rand64();
            let mut iface = Interface::new(cfg, &mut virt, now());
            let lo = IpCidr::new(IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)), 8);
            iface.update_ip_addrs(|a| { let _ = a.push(lo); });
            Net {
                iface,
                dev: virt,
                set: SocketSet::new(Vec::new()),
                dhcp: None,
                dhcp_configured: false,
                netconsole: None,
                orphans: Vec::new(),
                next_port: 32768 + (rand64() as u16 & 0x3fff),
                deadline: u64::MAX,
                tcp_pool: Vec::new(),
                lis_pool: Vec::new(),
                mcast_refs: BTreeMap::new(),
            }
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut Net) -> R) -> R {
        let mut g = self.net.lock();
        let n = Self::ensure_net(&mut g);
        f(n)
    }

    fn poll(&self) {
        let mut g = self.net.lock();
        let Some(n) = g.as_mut() else { return };
        let t = now();
        for _ in 0..8 {
            if n.iface.poll(t, &mut n.dev, &mut n.set) == smoltcp::iface::PollResult::None && !n.dev.has_rx() { break }
        }
    }
}

fn loop_listener_find_in(ns: &crate::ns::NetNs, addr: Ipv4Address, port: u16) -> Option<Arc<Sock>> {
    let mut ls = if ns.is_init {
        LOOP_LISTENERS.lock()
    } else {
        ns.inet.as_ref()?.loop_listeners.lock()
    };
    let mut found = None;
    ls.retain(|(ep, w)| {
        if w.strong_count() == 0 { return false }
        if found.is_none() && ep.port == port {
            let addr_ok = match ep.addr {
                None => true,
                Some(IpAddress::Ipv4(a)) => a == addr,
                #[allow(unreachable_patterns)]
                _ => false,
            };
            if addr_ok {
                // Only upgrade the single matching entry; storing it in `found`
                // guarantees `Sock::drop` can never fire while `ls` is held.
                if let Some(s) = w.upgrade() {
                    found = Some(s);
                } else {
                    return false;
                }
            }
        }
        true
    });
    found
}

// ---- device glue ----

/// The interface's device: the virtio NIC (if any) plus a loop queue for
/// frames addressed to ourselves (127/8 and our own address). smoltcp marks
/// those with `PacketMeta::local`; they are built straight into a loop
/// buffer and come back on the next receive, with no checksum or
/// segmentation work (the whole 64 KiB TSO segment is delivered as one).
struct Virt(Option<&'static dyn Nic>, Arc<SpinLock<Loop>>);
struct Loop { q: VecDeque<Vec<u8>>, free: Vec<Vec<u8>> }
const LOOP_FREE_MAX: usize = 64;
/// Largest frame on the loop path: a 64 KiB TCP segment plus headers.
const LOOP_FRAME: usize = 65536 + 14;

static LO_BYTES: AtomicU64 = AtomicU64::new(0);
static LO_PKTS: AtomicU64 = AtomicU64::new(0);
static ETH_RX_BYTES: AtomicU64 = AtomicU64::new(0);
static ETH_RX_PKTS: AtomicU64 = AtomicU64::new(0);
static ETH_TX_BYTES: AtomicU64 = AtomicU64::new(0);
static ETH_TX_PKTS: AtomicU64 = AtomicU64::new(0);

enum Rx { Nic(&'static dyn Nic), Loop(Vec<u8>, Arc<SpinLock<Loop>>) }
struct Tx { nic: Option<&'static dyn Nic>, loop_q: Arc<SpinLock<Loop>>, gso: Option<u16>, local: bool }
impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        match self {
            Rx::Loop(b, lq) => {
                LO_BYTES.fetch_add(b.len() as u64, Ordering::Relaxed);
                LO_PKTS.fetch_add(1, Ordering::Relaxed);
                let r = { let _s = crate::prof::span(crate::prof::P::LoopRx); f(&b) };
                let mut l = lq.lock();
                if l.free.len() < LOOP_FREE_MAX { l.free.push(b); }
                r
            }
            Rx::Nic(d) => {
                let mut f = Some(f);
                let mut out = None;
                d.recv(&mut |b| {
                    ETH_RX_BYTES.fetch_add(b.len() as u64, Ordering::Relaxed);
                    ETH_RX_PKTS.fetch_add(1, Ordering::Relaxed);
                    crate::prof::add(crate::prof::P::NicRx, b.len() as u64);
                    if let Some(cb) = f.take() {
                        out = Some(cb(b));
                    }
                });
                // A NIC driver may drop corrupted/fragmented frames inside recv() and find
                // no valid frame remaining; smoltcp treats an empty slice as a cleanly dropped packet.
                match (out, f) {
                    (Some(r), _) => r,
                    (None, Some(cb)) => cb(&[]),
                    (None, None) => unreachable!(),
                }
            }
        }
    }
}
impl TxToken for Tx {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let d = match self.nic {
            Some(d) if !self.local => d,
            _ => {
                let mut b = self.loop_q.lock().free.pop().unwrap_or_default();
                b.resize(len, 0);
                let r = { let _s = crate::prof::span(crate::prof::P::LoopTx); f(&mut b) };
                if self.local { self.loop_q.lock().q.push_back(b); }
                return r;
            }
        };
        ETH_TX_BYTES.fetch_add(len as u64, Ordering::Relaxed);
        ETH_TX_PKTS.fetch_add(1, Ordering::Relaxed);
        crate::prof::add(crate::prof::P::NicTx, len as u64);
        let mut f = Some(f);
        let mut out = None;
        d.send(len, self.gso, &mut |b| {
            if let Some(cb) = f.take() {
                out = Some(cb(b));
            }
        });
        match (out, f) {
            (Some(r), _) => r,
            (None, Some(cb)) => {
                // ring full after all: build into scratch and drop the frame
                let mut s = vec![0u8; len];
                cb(&mut s)
            }
            (None, None) => unreachable!(),
        }
    }
    fn set_meta(&mut self, meta: smoltcp::phy::PacketMeta) {
        self.gso = meta.segmentation_offload_size.map(|n| n.get());
        self.local = meta.local;
    }
}
impl Virt {
    fn tx(&self) -> Tx { Tx { nic: self.0, loop_q: self.1.clone(), gso: None, local: false } }
    fn has_rx(&self) -> bool { !self.1.lock().q.is_empty() || self.0.is_some_and(|d| d.has_rx()) }
}
impl Device for Virt {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx;
    fn receive(&mut self, _t: Instant) -> Option<(Rx, Tx)> {
        if let Some(b) = self.1.lock().q.pop_front() { return Some((Rx::Loop(b, self.1.clone()), self.tx())) }
        match self.0 { Some(d) if d.has_rx() => Some((Rx::Nic(d), self.tx())), _ => None }
    }
    fn transmit(&mut self, _t: Instant) -> Option<Tx> {
        // a full NIC ring holds back loop traffic too; it drains in microseconds
        match self.0 { Some(d) if !d.can_send() => None, _ => Some(self.tx()) }
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        match self.0 {
            Some(d) => {
                c.max_transmission_unit = 1514;
                if d.csum() {
                    // the driver leaves TCP/UDP checksums partial for the host, and
                    // the host has verified (or generated) what it delivers
                    c.checksum.tcp = smoltcp::phy::Checksum::None;
                    c.checksum.udp = smoltcp::phy::Checksum::None;
                }
                if d.ipv4_csum() { c.checksum.ipv4 = smoltcp::phy::Checksum::None; }
                if let Some(n) = d.tso_frame() {
                    c.segmentation.tcpv4 = core::num::NonZeroUsize::new(n);
                    if d.tso_v6() { c.segmentation.tcpv6 = core::num::NonZeroUsize::new(n); }
                }
            }
            None => {
                // loopback only: frames never leave memory
                c.max_transmission_unit = LOOP_FRAME;
                c.checksum = smoltcp::phy::ChecksumCapabilities::ignored();
            }
        }
        c
    }
}

// ---- the stack ----

struct Net {
    iface: Interface,
    dev: Virt,
    set: SocketSet<'static>,
    dhcp: Option<SocketHandle>,
    dhcp_configured: bool,
    netconsole: Option<Netconsole>,
    orphans: Vec<SocketHandle>,
    next_port: u16,
    deadline: u64,
    /// Closed TCP sockets kept with their buffers: a new connection reuses
    /// one instead of allocating and zeroing 512 KiB.
    tcp_pool: Vec<tcp::Socket<'static>>,
    lis_pool: Vec<tcp::Socket<'static>>,
    mcast_refs: BTreeMap<IpAddress, usize>,
}
static NET: crate::sync::lock_order::OrderedSpinLock<crate::sync::lock_order::NetLevel, Option<Net>> =
    crate::sync::lock_order::OrderedSpinLock::new(None);
static PENDING: AtomicBool = AtomicBool::new(false);
static RESOLV_DIRTY: AtomicBool = AtomicBool::new(false);

/// DNS and autoconfig state exposed through Linux-standard `/proc/net/pnp`
/// (and synced into `/etc/resolv.conf` from process context via `kworker`).
struct PnpState {
    proto: &'static str,
    dns: Vec<Ipv4Address>,
    server: Option<Ipv4Address>,
    seq: i64,
}
static PNP: SpinLock<PnpState> = SpinLock::new(PnpState {
    proto: "NONE",
    dns: Vec::new(),
    server: None,
    seq: 1,
});

fn pnp_snapshot() -> (Vec<u8>, i64) {
    let p = PNP.lock();
    let mut s = alloc::format!("#PROTO: {}\n", p.proto);
    for d in &p.dns {
        s.push_str(&alloc::format!("nameserver {}\n", d));
    }
    if let Some(srv) = p.server {
        s.push_str(&alloc::format!("bootserver {}\n", srv));
    }
    (s.into_bytes(), p.seq)
}

/// `/proc/net/pnp` inode whose `stat()` updates `size`/`mtime`/`ctime` on each
/// lease change so glibc's `resolv.conf` watcher reloads when symlinked here.
struct PnpFile { ino: u64 }
impl Inode for PnpFile {
    fn stat(&self) -> Stat {
        let (data, seq) = pnp_snapshot();
        Stat {
            dev: 3, ino: self.ino, mode: crate::fs::S_IFREG | 0o444, nlink: 1,
            size: data.len() as u64, blksize: 1024, mtime: (seq, 0), ctime: (seq, 0),
            ..Default::default()
        }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let (data, _) = pnp_snapshot();
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        buf.put(0, &data[off as usize..off as usize + n])?;
        Ok(n)
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { 0x9fa0 }
}

struct NetDevFile { ino: u64 }
impl NetDevFile {
    fn snapshot() -> Vec<u8> {
        let lo_b = LO_BYTES.load(Ordering::Relaxed);
        let lo_p = LO_PKTS.load(Ordering::Relaxed);
        let mut s = alloc::format!(
            "Inter-|   Receive                                                |  Transmit\n\
             \x20face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n\
             \x20   lo: {:>7} {:>7}    0    0    0     0          0         0 {:>8} {:>7}    0    0    0     0       0          0\n",
            lo_b, lo_p, lo_b, lo_p
        );
        let netns = crate::task::current().ns().net_ns.clone();
        if netns.is_init && interface_snapshot().0.is_some() {
            let rx_b = ETH_RX_BYTES.load(Ordering::Relaxed);
            let rx_p = ETH_RX_PKTS.load(Ordering::Relaxed);
            let tx_b = ETH_TX_BYTES.load(Ordering::Relaxed);
            let tx_p = ETH_TX_PKTS.load(Ordering::Relaxed);
            s.push_str(&alloc::format!(
                "  eth0: {:>7} {:>7}    0    0    0     0          0         0 {:>8} {:>7}    0    0    0     0       0          0\n",
                rx_b, rx_p, tx_b, tx_p
            ));
        }
        s.into_bytes()
    }
}
impl Inode for NetDevFile {
    fn stat(&self) -> Stat {
        Stat {
            dev: 3, ino: self.ino, mode: crate::fs::S_IFREG | 0o444, nlink: 1,
            size: 0, blksize: 1024, ..Default::default()
        }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let data = Self::snapshot();
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        buf.put(0, &data[off as usize..off as usize + n])?;
        Ok(n)
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { 0x9fa0 }
}

/// Linux-standard `/proc/net/route` table exposing the default gateway and
/// connected IPv4 subnet route on `eth0` (read by `tailscale`, `netstat`, etc.).
struct NetRouteFile { ino: u64 }
impl NetRouteFile {
    fn snapshot() -> Vec<u8> {
        let mut s = alloc::string::String::from(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n"
        );
        let netns = crate::task::current().ns().net_ns.clone();
        if netns.is_init {
            let (_mac, ipv4, gw) = interface_snapshot();
            if let Some(g) = gw {
                let gw_hex = u32::from_ne_bytes(g);
                s.push_str(&alloc::format!(
                    "eth0\t00000000\t{:08X}\t0003\t0\t0\t0\t00000000\t0\t0\t0\n",
                    gw_hex
                ));
            }
            if let Some((ip, pfx)) = ipv4 {
                let mask_be = if pfx == 0 { 0u32 } else { !0u32 << (32 - pfx.min(32)) };
                let mask_b = mask_be.to_be_bytes();
                let net_b = [ip[0] & mask_b[0], ip[1] & mask_b[1], ip[2] & mask_b[2], ip[3] & mask_b[3]];
                s.push_str(&alloc::format!(
                    "eth0\t{:08X}\t00000000\t0001\t0\t0\t0\t{:08X}\t0\t0\t0\n",
                    u32::from_ne_bytes(net_b),
                    u32::from_ne_bytes(mask_b)
                ));
            }
        }
        s.into_bytes()
    }
}
impl Inode for NetRouteFile {
    fn stat(&self) -> Stat {
        Stat {
            dev: 3, ino: self.ino, mode: crate::fs::S_IFREG | 0o444, nlink: 1,
            size: 0, blksize: 1024, ..Default::default()
        }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let data = Self::snapshot();
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        buf.put(0, &data[off as usize..off as usize + n])?;
        Ok(n)
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { 0x9fa0 }
}

/// Sync learned DNS servers into `/etc/resolv.conf` (runs in process context,
/// never under `NET.lock()`). Skips silently if `/etc/resolv.conf` is a symlink
/// (e.g. pointing to `/proc/net/pnp`) or `/etc` is read-only.
pub fn sync_resolv_conf() {
    let dns: Vec<Ipv4Address> = PNP.lock().dns.clone();
    if dns.is_empty() { return }
    let mut text = alloc::string::String::new();
    for d in &dns {
        text.push_str(&alloc::format!("nameserver {}\n", d));
    }
    let Ok(etc) = crate::fs::resolve_inode(None, b"/etc", true) else { return };
    if let Ok(existing) = etc.lookup(b"resolv.conf") {
        if existing.kind() == crate::fs::S_IFLNK {
            return;
        }
        let _ = existing.truncate(0);
        let _ = existing.write_at(0, &crate::fs::IoSrc::K(text.as_bytes()), None);
        return;
    }
    if let Ok(f) = etc.create(b"resolv.conf", crate::fs::S_IFREG | 0o644, 0) {
        let _ = f.write_at(0, &crate::fs::IoSrc::K(text.as_bytes()), None);
    }
}

#[inline]
fn flush_resolv_sync() {
    if RESOLV_DIRTY.load(Ordering::Relaxed) && crate::task::kthread::ready() {
        if RESOLV_DIRTY.swap(false, Ordering::AcqRel) {
            crate::task::kthread::enqueue(sync_resolv_conf);
        }
    }
}

/// Snapshot of active network interface state for `NETLINK_ROUTE` (`RTM_GETLINK`,
/// `RTM_GETADDR`, `RTM_GETROUTE`): `(eth0_mac, eth0_ipv4_cidr, default_ipv4_gw)`.
pub fn interface_snapshot() -> (Option<[u8; 6]>, Option<([u8; 4], u8)>, Option<[u8; 4]>) {
    let mut tok = crate::sync::lock_order::LockToken::unlocked();
    let (g, _net_tok) = NET.lock(&mut tok);
    let Some(n) = g.as_ref() else { return (None, None, None) };
    let mac = n.dev.0.map(|d| d.mac());
    let mut ipv4 = None;
    for cidr in n.iface.ip_addrs() {
        let IpAddress::Ipv4(a) = cidr.address() else { continue };
        let o = a.octets();
        if o[0] != 127 {
            ipv4 = Some((o, cidr.prefix_len()));
            break;
        }
    }
    let gw = if ipv4.is_some() { PNP.lock().server.map(|a| a.octets()) } else { None };
    (mac, ipv4, gw)
}

static LINK_UP_PENDING: AtomicBool = AtomicBool::new(false);

/// Called by NIC drivers (e.g. Intel `igc`) when link transitions UP: schedule
/// an immediate DHCP backoff reset inside `poll_locked()`.
///
/// Must NEVER acquire `NET.lock()` directly because `igc::has_rx()` invokes
/// `link_change() -> on_link_up()` while `poll_locked()` already holds `NET`.
pub fn on_link_up() {
    LINK_UP_PENDING.store(true, Ordering::Release);
    wake();
}

fn now() -> Instant { Instant::from_micros((crate::time::now() / 1000) as i64) }

/// Interrupt context: note that the stack has work. The real work runs in softirq().
pub fn wake() {
    PENDING.store(true, Ordering::Release);
}

/// Run pending network work (received frames, smoltcp timers).
#[inline]
pub fn softirq() {
    if PENDING.load(Ordering::Acquire) || LINK_UP_PENDING.load(Ordering::Acquire) {
        let _s = crate::prof::span(crate::prof::P::Softirq);
        poll();
    }
    flush_resolv_sync();
}
pub fn pending() -> bool {
    PENDING.load(Ordering::Relaxed)
        || LINK_UP_PENDING.load(Ordering::Relaxed)
        || (RESOLV_DIRTY.load(Ordering::Relaxed) && crate::task::kthread::ready())
}

type RouteEvent = (Option<[u8; 6]>, Option<([u8; 4], u8)>, Option<[u8; 4]>);

fn poll() {
    let _s = crate::prof::span(crate::prof::P::Poll);
    PENDING.store(false, Ordering::Release);
    let route_ev = {
        let mut tok = crate::sync::lock_order::LockToken::unlocked();
        let (mut g, mut net_tok) = NET.lock(&mut tok);
        let Some(n) = g.as_mut() else { return };
        poll_locked(n, &mut net_tok)
    };
    if let Some((mac, ipv4, gw)) = route_ev {
        super::netlink::emit_route_change(mac, ipv4, gw);
    }
    flush_resolv_sync();
}

/// Sockets whose state changes are woken by smoltcp itself, through the
/// wait-queue wakers registered in `Sock::register`.
fn poll_locked(n: &mut Net, net_tok: &mut crate::sync::lock_order::LockToken<crate::sync::lock_order::NetLevel>) -> Option<RouteEvent> {
    let t = now();
    let reset_dhcp_if_link_up = |n: &mut Net| -> bool {
        if !LINK_UP_PENDING.swap(false, Ordering::AcqRel) { return false }
        if let Some(dh) = n.dhcp {
            if !n.dhcp_configured {
                n.set.get_mut::<dhcpv4::Socket>(dh).reset();
                return true;
            }
        }
        false
    };
    reset_dhcp_if_link_up(n);
    // NAPI-style budget: drain RX and multi-packet egress bursts (smoltcp emits at most
    // one UDP datagram per socket per egress pass, and returns PollResult::None when the
    // socket buffer wasn't previously full).
    for _ in 0..64 {
        let tx_before = ETH_TX_PKTS.load(Ordering::Relaxed).wrapping_add(LO_PKTS.load(Ordering::Relaxed));
        let r = { let _s = crate::prof::span(crate::prof::P::IfacePoll); n.iface.poll(t, &mut n.dev, &mut n.set) };
        if let Some(d) = n.dev.0 { d.flush() }
        let kicked = reset_dhcp_if_link_up(n);
        let tx_after = ETH_TX_PKTS.load(Ordering::Relaxed).wrapping_add(LO_PKTS.load(Ordering::Relaxed));
        if !kicked && r == smoltcp::iface::PollResult::None && !n.dev.has_rx() && tx_after == tx_before { break }
    }
    if n.dev.has_rx() { PENDING.store(true, Ordering::Release); }
    // Process DHCPv4 lease events (when booted with `ip=dhcp`)
    let mut route_ev: Option<RouteEvent> = None;
    if let Some(dh) = n.dhcp {
        if let Some(ev) = n.set.get_mut::<dhcpv4::Socket>(dh).poll() {
            let lo = IpCidr::new(IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)), 8);
            match ev {
                dhcpv4::Event::Configured(cfg) => {
                    n.dhcp_configured = true;
                    n.iface.update_ip_addrs(|a| {
                        a.clear();
                        let _ = a.push(IpCidr::Ipv4(cfg.address));
                        let _ = a.push(lo);
                    });
                    n.iface.routes_mut().remove_default_ipv4_route();
                    if let Some(gw) = cfg.router {
                        let _ = n.iface.routes_mut().add_default_ipv4_route(gw);
                    }
                    let dns_list: Vec<Ipv4Address> = cfg.dns_servers.iter().copied().collect();
                    crate::println!(
                        "inet: dhcp configured {} gw {:?} dns {:?}",
                        cfg.address, cfg.router, dns_list
                    );
                    {
                        let mut p = PNP.lock();
                        p.proto = "DHCP";
                        p.dns = dns_list;
                        p.server = Some(cfg.server.address);
                        p.seq += 1;
                    }
                    RESOLV_DIRTY.store(true, Ordering::Release);
                    route_ev = Some((
                        n.dev.0.map(|d| d.mac()),
                        Some((cfg.address.address().octets(), cfg.address.prefix_len())),
                        cfg.router.map(|g| g.octets()),
                    ));
                }
                dhcpv4::Event::Deconfigured => {
                    let was_configured = n.dhcp_configured;
                    n.dhcp_configured = false;
                    n.iface.update_ip_addrs(|a| { a.clear(); let _ = a.push(lo); });
                    n.iface.routes_mut().remove_default_ipv4_route();
                    if was_configured {
                        let mut p = PNP.lock();
                        p.proto = "DHCP";
                        p.dns.clear();
                        p.server = None;
                        p.seq += 1;
                        drop(p);
                        crate::println!("inet: dhcp lease lost");
                        route_ev = Some((n.dev.0.map(|d| d.mac()), None, None));
                    }
                }
            }
        }
    }
    // reap closed orphans
    let mut i = 0;
    while i < n.orphans.len() {
        let h = n.orphans[i];
        let st = n.set.get::<tcp::Socket>(h).state();
        if st == tcp::State::Closed || st == tcp::State::TimeWait { n.orphans.swap_remove(i); retire(n, h); } else { i += 1; }
    }
    // Netconsole is a consumer of the existing log ring, never a console
    // callback. A timer ensures lines emitted on an idle interface are sent.
    let send_logs = netconsole_ready(n);
    if send_logs { drain_netconsole(n); }
    // smoltcp's next timer
    let _pd = crate::prof::span(crate::prof::P::PollDelay);
    let d = match n.iface.poll_delay(t, &n.set) {
        Some(d) => crate::time::now() + d.total_micros() * 1000,
        None => u64::MAX,
    };
    let d = if send_logs { d.min(crate::time::now() + netconsole::INTERVAL_NS) } else { d };
    if d != n.deadline { n.deadline = d; crate::time::set_net_deadline_with(net_tok, d); }
    route_ev
}

fn netconsole_ready(n: &Net) -> bool {
    n.netconsole.is_some() && n.dev.0.is_some() && (n.dhcp.is_none() || n.dhcp_configured)
}

fn drain_netconsole(n: &mut Net) {
    let Some(console) = n.netconsole.as_mut() else { return };
    console.fill(&mut n.set);
    // smoltcp sends one UDP datagram per egress pass. Drain a burst while
    // TX makes progress, then let normal polling handle ARP and backpressure.
    for _ in 0..64 {
        let before = console.queued(&n.set);
        if before == 0 { break }
        n.iface.poll_egress(now(), &mut n.dev, &mut n.set);
        if let Some(d) = n.dev.0 { d.flush(); }
        if console.queued(&n.set) >= before { break }
    }
}

/// Best-effort synchronous panic flush, before stopping the other CPUs.
/// A panic may have occurred with the stack locked; never wait for that lock.
/// Poll ingress as well as egress to allow an outstanding ARP lookup to finish.
pub fn panic_netconsole() {
    let mut tok = crate::sync::lock_order::LockToken::unlocked();
    let Some((mut g, _net_tok)) = NET.try_lock(&mut tok) else { return };
    let Some(n) = g.as_mut() else { return };
    if !netconsole_ready(n) { return }
    let deadline = crate::time::now() + 200_000_000;
    loop {
        for _ in 0..64 {
            if !n.dev.has_rx() { break }
            n.iface.poll_ingress_single(now(), &mut n.dev, &mut n.set);
        }
        drain_netconsole(n);
        if crate::time::now() >= deadline { break }
        crate::arch::cpu::pause();
    }
}

/// Bring up the interface from `ip=ADDR/PREFIX[,GATEWAY]` (Linux-style
/// `ip=client::gw:netmask` also accepted); default is QEMU user networking.
pub fn init(cmdline: &str) {
    crate::nic::probe(cmdline);
    let dev = crate::nic::first();
    let mut virt = Virt(dev, Arc::new(SpinLock::new(Loop { q: VecDeque::new(), free: Vec::new() })));
    let mac = dev.map(|d| d.mac()).unwrap_or([0x02, 0, 0, 0, 0, 1]);
    let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    cfg.random_seed = rand64();
    let mut iface = Interface::new(cfg, &mut virt, now());
    let lo = IpCidr::new(IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)), 8);
    let mut set = SocketSet::new(Vec::new());
    let mut dhcp = None;
    let use_dhcp = cmdline.split(' ').any(|a| a == "ip=dhcp");
    if dev.is_some() && use_dhcp {
        iface.update_ip_addrs(|a| { let _ = a.push(lo); });
        let h = set.add(dhcpv4::Socket::new());
        dhcp = Some(h);
        PNP.lock().proto = "DHCP";
        crate::println!("inet: dhcp client starting, lo 127.0.0.1/8");
    } else if dev.is_some() {
        let (addr, prefix, gw) = parse_ip(cmdline).unwrap_or((Ipv4Address::new(10, 0, 2, 15), 24, Some(Ipv4Address::new(10, 0, 2, 2))));
        // the NIC address first: smoltcp picks the first address as the source for remote peers
        iface.update_ip_addrs(|a| { let _ = a.push(IpCidr::new(IpAddress::Ipv4(addr), prefix)); let _ = a.push(lo); });
        if let Some(g) = gw { let _ = iface.routes_mut().add_default_ipv4_route(g); }
        let mut p = PNP.lock();
        p.proto = "STATIC";
        let explicit_dns = parse_dns(cmdline);
        if !explicit_dns.is_empty() {
            p.dns = explicit_dns;
            p.seq += 1;
            RESOLV_DIRTY.store(true, Ordering::Release);
        } else if addr == Ipv4Address::new(10, 0, 2, 15) {
            p.dns.push(Ipv4Address::new(10, 0, 2, 3));
            p.seq += 1;
        }
        drop(p);
        crate::println!("inet: {}/{} gw {:?}, lo 127.0.0.1/8", addr, prefix, gw);
    } else {
        iface.update_ip_addrs(|a| { let _ = a.push(lo); });
    }
    // Expose `/proc/net/pnp` (Linux ipconfig.c standard), `/proc/net/dev`, and `/proc/net/route`
    let net_dir = crate::fs::tmpfs::TmpDir::new_root_mode(0o555);
    net_dir.insert(b"pnp", Arc::new(PnpFile { ino: crate::fs::alloc_ino() }));
    net_dir.insert(b"dev", Arc::new(NetDevFile { ino: crate::fs::alloc_ino() }));
    net_dir.insert(b"route", Arc::new(NetRouteFile { ino: crate::fs::alloc_ino() }));
    crate::fs::proc::register_root_entry("net", net_dir);

    let mut net = Net { iface, dev: virt, set, dhcp, dhcp_configured: false, netconsole: None, orphans: Vec::new(), next_port: 49152 + (rand64() % 8192) as u16, deadline: u64::MAX, tcp_pool: Vec::new(), lis_pool: Vec::new(), mcast_refs: BTreeMap::new() };
    if net.dev.0.is_some() {
        // Reserve an ephemeral source port through the usual allocator.
        if cmdline.split_ascii_whitespace().any(|arg| arg.starts_with("netconsole=")) {
            let port = ephemeral(&mut net);
            net.netconsole = Netconsole::new(cmdline, &mut net.set, port);
        }
    }
    if (use_dhcp && net.dhcp.is_some()) || net.netconsole.is_some() {
        // Kick off initial DHCPDISCOVER right away so lease is ready by userspace init
        let mut init_tok = crate::sync::lock_order::LockToken::<crate::sync::lock_order::NetLevel>::at_level();
        poll_locked(&mut net, &mut init_tok);
    }
    let mut tok = crate::sync::lock_order::LockToken::unlocked();
    *NET.lock(&mut tok).0 = Some(net);
}

fn parse_dns(cmdline: &str) -> Vec<Ipv4Address> {
    let mut out = Vec::new();
    for tok in cmdline.split(' ') {
        let Some(v) = tok.strip_prefix("dns=") else { continue };
        for part in v.split(',') {
            let mut o = [0u8; 4];
            let mut it = part.split('.');
            let mut ok = true;
            for b in o.iter_mut() {
                match it.next().and_then(|s| s.parse().ok()) {
                    Some(x) => *b = x,
                    None => { ok = false; break; }
                }
            }
            if ok && it.next().is_none() {
                out.push(Ipv4Address::from(o));
            }
        }
    }
    out
}

fn parse_ip(cmdline: &str) -> Option<(Ipv4Address, u8, Option<Ipv4Address>)> {
    let v = cmdline.split(' ').find_map(|a| a.strip_prefix("ip="))?;
    let p4 = |s: &str| -> Option<Ipv4Address> {
        let mut o = [0u8; 4];
        let mut it = s.split('.');
        for b in o.iter_mut() { *b = it.next()?.parse().ok()?; }
        Some(Ipv4Address::from(o))
    };
    if let Some((a, rest)) = v.split_once('/') {
        let (pre, gw) = match rest.split_once(',') { Some((p, g)) => (p, p4(g)), None => (rest, None) };
        return Some((p4(a)?, pre.parse().ok()?, gw));
    }
    // client-ip:server-ip:gw-ip:netmask:...
    let f: Vec<&str> = v.split(':').collect();
    let a = p4(f.first()?)?;
    let gw = f.get(2).and_then(|g| p4(g));
    let pre = f.get(3).and_then(|m| p4(m)).map(|m| u32::from_be_bytes(m.octets()).count_ones() as u8).unwrap_or(24);
    Some((a, pre, gw))
}

/// Pooled sockets per size: 16 x 2 MiB for connections, 16 x 128 KiB for listeners.
const POOL_MAX: usize = 16;

/// A TCP socket with `rb`/`sb` byte buffers, from the pool when sizes match.
/// TCP timestamp clock (RFC 7323): microseconds since boot, as Linux's
/// tcp_clock_us-based TSval. Timestamps let a peer holding the previous
/// connection on a reused 4-tuple in TIME_WAIT accept a new SYN (PAWS);
/// without them, reconnecting from a recently used port stalled for 1 s.
/// TCP timestamp clock: 1 ms per tick, as Linux. With a finer clock every
/// ACK carries a different value, and Linux cannot merge queued ACKs whose
/// options differ (tcp_add_backlog).
fn tsval() -> u32 { (crate::time::now() / 1_000_000) as u32 }

fn tcp_new(n: &mut Net, rb: usize, sb: usize) -> tcp::Socket<'static> {
    let mut s = tcp_alloc(n, rb, sb);
    s.set_tsval_generator(Some(tsval));
    s.set_loan_hooks(crate::nic::first().and_then(|d| d.loan_hooks()));
    s
}

fn tcp_alloc(n: &mut Net, rb: usize, sb: usize) -> tcp::Socket<'static> {
    let pool = if rb == TCP_RCVBUF && sb == TCP_BUF { Some(&mut n.tcp_pool) } else if rb == LISTEN_BUF && sb == LISTEN_BUF { Some(&mut n.lis_pool) } else { None };
    if let Some(mut s) = pool.and_then(|p| p.pop()) {
        s.set_nagle_enabled(true);
        s.set_keep_alive(None);
        s.set_timeout(None);
        s.set_ack_delay(Some(Duration::from_millis(10)));
        return s;
    }
    tcp::Socket::new(tcp::SocketBuffer::new(vec![0; rb]), tcp::SocketBuffer::new(vec![0; sb]))
}

/// Take a socket out of the set; TCP sockets go back to the pool.
fn retire(n: &mut Net, h: SocketHandle) {
    if let smoltcp::socket::Socket::Tcp(mut t) = n.set.remove(h) {
        t.abort(); // Closed; connect/listen reset the rest on reuse
        t.discard_rx(); // loaned NIC buffers go back now, not on reuse
        let (r, w) = (t.recv_capacity(), t.send_capacity());
        let pool = if r == TCP_RCVBUF && w == TCP_BUF { &mut n.tcp_pool } else if r == LISTEN_BUF && w == LISTEN_BUF { &mut n.lis_pool } else { return };
        if pool.len() < POOL_MAX { pool.push(t); }
    }
}

fn rand64() -> u64 { let mut b = [0u8; 8]; crate::random::fill(&mut b); u64::from_ne_bytes(b) }

fn ephemeral(n: &mut Net) -> u16 {
    n.next_port = if n.next_port >= 60999 { 32768 } else { n.next_port + 1 };
    n.next_port
}

// ---- sockets ----

#[derive(Default)]
struct St {
    h: Option<SocketHandle>,
    loop_end: Option<LoopEnd>,
    loop_accept: VecDeque<(LoopEnd, Arc<WaitQueue>)>,
    loop_backlog: usize,
    listen: Vec<SocketHandle>,
    listening: bool,
    local: Option<IpListenEndpoint>,
    remote: Option<IpEndpoint>,
    connecting: bool,
    err: i32,
    shut_rd: bool,
    shut_wr: bool,
    nodelay: bool,
    keepalive: bool,
    keepidle: i32,
    rcvbuf: i32,
    sndbuf: i32,
    /// SO_RCVBUF / SO_SNDBUF were set by the program
    rcvbuf_set: bool,
    sndbuf_set: bool,
    rcvtimeo: u64,
    sndtimeo: u64,
    udp_gso: u16,
    mcast: Vec<IpAddress>,
    opts: BTreeMap<(i32, i32), Vec<u8>>,
}

pub struct Sock {
    v6: bool,
    ty: u32,
    is_loop: AtomicBool,
    st: SpinLock<St>,
    wq: Arc<WaitQueue>,
    waker: core::task::Waker,
    ino: u64,
    me: Weak<Sock>,
    netns: Arc<crate::ns::NetNs>,
}

fn with<R>(f: impl FnOnce(&mut Net) -> R) -> KResult<R> {
    let mut tok = crate::sync::lock_order::LockToken::unlocked();
    let (mut g, _net_tok) = NET.lock(&mut tok);
    let n = g.as_mut().ok_or(ENETUNREACH)?;
    Ok(f(n))
}

fn cork(h: SocketHandle) -> bool {
    with(|n| {
        let Some(d) = n.dev.0 else { return false };
        let Some(seg) = d.tso_frame() else { return false };
        let s = n.set.get::<tcp::Socket>(h);
        let Some(r) = s.remote_endpoint() else { return false };
        let local = match r.addr { IpAddress::Ipv4(a) => a.is_loopback(), #[allow(unreachable_patterns)] _ => false } || n.iface.has_ip_addr(r.addr);
        let in_flight = s.send_queue() > s.unsent_queue();
        !local && in_flight && s.unsent_queue() + 1500 < seg && d.tx_busy()
    }).unwrap_or(false)
}

impl Sock {
    #[inline]
    fn with_net<R>(&self, f: impl FnOnce(&mut Net) -> R) -> KResult<R> {
        if self.netns.is_init {
            with(f)
        } else {
            Ok(self.netns.inet.as_ref().ok_or(ENETUNREACH)?.with(f))
        }
    }

    #[inline]
    fn flush_net(&self) {
        if self.netns.is_init {
            poll();
        } else if let Some(inet) = self.netns.inet.as_ref() {
            inet.poll();
        }
    }

    #[inline]
    fn cork_net(&self, h: SocketHandle) -> bool {
        if !self.netns.is_init { return false; }
        cork(h)
    }

    fn new(v6: bool, ty: u32) -> Arc<Sock> {
        Self::new_in(v6, ty, Arc::new(WaitQueue::new()), crate::task::current().ns().net_ns.clone())
    }
    fn new_in(v6: bool, ty: u32, wq: Arc<WaitQueue>, netns: Arc<crate::ns::NetNs>) -> Arc<Sock> {
        Arc::new_cyclic(|me| Sock {
            v6, ty,
            is_loop: AtomicBool::new(false),
            st: SpinLock::new(St { keepidle: 7200, rcvbuf: TCP_RCVBUF as i32, sndbuf: TCP_BUF as i32, ..Default::default() }),
            wq: wq.clone(), waker: core::task::Waker::from(wq), ino: crate::fs::alloc_ino(), me: me.clone(),
            netns,
        })
    }
    fn arc(&self) -> Option<Arc<Sock>> { self.me.upgrade() }

    /// Make smoltcp wake this socket's queue when the handle's state changes.
    fn register(&self, n: &mut Net, h: SocketHandle) {
        match n.set.get_mut::<smoltcp::socket::Socket>(h) {
            smoltcp::socket::Socket::Tcp(s) => { s.register_recv_waker(&self.waker); s.register_send_waker(&self.waker); }
            smoltcp::socket::Socket::Udp(s) => { s.register_recv_waker(&self.waker); s.register_send_waker(&self.waker); }
            _ => {}
        }
    }

    fn udp_handle(&self, st: &mut St) -> KResult<SocketHandle> {
        if let Some(h) = st.h { return Ok(h) }
        let h = self.with_net(|n| {
            let rx = udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; UDP_PKTS], vec![0; UDP_BUF]);
            let tx = udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; UDP_PKTS], vec![0; UDP_BUF]);
            let h = n.set.add(udp::Socket::new(rx, tx));
            self.register(n, h);
            h
        })?;
        st.h = Some(h);
        Ok(h)
    }

    /// Give a UDP socket a local port if it has none yet.
    fn udp_bind(&self, st: &mut St) -> KResult<SocketHandle> {
        let h = self.udp_handle(st)?;
        let ep = match st.local {
            Some(ep) => ep,
            None => {
                let ep = self.with_net(|n| IpListenEndpoint { addr: None, port: ephemeral(n) })?;
                st.local = Some(ep);
                ep
            }
        };
        self.with_net(|n| {
            let s = n.set.get_mut::<udp::Socket>(h);
            if !s.is_open() { s.bind(ep).map_err(|_| EADDRINUSE) } else { Ok(()) }
        })??;
        Ok(h)
    }

    /// Settle a nonblocking connect: clears `connecting`, records ECONNREFUSED.
    fn settle(st: &mut St, n: &Net) {
        if !st.connecting { return }
        let Some(h) = st.h else { return };
        match n.set.get::<tcp::Socket>(h).state() {
            tcp::State::SynSent | tcp::State::SynReceived => {}
            tcp::State::Closed => { st.connecting = false; st.err = ECONNREFUSED.0 as i32; }
            _ => st.connecting = false,
        }
    }

    fn mask(&self) -> u32 {
        let mut st = self.st.lock();
        if let Some(ref le) = st.loop_end {
            let (rx_len, rx_wr_closed) = {
                let rx = le.rx.st.lock();
                (rx.len, rx.wr_closed)
            };
            let (tx_len, tx_cap, tx_wr_closed, tx_rd_closed) = {
                let tx = le.tx.st.lock();
                (tx.len, tx.buf.len(), tx.wr_closed, tx.rd_closed)
            };
            let mut m = 0u32;
            if rx_len > 0 || rx_wr_closed || st.shut_rd { m |= POLLIN | POLLRDNORM; }
            if rx_wr_closed { m |= POLLRDHUP; }
            if rx_wr_closed && (tx_wr_closed || tx_rd_closed) { m |= POLLHUP; }
            if tx_rd_closed { m |= POLLERR; }
            if !st.shut_wr && !tx_wr_closed && !tx_rd_closed && tx_len < tx_cap { m |= POLLOUT | POLLWRNORM; }
            return m;
        }
        if st.listening && !st.loop_accept.is_empty() {
            return POLLIN | POLLRDNORM;
        }
        let poll_smol = |n: &Net, st: &mut St| -> u32 {
            Self::settle(st, n);
            if st.connecting { return 0 }
            if st.err != 0 { return POLLERR | POLLIN | POLLOUT }
            if self.ty == SOCK_DGRAM {
                let mut m = POLLOUT | POLLWRNORM;
                if let Some(h) = st.h { if n.set.get::<udp::Socket>(h).can_recv() { m |= POLLIN | POLLRDNORM } }
                if st.shut_rd { m |= POLLIN | POLLRDNORM | POLLRDHUP }
                if st.shut_rd && st.shut_wr { m |= POLLHUP }
                return m;
            }
            if st.listening {
                return if st.listen.iter().any(|&h| accepted(n.set.get::<tcp::Socket>(h).state())) { POLLIN | POLLRDNORM } else { 0 };
            }
            let Some(h) = st.h else { return POLLOUT | POLLHUP };
            let s = n.set.get::<tcp::Socket>(h);
            let mut m = 0;
            if s.can_recv() || !s.may_recv() || st.shut_rd { m |= POLLIN | POLLRDNORM; }
            if !s.may_recv() { m |= POLLRDHUP; }
            if s.state() == tcp::State::Closed || (!s.may_recv() && !s.may_send()) { m |= POLLHUP; }
            if s.may_send() && s.can_send() && s.state() != tcp::State::SynSent { m |= POLLOUT | POLLWRNORM; }
            m
        };
        if self.netns.is_init {
            let mut tok = crate::sync::lock_order::LockToken::unlocked();
            let (g, _net_tok) = NET.lock(&mut tok);
            match g.as_ref() { Some(n) => poll_smol(n, &mut st), None => POLLOUT }
        } else if let Some(inet) = self.netns.inet.as_ref() {
            let g = inet.net.lock();
            match g.as_ref() { Some(n) => poll_smol(n, &mut st), None => POLLOUT }
        } else {
            POLLOUT
        }
    }

    fn sockaddr(&self, ep: Option<IpEndpoint>, local: Option<IpListenEndpoint>) -> Vec<u8> {
        let (addr, port) = match (ep, local) {
            (Some(e), _) => (Some(e.addr), e.port),
            (None, Some(l)) => (l.addr, l.port),
            (None, None) => (None, 0),
        };
        let v4 = match addr { Some(IpAddress::Ipv4(a)) => a.octets(), _ => [0; 4] };
        if self.v6 {
            let mut b = vec![0u8; 28];
            b[0..2].copy_from_slice(&AF_INET6.to_ne_bytes());
            b[2..4].copy_from_slice(&port.to_be_bytes());
            if addr.is_some() { b[18] = 0xff; b[19] = 0xff; b[20..24].copy_from_slice(&v4); }
            b
        } else {
            let mut b = vec![0u8; 16];
            b[0..2].copy_from_slice(&AF_INET.to_ne_bytes());
            b[2..4].copy_from_slice(&port.to_be_bytes());
            b[4..8].copy_from_slice(&v4);
            b
        }
    }
}

fn accepted(s: tcp::State) -> bool { !matches!(s, tcp::State::Listen | tcp::State::SynReceived | tcp::State::Closed) }

impl Drop for Sock {
    fn drop(&mut self) {
        let me_ptr = self as *const Sock;
        let st = self.st.get_mut();
        if let Some(le) = st.loop_end.take() {
            {
                let mut tx = le.tx.st.lock();
                tx.wr_closed = true;
            }
            le.tx.rd_wq.wake_all();
            {
                let mut rx = le.rx.st.lock();
                rx.rd_closed = true;
            }
            le.rx.wr_wq.wake_all();
        }
        if st.listening {
            if self.netns.is_init {
                LOOP_LISTENERS.lock().retain(|(_, w)| w.as_ptr() != me_ptr && w.strong_count() > 0);
            } else if let Some(inet) = self.netns.inet.as_ref() {
                inet.loop_listeners.lock().retain(|(_, w)| w.as_ptr() != me_ptr && w.strong_count() > 0);
            }
            for (le, _) in st.loop_accept.drain(..) {
                le.tx.st.lock().wr_closed = true;
                le.tx.rd_wq.wake_all();
                le.rx.st.lock().rd_closed = true;
                le.rx.wr_wq.wake_all();
            }
        }
        if st.h.is_none() && st.listen.is_empty() && st.mcast.is_empty() { return }
        let mut cleanup = |n: &mut Net| {
            for addr in st.mcast.drain(..) {
                if let Some(cnt) = n.mcast_refs.get_mut(&addr) {
                    *cnt = cnt.saturating_sub(1);
                    if *cnt == 0 {
                        n.mcast_refs.remove(&addr);
                        let _ = n.iface.leave_multicast_group(addr);
                    }
                }
            }
            for h in st.listen.drain(..) { retire(n, h); }
            if let Some(h) = st.h.take() {
                if self.ty == SOCK_STREAM {
                    let s = n.set.get_mut::<tcp::Socket>(h);
                    s.discard_rx();
                    s.set_loan_hooks(None);
                    s.close();
                    if s.state() == tcp::State::Closed { retire(n, h); } else { n.orphans.push(h); }
                } else { n.set.remove(h); }
            }
        };
        if self.netns.is_init {
            let mut tok = crate::sync::lock_order::LockToken::unlocked();
            let (mut g, _net_tok) = NET.lock(&mut tok);
            if let Some(n) = g.as_mut() { cleanup(n); }
            drop(g);
            PENDING.store(true, Ordering::Release);
        } else if let Some(inet) = self.netns.inet.as_ref() {
            let mut g = inet.net.lock();
            if let Some(n) = g.as_mut() { cleanup(n); }
        }
    }
}

/// Parse a user sockaddr: None for AF_UNSPEC; IPv4-mapped IPv6 becomes IPv4.
enum Peer { Unspec, V4(Ipv4Address, u16), V6Unreachable(u16) }
fn read_sockaddr(addr: u64, len: u32) -> KResult<Peer> {
    if len < 2 || len > 128 { return Err(EINVAL) }
    let mut b = vec![0u8; len as usize];
    uaccess::copy_from_user(&mut b, addr)?;
    let fam = u16::from_ne_bytes([b[0], b[1]]);
    match fam {
        0 => Ok(Peer::Unspec),
        AF_INET => {
            if len < 16 { return Err(EINVAL) }
            Ok(Peer::V4(Ipv4Address::new(b[4], b[5], b[6], b[7]), u16::from_be_bytes([b[2], b[3]])))
        }
        AF_INET6 => {
            if len < 24 { return Err(EINVAL) }
            let port = u16::from_be_bytes([b[2], b[3]]);
            let a = &b[8..24];
            if a[..10].iter().all(|&x| x == 0) && a[10] == 0xff && a[11] == 0xff {
                Ok(Peer::V4(Ipv4Address::new(a[12], a[13], a[14], a[15]), port))
            } else if a.iter().all(|&x| x == 0) {
                Ok(Peer::V4(Ipv4Address::UNSPECIFIED, port))
            } else { Ok(Peer::V6Unreachable(port)) }
        }
        _ => Err(EAFNOSUPPORT),
    }
}

impl Inode for Sock {
    fn stat(&self) -> Stat { Stat { dev: 8, ino: self.ino, mode: S_IFSOCK | 0o777, nlink: 1, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFSOCK }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        let len = buf.len();
        Ok(self.recv(&mut crate::net::BufOut(buf), len, 0, nb)?.0)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, f: Option<&File>) -> KResult<usize> {
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        self.send(&crate::net::SrcIn(src), None, 0, nb)
    }
    fn poll(&self, _f: &File) -> u32 {
        if !self.is_loop.load(Ordering::Relaxed) { softirq(); }
        let _s = crate::prof::span(crate::prof::P::Mask);
        self.mask()
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&*self.wq) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        match cmd {
            0x541B => { // FIONREAD
                let n = {
                    let st = self.st.lock();
                    if let Some(ref le) = st.loop_end {
                        le.rx.st.lock().len
                    } else {
                        match st.h {
                            Some(h) => self.with_net(|n| if self.ty == SOCK_STREAM { n.set.get::<tcp::Socket>(h).recv_queue() } else { n.set.get_mut::<udp::Socket>(h).peek().map(|p| p.0.len()).unwrap_or(0) })?,
                            None => 0,
                        }
                    }
                };
                uaccess::write(arg, &(n as i32))?;
                Ok(0)
            }
            0x5411 => { // SIOCOUTQ
                let n = {
                    let st = self.st.lock();
                    if let Some(ref le) = st.loop_end {
                        le.tx.st.lock().len
                    } else {
                        match (st.h, self.ty) { (Some(h), SOCK_STREAM) => self.with_net(|n| n.set.get::<tcp::Socket>(h).send_queue())?, _ => 0 }
                    }
                };
                uaccess::write(arg, &(n as i32))?;
                Ok(0)
            }
            0x8910 => { // SIOCGIFNAME
                let mut ifr = [0u8; 40];
                uaccess::copy_from_user(&mut ifr, arg)?;
                let idx = i32::from_ne_bytes([ifr[16], ifr[17], ifr[18], ifr[19]]);
                let has_eth0 = self.netns.is_init && interface_snapshot().0.is_some();
                let name: &[u8] = match idx {
                    1 => b"lo\0",
                    2 if has_eth0 => b"eth0\0",
                    _ => return Err(ENODEV),
                };
                ifr[..16].fill(0);
                ifr[..name.len()].copy_from_slice(name);
                uaccess::copy_to_user(arg, &ifr)?;
                Ok(0)
            }
            0x8912 => { // SIOCGIFCONF
                let mut ifc = [0u8; 16];
                uaccess::copy_from_user(&mut ifc, arg)?;
                let buf_len = i32::from_ne_bytes([ifc[0], ifc[1], ifc[2], ifc[3]]);
                let buf_ptr = u64::from_ne_bytes([ifc[8], ifc[9], ifc[10], ifc[11], ifc[12], ifc[13], ifc[14], ifc[15]]);
                let mut entries: Vec<([u8; 16], [u8; 4])> = Vec::new();
                if self.netns.lo_up.load(Ordering::Acquire) {
                    let mut n = [0u8; 16];
                    n[..2].copy_from_slice(b"lo");
                    entries.push((n, [127, 0, 0, 1]));
                }
                if self.netns.is_init {
                    if let (_, Some((ip, _)), _) = interface_snapshot() {
                        let mut n = [0u8; 16];
                        n[..4].copy_from_slice(b"eth0");
                        entries.push((n, ip));
                    }
                }
                let total_bytes = (entries.len() * 40) as i32;
                if buf_ptr == 0 {
                    ifc[0..4].copy_from_slice(&total_bytes.to_ne_bytes());
                    uaccess::copy_to_user(arg, &ifc)?;
                    return Ok(0);
                }
                if buf_len < 0 { return Err(EINVAL) }
                let max_entries = (buf_len as usize) / 40;
                let count = entries.len().min(max_entries);
                for (i, (name, ip)) in entries.into_iter().take(count).enumerate() {
                    let mut ifr = [0u8; 40];
                    ifr[0..16].copy_from_slice(&name);
                    ifr[16..18].copy_from_slice(&AF_INET.to_ne_bytes());
                    ifr[20..24].copy_from_slice(&ip);
                    uaccess::copy_to_user(buf_ptr + (i * 40) as u64, &ifr)?;
                }
                let written = (count * 40) as i32;
                ifc[0..4].copy_from_slice(&written.to_ne_bytes());
                uaccess::copy_to_user(arg, &ifc)?;
                Ok(0)
            }
            0x8913 => { // SIOCGIFFLAGS
                let mut ifr = [0u8; 40];
                uaccess::copy_from_user(&mut ifr, arg)?;
                let nlen = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
                let name = &ifr[..nlen];
                let flags: i16 = if name == b"lo" {
                    if self.netns.lo_up.load(Ordering::Acquire) { 0x1 | 0x8 | 0x40 } else { 0x8 }
                } else if name == b"eth0" && self.netns.is_init && interface_snapshot().0.is_some() {
                    0x1 | 0x2 | 0x40 | 0x1000 // IFF_UP | IFF_BROADCAST | IFF_RUNNING | IFF_MULTICAST
                } else {
                    return Err(ENODEV);
                };
                ifr[16..18].copy_from_slice(&flags.to_ne_bytes());
                uaccess::copy_to_user(arg, &ifr)?;
                Ok(0)
            }
            0x8914 => { // SIOCSIFFLAGS
                let cur = crate::task::current();
                let uns = cur.proc.user_ns();
                if !crate::ns::ns_capable(&uns, cur.proc.keuid(), cur.proc.cap_eff(), &self.netns.user_ns, crate::ns::CAP_NET_ADMIN) {
                    return Err(EPERM);
                }
                let mut ifr = [0u8; 40];
                uaccess::copy_from_user(&mut ifr, arg)?;
                let nlen = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
                let name = &ifr[..nlen];
                if name == b"lo" {
                    let flags = i16::from_ne_bytes([ifr[16], ifr[17]]);
                    self.netns.lo_up.store((flags & 1) != 0, Ordering::Release);
                    Ok(0)
                } else if name == b"eth0" && self.netns.is_init && interface_snapshot().0.is_some() {
                    Ok(0)
                } else {
                    Err(ENODEV)
                }
            }
            0x8915 | 0x8919 | 0x891b => { // SIOCGIFADDR | SIOCGIFBRDADDR | SIOCGIFNETMASK
                let mut ifr = [0u8; 40];
                uaccess::copy_from_user(&mut ifr, arg)?;
                let nlen = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
                let name = &ifr[..nlen];
                let (ip, pfx) = if name == b"lo" {
                    if cmd == 0x8919 { return Err(EADDRNOTAVAIL) }
                    ([127, 0, 0, 1], 8u8)
                } else if name == b"eth0" && self.netns.is_init {
                    let (mac, ipv4, _) = interface_snapshot();
                    if mac.is_none() { return Err(ENODEV) }
                    ipv4.ok_or(EADDRNOTAVAIL)?
                } else {
                    return Err(ENODEV);
                };
                let mask_u32 = if pfx == 0 { 0u32 } else if pfx >= 32 { !0u32 } else { !0u32 << (32 - pfx) };
                let out_ip = match cmd {
                    0x8915 => ip,
                    0x891b => mask_u32.to_be_bytes(),
                    _ => (u32::from_be_bytes(ip) | !mask_u32).to_be_bytes(),
                };
                ifr[16..40].fill(0);
                ifr[16..18].copy_from_slice(&AF_INET.to_ne_bytes());
                ifr[20..24].copy_from_slice(&out_ip);
                uaccess::copy_to_user(arg, &ifr)?;
                Ok(0)
            }
            0x891d => { // SIOCGIFMETRIC
                let mut ifr = [0u8; 40];
                uaccess::copy_from_user(&mut ifr, arg)?;
                let nlen = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
                let name = &ifr[..nlen];
                if name != b"lo" && !(name == b"eth0" && self.netns.is_init && interface_snapshot().0.is_some()) {
                    return Err(ENODEV);
                }
                ifr[16..20].copy_from_slice(&0i32.to_ne_bytes());
                uaccess::copy_to_user(arg, &ifr)?;
                Ok(0)
            }
            0x8921 => { // SIOCGIFMTU
                let mut ifr = [0u8; 40];
                uaccess::copy_from_user(&mut ifr, arg)?;
                let nlen = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
                let name = &ifr[..nlen];
                let mtu: i32 = if name == b"lo" {
                    65536
                } else if name == b"eth0" && self.netns.is_init && interface_snapshot().0.is_some() {
                    1500
                } else {
                    return Err(ENODEV);
                };
                ifr[16..20].copy_from_slice(&mtu.to_ne_bytes());
                uaccess::copy_to_user(arg, &ifr)?;
                Ok(0)
            }
            0x8927 => { // SIOCGIFHWADDR
                let mut ifr = [0u8; 40];
                uaccess::copy_from_user(&mut ifr, arg)?;
                let nlen = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
                let is_lo = &ifr[..nlen] == b"lo";
                let is_eth0 = &ifr[..nlen] == b"eth0" && self.netns.is_init;
                ifr[16..40].fill(0);
                if is_lo {
                    ifr[16..18].copy_from_slice(&772u16.to_ne_bytes()); // ARPHRD_LOOPBACK
                } else if is_eth0 {
                    let mac = interface_snapshot().0.ok_or(ENODEV)?;
                    ifr[16..18].copy_from_slice(&1u16.to_ne_bytes()); // ARPHRD_ETHER
                    ifr[18..24].copy_from_slice(&mac);
                } else {
                    return Err(ENODEV);
                }
                uaccess::copy_to_user(arg, &ifr)?;
                Ok(0)
            }
            0x8933 => { // SIOCGIFINDEX
                let mut ifr = [0u8; 40];
                uaccess::copy_from_user(&mut ifr, arg)?;
                let nlen = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
                let name = &ifr[..nlen];
                let idx: i32 = if name == b"lo" {
                    1
                } else if name == b"eth0" && self.netns.is_init && interface_snapshot().0.is_some() {
                    2
                } else {
                    return Err(ENODEV);
                };
                ifr[16..20].copy_from_slice(&idx.to_ne_bytes());
                uaccess::copy_to_user(arg, &ifr)?;
                Ok(0)
            }
            0x8942 => { // SIOCGIFTXQLEN
                let mut ifr = [0u8; 40];
                uaccess::copy_from_user(&mut ifr, arg)?;
                let nlen = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
                let name = &ifr[..nlen];
                if name != b"lo" && !(name == b"eth0" && self.netns.is_init && interface_snapshot().0.is_some()) {
                    return Err(ENODEV);
                }
                ifr[16..20].copy_from_slice(&1000i32.to_ne_bytes());
                uaccess::copy_to_user(arg, &ifr)?;
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

impl Sock {
    fn bind(&self, p: Peer) -> KResult<()> {
        let mut st = self.st.lock();
        if st.local.is_some() { return Err(EINVAL) }
        let (addr, mut port) = match p {
            Peer::V4(a, port) => (a, port),
            Peer::Unspec if !self.v6 => (Ipv4Address::UNSPECIFIED, 0),
            _ => return Err(EADDRNOTAVAIL),
        };
        let ok = self.with_net(|n| {
            addr.is_unspecified()
                || addr.is_loopback()
                || (self.ty == SOCK_DGRAM && (addr.is_multicast() || addr.is_broadcast()))
                || n.iface.has_ip_addr(IpAddress::Ipv4(addr))
        })?;
        if !ok { return Err(EADDRNOTAVAIL) }
        if port == 0 { port = self.with_net(ephemeral)?; }
        let bind_addr = if addr.is_unspecified() || (self.ty == SOCK_DGRAM && (addr.is_multicast() || addr.is_broadcast())) {
            None
        } else {
            Some(IpAddress::Ipv4(addr))
        };
        st.local = Some(IpListenEndpoint { addr: bind_addr, port });
        if self.ty == SOCK_DGRAM { drop(st); let mut st = self.st.lock(); self.udp_bind(&mut st)?; }
        Ok(())
    }

    fn connect(&self, p: Peer, nonblock: bool) -> KResult<()> {
        if self.ty == SOCK_DGRAM {
            let mut st = self.st.lock();
            match p {
                Peer::Unspec => { st.remote = None; return Ok(()) }
                Peer::V6Unreachable(_) => return Err(ENETUNREACH),
                Peer::V4(a, port) => {
                    let a = if a.is_unspecified() { Ipv4Address::new(127, 0, 0, 1) } else { a };
                    if !self.netns.is_init {
                        if !a.is_loopback() || !self.netns.lo_up.load(Ordering::Acquire) {
                            return Err(ENETUNREACH);
                        }
                    } else if !self.with_net(|n| n.iface.has_ip_addr(IpAddress::Ipv4(a)) || n.iface.ipv4_addr().is_some())? {
                        return Err(ENETUNREACH);
                    }
                    st.remote = Some(IpEndpoint::new(IpAddress::Ipv4(a), port));
                    self.udp_bind(&mut st)?;
                    // pick the source address the route would use
                    if st.local.map(|l| l.addr.is_none()).unwrap_or(true) {
                        let src = self.with_net(|n| n.iface.ipv4_addr())?;
                        if let (Some(l), Some(s)) = (st.local.as_mut(), src) { l.addr = Some(IpAddress::Ipv4(s)); }
                    }
                    return Ok(())
                }
            }
        }
        let (a, port) = match p {
            Peer::V4(a, port) => (a, port),
            Peer::V6Unreachable(_) => return Err(ENETUNREACH),
            Peer::Unspec => return Err(EAFNOSUPPORT),
        };
        if !self.netns.is_init {
            if !a.is_loopback() || !self.netns.lo_up.load(Ordering::Acquire) {
                return Err(ENETUNREACH);
            }
        }
        // Direct 2-copy L2-hot loopback fast path for local 127/8 TCP connections.
        if a.is_loopback() {
            if let Some(lis) = loop_listener_find_in(&self.netns, a, port) {
                let local_port = {
                    let st = self.st.lock();
                    if st.listening { return Err(EINVAL) }
                    if st.connecting { return Err(EALREADY) }
                    if st.h.is_some() || st.loop_end.is_some() { return Err(EISCONN) }
                    match st.local { Some(l) => l.port, None => self.with_net(ephemeral)? }
                };
                let local_ep = IpEndpoint::new(IpAddress::Ipv4(a), local_port);
                let remote_ep = IpEndpoint::new(IpAddress::Ipv4(a), port);
                let server_wq = Arc::new(WaitQueue::new());
                let c2s = Arc::new(LoopChan { st: RawSpinLock::new(LoopBuf::new()), wr_wq: self.wq.clone(), rd_wq: server_wq.clone() });
                let s2c = Arc::new(LoopChan { st: RawSpinLock::new(LoopBuf::new()), wr_wq: server_wq.clone(), rd_wq: self.wq.clone() });
                let client_end = LoopEnd { tx: c2s.clone(), rx: s2c.clone(), local: local_ep, remote: remote_ep };
                let server_end = LoopEnd { tx: s2c, rx: c2s, local: remote_ep, remote: local_ep };
                let queued = {
                    let mut ls = lis.st.lock();
                    if ls.listening && ls.loop_accept.len() < ls.loop_backlog.max(1) {
                        ls.loop_accept.push_back((server_end, server_wq));
                        true
                    } else {
                        false
                    }
                };
                if queued {
                    {
                        let mut st = self.st.lock();
                        st.loop_end = Some(client_end);
                        st.local = Some(IpListenEndpoint { addr: Some(IpAddress::Ipv4(a)), port: local_port });
                        st.remote = Some(remote_ep);
                    }
                    self.is_loop.store(true, Ordering::Release);
                    lis.wq.wake_all();
                    return Ok(());
                }
            }
        }
        {
            let mut st = self.st.lock();
            if st.listening { return Err(EINVAL) }
            if st.connecting { return Err(EALREADY) }
            if st.h.is_some() || st.loop_end.is_some() { return Err(EISCONN) }
            let local_port = match st.local { Some(l) => l.port, None => self.with_net(ephemeral)? };
            let (rb, sb) = (st.rcvbuf.max(4096) as usize, st.sndbuf.max(4096) as usize);
            let (nodelay, ka) = (st.nodelay, st.keepalive.then_some(st.keepidle));
            let h = self.with_net(|n| -> KResult<SocketHandle> {
                let mut s = tcp_new(n, rb, sb);
                s.set_nagle_enabled(!nodelay);
                s.set_keep_alive(ka.map(|k| Duration::from_secs(k as u64)));
                s.connect(n.iface.context(), IpEndpoint::new(IpAddress::Ipv4(a), port), local_port).map_err(|e| match e {
                    tcp::ConnectError::Unaddressable => ENETUNREACH,
                    tcp::ConnectError::InvalidState => EISCONN,
                })?;
                let h = n.set.add(s);
                self.register(n, h);
                Ok(h)
            })??;
            st.h = Some(h);
            st.connecting = true;
            if st.local.is_none() { st.local = Some(IpListenEndpoint { addr: None, port: local_port }); }
        }
        self.flush_net();
        if nonblock { return Err(EINPROGRESS) }
        let r = wait_until(&[&*self.wq], None, || self.connect_done());
        r?
    }

    /// Finish a pending connect: Some(Ok) on success, Some(Err) on failure.
    fn connect_done(&self) -> Option<KResult<()>> {
        let mut st = self.st.lock();
        let h = st.h?;
        let state = self.with_net(|n| n.set.get::<tcp::Socket>(h).state()).ok()?;
        match state {
            tcp::State::SynSent | tcp::State::SynReceived => None,
            tcp::State::Closed => {
                st.connecting = false;
                st.err = 0;
                Some(Err(ECONNREFUSED))
            }
            _ if !st.connecting => Some(Ok(())),
            _ => { st.connecting = false; Some(Ok(())) }
        }
    }

    fn listen(&self, backlog: i32) -> KResult<()> {
        if self.ty != SOCK_STREAM { return Err(EOPNOTSUPP) }
        let mut st = self.st.lock();
        if st.h.is_some() || st.loop_end.is_some() { return Err(EINVAL) }
        let ep = match st.local {
            Some(ep) => ep,
            None => {
                let ep = IpListenEndpoint { addr: None, port: self.with_net(ephemeral)? };
                st.local = Some(ep);
                ep
            }
        };
        st.listening = true;
        st.loop_backlog = backlog.clamp(1, 128) as usize;
        let want = (backlog.clamp(1, LISTEN_POOL as i32)) as usize;
        while st.listen.len() < want {
            let h = self.with_net(|n| -> KResult<SocketHandle> {
                let mut s = tcp_new(n, LISTEN_BUF, LISTEN_BUF);
                s.set_window_capacity(TCP_RCVBUF);
                s.listen(ep).map_err(|_| EADDRINUSE)?;
                let h = n.set.add(s);
                self.register(n, h);
                Ok(h)
            })??;
            st.listen.push(h);
        }
        drop(st);
        let me_ptr = self as *const Sock;
        let mut ls = if self.netns.is_init {
            LOOP_LISTENERS.lock()
        } else {
            self.netns.inet.as_ref().ok_or(ENETUNREACH)?.loop_listeners.lock()
        };
        if !ls.iter().any(|(_, w)| w.as_ptr() == me_ptr) {
            ls.push((ep, self.me.clone()));
        }
        Ok(())
    }

    fn accept(&self, nonblock: bool) -> KResult<Arc<Sock>> {
        enum Accepted {
            Loop(LoopEnd, Arc<WaitQueue>),
            Smol(SocketHandle),
        }
        if self.st.lock().loop_accept.is_empty() {
            if self.netns.is_init { softirq(); } else { self.flush_net(); }
        }
        let got = wait_until(&[&*self.wq], None, || {
            let mut st = self.st.lock();
            if !st.listening { return Some(Err(EINVAL)) }
            if let Some((le, wq)) = st.loop_accept.pop_front() {
                return Some(Ok(Accepted::Loop(le, wq)));
            }
            let idx = self.with_net(|n| st.listen.iter().position(|&h| accepted(n.set.get::<tcp::Socket>(h).state()))).ok().flatten();
            if let Some(i) = idx { return Some(Ok(Accepted::Smol(st.listen.remove(i)))) }
            if nonblock { return Some(Err(EAGAIN)) }
            None
        })??;
        let h = match got {
            Accepted::Loop(le, wq) => {
                let c = Sock::new_in(self.v6, SOCK_STREAM, wq, self.netns.clone());
                let nd = self.st.lock().nodelay;
                {
                    let mut cs = c.st.lock();
                    cs.nodelay = nd;
                    cs.local = Some(IpListenEndpoint { addr: Some(le.local.addr), port: le.local.port });
                    cs.remote = Some(le.remote);
                    cs.loop_end = Some(le);
                }
                c.is_loop.store(true, Ordering::Release);
                return Ok(c);
            }
            Accepted::Smol(h) => h,
        };
        // refill the pool
        {
            let mut st = self.st.lock();
            if let Some(ep) = st.local {
                if let Ok(Ok(nh)) = self.with_net(|n| -> KResult<SocketHandle> {
                    let mut s = tcp_new(n, LISTEN_BUF, LISTEN_BUF);
                    s.set_window_capacity(TCP_RCVBUF);
                    s.listen(ep).map_err(|_| EADDRINUSE)?;
                    let h = n.set.add(s);
                    self.register(n, h);
                    Ok(h)
                }) { st.listen.push(nh); }
            }
        }
        let c = Sock::new_in(self.v6, SOCK_STREAM, Arc::new(WaitQueue::new()), self.netns.clone());
        // lock order is socket state, then NET: read the listener's options first
        let (nd, rb, sb) = { let st = self.st.lock(); (st.nodelay, st.rcvbuf.max(4096) as usize, st.sndbuf.max(4096) as usize) };
        {
            let mut cs = c.st.lock();
            cs.h = Some(h);
            let l = self.with_net(|n| {
                // the connection waited with the listener's small buffers; give
                // it full-size ones (its window scale was chosen for them)
                let mut donor = tcp_alloc(n, rb, sb);
                let s = n.set.get_mut::<tcp::Socket>(h);
                let swapped = s.swap_buffers(&mut donor);
                let pool = if swapped { &mut n.lis_pool } else { &mut n.tcp_pool };
                if pool.len() < POOL_MAX && (!swapped || donor.recv_capacity() == LISTEN_BUF && donor.send_capacity() == LISTEN_BUF) { pool.push(donor); }
                c.register(n, h);
                let s = n.set.get_mut::<tcp::Socket>(h);
                s.set_nagle_enabled(!nd);
                s.local_endpoint()
            })?;
            cs.nodelay = nd;
            cs.local = l.map(|e| IpListenEndpoint { addr: Some(e.addr), port: e.port });
        }
        Ok(c)
    }

    fn send(&self, src: &dyn In, to: Option<Peer>, flags: u32, nonblock: bool) -> KResult<usize> {
        self.send_gso(src, to, flags, nonblock, None)
    }

    fn send_gso(&self, src: &dyn In, to: Option<Peer>, flags: u32, nonblock: bool, gso_cmsg: Option<u16>) -> KResult<usize> {
        let _s = crate::prof::span(crate::prof::P::Send);
        let len = src.len();
        if self.ty == SOCK_DGRAM {
            let (h, dst, gso) = {
                let mut st = self.st.lock();
                let dst = match to {
                    Some(Peer::V4(a, p)) => {
                        let a = if a.is_unspecified() { Ipv4Address::new(127, 0, 0, 1) } else { a };
                        if !self.netns.is_init && (!a.is_loopback() || !self.netns.lo_up.load(Ordering::Acquire)) {
                            return Err(ENETUNREACH);
                        }
                        IpEndpoint::new(IpAddress::Ipv4(a), p)
                    }
                    Some(Peer::V6Unreachable(_)) => return Err(ENETUNREACH),
                    Some(Peer::Unspec) | None => {
                        let ep = st.remote.ok_or(EDESTADDRREQ)?;
                        if !self.netns.is_init && !self.netns.lo_up.load(Ordering::Acquire) {
                            return Err(ENETUNREACH);
                        }
                        ep
                    }
                };
                (self.udp_bind(&mut st)?, dst, gso_cmsg.unwrap_or(st.udp_gso))
            };
            let max_len = if gso > 0 { 65535 } else { 65507 };
            if len > max_len { return Err(EMSGSIZE) }
            // small datagrams go through the stack, not the heap
            let mut small = [0u8; 2048];
            let mut big = Vec::new();
            let data: &mut [u8] = if len <= 2048 {
                &mut small[..len]
            } else { big.resize(len, 0); &mut big };
            src.get(0, data)?;
            let data = &*data;
            let seg = if gso > 0 && len > gso as usize { gso as usize } else { len.max(1) };
            let mut off = 0usize;
            loop {
                let end = (off + seg).min(len);
                let chunk = &data[off..end];
                let mut flushed = false;
                // Checked on every attempt, under the lock shutdown() takes: it may come while this
                // waits. No SIGPIPE for datagrams.
                let enqueue = || {
                    let st = self.st.lock();
                    if st.shut_wr { return Err(EPIPE) }
                    self.with_net(|n| n.set.get_mut::<udp::Socket>(h).send_slice(chunk, dst))
                };
                let res = wait_until(&[&*self.wq], None, || {
                    match enqueue() {
                        Ok(Ok(())) => Some(Ok(())),
                        Ok(Err(udp::SendError::BufferFull)) => {
                            if !flushed {
                                flushed = true;
                                self.flush_net();
                                match enqueue() {
                                    Ok(Ok(())) => return Some(Ok(())),
                                    Ok(Err(_)) => {}
                                    Err(e) => return Some(Err(e)),
                                }
                            }
                            if nonblock { Some(Err(EAGAIN)) } else { None }
                        }
                        Ok(Err(udp::SendError::Unaddressable)) => Some(Err(ENETUNREACH)),
                        Err(e) => Some(Err(e)),
                    }
                })?;
                if let Err(e) = res {
                    if off > 0 {
                        { let _s = crate::prof::span(crate::prof::P::SendFlush); self.flush_net(); }
                        return Ok(off);
                    }
                    return Err(e);
                }
                off = end;
                if off >= len { break }
            }
            { let _s = crate::prof::span(crate::prof::P::SendFlush); self.flush_net(); }
            return Ok(len);
        }
        // Direct 2-copy L2-hot loopback send fast path
        if self.is_loop.load(Ordering::Acquire) {
            let (le, deadline) = {
                let st = self.st.lock();
                if st.shut_wr { drop(st); return self.epipe(flags) }
                let le = st.loop_end.clone().ok_or(ENOTCONN)?;
                let t = st.sndtimeo;
                (le, (t > 0).then(|| crate::time::now() + t))
            };
            let mut done = 0usize;
            while done < len {
                let mut copied = 0usize;
                let mut err: Option<Errno> = None;
                let mut need_fault = 0usize;
                {
                    let mut tx = le.tx.st.lock();
                    if tx.wr_closed || tx.rd_closed {
                        err = Some(EPIPE);
                    } else {
                        let cap = tx.buf.len();
                        let room = cap - tx.len;
                        let want = room.min(len - done);
                        if want > 0 {
                            let tail = (tx.head + tx.len) & (cap - 1);
                            let n1 = want.min(cap - tail);
                            if !src.get_nofault(done, &mut tx.buf[tail..tail + n1]) {
                                need_fault = want;
                            } else {
                                tx.len += n1;
                                copied = n1;
                                let n2 = want - n1;
                                if n2 > 0 {
                                    if !src.get_nofault(done + n1, &mut tx.buf[..n2]) {
                                        need_fault = n2;
                                    } else {
                                        tx.len += n2;
                                        copied += n2;
                                    }
                                }
                            }
                        }
                    }
                }
                if copied > 0 {
                    done += copied;
                    le.tx.rd_wq.wake_all();
                }
                if need_fault > 0 && err.is_none() {
                    // Cold/unfaulted user page: copy outside SpinLock with IRQs enabled so #PF can service TLB shootdowns.
                    let n = need_fault.min(4096);
                    let mut bounce = [0u8; 4096];
                    let kb = &mut bounce[..n];
                    if let Err(e) = src.get(done, kb) {
                        err = Some(e);
                    } else {
                        let mut copied2 = 0usize;
                        {
                            let mut tx = le.tx.st.lock();
                            if tx.wr_closed || tx.rd_closed {
                                err = Some(EPIPE);
                            } else {
                                let cap = tx.buf.len();
                                let take = (cap - tx.len).min(n);
                                if take > 0 {
                                    let tail = (tx.head + tx.len) & (cap - 1);
                                    let n1 = take.min(cap - tail);
                                    tx.buf[tail..tail + n1].copy_from_slice(&kb[..n1]);
                                    let n2 = take - n1;
                                    if n2 > 0 {
                                        tx.buf[..n2].copy_from_slice(&kb[n1..take]);
                                    }
                                    tx.len += take;
                                    copied2 = take;
                                }
                            }
                        }
                        if copied2 > 0 {
                            done += copied2;
                            le.tx.rd_wq.wake_all();
                        }
                    }
                }
                if let Some(e) = err {
                    if e == EPIPE && done == 0 { return self.epipe(flags) }
                    return if done > 0 { Ok(done) } else { Err(e) };
                }
                if done == len { break }
                if nonblock {
                    return if done > 0 { Ok(done) } else { Err(EAGAIN) };
                }
                let r = wait_until(&[&*self.wq], deadline, || {
                    let tx = le.tx.st.lock();
                    if tx.wr_closed || tx.rd_closed { Some(Err(EPIPE)) }
                    else if tx.len < tx.buf.len() { Some(Ok(())) }
                    else { None }
                });
                match r {
                    Ok(Ok(())) => {}
                    Ok(Err(EPIPE)) if done == 0 => return self.epipe(flags),
                    Ok(Err(e)) | Err(e) => return if done > 0 { Ok(done) } else { Err(if e == ETIMEDOUT { EAGAIN } else { e }) },
                }
            }
            return Ok(done);
        }
        let h = {
            let st = self.st.lock();
            if st.shut_wr { drop(st); return self.epipe(flags) }
            match st.h { Some(h) => h, None => return Err(ENOTCONN) }
        };
        let deadline = { let t = self.st.lock().sndtimeo; (t > 0).then(|| crate::time::now() + t) };
        let mut done = 0;
        while done < len {
            let r = wait_until(&[&*self.wq], deadline, || {
                let r = self.with_net(|n| {
                    let s = n.set.get_mut::<tcp::Socket>(h);
                    if !s.may_send() { return Err(if s.state() == tcp::State::Closed { ECONNRESET } else { EPIPE }) }
                    if s.state() == tcp::State::SynSent || s.state() == tcp::State::SynReceived { return Ok(0) }
                    Ok(s.send_capacity() - s.send_queue())
                });
                match r {
                    Ok(Ok(0)) => if nonblock || done > 0 && nonblock { Some(Err(EAGAIN)) } else { None },
                    Ok(Ok(room)) => Some(Ok(room)),
                    Ok(Err(e)) | Err(e) => Some(Err(e)),
                }
            });
            let room = match r {
                Ok(Ok(room)) => room,
                Ok(Err(EPIPE)) | Ok(Err(ECONNRESET)) if done == 0 => return self.epipe(flags),
                Ok(Err(e)) | Err(e) => if done > 0 { break } else { return Err(if e == ETIMEDOUT { EAGAIN } else { e }) },
            };
            // copy from user straight into the socket's ring with NOFAULT under NET.lock()
            let mut want = room.min(len - done);
            while want > 0 {
                let _c = crate::prof::span(crate::prof::P::TcpSendCopy);
                let r = self.with_net(|nn| nn.set.get_mut::<tcp::Socket>(h).send(|buf| {
                    let k = buf.len().min(want);
                    if src.get_nofault(done, &mut buf[..k]) { (k, Ok(k)) } else { (0, Err(EAGAIN)) }
                }))?;
                let sent = match r {
                    Ok(Ok(k)) => k,
                    Ok(Err(_)) => {
                        // Cold user page: copy outside NET.lock() with IRQs enabled so #PF never deadlocks TLB shootdowns.
                        let n = want.min(4096);
                        let mut bounce = [0u8; 4096];
                        let kb = &mut bounce[..n];
                        if let Err(e) = src.get(done, kb) {
                            if done > 0 { 0 } else { return Err(e) }
                        } else {
                            self.with_net(|nn| nn.set.get_mut::<tcp::Socket>(h).send_slice(kb).unwrap_or(0))?
                        }
                    }
                    Err(_) => 0,
                };
                if sent == 0 { break }
                done += sent;
                want -= sent;
            }
            if !self.cork_net(h) { let _s = crate::prof::span(crate::prof::P::SendFlush); self.flush_net(); }
        }
        Ok(done)
    }

    fn epipe(&self, flags: u32) -> KResult<usize> {
        if flags & MSG_NOSIGNAL == 0 { crate::task::signal::send_task(&crate::task::current_arc(), 13, None); }
        Err(EPIPE)
    }

    /// Returns (bytes copied, full datagram length, source sockaddr).
    fn recv(&self, dst: &mut dyn Out, len: usize, flags: u32, nonblock: bool) -> KResult<(usize, usize, Vec<u8>)> {
        let _s = crate::prof::span(crate::prof::P::Recv);
        let peek = flags & MSG_PEEK != 0;
        if self.is_loop.load(Ordering::Acquire) {
            let (le, deadline, shut_rd) = {
                let st = self.st.lock();
                let t = st.rcvtimeo;
                (st.loop_end.clone().ok_or(ENOTCONN)?, (t > 0).then(|| crate::time::now() + t), st.shut_rd)
            };
            if shut_rd || len == 0 { return Ok((0, 0, Vec::new())) }
            let waitall = flags & MSG_WAITALL != 0 && !peek;
            let mut done = 0usize;
            let mut bounce = [0u8; 4096];
            loop {
                let mut copied = 0usize;
                let mut bounced = 0usize;
                let mut eof = false;
                let mut err: Option<Errno> = None;
                {
                    let mut rx = le.rx.st.lock();
                    let avail = rx.len;
                    if avail > 0 {
                        let cap = rx.buf.len();
                        let want = avail.min(len - done);
                        let head = rx.head;
                        let n1 = want.min(cap - head);
                        if !dst.put_nofault(done, &rx.buf[head..head + n1]) {
                            let n = want.min(4096);
                            let kb = &mut bounce[..n];
                            let c1 = n.min(cap - head);
                            kb[..c1].copy_from_slice(&rx.buf[head..head + c1]);
                            let c2 = n - c1;
                            if c2 > 0 { kb[c1..n].copy_from_slice(&rx.buf[..c2]); }
                            if !peek {
                                rx.head = (rx.head + n) & (cap - 1);
                                rx.len -= n;
                            }
                            bounced = n;
                        } else {
                            copied = n1;
                            let n2 = want - n1;
                            if n2 > 0 && dst.put_nofault(done + n1, &rx.buf[..n2]) {
                                copied += n2;
                            }
                            if !peek && copied > 0 {
                                rx.head = (rx.head + copied) & (cap - 1);
                                rx.len -= copied;
                            }
                        }
                    } else if rx.wr_closed {
                        eof = true;
                    }
                }
                if bounced > 0 {
                    if !peek { le.rx.wr_wq.wake_all(); }
                    let kb = &bounce[..bounced];
                    match dst.put(done, kb) {
                        Ok(()) => done += bounced,
                        Err(e) => err = Some(e),
                    }
                } else if copied > 0 {
                    done += copied;
                    if !peek { le.rx.wr_wq.wake_all(); }
                }
                if let Some(e) = err {
                    return if done > 0 { Ok((done, done, Vec::new())) } else { Err(e) };
                }
                if eof || done == len || (done > 0 && !waitall) || peek && done > 0 {
                    break;
                }
                if nonblock {
                    return if done > 0 { Ok((done, done, Vec::new())) } else { Err(EAGAIN) };
                }
                let r = wait_until(&[&*self.wq], deadline, || {
                    if self.st.lock().shut_rd { return Some(Ok(true)) }
                    let rx = le.rx.st.lock();
                    if rx.len > 0 { Some(Ok(false)) }
                    else if rx.wr_closed { Some(Ok(true)) }
                    else { None }
                });
                match r {
                    Ok(Ok(true)) => break,
                    Ok(Ok(false)) => {}
                    Ok(Err(e)) | Err(e) => return if done > 0 { Ok((done, done, Vec::new())) } else { Err(if e == ETIMEDOUT { EAGAIN } else { e }) },
                }
            }
            return Ok((done, done, Vec::new()));
        }
        softirq();
        let deadline = { let t = self.st.lock().rcvtimeo; (t > 0).then(|| crate::time::now() + t) };
        if self.ty == SOCK_DGRAM {
            let h = { let mut st = self.st.lock(); self.udp_bind(&mut st)? };
            enum UdpGot {
                Direct(usize, usize, IpEndpoint),
                Bounce(Vec<u8>, usize, IpEndpoint),
                Shut,
            }
            // Try NOFAULT zero-copy under NET.lock(); bounce outside lock if user page needs #PF.
            let r = wait_until(&[&*self.wq], deadline, || {
                let r = self.with_net(|n| {
                    let s = n.set.get_mut::<udp::Socket>(h);
                    let got = match s.peek() {
                        Ok((b, m)) => {
                            let k = b.len().min(len);
                            let full = b.len();
                            let from = m.endpoint;
                            if dst.put_nofault(0, &b[..k]) {
                                Some(UdpGot::Direct(k, full, from))
                            } else {
                                Some(UdpGot::Bounce(b[..k].to_vec(), full, from))
                            }
                        }
                        Err(_) => None,
                    };
                    if got.is_some() && !peek {
                        let _ = s.recv();
                    }
                    got
                });
                match r {
                    Ok(Some(x)) => Some(Ok(x)),
                    Ok(None) => if nonblock { Some(Err(EAGAIN)) } else if self.st.lock().shut_rd { Some(Ok(UdpGot::Shut)) } else { None },
                    Err(e) => Some(Err(e)),
                }
            });
            let got = match r { Ok(x) => x?, Err(ETIMEDOUT) => return Err(EAGAIN), Err(e) => return Err(e) };
            let (k, n, from) = match got {
                UdpGot::Shut => return Ok((0, 0, Vec::new())),
                UdpGot::Direct(k, n, from) => (k, n, from),
                UdpGot::Bounce(buf, n, from) => {
                    dst.put(0, &buf)?;
                    (buf.len(), n, from)
                }
            };
            return Ok((k, n, self.sockaddr(Some(from), None)));
        }
        let h = match self.st.lock().h { Some(h) => h, None => return Err(ENOTCONN) };
        let waitall = flags & MSG_WAITALL != 0 && !peek;
        let mut done = 0;
        loop {
            let r = wait_until(&[&*self.wq], deadline, || {
                if self.st.lock().shut_rd { return Some(Ok(0usize)) }
                let r = self.with_net(|n| {
                    let s = n.set.get_mut::<tcp::Socket>(h);
                    if s.can_recv() { Ok(Some(s.recv_queue())) }
                    else if !s.may_recv() { if s.state() == tcp::State::Closed && s.remote_endpoint().is_none() { Ok(Some(0)) } else { Ok(Some(0)) } }
                    else { Ok(None) }
                });
                match r {
                    Ok(Ok(Some(q))) => Some(Ok(q)),
                    Ok(Ok(None)) => if nonblock || done > 0 && !waitall { Some(Err(EAGAIN)) } else { None },
                    Ok(Err(e)) | Err(e) => Some(Err(e)),
                }
            });
            let avail = match r {
                Ok(Ok(q)) => q,
                Ok(Err(EAGAIN)) if done > 0 => break,
                Ok(Err(e)) => return Err(e),
                Err(e) => if done > 0 { break } else { return Err(if e == ETIMEDOUT { EAGAIN } else { e }) },
            };
            if avail == 0 { break } // EOF
            let mut want = avail.min(len - done);
            while want > 0 {
                let got = if peek {
                    let n = want.min(4096);
                    let mut chunk = [0u8; 4096];
                    let ch = &mut chunk[..n];
                    let g = self.with_net(|nn| nn.set.get_mut::<tcp::Socket>(h).peek_slice(ch).unwrap_or(0))?;
                    dst.put(done, &ch[..g])?;
                    g
                } else {
                    // copy from the socket's ring straight to user memory with NOFAULT under NET.lock()
                    let _c = crate::prof::span(crate::prof::P::TcpRecvCopy);
                    let r = self.with_net(|nn| nn.set.get_mut::<tcp::Socket>(h).recv(|buf| {
                        let k = buf.len().min(want);
                        if dst.put_nofault(done, &buf[..k]) { (k, Ok(k)) } else { (0, Err(EAGAIN)) }
                    }))?;
                    match r {
                        Ok(Ok(k)) => k,
                        Ok(Err(_)) => {
                            // Cold user page: copy outside NET.lock() with IRQs enabled so #PF never deadlocks TLB shootdowns.
                            let n = want.min(4096);
                            let mut chunk = [0u8; 4096];
                            let ch = &mut chunk[..n];
                            let g = self.with_net(|nn| nn.set.get_mut::<tcp::Socket>(h).recv_slice(ch).unwrap_or(0))?;
                            if g > 0 {
                                if let Err(e) = dst.put(done, &ch[..g]) {
                                    if done > 0 { 0 } else { return Err(e) }
                                } else { g }
                            } else { 0 }
                        }
                        Err(_) => 0,
                    }
                };
                if got == 0 { break }
                done += got;
                want -= got;
                if peek { break }
            }
            if done == len || !waitall || peek { break }
        }
        // a window update worth sending goes out now rather than at the next
        // interrupt; small reads leave the window as it was and need no poll
        if !peek && done > 0 && self.with_net(|n| { let s = n.set.get_mut::<tcp::Socket>(h); s.ack_on_read() | s.window_to_update() }).unwrap_or(false) {
            let _s = crate::prof::span(crate::prof::P::RecvFlush); self.flush_net();
        }
        Ok((done, done, Vec::new()))
    }

    fn shutdown(&self, how: u64) -> KResult<()> {
        if how > 2 { return Err(EINVAL) }
        let mut st = self.st.lock();
        if let Some(le) = st.loop_end.clone() {
            if how != 1 { st.shut_rd = true; }
            if how != 0 { st.shut_wr = true; }
            drop(st);
            if how != 1 {
                le.rx.st.lock().rd_closed = true;
                le.rx.wr_wq.wake_all();
            }
            if how != 0 {
                le.tx.st.lock().wr_closed = true;
                le.tx.rd_wq.wake_all();
            }
            self.wq.wake_all();
            return Ok(());
        }
        if self.ty == SOCK_DGRAM {
            // As on Linux, an unconnected socket is shut down too, but reports ENOTCONN.
            if how != 1 { st.shut_rd = true; }
            if how != 0 { st.shut_wr = true; }
            let connected = st.remote.is_some();
            drop(st);
            self.wq.wake_all();
            return if connected { Ok(()) } else { Err(ENOTCONN) };
        }
        if st.h.is_none() && !st.listening { return Err(ENOTCONN) }
        if how != 1 { st.shut_rd = true; }
        if how != 0 {
            st.shut_wr = true;
            if let Some(h) = st.h { self.with_net(|n| n.set.get_mut::<tcp::Socket>(h).close())?; }
        }
        drop(st);
        self.flush_net();
        self.wq.wake_all();
        Ok(())
    }

    fn name(&self, peer: bool) -> KResult<Vec<u8>> {
        let st = self.st.lock();
        if let Some(ref le) = st.loop_end {
            return Ok(self.sockaddr(Some(if peer { le.remote } else { le.local }), None));
        }
        if peer {
            if self.ty == SOCK_DGRAM { return st.remote.map(|r| self.sockaddr(Some(r), None)).ok_or(ENOTCONN) }
            let h = st.h.ok_or(ENOTCONN)?;
            let r = self.with_net(|n| n.set.get::<tcp::Socket>(h).remote_endpoint())?.ok_or(ENOTCONN)?;
            return Ok(self.sockaddr(Some(r), None));
        }
        if let (Some(h), SOCK_STREAM) = (st.h, self.ty) {
            if let Some(l) = self.with_net(|n| n.set.get::<tcp::Socket>(h).local_endpoint())? { return Ok(self.sockaddr(Some(l), None)) }
        }
        Ok(self.sockaddr(None, st.local))
    }

    fn setsockopt(&self, level: i32, opt: i32, val: &[u8]) -> KResult<()> {
        let int = || -> KResult<i32> { if val.len() < 4 { return Err(EINVAL) } Ok(rd_i32_ne(&val[..4])) };
        let mut st = self.st.lock();
        match (level, opt) {
            (1, 7) => { st.sndbuf = (int()?.max(2304) as usize * 2).min(1 << 24) as i32; st.sndbuf_set = true; } // SO_SNDBUF
            (1, 8) => { st.rcvbuf = (int()?.max(2304) as usize * 2).min(1 << 24) as i32; st.rcvbuf_set = true; } // SO_RCVBUF
            (1, 9) => {                                                                      // SO_KEEPALIVE
                st.keepalive = int()? != 0;
                if let (Some(h), SOCK_STREAM) = (st.h, self.ty) {
                    let ka = st.keepalive.then(|| Duration::from_secs(st.keepidle as u64));
                    self.with_net(|n| n.set.get_mut::<tcp::Socket>(h).set_keep_alive(ka))?;
                }
            }
            (1, 20) | (1, 21) => {                                                           // SO_RCVTIMEO / SO_SNDTIMEO
                if val.len() < 16 { return Err(EINVAL) }
                let s = rd_i64_ne(&val[..8]);
                let us = rd_i64_ne(&val[8..16]);
                if !(0..1_000_000).contains(&us) { return Err(EDOM) }
                let ns = (s.max(0) as u64).saturating_mul(1_000_000_000).saturating_add(us as u64 * 1000);
                if opt == 20 { st.rcvtimeo = ns } else { st.sndtimeo = ns }
            }
            (6, 1) => {                                                                      // TCP_NODELAY
                if self.ty != SOCK_STREAM { return Err(EOPNOTSUPP) }
                st.nodelay = int()? != 0;
                if let Some(h) = st.h { let nd = st.nodelay; self.with_net(|n| n.set.get_mut::<tcp::Socket>(h).set_nagle_enabled(!nd))?; }
            }
            (6, 4) => {                                                                      // TCP_KEEPIDLE
                let v = int()?;
                if !(1..=32767).contains(&v) { return Err(EINVAL) }
                st.keepidle = v;
            }
            (6, 5) | (6, 6) => { let v = int()?; if v < 1 { return Err(EINVAL) } }          // TCP_KEEPINTVL / KEEPCNT
            (17, 103) => {                                                                   // SOL_UDP, UDP_SEGMENT (GSO)
                if self.ty != SOCK_DGRAM { return Err(ENOPROTOOPT) }
                let v = int()?;
                if !(0..=65507).contains(&v) { return Err(EINVAL) }
                st.udp_gso = v as u16;
            }
            (0, 35) | (0, 36) => {                                                           // IP_ADD_MEMBERSHIP / IP_DROP_MEMBERSHIP
                if val.len() < 8 { return Err(EINVAL) }
                let maddr = Ipv4Address::new(val[0], val[1], val[2], val[3]);
                if !maddr.is_multicast() { return Err(EINVAL) }
                let ip = IpAddress::Ipv4(maddr);
                if opt == 35 {
                    if !st.mcast.contains(&ip) {
                        self.with_net(|n| {
                            let c = n.mcast_refs.entry(ip).or_insert(0);
                            if *c == 0 {
                                let _ = n.iface.join_multicast_group(ip);
                            }
                            *c += 1;
                        })?;
                        st.mcast.push(ip);
                        self.flush_net();
                    }
                } else if let Some(pos) = st.mcast.iter().position(|x| *x == ip) {
                    st.mcast.remove(pos);
                    self.with_net(|n| {
                        if let Some(c) = n.mcast_refs.get_mut(&ip) {
                            *c = c.saturating_sub(1);
                            if *c == 0 {
                                n.mcast_refs.remove(&ip);
                                let _ = n.iface.leave_multicast_group(ip);
                            }
                        }
                    })?;
                    self.flush_net();
                }
            }
            (41, 20) | (41, 21) => {                                                         // IPV6_ADD_MEMBERSHIP / IPV6_DROP_MEMBERSHIP
                if val.len() < 16 { return Err(EINVAL) }
                let mut oct = [0u8; 16];
                oct.copy_from_slice(&val[0..16]);
                let maddr = smoltcp::wire::Ipv6Address::from(oct);
                if !maddr.is_multicast() { return Err(EINVAL) }
                let ip = IpAddress::Ipv6(maddr);
                if opt == 20 {
                    if !st.mcast.contains(&ip) {
                        self.with_net(|n| {
                            let c = n.mcast_refs.entry(ip).or_insert(0);
                            if *c == 0 {
                                let _ = n.iface.join_multicast_group(ip);
                            }
                            *c += 1;
                        })?;
                        st.mcast.push(ip);
                        self.flush_net();
                    }
                } else if let Some(pos) = st.mcast.iter().position(|x| *x == ip) {
                    st.mcast.remove(pos);
                    self.with_net(|n| {
                        if let Some(c) = n.mcast_refs.get_mut(&ip) {
                            *c = c.saturating_sub(1);
                            if *c == 0 {
                                n.mcast_refs.remove(&ip);
                                let _ = n.iface.leave_multicast_group(ip);
                            }
                        }
                    })?;
                    self.flush_net();
                }
            }
            (1, _) | (0, _) | (6, _) | (41, _) => { int().or(Ok::<i32, Errno>(0))?; }        // accepted, remembered below
            _ => return Err(ENOPROTOOPT),
        }
        st.opts.insert((level, opt), val.to_vec());
        Ok(())
    }

    fn getsockopt(&self, level: i32, opt: i32) -> KResult<Vec<u8>> {
        let mut st = self.st.lock();
        let i = |v: i32| v.to_ne_bytes().to_vec();
        Ok(match (level, opt) {
            (1, 3) => i(self.ty as i32),                                       // SO_TYPE
            (1, 4) => {                                                        // SO_ERROR
                let mut tok = crate::sync::lock_order::LockToken::unlocked();
                if let Some(n) = NET.lock(&mut tok).0.as_ref() { Self::settle(&mut st, n); }
                let e = st.err; st.err = 0; i(e)
            }
            // Until a program sets them, report Linux's starting values
            // (tcp_wmem[1], tcp_rmem[1], net.core.{w,r}mem_default), as Linux
            // grows its buffers on demand. Programs such as netperf size their
            // reads and writes from these; a 1 MiB answer made them use 1 MiB
            // buffers that do not stay in cache.
            (1, 7) => i(if st.sndbuf_set { st.sndbuf } else if self.ty == SOCK_STREAM { 16384 } else { 212992 }),
            (1, 8) => i(if st.rcvbuf_set { st.rcvbuf } else if self.ty == SOCK_STREAM { 131072 } else { 212992 }),
            (1, 9) => i(st.keepalive as i32),
            (1, 30) => i(st.listening as i32),                                  // SO_ACCEPTCONN
            (1, 38) => i(if self.ty == SOCK_STREAM { 6 } else { 17 }),          // SO_PROTOCOL
            (1, 39) => i(if self.v6 { AF_INET6 as i32 } else { AF_INET as i32 }), // SO_DOMAIN
            (6, 1) => i(st.nodelay as i32),
            (6, 2) => i(1460),                                                  // TCP_MAXSEG
            (6, 4) => i(st.keepidle),
            (17, 103) => i(st.udp_gso as i32),                                  // SOL_UDP, UDP_SEGMENT
            _ => st.opts.get(&(level, opt)).cloned().unwrap_or_else(|| i(0)),
        })
    }
}

// ---- syscalls ----

/// socket(AF_INET / AF_INET6, type, protocol)
pub fn socket(domain: u16, ty: u32, proto: u64) -> KResult<Arc<Sock>> {
    let t = ty & 0xf;
    match (t, proto) {
        (SOCK_STREAM, 0 | 6) | (SOCK_DGRAM, 0 | 17) => {}
        (SOCK_STREAM | SOCK_DGRAM, _) => return Err(EPROTONOSUPPORT),
        (3, _) => return Err(EPROTONOSUPPORT), // SOCK_RAW: not supported
        _ => return Err(Errno(94)), // ESOCKTNOSUPPORT
    }
    let mut tok = crate::sync::lock_order::LockToken::unlocked();
    if NET.lock(&mut tok).0.is_none() && domain == AF_INET6 { return Err(EAFNOSUPPORT) }
    Ok(Sock::new(domain == AF_INET6, t))
}

fn copy_in(src: &dyn In) -> KResult<Vec<u8>> { let mut v = vec![0u8; src.len()]; src.get(0, &mut v)?; Ok(v) }

/// Socket calls on an AF_INET fd (the front end in net.rs routes them here).
pub fn dispatch(nr: u64, a: [u64; 6], f: &Arc<File>, s: &Sock) -> KResult<i64> {
    let nb = |flags: u32| f.nonblock() || flags & MSG_DONTWAIT != 0;
    let r = match nr {
        49 => { s.bind(read_sockaddr(a[1], a[2] as u32)?)?; 0 }
        42 => { s.connect(read_sockaddr(a[1], a[2] as u32)?, f.nonblock()).map_err(|e| if e == ERESTARTSYS { EINTR } else { e })?; 0 }
        50 => { s.listen(a[1] as i32)?; 0 }
        43 | 288 => {
            let flags = if nr == 288 { a[3] as u32 } else { 0 };
            if flags & !(0o4000 | 0o2000000) != 0 { return Err(EINVAL) }
            let c = s.accept(f.nonblock())?;
            let peer = c.name(true).unwrap_or_default();
            let fd = install(c, flags)?;
            crate::net::put_addr(a[1], a[2], &peer)?;
            fd as i64
        }
        44 => {
            let flags = a[3] as u32;
            let to = if a[4] != 0 && a[5] != 0 { Some(read_sockaddr(a[4], a[5] as u32)?) } else { None };
            s.send(&Iov::one(a[1], a[2] as usize), to, flags, nb(flags))? as i64
        }
        45 => {
            let flags = a[3] as u32;
            let mut iov = Iov::one(a[1], a[2] as usize);
            let (n, full, from) = s.recv(&mut iov, a[2] as usize, flags, nb(flags))?;
            if a[4] != 0 && a[5] != 0 && (s.ty == SOCK_DGRAM || !from.is_empty()) { crate::net::put_addr(a[4], a[5], &from)?; }
            (if flags & MSG_TRUNC != 0 { full } else { n }) as i64
        }
        46 => sendmsg(s, a[1], a[2] as u32, nb(a[2] as u32))? as i64,
        47 => recvmsg(s, a[1], a[2] as u32, nb(a[2] as u32))? as i64,
        307 | 299 => {
            let mut n = 0i64;
            for k in 0..(a[2] as usize).min(1024) {
                let mh = a[1] + k as u64 * 64;
                let fl = a[3] as u32 | if n > 0 && nr == 299 { MSG_DONTWAIT } else { 0 };
                let r = if nr == 307 { sendmsg(s, mh, fl, nb(fl)) } else { recvmsg(s, mh, fl, nb(fl)) };
                match r {
                    Ok(v) => { uaccess::write(mh + 56, &(v as u32))?; n += 1; }
                    Err(e) => return if n > 0 { Ok(n) } else { Err(e) },
                }
            }
            n
        }
        48 => { s.shutdown(a[1])?; 0 }
        51 | 52 => { let v = s.name(nr == 52)?; crate::net::put_addr(a[1], a[2], &v)?; 0 }
        54 => {
            let len = a[4] as usize;
            if len > 4096 { return Err(EINVAL) }
            let mut v = vec![0u8; len];
            uaccess::copy_from_user(&mut v, a[3])?;
            s.setsockopt(a[1] as i32, a[2] as i32, &v)?;
            0
        }
        55 => {
            let v = s.getsockopt(a[1] as i32, a[2] as i32)?;
            let cap: i32 = uaccess::read(a[4])?;
            if cap < 0 { return Err(EINVAL) }
            let n = v.len().min(cap as usize);
            uaccess::copy_to_user(a[3], &v[..n])?;
            uaccess::write(a[4], &(n as u32))?;
            0
        }
        _ => return Err(ENOSYS),
    };
    Ok(r)
}

fn install(s: Arc<Sock>, flags: u32) -> KResult<i32> {
    let path = alloc::format!("socket:[{}]", s.ino).into_bytes();
    let f = File::new(s, crate::fs::O_RDWR | if flags & 0o4000 != 0 { crate::fs::O_NONBLOCK } else { 0 }, path)?;
    crate::task::current().fdt().lock().alloc(f, flags & 0o2000000 != 0)
}
pub fn install_new(s: Arc<Sock>, flags: u32) -> KResult<i32> { install(s, flags) }

#[inline]
fn rd_i32_ne(b: &[u8]) -> i32 { i32::from_ne_bytes([b[0], b[1], b[2], b[3]]) }
#[inline]
fn rd_i64_ne(b: &[u8]) -> i64 { i64::from_ne_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) }
#[inline]
fn rd_u64_ne(b: &[u8]) -> u64 { u64::from_ne_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) }

fn parse_udp_gso_cmsg(ctl_ptr: u64, ctl_len: usize) -> KResult<Option<u16>> {
    if ctl_ptr == 0 || ctl_len < 16 { return Ok(None) }
    let cap = ctl_len.min(4096);
    let mut stack = [0u8; 256];
    let mut heap = Vec::new();
    let slice: &mut [u8] = if cap <= stack.len() {
        &mut stack[..cap]
    } else {
        heap.resize(cap, 0);
        &mut heap
    };
    uaccess::copy_from_user(slice, ctl_ptr)?;
    let mut off = 0usize;
    let mut gso = None;
    while off + 16 <= slice.len() {
        let cmsg_len = rd_u64_ne(&slice[off..off + 8]) as usize;
        if cmsg_len < 16 || off + cmsg_len > slice.len() { break }
        let level = rd_i32_ne(&slice[off + 8..off + 12]);
        let ty = rd_i32_ne(&slice[off + 12..off + 16]);
        if level == 17 && ty == 103 && cmsg_len >= 18 { // SOL_UDP, UDP_SEGMENT
            gso = Some(u16::from_ne_bytes([slice[off + 16], slice[off + 17]]));
        }
        let step = (cmsg_len + 7) & !7; // CMSG_ALIGN on x86-64
        if step == 0 { break }
        off += step;
    }
    Ok(gso)
}

fn sendmsg(s: &Sock, mh: u64, flags: u32, nb: bool) -> KResult<usize> {
    let h: [u64; 7] = uaccess::read(mh)?;
    let iov = Iov::read(h[2], h[3] as usize)?;
    let to = if h[0] != 0 && h[1] != 0 { Some(read_sockaddr(h[0], h[1] as u32)?) } else { None };
    let gso = if s.ty == SOCK_DGRAM { parse_udp_gso_cmsg(h[4], h[5] as usize)? } else { None };
    let _ = copy_in;
    s.send_gso(&iov, to, flags, nb, gso)
}

fn recvmsg(s: &Sock, mh: u64, flags: u32, nb: bool) -> KResult<usize> {
    let h: [u64; 7] = uaccess::read(mh)?;
    let mut iov = Iov::read(h[2], h[3] as usize)?;
    let len = iov.total();
    let (n, full, from) = s.recv(&mut iov, len, flags, nb)?;
    if h[0] != 0 {
        let k = from.len().min(h[1] as u32 as usize);
        if k != 0 { uaccess::copy_to_user(h[0], &from[..k])?; }
        uaccess::write(mh + 8, &(from.len() as u32))?;
    } else { uaccess::write(mh + 8, &0u32)?; }
    uaccess::write(mh + 40, &0u64)?;
    let mflags = if full > n && s.ty == SOCK_DGRAM { MSG_TRUNC as i32 } else { 0 };
    uaccess::write(mh + 48, &mflags)?;
    Ok(if flags & MSG_TRUNC != 0 { full } else { n })
}
