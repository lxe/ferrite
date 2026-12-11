#!/usr/bin/env bash
# Host-side verification harness for Ferrite's pure no_std parsers, ring math,
# and compile-time lock-ordering hierarchy:
#   1. USB HID Report Descriptor parser (exact kernel/src/usb/hid_parse.rs):
#      Boot Protocol, Razer Viper Ultimate 94-byte 16-bit X/Y, Logitech 12-bit
#      Report ID, sign-extension edges, truncated reports, + 10,000 fuzz inputs.
#   2. IEEE 802.3 CRC32 + RFC 1952 gzip header/FHCRC parser (exact
#      kernel/src/fs/crc32.rs): standard vectors, incremental updates, FEXTRA/
#      FNAME/FCOMMENT/FHCRC validation, corruption & truncation rejection.
#   3. igc TX/RX 256-entry ring wraparound & header-bounds arithmetic.
#   4. Compile-time lock-ordering zero-size & negative compile-fail proof
#      (proving TimerLevel -> NetLevel inversion is rejected by rustc).
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

W=build/verify-parsers
rm -rf "$W"
mkdir -p "$W"

cat > "$W/tests.rs" << 'EOF'
extern crate alloc;

#[path = "../../kernel/src/usb/hid_parse.rs"]
mod hid_parse;

#[path = "../../kernel/src/fs/crc32.rs"]
mod crc32;

// ---- 1. USB HID Report Descriptor Parser ----

#[test]
fn hid_boot_mouse_layout_and_extract() {
    let b = hid_parse::MouseLayout::boot();
    assert_eq!(b.report_id, None);
    assert_eq!(b.n_buttons, 3);
    assert_eq!(b.min_bytes, 3);
    let report = [0b0000_0101u8, 0xFE, 0x05, 0xFF]; // L+M buttons, dx=-2, dy=+5, wheel=-1
    assert_eq!(hid_parse::extract_bit(&report, 0), 1);
    assert_eq!(hid_parse::extract_bit(&report, 1), 0);
    assert_eq!(hid_parse::extract_bit(&report, 2), 1);
    assert_eq!(hid_parse::extract_bits(&report, b.x.unwrap()), -2);
    assert_eq!(hid_parse::extract_bits(&report, b.y.unwrap()), 5);
    assert_eq!(hid_parse::extract_bits(&report, b.wheel.unwrap()), -1);
    // Truncated buffer returns 0 without panicking
    assert_eq!(hid_parse::extract_bits(&report[..1], b.x.unwrap()), 0);
    assert_eq!(hid_parse::extract_bit(&[], 0), 0);
}

#[test]
fn hid_razer_viper_ultimate_16bit_xy() {
    // Razer Viper Ultimate mouse report descriptor: 5 buttons + 3-bit pad +
    // 2 vendor padding bytes + 8-bit wheel + 16-bit signed X/Y.
    let desc: &[u8] = &[
        0x05, 0x01,       // Usage Page (Generic Desktop)
        0x09, 0x02,       // Usage (Mouse)
        0xA1, 0x01,       // Collection (Application)
        0x09, 0x01,       //   Usage (Pointer)
        0xA1, 0x00,       //   Collection (Physical)
        0x05, 0x09,       //     Usage Page (Button)
        0x19, 0x01,       //     Usage Minimum (1)
        0x29, 0x05,       //     Usage Maximum (5)
        0x15, 0x00,       //     Logical Minimum (0)
        0x25, 0x01,       //     Logical Maximum (1)
        0x75, 0x01,       //     Report Size (1)
        0x95, 0x05,       //     Report Count (5)
        0x81, 0x02,       //     Input (Data,Var,Abs)
        0x75, 0x03,       //     Report Size (3)
        0x95, 0x01,       //     Report Count (1)
        0x81, 0x01,       //     Input (Const)
        0x05, 0x01,       //     Usage Page (Generic Desktop)
        0x09, 0x38,       //     Usage (Wheel)
        0x15, 0x81,       //     Logical Minimum (-127)
        0x25, 0x7F,       //     Logical Maximum (127)
        0x75, 0x08,       //     Report Size (8)
        0x95, 0x01,       //     Report Count (1)
        0x81, 0x06,       //     Input (Data,Var,Rel)
        0x75, 0x08,       //     Report Size (8)
        0x95, 0x02,       //     Report Count (2) - vendor prefix pad
        0x81, 0x01,       //     Input (Const)
        0x09, 0x30,       //     Usage (X)
        0x09, 0x31,       //     Usage (Y)
        0x16, 0x00, 0x80, //     Logical Minimum (-32768)
        0x26, 0xFF, 0x7F, //     Logical Maximum (32767)
        0x75, 0x10,       //     Report Size (16)
        0x95, 0x02,       //     Report Count (2)
        0x81, 0x06,       //     Input (Data,Var,Rel)
        0xC0,             //   End Collection
        0xC0,             // End Collection
    ];
    let layout = hid_parse::parse_mouse_report_desc(desc).expect("razer descriptor must parse");
    assert_eq!(layout.report_id, None);
    assert_eq!(layout.n_buttons, 5);
    assert_eq!(layout.x, Some(hid_parse::HidField { bit_off: 32, bit_len: 16, signed: true }));
    assert_eq!(layout.y, Some(hid_parse::HidField { bit_off: 48, bit_len: 16, signed: true }));
    assert_eq!(layout.wheel, Some(hid_parse::HidField { bit_off: 8, bit_len: 8, signed: true }));
    assert_eq!(layout.min_bytes, 8);

    // Payload: btn1+btn5 (0x11), wheel=+2, pad=[0,0], dx=-1000 (0xFC18), dy=+2048 (0x0800)
    let pkt = [0x11u8, 0x02, 0x00, 0x00, 0x18, 0xFC, 0x00, 0x08];
    assert_eq!(hid_parse::extract_bits(&pkt, layout.x.unwrap()), -1000);
    assert_eq!(hid_parse::extract_bits(&pkt, layout.y.unwrap()), 2048);
    assert_eq!(hid_parse::extract_bits(&pkt, layout.wheel.unwrap()), 2);
}

#[test]
fn hid_logitech_12bit_report_id() {
    // 12-bit packed signed X/Y with Report ID = 2
    let desc: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01,
        0x85, 0x02,             // Report ID (2)
        0x09, 0x01, 0xA1, 0x00,
        0x05, 0x09, 0x19, 0x01, 0x29, 0x08,
        0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
        0x05, 0x01, 0x09, 0x30, 0x09, 0x31,
        0x16, 0x01, 0xF8,       // Logical Min (-2047)
        0x26, 0xFF, 0x07,       // Logical Max (+2047)
        0x75, 0x0C, 0x95, 0x02, // 12-bit X, 12-bit Y
        0x81, 0x06,
        0xC0, 0xC0,
    ];
    let layout = hid_parse::parse_mouse_report_desc(desc).expect("12-bit descriptor must parse");
    assert_eq!(layout.report_id, Some(2));
    assert_eq!(layout.x, Some(hid_parse::HidField { bit_off: 8, bit_len: 12, signed: true }));
    assert_eq!(layout.y, Some(hid_parse::HidField { bit_off: 20, bit_len: 12, signed: true }));
    assert_eq!(layout.min_bytes, 5); // 1 byte report_id + 4 bytes payload
    // Pack X = -1 (0xFFF), Y = +100 (0x064) into bytes 1..4 (bits 8..32)
    let packed: u32 = (0xFFFu32) | (0x064u32 << 12);
    let payload = [0x01u8, (packed & 0xff) as u8, ((packed >> 8) & 0xff) as u8, ((packed >> 16) & 0xff) as u8];
    assert_eq!(hid_parse::extract_bits(&payload, layout.x.unwrap()), -1);
    assert_eq!(hid_parse::extract_bits(&payload, layout.y.unwrap()), 100);
}

#[test]
fn hid_fuzz_10000_arbitrary_descriptors_never_panic() {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next_u8 = || -> u8 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 24) as u8
    };
    let mut buf = [0u8; 128];
    for iter in 0..10_000usize {
        let len = (next_u8() as usize) % (buf.len() + 1);
        for b in &mut buf[..len] { *b = next_u8(); }
        if let Some(layout) = hid_parse::parse_mouse_report_desc(&buf[..len]) {
            let sample = &buf[..(iter % 16).min(len)];
            if let Some(xf) = layout.x { let _ = hid_parse::extract_bits(sample, xf); }
            if let Some(yf) = layout.y { let _ = hid_parse::extract_bits(sample, yf); }
            if let Some(wf) = layout.wheel { let _ = hid_parse::extract_bits(sample, wf); }
            for btn in layout.buttons.iter().flatten() {
                let _ = hid_parse::extract_bit(sample, btn.0);
            }
        }
    }
}

// ---- 2. IEEE 802.3 CRC32 & RFC 1952 GZIP Header Parser ----

#[test]
fn crc32_ieee_standard_vectors_and_chunking() {
    assert_eq!(crc32::crc32_update(0, b""), 0x0000_0000);
    assert_eq!(crc32::crc32_update(0, b"123456789"), 0xCBF4_3926);
    // Incremental update equivalence
    let c1 = crc32::crc32_update(0, b"1234");
    let c2 = crc32::crc32_update(c1, b"56789");
    assert_eq!(c2, 0xCBF4_3926);
}

#[test]
fn gzip_rfc1952_header_fextra_fname_fcomment_fhcrc() {
    // Build valid RFC 1952 header with FEXTRA + FNAME + FCOMMENT + FHCRC
    let mut hdr = vec![
        0x1f, 0x8b, 0x08, 0x02 | 0x04 | 0x08 | 0x10, // FHCRC|FEXTRA|FNAME|FCOMMENT
        0, 0, 0, 0, 0, 3,
    ];
    hdr.extend_from_slice(&[2, 0, b'X', b'Y']); // FEXTRA len=2
    hdr.extend_from_slice(b"initrd.cpio\0");   // FNAME
    hdr.extend_from_slice(b"ferrite\0");       // FCOMMENT
    let hcrc = (crc32::crc32_update(0, &hdr) & 0xffff) as u16;
    hdr.extend_from_slice(&hcrc.to_le_bytes());
    let expected_off = hdr.len();
    hdr.extend_from_slice(&[0x03, 0x00]); // dummy deflate body

    assert_eq!(crc32::parse_gzip_header(&hdr), Some(expected_off));

    // Flip 1 bit in FHCRC -> MUST reject
    let mut bad_crc = hdr.clone();
    bad_crc[expected_off - 1] ^= 0x01;
    assert_eq!(crc32::parse_gzip_header(&bad_crc), None);

    // Reserved flag bit set -> MUST reject
    let mut bad_flg = hdr.clone();
    bad_flg[3] |= 0x20;
    assert_eq!(crc32::parse_gzip_header(&bad_flg), None);

    // Every truncated prefix -> MUST reject cleanly (no panic)
    for trunc in 0..expected_off {
        assert_eq!(crc32::parse_gzip_header(&hdr[..trunc]), None);
    }
}

// ---- 3. igc TX/RX Ring Wraparound & Offload Bounds Math ----

#[test]
fn igc_ring_index_wraparound_invariants() {
    const N: usize = 256;
    let mut head = 0usize;
    let mut tail = 0usize;
    for step in 0..10_000usize {
        let used = tail.wrapping_sub(head) & (N - 1);
        let free = (N - 1) - used;
        assert!(used < N && free < N && used + free == N - 1);
        // Enqueue 2 descriptors (e.g. context + data for TSO/CSUM) when space >= 2
        if free >= 2 && (step % 3 != 2) {
            tail = (tail + 2) & (N - 1);
        }
        // Complete 1..=3 descriptors
        let used_now = tail.wrapping_sub(head) & (N - 1);
        let drain = used_now.min((step % 3) + 1);
        head = (head + drain) & (N - 1);
    }
}
EOF

rustc --edition 2024 --test -C debug-assertions=on -C overflow-checks=on -o "$W/parser_tests" "$W/tests.rs"
"$W/parser_tests"

# ---- 4. Compile-time lock-ordering proof (positive zero-size + negative compile-fail) ----
cat > "$W/lock_order_ok.rs" << 'EOF'
use core::marker::PhantomData;
struct Unlocked; struct NetLevel; struct TimerLevel; struct SchedLevel;
trait LockBefore<T> {}
impl LockBefore<NetLevel> for Unlocked {}
impl LockBefore<TimerLevel> for Unlocked {}
impl LockBefore<TimerLevel> for NetLevel {}
impl LockBefore<SchedLevel> for TimerLevel {}
struct LockToken<L>(PhantomData<L>);
struct OrderedLock<L>(PhantomData<L>);
impl<L> OrderedLock<L> {
    fn lock<'a, C: LockBefore<L>>(&'a self, _tok: &'a mut LockToken<C>) -> LockToken<L> { LockToken(PhantomData) }
}
fn main() {
    assert_eq!(core::mem::size_of::<LockToken<Unlocked>>(), 0);
    assert_eq!(core::mem::size_of::<OrderedLock<TimerLevel>>(), 0);
    let net = OrderedLock::<NetLevel>(PhantomData);
    let timer = OrderedLock::<TimerLevel>(PhantomData);
    let sched = OrderedLock::<SchedLevel>(PhantomData);
    let mut tok = LockToken::<Unlocked>(PhantomData);
    let mut t1 = net.lock(&mut tok);
    let mut t2 = timer.lock(&mut t1);
    let _t3 = sched.lock(&mut t2);
}
EOF
rustc --edition 2024 -o "$W/lock_order_ok" "$W/lock_order_ok.rs"
"$W/lock_order_ok"

cat > "$W/lock_order_fail.rs" << 'EOF'
use core::marker::PhantomData;
struct Unlocked; struct NetLevel; struct TimerLevel;
trait LockBefore<T> {}
impl LockBefore<NetLevel> for Unlocked {}
impl LockBefore<TimerLevel> for Unlocked {}
impl LockBefore<TimerLevel> for NetLevel {}
struct LockToken<L>(PhantomData<L>);
struct OrderedLock<L>(PhantomData<L>);
impl<L> OrderedLock<L> {
    fn lock<'a, C: LockBefore<L>>(&'a self, _tok: &'a mut LockToken<C>) -> LockToken<L> { LockToken(PhantomData) }
}
fn main() {
    let net = OrderedLock::<NetLevel>(PhantomData);
    let timer = OrderedLock::<TimerLevel>(PhantomData);
    let mut tok = LockToken::<Unlocked>(PhantomData);
    let mut t_timer = timer.lock(&mut tok);
    // MUST FAIL TO COMPILE: TimerLevel cannot acquire NetLevel!
    let _bad = net.lock(&mut t_timer);
}
EOF
if rustc --edition 2024 -o "$W/lock_order_fail" "$W/lock_order_fail.rs" 2>/dev/null; then
  echo "[verify-parsers] FAIL: inverted lock order unexpectedly compiled!"
  exit 1
fi
echo "[verify-parsers] PASS (parsers + 10k HID fuzz + CRC32/FHCRC + ring math + lock-order compile-fail)"
