//! Boot protocol parsing (PVH start_info today; UEFI loader hands the same struct).
use alloc::vec::Vec;
use crate::mm::p2v;

#[repr(C)]
struct StartInfo {
    magic: u32, version: u32, flags: u32, nr_modules: u32,
    modlist_paddr: u64, cmdline_paddr: u64, rsdp_paddr: u64,
    memmap_paddr: u64, memmap_entries: u32, _r: u32,
}
#[repr(C)]
struct ModEntry { paddr: u64, size: u64, cmdline: u64, _r: u64 }
#[repr(C)]
struct MemEntry { addr: u64, size: u64, typ: u32, _r: u32 }

pub struct BootInfo {
    pub ram: [(u64, u64); 128],
    pub nram: usize,
    pub acpi: [(u64, u64); 32],
    pub nacpi: usize,
    /// Every memory-map range below 4 GiB, of any type: PCI resource
    /// assignment must avoid them all, as Linux's arch_remove_reservations does.
    pub low: [(u64, u64); 64],
    pub nlow: usize,
    pub initrd: (u64, u64),
    pub cmdline: &'static str,
    pub rsdp: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RawMemEntry {
    pub addr: u64,
    pub size: u64,
    pub typ: u32,
    pub rsvd: u32,
}

static mut RAW_MEMMAP: [RawMemEntry; 128] = [RawMemEntry { addr: 0, size: 0, typ: 0, rsvd: 0 }; 128];
static mut RAW_MEMMAP_LEN: usize = 0;
static mut RAW_RSDP: u64 = 0;

/// Raw E820 memory map received at boot (preserved for `kexec` handoff).
pub fn raw_memmap() -> &'static [RawMemEntry] {
    unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(RAW_MEMMAP) as *const RawMemEntry, RAW_MEMMAP_LEN) }
}
/// ACPI RSDP physical address received at boot (preserved for `kexec` handoff).
pub fn raw_rsdp() -> u64 { unsafe { RAW_RSDP } }

/// Static copy of kernel command line so `frame::init` can never overwrite it on UEFI.
static mut CMDLINE_BUF: [u8; 4096] = [0; 4096];

pub fn parse_pvh(pa: u64) -> BootInfo {
    let si = unsafe { &*(p2v(pa) as *const StartInfo) };
    assert_eq!(si.magic, 0x336ec578, "bad PVH magic");
    let mut bi = BootInfo {
        ram: [(0, 0); 128],
        nram: 0,
        acpi: [(0, 0); 32],
        nacpi: 0,
        low: [(0, 0); 64],
        nlow: 0,
        initrd: (0, 0),
        cmdline: "",
        rsdp: if si.rsdp_paddr != 0 { si.rsdp_paddr } else { scan_rsdp() },
    };
    if si.nr_modules > 0 {
        let m = unsafe { &*(p2v(si.modlist_paddr) as *const ModEntry) };
        bi.initrd = (m.paddr, m.size);
    }
    if si.cmdline_paddr != 0 {
        let p = p2v(si.cmdline_paddr) as *const u8;
        let mut n = 0;
        while unsafe { *p.add(n) } != 0 && n < 4096 { n += 1 }
        unsafe {
            core::ptr::copy_nonoverlapping(p, core::ptr::addr_of_mut!(CMDLINE_BUF) as *mut u8, n);
            let slice = core::slice::from_raw_parts(core::ptr::addr_of!(CMDLINE_BUF) as *const u8, n);
            bi.cmdline = core::str::from_utf8_unchecked(slice);
        }
    }
    let (ks, ke) = crate::mm::kernel_phys_range();
    // no heap yet: fixed-size arrays only
    let mut reserved = [(0u64, 0x10_0000u64), (ks, ke), (0, 0)];
    if bi.initrd.1 != 0 { reserved[2] = (bi.initrd.0 & !0xfff, (bi.initrd.0 + bi.initrd.1 + 0xfff) & !0xfff); }
    let ents = unsafe { core::slice::from_raw_parts(p2v(si.memmap_paddr) as *const MemEntry, si.memmap_entries as usize) };
    unsafe {
        RAW_RSDP = bi.rsdp;
        let copy_n = ents.len().min(128);
        for i in 0..copy_n {
            RAW_MEMMAP[i] = RawMemEntry { addr: ents[i].addr, size: ents[i].size, typ: ents[i].typ, rsvd: 0 };
        }
        RAW_MEMMAP_LEN = copy_n;
    }
    for e in ents {
        if e.size == 0 { continue }
        let end = e.addr.saturating_add(e.size);
        if e.addr < 1 << 32 && bi.nlow < bi.low.len() {
            bi.low[bi.nlow] = (e.addr, end.min(1 << 32));
            bi.nlow += 1;
        }
        if e.typ == 3 || e.typ == 4 {
            // ACPI Reclaimable / ACPI NVS: remember so paging maps them for MADT/MCFG reads.
            if bi.nacpi < bi.acpi.len() {
                bi.acpi[bi.nacpi] = (e.addr, end);
                bi.nacpi += 1;
            }
            continue;
        }
        if e.typ != 1 { continue }
        let mut segs = [(0u64, 0u64); 8];
        let mut n = 1;
        segs[0] = (e.addr, end);
        for &(rs, re) in &reserved {
            if re <= rs { continue }
            let mut out = [(0u64, 0u64); 8];
            let mut m = 0;
            for &(s, en) in &segs[..n] {
                if re <= s || rs >= en { out[m] = (s, en); m += 1; continue }
                if s < rs { out[m] = (s, rs); m += 1; }
                if en > re { out[m] = (re, en); m += 1; }
            }
            segs = out; n = m;
        }
        for &s in &segs[..n] {
            if s.1 <= s.0 + 4096 { continue }
            // Coalesce directly adjacent usable RAM segments (common in UEFI memmaps)
            if bi.nram > 0 && bi.ram[bi.nram - 1].1 == s.0 {
                bi.ram[bi.nram - 1].1 = s.1;
            } else if bi.nram < bi.ram.len() {
                bi.ram[bi.nram] = s;
                bi.nram += 1;
            }
        }
    }
    bi
}

/// Minimal ACPI: find IOAPIC address and CPU APIC IDs from the MADT.
pub fn madt(rsdp: u64) -> (u64, Vec<u32>) {
    let mut ioapic = 0xFEC0_0000;
    let mut cpus = Vec::new();
    if rsdp == 0 { return (ioapic, cpus) }
    unsafe {
        let r = p2v(rsdp) as *const u8;
        let rev = *r.add(15);
        let (sdt, entsz) = if rev >= 2 { (core::ptr::read_unaligned(r.add(24) as *const u64), 8) } else { (core::ptr::read_unaligned(r.add(16) as *const u32) as u64, 4) };
        let h = p2v(sdt) as *const u8;
        let len = core::ptr::read_unaligned(h.add(4) as *const u32) as usize;
        let n = (len - 36) / entsz;
        for i in 0..n {
            let ent = if entsz == 8 { core::ptr::read_unaligned(h.add(36 + i * 8) as *const u64) } else { core::ptr::read_unaligned(h.add(36 + i * 4) as *const u32) as u64 };
            let t = p2v(ent) as *const u8;
            if core::slice::from_raw_parts(t, 4) != b"APIC" { continue }
            let tl = core::ptr::read_unaligned(t.add(4) as *const u32) as usize;
            let mut off = 44;
            while off + 2 <= tl {
                let typ = *t.add(off);
                let l = *t.add(off + 1) as usize;
                if l == 0 { break }
                match typ {
                    0 => if core::ptr::read_unaligned(t.add(off + 4) as *const u32) & 1 != 0 { cpus.push(*t.add(off + 3) as u32) },
                    1 => ioapic = core::ptr::read_unaligned(t.add(off + 4) as *const u32) as u64,
                    9 => if core::ptr::read_unaligned(t.add(off + 8) as *const u32) & 1 != 0 { cpus.push(core::ptr::read_unaligned(t.add(off + 4) as *const u32)) },
                    _ => {}
                }
                off += l;
            }
        }
    }
    (ioapic, cpus)
}

/// Find an ACPI table by signature through the RSDP's (X)SDT.
pub fn acpi_table(rsdp: u64, sig: &[u8; 4]) -> Option<*const u8> {
    if rsdp == 0 { return None }
    unsafe {
        let r = p2v(rsdp) as *const u8;
        let rev = *r.add(15);
        let (sdt, entsz) = if rev >= 2 { (core::ptr::read_unaligned(r.add(24) as *const u64), 8) } else { (core::ptr::read_unaligned(r.add(16) as *const u32) as u64, 4) };
        let h = p2v(sdt) as *const u8;
        let len = core::ptr::read_unaligned(h.add(4) as *const u32) as usize;
        for i in 0..(len - 36) / entsz {
            let ent = if entsz == 8 { core::ptr::read_unaligned(h.add(36 + i * 8) as *const u64) } else { core::ptr::read_unaligned(h.add(36 + i * 4) as *const u32) as u64 };
            let t = p2v(ent) as *const u8;
            if core::slice::from_raw_parts(t, 4) == sig { return Some(t) }
        }
    }
    None
}

/// Power management registers extracted from ACPI FADT + DSDT `_S5_` package.
#[derive(Clone, Copy, Default)]
pub struct AcpiPower {
    pub pm1a_cnt: u16,
    pub pm1b_cnt: u16,
    pub smi_cmd: u16,
    pub acpi_enable: u8,
    pub slp_typ_a: u8,
    pub slp_typ_b: u8,
    pub has_s5: bool,
    pub reset_space: u8, // 0 = MMIO, 1 = System I/O
    pub reset_addr: u64,
    pub reset_val: u8,
    pub has_reset: bool,
}

/// Decode one AML integer literal (`ZeroOp`, `OneOp`, `BytePrefix`, `WordPrefix`, `DWordPrefix`).
fn decode_aml_int(b: &[u8], i: &mut usize) -> Option<u8> {
    let op = *b.get(*i)?;
    *i += 1;
    match op {
        0x00 => Some(0),
        0x01 => Some(1),
        0x0A => { let v = *b.get(*i)?; *i += 1; Some(v) }
        0x0B => { let v = *b.get(*i)?; *i += 2; Some(v) }
        0x0C => { let v = *b.get(*i)?; *i += 4; Some(v) }
        _ => None,
    }
}

/// Scan raw DSDT AML bytecode for `_S5_` package to extract `(SLP_TYPa, SLP_TYPb)`.
fn parse_dsdt_s5(dsdt: &[u8]) -> Option<(u8, u8)> {
    if dsdt.len() < 44 { return None }
    let mut i = 36;
    while i + 8 < dsdt.len() {
        if &dsdt[i..i + 4] == b"_S5_" {
            // Confirm valid NameOp (0x08) prefix (optionally with root '\' 0x5C)
            let valid_prefix = (i >= 1 && dsdt[i - 1] == 0x08)
                || (i >= 2 && dsdt[i - 2] == 0x08 && dsdt[i - 1] == 0x5C);
            if valid_prefix && dsdt[i + 4] == 0x12 {
                // PackageOp (0x12) + PkgLength (1..4 bytes) + NumElements (1 byte)
                let mut p = i + 5;
                let lead = *dsdt.get(p)?;
                let extra_len_bytes = (lead >> 6) as usize;
                p += 1 + extra_len_bytes;
                let num_elems = *dsdt.get(p)?;
                p += 1;
                if num_elems >= 1 {
                    let a = decode_aml_int(dsdt, &mut p)?;
                    let b = if num_elems >= 2 { decode_aml_int(dsdt, &mut p).unwrap_or(a) } else { a };
                    return Some((a & 7, b & 7));
                }
            }
        }
        i += 1;
    }
    None
}

/// Parse ACPI FADT (`FACP`) for S5 poweroff (`PM1a_CNT_BLK` + `_S5_`) and `RESET_REG`.
pub fn fadt_power_info(rsdp: u64) -> Option<AcpiPower> {
    let fadt = acpi_table(rsdp, b"FACP")?;
    unsafe {
        let len = core::ptr::read_unaligned(fadt.add(4) as *const u32) as usize;
        if len < 116 { return None }
        let mut info = AcpiPower::default();
        info.smi_cmd = core::ptr::read_unaligned(fadt.add(48) as *const u32) as u16;
        info.acpi_enable = *fadt.add(52);
        info.pm1a_cnt = core::ptr::read_unaligned(fadt.add(64) as *const u32) as u16;
        info.pm1b_cnt = core::ptr::read_unaligned(fadt.add(68) as *const u32) as u16;
        let flags = core::ptr::read_unaligned(fadt.add(112) as *const u32);
        if len >= 129 && (flags & (1 << 10)) != 0 {
            info.reset_space = *fadt.add(116);
            info.reset_addr = core::ptr::read_unaligned(fadt.add(120) as *const u64);
            info.reset_val = *fadt.add(128);
            if info.reset_addr != 0 { info.has_reset = true; }
        }
        let mut dsdt_pa = core::ptr::read_unaligned(fadt.add(40) as *const u32) as u64;
        if len >= 148 {
            let x_dsdt = core::ptr::read_unaligned(fadt.add(140) as *const u64);
            if x_dsdt != 0 { dsdt_pa = x_dsdt; }
        }
        if dsdt_pa != 0 {
            let d = p2v(dsdt_pa) as *const u8;
            if core::slice::from_raw_parts(d, 4) == b"DSDT" {
                let dlen = core::ptr::read_unaligned(d.add(4) as *const u32) as usize;
                if dlen >= 44 && dlen <= (1 << 20) {
                    if let Some((a, b)) = parse_dsdt_s5(core::slice::from_raw_parts(d, dlen)) {
                        info.slp_typ_a = a;
                        info.slp_typ_b = b;
                        info.has_s5 = true;
                    }
                }
            }
        }
        Some(info)
    }
}

/// Parse ACPI DMAR and disable any active Intel VT-d Protected Memory Regions (PMRs)
/// set by UEFI firmware ("DMA Protection / platform opt-in") so PCIe DMA works cleanly.
pub fn disable_vtd_pmr(rsdp: u64) {
    let Some(dmar) = acpi_table(rsdp, b"DMAR") else { return };
    unsafe {
        let len = core::ptr::read_unaligned(dmar.add(4) as *const u32) as usize;
        if len < 48 { return }
        let mut off = 48usize;
        let mut units = 0usize;
        let mut cleared = 0usize;
        while off + 4 <= len {
            let typ = core::ptr::read_unaligned(dmar.add(off) as *const u16);
            let slen = core::ptr::read_unaligned(dmar.add(off + 2) as *const u16) as usize;
            if slen < 4 || off + slen > len { break }
            if typ == 0 && slen >= 16 {
                // DRHD (DMA Remapping Hardware Unit Definition)
                let reg_base = core::ptr::read_unaligned(dmar.add(off + 8) as *const u64);
                if reg_base != 0 {
                    units += 1;
                    let va = crate::mm::paging::ioremap(reg_base, 4096, false);
                    let cap = core::ptr::read_volatile((va + 0x08) as *const u64);
                    // Bit 39 = PLMR, Bit 40 = PHMR
                    if (cap & ((1u64 << 39) | (1u64 << 40))) != 0 {
                        let pmen_ptr = (va + 0x64) as *mut u32;
                        let pmen = core::ptr::read_volatile(pmen_ptr);
                        // Bit 31 = EPM (Enable Protected Memory), Bit 0 = PRS (Status)
                        if (pmen & ((1 << 31) | 1)) != 0 {
                            core::ptr::write_volatile(pmen_ptr, pmen & !(1 << 31));
                            let mut spin = 0u32;
                            while (core::ptr::read_volatile(pmen_ptr) & 1) != 0 && spin < 1_000_000 {
                                core::hint::spin_loop();
                                spin += 1;
                            }
                            cleared += 1;
                        }
                    }
                }
            }
            off += slen;
        }
        if units > 0 {
            crate::println!("iommu: DMAR scanned {} VT-d DRHD unit(s), cleared {} active PMR(s)", units, cleared);
        }
    }
}

/// Legacy-free firmware passes the RSDP; under SeaBIOS/PVH it sits in the
/// BIOS area on a 16-byte boundary.
fn scan_rsdp() -> u64 {
    let mut a = 0xE0000u64;
    while a < 0x100000 {
        let p = p2v(a) as *const u8;
        if unsafe { core::slice::from_raw_parts(p, 8) } == b"RSD PTR " {
            let sum = (0..20).fold(0u8, |s, i| s.wrapping_add(unsafe { *p.add(i) }));
            if sum == 0 { return a }
        }
        a += 16;
    }
    0
}
