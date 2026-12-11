//! PCI Express: enumeration through ECAM (ACPI MCFG), BAR sizing,
//! capabilities, and the /sys/bus/pci view libcuda and tools read.
use alloc::{format, sync::Arc, vec::Vec};
use crate::sync::{Once, SpinLock};

pub struct Bar { pub addr: u64, pub size: u64, pub mmio: bool, pub prefetch: bool, pub is64: bool }

pub struct Dev {
    pub bus: u8, pub dev: u8, pub func: u8,
    pub vendor: u16, pub device: u16, pub class: u32, pub rev: u8,
    pub sub_vendor: u16, pub sub_device: u16,
    pub bars: [Bar; 6],
    pub rom: Bar,
    pub caps: Vec<(u16, u16)>, // (capability id, offset); extended capability ids are 0x100 + id
    cfg: u64,                  // virtual address of this function's 4 KiB config space
    lock: SpinLock<()>,
}

impl Dev {
    pub fn name(&self) -> alloc::string::String { format!("0000:{:02x}:{:02x}.{}", self.bus, self.dev, self.func) }
    pub fn r32(&self, off: u16) -> u32 { unsafe { core::ptr::read_volatile((self.cfg + off as u64) as *const u32) } }
    pub fn r16(&self, off: u16) -> u16 { unsafe { core::ptr::read_volatile((self.cfg + off as u64) as *const u16) } }
    pub fn r8(&self, off: u16) -> u8 { unsafe { core::ptr::read_volatile((self.cfg + off as u64) as *const u8) } }
    pub fn w32(&self, off: u16, v: u32) { unsafe { core::ptr::write_volatile((self.cfg + off as u64) as *mut u32, v) } }
    pub fn w16(&self, off: u16, v: u16) { unsafe { core::ptr::write_volatile((self.cfg + off as u64) as *mut u16, v) } }
    pub fn w8(&self, off: u16, v: u8) { unsafe { core::ptr::write_volatile((self.cfg + off as u64) as *mut u8, v) } }
    pub fn cap(&self, id: u8) -> Option<u16> { self.caps.iter().find(|c| c.0 == id as u16).map(|c| c.1) }
    pub fn ext_cap(&self, id: u16) -> Option<u16> { self.caps.iter().find(|c| c.0 == 0x100 + id).map(|c| c.1) }
    /// Enable memory decoding and bus mastering (for DMA).
    pub fn enable(&self) { let _g = self.lock.lock(); let c = self.r16(4); self.w16(4, c | 0x6); }
    /// Map `len` bytes at `off` inside memory BAR `bar` (uncached).
    pub fn map_bar(&self, bar: usize, off: u64, len: u64) -> u64 {
        crate::mm::paging::ioremap(self.bars[bar].addr + off, len, false)
    }
    /// Map `len` bytes at `off` inside memory BAR `bar` (write-combining).
    pub fn map_bar_wc(&self, bar: usize, off: u64, len: u64) -> u64 {
        crate::mm::paging::ioremap(self.bars[bar].addr + off, len, true)
    }
    /// Number of entries in the MSI-X table, or 0 if MSI-X is unsupported.
    pub fn msix_table_size(&self) -> usize {
        let Some(c) = self.cap(0x11) else { return 0 };
        ((self.r16(c + 2) & 0x7ff) as usize) + 1
    }
    /// Disable MSI-X (mask function and clear enable bit).
    pub fn disable_msix(&self) {
        if let Some(c) = self.cap(0x11) {
            let ctl = self.r16(c + 2);
            self.w16(c + 2, (ctl & !0x8000) | 0x4000);
        }
    }
    /// Turn on MSI (PCI cap 0x05) delivering a single vector `vec`; INTx off.
    pub fn enable_msi(&self, vec: u8) -> bool {
        let Some(c) = self.cap(0x05) else { return false };
        let ctl = self.r16(c + 2);
        let is64 = ctl & (1 << 7) != 0;
        let has_mask = ctl & (1 << 8) != 0;
        let (addr, data) = crate::irq::msi_message(vec);
        // Disable MSI while reprogramming
        self.w16(c + 2, ctl & !1);
        self.w32(c + 4, addr as u32);
        if is64 {
            self.w32(c + 8, (addr >> 32) as u32);
            self.w16(c + 12, data as u16);
            if has_mask { self.w32(c + 16, 0); }
        } else {
            self.w16(c + 8, data as u16);
            if has_mask { self.w32(c + 12, 0); }
        }
        // Enable 1 vector (Multiple Message Enable bits [6:4] = 0, MSI Enable bit 0 = 1)
        self.w16(c + 2, (ctl & !0x0070) | 1);
        let cmd = self.r16(4);
        self.w16(4, cmd | 0x400);
        true
    }
    /// Turn on MSI-X with `vectors[i]` delivered for table entry i; INTx off.
    pub fn enable_msix(&self, vectors: &[u8]) -> bool {
        let entries: Vec<(u8, usize)> = vectors.iter().map(|&v| (v, crate::arch::gdt::cpu_id() as usize)).collect();
        self.enable_msix_affinity(&entries)
    }
    /// Turn on MSI-X with `(vec, cpu_id)` delivered for each table entry i; unused entries masked.
    pub fn enable_msix_affinity(&self, entries: &[(u8, usize)]) -> bool {
        let Some(c) = self.cap(0x11) else { return false };
        let ctl = self.r16(c + 2);
        let n = (ctl & 0x7ff) as usize + 1;
        if entries.len() > n { return false }
        let t = self.r32(c + 4);
        let table = self.map_bar((t & 7) as usize, (t & !7) as u64, n as u64 * 16);
        // mask the function while programming, then enable
        self.w16(c + 2, ctl | 0xC000);
        for i in 0..n {
            let e = (table + i as u64 * 16) as *mut u32;
            if i < entries.len() {
                let (v, cpu) = entries[i];
                let (addr, data) = crate::irq::msi_message_cpu(v, cpu);
                unsafe {
                    core::ptr::write_volatile(e, addr as u32);
                    core::ptr::write_volatile(e.add(1), (addr >> 32) as u32);
                    core::ptr::write_volatile(e.add(2), data);
                    core::ptr::write_volatile(e.add(3), 0);
                }
            } else {
                unsafe { core::ptr::write_volatile(e.add(3), 1); }
            }
        }
        self.w16(c + 2, (ctl | 0x8000) & !0x4000);
        let cmd = self.r16(4);
        self.w16(4, cmd | 0x400);
        true
    }
    pub fn config(&self) -> Vec<u8> { (0..4096u16).map(|o| self.r8(o)).collect() }
}

static DEVS: Once<Vec<Arc<Dev>>> = Once::new();
pub fn devices() -> &'static [Arc<Dev>] { DEVS.try_get().map(|v| v.as_slice()).unwrap_or(&[]) }
pub fn find_bdf(bus: u8, dev: u8, func: u8) -> Option<Arc<Dev>> {
    devices().iter().find(|d| d.bus == bus && d.dev == dev && d.func == func).cloned()
}

struct Ecam { base: u64, start: u8, end: u8, map: [u64; 256] }

impl Ecam {
    /// Map one bus (1 MiB) on first use.
    fn bus(&mut self, b: u8) -> u64 {
        if self.map[b as usize] == 0 {
            self.map[b as usize] = crate::mm::paging::ioremap(self.base + ((b - self.start) as u64) * (1 << 20), 1 << 20, false);
        }
        self.map[b as usize]
    }
}

pub fn init(rsdp: u64, mem: &[(u64, u64)]) {
    let Some(mcfg) = crate::bootinfo::acpi_table(rsdp, b"MCFG") else { crate::println!("pci: no MCFG"); DEVS.set(Vec::new()); return };
    let (base, start, end) = unsafe {
        let e = mcfg.add(44);
        (core::ptr::read_unaligned(e as *const u64), *e.add(10), *e.add(11))
    };
    let mut ecam = Ecam { base: base - (start as u64) * (1 << 20), start: 0, end, map: [0; 256] };
    ecam.start = 0; // base adjusted so bus numbers index from 0
    let _ = start;
    let mut devs = Vec::new();
    scan_bus(&mut ecam, start, &mut devs);
    assign_roms(&mut devs, mem, base);
    for d in &devs {
        crate::println!("pci: {} {:04x}:{:04x} class {:06x}", d.name(), d.vendor, d.device, d.class);
    }
    crate::println!("pci: {} devices enumerated (ECAM {:#x})", devs.len(), base);
    DEVS.set(devs);
}

/// Give each ROM BAR the firmware left unassigned (OVMF leaves the e1000e's
/// at 0xfffc0000, inside the flash) the lowest size-aligned address in the
/// 32-bit host bridge window that no memory-map range or BAR uses, as Linux's
/// pci_assign_unassigned_resources does; ROM decode stays off. With no AML
/// for _CRS, the window runs from the end of the memory map below the lowest
/// 32-bit BAR up to ECAM, or to the IOAPIC when ECAM lies below the BARs.
fn assign_roms(devs: &mut [Arc<Dev>], mem: &[(u64, u64)], ecam: u64) {
    let bars = || devs.iter().flat_map(|d| d.bars.iter().chain([&d.rom])).filter(|b| b.mmio && b.size != 0 && b.addr != 0);
    let mut used: Vec<(u64, u64)> = mem.to_vec();
    used.extend(bars().map(|b| (b.addr, b.addr + b.size)));
    let lowest = bars().map(|b| b.addr).filter(|&a| a < 1 << 32).min().unwrap_or(ecam);
    let start = mem.iter().map(|r| r.1).filter(|&e| e <= lowest).max().unwrap_or(0);
    let end = if ecam > start && ecam < 0xfec0_0000 { ecam } else { 0xfec0_0000 };
    let overlaps = |used: &[(u64, u64)], a: u64, e: u64, skip: (u64, u64)| used.iter().find(|r| **r != skip && r.0 < e && a < r.1).copied();
    // the boot VGA device's ROM is the shadow copy at 0xc0000 (see sysfs)
    let vga = devs.iter().position(|d| d.class >> 8 == 0x0300);
    for (i, d) in devs.iter_mut().enumerate() {
        let (addr, size) = (d.rom.addr, d.rom.size);
        if Some(i) == vga { continue }
        if size == 0 || (addr != 0 && addr + size <= 0xfec0_0000 && overlaps(&used, addr, addr + size, (addr, addr + size)).is_none()) { continue }
        let mut a = (start + size - 1) & !(size - 1);
        while a + size <= end {
            match overlaps(&used, a, a + size, (addr, addr + size)) { Some(r) => a = (r.1 + size - 1) & !(size - 1), None => break }
        }
        if a + size > end { continue }
        let Some(d) = Arc::get_mut(d) else { continue };
        d.w32(0x30, a as u32);
        d.rom.addr = a;
        used.push((a, a + size));
        crate::println!("pci: {} ROM {:#x} unassigned; assigned [{:#x}-{:#x}]", d.name(), addr, a, a + size - 1);
    }
}

/// Devices on the owner's MSI MEG Z690 ACE that ferrite never touches beyond
/// reading their IDs: no BAR sizing, no decode enable, no driver. Matched by
/// model (vendor, device, subsystem vendor, subsystem device from config
/// space), not by bus position, which shifts when cards are added. NVMe drives
/// expose no serial number in config space, so a drive is blocked by model;
/// drives ferrite may use are protected by the NVMe write grant instead
/// (nvme/policy.rs).
const PCI_BLOCKLIST: &[(u16, u16, u16, u16, &str)] = &[
    (0x15b7, 0x5049, 0x15b7, 0x5049, "WD SN850X / SanDisk SN8000S NVMe (the Linux LUKS drive)"),
    (0x8086, 0x7aa4, 0x1462, 0x7d27, "Z690 SPI flash controller (the board firmware)"),
];

/// Config space header at `cfg`: the blocklist entry it matches.
fn blocklisted(cfg: u64) -> Option<&'static str> {
    let id = unsafe { core::ptr::read_volatile(cfg as *const u32) };
    let sub = unsafe { core::ptr::read_volatile((cfg + 0x2c) as *const u32) };
    PCI_BLOCKLIST.iter()
        .find(|e| (e.0, e.1, e.2, e.3) == (id as u16, (id >> 16) as u16, sub as u16, (sub >> 16) as u16))
        .map(|e| e.4)
}

fn scan_bus(ecam: &mut Ecam, bus: u8, out: &mut Vec<Arc<Dev>>) {
    if bus > ecam.end { return }
    let b = ecam.bus(bus);
    for dev in 0..32u8 {
        for func in 0..8u8 {
            let cfg = b + ((dev as u64) << 15) + ((func as u64) << 12);
            let id = unsafe { core::ptr::read_volatile(cfg as *const u32) };
            if id & 0xffff == 0xffff { if func == 0 { break } continue }
            let hdr = unsafe { core::ptr::read_volatile((cfg + 0x0e) as *const u8) };
            if let Some(why) = (hdr & 0x7f == 0).then(|| blocklisted(cfg)).flatten() {
                crate::println!("pci: 0000:{:02x}:{:02x}.{} {:04x}:{:04x} BLOCKLISTED (untouched): {}",
                    bus, dev, func, id as u16, (id >> 16) as u16, why);
                if func == 0 && (hdr & 0x80) == 0 { break }
                continue;
            }
            let d = probe(cfg, bus, dev, func);
            let hdr = d.r8(0x0e);
            let secondary = if hdr & 0x7f == 1 { Some(d.r8(0x19)) } else { None };
            let multi = hdr & 0x80 != 0;
            out.push(Arc::new(d));
            if let Some(s) = secondary { if s > bus { scan_bus(ecam, s, out); } }
            if func == 0 && !multi { break }
        }
    }
}

fn probe(cfg: u64, bus: u8, dev: u8, func: u8) -> Dev {
    let mut d = Dev {
        bus, dev, func, vendor: 0, device: 0, class: 0, rev: 0, sub_vendor: 0, sub_device: 0,
        bars: core::array::from_fn(|_| Bar { addr: 0, size: 0, mmio: false, prefetch: false, is64: false }),
        rom: Bar { addr: 0, size: 0, mmio: true, prefetch: false, is64: false },
        caps: Vec::new(), cfg, lock: SpinLock::new(()),
    };
    let id = d.r32(0);
    d.vendor = id as u16; d.device = (id >> 16) as u16;
    let cr = d.r32(8);
    d.rev = cr as u8; d.class = cr >> 8;
    let normal = d.r8(0x0e) & 0x7f == 0;
    if normal { let s = d.r32(0x2c); d.sub_vendor = s as u16; d.sub_device = (s >> 16) as u16; }
    // size BARs with decoding off
    let nbars = if normal { 6 } else if d.r8(0x0e) & 0x7f == 1 { 2 } else { 0 };
    let cmd = d.r16(4);
    d.w16(4, cmd & !0x3);
    let mut i = 0;
    while i < nbars {
        let off = 0x10 + i as u16 * 4;
        let lo = d.r32(off);
        d.w32(off, 0xffff_ffff);
        let szlo = d.r32(off);
        d.w32(off, lo);
        if lo & 1 == 1 {
            let size = (!(szlo & !3) as u64 + 1) & 0xffff;
            d.bars[i] = Bar { addr: (lo & !3) as u64, size: if szlo == 0 { 0 } else { size }, mmio: false, prefetch: false, is64: false };
            i += 1; continue;
        }
        let is64 = (lo >> 1) & 3 == 2;
        let mut addr = (lo & !0xf) as u64;
        let mut mask = (szlo & !0xf) as u64;
        if is64 && i + 1 < nbars {
            let hi = d.r32(off + 4);
            d.w32(off + 4, 0xffff_ffff);
            let szhi = d.r32(off + 4);
            d.w32(off + 4, hi);
            addr |= (hi as u64) << 32;
            mask |= (szhi as u64) << 32;
        } else if !is64 { mask |= 0xffff_ffff_0000_0000; }
        let size = if mask & !0xf == 0 { 0 } else { (!mask).wrapping_add(1) & if is64 { u64::MAX } else { 0xffff_ffff } };
        d.bars[i] = Bar { addr, size, mmio: true, prefetch: lo & 8 != 0, is64 };
        i += if is64 { 2 } else { 1 };
    }
    if normal {
        let lo = d.r32(0x30);
        d.w32(0x30, 0xffff_f800);
        let m = d.r32(0x30) & 0xffff_f800;
        d.w32(0x30, lo);
        if m != 0 { d.rom = Bar { addr: (lo & 0xffff_f800) as u64, size: (!m).wrapping_add(1) as u64, mmio: true, prefetch: false, is64: false }; }
    }
    d.w16(4, cmd);
    // capabilities
    if d.r16(6) & 0x10 != 0 {
        let mut p = d.r8(0x34) & !3;
        let mut guard = 0;
        while p != 0 && guard < 48 { d.caps.push((d.r8(p as u16) as u16, p as u16)); p = d.r8(p as u16 + 1) & !3; guard += 1; }
    }
    if d.cap(0x10).is_some() {
        // PCIe extended capabilities from 0x100
        let mut p = 0x100u16;
        let mut guard = 0;
        while p != 0 && guard < 64 {
            let h = d.r32(p);
            if h == 0 || h == 0xffff_ffff { break }
            d.caps.push((0x100 + (h & 0xffff) as u16, p));
            p = ((h >> 20) & 0xffc) as u16;
            guard += 1;
        }
    }
    d
}

/// /sys/bus/pci/devices/<name>/{vendor,device,class,...} and /sys/devices/pci0000:00/<name>.
pub fn sysfs(root: &Arc<dyn crate::fs::Inode>) {
    use crate::fs::{proc::ProcFile, tmpfs::Symlink, Inode, S_IFDIR};
    let mk = |dir: &Arc<dyn Inode>, name: &str| -> Option<Arc<dyn Inode>> {
        dir.lookup(name.as_bytes())
            .or_else(|_| dir.create(name.as_bytes(), S_IFDIR | 0o755, 0))
            .or_else(|_| dir.lookup(name.as_bytes()))
            .ok()
    };
    let Some(bus) = mk(root, "bus").and_then(|d| mk(&d, "pci")).and_then(|d| mk(&d, "devices")) else { return };
    let Some(top) = mk(root, "devices").and_then(|d| mk(&d, "pci0000:00")) else { return };
    for d in devices() {
        let n = d.name();
        let Some(dir) = mk(&top, &n) else { continue };
        let dd = d.clone();
        let file = |name: &str, f: alloc::boxed::Box<dyn Fn(&Dev) -> Vec<u8> + Send + Sync>| {
            let dd = dd.clone();
            if let Some(t) = dir.as_any().downcast_ref::<crate::fs::tmpfs::TmpDir>() {
                t.insert(name.as_bytes(), ProcFile::new(0o444, alloc::boxed::Box::new(move || Ok(f(&dd)))));
            }
        };
        file("vendor", alloc::boxed::Box::new(|d| format!("0x{:04x}\n", d.vendor).into_bytes()));
        file("device", alloc::boxed::Box::new(|d| format!("0x{:04x}\n", d.device).into_bytes()));
        file("class", alloc::boxed::Box::new(|d| format!("0x{:06x}\n", d.class).into_bytes()));
        file("revision", alloc::boxed::Box::new(|d| format!("0x{:02x}\n", d.rev).into_bytes()));
        file("subsystem_vendor", alloc::boxed::Box::new(|d| format!("0x{:04x}\n", d.sub_vendor).into_bytes()));
        file("subsystem_device", alloc::boxed::Box::new(|d| format!("0x{:04x}\n", d.sub_device).into_bytes()));
        file("numa_node", alloc::boxed::Box::new(|_| b"-1\n".to_vec()));
        file("resource", alloc::boxed::Box::new(|d| {
            let mut s = alloc::string::String::new();
            // Linux IORESOURCE_* flags: type, SIZEALIGN, the BAR's low bits
            let line = |b: &Bar, fl: u64| if b.size == 0 { format!("0x{:016x} 0x{:016x} 0x{:016x}\n", 0, 0, 0) } else { format!("0x{:016x} 0x{:016x} 0x{:016x}\n", b.addr, b.addr + b.size - 1, fl) };
            for b in &d.bars {
                let fl = if b.mmio {
                    0x40200 | if b.prefetch { 0x2008 } else { 0 } | if b.is64 { 0x100004 } else { 0 }
                } else { 0x40101 };
                s += &line(b, fl);
            }
            // the boot VGA device's ROM is the firmware's shadow copy at 0xc0000, as on Linux
            if Some(d.name()) == boot_vga() { s += "0x00000000000c0000 0x00000000000dffff 0x0000000000000212\n"; }
            else { s += &line(&d.rom, 0x46200); }
            s.into_bytes()
        }));
        file("config", alloc::boxed::Box::new(|d| d.config()));
        let is_boot_vga = Some(d.name()) == boot_vga();
        file("boot_vga", alloc::boxed::Box::new(move |_| if is_boot_vga { b"1\n".to_vec() } else { b"0\n".to_vec() }));
        let is_nv_gpu = d.vendor == 0x10de && ((d.class >> 16) & 0xff) == 0x03;
        file("uevent", alloc::boxed::Box::new(move |d| {
            let mut s = alloc::string::String::new();
            if is_nv_gpu { s += "DRIVER=nvidia\n"; }
            s += &format!("PCI_CLASS={:X}\n", d.class);
            s += &format!("PCI_ID={:04X}:{:04X}\n", d.vendor, d.device);
            s += &format!("PCI_SUBSYS_ID={:04X}:{:04X}\n", d.sub_vendor, d.sub_device);
            s += &format!("PCI_SLOT_NAME={}\n", d.name());
            s.into_bytes()
        }));
        if let Some(t) = dir.as_any().downcast_ref::<crate::fs::tmpfs::TmpDir>() {
            t.insert(b"subsystem", Symlink::new(b"../../../bus/pci"));
            if is_nv_gpu {
                if let Some(nv_drv) = mk(root, "bus")
                    .and_then(|d| mk(&d, "pci"))
                    .and_then(|d| mk(&d, "drivers"))
                    .and_then(|d| mk(&d, "nvidia"))
                {
                    if let Some(dt) = nv_drv.as_any().downcast_ref::<crate::fs::tmpfs::TmpDir>() {
                        dt.insert(n.as_bytes(), Symlink::new(format!("../../../../devices/pci0000:00/{n}").as_bytes()));
                    }
                }
                t.insert(b"driver", Symlink::new(b"../../../bus/pci/drivers/nvidia"));
            }
        }
        if let Some(t) = bus.as_any().downcast_ref::<crate::fs::tmpfs::TmpDir>() {
            t.insert(n.as_bytes(), Symlink::new(format!("../../../devices/pci0000:00/{n}").as_bytes()));
        }
    }
}

/// The display controller that owns the firmware framebuffer (`efifb=`), falling
/// back to the first PCI VGA/display controller (`0x0300`) if no BAR matches.
pub fn boot_vga() -> Option<alloc::string::String> {
    if let Some(fb_pa) = crate::fb::phys_addr() {
        if let Some(d) = devices().iter().find(|d| {
            (d.class >> 16) == 0x03
                && d.bars.iter().any(|b| b.mmio && b.size > 0 && fb_pa >= b.addr && fb_pa < b.addr.saturating_add(b.size))
        }) {
            return Some(d.name());
        }
    }
    devices().iter().find(|d| d.class >> 8 == 0x0300).map(|d| d.name())
}

/// Silence DMA and interrupts on every enumerated (non-blocklisted) PCI device
/// right before `kexec` relocates and enters a new kernel image.
pub fn quiesce_all() {
    for d in devices() {
        // Leave the display controller's memory decode untouched so GOP efifb stays visible,
        // while clearing Bus Master (bit 2) and setting INTx Disable (bit 10) everywhere.
        let cmd = d.r16(4);
        d.w16(4, (cmd & !0x0004) | 0x0400);
        if let Some(c) = d.cap(0x11) {
            let ctl = d.r16(c + 2);
            d.w16(c + 2, (ctl & !0x8000) | 0x4000);
        }
        if let Some(c) = d.cap(0x05) {
            let ctl = d.r16(c + 2);
            d.w16(c + 2, ctl & !0x0001);
        }
    }
}
