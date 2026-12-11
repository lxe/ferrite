//! USB HID Keyboard & Mouse class driver -> Linux `evdev` (`/dev/input/eventN`).
//!
//! Keyboards use the USB HID Boot Protocol; mice parse the device's actual HID
//! Report Descriptor (`GET_DESCRIPTOR(REPORT)`) so 16-bit high-DPI mice, vendor
//! prefix bytes (e.g. Razer Viper Ultimate), Report IDs, and extra side buttons
//! work natively, falling back to Boot Protocol only if the descriptor is absent.
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use crate::input::{
    self, InputDevice, InputId, BUS_USB, BTN_BACK, BTN_EXTRA, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE,
    BTN_RIGHT, BTN_SIDE, BTN_TASK, EV_KEY, EV_REL, REL_HWHEEL, REL_WHEEL, REL_X, REL_Y,
};
use crate::sync::SpinLock;
use super::xhci::{Xhci, EP_INTR_IN};

/// USB HID Usage Page 0x07 (Keyboard/Keypad) -> Linux `KEY_*` scancode table.
static HID_TO_KEY: [u16; 128] = [
    0,   0,   0,   0,   30,  48,  46,  32,  // 0x00..0x07: -, -, -, -, A, B, C, D
    18,  33,  34,  35,  23,  36,  37,  38,  // 0x08..0x0F: E, F, G, H, I, J, K, L
    50,  49,  24,  25,  16,  19,  31,  20,  // 0x10..0x17: M, N, O, P, Q, R, S, T
    22,  47,  17,  45,  21,  44,  2,   3,   // 0x18..0x1F: U, V, W, X, Y, Z, 1, 2
    4,   5,   6,   7,   8,   9,   10,  11,  // 0x20..0x27: 3, 4, 5, 6, 7, 8, 9, 0
    28,  1,   14,  15,  57,  12,  13,  26,  // 0x28..0x2F: ENTER, ESC, BKSP, TAB, SPACE, -, =, [
    27,  43,  43,  39,  40,  41,  51,  52,  // 0x30..0x37: ], \, #, ;, ', `, ,, .
    53,  58,  59,  60,  61,  62,  63,  64,  // 0x38..0x3F: /, CAPS, F1..F6
    65,  66,  67,  68,  87,  88,  99,  70,  // 0x40..0x47: F7..F12, SYSRQ, SCROLLLOCK
    119, 110, 102, 104, 111, 107, 109, 106, // 0x48..0x4F: PAUSE, INS, HOME, PGUP, DEL, END, PGDN, RIGHT
    105, 108, 103, 69,  98,  55,  74,  78,  // 0x50..0x57: LEFT, DOWN, UP, NUMLOCK, KP/, KP*, KP-, KP+
    96,  79,  80,  81,  75,  76,  77,  71,  // 0x58..0x5F: KPENTER, KP1..KP7
    72,  73,  82,  83,  86,  127, 116, 117, // 0x60..0x67: KP8, KP9, KP0, KP., 102ND, COMPOSE, POWER, KP=
    183, 184, 185, 186, 187, 188, 189, 190, // 0x68..0x6F: F13..F20
    191, 192, 193, 194, 0,   0,   0,   0,   // 0x70..0x77
    0,   0,   0,   0,   0,   0,   0,   0,   // 0x78..0x7F
];

/// HID modifier byte bit -> Linux `KEY_*` (LCtrl, LShift, LAlt, LMeta, RCtrl, RShift, RAlt, RMeta).
static MOD_KEYS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

#[derive(Clone, Copy, Debug)]
struct HidField {
    bit_off: u16,
    bit_len: u8,
    signed: bool,
}

#[derive(Clone, Copy, Debug)]
struct MouseLayout {
    report_id: Option<u8>,
    buttons: [Option<(u16, u16)>; 8], // (bit_off, evdev BTN_*)
    n_buttons: u8,
    x: Option<HidField>,
    y: Option<HidField>,
    wheel: Option<HidField>,
    hwheel: Option<HidField>,
    min_bytes: usize,
}

impl MouseLayout {
    fn boot() -> Self {
        let mut buttons = [None; 8];
        buttons[0] = Some((0, BTN_LEFT));
        buttons[1] = Some((1, BTN_RIGHT));
        buttons[2] = Some((2, BTN_MIDDLE));
        Self {
            report_id: None,
            buttons,
            n_buttons: 3,
            x: Some(HidField { bit_off: 8, bit_len: 8, signed: true }),
            y: Some(HidField { bit_off: 16, bit_len: 8, signed: true }),
            wheel: Some(HidField { bit_off: 24, bit_len: 8, signed: true }),
            hwheel: None,
            min_bytes: 3,
        }
    }
}

const MOUSE_BTN_CODES: [u16; 8] = [
    BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA, BTN_FORWARD, BTN_BACK, BTN_TASK,
];

fn extract_bits(payload: &[u8], f: HidField) -> i32 {
    let bits = (f.bit_len as usize).clamp(1, 32);
    let start = f.bit_off as usize;
    if (start + bits).div_ceil(8) > payload.len() {
        return 0;
    }
    let mut val = 0u32;
    for i in 0..bits {
        let b = start + i;
        if (payload[b >> 3] >> (b & 7)) & 1 != 0 {
            val |= 1u32 << i;
        }
    }
    if f.signed && bits < 32 && (val & (1u32 << (bits - 1))) != 0 {
        val |= !((1u32 << bits) - 1);
    }
    val as i32
}

fn extract_bit(payload: &[u8], bit_off: u16) -> u8 {
    let b = bit_off as usize;
    let byte = b >> 3;
    if byte >= payload.len() { return 0 }
    (payload[byte] >> (b & 7)) & 1
}

/// Parse a USB HID Report Descriptor and extract a mouse Input report layout
/// (buttons, relative X/Y/Wheel/HWheel, optional Report ID, arbitrary bit
/// offsets and 8/12/16-bit widths).
fn parse_mouse_report_desc(desc: &[u8]) -> Option<MouseLayout> {
    #[derive(Clone, Copy)]
    struct Global {
        usage_page: u32,
        logical_min: i32,
        logical_max: i32,
        report_size: u16,
        report_count: u16,
        report_id: u8,
    }
    let mut g = Global {
        usage_page: 0,
        logical_min: 0,
        logical_max: 0,
        report_size: 0,
        report_count: 0,
        report_id: 0,
    };
    let mut gstack: Vec<Global> = Vec::new();
    let mut usages: Vec<u32> = Vec::new();
    let mut usage_min: Option<u32> = None;
    let mut usage_max: Option<u32> = None;
    let mut any_report_id = false;
    let mut coll_depth = 0u32;
    let mut mouse_coll_depth: Option<u32> = None;

    // Per-report-ID running bit offset and extracted mouse layout
    let mut reports: Vec<(u8, u16, MouseLayout)> = Vec::new();
    let get_report = |reports: &mut Vec<(u8, u16, MouseLayout)>, rid: u8| -> usize {
        if let Some(idx) = reports.iter().position(|r| r.0 == rid) {
            return idx;
        }
        reports.push((rid, 0, MouseLayout {
            report_id: None,
            buttons: [None; 8],
            n_buttons: 0,
            x: None,
            y: None,
            wheel: None,
            hwheel: None,
            min_bytes: 0,
        }));
        reports.len() - 1
    };

    let mut pos = 0usize;
    while pos < desc.len() {
        let prefix = desc[pos];
        pos += 1;
        if prefix == 0xFE {
            // Long item: skip bDataSize + bLongItemTag + payload
            if pos >= desc.len() { break }
            let dsz = desc[pos] as usize;
            pos = pos.saturating_add(2 + dsz);
            continue;
        }
        let sz = match prefix & 0x03 {
            0 => 0usize,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if pos + sz > desc.len() { break }
        let raw_u = match sz {
            0 => 0u32,
            1 => desc[pos] as u32,
            2 => u16::from_le_bytes([desc[pos], desc[pos + 1]]) as u32,
            _ => u32::from_le_bytes([desc[pos], desc[pos + 1], desc[pos + 2], desc[pos + 3]]),
        };
        let raw_i = match sz {
            0 => 0i32,
            1 => desc[pos] as i8 as i32,
            2 => u16::from_le_bytes([desc[pos], desc[pos + 1]]) as i16 as i32,
            _ => raw_u as i32,
        };
        pos += sz;

        let typ = (prefix >> 2) & 0x03;
        let tag = (prefix >> 4) & 0x0f;
        match typ {
            // Main items
            0 => {
                match tag {
                    0x0A => {
                        // Collection
                        let first_u = usages.first().copied().unwrap_or(0);
                        coll_depth += 1;
                        if raw_u == 0x01 && mouse_coll_depth.is_none()
                            && (first_u == 0x0001_0002 || first_u == 0x0001_0001)
                        {
                            mouse_coll_depth = Some(coll_depth);
                        }
                    }
                    0x0C => {
                        // End Collection
                        if mouse_coll_depth == Some(coll_depth) {
                            mouse_coll_depth = None;
                        }
                        coll_depth = coll_depth.saturating_sub(1);
                    }
                    0x08 => {
                        // Input
                        let ridx = get_report(&mut reports, g.report_id);
                        let start_bit = reports[ridx].1;
                        let total_bits = g.report_size.saturating_mul(g.report_count);
                        let is_const = (raw_u & 0x01) != 0;
                        let is_var = (raw_u & 0x02) != 0;
                        let is_rel = (raw_u & 0x04) != 0;
                        let signed = g.logical_min < 0;

                        if mouse_coll_depth.is_some() && !is_const && is_var && g.report_size > 0 && g.report_size <= 32 {
                            // Build usage list for each field instance
                            let layout = &mut reports[ridx].2;
                            for i in 0..g.report_count {
                                let usage = if !usages.is_empty() {
                                    let idx = (i as usize).min(usages.len() - 1);
                                    usages[idx]
                                } else if let (Some(umin), Some(umax)) = (usage_min, usage_max) {
                                    umin.saturating_add(i as u32).min(umax)
                                } else {
                                    0
                                };
                                let bit_off = start_bit.saturating_add(i.saturating_mul(g.report_size));
                                let upage = usage >> 16;
                                let uid = usage & 0xffff;
                                if upage == 0x0009 && uid >= 1 && uid <= 8 && g.report_size == 1 {
                                    let bi = (uid - 1) as usize;
                                    if layout.buttons[bi].is_none() {
                                        layout.buttons[bi] = Some((bit_off, MOUSE_BTN_CODES[bi]));
                                        layout.n_buttons = layout.n_buttons.max(uid as u8);
                                    }
                                } else if upage == 0x0001 && is_rel {
                                    let f = HidField { bit_off, bit_len: g.report_size as u8, signed };
                                    match uid {
                                        0x0030 if layout.x.is_none() => layout.x = Some(f),
                                        0x0031 if layout.y.is_none() => layout.y = Some(f),
                                        0x0038 if layout.wheel.is_none() => layout.wheel = Some(f),
                                        _ => {}
                                    }
                                } else if upage == 0x000C && uid == 0x0238 && is_rel && layout.hwheel.is_none() {
                                    layout.hwheel = Some(HidField { bit_off, bit_len: g.report_size as u8, signed });
                                }
                            }
                        }
                        reports[ridx].1 = start_bit.saturating_add(total_bits);
                    }
                    _ => {} // Output (0x09), Feature (0x0B)
                }
                usages.clear();
                usage_min = None;
                usage_max = None;
            }
            // Global items
            1 => match tag {
                0x00 => g.usage_page = raw_u,
                0x01 => g.logical_min = raw_i,
                0x02 => g.logical_max = raw_i,
                0x07 => g.report_size = raw_u.min(256) as u16,
                0x08 => {
                    g.report_id = raw_u as u8;
                    any_report_id = true;
                }
                0x09 => g.report_count = raw_u.min(256) as u16,
                0x0A => {
                    if gstack.len() < 8 { gstack.push(g); }
                }
                0x0B => {
                    if let Some(prev) = gstack.pop() { g = prev; }
                }
                _ => {}
            },
            // Local items
            2 => {
                let full_u = if sz == 4 { raw_u } else { (g.usage_page << 16) | (raw_u & 0xffff) };
                match tag {
                    0x00 => {
                        if usages.len() < 32 { usages.push(full_u); }
                    }
                    0x01 => usage_min = Some(full_u),
                    0x02 => usage_max = Some(full_u),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    for (rid, total_bits, mut layout) in reports {
        if layout.x.is_some() && layout.y.is_some() {
            layout.report_id = if any_report_id { Some(rid) } else { None };
            let payload_bytes = (total_bits as usize).div_ceil(8);
            layout.min_bytes = payload_bytes + if any_report_id { 1 } else { 0 };
            return Some(layout);
        }
    }
    None
}

enum HidKind {
    Keyboard { prev: [u8; 8], caps: bool },
    Mouse { layout: MouseLayout, prev_btns: u8 },
}

struct HidInst {
    slot: u8,
    dci: u8,
    dev: Arc<InputDevice>,
    kind: HidKind,
}

static HIDS: SpinLock<Vec<HidInst>> = SpinLock::new(Vec::new());

/// Translate a USB HID Usage Page 0x07 key + modifier byte into Linux VT console bytes.
fn hid_to_vt_bytes(usage: u8, mods: u8, caps: bool, out: &mut [u8; 8]) -> usize {
    let shift = (mods & 0x22) != 0; // LShift | RShift
    let ctrl  = (mods & 0x11) != 0; // LCtrl | RCtrl
    let alt   = (mods & 0x44) != 0; // LAlt | RAlt

    // Special keys -> Linux VT (`TERM=linux`) escape sequences
    let seq: Option<&[u8]> = match usage {
        0x28 => Some(b"\r"),        // Enter
        0x29 => Some(b"\x1b"),      // Esc
        0x2a => Some(b"\x7f"),      // Backspace (DEL, matches default VERASE=0x7f)
        0x2b => Some(b"\t"),        // Tab
        0x3a => Some(b"\x1b[[A"),   // F1
        0x3b => Some(b"\x1b[[B"),   // F2
        0x3c => Some(b"\x1b[[C"),   // F3
        0x3d => Some(b"\x1b[[D"),   // F4
        0x3e => Some(b"\x1b[[E"),   // F5
        0x3f => Some(b"\x1b[17~"),  // F6
        0x40 => Some(b"\x1b[18~"),  // F7
        0x41 => Some(b"\x1b[19~"),  // F8
        0x42 => Some(b"\x1b[20~"),  // F9
        0x43 => Some(b"\x1b[21~"),  // F10
        0x44 => Some(b"\x1b[23~"),  // F11
        0x45 => Some(b"\x1b[24~"),  // F12
        0x49 => Some(b"\x1b[2~"),   // Insert
        0x4a => Some(b"\x1b[1~"),   // Home
        0x4b => Some(b"\x1b[5~"),   // PageUp
        0x4c => Some(b"\x1b[3~"),   // Delete
        0x4d => Some(b"\x1b[4~"),   // End
        0x4e => Some(b"\x1b[6~"),   // PageDown
        0x4f => Some(b"\x1b[C"),    // Right
        0x50 => Some(b"\x1b[D"),    // Left
        0x51 => Some(b"\x1b[B"),    // Down
        0x52 => Some(b"\x1b[A"),    // Up
        0x58 => Some(b"\r"),        // KP Enter
        _ => None,
    };
    if let Some(s) = seq {
        let n = s.len().min(out.len());
        out[..n].copy_from_slice(&s[..n]);
        return n;
    }

    // Printable US QWERTY characters
    let ch: Option<u8> = match usage {
        0x04..=0x1d => {
            let base = b'a' + (usage - 0x04);
            if ctrl { Some(usage - 0x03) } // Ctrl-A=1 .. Ctrl-Z=26 (Ctrl-C=3 -> SIGINT!)
            else if shift ^ caps { Some(base - 32) }
            else { Some(base) }
        }
        0x1e..=0x27 => {
            const UNSH: [u8; 10] = *b"1234567890";
            const SHFT: [u8; 10] = *b"!@#$%^&*()";
            let i = (usage - 0x1e) as usize;
            Some(if shift { SHFT[i] } else { UNSH[i] })
        }
        0x2c => Some(if ctrl { 0 } else { b' ' }), // Space
        0x2d => Some(if ctrl { 0x1f } else if shift { b'_' } else { b'-' }),
        0x2e => Some(if shift { b'+' } else { b'=' }),
        0x2f => Some(if ctrl { 0x1b } else if shift { b'{' } else { b'[' }),
        0x30 => Some(if ctrl { 0x1d } else if shift { b'}' } else { b']' }),
        0x31 | 0x32 => Some(if ctrl { 0x1c } else if shift { b'|' } else { b'\\' }),
        0x33 => Some(if shift { b':' } else { b';' }),
        0x34 => Some(if shift { b'"' } else { b'\'' }),
        0x35 => Some(if shift { b'~' } else { b'`' }),
        0x36 => Some(if shift { b'<' } else { b',' }),
        0x37 => Some(if shift { b'>' } else { b'.' }),
        0x38 => Some(if shift { b'?' } else { b'/' }),
        0x54 => Some(b'/'),
        0x55 => Some(b'*'),
        0x56 => Some(b'-'),
        0x57 => Some(b'+'),
        0x59..=0x61 => Some(b'1' + (usage - 0x59)),
        0x62 => Some(b'0'),
        0x63 => Some(b'.'),
        _ => None,
    };
    let Some(c) = ch else { return 0 };
    if alt {
        out[0] = 0x1b;
        out[1] = c;
        2
    } else {
        out[0] = c;
        1
    }
}

fn on_hid_report(slot: u8, dci: u8, data: &[u8]) {
    let mut vt_feed = [0u8; 48];
    let mut vt_len = 0usize;
    let grabbed;
    {
        let mut hids = HIDS.lock();
        let Some(h) = hids.iter_mut().find(|x| x.slot == slot && x.dci == dci) else { return };
        grabbed = h.dev.grabbed();
        match &mut h.kind {
            HidKind::Keyboard { prev, caps } => {
                if data.len() < 8 { return }
                let mut cur = [0u8; 8];
                cur.copy_from_slice(&data[..8]);
                if cur[2] == 1 && cur[3] == 1 { return }
                let mut changed = false;
                let mod_diff = cur[0] ^ prev[0];
                for bit in 0..8 {
                    if mod_diff & (1 << bit) != 0 {
                        let pressed = if cur[0] & (1 << bit) != 0 { 1 } else { 0 };
                        h.dev.push(EV_KEY, MOD_KEYS[bit], pressed);
                        changed = true;
                    }
                }
                for &old_k in &prev[2..8] {
                    if old_k >= 4 && (old_k as usize) < HID_TO_KEY.len() && !cur[2..8].contains(&old_k) {
                        let code = HID_TO_KEY[old_k as usize];
                        if code != 0 { h.dev.push(EV_KEY, code, 0); changed = true; }
                    }
                }
                for &new_k in &cur[2..8] {
                    if new_k >= 4 && (new_k as usize) < HID_TO_KEY.len() && !prev[2..8].contains(&new_k) {
                        if new_k == 0x39 { *caps = !*caps; } // CapsLock toggle
                        let code = HID_TO_KEY[new_k as usize];
                        if code != 0 { h.dev.push(EV_KEY, code, 1); changed = true; }
                        let mut tmp = [0u8; 8];
                        let n = hid_to_vt_bytes(new_k, cur[0], *caps, &mut tmp);
                        if n > 0 && vt_len + n <= vt_feed.len() {
                            vt_feed[vt_len..vt_len + n].copy_from_slice(&tmp[..n]);
                            vt_len += n;
                        }
                    }
                }
                *prev = cur;
                if changed { h.dev.sync(); }
            }
            HidKind::Mouse { layout, prev_btns } => {
                let payload = if let Some(rid) = layout.report_id {
                    if data.is_empty() || data[0] != rid { return }
                    &data[1..]
                } else {
                    data
                };
                if payload.is_empty() { return }
                let mut btns = 0u8;
                let mut changed = false;
                for bi in 0..8usize {
                    if let Some((bit_off, code)) = layout.buttons[bi] {
                        let now = extract_bit(payload, bit_off);
                        if now != 0 { btns |= 1 << bi; }
                        let was = (*prev_btns >> bi) & 1;
                        if was != now {
                            h.dev.push(EV_KEY, code, now as i32);
                            changed = true;
                        }
                    }
                }
                if let Some(f) = layout.x {
                    let dx = extract_bits(payload, f);
                    if dx != 0 { h.dev.push(EV_REL, REL_X, dx); changed = true; }
                }
                if let Some(f) = layout.y {
                    let dy = extract_bits(payload, f);
                    if dy != 0 { h.dev.push(EV_REL, REL_Y, dy); changed = true; }
                }
                if let Some(f) = layout.wheel {
                    let w = extract_bits(payload, f);
                    if w != 0 { h.dev.push(EV_REL, REL_WHEEL, w); changed = true; }
                }
                if let Some(f) = layout.hwheel {
                    let hw = extract_bits(payload, f);
                    if hw != 0 { h.dev.push(EV_REL, REL_HWHEEL, hw); changed = true; }
                }
                *prev_btns = btns;
                if changed { h.dev.sync(); }
            }
        }
    }
    // Deliver translated keystrokes to console TTY outside HIDS lock (avoids lock nesting!),
    // unless a client has grabbed the keyboard or a graphics compositor owns the display.
    if vt_len > 0 && !grabbed && !crate::fb::fbcon_graphics() {
        crate::tty::console_feed_bytes(&vt_feed[..vt_len]);
    }
}

pub fn attach(
    xhci: &Arc<Xhci>,
    slot: u8,
    port: u8,
    speed: u8,
    vid: u16,
    pid: u16,
    name: String,
    iface_num: u8,
    subclass: u8,
    protocol: u8,
    hid_rlen: u16,
    ep_addr: u8,
    max_pkt: u16,
    interval: u8,
) {
    if protocol != 1 && protocol != 2 && (protocol != 0 || hid_rlen == 0) { return }
    let ep_num = ep_addr & 0x0f;
    let dci = ep_num * 2 + 1; // Interrupt IN

    // For mice (protocol 2, or non-boot HID interface with a mouse Report Descriptor),
    // fetch and parse the real HID Report Descriptor rather than assuming 4-byte boot layout.
    let mouse_layout: Option<MouseLayout> = if protocol == 1 {
        None
    } else {
        let req_len = if hid_rlen > 0 { (hid_rlen as usize).min(1024) } else { 256 };
        let mut rdesc = vec![0u8; req_len];
        let get_rdesc = [
            0x81, 0x06, 0x00, 0x22, iface_num, 0x00,
            req_len as u8, (req_len >> 8) as u8,
        ];
        let parsed = xhci
            .control_xfer(slot, get_rdesc, true, &mut rdesc)
            .ok()
            .and_then(|got| parse_mouse_report_desc(&rdesc[..got]));
        match parsed {
            Some(layout) => {
                if subclass == 1 {
                    // Explicit Report Protocol (wValue=1) matching the parsed descriptor
                    let setup_proto = [0x21, 0x0B, 0x01, 0x00, iface_num, 0x00, 0x00, 0x00];
                    let _ = xhci.control_xfer(slot, setup_proto, false, &mut []);
                }
                if let (Some(xf), Some(yf)) = (layout.x, layout.y) {
                    crate::println!(
                        "usb-hid: mouse \"{}\" if={} rid={:?} btns={} x=({},{}b) y=({},{}b) wheel={:?}",
                        name, iface_num, layout.report_id, layout.n_buttons,
                        xf.bit_off, xf.bit_len, yf.bit_off, yf.bit_len,
                        layout.wheel.map(|w| (w.bit_off, w.bit_len))
                    );
                }
                Some(layout)
            }
            None if protocol == 2 => {
                if subclass == 1 {
                    let setup_proto = [0x21, 0x0B, 0x00, 0x00, iface_num, 0x00, 0x00, 0x00];
                    let _ = xhci.control_xfer(slot, setup_proto, false, &mut []);
                }
                Some(MouseLayout::boot())
            }
            None => return,
        }
    };

    if protocol == 1 && subclass == 1 {
        // Keyboards use Boot Protocol (wValue=0) for uniform 8-byte keycode reports
        let setup_proto = [0x21, 0x0B, 0x00, 0x00, iface_num, 0x00, 0x00, 0x00];
        let _ = xhci.control_xfer(slot, setup_proto, false, &mut []);
    }
    // SET_IDLE(0) so device only sends reports on state change
    let setup_idle = [0x21, 0x0A, 0x00, 0x00, iface_num, 0x00, 0x00, 0x00];
    let _ = xhci.control_xfer(slot, setup_idle, false, &mut []);

    let xfer_len = if let Some(l) = mouse_layout {
        max_pkt.max(l.min_bytes as u16).min(64).max(8)
    } else {
        max_pkt.min(64).max(8)
    };
    if !xhci.configure_endpoint(slot, dci, EP_INTR_IN, max_pkt.max(8), interval, speed) {
        crate::println!("usb-hid: configure_endpoint failed on slot {} ep {:#x}", slot, ep_addr);
        return;
    }

    let id = InputId { bustype: BUS_USB, vendor: vid, product: pid, version: 0x0111 };
    let phys = format!("usb-xhci-port{}/input{}", port, iface_num);
    let mut idev = input::new_device(name, phys, id);
    let kind = if protocol == 1 {
        idev.ev_bits |= 1u64 << EV_KEY;
        for &k in HID_TO_KEY.iter().chain(MOD_KEYS.iter()) {
            if k != 0 { idev.set_key_bit(k); }
        }
        HidKind::Keyboard { prev: [0; 8], caps: false }
    } else {
        let Some(layout) = mouse_layout else { return };
        idev.ev_bits |= (1u64 << EV_KEY) | (1u64 << EV_REL);
        for bi in 0..8usize {
            if let Some((_, code)) = layout.buttons[bi] {
                idev.set_key_bit(code);
            }
        }
        if layout.x.is_some() { idev.rel_bits |= 1u64 << REL_X; }
        if layout.y.is_some() { idev.rel_bits |= 1u64 << REL_Y; }
        if layout.wheel.is_some() { idev.rel_bits |= 1u64 << REL_WHEEL; }
        if layout.hwheel.is_some() { idev.rel_bits |= 1u64 << REL_HWHEEL; }
        HidKind::Mouse { layout, prev_btns: 0 }
    };
    let dev = input::register(idev);
    HIDS.lock().push(HidInst { slot, dci, dev, kind });
    xhci.start_intr_in(slot, dci, xfer_len, on_hid_report);
}
