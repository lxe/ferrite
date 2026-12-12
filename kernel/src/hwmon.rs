//! Intel `coretemp` hardware thermal monitoring driver (`/sys/class/hwmon/hwmon0`).
//!
//! Safely probes CPUID leaf `0x06` (`DTS` bit 0 and `PTM` bit 6) on GenuineIntel
//! CPUs, reads TjMax from `MSR_IA32_TEMPERATURE_TARGET` (`0x1A2`), and exposes:
//! - `/sys/devices/platform/coretemp.0/hwmon/hwmon0/` (with `/sys/class/hwmon/hwmon0`
//!   symlink matching Linux's `coretemp` layout expected by `btop` and `lm-sensors`)
//! - `name` = `coretemp`
//! - `temp1_*`: Package id 0 (`MSR_IA32_PACKAGE_THERM_STATUS` `0x1B1`)
//! - `temp{2+c}_*`: Core `c` (`MSR_IA32_THERM_STATUS` `0x19C`, cached per-CPU on
//!   timer ticks and nudged lazily on reads if stale so idle E-cores stay live).
//!
//! On VMs or non-Intel CPUs without CPUID.06H DTS/PTM, `init()` is a clean no-op
//! and never executes thermal `rdmsr` instructions.

use alloc::boxed::Box;
use alloc::format;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use crate::arch::cpu::{cpuid, rdmsr};
use crate::arch::smp::MAX_CPUS;
use crate::fs::proc::ProcFile;
use crate::fs::tmpfs::TmpDir;
use crate::fs::{Inode, S_IFDIR};
use crate::sysfs;

const MSR_IA32_THERM_STATUS: u32 = 0x19C;
const MSR_IA32_TEMPERATURE_TARGET: u32 = 0x1A2;
const MSR_IA32_PACKAGE_THERM_STATUS: u32 = 0x1B1;

const SAMPLE_INTERVAL_NS: u64 = 500_000_000; // 500 ms per-CPU RDMSR throttle
const STALE_NUDGE_NS: u64 = 1_500_000_000;   // 1.5 s stale threshold for lazy IPI nudge

static ENABLED: AtomicBool = AtomicBool::new(false);
static HAS_DTS: AtomicBool = AtomicBool::new(false);
static HAS_PTM: AtomicBool = AtomicBool::new(false);
static TJMAX_C: AtomicI32 = AtomicI32::new(100);

static CORE_TEMP_MC: [AtomicI32; MAX_CPUS] = [const { AtomicI32::new(0) }; MAX_CPUS];
static CORE_SAMPLE_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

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

/// Sample the current CPU's core temperature into `CORE_TEMP_MC[cpu]` (throttled
/// to at most once every 500 ms per CPU). Safe to call from `timer_irq`.
#[inline]
pub fn sample_this_cpu(now_ns: u64) {
    if !ENABLED.load(Ordering::Relaxed) || !HAS_DTS.load(Ordering::Relaxed) {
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
    if let Some(mc) = read_local_core_temp_mc() {
        CORE_TEMP_MC[cpu].store(mc, Ordering::Relaxed);
        CORE_SAMPLE_NS[cpu].store(now_ns.max(1), Ordering::Relaxed);
    }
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

fn put_dynamic(dir: &Arc<dyn Inode>, name: &[u8], f: impl Fn() -> alloc::vec::Vec<u8> + Send + Sync + 'static) {
    let node = ProcFile::new(0o444, Box::new(move || Ok(f())));
    if let Some(td) = dir.as_any().downcast_ref::<TmpDir>() {
        td.insert(name, node);
    }
}

/// Probe Intel thermal MSRs and populate `/sys/class/hwmon/hwmon0` if supported.
pub fn init() {
    let (max_leaf, ebx, ecx, edx) = cpuid(0, 0);
    // "GenuineIntel"
    let is_intel = ebx == 0x756e_6547 && edx == 0x4965_6e69 && ecx == 0x6c65_746e;
    if !is_intel || max_leaf < 6 {
        return;
    }
    let (eax6, _, _, _) = cpuid(6, 0);
    let has_dts = (eax6 & (1 << 0)) != 0;
    let has_ptm = (eax6 & (1 << 6)) != 0;
    if !has_dts && !has_ptm {
        return;
    }

    // Read TjMax from MSR_IA32_TEMPERATURE_TARGET on Family 6 modern Intel cores
    let (eax1, _, _, _) = cpuid(1, 0);
    let family = ((eax1 >> 8) & 0xf) + if ((eax1 >> 8) & 0xf) == 0xf { (eax1 >> 20) & 0xff } else { 0 };
    let model = ((eax1 >> 4) & 0xf) | (((eax1 >> 16) & 0xf) << 4);
    let tjmax = if family == 6 && model >= 0x1a {
        let v = ((unsafe { rdmsr(MSR_IA32_TEMPERATURE_TARGET) } >> 16) & 0xff) as i32;
        if (50..=125).contains(&v) { v } else { 100 }
    } else {
        100
    };

    TJMAX_C.store(tjmax, Ordering::Relaxed);
    HAS_DTS.store(has_dts, Ordering::Relaxed);
    HAS_PTM.store(has_ptm, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Release);

    let now = crate::time::now().max(1);
    sample_this_cpu(now);
    let ncpus = (crate::arch::smp::online_cpus() as usize).clamp(1, MAX_CPUS);
    for c in 1..ncpus {
        let apic = crate::arch::smp::apic_id_of(c);
        crate::irq::send_ipi(apic, crate::irq::TIMER_VEC);
    }

    // Create /sys/devices/platform/coretemp.0/hwmon/hwmon0 and symlink from /sys/class/hwmon/hwmon0
    let hwdir = sysfs::mkdirs("devices/platform/coretemp.0/hwmon/hwmon0");
    let class_hwmon = sysfs::mkdirs("class/hwmon");
    let _ = class_hwmon.symlink(b"hwmon0", b"../../devices/platform/coretemp.0/hwmon/hwmon0");
    // Also link device -> ../../../coretemp.0 inside hwmon0
    let _ = hwdir.symlink(b"device", b"../../../coretemp.0");
    let _ = hwdir.create(b"power", S_IFDIR | 0o755, 0);

    sysfs::put_file(&hwdir, b"name", b"coretemp\n");
    let crit_str = format!("{}\n", tjmax * 1000);
    let max_str = format!("{}\n", (tjmax - 20).max(60) * 1000);

    // temp1 = Package id 0
    if has_ptm {
        sysfs::put_file(&hwdir, b"temp1_label", b"Package id 0\n");
        sysfs::put_file(&hwdir, b"temp1_max", max_str.as_bytes());
        sysfs::put_file(&hwdir, b"temp1_crit", crit_str.as_bytes());
        sysfs::put_file(&hwdir, b"temp1_crit_alarm", b"0\n");
        put_dynamic(&hwdir, b"temp1_input", || {
            let mc = read_pkg_temp_mc().unwrap_or(0);
            format!("{}\n", mc).into_bytes()
        });
    }

    // temp{2+c} = Core c (matches /proc/cpuinfo core id 0..ncpus-1)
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
        "hwmon: coretemp ready (TjMax {} C, pkg={}, dts={}, {} cpus)",
        tjmax, has_ptm, has_dts, ncpus
    );
}
