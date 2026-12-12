//! Raw x86_64 instructions.
use core::arch::{asm, global_asm};

// ERMS/FSRM kernel memcpy/memset/memmove (Linux arch/x86/lib/memcpy_64.S).
// compiler_builtins's default x86_64-unknown-none memcpy uses `rep movsq`, which
// misses Intel ERMS/FSRM 64-byte microcode fast paths on misaligned copies (~4.5 GB/s
// vs ~45 GB/s with `rep movsb`). Strong symbols here cleanly override compiler_builtins's
// weak symbols across the entire kernel (smoltcp, ext4, nvme, mm, tmpfs, pipe).
global_asm!(r#"
.text
.balign 16
.global memcpy
memcpy:
    mov %rdi, %rax
    mov %rdx, %rcx
    rep movsb
    ret

.balign 16
.global memset
memset:
    mov %rdi, %r8
    mov %sil, %al
    mov %rdx, %rcx
    rep stosb
    mov %r8, %rax
    ret

.balign 16
.global memmove
memmove:
    mov %rdi, %rax
    mov %rdx, %rcx
    cmp %rsi, %rdi
    jbe 1f
    mov %rdi, %r8
    sub %rsi, %r8
    cmp %rdx, %r8
    jae 1f
    lea -1(%rsi, %rdx), %rsi
    lea -1(%rdi, %rdx), %rdi
    std
    rep movsb
    cld
    ret
1:
    rep movsb
    ret
"#, options(att_syntax));

#[inline(always)]
pub unsafe fn outb(port: u16, v: u8) { unsafe { asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack, preserves_flags)) } }
#[inline(always)]
pub unsafe fn inb(port: u16) -> u8 { let v: u8; unsafe { asm!("in al, dx", out("al") v, in("dx") port, options(nomem, nostack, preserves_flags)) }; v }
#[inline(always)]
pub unsafe fn outw(port: u16, v: u16) { unsafe { asm!("out dx, ax", in("dx") port, in("ax") v, options(nomem, nostack, preserves_flags)) } }
#[inline(always)]
pub unsafe fn outl(port: u16, v: u32) { unsafe { asm!("out dx, eax", in("dx") port, in("eax") v, options(nomem, nostack, preserves_flags)) } }
#[inline(always)]
pub unsafe fn inl(port: u16) -> u32 { let v: u32; unsafe { asm!("in eax, dx", out("eax") v, in("dx") port, options(nomem, nostack, preserves_flags)) }; v }

#[inline(always)]
pub unsafe fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)) };
    ((hi as u64) << 32) | lo as u64
}
#[inline(always)]
pub unsafe fn wrmsr(msr: u32, v: u64) {
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nostack, preserves_flags)) }
}
#[inline(always)]
pub fn rdtsc() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)) };
    ((hi as u64) << 32) | lo as u64
}
#[inline(always)]
pub fn cpuid(leaf: u32, sub: u32) -> (u32, u32, u32, u32) {
    let r = core::arch::x86_64::__cpuid_count(leaf, sub);
    (r.eax, r.ebx, r.ecx, r.edx)
}
#[inline(always)]
pub fn read_cr2() -> u64 { let v; unsafe { asm!("mov {}, cr2", out(reg) v, options(nomem, nostack, preserves_flags)) }; v }
#[inline(always)]
pub fn read_cr3() -> u64 { let v; unsafe { asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags)) }; v }
#[inline(always)]
pub unsafe fn write_cr3(v: u64) { unsafe { asm!("mov cr3, {}", in(reg) v, options(nostack, preserves_flags)) } }
#[inline(always)]
pub fn read_cr4() -> u64 { let v; unsafe { asm!("mov {}, cr4", out(reg) v, options(nomem, nostack, preserves_flags)) }; v }
#[inline(always)]
pub unsafe fn write_cr4(v: u64) { unsafe { asm!("mov cr4, {}", in(reg) v, options(nostack, preserves_flags)) } }
#[inline(always)]
pub fn read_cr0() -> u64 { let v; unsafe { asm!("mov {}, cr0", out(reg) v, options(nomem, nostack, preserves_flags)) }; v }
#[inline(always)]
pub unsafe fn write_cr0(v: u64) { unsafe { asm!("mov cr0, {}", in(reg) v, options(nostack, preserves_flags)) } }
#[inline(always)]
pub unsafe fn invlpg(addr: u64) { unsafe { asm!("invlpg [{}]", in(reg) addr, options(nostack, preserves_flags)) } }
#[inline(always)]
pub fn sfence() { unsafe { asm!("sfence", options(nostack, preserves_flags)) } }

#[inline(always)]
pub fn irq_save() -> bool {
    let f: u64;
    unsafe { asm!("pushfq; pop {}; cli", out(reg) f, options(nomem, preserves_flags)) };
    f & (1 << 9) != 0
}
#[inline(always)]
pub fn irq_enabled() -> bool { let f: u64; unsafe { asm!("pushfq; pop {}", out(reg) f, options(nomem, preserves_flags)) }; f & (1 << 9) != 0 }
#[inline(always)]
pub fn irq_restore(was: bool) { if was { unsafe { asm!("sti", options(nomem, nostack)) } } }
#[inline(always)]
pub fn irq_enable() { unsafe { asm!("sti", options(nomem, nostack)) } }
#[inline(always)]
pub fn irq_disable() { unsafe { asm!("cli", options(nomem, nostack)) } }
#[inline(always)]
pub fn irqs_enabled() -> bool {
    let f: u64;
    unsafe { asm!("pushfq; pop {}", out(reg) f, options(nomem, preserves_flags)) };
    f & (1 << 9) != 0
}
#[inline(always)]
pub fn halt() { unsafe { asm!("hlt", options(nomem, nostack)) } }
#[inline(always)]
pub fn pause() { core::hint::spin_loop() }

pub const MSR_EFER: u32 = 0xC000_0080;
pub const MSR_STAR: u32 = 0xC000_0081;
pub const MSR_LSTAR: u32 = 0xC000_0082;
pub const MSR_SFMASK: u32 = 0xC000_0084;
pub const MSR_FS_BASE: u32 = 0xC000_0100;
pub const MSR_GS_BASE: u32 = 0xC000_0101;
pub const MSR_KERNEL_GS_BASE: u32 = 0xC000_0102;
pub const MSR_TSC_AUX: u32 = 0xC000_0103;
pub const MSR_TSC_DEADLINE: u32 = 0x6E0;
pub const MSR_APIC_BASE: u32 = 0x1B;
pub const MSR_TSC_ADJUST: u32 = 0x3B;
pub const MSR_PAT: u32 = 0x277;
