//! SMP bringup (Stage 0 + Stage 1 of `docs/research/smp-plan.md`):
//! - Shared per-CPU feature initialization (CR4, XCR0, PAT, TSC_AUX, syscall MSRs,
//!   CPUID 0x1A hybrid core type, TSC_ADJUST skew check).
//! - 16-bit -> 32-bit -> 64-bit low-memory AP trampoline at physical 0x8000.
//! - INIT-SIPI-SIPI via x2APIC ICR bringing all APs online into idle halt.
//! - Panic NMI stop-other-CPUs support.
use alloc::boxed::Box;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU32, Ordering};
use crate::arch::{cpu, gdt, syscall, trap};
use crate::mm::{frame, p2v, paging, v2p};

pub const MAX_CPUS: usize = 64;

const TRAMPOLINE_PA: u64 = 0x8000;
const TRAMPOLINE_PAGE: u8 = (TRAMPOLINE_PA >> 12) as u8;
const MAILBOX_PA: u64 = TRAMPOLINE_PA + 0xF00;
const _: () = assert!(crate::mm::PHYS_OFFSET == 0xffff_8000_0000_0000);

#[repr(C)]
struct ApMailbox {
    boot_pml4: u64,   // +0
    high_entry: u64,  // +8
    stack_top: u64,   // +16
    cpu_id: u64,      // +24
    apic_id: u64,     // +32
    percpu: u64,      // +40
    ist_base: u64,    // +48
    kernel_pml4: u64, // +56
}

global_asm!(r#"
.section .rodata
.balign 16
.global ap_trampoline_start
ap_trampoline_start:
.code16
    cli
    cld
    xor %ax, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    lgdt (0x8000 + ap_gdtr - ap_trampoline_start)
    mov %cr0, %eax
    or $1, %eax
    mov %eax, %cr0
    ljmp $0x08, $(0x8000 + ap_pm32 - ap_trampoline_start)

.code32
.balign 8
ap_pm32:
    mov $0x10, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    /* CR4: PAE | PGE | OSFXSR | OSXMMEXCPT */
    mov %cr4, %eax
    or $((1<<5) | (1<<7) | (1<<9) | (1<<10)), %eax
    mov %eax, %cr4
    /* CR3 = boot_pml4 (identity + kernel window < 4 GiB) */
    mov $0x8F00, %ebx
    mov (%ebx), %eax
    mov %eax, %cr3
    /* EFER: LME | NXE | SCE */
    mov $0xC0000080, %ecx
    rdmsr
    or $((1<<8) | (1<<11) | (1<<0)), %eax
    wrmsr
    /* CR0: PG | WP | NE | MP | PE, clear EM/TS */
    mov %cr0, %eax
    and $~((1<<2) | (1<<3)), %eax
    or $((1<<31) | (1<<16) | (1<<5) | (1<<1) | 1), %eax
    mov %eax, %cr0
    ljmpl $0x18, $(0x8000 + ap_lm64 - ap_trampoline_start)

.code64
.balign 8
ap_lm64:
    mov $0x10, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    xor %ax, %ax
    mov %ax, %fs
    mov %ax, %gs
    mov $0x8F00, %ebx
    mov 8(%rbx), %rax
    jmp *%rax

.balign 8
ap_gdt:
    .quad 0x0000000000000000  /* 0x00: null */
    .quad 0x00cf9a000000ffff  /* 0x08: 32-bit code */
    .quad 0x00cf92000000ffff  /* 0x10: data */
    .quad 0x00af9a000000ffff  /* 0x18: 64-bit code */
ap_gdtr:
    .word (ap_gdtr - ap_gdt - 1)
    .long (0x8000 + ap_gdt - ap_trampoline_start)
.global ap_trampoline_end
ap_trampoline_end:

.text
.code64
.global ap_high_trampoline
ap_high_trampoline:
    /* Running in higher-half .text (mapped in both boot_pml4 and kernel_pml4).
     * Switch to full kernel_pml4 before loading the AP stack so stacks above
     * 4 GiB physical RAM are mapped. */
    movabs $0xffff800000008f00, %rbx
    mov 56(%rbx), %rax
    mov %rax, %cr3
    mov 16(%rbx), %rsp
    mov 24(%rbx), %rdi
    mov 32(%rbx), %rsi
    mov 40(%rbx), %rdx
    mov 48(%rbx), %rcx
    xor %ebp, %ebp
    call ap_rust_entry
1:  cli
    hlt
    jmp 1b
"#, options(att_syntax));

unsafe extern "C" {
    static ap_trampoline_start: u8;
    static ap_trampoline_end: u8;
    static boot_pml4: [u64; 512];
    fn ap_high_trampoline();
}

static CPUS: [AtomicPtr<gdt::PerCpu>; MAX_CPUS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];
static APIC_IDS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static ONLINE_CPUS: AtomicU32 = AtomicU32::new(1);
static P_CORE_MASK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static E_CORE_MASK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static HAS_MWAIT: AtomicBool = AtomicBool::new(false);
static AP_ACK: AtomicU32 = AtomicU32::new(0);
static SMP_SCHED_READY: AtomicBool = AtomicBool::new(false);
static PANICKING: AtomicBool = AtomicBool::new(false);
static HAS_TSC_ADJUST: AtomicBool = AtomicBool::new(false);
static BSP_TSC_ADJUST: AtomicI64 = AtomicI64::new(0);

#[inline(always)]
pub fn is_panicking() -> bool { PANICKING.load(Ordering::Relaxed) }

#[inline(always)]
pub fn online_cpus() -> u32 { ONLINE_CPUS.load(Ordering::Acquire) }

#[inline(always)]
pub fn p_core_mask() -> u64 { P_CORE_MASK.load(Ordering::Relaxed) }

#[inline(always)]
pub fn e_core_mask() -> u64 { E_CORE_MASK.load(Ordering::Relaxed) }

#[inline(always)]
pub fn has_mwait() -> bool { HAS_MWAIT.load(Ordering::Relaxed) }

#[inline(always)]
pub fn online_mask() -> u64 {
    let n = online_cpus();
    if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
}

#[inline(always)]
pub fn apic_id_of(cpu: usize) -> u32 {
    APIC_IDS[cpu].load(Ordering::Acquire)
}

#[inline(always)]
pub fn percpu_of(cpu: usize) -> *mut gdt::PerCpu {
    CPUS[cpu].load(Ordering::Acquire)
}

/// Signal all APs that their per-CPU idle tasks have been installed and they
/// may enter `sched::idle_loop()`.
pub fn release_aps() {
    SMP_SCHED_READY.store(true, Ordering::Release);
}

/// Freeze all other online CPUs via NMI during a kernel panic.
pub fn stop_other_cpus() {
    PANICKING.store(true, Ordering::SeqCst);
    if online_cpus() > 1 {
        crate::irq::send_nmi_others();
    }
}

/// Read Intel hybrid core type (CPUID leaf 0x1A): 0x40 = P-core, 0x20 = E-core, 0 = uniform/VM.
fn detect_core_type() -> u8 {
    let (max_leaf, ..) = cpu::cpuid(0, 0);
    if max_leaf >= 0x1A {
        let (eax, ..) = cpu::cpuid(0x1A, 0);
        (eax >> 24) as u8
    } else {
        0
    }
}

/// Unified per-CPU architectural initialization called on BOTH BSP and every AP:
/// CR4 (FSGSBASE/PCIDE/OSXSAVE/SMEP/SMAP), XCR0, PAT, TSC_AUX, syscall MSRs,
/// hybrid core type, and TSC_ADJUST consistency check.
pub fn init_cpu_local(cpu_id: u32) {
    let (_, _, c1, _) = cpu::cpuid(1, 0);
    let (_, b7, _, _) = cpu::cpuid(7, 0);
    let mut cr4 = cpu::read_cr4();
    if b7 & 1 != 0 { cr4 |= 1 << 16; }        // FSGSBASE
    if c1 & (1 << 17) != 0 { cr4 |= 1 << 17; } // PCIDE (CR3 low 12 bits are 0 here)
    cr4 |= 1 << 18;                            // OSXSAVE
    if b7 & (1 << 7) != 0 { cr4 |= 1 << 20; }  // SMEP
    if b7 & (1 << 20) != 0 { cr4 |= 1 << 21; } // SMAP
    unsafe { cpu::write_cr4(cr4) };
    // Enable x87 | SSE | AVX in XCR0
    unsafe {
        core::arch::asm!(
            "xsetbv",
            in("ecx") 0u32,
            in("eax") crate::task::XCR0 as u32,
            in("edx") 0u32,
            options(nostack)
        );
    }
    // PAT: entry 1 = WC (used by ioremap(wc)), others Linux defaults
    unsafe { cpu::wrmsr(cpu::MSR_PAT, 0x0007_0406_0007_0106) };
    // TSC_AUX = logical cpu_id (read by rdtscp and vDSO getcpu)
    let (max_ext, ..) = cpu::cpuid(0x8000_0000, 0);
    if max_ext >= 0x8000_0001 {
        let (_, _, _, d_ext) = cpu::cpuid(0x8000_0001, 0);
        if d_ext & (1 << 27) != 0 {
            unsafe { cpu::wrmsr(cpu::MSR_TSC_AUX, cpu_id as u64) };
        }
    }
    syscall::init();
    gdt::percpu().core_type = detect_core_type();
    if cpu_id == 0 {
        if c1 & (1 << 3) != 0 {
            HAS_MWAIT.store(true, Ordering::Relaxed);
        }
        if b7 & (1 << 1) != 0 {
            HAS_TSC_ADJUST.store(true, Ordering::Relaxed);
            BSP_TSC_ADJUST.store(unsafe { cpu::rdmsr(cpu::MSR_TSC_ADJUST) as i64 }, Ordering::Relaxed);
        }
    } else if HAS_TSC_ADJUST.load(Ordering::Relaxed) {
        let adj = unsafe { cpu::rdmsr(cpu::MSR_TSC_ADJUST) as i64 };
        let bsp = BSP_TSC_ADJUST.load(Ordering::Relaxed);
        if adj != bsp {
            crate::println!("ferrite: smp: WARNING CPU {} TSC_ADJUST={} != BSP {}", cpu_id, adj, bsp);
        }
    }
}

/// Rust entry point for each Application Processor (running on its own 64 KiB
/// boot stack with `kernel_pml4` loaded and interrupts disabled).
#[unsafe(no_mangle)]
extern "C" fn ap_rust_entry(cpu_id: u64, apic_id: u64, percpu_ptr: u64, ist_base: u64) -> ! {
    let pc = unsafe { &mut *(percpu_ptr as *mut gdt::PerCpu) };
    let df_top = ist_base + gdt::IST_STACK_SIZE as u64;
    let nmi_top = ist_base + (2 * gdt::IST_STACK_SIZE) as u64;
    let mc_top = ist_base + (3 * gdt::IST_STACK_SIZE) as u64;
    unsafe { gdt::init_percpu(pc, cpu_id as u32, apic_id as u32, df_top, nmi_top, mc_top) };
    trap::load();
    init_cpu_local(cpu_id as u32);
    crate::irq::init_local();
    ONLINE_CPUS.fetch_add(1, Ordering::AcqRel);
    AP_ACK.store(cpu_id as u32, Ordering::Release);
    // Keep IRQs disabled while waiting for BSP to install this AP's idle Task
    // and PerCpu::current, so no IRQ/trap can observe current == null.
    while !SMP_SCHED_READY.load(Ordering::Acquire) {
        cpu::pause();
    }
    let idle = unsafe { &*(pc.idle as *const crate::task::Task) };
    gdt::set_kernel_stack(idle.kstack_top());
    cpu::irq_enable();
    crate::task::sched::idle_loop();
}

fn delay_us(us: u64) {
    let start = crate::time::now();
    let target = start.saturating_add(us * 1_000);
    while crate::time::now() < target {
        cpu::pause();
    }
}

/// Bring up all Application Processors listed in the ACPI MADT into idle halt.
pub fn init(madt_apic_ids: &[u32]) {
    let bsp_apic = crate::irq::apic_id();
    gdt::percpu().apic_id = bsp_apic;
    CPUS[0].store(gdt::bsp_percpu_ptr(), Ordering::Release);
    APIC_IDS[0].store(bsp_apic, Ordering::Release);

    let mut aps = [0u32; MAX_CPUS];
    let mut nap = 0usize;
    for &id in madt_apic_ids {
        if id == bsp_apic { continue }
        if aps[..nap].contains(&id) { continue }
        if nap + 1 >= MAX_CPUS { break }
        aps[nap] = id;
        nap += 1;
    }
    if nap == 0 { return }

    // Copy 16/32/64-bit trampoline to physical 0x8000 (reserved < 1 MiB).
    let t_start = core::ptr::addr_of!(ap_trampoline_start) as usize;
    let t_end = core::ptr::addr_of!(ap_trampoline_end) as usize;
    let t_len = t_end - t_start;
    assert!(t_len <= 0xF00, "AP trampoline too large: {} bytes", t_len);
    unsafe {
        core::ptr::copy_nonoverlapping(t_start as *const u8, p2v(TRAMPOLINE_PA) as *mut u8, t_len);
    }

    let boot_pml4_pa = v2p(core::ptr::addr_of!(boot_pml4) as u64);
    assert!(boot_pml4_pa < (1u64 << 32), "boot_pml4 above 4 GiB: {:#x}", boot_pml4_pa);
    let kernel_pml4_pa = paging::kernel_pml4();
    let high_entry = ap_high_trampoline as *const () as usize as u64;

    // Issue INIT IPI to all APs, then wait the Intel SDM 10 ms reset window once.
    for &apic_id in &aps[..nap] {
        crate::irq::send_init_ipi(apic_id);
    }
    delay_us(10_000);

    // Start each AP sequentially with its own PerCpu, 64 KiB boot stack, and IST stacks.
    for (idx, &apic_id) in aps[..nap].iter().enumerate() {
        let cpu_id = (idx + 1) as u32;
        let Some(stack_pfn) = frame::alloc_pages(4) else { panic!("ap stack") }; // 64 KiB
        let stack_top = p2v((stack_pfn as u64) << 12) + 65536;
        let Some(ist_pfn) = frame::alloc_pages(4) else { panic!("ap ist stacks") }; // 3 x 16 KiB inside 64 KiB
        let ist_base = p2v((ist_pfn as u64) << 12);
        let pc_ptr = Box::into_raw(Box::new(gdt::PerCpu::new()));
        CPUS[cpu_id as usize].store(pc_ptr, Ordering::Release);
        APIC_IDS[cpu_id as usize].store(apic_id, Ordering::Release);

        unsafe {
            let mb = p2v(MAILBOX_PA) as *mut ApMailbox;
            core::ptr::write_volatile(mb, ApMailbox {
                boot_pml4: boot_pml4_pa,
                high_entry,
                stack_top,
                cpu_id: cpu_id as u64,
                apic_id: apic_id as u64,
                percpu: pc_ptr as u64,
                ist_base,
                kernel_pml4: kernel_pml4_pa,
            });
        }
        AP_ACK.store(0, Ordering::Release);
        core::sync::atomic::fence(Ordering::SeqCst);

        // First SIPI + 200 us wait; send second SIPI if not yet online.
        crate::irq::send_sipi(apic_id, TRAMPOLINE_PAGE);
        let t0 = crate::time::now();
        while AP_ACK.load(Ordering::Acquire) != cpu_id && crate::time::now() - t0 < 200_000 {
            cpu::pause();
        }
        if AP_ACK.load(Ordering::Acquire) != cpu_id {
            crate::irq::send_sipi(apic_id, TRAMPOLINE_PAGE);
            let t1 = crate::time::now();
            while AP_ACK.load(Ordering::Acquire) != cpu_id && crate::time::now() - t1 < 100_000_000 {
                cpu::pause();
            }
        }
        if AP_ACK.load(Ordering::Acquire) != cpu_id {
            crate::println!("ferrite: smp: WARNING CPU {} (APIC {}) did not respond", cpu_id, apic_id);
        }
    }

    let online = online_cpus();
    let total = (nap + 1) as u32;
    let (mut p_cores, mut e_cores, mut uniform) = (0u32, 0u32, 0u32);
    let (mut p_mask, mut e_mask) = (0u64, 0u64);
    for i in 0..total as usize {
        let p = CPUS[i].load(Ordering::Acquire);
        if !p.is_null() {
            match unsafe { (*p).core_type } {
                0x40 => { p_cores += 1; p_mask |= 1u64 << i; }
                0x20 => { e_cores += 1; e_mask |= 1u64 << i; }
                _ => uniform += 1,
            }
        }
    }
    // Allow QEMU/VM soak testing to exercise the bare-metal hybrid P/E-core
    // scheduler paths via `ferrite.hybrid=<p_count>` when CPUID 0x1A is uniform.
    if uniform > 0 && p_cores == 0 && e_cores == 0 {
        if let Some(p_req) = crate::cmdline()
            .split(' ')
            .find_map(|a| a.strip_prefix("ferrite.hybrid="))
            .and_then(|s| s.parse::<usize>().ok())
        {
            if p_req > 0 && p_req < total as usize {
                uniform = 0;
                for i in 0..total as usize {
                    let p = CPUS[i].load(Ordering::Acquire);
                    if !p.is_null() {
                        if i < p_req {
                            unsafe { (*p).core_type = 0x40; }
                            p_cores += 1;
                            p_mask |= 1u64 << i;
                        } else {
                            unsafe { (*p).core_type = 0x20; }
                            e_cores += 1;
                            e_mask |= 1u64 << i;
                        }
                    }
                }
            }
        }
    }
    P_CORE_MASK.store(p_mask, Ordering::Release);
    E_CORE_MASK.store(e_mask, Ordering::Release);
    crate::println!(
        "ferrite: smp: {}/{} CPUs online ({} P-core, {} E-core, {} uniform, mwait={})",
        online, total, p_cores, e_cores, uniform, has_mwait()
    );
}
