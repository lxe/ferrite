//! ferrite-loader: a UEFI application that boots ferrite through the same
//! PVH entry point QEMU's `-kernel` uses.
//!
//! From the volume it was loaded from it reads:
//!   \EFI\ferrite\ferrite         kernel ELF (required)
//!   \EFI\ferrite\initramfs.cpio.zst  zstd initramfs, decompressed here
//!   \EFI\ferrite\initramfs.cpio  plain initramfs, used when there is no .zst
//!                                (optional: no module if neither exists)
//!   \EFI\ferrite\cmdline.txt     kernel command line (optional: empty), unless
//!                                the boot manager passed options (a systemd-boot
//!                                entry's `options` line), which win
//!
//! Then it loads the kernel's PT_LOAD segments at their physical addresses,
//! puts the uncompressed initramfs below 4 GiB if it fits (above otherwise),
//! builds a PVH `hvm_start_info` (cmdline,
//! one module, ACPI RSDP, E820 map converted from the UEFI memory map),
//! appends `efifb=<base>,<width>,<height>,<stride>,<bgrx|rgbx>` for the GOP
//! framebuffer, exits boot services and drops to 32-bit protected mode to
//! jump to the PVH entry (see trampoline.rs).
//!
//! It never calls SetVariable and never writes to any disk: the only
//! firmware services used are file reads, page allocations, the memory map,
//! GOP mode queries, the configuration table and console output.

#![no_std]
#![no_main]

extern crate alloc;

mod elf;
mod pvh;
mod trampoline;
mod zst;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;
use uefi::boot::{self, AllocateType, MemoryType, OpenProtocolAttributes, OpenProtocolParams};
use uefi::mem::memory_map::MemoryMap;
use uefi::prelude::*;
use uefi::proto::console::gop::{GraphicsOutput, PixelFormat};
use uefi::proto::media::file::{File, FileAttribute, FileInfo, FileMode, FileType};
use uefi::proto::security::MemoryProtection;
use uefi::table::cfg::ConfigTableEntry;
use uefi::{CStr16, cstr16, println};

const KERNEL_PATH: &CStr16 = cstr16!("\\EFI\\ferrite\\ferrite");
const INITRD_PATH: &CStr16 = cstr16!("\\EFI\\ferrite\\initramfs.cpio");
const INITRD_ZST_PATH: &CStr16 = cstr16!("\\EFI\\ferrite\\initramfs.cpio.zst");
const CMDLINE_PATH: &CStr16 = cstr16!("\\EFI\\ferrite\\cmdline.txt");

/// Highest address for anything the 32-bit entry or the kernel's boot page
/// tables (which map only the first 4 GiB) must reach.
const BELOW_4G: u64 = 0xffff_f000;
const PAGE: u64 = 4096;

/// Layout of the boot-info block (one allocation below 4 GiB, reported to the
/// kernel as E820 reserved so it survives as long as the kernel needs it).
const BI_START_INFO: u64 = 0x0;
const BI_MODLIST: u64 = 0x40;
const BI_CMDLINE: u64 = 0x1000; // two pages: the kernel reads at most 4096 bytes
const BI_MEMMAP: u64 = 0x3000;
const CMDLINE_MAX: usize = 4095;

/// Everything the post-ExitBootServices code needs, as plain numbers.
struct Prepared {
    entry: u32,
    tramp_page: u64,
    bootinfo: u64,
    bootinfo_len: u64,
    memmap_cap: usize,
}

#[entry]
fn main() -> Status {
    // uefi-rs's helpers give us println! on ConOut; the global allocator works
    // until ExitBootServices.
    if let Err(e) = uefi::helpers::init() {
        return e.status();
    }
    println!("ferrite-loader {}: booting ferrite via its PVH entry", env!("CARGO_PKG_VERSION"));
    // The boot manager arms a 5-minute watchdog; reading and decompressing a
    // multi-GB initramfs on slow firmware could get close. Timeout 0 disarms it.
    let _ = boot::set_watchdog_timer(0, 0x10000, None);
    match prepare() {
        Ok(p) => boot_kernel(p),
        Err(msg) => {
            println!("ferrite-loader: FAILED: {}", msg);
            println!("ferrite-loader: returning to the boot menu in 15 s");
            boot::stall(core::time::Duration::from_secs(15));
            Status::LOAD_ERROR
        }
    }
}

/// The options the boot manager passed in LoadedImage, if they are printable
/// text. Firmware boot entries can carry binary data there, which is ignored.
fn load_options() -> Option<String> {
    let li = boot::open_protocol_exclusive::<uefi::proto::loaded_image::LoadedImage>(boot::image_handle()).ok()?;
    let s = String::from(li.load_options_as_cstr16().ok()?);
    let s = String::from(s.trim());
    (!s.is_empty() && s.bytes().all(|b| (0x20..0x7f).contains(&b))).then_some(s)
}

/// All the work that needs boot services. Every Vec and protocol handle is
/// dropped before this returns, so nothing touches the firmware allocator or
/// CloseProtocol after ExitBootServices.
fn prepare() -> Result<Prepared, String> {
    // --- files from the volume the loader was loaded from (LoadedImage -> SimpleFileSystem)
    let boot_opts = load_options();
    let mut sfs = boot::get_image_file_system(boot::image_handle()).map_err(|e| alloc::format!("no file system on the boot volume: {e:?}"))?;
    let mut root = sfs.open_volume().map_err(|e| alloc::format!("open_volume: {e:?}"))?;
    let custom_kpath = boot_opts.as_deref()
        .and_then(|o| o.split_ascii_whitespace().find_map(|t| t.strip_prefix("ferrite.kernel=")))
        .filter(|n| !n.is_empty() && !n.contains('/') && !n.contains('\\') && !n.contains(".."))
        .and_then(|n| uefi::CString16::try_from(alloc::format!("\\EFI\\ferrite\\{n}").as_str()).ok());
    let kpath: &CStr16 = custom_kpath.as_deref().unwrap_or(KERNEL_PATH);
    let kernel = read_file(&mut root, kpath)?.ok_or_else(|| alloc::format!("{kpath} not found"))?;
    println!("ferrite-loader: read {} ({} bytes)", kpath, kernel.len());
    // initramfs.cpio.zst wins over initramfs.cpio when both are present
    let t = Timer::start();
    let (initrd, compressed) = match read_file(&mut root, INITRD_ZST_PATH)? {
        Some(d) => (Some(d), true),
        None => (read_file(&mut root, INITRD_PATH)?, false),
    };
    match &initrd {
        Some(d) => println!("ferrite-loader: read {} ({} bytes) {}", if compressed { INITRD_ZST_PATH } else { INITRD_PATH }, d.len(), t.rate(d.len())),
        None => println!("ferrite-loader: warning: no {} or {}, booting without an initramfs", INITRD_ZST_PATH, INITRD_PATH),
    }
    let cmdline_file = read_file(&mut root, CMDLINE_PATH)?;
    if cmdline_file.is_none() { println!("ferrite-loader: warning: {} not found, empty cmdline", CMDLINE_PATH) }
    drop(root);
    drop(sfs);

    // --- kernel image
    let elf = elf::Elf::parse(&kernel)?;
    let entry = elf.pvh_entry()?;
    let lo = elf.loads().map(|s| s.paddr).min().ok_or("kernel has no PT_LOAD segments")? & !(PAGE - 1);
    let hi = elf.loads().map(|s| s.paddr + s.memsz).max().unwrap().next_multiple_of(PAGE);
    let pages = ((hi - lo) / PAGE) as usize;
    if boot::allocate_pages(AllocateType::Address(lo), MemoryType::LOADER_DATA, pages).is_err() {
        dump_overlapping(lo, hi);
        return Err(alloc::format!("kernel needs physical {lo:#x}-{hi:#x}, which the firmware will not give us (see the map above)"));
    }
    unsafe { core::ptr::write_bytes(lo as *mut u8, 0, (hi - lo) as usize) };
    for s in elf.loads() {
        let src = elf.bytes(&s)?;
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), s.paddr as *mut u8, src.len()) };
    }
    println!("ferrite-loader: kernel at {lo:#x}-{hi:#x}, PVH entry {entry:#x}");
    drop(kernel);

    // --- initramfs: below 4 GiB when it fits there, anywhere otherwise. The
    // kernel only touches it through its direct map, after mm::paging::init
    // has mapped all of RAM, so above 4 GiB is fine (see kmain).
    let (rd_pa, rd_len) = match initrd {
        Some(d) if !d.is_empty() && compressed => {
            let t = Timer::start();
            let (pa, len) = zst::decompress(&d)?;
            println!("ferrite-loader: decompressed {} -> {len} bytes {} (output rate)", d.len(), t.rate(len as usize));
            println!("ferrite-loader: initramfs at {pa:#x}-{:#x}", pa + len);
            (pa, len)
        }
        Some(d) if !d.is_empty() => {
            let pa = alloc_pages_prefer_low(d.len().div_ceil(PAGE as usize), "initramfs")?;
            unsafe { core::ptr::copy_nonoverlapping(d.as_ptr(), pa as *mut u8, d.len()) };
            println!("ferrite-loader: initramfs at {pa:#x}-{:#x}", pa + d.len() as u64);
            (pa, d.len() as u64)
        }
        _ => (0, 0),
    };

    // --- command line: the boot manager's options, else cmdline.txt (whitespace-trimmed), + efifb=...
    let mut cmdline = String::new();
    if let Some(o) = boot_opts {
        println!("ferrite-loader: using the boot entry's options instead of {}", CMDLINE_PATH);
        cmdline.push_str(o.trim());
    } else if let Some(c) = &cmdline_file {
        cmdline.push_str(core::str::from_utf8(c).map_err(|_| "cmdline.txt is not UTF-8")?.trim());
    }
    match framebuffer(&cmdline) {
        Some(fb) => {
            if !cmdline.is_empty() { cmdline.push(' ') }
            cmdline.push_str(&fb);
        }
        None => println!("ferrite-loader: warning: no usable GOP framebuffer, no efifb= passed"),
    }
    if cmdline.len() > CMDLINE_MAX { return Err(alloc::format!("cmdline is {} bytes, max {CMDLINE_MAX}", cmdline.len())) }
    println!("ferrite-loader: cmdline '{}'", cmdline);

    // --- ACPI RSDP from the configuration table (ACPI 2.0, else 1.0)
    let rsdp = uefi::system::with_config_table(|t| {
        t.iter().find(|e| e.guid == ConfigTableEntry::ACPI2_GUID)
            .or_else(|| t.iter().find(|e| e.guid == ConfigTableEntry::ACPI_GUID))
            .map(|e| e.address as u64)
    });
    match rsdp {
        Some(r) => println!("ferrite-loader: ACPI RSDP at {r:#x}"),
        None => println!("ferrite-loader: warning: no ACPI RSDP in the configuration table"),
    }

    // --- boot-info block: start_info, module list, cmdline, E820 map.
    // Size the map for twice the current UEFI map plus slack: the final map
    // (taken inside ExitBootServices) can only grow by a few entries, and
    // carving our own block out of RAM adds at most two.
    let cur = boot::memory_map(MemoryType::LOADER_DATA).map_err(|e| alloc::format!("GetMemoryMap: {e:?}"))?;
    let memmap_cap = (cur.len() * 2 + 64).max(256);
    drop(cur);
    let bootinfo_len = (BI_MEMMAP + (memmap_cap * size_of::<pvh::MemEntry>()) as u64).next_multiple_of(PAGE);
    let bootinfo = alloc_below_4g((bootinfo_len / PAGE) as usize, MemoryType::LOADER_DATA, "boot info")?;
    unsafe {
        core::ptr::write_bytes(bootinfo as *mut u8, 0, bootinfo_len as usize);
        core::ptr::copy_nonoverlapping(cmdline.as_ptr(), (bootinfo + BI_CMDLINE) as *mut u8, cmdline.len());
        let si = &mut *((bootinfo + BI_START_INFO) as *mut pvh::StartInfo);
        si.magic = pvh::START_INFO_MAGIC;
        si.version = 1;
        si.cmdline_paddr = bootinfo + BI_CMDLINE;
        si.rsdp_paddr = rsdp.unwrap_or(0);
        si.memmap_paddr = bootinfo + BI_MEMMAP;
        if rd_len != 0 {
            let m = &mut *((bootinfo + BI_MODLIST) as *mut pvh::ModEntry);
            m.paddr = rd_pa;
            m.size = rd_len;
            si.nr_modules = 1;
            si.modlist_paddr = bootinfo + BI_MODLIST;
        }
    }
    println!("ferrite-loader: start_info at {bootinfo:#x} ({} KiB block, room for {memmap_cap} E820 entries)", bootinfo_len / 1024);

    // --- trampoline page: below 4 GiB, executable. LOADER_CODE is not NX
    // under EDK2's default policy; if the firmware has the memory attribute
    // protocol, clear XP/RO on the page explicitly too.
    let tramp_page = alloc_below_4g(1, MemoryType::LOADER_CODE, "trampoline")?;
    make_executable(tramp_page);

    Ok(Prepared { entry, tramp_page, bootinfo, bootinfo_len, memmap_cap })
}

fn boot_kernel(p: Prepared) -> ! {
    println!("ferrite-loader: exiting boot services and jumping to {:#x}", p.entry);
    // uefi-rs gets the map and calls ExitBootServices, and on a stale map key
    // fetches a fresh map and retries once (UEFI spec 7.4, same as Linux's
    // EFI stub). If both fail it resets the machine; ConOut is gone by then.
    let mm = unsafe { boot::exit_boot_services(None) };
    // From here on: no boot services, no allocation, no println!.
    let ents = unsafe {
        core::slice::from_raw_parts_mut((p.bootinfo + BI_MEMMAP) as *mut pvh::MemEntry, p.memmap_cap)
    };
    let carve = [(p.bootinfo, p.bootinfo + p.bootinfo_len)];
    let n = match pvh::build_e820(&mm, ents, &carve) {
        Some(n) => n,
        None => {
            serial_line(format_args!("ferrite-loader: E820 buffer too small ({} entries); halting", p.memmap_cap));
            loop { unsafe { core::arch::asm!("cli; hlt") } }
        }
    };
    unsafe { (*((p.bootinfo + BI_START_INFO) as *mut pvh::StartInfo)).memmap_entries = n as u32 };
    core::mem::forget(mm); // its buffer is ordinary RAM to the kernel now
    serial_line(format_args!("ferrite-loader: {n} E820 entries; entering ferrite at {:#x}, start_info {:#x}", p.entry, p.bootinfo));
    unsafe { trampoline::enter(p.tramp_page, p.bootinfo as u32, p.entry) }
}

/// Read a whole file; Ok(None) if it does not exist.
fn read_file(root: &mut uefi::proto::media::file::Directory, path: &CStr16) -> Result<Option<Vec<u8>>, String> {
    let h = match root.open(path, FileMode::Read, FileAttribute::empty()) {
        Ok(h) => h,
        Err(e) if e.status() == Status::NOT_FOUND => return Ok(None),
        Err(e) => return Err(alloc::format!("open {path}: {e:?}")),
    };
    let mut f = match h.into_type().map_err(|e| alloc::format!("open {path}: {e:?}"))? {
        FileType::Regular(f) => f,
        FileType::Dir(_) => return Err(alloc::format!("{path} is a directory")),
    };
    let info = f.get_boxed_info::<FileInfo>().map_err(|e| alloc::format!("stat {path}: {e:?}"))?;
    let size = info.file_size() as usize;
    let mut buf = Vec::new();
    buf.try_reserve_exact(size).map_err(|_| alloc::format!("no memory for {path} ({size} bytes)"))?;
    buf.resize(size, 0);
    // 16 MiB per Read call: some firmware FAT drivers misbehave on huge reads,
    // and a dot per 256 MiB shows the read is alive.
    let mut off = 0;
    while off < buf.len() {
        let end = (off + (16 << 20)).min(buf.len());
        let n = f.read(&mut buf[off..end]).map_err(|e| alloc::format!("read {path}: {e:?}"))?;
        if n == 0 { return Err(alloc::format!("read {path}: short read at {off}")) }
        if (off + n) >> 28 != off >> 28 { uefi::print!(".") }
        off += n;
    }
    if size >= 1 << 28 { println!() }
    Ok(Some(buf))
}

/// Pages for big buffers: below 4 GiB if there is room, else the lowest free
/// range above that fits. Not AnyPages: EDK2 hands out the top of memory, and
/// ferrite sizes its direct map from the highest *usable* RAM address, which
/// excludes the initramfs; an initramfs at the very top of RAM would sit
/// outside the direct map (kernel/src/main.rs, `max_phys`).
pub(crate) fn alloc_pages_prefer_low(pages: usize, what: &str) -> Result<u64, String> {
    if let Ok(pa) = alloc_below_4g(pages, MemoryType::LOADER_DATA, what) { return Ok(pa) }
    let mm = boot::memory_map(MemoryType::LOADER_DATA).map_err(|e| alloc::format!("GetMemoryMap: {e:?}"))?;
    let mut free: Vec<(u64, u64)> = mm.entries()
        .filter(|d| d.ty == MemoryType::CONVENTIONAL && d.page_count >= pages as u64)
        .map(|d| (d.phys_start, d.page_count))
        .collect();
    drop(mm);
    free.sort_unstable();
    for (start, _) in free {
        if let Ok(p) = boot::allocate_pages(AllocateType::Address(start), MemoryType::LOADER_DATA, pages) {
            return Ok(p.as_ptr() as u64);
        }
    }
    Err(alloc::format!("no {} MiB of contiguous memory for the {what}", pages / 256))
}

pub(crate) fn free_pages(pa: u64, pages: usize) {
    if let Some(p) = core::ptr::NonNull::new(pa as *mut u8) {
        let _ = unsafe { boot::free_pages(p, pages) };
    }
}

/// Wall-clock timing from the TSC, calibrated once against the firmware's
/// Stall (good to a few percent, plenty for "how long did this take").
struct Timer(u64);
static TSC_PER_MS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
impl Timer {
    fn tsc() -> u64 { unsafe { core::arch::x86_64::_rdtsc() } }
    fn per_ms() -> u64 {
        use core::sync::atomic::Ordering::Relaxed;
        let mut r = TSC_PER_MS.load(Relaxed);
        if r == 0 {
            let t0 = Self::tsc();
            boot::stall(core::time::Duration::from_millis(20));
            r = ((Self::tsc() - t0) / 20).max(1);
            TSC_PER_MS.store(r, Relaxed);
        }
        r
    }
    fn start() -> Self { Self::per_ms(); Timer(Self::tsc()) }
    fn ms(&self) -> u64 { (Self::tsc() - self.0) / Self::per_ms() }
    fn elapsed(&self) -> String { let ms = self.ms(); alloc::format!("{}.{:03} s", ms / 1000, ms % 1000) }
    /// "in X s, Y MB/s" for `bytes` moved since start.
    fn rate(&self, bytes: usize) -> String {
        let ms = self.ms().max(1);
        alloc::format!("in {}, {} MB/s", self.elapsed(), bytes as u64 / 1000 / ms)
    }
}

fn alloc_below_4g(pages: usize, ty: MemoryType, what: &str) -> Result<u64, String> {
    boot::allocate_pages(AllocateType::MaxAddress(BELOW_4G), ty, pages)
        .map(|p| p.as_ptr() as u64)
        .map_err(|e| alloc::format!("no {} KiB below 4 GiB for the {what}: {e:?}", pages * 4))
}

fn make_executable(page: u64) {
    use uefi::mem::memory_map::MemoryAttribute;
    let Ok(h) = boot::get_handle_for_protocol::<MemoryProtection>() else { return };
    let Ok(mp) = boot::open_protocol_exclusive::<MemoryProtection>(h) else { return };
    match mp.clear_memory_attributes(page..page + PAGE, MemoryAttribute::EXECUTE_PROTECT | MemoryAttribute::READ_ONLY) {
        Ok(()) => println!("ferrite-loader: trampoline page {page:#x} made executable via the memory attribute protocol"),
        Err(e) => println!("ferrite-loader: warning: could not clear XP on the trampoline page: {e:?}"),
    }
}

#[derive(Clone, Copy)]
enum GopPref {
    Best,
    Keep,
    Exact(usize, usize),
}

fn parse_gop_pref(cmdline: &str) -> GopPref {
    let Some(val) = cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix("gop=")) else {
        return GopPref::Best;
    };
    if val == "keep" {
        return GopPref::Keep;
    }
    if let Some((ws, hs)) = val.split_once('x')
        && let (Ok(w), Ok(h)) = (ws.parse::<usize>(), hs.parse::<usize>())
        && w > 0 && h > 0 && w <= 8192 && h <= 8192
    {
        return GopPref::Exact(w, h);
    }
    GopPref::Best
}

/// The GOP framebuffer as `efifb=<phys hex>,<width>,<height>,<stride px>,<bgrx|rgbx>`.
/// Enumerates all GOP modes on every handle, selects the highest-resolution
/// linear 32bpp mode by default (override with `gop=keep` or `gop=WxH`), and
/// re-reads the framebuffer address/stride after any mode switch. Opens GOP
/// non-exclusively so the firmware console keeps drawing until ExitBootServices.
fn framebuffer(cmdline: &str) -> Option<String> {
    let pref = parse_gop_pref(cmdline);
    let handles = boot::find_handles::<GraphicsOutput>().ok()?;
    let mut chosen = None;
    for (i, &h) in handles.iter().enumerate() {
        let params = OpenProtocolParams { handle: h, agent: boot::image_handle(), controller: None };
        let Ok(mut gop) = (unsafe { boot::open_protocol::<GraphicsOutput>(params, OpenProtocolAttributes::GetProtocol) }) else { continue };
        let cur = gop.current_mode_info();
        let (cur_w, cur_h) = cur.resolution();
        let cur_fmt = cur.pixel_format();

        let mut linear = Vec::new();
        let mut seen_dims: Vec<(usize, usize)> = Vec::new();
        for m in gop.modes() {
            let mi = m.info();
            let (mw, mh) = mi.resolution();
            let mf = mi.pixel_format();
            if matches!(mf, PixelFormat::Bgr | PixelFormat::Rgb) && mw > 0 && mh > 0 && mw <= 8192 && mh <= 8192 {
                if !seen_dims.contains(&(mw, mh)) {
                    seen_dims.push((mw, mh));
                }
                linear.push(m);
            }
        }
        // Rank landscape modes above square/portrait, then highest pixel count, then widest
        let mode_rank = |w: usize, h: usize| -> (u8, u64, usize) {
            (u8::from(w > h), w as u64 * h as u64, w)
        };
        seen_dims.sort_by(|&(aw, ah), &(bw, bh)| mode_rank(bw, bh).cmp(&mode_rank(aw, ah)));
        let mut mode_list = String::new();
        for (idx, &(mw, mh)) in seen_dims.iter().enumerate() {
            if idx > 0 { mode_list.push(' '); }
            let _ = write!(mode_list, "{mw}x{mh}");
        }
        println!("ferrite-loader: GOP {i}: current {cur_w}x{cur_h} {:?}; {} linear modes: [{}]", cur_fmt, linear.len(), mode_list);

        if chosen.is_none() && !linear.is_empty() {
            match pref {
                GopPref::Keep => {}
                GopPref::Exact(tw, th) => {
                    if cur_w != tw || cur_h != th || !matches!(cur_fmt, PixelFormat::Bgr | PixelFormat::Rgb) {
                        if let Some(target) = linear.iter().find(|m| m.info().resolution() == (tw, th)) {
                            match gop.set_mode(target) {
                                Ok(()) => println!("ferrite-loader: GOP {i}: switched {cur_w}x{cur_h} -> {tw}x{th} (gop=)"),
                                Err(e) => println!("ferrite-loader: GOP {i}: set_mode {tw}x{th} failed ({e:?}), keeping {cur_w}x{cur_h}"),
                            }
                        } else {
                            println!("ferrite-loader: GOP {i}: requested {tw}x{th} not in GOP mode list, keeping {cur_w}x{cur_h}");
                        }
                    }
                }
                GopPref::Best => {
                    linear.sort_by(|a, b| {
                        let (aw, ah) = a.info().resolution();
                        let (bw, bh) = b.info().resolution();
                        mode_rank(bw, bh).cmp(&mode_rank(aw, ah))
                    });
                    for target in &linear {
                        let (tw, th) = target.info().resolution();
                        if tw == cur_w && th == cur_h && matches!(cur_fmt, PixelFormat::Bgr | PixelFormat::Rgb) {
                            break;
                        }
                        match gop.set_mode(target) {
                            Ok(()) => {
                                println!("ferrite-loader: GOP {i}: switched {cur_w}x{cur_h} -> {tw}x{th}");
                                break;
                            }
                            Err(e) => {
                                println!("ferrite-loader: GOP {i}: set_mode {tw}x{th} failed ({e:?}), trying next");
                            }
                        }
                    }
                }
            }
        }

        let info = gop.current_mode_info();
        let (w, hgt) = info.resolution();
        let fmt = info.pixel_format();
        let base = if fmt == PixelFormat::BltOnly { 0 } else { gop.frame_buffer().as_mut_ptr() as u64 };
        println!("ferrite-loader: GOP {i}: active {w}x{hgt} stride {} {:?} fb {base:#x}", info.stride(), fmt);
        let tag = match fmt { PixelFormat::Bgr => "bgrx", PixelFormat::Rgb => "rgbx", _ => continue };
        if chosen.is_none() && base != 0 {
            let mut s = String::new();
            let _ = write!(s, "efifb={base:#x},{w},{hgt},{},{tag}", info.stride());
            if !seen_dims.is_empty() {
                s.push_str(" gop.modes=");
                let start_len = s.len();
                for (idx, &(mw, mh)) in seen_dims.iter().enumerate() {
                    let entry = alloc::format!("{}{mw}x{mh}", if idx == 0 { "" } else { "," });
                    if s.len() - start_len + entry.len() > 240 {
                        s.push_str(",+");
                        break;
                    }
                    s.push_str(&entry);
                }
            }
            chosen = Some(s);
        }
    }
    chosen
}

/// When the kernel range is taken, show what the firmware has there.
fn dump_overlapping(lo: u64, hi: u64) {
    let Ok(mm) = boot::memory_map(MemoryType::LOADER_DATA) else { return };
    for d in mm.entries() {
        let (s, e) = (d.phys_start, d.phys_start + d.page_count * PAGE);
        if e > lo && s < hi {
            println!("ferrite-loader:   {s:#x}-{e:#x} {:?}", d.ty);
        }
    }
}

/// Best-effort line on COM1 after ExitBootServices (ConOut is gone). Writes to
/// a missing UART are harmless; the LSR wait is bounded.
fn serial_line(args: core::fmt::Arguments) {
    struct Com1;
    impl core::fmt::Write for Com1 {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            for b in s.bytes() {
                unsafe {
                    for _ in 0..100_000 {
                        let lsr: u8;
                        core::arch::asm!("in al, dx", out("al") lsr, in("dx") 0x3fdu16, options(nomem, nostack));
                        if lsr & 0x20 != 0 { break }
                    }
                    core::arch::asm!("out dx, al", in("al") b, in("dx") 0x3f8u16, options(nomem, nostack));
                }
            }
            Ok(())
        }
    }
    let _ = Com1.write_fmt(args);
    let _ = Com1.write_str("\r\n");
}
