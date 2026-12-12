//! Power off / reboot: ACPI FADT (`PM1a_CNT`/`_S5_` and `RESET_REG`) for bare
//! metal, with QEMU `isa-debug-exit` + standard fallback ports.
use crate::arch::cpu;
use crate::bootinfo::{self, AcpiPower};
use crate::sync::SpinLock;

static ACPI_PWR: SpinLock<Option<AcpiPower>> = SpinLock::new(None);
static RESET_MMIO_VA: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PANICKING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The panic handler is about to power off/reboot: shut drives down without taking locks it may not get.
pub fn mark_panic() { PANICKING.store(true, core::sync::atomic::Ordering::Relaxed) }

fn shutdown_devices() {
    let panicking = PANICKING.load(core::sync::atomic::Ordering::Relaxed);
    if !panicking { crate::fs::ext4::sync_all(true); }
    crate::nvme::shutdown(panicking);
    crate::console::flush_serial();
}

pub fn init(rsdp: u64) {
    if let Some(p) = bootinfo::fadt_power_info(rsdp) {
        if p.has_reset && p.reset_space == 0 {
            let va = crate::mm::paging::ioremap(p.reset_addr & !0xfff, 4096, false);
            RESET_MMIO_VA.store(va + (p.reset_addr & 0xfff), core::sync::atomic::Ordering::Release);
        }
        *ACPI_PWR.lock() = Some(p);
    }
}

pub fn poweroff(code: i32) -> ! {
    shutdown_devices();
    cpu::irq_disable();
    unsafe {
        // isa-debug-exit (QEMU): exit status = (code << 1) | 1 (no-op on bare metal)
        cpu::outl(0xf4, code as u32);
        // Real hardware ACPI FADT S5 sleep transition
        if let Some(g) = ACPI_PWR.try_lock() {
            if let Some(p) = *g {
                if p.has_s5 && p.pm1a_cnt != 0 {
                    // Enable ACPI mode if SCI_EN (bit 0) is still clear
                    if p.smi_cmd != 0 && p.acpi_enable != 0 && (cpu::inb(p.pm1a_cnt) & 1) == 0 {
                        cpu::outb(p.smi_cmd, p.acpi_enable);
                        for _ in 0..100_000 {
                            if (cpu::inb(p.pm1a_cnt) & 1) != 0 { break }
                            core::hint::spin_loop();
                        }
                    }
                    cpu::outw(p.pm1a_cnt, ((p.slp_typ_a as u16) << 10) | (1 << 13));
                    if p.pm1b_cnt != 0 {
                        cpu::outw(p.pm1b_cnt, ((p.slp_typ_b as u16) << 10) | (1 << 13));
                    }
                }
            }
        }
        // QEMU q35 / piix4 fallbacks
        cpu::outw(0x604, 0x2000);
        cpu::outw(0xB004, 0x2000);
    }
    loop { cpu::halt() }
}

pub fn reboot() -> ! {
    shutdown_devices();
    cpu::irq_disable();
    unsafe {
        if let Some(g) = ACPI_PWR.try_lock() {
            if let Some(p) = *g {
                if p.has_reset {
                    if p.reset_space == 1 {
                        cpu::outb(p.reset_addr as u16, p.reset_val);
                    } else if p.reset_space == 0 {
                        let va = RESET_MMIO_VA.load(core::sync::atomic::Ordering::Acquire);
                        if va != 0 {
                            core::ptr::write_volatile(va as *mut u8, p.reset_val);
                        }
                    }
                }
            }
        }
        // PCI reset register (full cold/warm reset) + 8042 keyboard controller fallbacks
        cpu::outb(0xcf9, 0x02);
        cpu::outb(0xcf9, 0x06);
        cpu::outb(0x64, 0xfe);
    }
    loop { cpu::halt() }
}
