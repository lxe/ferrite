//! The hw_params configuration space and its refine engine: masks,
//! intervals, the standard rule list, HW_REFINE and the HW_PARAMS choice.
//! A port of Linux's pcm_native.c (snd_pcm_hw_refine, constrain_*_params,
//! constrain_params_by_rules with its vstamps/rstamps, fixup_unreferenced_params,
//! snd_pcm_hw_constraints_init/_complete, snd_pcm_hw_params_choose) and
//! pcm_lib.c (snd_interval_* arithmetic), so the configuration space alsa-lib
//! sees is the same one Linux would report for the same device capabilities.
use alloc::vec::Vec;
use crate::errno::*;

// ---- parameter indices (SNDRV_PCM_HW_PARAM_*) ----
pub const ACCESS: usize = 0;
pub const FORMAT: usize = 1;
pub const SUBFORMAT: usize = 2;
pub const SAMPLE_BITS: usize = 8;
pub const FRAME_BITS: usize = 9;
pub const CHANNELS: usize = 10;
pub const RATE: usize = 11;
pub const PERIOD_TIME: usize = 12;
pub const PERIOD_SIZE: usize = 13;
pub const PERIOD_BYTES: usize = 14;
pub const PERIODS: usize = 15;
pub const BUFFER_TIME: usize = 16;
pub const BUFFER_SIZE: usize = 17;
pub const BUFFER_BYTES: usize = 18;
pub const TICK_TIME: usize = 19;
const LAST_MASK: usize = SUBFORMAT;
const FIRST_INTERVAL: usize = SAMPLE_BITS;
const LAST_INTERVAL: usize = TICK_TIME;
const NMASK: usize = LAST_MASK + 1;
const NINTERVAL: usize = LAST_INTERVAL - FIRST_INTERVAL + 1;

// access types
pub const ACCESS_MMAP_INTERLEAVED: u32 = 0;
pub const ACCESS_MMAP_NONINTERLEAVED: u32 = 1;
pub const ACCESS_MMAP_COMPLEX: u32 = 2;
pub const ACCESS_RW_INTERLEAVED: u32 = 3;
pub const ACCESS_RW_NONINTERLEAVED: u32 = 4;

pub const SUBFORMAT_STD: u32 = 0;
pub const SUBFORMAT_MSBITS_MAX: u32 = 1;

// SNDRV_PCM_INFO_*
pub const INFO_MMAP: u32 = 0x1;
pub const INFO_MMAP_VALID: u32 = 0x2;
pub const INFO_BATCH: u32 = 0x10;
pub const INFO_SYNC_APPLPTR: u32 = 0x20;
pub const INFO_INTERLEAVED: u32 = 0x100;
pub const INFO_NONINTERLEAVED: u32 = 0x200;
pub const INFO_COMPLEX: u32 = 0x400;
pub const INFO_BLOCK_TRANSFER: u32 = 0x10000;
pub const INFO_PAUSE: u32 = 0x80000;
pub const INFO_NO_PERIOD_WAKEUP: u32 = 0x800000;
pub const INFO_NO_REWINDS: u32 = 0x20000000;
pub const INFO_DRAIN_TRIGGER: u32 = 0x40000000;
pub const INFO_FIFO_IN_FRAMES: u32 = 0x80000000;

/// hw->rates flags that switch off the known-rates rule.
pub const RATE_KNOT: u32 = 1 << 30;
pub const RATE_CONTINUOUS: u32 = 1 << 31;

/// SNDRV_PCM_RATE_* bit k stands for KNOWN_RATES[k] (the list is unsorted).
pub const KNOWN_RATES: [u32; 20] = [5512, 8000, 11025, 16000, 22050, 32000, 44100, 48000, 64000, 88200,
    96000, 176400, 192000, 352800, 384000, 705600, 768000, 12000, 24000, 128000];

// ---- sample formats (pcm_misc.c) ----
pub const FORMAT_S16_LE: u32 = 2;
pub const FORMAT_S32_LE: u32 = 10;
pub const FORMAT_LAST: u32 = 52;

/// (width, physical width, signedness: 1 signed, 0 unsigned, -1 other, silence pattern)
struct Fmt { width: u8, phys: u8, signd: i8, silence: [u8; 4] }
const fn f(width: u8, phys: u8, signd: i8, silence: [u8; 4]) -> Fmt { Fmt { width, phys, signd, silence } }
const Z: [u8; 4] = [0; 4];
static FORMATS: [Fmt; 53] = [
    f(8, 8, 1, Z), f(8, 8, 0, [0x80, 0, 0, 0]),                         // S8 U8
    f(16, 16, 1, Z), f(16, 16, 1, Z),                                   // S16_LE/BE
    f(16, 16, 0, [0x00, 0x80, 0, 0]), f(16, 16, 0, [0x80, 0x00, 0, 0]), // U16_LE/BE
    f(24, 32, 1, Z), f(24, 32, 1, Z),                                   // S24_LE/BE
    f(24, 32, 0, [0, 0, 0x80, 0]), f(24, 32, 0, [0, 0x80, 0, 0]),       // U24_LE/BE
    f(32, 32, 1, Z), f(32, 32, 1, Z),                                   // S32_LE/BE
    f(32, 32, 0, [0, 0, 0, 0x80]), f(32, 32, 0, [0x80, 0, 0, 0]),       // U32_LE/BE
    f(32, 32, -1, Z), f(32, 32, -1, Z),                                 // FLOAT_LE/BE
    f(64, 64, -1, Z), f(64, 64, -1, Z),                                 // FLOAT64_LE/BE
    f(32, 32, -1, Z), f(32, 32, -1, Z),                                 // IEC958_SUBFRAME_LE/BE
    f(8, 8, -1, [0x7f, 0, 0, 0]), f(8, 8, -1, [0x55, 0, 0, 0]),         // MU_LAW A_LAW
    f(4, 4, -1, Z), f(0, 0, -1, Z), f(0, 0, -1, Z),                     // IMA_ADPCM MPEG GSM
    f(20, 32, 1, Z), f(20, 32, 1, Z),                                   // S20_LE/BE
    f(20, 32, 0, [0, 0, 0x08, 0]), f(20, 32, 0, [0, 0x08, 0, 0]),       // U20_LE/BE
    f(0, 0, -1, Z), f(0, 0, -1, Z), f(0, 0, -1, Z),                     // 29 30 SPECIAL
    f(24, 24, 1, Z), f(24, 24, 1, Z),                                   // S24_3LE/BE
    f(24, 24, 0, [0, 0, 0x80, 0]), f(24, 24, 0, [0x80, 0, 0, 0]),       // U24_3LE/BE
    f(20, 24, 1, Z), f(20, 24, 1, Z),                                   // S20_3LE/BE
    f(20, 24, 0, [0, 0, 0x08, 0]), f(20, 24, 0, [0x08, 0, 0, 0]),       // U20_3LE/BE
    f(18, 24, 1, Z), f(18, 24, 1, Z),                                   // S18_3LE/BE
    f(18, 24, 0, [0, 0, 0x02, 0]), f(18, 24, 0, [0x02, 0, 0, 0]),       // U18_3LE/BE
    f(3, 3, -1, Z), f(3, 8, -1, Z), f(5, 5, -1, Z), f(5, 8, -1, Z),     // G723_24(_1B) G723_40(_1B)
    f(8, 8, 0, [0x69, 0, 0, 0]), f(16, 16, 0, [0x69, 0x69, 0, 0]),      // DSD_U8 DSD_U16_LE
    f(32, 32, 0, [0x69; 4]), f(16, 16, 0, [0x69, 0x69, 0, 0]),          // DSD_U32_LE DSD_U16_BE
    f(32, 32, 0, [0x69; 4]),                                            // DSD_U32_BE
];
/// snd_pcm_format_physical_width: bits per sample in memory, None for invalid formats.
pub fn phys_width(fmt: u32) -> Option<u32> { FORMATS.get(fmt as usize).map(|f| f.phys as u32).filter(|&w| w > 0) }
pub fn width(fmt: u32) -> Option<u32> { FORMATS.get(fmt as usize).map(|f| f.width as u32).filter(|&w| w > 0) }
pub fn linear(fmt: u32) -> bool { FORMATS.get(fmt as usize).map(|f| f.signd >= 0).unwrap_or(false) }
/// snd_pcm_format_set_silence over `samples` samples at `buf`.
pub fn fill_silence(fmt: u32, buf: &mut [u8]) {
    let Some(f) = FORMATS.get(fmt as usize) else { buf.fill(0); return };
    let w = (f.phys / 8) as usize;
    if w == 0 || f.silence[..w.min(4)].iter().all(|&b| b == 0) { buf.fill(0); return }
    for (i, b) in buf.iter_mut().enumerate() { *b = f.silence[(i % w).min(3)]; }
}

// ---- masks ----
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mask(pub [u32; 8]);
impl Mask {
    pub const fn any() -> Mask { Mask([!0; 8]) }
    pub const fn none() -> Mask { Mask([0; 8]) }
    pub fn from_bits(lo: u64) -> Mask { let mut m = Mask::none(); m.0[0] = lo as u32; m.0[1] = (lo >> 32) as u32; m }
    pub fn empty(&self) -> bool { self.0.iter().all(|&w| w == 0) }
    pub fn test(&self, k: u32) -> bool { k < 256 && self.0[(k / 32) as usize] & (1 << (k % 32)) != 0 }
    pub fn set(&mut self, k: u32) { self.0[(k / 32) as usize] |= 1 << (k % 32) }
    pub fn reset(&mut self, k: u32) { self.0[(k / 32) as usize] &= !(1 << (k % 32)) }
    pub fn single(&self) -> bool { self.0.iter().map(|w| w.count_ones()).sum::<u32>() == 1 }
    pub fn min(&self) -> u32 {
        for (i, &w) in self.0.iter().enumerate() { if w != 0 { return i as u32 * 32 + w.trailing_zeros() } }
        0
    }
    pub fn max(&self) -> u32 {
        for (i, &w) in self.0.iter().enumerate().rev() { if w != 0 { return i as u32 * 32 + 31 - w.leading_zeros() } }
        0
    }
    fn leave(&mut self, k: u32) { *self = Mask::none(); self.set(k) }
    /// snd_mask_refine: intersect; EINVAL when nothing is left; Ok(changed).
    pub fn refine(&mut self, v: &Mask) -> KResult<bool> {
        let old = *self;
        for i in 0..8 { self.0[i] &= v.0[i] }
        if self.empty() { return Err(EINVAL) }
        Ok(*self != old)
    }
    fn refine_first(&mut self) -> KResult<bool> {
        if self.empty() { return Err(EINVAL) }
        if self.single() { return Ok(false) }
        self.leave(self.min());
        Ok(true)
    }
    fn refine_last(&mut self) -> KResult<bool> {
        if self.empty() { return Err(EINVAL) }
        if self.single() { return Ok(false) }
        self.leave(self.max());
        Ok(true)
    }
}

// ---- intervals ----
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Interval { pub min: u32, pub max: u32, pub openmin: bool, pub openmax: bool, pub integer: bool, pub empty: bool }
impl Interval {
    pub const fn any() -> Interval { Interval { min: 0, max: u32::MAX, openmin: false, openmax: false, integer: false, empty: false } }
    pub const fn none() -> Interval { Interval { min: 0, max: 0, openmin: false, openmax: false, integer: false, empty: true } }
    pub const fn range(min: u32, max: u32, integer: bool) -> Interval { Interval { min, max, openmin: false, openmax: false, integer, empty: false } }
    fn checkempty(&self) -> bool { self.min > self.max || ((self.openmin || self.openmax) && self.min == self.max) }
    pub fn single(&self) -> bool { self.min == self.max || (self.min.wrapping_add(1) == self.max && (self.openmin || self.openmax)) }
    pub fn value(&self) -> u32 { if self.openmin && !self.openmax { self.max } else { self.min } }
    fn test(&self, v: u32) -> bool {
        !(self.min > v || (self.min == v && self.openmin) || self.max < v || (self.max == v && self.openmax))
    }
    /// snd_interval_refine
    pub fn refine(&mut self, v: &Interval) -> KResult<bool> {
        if self.empty { return Err(EINVAL) }
        let mut changed = false;
        if self.min < v.min { self.min = v.min; self.openmin = v.openmin; changed = true; }
        else if self.min == v.min && !self.openmin && v.openmin { self.openmin = true; changed = true; }
        if self.max > v.max { self.max = v.max; self.openmax = v.openmax; changed = true; }
        else if self.max == v.max && !self.openmax && v.openmax { self.openmax = true; changed = true; }
        if !self.integer && v.integer { self.integer = true; changed = true; }
        if self.integer {
            if self.openmin { self.min = self.min.wrapping_add(1); self.openmin = false; }
            if self.openmax { self.max = self.max.wrapping_sub(1); self.openmax = false; }
        } else if !self.openmin && !self.openmax && self.min == self.max {
            self.integer = true;
        }
        if self.checkempty() { *self = Interval::none(); return Err(EINVAL) }
        Ok(changed)
    }
    fn refine_first(&mut self) -> KResult<bool> {
        let last_max = self.max;
        if self.empty { return Err(EINVAL) }
        if self.single() { return Ok(false) }
        self.max = self.min;
        if self.openmin { self.max += 1; }
        self.openmax = self.openmax && self.max >= last_max;
        Ok(true)
    }
    fn refine_last(&mut self) -> KResult<bool> {
        let last_min = self.min;
        if self.empty { return Err(EINVAL) }
        if self.single() { return Ok(false) }
        self.min = self.max;
        if self.openmax { self.min -= 1; }
        self.openmin = self.openmin && self.min <= last_min;
        Ok(true)
    }
    /// snd_interval_list
    fn list(&mut self, list: &[u32], mask: u32) -> KResult<bool> {
        let mut r = Interval::any();
        r.min = u32::MAX;
        r.max = 0;
        for (k, &v) in list.iter().enumerate() {
            if mask != 0 && mask & (1 << k) == 0 { continue }
            if !self.test(v) { continue }
            r.min = r.min.min(v);
            r.max = r.max.max(v);
        }
        self.refine(&r)
    }
    fn to_bytes(&self, b: &mut [u8]) {
        b[0..4].copy_from_slice(&self.min.to_le_bytes());
        b[4..8].copy_from_slice(&self.max.to_le_bytes());
        let fl = self.openmin as u32 | (self.openmax as u32) << 1 | (self.integer as u32) << 2 | (self.empty as u32) << 3;
        b[8..12].copy_from_slice(&fl.to_le_bytes());
    }
    fn from_bytes(b: &[u8]) -> Interval {
        let fl = rd32(b, 8);
        Interval { min: rd32(b, 0), max: rd32(b, 4),
            openmin: fl & 1 != 0, openmax: fl & 2 != 0, integer: fl & 4 != 0, empty: fl & 8 != 0 }
    }
}

fn div32(a: u32, b: u32) -> (u32, u32) { if b == 0 { (u32::MAX, 0) } else { (a / b, a % b) } }
fn mul(a: u32, b: u32) -> u32 { a.checked_mul(b).unwrap_or(u32::MAX) }
fn muldiv32(a: u32, b: u32, c: u32) -> (u32, u32) {
    if c == 0 { return (u32::MAX, 0) }
    let n = a as u64 * b as u64;
    let (q, r) = (n / c as u64, (n % c as u64) as u32);
    if q >= u32::MAX as u64 { (u32::MAX, 0) } else { (q as u32, r) }
}
fn i_mul(a: &Interval, b: &Interval) -> Interval {
    if a.empty || b.empty { return Interval::none() }
    Interval { min: mul(a.min, b.min), openmin: a.openmin || b.openmin, max: mul(a.max, b.max), openmax: a.openmax || b.openmax,
        integer: a.integer && b.integer, empty: false }
}
fn i_div(a: &Interval, b: &Interval) -> Interval {
    if a.empty || b.empty { return Interval::none() }
    let mut c = Interval::any();
    let (q, r) = div32(a.min, b.max);
    c.min = q;
    c.openmin = r != 0 || a.openmin || b.openmax;
    if b.min > 0 {
        let (q, r) = div32(a.max, b.min);
        c.max = q;
        if r != 0 { c.max += 1; c.openmax = true; } else { c.openmax = a.openmax || b.openmin; }
    } else { c.max = u32::MAX; c.openmax = false; }
    c.integer = false;
    c
}
fn i_muldivk(a: &Interval, b: &Interval, k: u32) -> Interval {
    if a.empty || b.empty { return Interval::none() }
    let mut c = Interval::any();
    let (q, r) = muldiv32(a.min, b.min, k);
    c.min = q;
    c.openmin = r != 0 || a.openmin || b.openmin;
    let (q, r) = muldiv32(a.max, b.max, k);
    c.max = q;
    if r != 0 { c.max = c.max.wrapping_add(1); c.openmax = true; } else { c.openmax = a.openmax || b.openmax; }
    c.integer = false;
    c
}
fn i_mulkdiv(a: &Interval, k: u32, b: &Interval) -> Interval {
    if a.empty || b.empty { return Interval::none() }
    let mut c = Interval::any();
    let (q, r) = muldiv32(a.min, k, b.max);
    c.min = q;
    c.openmin = r != 0 || a.openmin || b.openmax;
    if b.min > 0 {
        let (q, r) = muldiv32(a.max, k, b.min);
        c.max = q;
        if r != 0 { c.max = c.max.wrapping_add(1); c.openmax = true; } else { c.openmax = a.openmax || b.openmin; }
    } else { c.max = u32::MAX; c.openmax = false; }
    c.integer = false;
    c
}

// ---- struct snd_pcm_hw_params (608 bytes on x86_64) ----
pub const HW_PARAMS_SIZE: usize = 608;
const OFF_MASKS: usize = 4;
const OFF_INTERVALS: usize = 260;
const OFF_RMASK: usize = 512;
const OFF_CMASK: usize = 516;
const OFF_INFO: usize = 520;
const OFF_MSBITS: usize = 524;
const OFF_RATE_NUM: usize = 528;
const OFF_RATE_DEN: usize = 532;
const OFF_FIFO: usize = 536;
const OFF_SYNC: usize = 544;

#[derive(Clone)]
pub struct HwParams {
    pub flags: u32,
    pub masks: [Mask; NMASK],
    pub intervals: [Interval; NINTERVAL],
    pub rmask: u32,
    pub cmask: u32,
    pub info: u32,
    pub msbits: u32,
    pub rate_num: u32,
    pub rate_den: u32,
    pub fifo_size: u64,
    pub sync: [u8; 16],
    raw: [u8; HW_PARAMS_SIZE],
}
fn rd32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map(u32::from_le_bytes).unwrap_or(0)
}
fn rd64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).and_then(|s| <[u8; 8]>::try_from(s).ok()).map(u64::from_le_bytes).unwrap_or(0)
}
impl HwParams {
    pub fn from_bytes(b: &[u8; HW_PARAMS_SIZE]) -> HwParams {
        let mut masks = [Mask::none(); NMASK];
        for (k, m) in masks.iter_mut().enumerate() { for w in 0..8 { m.0[w] = rd32(b, OFF_MASKS + k * 32 + w * 4) } }
        let mut intervals = [Interval::none(); NINTERVAL];
        for (k, i) in intervals.iter_mut().enumerate() { *i = Interval::from_bytes(&b[OFF_INTERVALS + k * 12..]) }
        HwParams { flags: rd32(b, 0), masks, intervals, rmask: rd32(b, OFF_RMASK), cmask: rd32(b, OFF_CMASK), info: rd32(b, OFF_INFO),
            msbits: rd32(b, OFF_MSBITS), rate_num: rd32(b, OFF_RATE_NUM), rate_den: rd32(b, OFF_RATE_DEN),
            fifo_size: rd64(b, OFF_FIFO),
            sync: b.get(OFF_SYNC..OFF_SYNC + 16).and_then(|s| <[u8; 16]>::try_from(s).ok()).unwrap_or_default(), raw: *b }
    }
    pub fn to_bytes(&self) -> [u8; HW_PARAMS_SIZE] {
        let mut b = self.raw;
        b[0..4].copy_from_slice(&self.flags.to_le_bytes());
        for (k, m) in self.masks.iter().enumerate() { for w in 0..8 { b[OFF_MASKS + k * 32 + w * 4..][..4].copy_from_slice(&m.0[w].to_le_bytes()) } }
        for (k, i) in self.intervals.iter().enumerate() { i.to_bytes(&mut b[OFF_INTERVALS + k * 12..OFF_INTERVALS + k * 12 + 12]) }
        for (o, v) in [(OFF_RMASK, self.rmask), (OFF_CMASK, self.cmask), (OFF_INFO, self.info), (OFF_MSBITS, self.msbits),
                       (OFF_RATE_NUM, self.rate_num), (OFF_RATE_DEN, self.rate_den)] { b[o..o + 4].copy_from_slice(&v.to_le_bytes()) }
        b[OFF_FIFO..OFF_FIFO + 8].copy_from_slice(&self.fifo_size.to_le_bytes());
        b[OFF_SYNC..OFF_SYNC + 16].copy_from_slice(&self.sync);
        b
    }
    pub fn mask(&self, k: usize) -> &Mask { &self.masks[k] }
    pub fn iv(&self, k: usize) -> &Interval { &self.intervals[k - FIRST_INTERVAL] }
    fn iv_mut(&mut self, k: usize) -> &mut Interval { &mut self.intervals[k - FIRST_INTERVAL] }
    /// params_xxx(): the single value of a chosen parameter.
    pub fn value(&self, k: usize) -> u32 { if k <= LAST_MASK { self.masks[k].min() } else { self.iv(k).value() } }
    /// snd_pcm_hw_param_value: the value, or EINVAL unless the parameter is down to one.
    fn single_value(&self, k: usize) -> KResult<u32> {
        if k <= LAST_MASK { if self.masks[k].single() { Ok(self.masks[k].min()) } else { Err(EINVAL) } }
        else if self.iv(k).single() { Ok(self.iv(k).value()) } else { Err(EINVAL) }
    }
}

// ---- constraints and rules ----

/// What a rule computes (Linux passes a function pointer and a private word).
#[derive(Clone, Copy)]
pub enum RuleFn {
    Mul, Div, MulDivK(u32), MulKDiv(u32), Format, SampleBits,
    /// snd_pcm_hw_rule_rate: the known-rates list filtered by hw->rates
    Rate(u32),
    /// snd_pcm_hw_rule_buffer_bytes_max
    BufferBytesMax(u32),
    /// snd_pcm_hw_rule_subformats with hw->subformats
    Subformats(u32),
}
#[derive(Clone, Copy)]
pub struct Rule { pub cond: u32, pub var: i32, pub func: RuleFn, pub deps: [i32; 5] }

/// snd_pcm_hardware: what a backend can do for one stream direction.
#[derive(Clone, Copy, Debug, Default)]
pub struct Hw {
    pub info: u32,
    /// bit k = ALSA format k
    pub formats: u64,
    pub subformats: u32,
    /// SNDRV_PCM_RATE_* bits (index into KNOWN_RATES), plus RATE_KNOT / RATE_CONTINUOUS
    pub rates: u32,
    pub rate_min: u32,
    pub rate_max: u32,
    pub channels_min: u32,
    pub channels_max: u32,
    pub buffer_bytes_max: u32,
    pub period_bytes_min: u32,
    pub period_bytes_max: u32,
    pub periods_min: u32,
    pub periods_max: u32,
    pub fifo_size: u32,
}

/// snd_pcm_hw_constraints: per-parameter limits plus the rule list.
#[derive(Clone)]
pub struct Constraints { pub masks: [Mask; NMASK], pub intervals: [Interval; NINTERVAL], pub rules: Vec<Rule> }

impl Constraints {
    fn iv(&mut self, k: usize) -> &mut Interval { &mut self.intervals[k - FIRST_INTERVAL] }
    pub fn rule(&mut self, cond: u32, var: i32, func: RuleFn, deps: &[usize]) {
        let mut d = [-1i32; 5];
        for (i, &x) in deps.iter().enumerate() { d[i] = x as i32 }
        self.rules.push(Rule { cond, var, func, deps: d });
    }
    /// snd_pcm_hw_constraint_integer
    pub fn integer(&mut self, k: usize) { let _ = self.iv(k).refine(&Interval { integer: true, ..Interval::any() }); }
    /// snd_pcm_hw_constraint_minmax
    pub fn minmax(&mut self, k: usize, min: u32, max: u32) { let _ = self.iv(k).refine(&Interval::range(min, max, false)); }
    pub fn mask(&mut self, k: usize, m: &Mask) { let _ = self.masks[k].refine(m); }

    /// snd_pcm_hw_constraints_init: everything open, the standard rules.
    pub fn init() -> Constraints {
        let mut c = Constraints { masks: [Mask::any(); NMASK], intervals: [Interval::any(); NINTERVAL], rules: Vec::with_capacity(24) };
        for k in [CHANNELS, BUFFER_SIZE, BUFFER_BYTES, SAMPLE_BITS, FRAME_BITS] { c.iv(k).integer = true; }
        use RuleFn::*;
        c.rule(0, FORMAT as i32, Format, &[SAMPLE_BITS]);
        c.rule(0, SAMPLE_BITS as i32, SampleBits, &[FORMAT, SAMPLE_BITS]);
        c.rule(0, SAMPLE_BITS as i32, Div, &[FRAME_BITS, CHANNELS]);
        c.rule(0, FRAME_BITS as i32, Mul, &[SAMPLE_BITS, CHANNELS]);
        c.rule(0, FRAME_BITS as i32, MulKDiv(8), &[PERIOD_BYTES, PERIOD_SIZE]);
        c.rule(0, FRAME_BITS as i32, MulKDiv(8), &[BUFFER_BYTES, BUFFER_SIZE]);
        c.rule(0, CHANNELS as i32, Div, &[FRAME_BITS, SAMPLE_BITS]);
        c.rule(0, RATE as i32, MulKDiv(1000000), &[PERIOD_SIZE, PERIOD_TIME]);
        c.rule(0, RATE as i32, MulKDiv(1000000), &[BUFFER_SIZE, BUFFER_TIME]);
        c.rule(0, PERIODS as i32, Div, &[BUFFER_SIZE, PERIOD_SIZE]);
        c.rule(0, PERIOD_SIZE as i32, Div, &[BUFFER_SIZE, PERIODS]);
        c.rule(0, PERIOD_SIZE as i32, MulKDiv(8), &[PERIOD_BYTES, FRAME_BITS]);
        c.rule(0, PERIOD_SIZE as i32, MulDivK(1000000), &[PERIOD_TIME, RATE]);
        c.rule(0, BUFFER_SIZE as i32, Mul, &[PERIOD_SIZE, PERIODS]);
        c.rule(0, BUFFER_SIZE as i32, MulKDiv(8), &[BUFFER_BYTES, FRAME_BITS]);
        c.rule(0, BUFFER_SIZE as i32, MulDivK(1000000), &[BUFFER_TIME, RATE]);
        c.rule(0, PERIOD_BYTES as i32, MulDivK(8), &[PERIOD_SIZE, FRAME_BITS]);
        c.rule(0, BUFFER_BYTES as i32, MulDivK(8), &[BUFFER_SIZE, FRAME_BITS]);
        c.rule(0, PERIOD_TIME as i32, MulKDiv(1000000), &[PERIOD_SIZE, RATE]);
        c.rule(0, BUFFER_TIME as i32, MulKDiv(1000000), &[BUFFER_SIZE, RATE]);
        c
    }

    /// snd_pcm_hw_constraints_complete: the hardware's limits. `buffer_bytes_max`
    /// is the substream's preallocated-buffer limit.
    pub fn complete(&mut self, hw: &Hw, buffer_bytes_max: u32) {
        let mut access = Mask::none();
        if hw.info & INFO_INTERLEAVED != 0 { access.set(ACCESS_RW_INTERLEAVED) }
        if hw.info & INFO_NONINTERLEAVED != 0 { access.set(ACCESS_RW_NONINTERLEAVED) }
        if hw.info & INFO_MMAP != 0 {
            if hw.info & INFO_INTERLEAVED != 0 { access.set(ACCESS_MMAP_INTERLEAVED) }
            if hw.info & INFO_NONINTERLEAVED != 0 { access.set(ACCESS_MMAP_NONINTERLEAVED) }
            if hw.info & INFO_COMPLEX != 0 { access.set(ACCESS_MMAP_COMPLEX) }
        }
        self.mask(ACCESS, &access);
        self.mask(FORMAT, &Mask::from_bits(hw.formats));
        self.rule(0, -1, RuleFn::Subformats(hw.subformats), &[SUBFORMAT, FORMAT]);
        self.minmax(CHANNELS, hw.channels_min, hw.channels_max);
        self.minmax(RATE, hw.rate_min, hw.rate_max);
        self.minmax(PERIOD_BYTES, hw.period_bytes_min, hw.period_bytes_max);
        self.minmax(PERIODS, hw.periods_min, hw.periods_max);
        self.minmax(BUFFER_BYTES, hw.period_bytes_min, hw.buffer_bytes_max);
        self.rule(0, BUFFER_BYTES as i32, RuleFn::BufferBytesMax(buffer_bytes_max), &[BUFFER_BYTES]);
        if hw.rates & (RATE_KNOT | RATE_CONTINUOUS) == 0 {
            self.rule(0, RATE as i32, RuleFn::Rate(hw.rates), &[RATE]);
        }
        self.integer(PERIOD_SIZE);
    }
}

fn apply(rule: &Rule, p: &mut HwParams) -> KResult<bool> {
    let dep = |i: usize| rule.deps[i] as usize;
    let var = rule.var as usize;
    let t = match rule.func {
        RuleFn::Mul => i_mul(p.iv(dep(0)), p.iv(dep(1))),
        RuleFn::Div => i_div(p.iv(dep(0)), p.iv(dep(1))),
        RuleFn::MulDivK(k) => i_muldivk(p.iv(dep(0)), p.iv(dep(1)), k),
        RuleFn::MulKDiv(k) => i_mulkdiv(p.iv(dep(0)), k, p.iv(dep(1))),
        RuleFn::Format => {
            let i = *p.iv(dep(0));
            let mut m = Mask::any();
            for k in 0..=FORMAT_LAST {
                if !p.masks[FORMAT].test(k) { continue }
                let Some(bits) = phys_width(k) else { continue };
                if bits < i.min || bits > i.max { m.reset(k) }
            }
            return p.masks[FORMAT].refine(&m);
        }
        RuleFn::SampleBits => {
            let mut t = Interval { min: u32::MAX, max: 0, openmin: false, openmax: false, integer: true, empty: false };
            for k in 0..=FORMAT_LAST {
                if !p.masks[FORMAT].test(k) { continue }
                let Some(bits) = phys_width(k) else { continue };
                t.min = t.min.min(bits);
                t.max = t.max.max(bits);
            }
            t
        }
        RuleFn::Rate(rates) => return p.iv_mut(var).list(&KNOWN_RATES, rates),
        RuleFn::BufferBytesMax(max) => Interval::range(0, max, true),
        RuleFn::Subformats(sub) => {
            let mut m = Mask::none();
            m.set(SUBFORMAT_STD);
            for k in 0..=FORMAT_LAST {
                if !p.masks[FORMAT].test(k) { continue }
                if k == FORMAT_S32_LE && sub != 0 { m.0[0] |= sub }
                else if linear(k) { m.set(SUBFORMAT_MSBITS_MAX) }
            }
            return p.masks[SUBFORMAT].refine(&m);
        }
    };
    p.iv_mut(var).refine(&t)
}

/// snd_pcm_hw_refine: narrow `p` to what the constraints and rules allow.
pub fn refine(c: &Constraints, p: &mut HwParams) -> KResult<()> {
    p.info = 0;
    p.fifo_size = 0;
    if p.rmask & (1 << SAMPLE_BITS) != 0 { p.msbits = 0; }
    if p.rmask & (1 << RATE) != 0 { p.rate_num = 0; p.rate_den = 0; }
    // constrain_mask_params
    for k in 0..=LAST_MASK {
        if p.masks[k].empty() { return Err(EINVAL) }
        if p.rmask & (1 << k) == 0 { continue }
        if p.masks[k].refine(&c.masks[k])? { p.cmask |= 1 << k; }
    }
    // constrain_interval_params
    for k in FIRST_INTERVAL..=LAST_INTERVAL {
        if p.iv(k).empty { return Err(EINVAL) }
        if p.rmask & (1 << k) == 0 { continue }
        let lim = c.intervals[k - FIRST_INTERVAL];
        if p.iv_mut(k).refine(&lim)? { p.cmask |= 1 << k; }
    }
    // constrain_params_by_rules
    let mut rstamps = alloc::vec![0u32; c.rules.len()];
    let mut vstamps = [0u32; LAST_INTERVAL + 1];
    for (k, v) in vstamps.iter_mut().enumerate() { *v = (p.rmask & (1 << k) != 0) as u32; }
    let mut stamp = 2u32;
    loop {
        let mut again = false;
        for (k, r) in c.rules.iter().enumerate() {
            if r.cond != 0 && r.cond & p.flags == 0 { continue }
            let mut d = 0;
            while r.deps[d] >= 0 {
                if vstamps[r.deps[d] as usize] > rstamps[k] { break }
                d += 1;
            }
            if r.deps[d] < 0 { continue }
            let changed = apply(r, p)?;
            if changed && r.var >= 0 {
                p.cmask |= 1 << r.var;
                vstamps[r.var as usize] = stamp;
                again = true;
            }
            rstamps[k] = stamp;
            stamp += 1;
        }
        if !again { break }
    }
    p.rmask = 0;
    Ok(())
}

/// fixup_unreferenced_params: msbits, rate_num/den, fifo_size, info, sync id.
pub fn fixup(hw: &Hw, card: u32, p: &mut HwParams) -> KResult<()> {
    if p.msbits == 0 {
        let i = *p.iv(SAMPLE_BITS);
        if i.single() { p.msbits = i.value(); }
        if p.masks[FORMAT].single() { p.msbits = width(p.masks[FORMAT].min()).unwrap_or(0); }
    }
    if p.msbits != 0 && p.masks[FORMAT].single() {
        let f = p.masks[FORMAT].min();
        if linear(f) && width(f) != Some(p.msbits) {
            p.masks[SUBFORMAT].reset(SUBFORMAT_MSBITS_MAX);
            if p.masks[SUBFORMAT].empty() { return Err(EINVAL) }
        }
    }
    if p.rate_den == 0 && p.iv(RATE).single() {
        p.rate_num = p.iv(RATE).value();
        p.rate_den = 1;
    }
    if p.fifo_size == 0 && p.masks[FORMAT].single() && p.iv(CHANNELS).single() {
        // snd_pcm_lib_ioctl_fifo_size
        p.fifo_size = hw.fifo_size as u64;
        if hw.info & INFO_FIFO_IN_FRAMES == 0 {
            let fb = phys_width(p.masks[FORMAT].min()).unwrap_or(0) as u64 * p.iv(CHANNELS).value() as u64 / 8;
            if fb > 0 { p.fifo_size /= fb; }
        }
    }
    if p.info == 0 {
        p.info = hw.info & !(INFO_FIFO_IN_FRAMES | INFO_DRAIN_TRIGGER);
    }
    // snd_pcm_lib_ioctl_sync_id (std_sync_id): card number, then 12 x 0xff
    p.sync[..4].copy_from_slice(&card.to_le_bytes());
    p.sync[4..].fill(0xff);
    Ok(())
}

/// snd_pcm_hw_params_choose: fix every parameter in Linux's order (first
/// access, format, subformat, min channels, rate and period time, max buffer
/// size, min tick time), re-refining after each step.
pub fn choose(c: &Constraints, p: &mut HwParams) -> KResult<()> {
    for v in [ACCESS, FORMAT, SUBFORMAT, CHANNELS, RATE, PERIOD_TIME, BUFFER_SIZE, TICK_TIME] {
        let changed = if v <= LAST_MASK {
            if v == BUFFER_SIZE { p.masks[v].refine_last()? } else { p.masks[v].refine_first()? }
        } else if v == BUFFER_SIZE { p.iv_mut(v).refine_last()? } else { p.iv_mut(v).refine_first()? };
        if changed { p.cmask |= 1 << v; p.rmask |= 1 << v; }
        if p.rmask != 0 { refine(c, p)?; }
        p.single_value(v)?;
    }
    Ok(())
}
