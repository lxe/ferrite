//! OS interface for the RM core (kernel-open/nvidia/os-interface.c on Linux).
#![allow(non_upper_case_globals)]
use core::ffi::c_void;

// ---- data the core reads ----
#[unsafe(no_mangle)] pub static mut os_page_size: u64 = 4096;
#[unsafe(no_mangle)] pub static mut os_max_page_size: u64 = 4096 << 10;
#[unsafe(no_mangle)] pub static mut os_page_mask: u64 = !0xfff;
#[unsafe(no_mangle)] pub static mut os_page_shift: u8 = 12;
#[unsafe(no_mangle)] pub static mut os_cc_enabled: u8 = 0;
#[unsafe(no_mangle)] pub static mut os_cc_sev_snp_enabled: u8 = 0;
#[unsafe(no_mangle)] pub static mut os_cc_snp_vtom_enabled: u8 = 0;
#[unsafe(no_mangle)] pub static mut os_cc_tdx_enabled: u8 = 0;
#[unsafe(no_mangle)] pub static mut os_cc_sme_enabled: u8 = 0;
#[unsafe(no_mangle)] pub static mut os_tdisp_enabled: u8 = 0;
#[unsafe(no_mangle)] pub static mut os_dma_buf_enabled: u8 = 0;
#[unsafe(no_mangle)] pub static mut os_imex_channel_is_supported: u8 = 0;
#[unsafe(no_mangle)] pub static mut nvidia_caps_root: *mut c_void = core::ptr::null_mut();


// ---- status codes: NV_OK and NV_ERR_* come from nvstatuscodes.h via layout.c ----
pub type NvStatus = u32;
use super::layout::*;

use alloc::alloc::{alloc, dealloc, Layout};
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use crate::arch::cpu;
use crate::sync::SpinLock;
use crate::task::wait::WaitQueue;

// ---- memory ----
const HDR: usize = 16;
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_alloc_mem(out: *mut *mut c_void, size: u64) -> NvStatus {
    let Ok(l) = Layout::from_size_align(size as usize + HDR, 16) else { return NV_ERR_NO_MEMORY };
    let p = unsafe { alloc(l) };
    if p.is_null() { return NV_ERR_NO_MEMORY }
    unsafe { *(p as *mut usize) = size as usize; *out = p.add(HDR) as *mut c_void; }
    NV_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_free_mem(p: *mut c_void) {
    if p.is_null() { return }
    unsafe {
        let base = (p as *mut u8).sub(HDR);
        let size = *(base as *const usize);
        dealloc(base, Layout::from_size_align_unchecked(size + HDR, 16));
    }
}
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_mem_set(d: *mut c_void, v: u8, n: u32) -> *mut c_void { unsafe { core::ptr::write_bytes(d as *mut u8, v, n as usize) }; d }
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_mem_copy(d: *mut c_void, s: *const c_void, n: u32) -> *mut c_void { unsafe { core::ptr::copy(s as *const u8, d as *mut u8, n as usize) }; d }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_mem_cmp(a: *const u8, b: *const u8, n: u32) -> i32 {
    for i in 0..n as usize { let (x, y) = unsafe { (*a.add(i), *b.add(i)) }; if x != y { return x as i32 - y as i32 } }
    0
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_memcpy_from_user(d: *mut c_void, s: *const c_void, n: u32) -> NvStatus {
    let dst = unsafe { core::slice::from_raw_parts_mut(d as *mut u8, n as usize) };
    if crate::mm::uaccess::copy_from_user(dst, s as u64).is_ok() { NV_OK } else { NV_ERR_INVALID_ADDRESS }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_memcpy_to_user(d: *mut c_void, s: *const c_void, n: u32) -> NvStatus {
    let src = unsafe { core::slice::from_raw_parts(s as *const u8, n as usize) };
    if crate::mm::uaccess::copy_to_user(d as u64, src).is_ok() { NV_OK } else { NV_ERR_INVALID_ADDRESS }
}

// ---- strings ----
pub(super) unsafe fn strlen(s: *const u8) -> usize { let mut n = 0; while unsafe { *s.add(n) } != 0 { n += 1 } n }
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_string_length(s: *const u8) -> u32 { unsafe { strlen(s) as u32 } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_string_copy(d: *mut u8, s: *const u8) -> *mut u8 {
    unsafe { let n = strlen(s); core::ptr::copy(s, d, n + 1); } d
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_string_compare(a: *const u8, b: *const u8) -> i32 {
    let mut i = 0;
    loop {
        let (x, y) = unsafe { (*a.add(i), *b.add(i)) };
        if x != y || x == 0 { return x as i32 - y as i32 }
        i += 1;
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_strtoul(s: *const u8, end: *mut *mut u8, base: u32) -> u32 {
    let mut p = s;
    let mut base = base;
    unsafe {
        while *p == b' ' || *p == b'\t' { p = p.add(1) }
        if (base == 0 || base == 16) && *p == b'0' && (*p.add(1) | 0x20) == b'x' { p = p.add(2); base = 16; }
        else if base == 0 && *p == b'0' { base = 8; }
        else if base == 0 { base = 10; }
        let mut v: u32 = 0;
        loop {
            let c = *p;
            let d = match c { b'0'..=b'9' => c - b'0', b'a'..=b'z' => c - b'a' + 10, b'A'..=b'Z' => c - b'A' + 10, _ => 255 } as u32;
            if d >= base { break }
            v = v.wrapping_mul(base).wrapping_add(d);
            p = p.add(1);
        }
        if !end.is_null() { *end = p as *mut u8; }
        v
    }
}

// ---- printf ----
/// Argument source for the C formatter.
pub trait Args { fn int(&mut self) -> u64; }
impl Args for core::ffi::VaList<'_> { fn int(&mut self) -> u64 { unsafe { self.next_arg::<u64>() } } }

/// C printf into `out` (truncating); returns the untruncated length.
pub unsafe fn format(out: &mut dyn FnMut(u8), fmt: *const u8, a: &mut dyn Args) -> usize {
    let mut n = 0;
    let mut emit = |c: u8, n: &mut usize| { out(c); *n += 1; };
    let mut p = fmt;
    unsafe {
        while *p != 0 {
            if *p != b'%' { emit(*p, &mut n); p = p.add(1); continue }
            p = p.add(1);
            let (mut left, mut zero, mut plus, mut space, mut alt) = (false, false, false, false, false);
            loop { match *p { b'-' => left = true, b'0' => zero = true, b'+' => plus = true, b' ' => space = true, b'#' => alt = true, _ => break } p = p.add(1); }
            let mut width = 0usize;
            if *p == b'*' { let w = a.int() as i32; if w < 0 { left = true; } width = w.unsigned_abs() as usize; p = p.add(1); }
            while (*p).is_ascii_digit() { width = width * 10 + (*p - b'0') as usize; p = p.add(1); }
            let mut prec: Option<usize> = None;
            if *p == b'.' {
                p = p.add(1);
                let mut v = 0usize;
                if *p == b'*' { let x = a.int() as i32; v = x.max(0) as usize; p = p.add(1); }
                while (*p).is_ascii_digit() { v = v * 10 + (*p - b'0') as usize; p = p.add(1); }
                prec = Some(v);
            }
            let mut long = 0;
            loop { match *p { b'l' | b'j' | b'z' | b't' | b'q' | b'L' => long = 2, b'h' => if long == 0 { long = -1 } else { long = -2 }, _ => break } p = p.add(1); }
            let conv = *p;
            if conv == 0 { break }
            p = p.add(1);
            let mut buf = [0u8; 72];
            let mut len = 0;
            let mut prefix: &[u8] = b"";
            let push_num = |mut v: u64, base: u64, upper: bool, buf: &mut [u8; 72], len: &mut usize| {
                let digits: &[u8] = if upper { b"0123456789ABCDEF" } else { b"0123456789abcdef" };
                let mut tmp = [0u8; 64]; let mut k = 0;
                if v == 0 { tmp[0] = b'0'; k = 1; }
                while v > 0 { tmp[k] = digits[(v % base) as usize]; v /= base; k += 1; }
                for i in 0..k { buf[*len] = tmp[k - 1 - i]; *len += 1; }
            };
            let sext = |v: u64| -> i64 { match long { 2 => v as i64, -1 => v as i16 as i64, -2 => v as i8 as i64, _ => v as i32 as i64 } };
            let zext = |v: u64| -> u64 { match long { 2 => v, -1 => v as u16 as u64, -2 => v as u8 as u64, _ => v as u32 as u64 } };
            match conv {
                b'%' => { emit(b'%', &mut n); continue }
                b'c' => { buf[0] = a.int() as u8; len = 1; }
                b's' => {
                    let s = a.int() as *const u8;
                    let s = if s.is_null() { b"(null)\0".as_ptr() } else { s };
                    let mut l = strlen(s);
                    if let Some(pr) = prec { l = l.min(pr); }
                    let pad = width.saturating_sub(l);
                    if !left { for _ in 0..pad { emit(b' ', &mut n); } }
                    for i in 0..l { emit(*s.add(i), &mut n); }
                    if left { for _ in 0..pad { emit(b' ', &mut n); } }
                    continue;
                }
                b'd' | b'i' => {
                    let v = sext(a.int());
                    if v < 0 { prefix = b"-"; } else if plus { prefix = b"+"; } else if space { prefix = b" "; }
                    push_num(v.unsigned_abs(), 10, false, &mut buf, &mut len);
                }
                b'u' => push_num(zext(a.int()), 10, false, &mut buf, &mut len),
                b'x' | b'X' => { let v = zext(a.int()); if alt && v != 0 { prefix = if conv == b'x' { b"0x" } else { b"0X" }; } push_num(v, 16, conv == b'X', &mut buf, &mut len) }
                b'o' => push_num(zext(a.int()), 8, false, &mut buf, &mut len),
                b'p' => { prefix = b"0x"; push_num(a.int(), 16, false, &mut buf, &mut len) }
                _ => { emit(b'%', &mut n); emit(conv, &mut n); continue }
            }
            // precision for integers = minimum digits
            let digits = len.max(prec.unwrap_or(0));
            let body = prefix.len() + digits;
            let pad = width.saturating_sub(body);
            let zpad = zero && !left && prec.is_none();
            if !left && !zpad { for _ in 0..pad { emit(b' ', &mut n); } }
            for &c in prefix { emit(c, &mut n); }
            if zpad { for _ in 0..pad { emit(b'0', &mut n); } }
            for _ in len..digits { emit(b'0', &mut n); }
            for &c in &buf[..len] { emit(c, &mut n); }
            if left { for _ in 0..pad { emit(b' ', &mut n); } }
        }
    }
    n
}

pub(super) unsafe fn snprintf_into(buf: *mut u8, size: u32, fmt: *const u8, a: &mut dyn Args) -> i32 {
    let mut i = 0usize;
    let cap = size as usize;
    let n = unsafe { format(&mut |c| { if i + 1 < cap { *buf.add(i) = c; } i += 1; }, fmt, a) };
    if cap > 0 { unsafe { *buf.add(i.min(cap - 1)) = 0; } }
    n as i32
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_snprintf(buf: *mut u8, size: u32, fmt: *const u8, mut args: ...) -> i32 {
    unsafe { snprintf_into(buf, size, fmt, &mut args) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_vsnprintf(buf: *mut u8, size: u32, fmt: *const u8, mut args: core::ffi::VaList) -> i32 {
    unsafe { snprintf_into(buf, size, fmt, &mut args) }
}
pub(super) fn print_c(fmt: *const u8, a: &mut dyn Args) {
    let mut line = alloc::vec::Vec::with_capacity(128);
    unsafe { format(&mut |c| line.push(c), fmt, a) };
    crate::print!("{}", core::str::from_utf8(&line).unwrap_or("<nvrm: bad utf8>"));
}
/// Lowest `NV_DBG_*` level `nv_printf` prints: errors only.
static NV_DEBUG_LEVEL: AtomicI32 = AtomicI32::new(NV_DBG_ERRORS);
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_printf(level: u32, fmt: *const u8, mut args: ...) -> i32 {
    if (level as i32) < NV_DEBUG_LEVEL.load(Ordering::Relaxed) { return 0 }
    print_c(fmt, &mut args);
    0
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_log_error(fmt: *const u8, mut args: core::ffi::VaList) { print_c(fmt, &mut args) }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn out_string(s: *const u8) {
    let b = unsafe { core::slice::from_raw_parts(s, strlen(s)) };
    crate::print!("{}", core::str::from_utf8(b).unwrap_or(""));
}
#[unsafe(no_mangle)] pub extern "C" fn os_dbg_init() {}
#[unsafe(no_mangle)] pub extern "C" fn os_dbg_set_level(l: u32) { NV_DEBUG_LEVEL.store(l as i32, Ordering::Relaxed) }
#[unsafe(no_mangle)] pub extern "C" fn os_dbg_breakpoint() { crate::println!("nvidia: RM breakpoint"); }
#[unsafe(no_mangle)] pub extern "C" fn os_dump_stack() {}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_bug_check(code: u32, msg: *const u8) {
    let b = unsafe { core::slice::from_raw_parts(msg, strlen(msg)) };
    panic!("nvidia: RM bug check {code:#x}: {}", core::str::from_utf8(b).unwrap_or("?"));
}

// ---- time ----
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_get_system_time(sec: *mut u32, usec: *mut u32) -> NvStatus {
    let t = crate::time::realtime();
    unsafe { *sec = (t / 1_000_000_000) as u32; *usec = ((t % 1_000_000_000) / 1000) as u32; }
    NV_OK
}
#[unsafe(no_mangle)] pub extern "C" fn os_get_monotonic_time_ns() -> u64 { crate::time::now() }
#[unsafe(no_mangle)] pub extern "C" fn os_get_monotonic_time_ns_hr() -> u64 { crate::time::now() }
#[unsafe(no_mangle)] pub extern "C" fn os_get_monotonic_tick_resolution_ns() -> u64 { 1 }
#[unsafe(no_mangle)] pub extern "C" fn os_get_cpu_frequency() -> u64 { crate::time::tsc_khz() / 1000 }
fn spin_ns(ns: u64) { let end = crate::time::now() + ns; while crate::time::now() < end { cpu::pause(); } }
#[unsafe(no_mangle)]
pub extern "C" fn os_delay(ms: u32) -> NvStatus {
    // sleep when a real task can block, else spin
    if may_sleep() { let _ = crate::task::wait::sleep_until(crate::time::now() + ms as u64 * 1_000_000); } else { spin_ns(ms as u64 * 1_000_000); }
    NV_OK
}
#[unsafe(no_mangle)] pub extern "C" fn os_delay_us(us: u32) -> NvStatus { spin_ns(us as u64 * 1000); NV_OK }

// ---- processes and CPUs ----
pub(super) fn in_task() -> bool { crate::task::current().tid != 0 }
pub(super) fn may_sleep() -> bool { in_task() && cpu::irq_enabled() }
#[unsafe(no_mangle)] pub extern "C" fn os_get_current_process() -> u32 { if in_task() { crate::task::current().pid() as u32 } else { 0 } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_get_current_process_name(buf: *mut u8, len: u32) {
    if len == 0 { return }
    let comm = *crate::task::current().comm.lock();
    let n = comm.iter().position(|&c| c == 0).unwrap_or(16).min(len as usize - 1);
    unsafe { core::ptr::copy_nonoverlapping(comm.as_ptr(), buf, n); *buf.add(n) = 0; }
}
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_get_current_thread(t: *mut u64) -> NvStatus { unsafe { *t = crate::task::current().tid as u64 }; NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn os_get_current_process_flags() -> u32 { if in_task() { 0 } else { 1 } }
#[unsafe(no_mangle)] pub extern "C" fn os_get_cpu_count() -> u32 { crate::arch::smp::online_cpus().max(1) }
#[unsafe(no_mangle)] pub extern "C" fn os_get_cpu_number() -> u32 { crate::arch::gdt::cpu_id() }
#[unsafe(no_mangle)] pub extern "C" fn os_is_isr() -> u8 { crate::arch::gdt::in_irq() as u8 }
#[unsafe(no_mangle)] pub extern "C" fn os_semaphore_may_sleep() -> u8 { may_sleep() as u8 }
#[unsafe(no_mangle)] pub extern "C" fn os_schedule() -> NvStatus { if may_sleep() { crate::task::sched::schedule(); } NV_OK }
fn euid() -> u32 { if in_task() { crate::task::current().proc.creds().euid } else { 0 } }
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_get_euid(e: *mut u32) -> NvStatus { unsafe { *e = euid() }; NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn os_is_administrator() -> u8 { (euid() == 0) as u8 }
#[unsafe(no_mangle)] pub extern "C" fn os_check_access(_right: u32) -> u8 { (euid() == 0) as u8 }
#[unsafe(no_mangle)] pub extern "C" fn os_get_max_user_va() -> u64 { 0x7fff_ffff_f000 }
#[unsafe(no_mangle)] pub extern "C" fn os_is_init_ns() -> u8 { 1 }

// ---- platform facts ----
#[repr(C)] pub struct OsVersionInfo { major: u32, minor: u32, build: u32, version: *const u8, date: *const u8 }
const _: () = {
    use core::mem::offset_of;
    assert!(size_of::<OsVersionInfo>() == OS_VERSION_INFO_SIZE);
    assert!(offset_of!(OsVersionInfo, minor) == OS_VERSION_INFO_MINOR);
    assert!(offset_of!(OsVersionInfo, build) == OS_VERSION_INFO_BUILD);
    assert!(offset_of!(OsVersionInfo, version) == OS_VERSION_INFO_VERSION);
    assert!(offset_of!(OsVersionInfo, date) == OS_VERSION_INFO_DATE);
};
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_get_version_info(v: *mut OsVersionInfo) -> NvStatus {
    unsafe { *v = OsVersionInfo { major: 7, minor: 3, build: 6, version: b"7.3.6-ferrite\0".as_ptr(), date: b"#1 SMP PREEMPT_DYNAMIC ferrite\0".as_ptr() } };
    NV_OK
}
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_get_is_openrm(b: *mut u8) -> NvStatus { unsafe { *b = 1 }; NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn os_is_efi_enabled() -> u8 { (crate::cmdline().contains("efifb=")) as u8 }
#[unsafe(no_mangle)] pub extern "C" fn os_is_xen_dom0() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn os_is_vgx_hyper() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn os_is_grid_supported() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn os_get_grid_csp_support() -> u32 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn os_is_nvswitch_present() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn os_supports_kernel_suspend_notifiers() -> u8 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn os_cgroup_implementation() -> u32 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn os_pci_remove_supported() -> u8 { 0 }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_get_random_bytes(b: *mut u8, n: u16) -> NvStatus {
    crate::random::fill(unsafe { core::slice::from_raw_parts_mut(b, n as usize) });
    NV_OK
}
#[unsafe(no_mangle)] pub extern "C" fn os_flush_cpu_cache_all() -> NvStatus { unsafe { core::arch::asm!("wbinvd") }; NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn os_flush_user_cache() -> NvStatus { NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn os_flush_cpu_write_combine_buffer() { unsafe { core::arch::asm!("sfence") } }
#[unsafe(no_mangle)] pub extern "C" fn os_disable_console_access() {}
#[unsafe(no_mangle)] pub extern "C" fn os_enable_console_access() {}

// ---- port I/O ----
#[unsafe(no_mangle)] pub extern "C" fn os_io_read_byte(p: u32) -> u8 { unsafe { cpu::inb(p as u16) } }
#[unsafe(no_mangle)] pub extern "C" fn os_io_read_word(p: u32) -> u16 { let v: u16; unsafe { core::arch::asm!("in ax, dx", out("ax") v, in("dx") p as u16) }; v }
#[unsafe(no_mangle)] pub extern "C" fn os_io_read_dword(p: u32) -> u32 { unsafe { cpu::inl(p as u16) } }
#[unsafe(no_mangle)] pub extern "C" fn os_io_write_byte(p: u32, v: u8) { unsafe { cpu::outb(p as u16, v) } }
#[unsafe(no_mangle)] pub extern "C" fn os_io_write_word(p: u32, v: u16) { unsafe { cpu::outw(p as u16, v) } }
#[unsafe(no_mangle)] pub extern "C" fn os_io_write_dword(p: u32, v: u32) { unsafe { cpu::outl(p as u16, v) } }

// ---- MMIO mappings ----
#[unsafe(no_mangle)]
pub extern "C" fn os_map_kernel_space(start: u64, size: u64, mode: u32) -> *mut c_void {
    if mode == NV_MEMORY_CACHED {
        let off = start & 0xfff;
        let base = start & !0xfff;
        let n = (size + off).div_ceil(4096) as usize;
        let mut pages = alloc::vec::Vec::with_capacity(n);
        for i in 0..n { pages.push(base + (i as u64) * 4096); }
        let va = crate::mm::paging::vmap_pages(&pages, 0);
        return (va + off) as *mut c_void;
    }
    crate::mm::paging::ioremap(start, size, mode == NV_MEMORY_WRITECOMBINED) as *mut c_void
}
#[unsafe(no_mangle)]
pub extern "C" fn os_unmap_kernel_space(va: *mut c_void, size: u64) {
    if va.is_null() || size == 0 { return }
    let addr = va as u64;
    let off = addr & 0xfff;
    let n = (size + off).div_ceil(4096) as usize;
    crate::mm::paging::vunmap_pages(addr, n);
}

// ---- locks ----
struct NvSpinLock {
    locked: AtomicBool,
    holder: core::sync::atomic::AtomicU32,
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_alloc_spinlock(out: *mut *mut c_void) -> NvStatus {
    unsafe {
        *out = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(NvSpinLock {
            locked: AtomicBool::new(false),
            holder: core::sync::atomic::AtomicU32::new(u32::MAX),
        })) as *mut c_void;
    }
    NV_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_free_spinlock(l: *mut c_void) {
    drop(unsafe { alloc::boxed::Box::from_raw(l as *mut NvSpinLock) })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_acquire_spinlock(l: *mut c_void) -> u64 {
    let flags = cpu::irq_save();
    let lock = unsafe { &*(l as *const NvSpinLock) };
    if lock.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        let mut spins = 0u32;
        let mut start_tsc = 0u64;
        while lock.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            while lock.locked.load(Ordering::Relaxed) {
                cpu::pause();
                spins = spins.wrapping_add(1);
                if (spins & 0x3ff) == 0 && !crate::arch::smp::is_panicking() {
                    let khz = crate::time::tsc_khz();
                    if khz > 0 {
                        let now = cpu::rdtsc();
                        if start_tsc == 0 {
                            start_tsc = now;
                        } else if now.saturating_sub(start_tsc) > khz.saturating_mul(5_000) {
                            let holder = lock.holder.load(Ordering::Relaxed);
                            if holder < crate::arch::smp::online_cpus() {
                                crate::time::capture_cpu_nmi(holder as usize);
                            }
                            panic!(
                                "nv os_acquire_spinlock deadlock on CPU {} (held by CPU {}, lock={:#x})",
                                crate::arch::gdt::cpu_id_safe(), holder, l as usize
                            );
                        }
                    }
                }
            }
        }
    }
    lock.holder.store(crate::arch::gdt::cpu_id_safe(), Ordering::Relaxed);
    flags as u64
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_release_spinlock(l: *mut c_void, flags: u64) {
    let lock = unsafe { &*(l as *const NvSpinLock) };
    lock.holder.store(u32::MAX, Ordering::Relaxed);
    lock.locked.store(false, Ordering::Release);
    cpu::irq_restore(flags != 0);
}

/// Sleeping counting semaphore; mutexes are semaphores of 1.
pub struct Sem { count: SpinLock<i64>, wq: WaitQueue }
fn sem_new(n: i64) -> *mut c_void { alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Sem { count: SpinLock::new(n), wq: WaitQueue::new() })) as *mut c_void }
fn sem<'a>(p: *mut c_void) -> &'a Sem { unsafe { &*(p as *const Sem) } }
fn sem_try(s: &Sem) -> bool { let mut c = s.count.lock(); if *c > 0 { *c -= 1; true } else { false } }
fn sem_down(s: &Sem) {
    while !sem_try(s) {
        if may_sleep() {
            crate::task::wait::wait_uninterruptible(&[&s.wq], || {
                let mut c = s.count.lock();
                if *c > 0 { *c -= 1; Some(()) } else { None }
            });
            return;
        } else {
            cpu::pause();
        }
    }
}
fn sem_up(s: &Sem) { *s.count.lock() += 1; s.wq.wake_all(); }
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_alloc_mutex(out: *mut *mut c_void) -> NvStatus { unsafe { *out = sem_new(1) }; NV_OK }
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_free_mutex(p: *mut c_void) { drop(unsafe { alloc::boxed::Box::from_raw(p as *mut Sem) }) }
#[unsafe(no_mangle)] pub extern "C" fn os_acquire_mutex(p: *mut c_void) -> NvStatus { sem_down(sem(p)); NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn os_cond_acquire_mutex(p: *mut c_void) -> NvStatus { if sem_try(sem(p)) { NV_OK } else { NV_ERR_TIMEOUT } }
#[unsafe(no_mangle)] pub extern "C" fn os_release_mutex(p: *mut c_void) { sem_up(sem(p)) }
#[unsafe(no_mangle)] pub extern "C" fn os_alloc_semaphore(n: u32) -> *mut c_void { sem_new(n as i64) }
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_free_semaphore(p: *mut c_void) { drop(unsafe { alloc::boxed::Box::from_raw(p as *mut Sem) }) }
#[unsafe(no_mangle)] pub extern "C" fn os_acquire_semaphore(p: *mut c_void) -> NvStatus { sem_down(sem(p)); NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn os_cond_acquire_semaphore(p: *mut c_void) -> NvStatus { if sem_try(sem(p)) { NV_OK } else { NV_ERR_TIMEOUT } }
#[unsafe(no_mangle)] pub extern "C" fn os_release_semaphore(p: *mut c_void) -> NvStatus { sem_up(sem(p)); NV_OK }

/// Readers-writer lock: count > 0 readers, -1 writer.
pub struct RwLock { st: SpinLock<i64>, wq: WaitQueue }
fn rw<'a>(p: *mut c_void) -> &'a RwLock { unsafe { &*(p as *const RwLock) } }
fn rw_try(l: &RwLock, write: bool) -> bool {
    let mut s = l.st.lock();
    if write { if *s == 0 { *s = -1; return true } } else if *s >= 0 { *s += 1; return true }
    false
}
fn rw_wait(l: &RwLock, write: bool) {
    while !rw_try(l, write) {
        if may_sleep() {
            crate::task::wait::wait_uninterruptible(&[&l.wq], || {
                let mut s = l.st.lock();
                if write {
                    if *s == 0 { *s = -1; return Some(()) }
                } else if *s >= 0 {
                    *s += 1;
                    return Some(());
                }
                None
            });
            return;
        } else {
            cpu::pause();
        }
    }
}
#[unsafe(no_mangle)] pub extern "C" fn os_alloc_rwlock() -> *mut c_void { alloc::boxed::Box::into_raw(alloc::boxed::Box::new(RwLock { st: SpinLock::new(0), wq: WaitQueue::new() })) as *mut c_void }
#[unsafe(no_mangle)] pub unsafe extern "C" fn os_free_rwlock(p: *mut c_void) { drop(unsafe { alloc::boxed::Box::from_raw(p as *mut RwLock) }) }
#[unsafe(no_mangle)] pub extern "C" fn os_acquire_rwlock_read(p: *mut c_void) -> NvStatus { rw_wait(rw(p), false); NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn os_acquire_rwlock_write(p: *mut c_void) -> NvStatus { rw_wait(rw(p), true); NV_OK }
#[unsafe(no_mangle)] pub extern "C" fn os_cond_acquire_rwlock_read(p: *mut c_void) -> NvStatus { if rw_try(rw(p), false) { NV_OK } else { NV_ERR_TIMEOUT } }
#[unsafe(no_mangle)] pub extern "C" fn os_cond_acquire_rwlock_write(p: *mut c_void) -> NvStatus { if rw_try(rw(p), true) { NV_OK } else { NV_ERR_TIMEOUT } }
#[unsafe(no_mangle)] pub extern "C" fn os_release_rwlock_read(p: *mut c_void) { let l = rw(p); *l.st.lock() -= 1; l.wq.wake_all(); }
#[unsafe(no_mangle)] pub extern "C" fn os_release_rwlock_write(p: *mut c_void) { let l = rw(p); *l.st.lock() = 0; l.wq.wake_all(); }

// ---- process identity ----
/// get_task_pid(current, PIDTYPE_TGID): a reference to the process's pid.
/// ferrite has one pid namespace, so the reference is just the tgid on the
/// heap; os_find_ns_pid reads it back, as pid_vnr does.
#[unsafe(no_mangle)]
pub extern "C" fn os_get_pid_info() -> *mut c_void { alloc::boxed::Box::into_raw(alloc::boxed::Box::new(os_get_current_process())) as *mut c_void }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_put_pid_info(p: *mut c_void) { if !p.is_null() { drop(unsafe { alloc::boxed::Box::from_raw(p as *mut u32) }) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn os_find_ns_pid(p: *mut c_void, ns_pid: *mut u32) -> NvStatus {
    if p.is_null() || ns_pid.is_null() { return NV_ERR_INVALID_ARGUMENT }
    unsafe { *ns_pid = *(p as *const u32) };
    NV_OK
}
