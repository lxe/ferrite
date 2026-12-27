//! IDT, exception/IRQ entry, and the shared user-return path.
//!
//! Every entry into the kernel from user mode (syscall, exception, IRQ)
//! builds the same `TrapFrame` on the task's kernel stack, so fork, signals,
//! execve and ptrace-like code see one register layout.
use core::arch::{asm, global_asm};
use super::gdt::KCS;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct TrapFrame {
    pub r15: u64, pub r14: u64, pub r13: u64, pub r12: u64,
    pub rbp: u64, pub rbx: u64, pub r11: u64, pub r10: u64,
    pub r9: u64, pub r8: u64, pub rax: u64, pub rcx: u64,
    pub rdx: u64, pub rsi: u64, pub rdi: u64,
    pub vector: u64, pub err: u64,
    pub rip: u64, pub cs: u64, pub rflags: u64, pub rsp: u64, pub ss: u64,
}
impl TrapFrame {
    pub fn from_user(&self) -> bool { self.cs & 3 == 3 }
}

macro_rules! stubs {
    ($($n:literal $e:literal),*) => {
        global_asm!(
            ".text",
            $(
                concat!(".global isr", $n, "\nisr", $n, ":\n"),
                concat!(".if ", $e, "\n push 0\n.endif\n"),
                concat!(" push ", $n, "\n jmp trap_common\n"),
            )*
            ".section .rodata\n.balign 8\n.global isr_table\nisr_table:\n",
            $( concat!(".quad isr", $n, "\n"), )*
            ".text\n",
        );
    };
}
// second literal: 1 = CPU pushes no error code (we push 0), 0 = has error code
stubs!(0 1,1 1,2 1,3 1,4 1,5 1,6 1,7 1,8 0,9 1,10 0,11 0,12 0,13 0,14 0,15 1,
       16 1,17 0,18 1,19 1,20 1,21 0,22 1,23 1,24 1,25 1,26 1,27 1,28 1,29 0,30 0,31 1,
       32 1,33 1,34 1,35 1,36 1,37 1,38 1,39 1,40 1,41 1,42 1,43 1,44 1,45 1,46 1,47 1,
       48 1,49 1,50 1,51 1,52 1,53 1,54 1,55 1,56 1,57 1,58 1,59 1,60 1,61 1,62 1,63 1,
       64 1,65 1,66 1,67 1,68 1,69 1,70 1,71 1,72 1,73 1,74 1,75 1,76 1,77 1,78 1,79 1,
       80 1,81 1,82 1,83 1,84 1,85 1,86 1,87 1,88 1,89 1,90 1,91 1,92 1,93 1,94 1,95 1,
       96 1,97 1,98 1,99 1,100 1,101 1,102 1,103 1,104 1,105 1,106 1,107 1,108 1,109 1,110 1,111 1,
       112 1,113 1,114 1,115 1,116 1,117 1,118 1,119 1,120 1,121 1,122 1,123 1,124 1,125 1,126 1,127 1,
       240 1,241 1,242 1,243 1,244 1,245 1,246 1,247 1,248 1,249 1,250 1,251 1,252 1,253 1,254 1,255 1);

global_asm!(r#"
.text
.global trap_common
trap_common:
    testb $3, 24(%rsp)
    jz 1f
    swapgs
1:  push %rdi
    push %rsi
    push %rdx
    push %rcx
    push %rax
    push %r8
    push %r9
    push %r10
    push %r11
    push %rbx
    push %rbp
    push %r12
    push %r13
    push %r14
    push %r15
    cld
    mov %rsp, %rdi
    call trap_handler
.global trap_return
trap_return:
    testb $3, 144(%rsp)
    jz 3f
    /* A program can choose this RIP (signal frame, handler, ptrace, ELF entry). iretq faults
       on a non-canonical one in the kernel, with the user's GS already in place. Raise the #GP
       here instead, as if the program had taken it, while the frame is still whole. */
    mov 136(%rsp), %rax
    mov %rax, %rcx
    shl $16, %rcx
    sar $16, %rcx
    cmp %rax, %rcx
    je 3f
    movq $13, 120(%rsp)
    movq $0, 128(%rsp)
    mov %rsp, %rdi
    call trap_handler
    jmp trap_return
3:  pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %rbp
    pop %rbx
    pop %r11
    pop %r10
    pop %r9
    pop %r8
    pop %rax
    pop %rcx
    pop %rdx
    pop %rsi
    pop %rdi
    add $16, %rsp
    testb $3, 8(%rsp)
    jz 2f
    swapgs
2:  iretq
"#, options(att_syntax));

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Gate { off_lo: u16, sel: u16, ist: u8, attr: u8, off_mid: u16, off_hi: u32, _z: u32 }

static mut IDT: [Gate; 256] = [Gate { off_lo: 0, sel: 0, ist: 0, attr: 0, off_mid: 0, off_hi: 0, _z: 0 }; 256];

unsafe extern "C" { static isr_table: [u64; 144]; }

pub fn init() {
    unsafe {
        let idt = &mut *core::ptr::addr_of_mut!(IDT);
        let vecs = (0..128).chain(240..256);
        for (i, v) in vecs.enumerate() {
            let h = isr_table[i];
            let ist = match v {
                8 => 1,  // #DF  -> IST1
                2 => 2,  // #NMI -> IST2
                18 => 3, // #MC  -> IST3
                _ => 0,
            };
            let dpl = if v == 3 || v == 4 { 3 } else { 0 };
            idt[v] = Gate {
                off_lo: h as u16, sel: KCS, ist, attr: 0x8e | (dpl << 5),
                off_mid: (h >> 16) as u16, off_hi: (h >> 32) as u32, _z: 0,
            };
        }
        load();
    }
}
pub fn load() {
    #[repr(C, packed)]
    struct Desc { lim: u16, base: u64 }
    let d = Desc { lim: (256 * 16 - 1) as u16, base: core::ptr::addr_of!(IDT) as u64 };
    unsafe { asm!("lidt [{}]", in(reg) &d, options(nostack)) };
}

/// A machine check: stop, with what the CPU's error banks hold in the panic message. It may have come in the middle
/// of a console write, and an Intel CPU sends it to every CPU at once. So one CPU claims the report, the others stop
/// here, and nothing is printed before the panic has stopped them.
fn machine_check(f: &TrapFrame) -> ! {
    super::cpu::irq_disable();
    if !super::smp::claim_panic() { super::smp::halt_stopped() }
    panic!("machine check (hardware error) at rip={:#x}{}", f.rip, MachineCheckBanks);
}

/// This CPU's machine-check banks that hold an error, a line each.
struct MachineCheckBanks;
impl core::fmt::Display for MachineCheckBanks {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        use super::cpu::{cpuid, rdmsr};
        if cpuid(1, 0).3 & (1 << 14) == 0 { return Ok(()) }
        let banks = unsafe { rdmsr(0x179) } as u32 & 0xff; // IA32_MCG_CAP
        for b in 0..banks.min(32) {
            let status = unsafe { rdmsr(0x401 + 4 * b) }; // IA32_MCi_STATUS: valid, bit 63; address valid, bit 58
            if status >> 63 == 0 { continue }
            let addr = if status & (1 << 58) != 0 { unsafe { rdmsr(0x402 + 4 * b) } } else { 0 };
            write!(f, "\nmachine check bank {}: status={:#x} addr={:#x}", b, status, addr)?;
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
extern "C" fn trap_handler(f: &mut TrapFrame) {
    let from_user = f.from_user();
    match f.vector {
        2 => {
            if super::smp::is_panicking() || crate::time::handle_watchdog_nmi(f) {
                super::smp::halt_stopped();
            }
            crate::task::signal::exception(f);
        }
        14 => crate::mm::vm::page_fault(f),
        18 => machine_check(f),
        32..=127 | 240..=255 => {
            super::gdt::irq_enter();
            crate::irq::dispatch(f.vector as u8, from_user);
            super::gdt::irq_exit();
        }
        _ => crate::task::signal::exception(f),
    }
    if from_user { crate::task::exit_to_user_fast(f, false, false) }
}
