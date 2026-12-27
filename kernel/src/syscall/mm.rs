//! Memory syscalls.
use crate::errno::*;
use crate::fs::{Inode, S_IFMT, S_IFREG, S_IFCHR};
use crate::mm::{paging, uaccess, vm::*};
use crate::task::current;
use super::R;

pub fn sys_mmap(addr: u64, len: u64, prot: u32, flags: u32, fd: i32, off: u64) -> R {
    let _p = crate::prof::span(crate::prof::P::Mmap);
    if len == 0 || off & 4095 != 0 { return Err(EINVAL) }
    if len > 1 << 47 { return Err(ENOMEM) }
    let kind = flags & 3;
    if kind == 0 { return Err(EINVAL) }
    let mm = current().mm();
    let mut fl = flags & !VM_NOWRITE;
    let off = if flags & MAP_ANONYMOUS != 0 { 0 } else { off };
    if kind == 3 { fl = (fl & !3) | MAP_SHARED; }
    let file = if flags & MAP_ANONYMOUS != 0 {
        if fl & MAP_SHARED != 0 {
            let tf = crate::fs::tmpfs::TmpFile::new(0o600);
            let _ = tf.truncate((len + 4095) & !4095);
            Some(tf as alloc::sync::Arc<dyn crate::fs::Inode>)
        } else { None }
    } else {
        let f = super::fs::file(fd)?;
        let m = f.inode.mode() & S_IFMT;
        if m == S_IFREG && off > i64::MAX as u64 - ((len + 4095) & !4095) { return Err(EOVERFLOW) }
        let is_mmio = m == S_IFCHR && f.inode.mmio_page(0).is_some();
        let own = if m == S_IFCHR && !is_mmio { f.inode.mmap_object(off, len, prot) } else { None };
        let chr = if own.is_some() { Ok(()) } else if m == S_IFCHR && !is_mmio { f.inode.get_page(0).map(crate::mm::frame::put) } else { Ok(()) };
        if let Some(obj) = own {
            // a driver's own mapping object (ALSA PCM data); dropped again on any error
            if !f.readable() { return Err(EACCES) }
            if fl & MAP_SHARED != 0 && !f.writable() {
                if prot & PROT_WRITE != 0 { return Err(EACCES) }
                fl |= VM_NOWRITE;
            }
            Some(obj?)
        } else if chr == Err(ENODEV) {
            None // /dev/zero and friends: anonymous
        } else {
            chr?; // a driver refusing this mapping (nvidia without an mmap context)
            if m != S_IFREG && m != S_IFCHR { return Err(ENODEV) }
            if !f.readable() { return Err(EACCES) }
            if fl & MAP_SHARED != 0 && !f.writable() {
                if prot & PROT_WRITE != 0 { return Err(EACCES) }
                fl |= VM_NOWRITE; // or mprotect() could add the write access the open refused
            }
            Some(f.inode.clone())
        }
    };
    let r = mm.mmap(addr, len, prot, fl, file, off, VmaName::None)?;
    Ok(r as i64)
}

pub fn sys_munmap(addr: u64, len: u64) -> R {
    let _p = crate::prof::span(crate::prof::P::Munmap);
    current().mm_ref().munmap(addr, len)?;
    Ok(0)
}
pub fn sys_mprotect(addr: u64, len: u64, prot: u32) -> R {
    if prot & !7 != 0 { return Err(EINVAL) }
    current().mm_ref().mprotect(addr, len, prot)?;
    Ok(0)
}
pub fn sys_brk(addr: u64) -> R { Ok(current().mm_ref().brk(addr) as i64) }

pub fn sys_msync(addr: u64, len: u64, flags: u32) -> R {
    if addr & 4095 != 0 || flags & !7 != 0 || (flags & 5) == 5 { return Err(EINVAL) }
    current().mm_ref().msync(addr, len)?;
    Ok(0)
}

pub fn sys_madvise(addr: u64, len: u64, advice: u32) -> R {
    if addr & 4095 != 0 { return Err(EINVAL) }
    if !matches!(advice, 0..=25 | 100..=103) { return Err(EINVAL) }
    let len = len.checked_add(4095).ok_or(EINVAL)? & !4095;
    let end = addr.checked_add(len).ok_or(EINVAL)?;
    if len != 0 && end > crate::mm::USER_END { return Err(ENOMEM) }
    match advice {
        // MADV_DONTNEED on private anonymous memory: drop pages so they read back as zero
        4 => current().mm_ref().dontneed(addr, len),
        // MADV_HUGEPAGE / MADV_NOHUGEPAGE: control 2 MiB THP promotion per VMA
        14 => current().mm_ref().set_nohuge(addr, len, false),
        15 => current().mm_ref().set_nohuge(addr, len, true),
        _ => {}
    }
    Ok(0)
}

pub fn sys_mincore(addr: u64, len: u64, vec: u64) -> R {
    if addr & 4095 != 0 { return Err(EINVAL) }
    if addr >= crate::mm::USER_END || len > crate::mm::USER_END - addr { return Err(ENOMEM) }
    let n = len.div_ceil(4096);
    uaccess::check(vec, n as usize)?;
    let mm = current().mm();
    let mut out = [0u8; 256];
    for first in (0..n).step_by(out.len()) {
        let count = (n - first).min(out.len() as u64);
        out.fill(0);
        {
            let inner = mm.inner.write();
            for i in 0..count {
                let a = addr + (first + i) * 4096;
                if mm.find(&inner, a).is_none() { return Err(ENOMEM) }
                if let Some(pte) = paging::walk(mm.pml4, a, false) { if *pte & paging::P != 0 { out[i as usize] = 1; } }
            }
        }
        uaccess::copy_to_user(vec + first, &out[..count as usize])?;
    }
    Ok(0)
}

const MREMAP_MAYMOVE: u32 = 1;
const MREMAP_FIXED: u32 = 2;

pub fn sys_mremap(old: u64, old_len: u64, new_len: u64, flags: u32, new_addr: u64) -> R {
    if old & 4095 != 0 || new_len == 0 || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | 4) != 0 { return Err(EINVAL) }
    if old >= crate::mm::USER_END { return Err(EFAULT) }
    if old_len > crate::mm::USER_END - old || new_len > crate::mm::USER_END { return Err(EINVAL) }
    let old_len = (old_len + 4095) & !4095;
    let new_len = (new_len + 4095) & !4095;
    let mm = current().mm();
    if flags & MREMAP_FIXED != 0 { return Err(EINVAL) }
    let _ = new_addr;
    if new_len <= old_len {
        if new_len < old_len { mm.munmap(old + new_len, old_len - new_len)?; }
        return Ok(old as i64);
    }
    let vma = { let inner = mm.inner.read(); mm.find(&inner, old).ok_or(EFAULT)? };
    if old + old_len > vma.end { return Err(EFAULT) }
    // grow in place?
    {
        let mut inner = mm.inner.write();
        let free = inner.vmas.range(old + old_len..old + new_len).next().is_none() && old + new_len <= crate::mm::USER_END;
        if free && vma.end == old + old_len {
            inner.vmas.get_mut(&vma.start).ok_or(EFAULT)?.end = old + new_len;
            return Ok(old as i64);
        }
    }
    if flags & MREMAP_MAYMOVE == 0 { return Err(ENOMEM) }
    // move: new mapping, transplant PTEs, drop old range
    let pgoff_bytes = (vma.pgoff + (old - vma.start) / 4096) * 4096;
    let na = mm.mmap(0, new_len, vma.prot, vma.flags | MAP_PRIVATE * 0, vma.file.clone(), pgoff_bytes, vma.name)?;
    {
        let _inner = mm.inner.write();
        for i in 0..old_len / 4096 {
            let src = old + i * 4096;
            if let Some(pte) = paging::walk(mm.pml4, src, false) {
                let e = *pte;
                if e != 0 {
                    *pte = 0;
                    let d = paging::walk(mm.pml4, na + i * 4096, true).ok_or(ENOMEM)?;
                    *d = e;
                }
            }
        }
    }
    flush_all();
    mm.shootdown_others(old, old + old_len);
    mm.munmap(old, old_len)?;
    Ok(na as i64)
}
