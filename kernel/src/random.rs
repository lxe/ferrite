//! Kernel CSPRNG: ChaCha20 with fast key erasure and periodic reseeding from
//! hardware entropy (RDSEED / RDRAND when available) mixed with CPU/TSC timing
//! jitter and asynchronous event entropy.
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::arch::cpu;
use crate::sync::SpinLock;

const RESEED_BYTES: u64 = 64 * 1024;           // reseed every 64 KiB generated
const RESEED_INTERVAL_NS: u64 = 60_000_000_000; // or every 60 seconds

static HAS_RDRAND: AtomicBool = AtomicBool::new(false);
static HAS_RDSEED: AtomicBool = AtomicBool::new(false);
static EVENT_POOL: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

struct Rng {
    key: [u32; 8],
    ctr: u64,
    bytes_since_reseed: u64,
    last_reseed_ns: u64,
}
static RNG: SpinLock<Rng> = SpinLock::new(Rng {
    key: [0; 8],
    ctr: 0,
    bytes_since_reseed: 0,
    last_reseed_ns: 0,
});

/// Fold asynchronous hardware/event timing into the lock-free entropy accumulator.
#[inline]
pub fn mix_entropy(sample: u64) {
    let t = cpu::rdtsc();
    let mix = sample.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ t.rotate_left(17);
    let prev = EVENT_POOL.load(Ordering::Relaxed);
    EVENT_POOL.store(prev.rotate_left(13) ^ mix, Ordering::Relaxed);
}

fn hw_rand64() -> u64 {
    if HAS_RDSEED.load(Ordering::Relaxed) {
        for _ in 0..16 {
            let mut v: u64 = 0;
            let ok: u8;
            unsafe { core::arch::asm!("rdseed {}; setc {}", out(reg) v, out(reg_byte) ok, options(nomem, nostack)) };
            if ok != 0 { return v }
        }
    }
    if HAS_RDRAND.load(Ordering::Relaxed) {
        for _ in 0..16 {
            let mut v: u64 = 0;
            let ok: u8;
            unsafe { core::arch::asm!("rdrand {}; setc {}", out(reg) v, out(reg_byte) ok, options(nomem, nostack)) };
            if ok != 0 { return v }
        }
    }
    0
}

/// Collect a 64-bit word from CPU/TSC micro-architectural timing jitter so the
/// CSPRNG never relies solely on RDSEED/RDRAND microcode.
fn jitter64() -> u64 {
    let mut acc = EVENT_POOL.load(Ordering::Relaxed) ^ cpu::rdtsc();
    let mut prev = cpu::rdtsc();
    for i in 0..32u32 {
        cpu::pause();
        let now = cpu::rdtsc();
        let delta = now.wrapping_sub(prev);
        prev = now;
        acc = acc.rotate_left(7) ^ delta.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ (i as u64);
    }
    EVENT_POOL.store(acc.rotate_left(29) ^ prev, Ordering::Relaxed);
    acc
}

fn reseed_locked(r: &mut Rng, now_ns: u64) {
    // Mix existing key state with fresh hardware entropy + TSC jitter through ChaCha20
    for i in 0..4 {
        let ent = hw_rand64() ^ jitter64();
        r.key[2 * i] ^= ent as u32;
        r.key[2 * i + 1] ^= (ent >> 32) as u32;
    }
    let k = block(&r.key, r.ctr);
    r.ctr = r.ctr.wrapping_add(1);
    r.key.copy_from_slice(&k[..8]);
    r.bytes_since_reseed = 0;
    r.last_reseed_ns = now_ns;
}

pub fn init() {
    let (_, _, ecx1, _) = cpu::cpuid(1, 0);
    let (_, ebx7, _, _) = cpu::cpuid(7, 0);
    HAS_RDRAND.store((ecx1 & (1 << 30)) != 0, Ordering::Relaxed);
    HAS_RDSEED.store((ebx7 & (1 << 18)) != 0, Ordering::Relaxed);
    let now_ns = crate::time::now();
    let mut r = RNG.lock();
    reseed_locked(&mut r, now_ns);
    reseed_locked(&mut r, now_ns);
}

#[inline(always)]
fn qr(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]); s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]); s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]); s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]); s[b] = (s[b] ^ s[c]).rotate_left(7);
}

fn block(key: &[u32; 8], ctr: u64) -> [u32; 16] {
    let mut s = [
        0x61707865, 0x3320646e, 0x79622d32, 0x6b206574,
        key[0], key[1], key[2], key[3], key[4], key[5], key[6], key[7],
        ctr as u32, (ctr >> 32) as u32, 0, 0,
    ];
    let init = s;
    for _ in 0..10 {
        qr(&mut s, 0, 4, 8, 12); qr(&mut s, 1, 5, 9, 13); qr(&mut s, 2, 6, 10, 14); qr(&mut s, 3, 7, 11, 15);
        qr(&mut s, 0, 5, 10, 15); qr(&mut s, 1, 6, 11, 12); qr(&mut s, 2, 7, 8, 13); qr(&mut s, 3, 4, 9, 14);
    }
    for i in 0..16 { s[i] = s[i].wrapping_add(init[i]); }
    s
}

pub fn fill(out: &mut [u8]) {
    let now_ns = crate::time::now();
    let mut r = RNG.lock();
    if r.bytes_since_reseed >= RESEED_BYTES
        || now_ns.saturating_sub(r.last_reseed_ns) >= RESEED_INTERVAL_NS
    {
        reseed_locked(&mut r, now_ns);
    }
    let mut off = 0;
    while off < out.len() {
        let b = block(&r.key, r.ctr);
        r.ctr = r.ctr.wrapping_add(1);
        let bytes: [u8; 64] = unsafe { core::mem::transmute(b) };
        let n = (out.len() - off).min(64);
        out[off..off + n].copy_from_slice(&bytes[..n]);
        off += n;
        r.bytes_since_reseed = r.bytes_since_reseed.saturating_add(n as u64);
        if r.bytes_since_reseed >= RESEED_BYTES {
            reseed_locked(&mut r, now_ns);
        }
    }
    // Fast key erasure after every call (forward secrecy)
    let k = block(&r.key, r.ctr);
    r.ctr = r.ctr.wrapping_add(1);
    r.key.copy_from_slice(&k[..8]);
}
