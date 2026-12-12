//! Self-hosted `kexec`: load a new Ferrite PVH ELF64 (and optional initramfs)
//! via Linux-compatible `kexec_file_load(2)` (syscall 320) and jump straight
//! into it via `reboot(LINUX_REBOOT_CMD_KEXEC)` without touching the UEFI ESP
//! or going through firmware POST, preserving the GOP `efifb` framebuffer.
use alloc::vec;
use alloc::vec::Vec;
use core::arch::global_asm;
use crate::bootinfo;
use crate::errno::*;
use crate::fs::IoBuf;
use crate::mm::{frame, p2v, paging, uaccess};
use crate::sync::SpinLock;
use crate::task;

const PT_LOAD: u32 = 1;
const PT_NOTE: u32 = 4;
const XEN_ELFNOTE_PHYS32_ENTRY: u32 = 18;

const KEXEC_FILE_UNLOAD: u64 = 0x1;
const KEXEC_FILE_NO_INITRAMFS: u64 = 0x4;

const MAX_INITRD_BYTES: usize = 64 * 1024 * 1024;
const LOW_LIMIT_PFN: usize = 1 << 20; // 4 GiB

#[repr(C)]
#[derive(Clone, Copy)]
struct CopyOp {
    dst: u32,
    src: u32,
    len: u32,
    is_zero: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KexecParams {
    entry: u32,
    start_info: u32,
    ops_pa: u32,
    ops_cnt: u32,
}

#[repr(C)]
struct PvhStartInfo {
    magic: u32,
    version: u32,
    flags: u32,
    nr_modules: u32,
    modlist_paddr: u64,
    cmdline_paddr: u64,
    rsdp_paddr: u64,
    memmap_paddr: u64,
    memmap_entries: u32,
    rsvd: u32,
}

#[repr(C)]
struct PvhModEntry {
    paddr: u64,
    size: u64,
    cmdline: u64,
    rsvd: u64,
}

struct AllocRun {
    pfn: usize,
    order: usize,
}

struct StagedImage {
    tramp_pa: u64,
    params_pa: u64,
    id_pml4_pa: u64,
    runs: Vec<AllocRun>,
}

impl Drop for StagedImage {
    fn drop(&mut self) {
        for r in &self.runs {
            frame::free_pages(r.pfn, r.order);
        }
    }
}

static STAGED: SpinLock<Option<StagedImage>> = SpinLock::new(None);

global_asm!(
    r#"
.section .text
.balign 16
.global ferrite_kexec_tramp_start
ferrite_kexec_tramp_start:
.code64
    /* In: rdi = tramp_pa (< 4 GiB, identity-mapped), rsi = params_pa (< 4 GiB). */
    cli
    cld

    /* Clear CR4.PCIDE (bit 17) now that CR3[11:0] == 0 so CR0.PG can be cleared. */
    mov %cr4, %rax
    and $~(1 << 17), %rax
    mov %rax, %cr4

    /* Load flat GDT inside this trampoline page. */
    lea (kexec_gdt - ferrite_kexec_tramp_start)(%rdi), %rax
    mov %rax, (kexec_gdtr + 2 - ferrite_kexec_tramp_start)(%rdi)
    lgdt (kexec_gdtr - ferrite_kexec_tramp_start)(%rdi)

    /* Stack at the top of this page (< 4 GiB). */
    lea 4096(%rdi), %rsp

    /* Park params_pa in ebp across the 64 -> 32 mode switch. */
    mov %esi, %ebp

    /* Far return into 32-bit compatibility segment (selector 0x10). */
    lea (kexec_compat - ferrite_kexec_tramp_start)(%rdi), %rax
    pushq $0x10
    push %rax
    lretq

.code32
kexec_compat:
    mov $0x18, %eax
    mov %eax, %ds
    mov %eax, %es
    mov %eax, %fs
    mov %eax, %gs
    mov %eax, %ss

    /* Disable paging (CR0.PG = 0); drops EFER.LMA to 0. */
    mov %cr0, %eax
    and $0x7fffffff, %eax
    mov %eax, %cr0

    /* Clear EFER.LME -> plain 32-bit flat protected mode (paddr == vaddr). */
    mov $0xc0000080, %ecx
    rdmsr
    and $~(1 << 8), %eax
    wrmsr

    /* Execute CopyOp list: [ebp+8] = ops_pa, [ebp+12] = ops_cnt. */
    mov 8(%ebp), %ebx
    mov 12(%ebp), %edx
    test %edx, %edx
    jz 3f
0:
    mov 0(%ebx), %edi
    mov 8(%ebx), %ecx
    cmpl $0, 12(%ebx)
    jne 1f
    mov 4(%ebx), %esi
    rep movsb
    jmp 2f
1:
    xor %eax, %eax
    rep stosb
2:
    add $16, %ebx
    dec %edx
    jnz 0b
3:
    /* PVH ABI entry state: CR4 = 0, CR0 = PE|ET, EBX = start_info, jump to entry. */
    mov 0(%ebp), %eax
    mov 4(%ebp), %ebx
    xor %ecx, %ecx
    mov %ecx, %cr4
    mov $0x11, %edx
    mov %edx, %cr0
    xor %edx, %edx
    xor %esi, %esi
    xor %edi, %edi
    xor %ebp, %ebp
    jmp *%eax

.balign 16
kexec_gdt:
    .quad 0
    .quad 0x00af9a000000ffff
    .quad 0x00cf9a000000ffff
    .quad 0x00cf92000000ffff
kexec_gdtr:
    .word kexec_gdtr - kexec_gdt - 1
    .quad 0
.global ferrite_kexec_tramp_end
ferrite_kexec_tramp_end:
.code64
"#,
    options(att_syntax)
);

unsafe extern "C" {
    static ferrite_kexec_tramp_start: u8;
    static ferrite_kexec_tramp_end: u8;
}

#[inline] fn rd16(d: &[u8], o: usize) -> u16 { u16::from_le_bytes([d[o], d[o + 1]]) }
#[inline] fn rd32(d: &[u8], o: usize) -> u32 { u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]) }
#[inline] fn rd64(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3], d[o + 4], d[o + 5], d[o + 6], d[o + 7]])
}

struct ElfSegment {
    paddr: u64,
    offset: u64,
    filesz: u64,
    memsz: u64,
}

fn read_fd_exact(f: &crate::fs::File, off: u64, dst: &mut [u8]) -> KResult<()> {
    let mut done = 0usize;
    while done < dst.len() {
        let mut buf = IoBuf::K(&mut dst[done..]);
        let n = f.inode.read_at(off + done as u64, &mut buf, Some(f))?;
        if n == 0 { return Err(ENOEXEC) }
        done += n;
    }
    Ok(())
}

fn parse_pvh_elf_fd(f: &crate::fs::File) -> KResult<(u32, Vec<ElfSegment>)> {
    let fsize = f.inode.stat().size;
    if fsize < 64 { return Err(ENOEXEC) }
    let mut ehdr = [0u8; 64];
    read_fd_exact(f, 0, &mut ehdr)?;
    if &ehdr[..4] != b"\x7fELF" || ehdr[4] != 2 || ehdr[5] != 1 || rd16(&ehdr, 18) != 0x3e {
        return Err(ENOEXEC);
    }
    let phoff = rd64(&ehdr, 32);
    let phentsize = rd16(&ehdr, 54) as usize;
    let phnum = rd16(&ehdr, 56) as usize;
    if phentsize < 56 || phnum == 0 || phnum > 128 { return Err(ENOEXEC) }
    let phtab_len = phentsize.checked_mul(phnum).ok_or(ENOEXEC)?;
    if phoff.checked_add(phtab_len as u64).is_none_or(|e| e > fsize) {
        return Err(ENOEXEC);
    }
    let mut phbuf = vec![0u8; phtab_len];
    read_fd_exact(f, phoff, &mut phbuf)?;

    let mut loads = Vec::new();
    let mut entry: Option<u32> = None;

    for i in 0..phnum {
        let o = i * phentsize;
        let p_type = rd32(&phbuf, o);
        let offset = rd64(&phbuf, o + 8);
        let paddr = rd64(&phbuf, o + 24);
        let filesz = rd64(&phbuf, o + 32);
        let memsz = rd64(&phbuf, o + 40);
        if filesz > memsz || offset.checked_add(filesz).is_none_or(|e| e > fsize) {
            return Err(ENOEXEC);
        }
        if p_type == PT_LOAD && memsz > 0 {
            if paddr.checked_add(memsz).is_none_or(|e| e >= (1u64 << 32)) {
                return Err(ENOEXEC);
            }
            loads.push(ElfSegment { paddr, offset, filesz, memsz });
        } else if p_type == PT_NOTE && filesz > 0 && filesz <= 65536 {
            let mut notes = vec![0u8; filesz as usize];
            read_fd_exact(f, offset, &mut notes)?;
            let mut no = 0usize;
            while no + 12 <= notes.len() {
                let namesz = rd32(&notes, no) as usize;
                let descsz = rd32(&notes, no + 4) as usize;
                let typ = rd32(&notes, no + 8);
                let name_o = no + 12;
                let desc_o = name_o + namesz.next_multiple_of(4);
                let next = desc_o + descsz.next_multiple_of(4);
                if next > notes.len() { break }
                if typ == XEN_ELFNOTE_PHYS32_ENTRY && &notes[name_o..name_o + namesz] == b"Xen\0" {
                    let e = match descsz {
                        4 => rd32(&notes, desc_o) as u64,
                        8 => rd64(&notes, desc_o),
                        _ => return Err(ENOEXEC),
                    };
                    entry = Some(u32::try_from(e).map_err(|_| ENOEXEC)?);
                }
                no = next;
            }
        }
    }

    if loads.is_empty() { return Err(ENOEXEC) }
    let entry = entry.ok_or(ENOEXEC)?;
    Ok((entry, loads))
}

fn read_fd_all(fd: i32, max_len: usize) -> KResult<Vec<u8>> {
    let f = task::current().fdt().lock().get(fd)?;
    let size = f.inode.stat().size as usize;
    if size > max_len { return Err(ENOMEM) }
    let mut out = vec![0u8; size];
    let mut off = 0usize;
    while off < size {
        let mut buf = IoBuf::K(&mut out[off..]);
        let n = f.inode.read_at(off as u64, &mut buf, Some(&f))?;
        if n == 0 { break }
        off += n;
    }
    out.truncate(off);
    Ok(out)
}

fn alloc_low(runs: &mut Vec<AllocRun>, order: usize, min_pfn: usize) -> KResult<u64> {
    let pfn = frame::alloc_pages_in_range(order, min_pfn, LOW_LIMIT_PFN).ok_or(ENOMEM)?;
    frame::zero_pages(pfn, 1 << order);
    runs.push(AllocRun { pfn, order });
    Ok((pfn as u64) << 12)
}

/// Linux `kexec_file_load(2)` (syscall 320):
/// `(kernel_fd, initrd_fd, cmdline_len, cmdline_ptr, flags)`
pub fn sys_kexec_file_load(
    kernel_fd: i32,
    initrd_fd: i32,
    cmdline_len: usize,
    cmdline_ptr: u64,
    flags: u64,
) -> KResult<i64> {
    if task::current().proc.euid() != 0 { return Err(EPERM) }
    if (flags & KEXEC_FILE_UNLOAD) != 0 {
        *STAGED.lock() = None;
        return Ok(0);
    }

    let raw_mm = bootinfo::raw_memmap();
    if raw_mm.is_empty() { return Err(EINVAL) }

    // Command line: explicit user string, or inherit current boot cmdline (preserving efifb=, nvme.rw=, root=)
    let cmdline: Vec<u8> = if cmdline_len > 0 && cmdline_ptr != 0 {
        if cmdline_len > 4096 { return Err(EINVAL) }
        let mut c = vec![0u8; cmdline_len];
        uaccess::copy_from_user(&mut c, cmdline_ptr)?;
        while c.last() == Some(&0) { c.pop(); }
        c
    } else {
        crate::cmdline().as_bytes().to_vec()
    };
    if cmdline.len() > 4095 { return Err(EINVAL) }

    // Parse ELF headers & PVH entry directly from kernel_fd (avoids loading DWARF sections)
    let kfile = task::current().fdt().lock().get(kernel_fd)?;
    let (entry, loads) = parse_pvh_elf_fd(&kfile)?;

    // Optional initrd (skipped if KEXEC_FILE_NO_INITRAMFS or initrd_fd < 0)
    let initrd = if (flags & KEXEC_FILE_NO_INITRAMFS) == 0 && initrd_fd >= 0 {
        let d = read_fd_all(initrd_fd, MAX_INITRD_BYTES)?;
        if d.is_empty() { None } else { Some(d) }
    } else {
        None
    };

    // Safe physical floor for all staging/trampoline allocations: strictly above
    // BOTH the currently executing kernel AND the target kernel's PT_LOAD range.
    let (_, old_ke) = crate::mm::kernel_phys_range();
    let new_ke = loads.iter().map(|s| s.paddr + s.memsz).max().unwrap_or(0);
    let min_pfn = (old_ke.max(new_ke).div_ceil(4096) as usize).max(0x100);

    let mut runs: Vec<AllocRun> = Vec::new();
    let stage_res: KResult<(u64, u64, u64)> = (|| {
        // 1. Copy trampoline blob into a dedicated page below 4 GiB
        let tramp_pa = alloc_low(&mut runs, 0, min_pfn)?;
        let blob = unsafe {
            let s = &raw const ferrite_kexec_tramp_start;
            let e = &raw const ferrite_kexec_tramp_end;
            core::slice::from_raw_parts(s, e.offset_from(s) as usize)
        };
        if blob.len() > 3072 { return Err(EINVAL) }
        unsafe { core::ptr::copy_nonoverlapping(blob.as_ptr(), p2v(tramp_pa) as *mut u8, blob.len()) };

        // 2. Build 2-page identity PML4 mapping 0..4 GiB (1 GiB pages) + kernel_pml4[511]
        let id_pml4_pa = alloc_low(&mut runs, 0, min_pfn)?;
        let id_pdpt_pa = alloc_low(&mut runs, 0, min_pfn)?;
        let id_pml4 = paging::table(id_pml4_pa);
        let id_pdpt = paging::table(id_pdpt_pa);
        let kpml4 = paging::table(paging::kernel_pml4());
        for i in 0..4u64 {
            id_pdpt[i as usize] = (i << 30) | 0x83; // P | W | PS (1 GiB)
        }
        id_pml4[0] = id_pdpt_pa | 0x3;
        id_pml4[511] = kpml4[511];

        // 3. Stage PT_LOAD segments page-by-page directly from kernel_fd
        let mut ops: Vec<CopyOp> = Vec::new();
        for seg in &loads {
            let mut off = 0u64;
            while off < seg.filesz {
                let take = (seg.filesz - off).min(4096) as usize;
                let src_pa = alloc_low(&mut runs, 0, min_pfn)?;
                let dst_slice = unsafe { core::slice::from_raw_parts_mut(p2v(src_pa) as *mut u8, take) };
                read_fd_exact(&kfile, seg.offset + off, dst_slice)?;
                ops.push(CopyOp {
                    dst: (seg.paddr + off) as u32,
                    src: src_pa as u32,
                    len: take as u32,
                    is_zero: 0,
                });
                off += take as u64;
            }
            if seg.memsz > seg.filesz {
                ops.push(CopyOp {
                    dst: (seg.paddr + seg.filesz) as u32,
                    src: 0,
                    len: (seg.memsz - seg.filesz) as u32,
                    is_zero: 1,
                });
            }
        }

        // 4. Stage optional initrd as one contiguous block (< 4 GiB, max 4 MiB buddy order)
        let (rd_pa, rd_len) = if let Some(rd) = initrd {
            let pages = rd.len().div_ceil(4096);
            let order = pages.next_power_of_two().trailing_zeros() as usize;
            if order >= frame::MAX_ORDER { return Err(ENOMEM) }
            let pa = alloc_low(&mut runs, order, min_pfn)?;
            unsafe { core::ptr::copy_nonoverlapping(rd.as_ptr(), p2v(pa) as *mut u8, rd.len()) };
            (pa, rd.len() as u64)
        } else {
            (0, 0)
        };

        // 5. Stage CopyOp array in contiguous low pages
        let ops_bytes = (ops.len() * core::mem::size_of::<CopyOp>()).max(1);
        let ops_order = ops_bytes.div_ceil(4096).next_power_of_two().trailing_zeros() as usize;
        if ops_order >= frame::MAX_ORDER { return Err(ENOMEM) }
        let ops_pa = alloc_low(&mut runs, ops_order, min_pfn)?;
        unsafe {
            let dst = p2v(ops_pa) as *mut CopyOp;
            for (i, op) in ops.iter().enumerate() {
                core::ptr::write(dst.add(i), *op);
            }
        }

        // 6. Build PVH start_info + modlist + cmdline + memmap + KexecParams in 4 low pages (16 KiB)
        //    +0x0000: PvhStartInfo
        //    +0x0040: PvhModEntry
        //    +0x0080: KexecParams
        //    +0x1000: cmdline (up to 4096 bytes)
        //    +0x2000: RawMemEntry[..128]
        let bi_pa = alloc_low(&mut runs, 2, min_pfn)?; // order 2 = 16 KiB
        let si_pa = bi_pa;
        let mod_pa = bi_pa + 0x40;
        let params_pa = bi_pa + 0x80;
        let cmd_pa = bi_pa + 0x1000;
        let mm_pa = bi_pa + 0x2000;

        unsafe {
            if !cmdline.is_empty() {
                core::ptr::copy_nonoverlapping(cmdline.as_ptr(), p2v(cmd_pa) as *mut u8, cmdline.len());
            }
            let mm_dst = p2v(mm_pa) as *mut bootinfo::RawMemEntry;
            for (i, e) in raw_mm.iter().enumerate() {
                core::ptr::write(mm_dst.add(i), *e);
            }
            if rd_len > 0 {
                core::ptr::write(
                    p2v(mod_pa) as *mut PvhModEntry,
                    PvhModEntry { paddr: rd_pa, size: rd_len, cmdline: 0, rsvd: 0 },
                );
            }
            core::ptr::write(
                p2v(si_pa) as *mut PvhStartInfo,
                PvhStartInfo {
                    magic: 0x336e_c578,
                    version: 1,
                    flags: 0,
                    nr_modules: if rd_len > 0 { 1 } else { 0 },
                    modlist_paddr: if rd_len > 0 { mod_pa } else { 0 },
                    cmdline_paddr: cmd_pa,
                    rsdp_paddr: bootinfo::raw_rsdp(),
                    memmap_paddr: mm_pa,
                    memmap_entries: raw_mm.len() as u32,
                    rsvd: 0,
                },
            );
            core::ptr::write(
                p2v(params_pa) as *mut KexecParams,
                KexecParams {
                    entry,
                    start_info: si_pa as u32,
                    ops_pa: ops_pa as u32,
                    ops_cnt: ops.len() as u32,
                },
            );
        }

        crate::println!(
            "kexec: staged PVH ELF entry={:#x} ({} copy ops, initrd={} B, tramp={:#x})",
            entry, ops.len(), rd_len, tramp_pa
        );
        Ok((tramp_pa, params_pa, id_pml4_pa))
    })();

    match stage_res {
        Ok((tramp_pa, params_pa, id_pml4_pa)) => {
            *STAGED.lock() = Some(StagedImage { tramp_pa, params_pa, id_pml4_pa, runs });
            Ok(0)
        }
        Err(e) => {
            for r in runs { frame::free_pages(r.pfn, r.order); }
            Err(e)
        }
    }
}

/// Execute the previously staged `kexec` image (`reboot(LINUX_REBOOT_CMD_KEXEC)`).
pub fn execute() -> KResult<i64> {
    // Safety guard: refuse kexec if NVIDIA RM took over the GPU (RTX 5090 FLR bug)
    #[cfg(feature = "nvidia")]
    if crate::cmdline().split(' ').any(|a| a == "nvidia") {
        crate::println!("kexec: refused while NVIDIA RM owns the GPU");
        return Err(EBUSY);
    }

    let (tramp_pa, params_pa, id_pml4_pa) = {
        let g = STAGED.lock();
        let Some(img) = g.as_ref() else { return Err(EINVAL) };
        (img.tramp_pa, img.params_pa, img.id_pml4_pa)
    };

    // Ensure kexec runs on CPU 0 (hardware BSP) so INIT-SIPI-SIPI on real
    // hardware never targets the BSP itself.
    task::current().cpu_affinity.store(1, core::sync::atomic::Ordering::Release);
    while crate::arch::gdt::cpu_id() != 0 {
        task::sched::schedule();
    }

    crate::println!("kexec: flushing filesystems, quiescing devices, reloading kernel...");
    crate::fs::ext4::sync_all(true);
    crate::nvme::shutdown(false);
    crate::pci::quiesce_all();
    crate::console::flush_serial();
    crate::arch::cpu::irq_disable();
    crate::arch::smp::stop_other_cpus();
    crate::irq::quiesce_all();

    unsafe {
        core::arch::asm!(
            "cli",
            "mov cr3, {pml4}",
            "jmp rdi",
            pml4 = in(reg) id_pml4_pa,
            in("rdi") tramp_pa,
            in("rsi") params_pa,
            options(noreturn)
        );
    }
}
