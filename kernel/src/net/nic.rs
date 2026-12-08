//! Network cards as the IP stack sees them: Ethernet frames in and out, with
//! the card's checksum and segmentation offloads described by two flags.
use alloc::vec::Vec;
use crate::sync::SpinLock;

pub trait Nic: Sync + Send {
    fn name(&self) -> &'static str;
    fn mac(&self) -> [u8; 6];
    /// TCP/UDP checksums are left for the card on transmit and trusted on receive.
    fn csum(&self) -> bool;
    /// Largest frame `send` takes when given a TCP segment size (TSO), if supported.
    fn tso_frame(&self) -> Option<usize>;
    /// Hand the next received frame to `f`; false when none is waiting.
    fn recv(&self, f: &mut dyn FnMut(&[u8])) -> bool;
    /// Build a `len`-byte frame in place with `f` and queue it; `gso` is the
    /// TCP segment size for a frame larger than the MTU. False when the ring is full.
    fn send(&self, len: usize, gso: Option<u16>, f: &mut dyn FnMut(&mut [u8])) -> bool;
    fn has_rx(&self) -> bool;
    fn can_send(&self) -> bool;
    /// Hand frames queued by `send` to the card (doorbell); the stack calls
    /// it after each poll pass.
    fn flush(&self) {}
    /// Frames handed to the device are still in flight, and their
    /// completion will raise an interrupt (so a later poll is certain).
    fn tx_busy(&self) -> bool { false }
    /// IPv4 header checksums are written by the card and checked on receive.
    fn ipv4_csum(&self) -> bool { false }
    /// `tso_frame` also applies to TCP over IPv6.
    fn tso_v6(&self) -> bool { false }
    /// Hooks that let TCP keep large received segments in the card's
    /// buffers until the application reads them (one copy instead of two).
    fn loan_hooks(&self) -> Option<&'static smoltcp::socket::tcp::LoanHooks> { None }
}

static NICS: SpinLock<Vec<&'static dyn Nic>> = SpinLock::new(Vec::new());

pub fn register(n: &'static dyn Nic) { NICS.lock().push(n) }
pub fn first() -> Option<&'static dyn Nic> { NICS.lock().first().copied() }

/// Probe every driver.
pub fn probe(cmdline: &str) {
    crate::virtio_net::probe(cmdline);
    crate::igc::probe(cmdline);
}

/// Where a frame's TCP/UDP header and checksum sit, for offload descriptors.
pub struct L4 {
    pub v6: bool,
    pub l3: usize,       // IP header offset (14)
    pub l4: usize,       // TCP/UDP header offset
    pub proto: u8,       // 6 or 17
    pub csum_off: usize, // checksum field offset within the L4 header
    pub l4_len: usize,   // L4 header + payload bytes, from the IP header's length field
    pub hdr_len: usize,  // Ethernet + IP + L4 header bytes (TCP: incl. options)
}

/// Parse an IPv4 or IPv6 (no extension headers) TCP/UDP frame; None otherwise.
pub fn l4(frame: &[u8]) -> Option<L4> {
    if frame.len() < 34 { return None }
    let (v6, l4, proto, l4_len) = match (frame[12], frame[13]) {
        (0x08, 0x00) => {
            let ihl = ((frame[14] & 0xf) as usize) * 4;
            let tot = u16::from_be_bytes([frame[16], frame[17]]) as usize;
            (false, 14 + ihl, frame[23], tot.saturating_sub(ihl))
        }
        (0x86, 0xdd) if frame.len() >= 54 => (true, 54, frame[20], u16::from_be_bytes([frame[18], frame[19]]) as usize),
        _ => return None,
    };
    let (csum_off, l4h) = match proto {
        6 => { if frame.len() < l4 + 20 { return None } (16, ((frame[l4 + 12] >> 4) as usize) * 4) }
        17 => { if frame.len() < l4 + 8 { return None } (6, 8) }
        _ => return None,
    };
    Some(L4 { v6, l3: 14, l4, proto, csum_off, l4_len, hdr_len: l4 + l4h })
}

/// Ones'-complement sum of big-endian 16-bit words.
pub fn sum16(b: &[u8], mut acc: u32) -> u32 {
    let mut i = 0;
    while i + 1 < b.len() { acc += u16::from_be_bytes([b[i], b[i + 1]]) as u32; i += 2; }
    if i < b.len() { acc += (b[i] as u32) << 8; }
    acc
}
pub fn fold(mut s: u32) -> u16 { while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); } s as u16 }

/// The (uncomplemented) pseudo-header sum of an IPv4 or IPv6 frame:
/// addresses, protocol and `len` (0 for TSO, where the card adds each
/// segment's length).
pub fn pseudo(frame: &[u8], proto: u8, len: usize) -> u16 {
    let addrs = if frame[12] == 0x86 { &frame[22..54] } else { &frame[26..34] };
    fold(sum16(addrs, 0) + proto as u32 + (len >> 16) as u32 + (len & 0xffff) as u32)
}

/// Software check of a TCP/UDP checksum (IPv4 or IPv6); true for other frames.
pub fn l4_ok(frame: &[u8]) -> bool {
    let Some(x) = l4(frame) else { return true };
    let end = x.l4 + x.l4_len;
    if end > frame.len() { return false }
    // IPv4 UDP may omit its checksum; IPv6 UDP may not
    if !x.v6 && x.proto == 17 && frame[x.l4 + 6] == 0 && frame[x.l4 + 7] == 0 { return true }
    fold(sum16(&frame[x.l4..end], pseudo(frame, x.proto, x.l4_len) as u32)) == 0xffff
}

/// An IPv4 frame whose header checksum is wrong.
pub fn ipv4_bad_header(frame: &[u8]) -> bool {
    if frame.len() < 34 || frame[12] != 0x08 || frame[13] != 0x00 { return false }
    let ihl = ((frame[14] & 0xf) as usize) * 4;
    frame.len() < 14 + ihl || fold(sum16(&frame[14..14 + ihl], 0)) != 0xffff
}
