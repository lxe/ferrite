//! Pure `no_std` USB HID Report Descriptor parser & bit-field extractor.
#![deny(unsafe_code)]
//!
//! Kept free of kernel/hardware dependencies so it can be compiled and
//! exhaustively unit-tested / fuzzed directly on the host via
//! `scripts/verify-parsers.sh` using the exact kernel source file.
use alloc::vec::Vec;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;
pub const BTN_FORWARD: u16 = 0x115;
pub const BTN_BACK: u16 = 0x116;
pub const BTN_TASK: u16 = 0x117;

pub const MOUSE_BTN_CODES: [u16; 8] = [
    BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA, BTN_FORWARD, BTN_BACK, BTN_TASK,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidField {
    pub bit_off: u16,
    pub bit_len: u8,
    pub signed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseLayout {
    pub report_id: Option<u8>,
    pub buttons: [Option<(u16, u16)>; 8], // (bit_off, evdev BTN_*)
    pub n_buttons: u8,
    pub x: Option<HidField>,
    pub y: Option<HidField>,
    pub wheel: Option<HidField>,
    pub hwheel: Option<HidField>,
    pub min_bytes: usize,
}

impl MouseLayout {
    pub fn boot() -> Self {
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

pub fn extract_bits(payload: &[u8], f: HidField) -> i32 {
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

pub fn extract_bit(payload: &[u8], bit_off: u16) -> u8 {
    let b = bit_off as usize;
    let byte = b >> 3;
    if byte >= payload.len() { return 0 }
    (payload[byte] >> (b & 7)) & 1
}

/// Parse a USB HID Report Descriptor and extract a mouse Input report layout
/// (buttons, relative X/Y/Wheel/HWheel, optional Report ID, arbitrary bit
/// offsets and 8/12/16-bit widths).
pub fn parse_mouse_report_desc(desc: &[u8]) -> Option<MouseLayout> {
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
