//! User memory access with exception fixups. All copies go through one
//! `rep movsb` (FSRM on Raptor Lake makes it the fastest copy for every size);
//! a fault on it is resolved by the page-fault handler or turned into EFAULT.
use alloc::vec::Vec;
use core::arch::global_asm;
use crate::errno::*;
use super::USER_END;

global_asm!(r#"
.text
.global uaccess_copy
uaccess_copy:
    mov %rdx, %rcx
    stac
.global uaccess_insn
uaccess_insn:
    rep movsb
    clac
    xor %eax, %eax
    ret
.global uaccess_fixup
uaccess_fixup:
    clac
    mov %rcx, %rax
    ret

/* no-fault user copy: (dst, src, n) -> 0 ok / nonzero fault without invoking Mm::fault */
.global uaccess_copy_nofault
uaccess_copy_nofault:
    mov %rdx, %rcx
    stac
.global uaccess_nofault_insn
uaccess_nofault_insn:
    rep movsb
    clac
    xor %eax, %eax
    ret
.global uaccess_nofault_fixup
uaccess_nofault_fixup:
    clac
    mov $1, %eax
    ret

/* no-fault scatter-to-user copy: (dst, runs_ptr, count) -> 0 ok / 1 fault (ONE stac/clac!) */
.global uaccess_copy_runs_nofault
uaccess_copy_runs_nofault:
    test %rdx, %rdx
    jz 2f
    mov %rsi, %r8
    mov %rdx, %r9
    stac
1:  mov (%r8), %rsi
    mov 8(%r8), %rcx
.global uaccess_runs_nofault_insn
uaccess_runs_nofault_insn:
    rep movsb
    add $16, %r8
    dec %r9
    jnz 1b
    clac
2:  xor %eax, %eax
    ret
.global uaccess_runs_nofault_fixup
uaccess_runs_nofault_fixup:
    clac
    mov $1, %eax
    ret

/* zero user memory: (dst, len) -> 0 ok / nonzero fault */
.global uaccess_clear
uaccess_clear:
    xor %eax, %eax
    stac
.global uaccess_clear_s
uaccess_clear_s:
    cmp $1, %rsi
    jne 1f
    movb $0, (%rdi)
    clac
    ret
1:  mov %rsi, %rcx
    rep stosb
.global uaccess_clear_e
uaccess_clear_e:
    clac
    ret
.global uaccess_clear_fixup
uaccess_clear_fixup:
    clac
    mov $1, %eax
    ret

/* u32 compare-exchange on user memory: (ptr, expected, new) -> old in eax, rdx=0 ok / 1 fault */
.global uaccess_cmpxchg32
uaccess_cmpxchg32:
    mov %esi, %eax
    xor %ecx, %ecx
    stac
.global uaccess_cmpxchg_insn
uaccess_cmpxchg_insn:
    lock cmpxchg %edx, (%rdi)
    clac
    mov %rcx, %rdx
    ret
.global uaccess_cmpxchg_fixup
uaccess_cmpxchg_fixup:
    clac
    mov $1, %edx
    ret
"#, options(att_syntax));

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CopyRun {
    pub src: *const u8,
    pub len: usize,
}

unsafe extern "C" {
    fn uaccess_copy(dst: *mut u8, src: *const u8, n: usize) -> usize;
    fn uaccess_copy_nofault(dst: *mut u8, src: *const u8, n: usize) -> usize;
    fn uaccess_copy_runs_nofault(dst: *mut u8, runs: *const CopyRun, count: usize) -> usize;
    fn uaccess_clear(dst: *mut u8, n: usize) -> usize;
    fn uaccess_cmpxchg32(p: *mut u32, expected: u32, new: u32) -> u128;
    static uaccess_insn: u8;
    static uaccess_fixup: u8;
    static uaccess_nofault_insn: u8;
    static uaccess_nofault_fixup: u8;
    static uaccess_runs_nofault_insn: u8;
    static uaccess_runs_nofault_fixup: u8;
    static uaccess_clear_s: u8;
    static uaccess_clear_e: u8;
    static uaccess_clear_fixup: u8;
    static uaccess_cmpxchg_insn: u8;
    static uaccess_cmpxchg_fixup: u8;
}

/// If a kernel-mode fault happened inside a nofault user-copy instruction,
/// return its fixup immediately (never invoke `Mm::fault` while caller holds locks).
#[inline]
pub fn fixup_nofault(rip: u64) -> Option<u64> {
    unsafe {
        if rip == &uaccess_nofault_insn as *const u8 as u64 {
            return Some(&uaccess_nofault_fixup as *const u8 as u64);
        }
        if rip == &uaccess_runs_nofault_insn as *const u8 as u64 {
            return Some(&uaccess_runs_nofault_fixup as *const u8 as u64);
        }
    }
    None
}

/// If a kernel-mode fault happened inside a user-copy instruction, return the fixup address.
pub fn fixup_for(rip: u64) -> Option<u64> {
    unsafe {
        if rip == &uaccess_insn as *const u8 as u64 { return Some(&uaccess_fixup as *const u8 as u64) }
        if rip >= &uaccess_clear_s as *const u8 as u64 && rip < &uaccess_clear_e as *const u8 as u64 {
            return Some(&uaccess_clear_fixup as *const u8 as u64);
        }
        if rip == &uaccess_cmpxchg_insn as *const u8 as u64 { return Some(&uaccess_cmpxchg_fixup as *const u8 as u64) }
    }
    None
}

#[inline(always)]
pub fn check(addr: u64, len: usize) -> KResult<()> {
    let end = addr.wrapping_add(len as u64);
    if (end < addr) | (end > USER_END) { return Err(EFAULT) }
    Ok(())
}

/// Copy `src` into user address `dst` without invoking demand-paging on fault
/// (caller must have already validated `check(dst, src.len())`).
#[inline(always)]
pub fn copy_to_user_nofault(dst: u64, src: &[u8]) -> bool {
    if src.is_empty() { return true }
    unsafe { uaccess_copy_nofault(dst as *mut u8, src.as_ptr(), src.len()) == 0 }
}

/// Copy `runs` (total `total` bytes) into user address `dst` under a single
/// `stac`/`clac` pair without invoking demand-paging on fault.
#[inline(always)]
pub fn copy_runs_to_user_nofault(dst: u64, runs: &[CopyRun], total: usize) -> bool {
    if total == 0 || runs.is_empty() { return true }
    if check(dst, total).is_err() { return false }
    unsafe { uaccess_copy_runs_nofault(dst as *mut u8, runs.as_ptr(), runs.len()) == 0 }
}

/// Copy from user address `src` into `dst` without invoking demand-paging on fault
/// (caller must have already validated `check(src, dst.len())`).
#[inline(always)]
pub fn copy_from_user_nofault(dst: &mut [u8], src: u64) -> bool {
    if dst.is_empty() { return true }
    unsafe { uaccess_copy_nofault(dst.as_mut_ptr(), src as *const u8, dst.len()) == 0 }
}

pub fn copy_from_user(dst: &mut [u8], src: u64) -> KResult<()> {
    crate::sync::might_fault("copy_from_user");
    check(src, dst.len())?;
    if dst.is_empty() { return Ok(()) }
    if unsafe { uaccess_copy(dst.as_mut_ptr(), src as *const u8, dst.len()) } != 0 { return Err(EFAULT) }
    Ok(())
}
pub fn copy_to_user(dst: u64, src: &[u8]) -> KResult<()> {
    crate::sync::might_fault("copy_to_user");
    check(dst, src.len())?;
    if src.is_empty() { return Ok(()) }
    if unsafe { uaccess_copy(dst as *mut u8, src.as_ptr(), src.len()) } != 0 { return Err(EFAULT) }
    Ok(())
}
/// Copy up to `dst.len()` bytes from user memory, returning how many bytes were
/// copied before a page fault (or `Err(EFAULT)` if 0 bytes could be copied).
pub fn copy_from_user_partial(dst: &mut [u8], src: u64) -> KResult<usize> {
    crate::sync::might_fault("copy_from_user_partial");
    check(src, dst.len())?;
    if dst.is_empty() { return Ok(0) }
    let rem = unsafe { uaccess_copy(dst.as_mut_ptr(), src as *const u8, dst.len()) };
    let copied = dst.len() - rem;
    if copied == 0 { Err(EFAULT) } else { Ok(copied) }
}
/// Copy up to `src.len()` bytes into user memory, returning how many bytes were
/// copied before a page fault (or `Err(EFAULT)` if 0 bytes could be copied).
pub fn copy_to_user_partial(dst: u64, src: &[u8]) -> KResult<usize> {
    crate::sync::might_fault("copy_to_user_partial");
    check(dst, src.len())?;
    if src.is_empty() { return Ok(0) }
    let rem = unsafe { uaccess_copy(dst as *mut u8, src.as_ptr(), src.len()) };
    let copied = src.len() - rem;
    if copied == 0 { Err(EFAULT) } else { Ok(copied) }
}
/// Zero user memory (caller already validated `check(dst, len)`).
#[inline(always)]
pub fn clear_user_checked(dst: u64, len: usize) -> KResult<()> {
    crate::sync::might_fault("clear_user");
    if len == 0 { return Ok(()) }
    if unsafe { uaccess_clear(dst as *mut u8, len) } != 0 { return Err(EFAULT) }
    Ok(())
}
/// Zero user memory.
#[inline]
pub fn clear_user(dst: u64, len: usize) -> KResult<()> {
    check(dst, len)?;
    clear_user_checked(dst, len)
}

pub fn read<T: Copy>(addr: u64) -> KResult<T> {
    let mut v = core::mem::MaybeUninit::<T>::uninit();
    let b = unsafe { core::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, core::mem::size_of::<T>()) };
    copy_from_user(b, addr)?;
    Ok(unsafe { v.assume_init() })
}
pub fn write<T: Copy>(addr: u64, v: &T) -> KResult<()> {
    let b = unsafe { core::slice::from_raw_parts(v as *const T as *const u8, core::mem::size_of::<T>()) };
    copy_to_user(addr, b)
}
pub fn cmpxchg32(addr: u64, expected: u32, new: u32) -> KResult<u32> {
    crate::sync::might_fault("cmpxchg32");
    check(addr, 4)?;
    if addr & 3 != 0 { return Err(EINVAL) }
    let r = unsafe { uaccess_cmpxchg32(addr as *mut u32, expected, new) };
    if (r >> 64) as u64 != 0 { return Err(EFAULT) }
    Ok(r as u32)
}

/// Read a NUL-terminated string into a caller-owned uninitialized stack buffer
/// when <= 256 bytes, avoiding both heap allocation and stack copies.
pub fn read_cstr_into<'a>(addr: u64, max: usize, storage: &'a mut core::mem::MaybeUninit<[u8; 256]>) -> KResult<alloc::borrow::Cow<'a, [u8]>> {
    let buf: &'a mut [u8; 256] = unsafe { &mut *storage.as_mut_ptr() };
    let to_page = 4096 - (addr & 4095) as usize;
    let first = to_page.min(64);
    copy_from_user(&mut buf[..first], addr)?;
    if let Some(z) = buf[..first].iter().position(|&b| b == 0) {
        return Ok(alloc::borrow::Cow::Borrowed(&buf[..z]));
    }
    if first < to_page && first < buf.len() {
        let more = to_page.min(buf.len()) - first;
        copy_from_user(&mut buf[first..first + more], addr + first as u64)?;
        if let Some(z) = buf[first..first + more].iter().position(|&b| b == 0) {
            return Ok(alloc::borrow::Cow::Borrowed(&buf[..first + z]));
        }
        let n = first + more;
        return read_cstr_rest(addr + n as u64, &buf[..n], max).map(alloc::borrow::Cow::Owned);
    }
    read_cstr_rest(addr + first as u64, &buf[..first], max).map(alloc::borrow::Cow::Owned)
}

fn read_cstr_rest(mut a: u64, prefix: &[u8], max: usize) -> KResult<Vec<u8>> {
    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(prefix);
    let mut buf = [0u8; 256];
    loop {
        let to_page = 4096 - (a & 4095) as usize;
        let n = to_page.min(buf.len());
        copy_from_user(&mut buf[..n], a)?;
        if let Some(z) = buf[..n].iter().position(|&b| b == 0) {
            out.extend_from_slice(&buf[..z]);
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > max { return Err(ENAMETOOLONG) }
        a += n as u64;
    }
}

/// Read a NUL-terminated string (without the NUL), at most `max` bytes.
pub fn read_cstr(addr: u64, max: usize) -> KResult<Vec<u8>> {
    let mut storage = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    Ok(read_cstr_into(addr, max, &mut storage)?.into_owned())
}

/// Read a NULL-terminated array of string pointers (argv/envp).
pub fn read_strv(addr: u64) -> KResult<Vec<Vec<u8>>> {
    let mut v = Vec::new();
    if addr == 0 { return Ok(v) }
    let mut total = 0;
    for i in 0.. {
        let p: u64 = read(addr + i * 8)?;
        if p == 0 { break }
        let s = read_cstr(p, 128 * 1024).map_err(|e| if e == ENAMETOOLONG { E2BIG } else { e })?;
        total += s.len() + 1;
        if total > 2 * 1024 * 1024 { return Err(E2BIG) }
        v.push(s);
    }
    Ok(v)
}
