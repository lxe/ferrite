//! Linear framebuffer driver (`/dev/fb0`) + full VT102/`TERM=linux` framebuffer console (`fbcon`).
//!
//! Backends (checked in order):
//! 1. UEFI GOP framebuffer passed via cmdline `efifb=<phys>,<width>,<height>,<stride>`
//!    (bare-metal RTX 5090 / OVMF). Auto-enables `fbcon` and 2x font scaling on >=2560px displays.
//! 2. Bochs VBE (`1234:1111`, QEMU `-vga std`) configured to 1280x800x32 (PAT write-combining).
use alloc::boxed::Box;
use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::errno::*;
use crate::fs::{self, dev::mkdev, File, Inode, IoBuf, IoSrc, Stat, S_IFCHR};
use crate::mm::{paging, uaccess};
use crate::sync::{Once, SpinLock};

const VBE_IOPORT_INDEX: u16 = 0x01CE;
const VBE_IOPORT_DATA: u16 = 0x01CF;
const VBE_INDEX_ID: u16 = 0;
const VBE_INDEX_XRES: u16 = 1;
const VBE_INDEX_YRES: u16 = 2;
const VBE_INDEX_BPP: u16 = 3;
const VBE_INDEX_ENABLE: u16 = 4;
const VBE_INDEX_VIRT_WIDTH: u16 = 6;
const VBE_INDEX_VIRT_HEIGHT: u16 = 7;
const VBE_INDEX_X_OFFSET: u16 = 8;
const VBE_INDEX_Y_OFFSET: u16 = 9;
const VBE_ENABLED: u16 = 0x01;
const VBE_LFB_ENABLED: u16 = 0x40;

const VBE_WIDTH: u32 = 1280;
const VBE_HEIGHT: u32 = 800;
const VBE_BPP: u32 = 32;

const FBIOGET_VSCREENINFO: u32 = 0x4600;
const FBIOPUT_VSCREENINFO: u32 = 0x4601;
const FBIOGET_FSCREENINFO: u32 = 0x4602;
const FBIOPAN_DISPLAY: u32 = 0x4606;
const FBIOBLANK: u32 = 0x4611;

#[inline]
unsafe fn outw(port: u16, val: u16) {
    unsafe { asm!("out dx, ax", in("dx") port, in("ax") val, options(nomem, nostack, preserves_flags)) };
}
#[inline]
unsafe fn inw(port: u16) -> u16 {
    let v: u16;
    unsafe { asm!("in ax, dx", out("ax") v, in("dx") port, options(nomem, nostack, preserves_flags)) };
    v
}
unsafe fn vbe_write(idx: u16, val: u16) {
    unsafe { outw(VBE_IOPORT_INDEX, idx); outw(VBE_IOPORT_DATA, val); }
}
unsafe fn vbe_read(idx: u16) -> u16 {
    unsafe { outw(VBE_IOPORT_INDEX, idx); inw(VBE_IOPORT_DATA) }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FbBitfield { offset: u32, length: u32, msb_right: u32 }

#[repr(C)]
#[derive(Clone, Copy)]
struct FbVarScreeninfo {
    xres: u32, yres: u32,
    xres_virtual: u32, yres_virtual: u32,
    xoffset: u32, yoffset: u32,
    bits_per_pixel: u32, grayscale: u32,
    red: FbBitfield, green: FbBitfield, blue: FbBitfield, transp: FbBitfield,
    nonstd: u32, activate: u32, height: u32, width: u32,
    accel_flags: u32,
    pixclock: u32, left_margin: u32, right_margin: u32,
    upper_margin: u32, lower_margin: u32, hsync_len: u32, vsync_len: u32,
    sync: u32, vmode: u32, rotate: u32, colorspace: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FbFixScreeninfo {
    id: [u8; 16],
    smem_start: u64,
    smem_len: u32,
    typ: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16, ypanstep: u16, ywrapstep: u16,
    _pad: u16,
    line_length: u32,
    _pad2: u32,
    mmio_start: u64,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
    _pad3: u16,
}

struct FbState {
    id: &'static str,
    phys: u64,
    width: u32,
    height: u32,
    stride_bytes: u32,
    size: usize,
    va: u64,
    ino: u64,
}

static FB: Once<Arc<FbState>> = Once::new();

impl Inode for FbState {
    fn stat(&self) -> Stat {
        Stat {
            dev: 5,
            ino: self.ino,
            mode: S_IFCHR | 0o666,
            nlink: 1,
            rdev: mkdev(29, 0),
            size: self.size as u64,
            blksize: 4096,
            ..Default::default()
        }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { true }
    fn mmio_page(&self, idx: u64) -> Option<(u64, bool)> {
        let off = idx.checked_mul(4096)?;
        if (off as usize) < self.size && !DETACHED.load(Ordering::Acquire) {
            // Graphical compositor mmap'ing /dev/fb0 -> pause text fbcon cleanly.
            GRAPHICS_MODE.store(true, Ordering::Release);
            FBCON_ACTIVE.store(false, Ordering::Release);
            Some((self.phys + off, true)) // PAT write-combining
        } else {
            None
        }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _file: Option<&File>) -> KResult<usize> {
        if DETACHED.load(Ordering::Acquire) { return Err(ENXIO) }
        let off = off as usize;
        if off >= self.size { return Ok(0) }
        let n = buf.len().min(self.size - off);
        let src = unsafe { core::slice::from_raw_parts((self.va + off as u64) as *const u8, n) };
        buf.put(0, src)?;
        Ok(n)
    }
    fn write_at(&self, off: u64, src: &IoSrc, _file: Option<&File>) -> KResult<usize> {
        if DETACHED.load(Ordering::Acquire) { return Err(ENXIO) }
        let off = off as usize;
        if off >= self.size { return Ok(0) }
        let n = src.len().min(self.size - off);
        let dst = unsafe { core::slice::from_raw_parts_mut((self.va + off as u64) as *mut u8, n) };
        let mut tmp = [0u8; 4096];
        let mut done = 0;
        while done < n {
            let c = (n - done).min(4096);
            src.get(done, &mut tmp[..c])?;
            dst[done..done + c].copy_from_slice(&tmp[..c]);
            done += c;
        }
        Ok(n)
    }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        match cmd {
            FBIOGET_VSCREENINFO => {
                let v = FbVarScreeninfo {
                    xres: self.width, yres: self.height,
                    xres_virtual: self.width, yres_virtual: self.height,
                    xoffset: 0, yoffset: 0,
                    bits_per_pixel: 32, grayscale: 0,
                    red: FbBitfield { offset: 16, length: 8, msb_right: 0 },
                    green: FbBitfield { offset: 8, length: 8, msb_right: 0 },
                    blue: FbBitfield { offset: 0, length: 8, msb_right: 0 },
                    transp: FbBitfield { offset: 24, length: 8, msb_right: 0 },
                    nonstd: 0, activate: 0, height: u32::MAX, width: u32::MAX,
                    accel_flags: 0,
                    pixclock: 0, left_margin: 0, right_margin: 0,
                    upper_margin: 0, lower_margin: 0, hsync_len: 0, vsync_len: 0,
                    sync: 0, vmode: 0, rotate: 0, colorspace: 0,
                    reserved: [0; 4],
                };
                let bytes = unsafe { core::slice::from_raw_parts(&v as *const _ as *const u8, core::mem::size_of::<FbVarScreeninfo>()) };
                uaccess::copy_to_user(arg, bytes)?;
                Ok(0)
            }
            FBIOPUT_VSCREENINFO | FBIOPAN_DISPLAY | FBIOBLANK => Ok(0),
            FBIOGET_FSCREENINFO => {
                let mut id = [0u8; 16];
                let n = self.id.len().min(15);
                id[..n].copy_from_slice(&self.id.as_bytes()[..n]);
                let f = FbFixScreeninfo {
                    id,
                    smem_start: self.phys,
                    smem_len: self.size as u32,
                    typ: 0,
                    type_aux: 0,
                    visual: 2,
                    xpanstep: 0, ypanstep: 0, ywrapstep: 0,
                    _pad: 0,
                    line_length: self.stride_bytes,
                    _pad2: 0,
                    mmio_start: 0, mmio_len: 0, accel: 0, capabilities: 0,
                    reserved: [0; 2], _pad3: 0,
                };
                let bytes = unsafe { core::slice::from_raw_parts(&f as *const _ as *const u8, core::mem::size_of::<FbFixScreeninfo>()) };
                uaccess::copy_to_user(arg, bytes)?;
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

/// Physical base address of the firmware framebuffer (if present), used by
/// `pci::boot_vga()` to identify which GPU owns `efifb=`.
pub fn phys_addr() -> Option<u64> {
    FB.try_get().map(|f| f.phys)
}

/// Firmware framebuffer geometry `(phys, width, height, stride_bytes, size)`
/// (remains available after `detach()` so `nv_get_screen_info()` can tell
/// NVIDIA GSP-RM where the boot UEFI GOP scanout lives in BAR1).
pub fn efi_info() -> Option<(u64, u32, u32, u32, usize)> {
    FB.try_get().map(|f| (f.phys, f.width, f.height, f.stride_bytes, f.size))
}

/// The firmware framebuffer for a DRM driver to present into:
/// (kernel virtual address, width, height, stride in bytes), XRGB8888.
pub fn scanout() -> Option<(u64, u32, u32, u32)> {
    if DETACHED.load(Ordering::Acquire) { return None }
    FB.try_get().map(|f| (f.va, f.width, f.height, f.stride_bytes))
}

/// A GPU driver is about to take over the device under the firmware
/// framebuffer (on NVIDIA, GSP-RM reprograms BAR1), so the memory stops being
/// a screen and writes to it could land in the driver's memory: drop fbcon for
/// good (console text, KD_TEXT and the panic banner all go through it), and
/// refuse /dev/fb0 maps and DRM presents from here on.
pub fn detach() {
    FBCON_ACTIVE.store(false, Ordering::Release);
    *FBCON.lock() = None;
    // Clear UEFI GOP framebuffer to clean dark background before handing BAR1
    // back to GSP-RM so stale boot text doesn't linger during modeset transition.
    if !DETACHED.swap(true, Ordering::AcqRel) {
        if let Some(f) = FB.try_get() {
            let base = f.va as *mut u32;
            let stride_px = (f.stride_bytes as usize) / 4;
            for y in 0..f.height as usize {
                let row = unsafe { core::slice::from_raw_parts_mut(base.add(y * stride_px), f.width as usize) };
                row.fill(FBC_BG);
            }
        }
    }
}

/// Re-attach `fbcon` onto a driver-owned linear scanout buffer (e.g. `nvidia-drm`
/// `fbdev` surface after initial modeset) so boot, userspace, and panic output
/// remain visible on the GPU's native display output.
pub fn reattach(id: &str, va: u64, width: u32, height: u32, stride_bytes: u32) {
    let mut con = FbCon::new(va, width, height, stride_bytes);
    let (rows, cols) = (con.rows as u16, con.cols as u16);
    if !crate::klog::is_quiet() {
        let banner = crate::klog::format_banner(id, width, height, cols, rows);
        con.write_bytes(banner.as_bytes());
        let kmsg = crate::console::kmsg_snapshot();
        if let Ok(s) = core::str::from_utf8(&kmsg) {
            for line in s.split('\n') {
                let l = line.trim_end_matches('\r');
                if l.is_empty() { continue }
                if let Some(styled) = crate::klog::render_fbcon_line(l) {
                    con.write_bytes(styled.as_bytes());
                }
            }
        }
    }
    GRAPHICS_MODE.store(false, Ordering::Release);
    *FBCON.lock() = Some(con);
    FBCON_ACTIVE.store(true, Ordering::Release);
    crate::tty::set_console_winsize(rows, cols);
}

/// /sys/class/graphics/fb0/virtual_size ("W,H"), as on Linux.
pub fn sysfs() {
    if let Some(f) = FB.try_get() {
        let d = crate::sysfs::mkdirs("class/graphics/fb0");
        crate::sysfs::put_file(&d, b"virtual_size", alloc::format!("{},{}\n", f.width, f.height).as_bytes());
    }
}

// ---- Full VT102 / `TERM=linux` framebuffer console (`fbcon`) ----
// Matched to Ferrite's Sway/foot palette (#08050e background, #e5e0ef text, #f59fff accent)
const FBC_BG: u32 = 0x0008_050e;
const FBC_FG: u32 = 0x00e5_e0ef;

const PALETTE16: [u32; 16] = [
    0x0024_1d33, 0x00ff_6b8a, 0x007e_f0a6, 0x00ff_d180,
    0x008d_b4ff, 0x00f5_9fff, 0x007c_e7f0, 0x00d5_cee6,
    0x005c_5273, 0x00ff_859f, 0x0099_f5bb, 0x00ff_dd9e,
    0x00a8_c7ff, 0x00f9_bcff, 0x009e_eff5, 0x00f2_eeff,
];

fn color256(idx: u32) -> u32 {
    if idx < 16 { return PALETTE16[idx as usize] }
    if idx < 232 {
        let n = idx - 16;
        let r = n / 36;
        let g = (n / 6) % 6;
        let b = n % 6;
        let map = |v: u32| if v == 0 { 0 } else { 55 + v * 40 };
        return (map(r) << 16) | (map(g) << 8) | map(b);
    }
    let gray = 8 + (idx - 232) * 10;
    (gray << 16) | (gray << 8) | gray
}

#[derive(Clone, Copy)]
struct Cell {
    ch: u8,
    fg: u32,
    bg: u32,
}
impl Cell {
    const BLANK: Self = Self { ch: b' ', fg: FBC_FG, bg: FBC_BG };
}

static FBCON_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Set once a GPU driver takes over the device the framebuffer lives on.
static DETACHED: AtomicBool = AtomicBool::new(false);
static FBCON: SpinLock<Option<Box<FbCon>>> = SpinLock::new(None);

struct FbCon {
    va: u64,
    width: usize,
    height: usize,
    stride_px: usize,
    scale: usize,
    pad_x: usize,
    pad_y: usize,
    cols: usize,
    rows: usize,
    col: usize,
    row: usize,
    saved_col: usize,
    saved_row: usize,
    scroll_top: usize,
    scroll_bot: usize,
    fg: u32,
    bg: u32,
    bold: bool,
    inverse: bool,
    cursor_visible: bool,
    pending_wrap: bool,
    esc: u8, // 0=normal, 1=ESC, 2=CSI, 3=OSC/skip
    csi_priv: bool,
    csi_params: [u32; 8],
    csi_nparam: usize,
    csi_has_digit: bool,
    cells: Vec<Cell>,
    alt_cells: Option<(Vec<Cell>, usize, usize)>,
}

impl FbCon {
    fn new(va: u64, width: u32, height: u32, stride_bytes: u32) -> Box<Self> {
        let w = width as usize;
        let h = height as usize;
        let stride_px = (stride_bytes as usize) / 4;
        let scale = if w >= 5120 { 3 } else if w >= 2560 { 2 } else { 1 };
        let gw = 8 * scale;
        let gh = 16 * scale;
        let pad_x = 16;
        let pad_y = 16;
        let cols = (w.saturating_sub(pad_x * 2) / gw).max(40);
        let rows = (h.saturating_sub(pad_y * 2) / gh).max(16);
        let c = Box::new(Self {
            va, width: w, height: h, stride_px, scale, pad_x, pad_y, cols, rows,
            col: 0, row: 0, saved_col: 0, saved_row: 0,
            scroll_top: 0, scroll_bot: rows - 1,
            fg: FBC_FG, bg: FBC_BG, bold: false, inverse: false,
            cursor_visible: true, pending_wrap: false,
            esc: 0, csi_priv: false, csi_params: [0; 8], csi_nparam: 0, csi_has_digit: false,
            cells: vec![Cell::BLANK; rows * cols],
            alt_cells: None,
        });
        c.clear_vram(FBC_BG);
        c.draw_cursor(true);
        c
    }

    fn clear_vram(&self, color: u32) {
        let base = self.va as *mut u32;
        for y in 0..self.height {
            let row = unsafe { core::slice::from_raw_parts_mut(base.add(y * self.stride_px), self.width) };
            row.fill(color);
        }
    }

    #[inline]
    fn idx(&self, r: usize, c: usize) -> usize { r * self.cols + c }

    #[inline]
    fn eff_colors(&self) -> (u32, u32) {
        if self.inverse { (self.bg, self.fg) } else { (self.fg, self.bg) }
    }

    fn draw_cell_at(&self, row: usize, col: usize, cell: Cell, invert: bool) {
        let (fg, bg) = if invert { (cell.bg, cell.fg) } else { (cell.fg, cell.bg) };
        let glyph = if (0x20..=0x7e).contains(&cell.ch) {
            &crate::fb_font::FONT_8X16[(cell.ch - 0x20) as usize]
        } else {
            &crate::fb_font::FONT_8X16[0]
        };
        let s = self.scale;
        let x0 = self.pad_x + col * 8 * s;
        let y0 = self.pad_y + row * 16 * s;
        let base = self.va as *mut u32;
        if s == 1 {
            for gy in 0..16 {
                let bits = glyph[gy];
                let dst = unsafe { base.add((y0 + gy) * self.stride_px + x0) };
                for gx in 0..8 {
                    let px = if (bits & (0x80 >> gx)) != 0 { fg } else { bg };
                    unsafe { dst.add(gx).write(px) };
                }
            }
        } else {
            for gy in 0..16 {
                let bits = glyph[gy];
                for sy in 0..s {
                    let dst = unsafe { base.add((y0 + gy * s + sy) * self.stride_px + x0) };
                    for gx in 0..8 {
                        let px = if (bits & (0x80 >> gx)) != 0 { fg } else { bg };
                        let x = gx * s;
                        for sx in 0..s {
                            unsafe { dst.add(x + sx).write(px) };
                        }
                    }
                }
            }
        }
    }

    fn draw_cursor(&self, on: bool) {
        if self.row < self.rows && self.col < self.cols {
            let cell = self.cells[self.idx(self.row, self.col)];
            self.draw_cell_at(self.row, self.col, cell, on && self.cursor_visible);
        }
    }

    fn redraw_rows(&self, r0: usize, r1: usize) {
        for r in r0..=r1.min(self.rows - 1) {
            for c in 0..self.cols {
                self.draw_cell_at(r, c, self.cells[self.idx(r, c)], false);
            }
        }
    }

    fn blank_cell(&self) -> Cell {
        let (_, bg) = self.eff_colors();
        Cell { ch: b' ', fg: FBC_FG, bg }
    }

    fn clear_row(&mut self, r: usize) {
        let blank = self.blank_cell();
        let start = self.idx(r, 0);
        for c in 0..self.cols { self.cells[start + c] = blank; }
        self.redraw_rows(r, r);
    }

    fn scroll_region_up(&mut self, top: usize, bot: usize, n: usize) {
        if top > bot || bot >= self.rows || n == 0 { return }
        let span = bot - top + 1;
        let shift = n.min(span);
        let blank = self.blank_cell();
        for r in top..=(bot - shift) {
            let dst = self.idx(r, 0);
            let src = self.idx(r + shift, 0);
            for c in 0..self.cols { self.cells[dst + c] = self.cells[src + c]; }
        }
        for r in (bot + 1 - shift)..=bot {
            let start = self.idx(r, 0);
            for c in 0..self.cols { self.cells[start + c] = blank; }
        }
        self.redraw_rows(top, bot);
    }

    fn scroll_region_down(&mut self, top: usize, bot: usize, n: usize) {
        if top > bot || bot >= self.rows || n == 0 { return }
        let span = bot - top + 1;
        let shift = n.min(span);
        let blank = self.blank_cell();
        for r in (top + shift..=bot).rev() {
            let dst = self.idx(r, 0);
            let src = self.idx(r - shift, 0);
            for c in 0..self.cols { self.cells[dst + c] = self.cells[src + c]; }
        }
        for r in top..(top + shift) {
            let start = self.idx(r, 0);
            for c in 0..self.cols { self.cells[start + c] = blank; }
        }
        self.redraw_rows(top, bot);
    }

    fn linefeed(&mut self) {
        self.pending_wrap = false;
        if self.row == self.scroll_bot {
            self.scroll_region_up(self.scroll_top, self.scroll_bot, 1);
        } else if self.row + 1 < self.rows {
            self.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.row == self.scroll_top {
            self.scroll_region_down(self.scroll_top, self.scroll_bot, 1);
        } else if self.row > 0 {
            self.row -= 1;
        }
    }

    fn p(&self, idx: usize, def: usize) -> usize {
        if idx < self.csi_nparam && self.csi_params[idx] != 0 {
            self.csi_params[idx] as usize
        } else {
            def
        }
    }

    fn handle_sgr(&mut self) {
        if self.csi_nparam == 0 {
            self.fg = FBC_FG; self.bg = FBC_BG; self.bold = false; self.inverse = false;
            return;
        }
        let mut i = 0;
        while i < self.csi_nparam {
            match self.csi_params[i] {
                0 => { self.fg = FBC_FG; self.bg = FBC_BG; self.bold = false; self.inverse = false; }
                1 => { self.bold = true; }
                22 => { self.bold = false; }
                7 => { self.inverse = true; }
                27 => { self.inverse = false; }
                c @ 30..=37 => { self.fg = PALETTE16[(c - 30) as usize + if self.bold { 8 } else { 0 }]; }
                39 => { self.fg = FBC_FG; }
                c @ 40..=47 => { self.bg = PALETTE16[(c - 40) as usize]; }
                49 => { self.bg = FBC_BG; }
                c @ 90..=97 => { self.fg = PALETTE16[(c - 90) as usize + 8]; }
                c @ 100..=107 => { self.bg = PALETTE16[(c - 100) as usize + 8]; }
                38 if i + 2 < self.csi_nparam && self.csi_params[i + 1] == 5 => {
                    self.fg = color256(self.csi_params[i + 2]);
                    i += 2;
                }
                48 if i + 2 < self.csi_nparam && self.csi_params[i + 1] == 5 => {
                    self.bg = color256(self.csi_params[i + 2]);
                    i += 2;
                }
                38 if i + 4 < self.csi_nparam && self.csi_params[i + 1] == 2 => {
                    let (r, g, b) = (self.csi_params[i + 2] & 0xff, self.csi_params[i + 3] & 0xff, self.csi_params[i + 4] & 0xff);
                    self.fg = (r << 16) | (g << 8) | b;
                    i += 4;
                }
                48 if i + 4 < self.csi_nparam && self.csi_params[i + 1] == 2 => {
                    let (r, g, b) = (self.csi_params[i + 2] & 0xff, self.csi_params[i + 3] & 0xff, self.csi_params[i + 4] & 0xff);
                    self.bg = (r << 16) | (g << 8) | b;
                    i += 4;
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn handle_csi(&mut self, final_byte: u8, dsr_reply: &mut Option<(usize, usize)>) {
        if self.csi_priv {
            let mode = if self.csi_nparam > 0 { self.csi_params[0] } else { 0 };
            match (mode, final_byte) {
                (25, b'h') => self.cursor_visible = true,
                (25, b'l') => self.cursor_visible = false,
                (1049 | 1047 | 47, b'h') => {
                    if self.alt_cells.is_none() {
                        let saved = core::mem::replace(&mut self.cells, vec![Cell::BLANK; self.rows * self.cols]);
                        self.alt_cells = Some((saved, self.row, self.col));
                        self.row = 0; self.col = 0; self.scroll_top = 0; self.scroll_bot = self.rows - 1;
                        self.clear_vram(FBC_BG);
                    }
                }
                (1049 | 1047 | 47, b'l') => {
                    if let Some((saved, sr, sc)) = self.alt_cells.take() {
                        self.cells = saved;
                        self.row = sr.min(self.rows - 1);
                        self.col = sc.min(self.cols - 1);
                        self.scroll_top = 0; self.scroll_bot = self.rows - 1;
                        self.redraw_rows(0, self.rows - 1);
                    }
                }
                _ => {}
            }
            return;
        }

        self.pending_wrap = false;
        match final_byte {
            b'H' | b'f' => {
                self.row = self.p(0, 1).saturating_sub(1).min(self.rows - 1);
                self.col = self.p(1, 1).saturating_sub(1).min(self.cols - 1);
            }
            b'A' => { self.row = self.row.saturating_sub(self.p(0, 1)); }
            b'B' => { self.row = (self.row + self.p(0, 1)).min(self.rows - 1); }
            b'C' => { self.col = (self.col + self.p(0, 1)).min(self.cols - 1); }
            b'D' => { self.col = self.col.saturating_sub(self.p(0, 1)); }
            b'E' => { self.col = 0; self.row = (self.row + self.p(0, 1)).min(self.rows - 1); }
            b'F' => { self.col = 0; self.row = self.row.saturating_sub(self.p(0, 1)); }
            b'G' | b'`' => { self.col = self.p(0, 1).saturating_sub(1).min(self.cols - 1); }
            b'd' => { self.row = self.p(0, 1).saturating_sub(1).min(self.rows - 1); }
            b's' => { self.saved_row = self.row; self.saved_col = self.col; }
            b'u' => { self.row = self.saved_row.min(self.rows - 1); self.col = self.saved_col.min(self.cols - 1); }
            b'J' => {
                let mode = if self.csi_nparam > 0 { self.csi_params[0] } else { 0 };
                let blank = self.blank_cell();
                match mode {
                    0 => {
                        for c in self.col..self.cols {
                            let i = self.idx(self.row, c);
                            self.cells[i] = blank;
                            self.draw_cell_at(self.row, c, blank, false);
                        }
                        for r in (self.row + 1)..self.rows { self.clear_row(r); }
                    }
                    1 => {
                        for r in 0..self.row { self.clear_row(r); }
                        for c in 0..=self.col {
                            let i = self.idx(self.row, c);
                            self.cells[i] = blank;
                            self.draw_cell_at(self.row, c, blank, false);
                        }
                    }
                    2 | 3 => {
                        self.cells.fill(blank);
                        self.clear_vram(blank.bg);
                    }
                    _ => {}
                }
            }
            b'K' => {
                let mode = if self.csi_nparam > 0 { self.csi_params[0] } else { 0 };
                let blank = self.blank_cell();
                let (c0, c1) = match mode {
                    0 => (self.col, self.cols),
                    1 => (0, (self.col + 1).min(self.cols)),
                    2 => (0, self.cols),
                    _ => (0, 0),
                };
                for c in c0..c1 {
                    let i = self.idx(self.row, c);
                    self.cells[i] = blank;
                    self.draw_cell_at(self.row, c, blank, false);
                }
            }
            b'X' => {
                let n = self.p(0, 1);
                let blank = self.blank_cell();
                for c in self.col..(self.col + n).min(self.cols) {
                    let i = self.idx(self.row, c);
                    self.cells[i] = blank;
                    self.draw_cell_at(self.row, c, blank, false);
                }
            }
            b'P' => {
                let n = self.p(0, 1).min(self.cols - self.col);
                let blank = self.blank_cell();
                let base = self.idx(self.row, 0);
                for c in self.col..(self.cols - n) {
                    self.cells[base + c] = self.cells[base + c + n];
                }
                for c in (self.cols - n)..self.cols {
                    self.cells[base + c] = blank;
                }
                self.redraw_rows(self.row, self.row);
            }
            b'@' => {
                let n = self.p(0, 1).min(self.cols - self.col);
                let blank = self.blank_cell();
                let base = self.idx(self.row, 0);
                for c in (self.col + n..self.cols).rev() {
                    self.cells[base + c] = self.cells[base + c - n];
                }
                for c in self.col..(self.col + n) {
                    self.cells[base + c] = blank;
                }
                self.redraw_rows(self.row, self.row);
            }
            b'L' => {
                if self.row >= self.scroll_top && self.row <= self.scroll_bot {
                    self.scroll_region_down(self.row, self.scroll_bot, self.p(0, 1));
                }
            }
            b'M' => {
                if self.row >= self.scroll_top && self.row <= self.scroll_bot {
                    self.scroll_region_up(self.row, self.scroll_bot, self.p(0, 1));
                }
            }
            b'S' => { self.scroll_region_up(self.scroll_top, self.scroll_bot, self.p(0, 1)); }
            b'T' => { self.scroll_region_down(self.scroll_top, self.scroll_bot, self.p(0, 1)); }
            b'r' => {
                let top = self.p(0, 1).saturating_sub(1).min(self.rows - 1);
                let bot = self.p(1, self.rows).saturating_sub(1).min(self.rows - 1);
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bot = bot;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bot = self.rows - 1;
                }
                self.row = 0; self.col = 0;
            }
            b'm' => self.handle_sgr(),
            b'n' if self.csi_nparam > 0 && self.csi_params[0] == 6 => {
                *dsr_reply = Some((self.row + 1, self.col + 1));
            }
            _ => {}
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Option<(usize, usize)> {
        let mut dsr_reply = None;
        self.draw_cursor(false);
        for &b in bytes {
            if self.esc == 1 {
                match b {
                    b'[' => {
                        self.esc = 2;
                        self.csi_priv = false;
                        self.csi_params = [0; 8];
                        self.csi_nparam = 0;
                        self.csi_has_digit = false;
                    }
                    b']' => { self.esc = 3; } // OSC (ignore until BEL/ST)
                    b'(' | b')' => { self.esc = 4; } // charset designate (skip 1 byte)
                    b'7' => { self.saved_row = self.row; self.saved_col = self.col; self.esc = 0; }
                    b'8' => { self.row = self.saved_row.min(self.rows - 1); self.col = self.saved_col.min(self.cols - 1); self.esc = 0; }
                    b'M' => { self.reverse_index(); self.esc = 0; }
                    b'D' => { self.linefeed(); self.esc = 0; }
                    b'E' => { self.col = 0; self.linefeed(); self.esc = 0; }
                    b'c' => {
                        self.fg = FBC_FG; self.bg = FBC_BG; self.bold = false; self.inverse = false;
                        self.scroll_top = 0; self.scroll_bot = self.rows - 1;
                        self.row = 0; self.col = 0; self.pending_wrap = false;
                        self.cells.fill(Cell::BLANK);
                        self.clear_vram(FBC_BG);
                        self.esc = 0;
                    }
                    _ => { self.esc = 0; }
                }
                continue;
            }
            if self.esc == 2 {
                if b == b'?' && self.csi_nparam == 0 && !self.csi_has_digit {
                    self.csi_priv = true;
                } else if b.is_ascii_digit() {
                    if self.csi_nparam < 8 {
                        self.csi_params[self.csi_nparam] = self.csi_params[self.csi_nparam]
                            .saturating_mul(10)
                            .saturating_add((b - b'0') as u32);
                        self.csi_has_digit = true;
                    }
                } else if b == b';' {
                    if self.csi_nparam < 8 { self.csi_nparam += 1; }
                    self.csi_has_digit = false;
                } else if b >= 0x40 && b <= 0x7e {
                    if self.csi_has_digit && self.csi_nparam < 8 { self.csi_nparam += 1; }
                    self.handle_csi(b, &mut dsr_reply);
                    self.esc = 0;
                } else if b == 0x1b {
                    self.esc = 1;
                } else {
                    self.esc = 0;
                }
                continue;
            }
            if self.esc == 3 {
                if b == 0x07 || b == b'\\' { self.esc = 0; }
                continue;
            }
            if self.esc == 4 {
                self.esc = 0;
                continue;
            }

            match b {
                0x1b => { self.esc = 1; }
                b'\r' => { self.col = 0; self.pending_wrap = false; }
                b'\n' => { self.linefeed(); }
                b'\t' => {
                    self.pending_wrap = false;
                    let next = (self.col + 8) & !7;
                    self.col = next.min(self.cols - 1);
                }
                0x08 => {
                    self.pending_wrap = false;
                    self.col = self.col.saturating_sub(1);
                }
                0x0c => {
                    self.row = 0; self.col = 0; self.pending_wrap = false;
                    self.cells.fill(Cell::BLANK);
                    self.clear_vram(FBC_BG);
                }
                0x20..=0x7e => {
                    if self.pending_wrap {
                        self.col = 0;
                        self.linefeed();
                    }
                    let (fg, bg) = self.eff_colors();
                    let cell = Cell { ch: b, fg, bg };
                    let idx = self.idx(self.row, self.col);
                    self.cells[idx] = cell;
                    self.draw_cell_at(self.row, self.col, cell, false);
                    if self.col + 1 >= self.cols {
                        self.pending_wrap = true;
                    } else {
                        self.col += 1;
                    }
                }
                _ => {}
            }
        }
        self.draw_cursor(true);
        dsr_reply
    }
}

#[inline]
pub fn fbcon_active() -> bool { FBCON_ACTIVE.load(Ordering::Relaxed) }

pub fn fbcon_winsize() -> Option<(u16, u16)> {
    FBCON.lock().as_ref().map(|c| (c.rows as u16, c.cols as u16))
}

pub fn fbcon_write(bytes: &[u8]) {
    let dsr = if let Some(con) = FBCON.lock().as_mut() {
        con.write_bytes(bytes)
    } else {
        None
    };
    if let Some((r, c)) = dsr {
        let rep = format!("\x1b[{};{}R", r, c);
        crate::tty::console_feed_bytes(rep.as_bytes());
    }
}

static GRAPHICS_MODE: AtomicBool = AtomicBool::new(false);

/// KDGETMODE: true while KD_GRAPHICS is active (including after `fb::detach()`).
pub fn fbcon_graphics() -> bool { GRAPHICS_MODE.load(Ordering::Acquire) }

/// KDSETMODE on the console: KD_GRAPHICS (`text == false`) stops fbcon drawing
/// so a client owns /dev/fb0 or /dev/dri/card0; KD_TEXT resumes it and repaints
/// the screen from its cell buffer when fbcon is still attached.
pub fn fbcon_set_text(text: bool) {
    GRAPHICS_MODE.store(!text, Ordering::Release);
    let con = FBCON.lock();
    let Some(c) = con.as_ref() else { return };
    if text {
        FBCON_ACTIVE.store(true, Ordering::Release);
        c.clear_vram(FBC_BG); // the graphics client drew the margins too
        c.redraw_rows(0, c.rows - 1);
    } else {
        FBCON_ACTIVE.store(false, Ordering::Release);
    }
}

/// Re-enable `fbcon` and unlock its spinlock during a kernel panic so panic text
/// is always visible on bare-metal displays even if a panic occurred mid-print or in graphics mode.
pub unsafe fn force_unlock_panic() {
    unsafe { FBCON.force_unlock(); }
    if let Some(con) = FBCON.lock().as_mut() {
        con.esc = 0;
        con.fg = 0x00ff_ffff;
        con.bg = 0x0099_1b1b;
        con.inverse = false;
        con.bold = true;
        FBCON_ACTIVE.store(true, Ordering::Release);
    }
}

fn open_fb(rdev: u64) -> KResult<Arc<dyn Inode>> {
    if (rdev & 0xff) == 0 {
        Ok(FB.get().clone() as Arc<dyn Inode>)
    } else {
        Err(ENXIO)
    }
}

fn parse_u64_auto(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

/// Parse `efifb=<phys>,<width>,<height>,<stride>` from kernel cmdline.
/// Accepts `<stride>` in either bytes (`>= width * 4`) or pixels (`>= width`).
fn parse_efifb(cmdline: &str) -> Option<(u64, u32, u32, u32)> {
    let arg = cmdline.split(' ').find_map(|a| a.strip_prefix("efifb="))?;
    let mut parts = arg.split(',');
    let phys = parse_u64_auto(parts.next()?)?;
    let w = parse_u64_auto(parts.next()?)? as u32;
    let h = parse_u64_auto(parts.next()?)? as u32;
    let raw_stride = parse_u64_auto(parts.next()?)? as u32;
    if phys == 0 || w == 0 || h == 0 || w > 8192 || h > 8192 { return None }
    let stride_bytes = if raw_stride >= w * 4 { raw_stride } else { raw_stride.max(w) * 4 };
    Some((phys, w, h, stride_bytes))
}

/// Parse `fb=<width>x<height>` from the kernel command line for Bochs VBE
/// (e.g. `fb=2560x1600` for 2x HiDPI in QEMU `-vga std`).
fn parse_vbe_size(cmdline: &str) -> Option<(u32, u32)> {
    let arg = cmdline.split(' ').find_map(|tok| tok.strip_prefix("fb="))?;
    let (ws, hs) = arg.split_once('x').or_else(|| arg.split_once('X'))?;
    let w = parse_u64_auto(ws)? as u32;
    let h = parse_u64_auto(hs)? as u32;
    if !(640..=7680).contains(&w) || !(480..=4320).contains(&h) || (w & 7) != 0 {
        return None;
    }
    Some((w, h))
}

pub fn init(cmdline: &str) {
    let (early, prev_panic) = crate::console::init_ram_ring();

    let (id, phys, width, height, stride_bytes, force_con) = if let Some((pa, w, h, st)) = parse_efifb(cmdline) {
        ("efi-gop", pa, w, h, st, true)
    } else {
        let Some(dev) = crate::pci::devices().iter().find(|d| d.vendor == 0x1234 && d.device == 0x1111) else {
            return;
        };
        let bar0 = &dev.bars[0];
        let (req_w, req_h) = parse_vbe_size(cmdline).unwrap_or((VBE_WIDTH, VBE_HEIGHT));
        let req_sz = (req_w as usize).saturating_mul(req_h as usize).saturating_mul(4);
        let (vw, vh) = if (bar0.size as usize) >= req_sz { (req_w, req_h) } else { (VBE_WIDTH, VBE_HEIGHT) };
        let sz = (vw as usize) * (vh as usize) * 4;
        if !bar0.mmio || bar0.addr == 0 || (bar0.size as usize) < sz { return; }
        if unsafe { vbe_read(VBE_INDEX_ID) } < 0xB0C0 { return; }
        dev.enable();
        unsafe {
            vbe_write(VBE_INDEX_ENABLE, 0);
            vbe_write(VBE_INDEX_XRES, vw as u16);
            vbe_write(VBE_INDEX_YRES, vh as u16);
            vbe_write(VBE_INDEX_BPP, VBE_BPP as u16);
            vbe_write(VBE_INDEX_VIRT_WIDTH, vw as u16);
            vbe_write(VBE_INDEX_VIRT_HEIGHT, vh as u16);
            vbe_write(VBE_INDEX_X_OFFSET, 0);
            vbe_write(VBE_INDEX_Y_OFFSET, 0);
            vbe_write(VBE_INDEX_ENABLE, VBE_ENABLED | VBE_LFB_ENABLED);
        }
        ("bochs-vbe", bar0.addr, vw, vh, vw * 4, false)
    };

    let size = (stride_bytes as usize) * (height as usize);
    let va = paging::ioremap(phys, size as u64, true); // PAT write-combining
    let enable_con = force_con || cmdline.split(' ').any(|a| a == "fbcon" || a == "console=tty0");
    if enable_con {
        let mut con = FbCon::new(va, width, height, stride_bytes);
        let (rows, cols) = (con.rows as u16, con.cols as u16);
        if !crate::klog::is_quiet() {
            let banner = crate::klog::format_banner(id, width, height, cols, rows);
            con.write_bytes(banner.as_bytes());
        }
        if !prev_panic.is_empty() {
            con.write_bytes(b"\r\n  \x1b[48;2;54;16;26m\x1b[38;2;255;107;138m PREV PANIC \x1b[0m \x1b[38;2;255;107;138mRecovered from RAM log ring:\x1b[0m\r\n");
            con.write_bytes(&prev_panic);
            con.write_bytes(b"\r\n  \x1b[38;2;114;104;138m------------------------------------------------------------\x1b[0m\r\n");
        }
        if !crate::klog::is_quiet() {
            // Replay early boot lines through structured klog formatter (filters noisy ram/pci dumps unless verbose)
            if let Ok(early_str) = core::str::from_utf8(&early) {
                for line in early_str.split('\n') {
                    let l = line.trim_end_matches('\r');
                    if l.is_empty() { continue }
                    if let Some(styled) = crate::klog::render_fbcon_line(l) {
                        con.write_bytes(styled.as_bytes());
                    }
                }
            }
        }
        *FBCON.lock() = Some(con);
        FBCON_ACTIVE.store(true, Ordering::Release);
        crate::tty::set_console_winsize(rows, cols);
    } else {
        let base = va as *mut u32;
        let stride_px = (stride_bytes as usize) / 4;
        for y in 0..height as usize {
            let row = unsafe { core::slice::from_raw_parts_mut(base.add(y * stride_px), width as usize) };
            row.fill(FBC_BG);
        }
    }

    FB.set(Arc::new(FbState {
        id,
        phys,
        width,
        height,
        stride_bytes,
        size,
        va,
        ino: fs::alloc_ino(),
    }));
    fs::dev::register_chrdev(29, "fb", open_fb);
    let _ = fs::dev::mknod(b"fb0", S_IFCHR | 0o666, mkdev(29, 0));
    crate::println!(
        "fb0: {} {}x{}x32 stride={} at {:#x} ({} MiB)",
        id, width, height, stride_bytes, phys, size >> 20
    );
}
