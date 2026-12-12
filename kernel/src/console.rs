//! Kernel console: COM1 16550 UART (probed safely for bare metal), early boot
//! log capture for `fbcon`, port 0x80 POST checkpoints, and a warm-reset
//! persistent RAM log ring at physical 0x80000 (512 KiB..576 KiB).
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};
use crate::arch::cpu::{inb, outb};
use crate::sync::SpinLock;
use crate::task::wait::WaitQueue;

const COM1: u16 = 0x3F8;
/// 32 KiB async serial TX ring: absorbs kernel log bursts (e.g. NVRM teardown)
/// without stalling callers or holding IRQs off at 115200 baud on bare metal.
const TX_RING_LEN: usize = 32768;
static COM1_PRESENT: AtomicBool = AtomicBool::new(true);
static TX_ASYNC: AtomicBool = AtomicBool::new(false);
static TX_PENDING: AtomicBool = AtomicBool::new(false);
static TX_WQ: WaitQueue = WaitQueue::new();

/// Write a POST checkpoint byte to I/O port 0x80 (useful on bare-metal motherboards).
#[inline]
pub fn port80(code: u8) {
    unsafe { outb(0x80, code); }
}

pub fn init() {
    unsafe {
        // Probe 16550 scratch register (0x3FF) so missing/disabled UARTs on bare metal never hang.
        outb(COM1 + 7, 0xA5);
        let probe = inb(COM1 + 7);
        let lsr = inb(COM1 + 5);
        if probe != 0xA5 || lsr == 0xFF {
            COM1_PRESENT.store(false, Ordering::Relaxed);
            return;
        }
        outb(COM1 + 1, 0x00); // no interrupts yet
        outb(COM1 + 3, 0x80); // DLAB
        outb(COM1, 0x01);     // 115200
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03); // 8N1
        outb(COM1 + 2, 0xC7); // FIFO on, clear, 14-byte threshold
        outb(COM1 + 4, 0x0B); // DTR RTS OUT2
    }
    COM1_PRESENT.store(true, Ordering::Relaxed);
}

#[inline]
pub fn putb(b: u8) {
    if !COM1_PRESENT.load(Ordering::Relaxed) { return }
    unsafe {
        let mut spins = 0u32;
        while inb(COM1 + 5) & 0x20 == 0 {
            spins += 1;
            if spins > 8192 { return }
            core::hint::spin_loop();
        }
        outb(COM1, b);
    }
}

// ---- Warm-reset persistent RAM log ring (physical 0x80000, 64 KiB) ----
// Sits in conventional RAM (< 0x9E000 EBDA, > 0x8000 AP trampoline), reserved by bootinfo.
const RING_PA: u64 = 0x0008_0000;
const RING_MAGIC_V2: u64 = 0x4645_5252_4954_4532; // "FERRITE2"
const RING_MAGIC: u64 = 0x4645_5252_4954_4533; // "FERRITE3"
const RING_DATA_LEN: usize = 65536 - 24;

#[repr(C)]
struct RamLogRing {
    magic: u64,
    write_pos: u32,
    panicked: u32,
    total_len: u64,
    data: [u8; RING_DATA_LEN],
}

static RING_READY: AtomicBool = AtomicBool::new(false);

fn ring_ptr() -> *mut RamLogRing {
    crate::mm::p2v(RING_PA) as *mut RamLogRing
}

/// Inspect the warm-reset RAM log ring: if a previous boot panicked, return the
/// trailing bytes to display on `fbcon`, then reset and seed the ring with
/// the early boot log. Transition under the console lock so no log is lost
/// between early capture and ring initialization.
pub fn init_ram_ring() -> (alloc::vec::Vec<u8>, alloc::vec::Vec<u8>) {
    let mut g = LOCK.lock();
    g.active = false;
    let early = g.buf[..g.len].to_vec();
    let mut prev = alloc::vec::Vec::new();
    unsafe {
        let r = &mut *ring_ptr();
        // V2 used a 32-bit length at byte 12 and panic flag at byte 16.
        // V3 keeps the data at byte 24 and extends the length to 64 bits,
        // so a long-running netconsole reader cannot get stuck at 4 GiB.
        let (len, panicked) = match r.magic {
            RING_MAGIC => (r.total_len, r.panicked),
            RING_MAGIC_V2 => (r.panicked as u64, r.total_len as u32),
            _ => (0, 0),
        };
        if panicked != 0 && len > 0 {
            let valid = (len as usize).min(RING_DATA_LEN);
            let show = valid.min(2048);
            let end = (r.write_pos as usize) % RING_DATA_LEN;
            let start = (end + RING_DATA_LEN - show) % RING_DATA_LEN;
            prev.reserve(show);
            for i in 0..show {
                prev.push(r.data[(start + i) % RING_DATA_LEN]);
            }
        }
        r.magic = RING_MAGIC;
        r.write_pos = 0;
        r.total_len = 0;
        r.panicked = 0;
    }
    RING_READY.store(true, Ordering::Release);
    ring_append(&early);
    (early, prev)
}

fn ring_append(bytes: &[u8]) {
    if !RING_READY.load(Ordering::Acquire) { return }
    unsafe {
        let r = &mut *ring_ptr();
        let mut pos = (r.write_pos as usize) % RING_DATA_LEN;
        for &b in bytes {
            r.data[pos] = b;
            pos += 1;
            if pos == RING_DATA_LEN { pos = 0; }
        }
        r.write_pos = pos as u32;
        r.total_len = r.total_len.saturating_add(bytes.len() as u64);
    }
}

pub fn mark_ram_ring_panic() {
    if !RING_READY.load(Ordering::Acquire) { return }
    unsafe { (*ring_ptr()).panicked = 1; }
}

/// Snapshot the kernel log ring for `/proc/kmsg` and boot telemetry dumps.
pub fn kmsg_snapshot() -> alloc::vec::Vec<u8> {
    if !RING_READY.load(Ordering::Acquire) { return alloc::vec::Vec::new(); }
    let _g = LOCK.lock();
    let mut out = alloc::vec::Vec::new();
    unsafe {
        let r = &*ring_ptr();
        if r.magic != RING_MAGIC || r.total_len == 0 { return out; }
        let valid = (r.total_len as usize).min(RING_DATA_LEN);
        let end = (r.write_pos as usize) % RING_DATA_LEN;
        let start = (end + RING_DATA_LEN - valid) % RING_DATA_LEN;
        out.reserve(valid);
        for i in 0..valid {
            out.push(r.data[(start + i) % RING_DATA_LEN]);
        }
    }
    out
}

/// Read one complete line (or a full MTU-sized chunk) from the RAM log.
/// The cursor counts bytes consumed since boot. If the reader falls behind,
/// resume at the oldest byte still retained in the ring. Never block a
/// caller holding the network stack lock: console rendering can itself log
/// or be interrupted by a panic.
pub fn kmsg_line(cursor: u64, out: &mut [u8]) -> Option<(u64, usize)> {
    if !RING_READY.load(Ordering::Acquire) { return None }
    let _g = LOCK.try_lock()?;
    let r = unsafe { &*ring_ptr() };
    let cursor = cursor.max(r.total_len.saturating_sub(RING_DATA_LEN as u64));
    let avail = r.total_len.saturating_sub(cursor) as usize;
    let start = (r.write_pos as usize + RING_DATA_LEN - avail) % RING_DATA_LEN;
    for i in 0..avail.min(out.len()) {
        out[i] = r.data[(start + i) % RING_DATA_LEN];
        if out[i] == b'\n' || i + 1 == out.len() {
            return Some((cursor + i as u64 + 1, i + 1));
        }
    }
    None
}

/// Raw bytes, no newline translation (the tty layer does OPOST).
pub fn write_raw(buf: &[u8]) {
    let need_wake = {
        let mut g = LOCK.lock();
        for &b in buf { g.tx_byte(b); }
        g.finish_tx()
    };
    if need_wake { wake_tx(); }
    if crate::fb::fbcon_active() { crate::fb::fbcon_write(buf); }
}

/// Start the background COM1 TX drainer once `task::kthread::init()` has run.
/// Before this (early boot) and during `PANIC_MODE`, serial writes stay synchronous.
pub fn start_tx_kthread() {
    if !COM1_PRESENT.load(Ordering::Relaxed) { return }
    TX_ASYNC.store(true, Ordering::Release);
    crate::task::kthread::spawn("serial_tx", serial_tx_loop);
}

/// Synchronously drain any buffered async COM1 bytes (bounded to 250 ms) before
/// poweroff, reboot, or kexec so trailing log lines are never lost.
pub fn flush_serial() {
    {
        let _g = LOCK.lock();
        TX_ASYNC.store(false, Ordering::Release);
    }
    if !COM1_PRESENT.load(Ordering::Relaxed) || PANIC_MODE.load(Ordering::Relaxed) {
        return;
    }
    let deadline = crate::time::now().saturating_add(250_000_000);
    loop {
        let b = {
            let mut g = LOCK.lock();
            g.tx_pop()
        };
        let Some(b) = b else { break };
        putb(b);
        if crate::time::now() >= deadline { break }
    }
}

#[inline]
fn wake_tx() {
    if !PANIC_MODE.load(Ordering::Relaxed) && !crate::arch::smp::is_panicking() {
        TX_WQ.wake_one();
    }
}

fn serial_tx_loop() {
    loop {
        crate::task::wait::wait_uninterruptible(&[&TX_WQ], || {
            if TX_PENDING.load(Ordering::Acquire)
                || PANIC_MODE.load(Ordering::Relaxed)
                || !TX_ASYNC.load(Ordering::Acquire)
            {
                Some(())
            } else {
                None
            }
        });
        loop {
            if PANIC_MODE.load(Ordering::Relaxed) || !TX_ASYNC.load(Ordering::Acquire) {
                return;
            }
            let more = {
                let mut g = LOCK.lock();
                if !TX_ASYNC.load(Ordering::Acquire) { return }
                let rem = g.drain_tx_nonblocking(8);
                if !rem {
                    TX_PENDING.store(false, Ordering::Release);
                }
                rem
            };
            if !more { break }
            // 16 bytes at 115200 baud (8N1) takes ~1.39 ms to clock out.
            // Sleep 1 ms with IRQs enabled instead of busy-polling the UART.
            let dl = crate::time::now().saturating_add(1_000_000);
            let _ = crate::task::wait::wait_uninterruptible_until(&[&TX_WQ], dl, || {
                if PANIC_MODE.load(Ordering::Relaxed) || !TX_ASYNC.load(Ordering::Acquire) {
                    Some(())
                } else {
                    None
                }
            });
        }
    }
}

pub fn rx_ready() -> bool {
    COM1_PRESENT.load(Ordering::Relaxed) && unsafe { inb(COM1 + 5) & 1 != 0 }
}
pub fn rx_byte() -> u8 { unsafe { inb(COM1) } }
pub fn enable_rx_irq() {
    if COM1_PRESENT.load(Ordering::Relaxed) {
        unsafe { outb(COM1 + 1, 0x01) }
    }
}

struct EarlyBuf {
    buf: [u8; 8192],
    len: usize,
    active: bool,
    fb_line: [u8; 512],
    fb_line_len: usize,
    tx_buf: [u8; TX_RING_LEN],
    tx_head: usize,
    tx_len: usize,
}
impl EarlyBuf {
    #[inline]
    fn tx_byte(&mut self, b: u8) {
        if !COM1_PRESENT.load(Ordering::Relaxed) { return }
        if !TX_ASYNC.load(Ordering::Acquire) || PANIC_MODE.load(Ordering::Relaxed) {
            putb(b);
            return;
        }
        if self.tx_len < TX_RING_LEN {
            let tail = (self.tx_head + self.tx_len) % TX_RING_LEN;
            self.tx_buf[tail] = b;
            self.tx_len += 1;
        }
    }
    #[inline]
    fn tx_pop(&mut self) -> Option<u8> {
        if self.tx_len == 0 { return None }
        let b = self.tx_buf[self.tx_head];
        self.tx_head = (self.tx_head + 1) % TX_RING_LEN;
        self.tx_len -= 1;
        Some(b)
    }
    /// Non-blocking 16550A FIFO burst: writes up to `max_bursts * 16` bytes while
    /// LSR.THRE is already set and returns immediately without spinning if busy.
    /// In QEMU (instant THRE=1) normal lines drain completely inline; on bare
    /// metal (115200 baud) one 16-byte FIFO fill runs in ~16 us and the rest
    /// drains asynchronously in `serial_tx`.
    fn drain_tx_nonblocking(&mut self, max_bursts: usize) -> bool {
        if !COM1_PRESENT.load(Ordering::Relaxed) || self.tx_len == 0 {
            return false;
        }
        for _ in 0..max_bursts {
            if self.tx_len == 0 { break }
            if unsafe { inb(COM1 + 5) & 0x20 } == 0 { break }
            for _ in 0..16 {
                let Some(b) = self.tx_pop() else { break };
                unsafe { outb(COM1, b) };
            }
        }
        self.tx_len > 0
    }
    /// Drain what fits without blocking and report whether `serial_tx` must be woken.
    #[inline]
    fn finish_tx(&mut self) -> bool {
        if !TX_ASYNC.load(Ordering::Acquire) || PANIC_MODE.load(Ordering::Relaxed) {
            return false;
        }
        if self.drain_tx_nonblocking(32) {
            !TX_PENDING.swap(true, Ordering::AcqRel)
        } else {
            false
        }
    }
}
static LOCK: SpinLock<EarlyBuf> = SpinLock::new(EarlyBuf {
    buf: [0; 8192],
    len: 0,
    active: true,
    fb_line: [0; 512],
    fb_line_len: 0,
    tx_buf: [0; TX_RING_LEN],
    tx_head: 0,
    tx_len: 0,
});
static PANIC_MODE: AtomicBool = AtomicBool::new(false);

/// Emit plain text to COM1 serial + RAM log ring, and pre-styled ANSI directly to `fbcon`.
pub fn write_plain_and_styled(plain: &str, styled_fbcon: &str) {
    let need_wake = {
        let mut g = LOCK.lock();
        let bytes = plain.as_bytes();
        for &b in bytes {
            if b == b'\n' { g.tx_byte(b'\r'); }
            g.tx_byte(b);
        }
        ring_append(bytes);
        if g.active {
            let len = g.len;
            let rem = g.buf.len() - len;
            let n = bytes.len().min(rem);
            g.buf[len..len + n].copy_from_slice(&bytes[..n]);
            g.len = len + n;
        } else if crate::fb::fbcon_active() && (!crate::klog::is_quiet() || PANIC_MODE.load(Ordering::Relaxed)) {
            // Flush any partial buffered line before emitting a section header
            if g.fb_line_len > 0 {
                let n = g.fb_line_len;
                g.fb_line_len = 0;
                crate::fb::fbcon_write(&g.fb_line[..n]);
                crate::fb::fbcon_write(b"\r\n");
            }
            crate::fb::fbcon_write(styled_fbcon.as_bytes());
        }
        g.finish_tx()
    };
    if need_wake { wake_tx(); }
}

struct Con<'a>(&'a mut EarlyBuf);
impl Con<'_> {
    fn fb_push_chunk(&mut self, chunk: &[u8]) {
        let rem = self.0.fb_line.len() - self.0.fb_line_len;
        let n = chunk.len().min(rem);
        self.0.fb_line[self.0.fb_line_len..self.0.fb_line_len + n].copy_from_slice(&chunk[..n]);
        self.0.fb_line_len += n;
    }
    fn fb_flush_line(&mut self) {
        let n = self.0.fb_line_len;
        self.0.fb_line_len = 0;
        if PANIC_MODE.load(Ordering::Relaxed) {
            crate::fb::fbcon_write(&self.0.fb_line[..n]);
            crate::fb::fbcon_write(b"\r\n");
            return;
        }
        if let Ok(line) = core::str::from_utf8(&self.0.fb_line[..n]) {
            if let Some(styled) = crate::klog::render_fbcon_line(line) {
                crate::fb::fbcon_write(styled.as_bytes());
            }
        } else {
            crate::fb::fbcon_write(&self.0.fb_line[..n]);
            crate::fb::fbcon_write(b"\r\n");
        }
    }
}
impl Write for Con<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let fb_on = crate::fb::fbcon_active();
        let mut start = 0usize;
        let bytes = s.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                self.0.tx_byte(b'\r');
                self.0.tx_byte(b'\n');
                let chunk = &bytes[start..i];
                if self.0.active {
                    let rem = self.0.buf.len() - self.0.len;
                    let n = chunk.len().min(rem);
                    self.0.buf[self.0.len..self.0.len + n].copy_from_slice(&chunk[..n]);
                    self.0.len += n;
                    if self.0.len + 2 <= self.0.buf.len() {
                        self.0.buf[self.0.len] = b'\r';
                        self.0.buf[self.0.len + 1] = b'\n';
                        self.0.len += 2;
                    }
                }
                if fb_on {
                    self.fb_push_chunk(chunk);
                    self.fb_flush_line();
                }
                start = i + 1;
            } else {
                self.0.tx_byte(b);
            }
        }
        if start < bytes.len() {
            let tail = &bytes[start..];
            if self.0.active {
                let rem = self.0.buf.len() - self.0.len;
                let n = tail.len().min(rem);
                self.0.buf[self.0.len..self.0.len + n].copy_from_slice(&tail[..n]);
                self.0.len += n;
            }
            if fb_on {
                if PANIC_MODE.load(Ordering::Relaxed) {
                    crate::fb::fbcon_write(tail);
                } else {
                    self.fb_push_chunk(tail);
                }
            }
        }
        ring_append(bytes);
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments) {
    let need_wake = {
        let mut g = LOCK.lock();
        let _ = Con(&mut g).write_fmt(args);
        g.finish_tx()
    };
    if need_wake { wake_tx(); }
}
pub unsafe fn force_unlock() {
    PANIC_MODE.store(true, Ordering::Release);
    TX_ASYNC.store(false, Ordering::Release);
    unsafe { LOCK.force_unlock() }
}

#[macro_export]
macro_rules! print { ($($a:tt)*) => { $crate::console::_print(format_args!($($a)*)) } }
#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($a:tt)*) => { $crate::console::_print(format_args!("{}\n", format_args!($($a)*))) };
}
