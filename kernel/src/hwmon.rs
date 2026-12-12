//! Hardware monitoring, CPU frequency, thermal zones, and powercap sensors:
//!
//! - Intel `coretemp` (`/sys/class/hwmon/hwmonN`, `name = coretemp`):
//!   Package id 0 (`MSR 0x1B1`) + per-core `Core N` (`MSR 0x19C`) + TjMax (`0x1A2`).
//! - Thermal zone (`/sys/class/thermal/thermal_zone0`, `type = x86_pkg_temp`).
//! - Live per-CPU frequency (`/sys/devices/system/cpu/cpuN/cpufreq/*`) via
//!   `IA32_APERF`/`IA32_MPERF` (`MSR 0xE8`/`0xE7`) + CPUID leaf `0x16`.
//! - Intel RAPL package energy (`/sys/class/powercap/intel-rapl:0/energy_uj`)
//!   via `MSR 0x606`/`0x611` (bare-metal guarded via CPUID hypervisor bit).
//! - Nuvoton NCT6683D/NCT6686D/NCT6687D Super-I/O EC (`/sys/class/hwmon/hwmonN`,
//!   read-only temperatures, fan RPMs, and rail voltages).
//! - Dynamic `hwmon` allocator used by NVMe SMART/Health (`nvme/mod.rs`).

use alloc::boxed::Box;
use alloc::format;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use crate::arch::cpu::{cpuid, inb, outb, rdmsr};
use crate::arch::smp::MAX_CPUS;
use crate::fs::proc::ProcFile;
use crate::fs::tmpfs::TmpDir;
use crate::fs::{Inode, S_IFDIR};
use crate::sync::SpinLock;
use crate::sysfs;

const MSR_IA32_MPERF: u32 = 0xE7;
const MSR_IA32_APERF: u32 = 0xE8;
const MSR_IA32_THERM_STATUS: u32 = 0x19C;
const MSR_IA32_TEMPERATURE_TARGET: u32 = 0x1A2;
const MSR_IA32_PACKAGE_THERM_STATUS: u32 = 0x1B1;
const MSR_RAPL_POWER_UNIT: u32 = 0x606;
const MSR_PKG_ENERGY_STATUS: u32 = 0x611;

const SAMPLE_INTERVAL_NS: u64 = 500_000_000; // 500 ms per-CPU MSR throttle
const STALE_NUDGE_NS: u64 = 1_500_000_000;   // 1.5 s stale threshold for lazy IPI nudge

static NEXT_HWMON_ID: AtomicUsize = AtomicUsize::new(0);
static NEXT_THERMAL_ID: AtomicUsize = AtomicUsize::new(0);

static ENABLED: AtomicBool = AtomicBool::new(false);
static HAS_DTS: AtomicBool = AtomicBool::new(false);
static HAS_PTM: AtomicBool = AtomicBool::new(false);
static HAS_APERF: AtomicBool = AtomicBool::new(false);
static TJMAX_C: AtomicI32 = AtomicI32::new(100);
static MAX_FREQ_KHZ: AtomicU32 = AtomicU32::new(0);
static RAPL_ENERGY_SHIFT: AtomicU32 = AtomicU32::new(0);

static CORE_TEMP_MC: [AtomicI32; MAX_CPUS] = [const { AtomicI32::new(0) }; MAX_CPUS];
static CORE_SAMPLE_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static CPU_FREQ_KHZ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static PREV_APERF: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static PREV_MPERF: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Allocate a new `/sys/class/hwmon/hwmonN` backed by `dev_path` (under `/sys/`)
/// and populate its `name` attribute. Returns the `hwmonN` directory inode.
pub fn register_hwmon(dev_subpath: &str, name: &str) -> (usize, Arc<dyn Inode>) {
    let idx = NEXT_HWMON_ID.fetch_add(1, Ordering::AcqRel);
    let full = format!("{}/hwmon/hwmon{}", dev_subpath, idx);
    let hwdir = sysfs::mkdirs(&full);
    let class_hwmon = sysfs::mkdirs("class/hwmon");
    let link_name = format!("hwmon{}", idx);
    let target = format!("../../{}", full);
    let _ = class_hwmon.symlink(link_name.as_bytes(), target.as_bytes());
    let _ = hwdir.create(b"power", S_IFDIR | 0o755, 0);
    let name_line = format!("{}\n", name);
    sysfs::put_file(&hwdir, b"name", name_line.as_bytes());
    (idx, hwdir)
}

/// Insert a dynamic read-only sysfs attribute file into `dir`.
pub fn put_dynamic(
    dir: &Arc<dyn Inode>,
    name: &[u8],
    f: impl Fn() -> alloc::vec::Vec<u8> + Send + Sync + 'static,
) {
    let node = ProcFile::new(0o444, Box::new(move || Ok(f())));
    if let Some(td) = dir.as_any().downcast_ref::<TmpDir>() {
        td.insert(name, node);
    }
}

fn read_pkg_temp_mc() -> Option<i32> {
    if !HAS_PTM.load(Ordering::Relaxed) {
        return None;
    }
    let val = unsafe { rdmsr(MSR_IA32_PACKAGE_THERM_STATUS) };
    let readout = ((val >> 16) & 0x7f) as i32;
    let tj = TJMAX_C.load(Ordering::Relaxed);
    Some((tj - readout).clamp(0, 125) * 1000)
}

fn read_local_core_temp_mc() -> Option<i32> {
    if !HAS_DTS.load(Ordering::Relaxed) {
        return None;
    }
    let val = unsafe { rdmsr(MSR_IA32_THERM_STATUS) };
    // Bit 31 = Reading Valid
    if (val & (1u64 << 31)) == 0 {
        return None;
    }
    let readout = ((val >> 16) & 0x7f) as i32;
    let tj = TJMAX_C.load(Ordering::Relaxed);
    Some((tj - readout).clamp(0, 125) * 1000)
}

fn sample_local_freq(cpu: usize) {
    if !HAS_APERF.load(Ordering::Relaxed) || cpu >= MAX_CPUS {
        return;
    }
    let aperf = unsafe { rdmsr(MSR_IA32_APERF) };
    let mperf = unsafe { rdmsr(MSR_IA32_MPERF) };
    let pa = PREV_APERF[cpu].swap(aperf, Ordering::Relaxed);
    let pm = PREV_MPERF[cpu].swap(mperf, Ordering::Relaxed);
    if pm != 0 {
        let da = aperf.wrapping_sub(pa);
        let dm = mperf.wrapping_sub(pm);
        if dm > 1000 {
            let tsc_khz = crate::time::tsc_khz().max(100_000) as u128;
            let max_khz = MAX_FREQ_KHZ.load(Ordering::Relaxed).max(6_500_000) as u128;
            let khz = ((tsc_khz * da as u128) / dm as u128).clamp(400_000, max_khz) as u32;
            CPU_FREQ_KHZ[cpu].store(khz, Ordering::Relaxed);
        }
    }
}

/// Sample the current CPU's core temperature and APERF/MPERF frequency (throttled
/// to at most once every 500 ms per CPU). Safe to call from `timer_irq`.
#[inline]
pub fn sample_this_cpu(now_ns: u64) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let cpu = crate::arch::gdt::cpu_id() as usize;
    if cpu >= MAX_CPUS {
        return;
    }
    let last = CORE_SAMPLE_NS[cpu].load(Ordering::Relaxed);
    if last != 0 && now_ns.saturating_sub(last) < SAMPLE_INTERVAL_NS {
        return;
    }
    CORE_SAMPLE_NS[cpu].store(now_ns.max(1), Ordering::Relaxed);
    if let Some(mc) = read_local_core_temp_mc() {
        CORE_TEMP_MC[cpu].store(mc, Ordering::Relaxed);
    }
    sample_local_freq(cpu);
}

fn read_core_temp_for(cpu: usize) -> i32 {
    let cur = crate::arch::gdt::cpu_id() as usize;
    let now = crate::time::now();
    if cpu == cur {
        if let Some(mc) = read_local_core_temp_mc() {
            if cpu < MAX_CPUS {
                CORE_TEMP_MC[cpu].store(mc, Ordering::Relaxed);
                CORE_SAMPLE_NS[cpu].store(now.max(1), Ordering::Relaxed);
            }
            return mc;
        }
    }
    if cpu < MAX_CPUS {
        let last = CORE_SAMPLE_NS[cpu].load(Ordering::Relaxed);
        if last == 0 || now.saturating_sub(last) > STALE_NUDGE_NS {
            let apic = crate::arch::smp::apic_id_of(cpu);
            crate::irq::send_ipi(apic, crate::irq::TIMER_VEC);
        }
        let cached = CORE_TEMP_MC[cpu].load(Ordering::Relaxed);
        if cached > 0 {
            return cached;
        }
    }
    read_pkg_temp_mc().unwrap_or(0)
}

/// Live frequency for logical CPU `cpu` in kHz (for `cpufreq` and `/proc/cpuinfo`).
pub fn cpu_freq_khz(cpu: usize) -> u32 {
    let base = crate::time::tsc_khz().max(100_000) as u32;
    if !HAS_APERF.load(Ordering::Relaxed) || cpu >= MAX_CPUS {
        return base;
    }
    let cur = crate::arch::gdt::cpu_id() as usize;
    let now = crate::time::now();
    let last = CORE_SAMPLE_NS[cpu].load(Ordering::Relaxed);
    if cpu == cur && now.saturating_sub(last) >= 100_000_000 {
        sample_local_freq(cpu);
    } else if last == 0 || now.saturating_sub(last) > STALE_NUDGE_NS {
        let apic = crate::arch::smp::apic_id_of(cpu);
        crate::irq::send_ipi(apic, crate::irq::TIMER_VEC);
    }
    let f = CPU_FREQ_KHZ[cpu].load(Ordering::Relaxed);
    if f > 0 { f } else { base }
}

fn init_cpufreq(ncpus: usize, max_leaf: u32) {
    let tsc_khz = crate::time::tsc_khz().max(100_000) as u32;
    let (base_khz, max_khz) = if max_leaf >= 0x16 {
        let (a, b, _, _) = cpuid(0x16, 0);
        let b_mhz = a & 0xffff;
        let m_mhz = b & 0xffff;
        let bk = if b_mhz >= 400 { b_mhz * 1000 } else { tsc_khz };
        let mk = if m_mhz >= b_mhz && m_mhz >= 400 { m_mhz * 1000 } else { bk };
        (bk, mk)
    } else {
        (tsc_khz, tsc_khz)
    };
    let min_khz = 800_000u32.min(base_khz);
    MAX_FREQ_KHZ.store(max_khz, Ordering::Relaxed);

    let min_str = format!("{}\n", min_khz);
    let max_str = format!("{}\n", max_khz);
    let base_str = format!("{}\n", base_khz);

    for c in 0..ncpus {
        let dir = sysfs::mkdirs(&format!("devices/system/cpu/cpu{}/cpufreq", c));
        let cpu_str = format!("{}\n", c);
        sysfs::put_file(&dir, b"affected_cpus", cpu_str.as_bytes());
        sysfs::put_file(&dir, b"related_cpus", cpu_str.as_bytes());
        sysfs::put_file(&dir, b"cpuinfo_min_freq", min_str.as_bytes());
        sysfs::put_file(&dir, b"cpuinfo_max_freq", max_str.as_bytes());
        sysfs::put_file(&dir, b"scaling_min_freq", min_str.as_bytes());
        sysfs::put_file(&dir, b"scaling_max_freq", max_str.as_bytes());
        sysfs::put_file(&dir, b"base_frequency", base_str.as_bytes());
        sysfs::put_file(&dir, b"scaling_driver", b"intel_pstate\n");
        sysfs::put_file(&dir, b"scaling_governor", b"powersave\n");
        sysfs::put_file(&dir, b"scaling_available_governors", b"performance powersave\n");
        put_dynamic(&dir, b"scaling_cur_freq", move || {
            format!("{}\n", cpu_freq_khz(c)).into_bytes()
        });
        put_dynamic(&dir, b"cpuinfo_cur_freq", move || {
            format!("{}\n", cpu_freq_khz(c)).into_bytes()
        });
    }
}

fn init_rapl(is_intel: bool, family: u32, model: u32, is_hypervisor: bool) {
    // RAPL MSRs (0x606 / 0x611) exist on bare-metal Intel Sandy Bridge+ (Fam 6, Model >= 0x2A);
    // hypervisors (KVM/QEMU) typically trap them with #GP, so skip when CPUID hypervisor bit is set.
    if !is_intel || is_hypervisor || family != 6 || model < 0x2a {
        return;
    }
    let unit = unsafe { rdmsr(MSR_RAPL_POWER_UNIT) };
    let eshift = ((unit >> 8) & 0x1f) as u32;
    if eshift == 0 || eshift > 28 {
        return;
    }
    RAPL_ENERGY_SHIFT.store(eshift, Ordering::Relaxed);
    let max_range_uj: u64 = (((1u128 << 32) * 1_000_000) >> eshift) as u64;

    let root = sysfs::mkdirs("devices/virtual/powercap/intel-rapl");
    let pkg = sysfs::mkdirs("devices/virtual/powercap/intel-rapl/intel-rapl:0");
    let class_pc = sysfs::mkdirs("class/powercap");
    let _ = class_pc.symlink(b"intel-rapl", b"../../devices/virtual/powercap/intel-rapl");
    let _ = class_pc.symlink(b"intel-rapl:0", b"../../devices/virtual/powercap/intel-rapl/intel-rapl:0");
    let _ = pkg.symlink(b"device", b"../../intel-rapl");
    let _ = root.create(b"power", S_IFDIR | 0o755, 0);
    let _ = pkg.create(b"power", S_IFDIR | 0o755, 0);

    sysfs::put_file(&pkg, b"name", b"package-0\n");
    sysfs::put_file(&pkg, b"enabled", b"1\n");
    let max_str = format!("{}\n", max_range_uj);
    sysfs::put_file(&pkg, b"max_energy_range_uj", max_str.as_bytes());
    put_dynamic(&pkg, b"energy_uj", move || {
        let raw = (unsafe { rdmsr(MSR_PKG_ENERGY_STATUS) } & 0xffff_ffff) as u128;
        let uj = ((raw * 1_000_000) >> eshift) as u64;
        format!("{}\n", uj).into_bytes()
    });
    crate::println!("hwmon: intel-rapl ready (shift={}, max_uj={})", eshift, max_range_uj);
}

// ---------------- Nuvoton NCT6683D / NCT6686D / NCT6687D Super-I/O ----------------

const NCT6687_LD_HWM: u8 = 0x0b;
const SIO_REG_LDSEL: u8 = 0x07;
const SIO_REG_DEVID: u8 = 0x20;
const SIO_REG_DEVREV: u8 = 0x21;
const SIO_REG_ENABLE: u8 = 0x30;
const SIO_REG_ADDR: u8 = 0x60;

const SIO_NCT6683_ID: u16 = 0xc730;
const SIO_NCT6686_ID: u16 = 0xd440;
const SIO_NCT6687_ID: u16 = 0xd590;
const SIO_ID_MASK: u16 = 0xfff0;

const EC_PAGE_OFF: u16 = 0;
const EC_IDX_OFF: u16 = 1;
const EC_DATA_OFF: u16 = 2;
const EC_PAGE_SELECT: u8 = 0xff;

static NCT_LOCK: SpinLock<()> = SpinLock::new(());

#[inline]
unsafe fn io_delay() {
    let _ = unsafe { inb(0x80) };
}

#[inline]
unsafe fn outb_p(port: u16, val: u8) {
    unsafe {
        outb(port, val);
        io_delay();
    }
}

#[inline]
unsafe fn inb_p(port: u16) -> u8 {
    unsafe {
        let v = inb(port);
        io_delay();
        v
    }
}

unsafe fn superio_inb(sio: u16, reg: u8) -> u8 {
    unsafe {
        outb(sio, reg);
        inb(sio + 1)
    }
}

unsafe fn superio_enter(sio: u16) {
    unsafe {
        outb(sio, 0x87);
        outb(sio, 0x87);
    }
}

unsafe fn superio_exit(sio: u16) {
    unsafe {
        outb(sio, 0xaa);
        outb(sio, 0x02);
        outb(sio + 1, 0x02);
    }
}

fn nct_ec_read(ec_base: u16, reg: u16) -> u8 {
    let _g = NCT_LOCK.lock();
    let page = (reg >> 8) as u8;
    let idx = (reg & 0xff) as u8;
    unsafe {
        outb_p(ec_base + EC_PAGE_OFF, EC_PAGE_SELECT);
        outb_p(ec_base + EC_PAGE_OFF, page);
        outb_p(ec_base + EC_IDX_OFF, idx);
        inb_p(ec_base + EC_DATA_OFF)
    }
}

fn nct_ec_read16(ec_base: u16, reg: u16) -> u16 {
    let _g = NCT_LOCK.lock();
    let read_one = |r: u16| -> u8 {
        let page = (r >> 8) as u8;
        let idx = (r & 0xff) as u8;
        unsafe {
            outb_p(ec_base + EC_PAGE_OFF, EC_PAGE_SELECT);
            outb_p(ec_base + EC_PAGE_OFF, page);
            outb_p(ec_base + EC_IDX_OFF, idx);
            inb_p(ec_base + EC_DATA_OFF)
        }
    };
    ((read_one(reg) as u16) << 8) | (read_one(reg + 1) as u16)
}

fn probe_nct6687_at(sio: u16) -> Option<(&'static str, u16)> {
    let _g = NCT_LOCK.lock();
    unsafe {
        superio_enter(sio);
        let id = ((superio_inb(sio, SIO_REG_DEVID) as u16) << 8)
            | (superio_inb(sio, SIO_REG_DEVREV) as u16);
        let name = match id & SIO_ID_MASK {
            SIO_NCT6683_ID => "nct6683",
            SIO_NCT6686_ID => "nct6686",
            SIO_NCT6687_ID => "nct6687",
            _ => {
                superio_exit(sio);
                return None;
            }
        };
        outb(sio, SIO_REG_LDSEL);
        outb(sio + 1, NCT6687_LD_HWM);
        let mut addr = ((superio_inb(sio, SIO_REG_ADDR) as u16) << 8)
            | (superio_inb(sio, SIO_REG_ADDR + 1) as u16);
        let end = crate::time::now() + 1_000_000;
        while crate::time::now() < end {
            core::hint::spin_loop();
        }
        let verify = ((superio_inb(sio, SIO_REG_ADDR) as u16) << 8)
            | (superio_inb(sio, SIO_REG_ADDR + 1) as u16);
        if addr == 0 || addr != verify {
            superio_exit(sio);
            return None;
        }
        if (addr & 0x07) == 0x05 {
            addr &= 0xfff8;
        }
        if addr < 0x100 || (addr & 0xf007) != 0 {
            superio_exit(sio);
            return None;
        }
        let en = superio_inb(sio, SIO_REG_ENABLE);
        if (en & 0x01) == 0 {
            superio_exit(sio);
            return None;
        }
        superio_exit(sio);
        Some((name, addr + 4)) // EC port 1 offset = +4 (e.g. 0x0a20 -> 0x0a24)
    }
}

fn init_nct6687(is_hypervisor: bool) {
    // Never poke raw Super-I/O ports inside a VM.
    if is_hypervisor {
        return;
    }
    let found = probe_nct6687_at(0x2e).or_else(|| probe_nct6687_at(0x4e));
    let Some((chip, ec_base)) = found else { return };

    let dev_sub = format!("devices/platform/{}.{}", chip, ec_base - 4);
    let (idx, hwdir) = register_hwmon(&dev_sub, chip);
    let _ = hwdir.symlink(b"device", format!("../../../{}.{}", chip, ec_base - 4).as_bytes());

    // 7 temperatures (0x100 + i*2): signed integer C + bit 7 half-degree flag
    const TEMP_LABELS: [&str; 7] = [
        "CPU", "System", "VRM MOS", "PCH", "CPU Socket", "PCIe x1", "M2_1",
    ];
    for (i, &label) in TEMP_LABELS.iter().enumerate() {
        let n = i + 1;
        let reg = 0x100u16 + (i as u16) * 2;
        sysfs::put_file(&hwdir, format!("temp{}_label", n).as_bytes(), format!("{}\n", label).as_bytes());
        put_dynamic(&hwdir, format!("temp{}_input", n).as_bytes(), move || {
            let v = nct_ec_read(ec_base, reg) as i8 as i32;
            let half = ((nct_ec_read(ec_base, reg + 1) >> 7) & 1) as i32;
            format!("{}\n", v * 1000 + half * 500).into_bytes()
        });
    }

    // 8 fans (0x140 + i*2): 16-bit big-endian RPM
    const FAN_LABELS: [&str; 8] = [
        "CPU Fan", "Pump Fan", "System Fan #1", "System Fan #2",
        "System Fan #3", "System Fan #4", "System Fan #5", "System Fan #6",
    ];
    for (i, &label) in FAN_LABELS.iter().enumerate() {
        let n = i + 1;
        let reg = 0x140u16 + (i as u16) * 2;
        sysfs::put_file(&hwdir, format!("fan{}_label", n).as_bytes(), format!("{}\n", label).as_bytes());
        put_dynamic(&hwdir, format!("fan{}_input", n).as_bytes(), move || {
            format!("{}\n", nct_ec_read16(ec_base, reg)).into_bytes()
        });
    }

    // 14 rail voltages (0x120 + reg*2): 12-bit ADC * rail multiplier (mV)
    const VOLT_DEFS: [(u16, i32, &str); 14] = [
        (0, 12, "+12V"),
        (1, 5, "+5V"),
        (11, 1, "+3.3V"),
        (2, 1, "CPU Soc"),
        (4, 1, "CPU Vcore"),
        (9, 1, "CPU 1P8"),
        (10, 1, "CPU VDDP"),
        (3, 2, "DRAM"),
        (5, 1, "Chipset"),
        (6, 1, "CPU SA"),
        (7, 1, "Voltage #2"),
        (8, 1, "AVCC3"),
        (12, 1, "AVSB"),
        (13, 1, "VBat"),
    ];
    for (i, &(vreg, mult, label)) in VOLT_DEFS.iter().enumerate() {
        let reg = 0x120u16 + vreg * 2;
        sysfs::put_file(&hwdir, format!("in{}_label", i).as_bytes(), format!("{}\n", label).as_bytes());
        put_dynamic(&hwdir, format!("in{}_input", i).as_bytes(), move || {
            let hi = (nct_ec_read(ec_base, reg) as i32) * 16;
            let lo = (nct_ec_read(ec_base, reg + 1) as i32) >> 4;
            format!("{}\n", (hi + lo) * mult).into_bytes()
        });
    }

    crate::println!("hwmon: {} ready at EC I/O {:#x} (hwmon{})", chip, ec_base, idx);
}

/// Probe CPU thermal/frequency/power MSRs, Super-I/O, and NVMe SMART sensors.
pub fn init() {
    let (max_leaf, ebx, ecx, edx) = cpuid(0, 0);
    let is_intel = ebx == 0x756e_6547 && edx == 0x4965_6e69 && ecx == 0x6c65_746e;
    let (eax1, _, ecx1, _) = cpuid(1, 0);
    let is_hypervisor = (ecx1 & (1 << 31)) != 0;
    let family = ((eax1 >> 8) & 0xf) + if ((eax1 >> 8) & 0xf) == 0xf { (eax1 >> 20) & 0xff } else { 0 };
    let model = ((eax1 >> 4) & 0xf) | (((eax1 >> 16) & 0xf) << 4);
    let ncpus = (crate::arch::smp::online_cpus() as usize).clamp(1, MAX_CPUS);

    let (has_dts, has_ptm, has_aperf) = if max_leaf >= 6 {
        let (eax6, _, ecx6, _) = cpuid(6, 0);
        (
            is_intel && (eax6 & (1 << 0)) != 0,
            is_intel && (eax6 & (1 << 6)) != 0,
            (ecx6 & (1 << 0)) != 0,
        )
    } else {
        (false, false, false)
    };

    HAS_DTS.store(has_dts, Ordering::Relaxed);
    HAS_PTM.store(has_ptm, Ordering::Relaxed);
    HAS_APERF.store(has_aperf, Ordering::Relaxed);

    // Expose /sys/devices/system/cpu/cpuN/cpufreq/* unconditionally so btop sees clock speeds
    init_cpufreq(ncpus, max_leaf);

    if has_dts || has_ptm {
        let tjmax = if family == 6 && model >= 0x1a {
            let v = ((unsafe { rdmsr(MSR_IA32_TEMPERATURE_TARGET) } >> 16) & 0xff) as i32;
            if (50..=125).contains(&v) { v } else { 100 }
        } else {
            100
        };
        TJMAX_C.store(tjmax, Ordering::Relaxed);

        let (hw_idx, hwdir) = register_hwmon("devices/platform/coretemp.0", "coretemp");
        let _ = hwdir.symlink(b"device", b"../../../coretemp.0");
        let crit_str = format!("{}\n", tjmax * 1000);
        let max_str = format!("{}\n", (tjmax - 20).max(60) * 1000);

        if has_ptm {
            sysfs::put_file(&hwdir, b"temp1_label", b"Package id 0\n");
            sysfs::put_file(&hwdir, b"temp1_max", max_str.as_bytes());
            sysfs::put_file(&hwdir, b"temp1_crit", crit_str.as_bytes());
            sysfs::put_file(&hwdir, b"temp1_crit_alarm", b"0\n");
            put_dynamic(&hwdir, b"temp1_input", || {
                format!("{}\n", read_pkg_temp_mc().unwrap_or(0)).into_bytes()
            });

            // Also mirror package temperature under /sys/class/thermal/thermal_zoneN (x86_pkg_temp)
            let tz_idx = NEXT_THERMAL_ID.fetch_add(1, Ordering::AcqRel);
            let tz_dir = sysfs::mkdirs(&format!("devices/virtual/thermal/thermal_zone{}", tz_idx));
            let class_tz = sysfs::mkdirs("class/thermal");
            let _ = class_tz.symlink(
                format!("thermal_zone{}", tz_idx).as_bytes(),
                format!("../../devices/virtual/thermal/thermal_zone{}", tz_idx).as_bytes(),
            );
            sysfs::put_file(&tz_dir, b"type", b"x86_pkg_temp\n");
            put_dynamic(&tz_dir, b"temp", || {
                format!("{}\n", read_pkg_temp_mc().unwrap_or(0)).into_bytes()
            });
        }

        if has_dts {
            for c in 0..ncpus {
                let idx = 2 + c;
                let lbl = format!("Core {}\n", c);
                sysfs::put_file(&hwdir, format!("temp{}_label", idx).as_bytes(), lbl.as_bytes());
                sysfs::put_file(&hwdir, format!("temp{}_max", idx).as_bytes(), max_str.as_bytes());
                sysfs::put_file(&hwdir, format!("temp{}_crit", idx).as_bytes(), crit_str.as_bytes());
                sysfs::put_file(&hwdir, format!("temp{}_crit_alarm", idx).as_bytes(), b"0\n");
                put_dynamic(&hwdir, format!("temp{}_input", idx).as_bytes(), move || {
                    format!("{}\n", read_core_temp_for(c)).into_bytes()
                });
            }
        }
        crate::println!(
            "hwmon: coretemp ready (hwmon{}, TjMax {} C, pkg={}, dts={}, {} cpus)",
            hw_idx, tjmax, has_ptm, has_dts, ncpus
        );
    }

    if has_dts || has_ptm || has_aperf {
        ENABLED.store(true, Ordering::Release);
        let now = crate::time::now().max(1);
        sample_this_cpu(now);
        for c in 1..ncpus {
            let apic = crate::arch::smp::apic_id_of(c);
            crate::irq::send_ipi(apic, crate::irq::TIMER_VEC);
        }
    }

    init_rapl(is_intel, family, model, is_hypervisor);
    init_nct6687(is_hypervisor);
    crate::nvme::register_hwmon();
}
