//! vDSO: a Rust shared object (../vdso) serving clock_gettime & co from the
//! vvar page without entering the kernel. vvar sits one page below the image.
use core::sync::atomic::{fence, Ordering};
use crate::errno::*;
use crate::mm::{frame, page_ptr, vm::{Mm, VmaName, MAP_SHARED, PROT_EXEC, PROT_READ}};

static IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/vdso.so"));

#[repr(C)]
struct VVar { seq: u32, _pad: u32, tsc0: u64, mult: u64, rt_offset: u64, base_sec: u64 }

static mut VVAR_PFN: usize = 0;
static mut IMAGE_PFNS: [usize; 4] = [0; 4];
static mut NPAGES: usize = 0;

fn vvar() -> &'static mut VVar { unsafe { &mut *(page_ptr(VVAR_PFN) as *mut VVar) } }

pub fn init() {
    unsafe {
        let Some(vvar_pfn) = frame::alloc_zeroed() else { panic!("vdso: vvar alloc failed") };
        VVAR_PFN = vvar_pfn;
        NPAGES = IMAGE.len().div_ceil(4096);
        assert!(NPAGES <= 4);
        for i in 0..NPAGES {
            let Some(p) = frame::alloc_zeroed() else { panic!("vdso: image page alloc failed") };
            let n = (IMAGE.len() - i * 4096).min(4096);
            core::ptr::copy_nonoverlapping(IMAGE.as_ptr().add(i * 4096), page_ptr(p), n);
            IMAGE_PFNS[i] = p;
        }
        crate::arch::cpu::wrmsr(0xC000_0103, 0); // TSC_AUX = cpu 0 (RDPID/RDTSCP)
    }
    let v = vvar();
    v.tsc0 = crate::time::tsc0();
    v.mult = crate::time::mult();
    update();
}

/// Publish a new realtime offset (seqlock writer).
pub fn update() {
    let v = vvar();
    unsafe { core::ptr::write_volatile(&mut v.seq, v.seq.wrapping_add(1)) };
    fence(Ordering::Release);
    unsafe { core::ptr::write_volatile(&mut v.rt_offset, crate::time::boot_epoch_ns()) };
    fence(Ordering::Release);
    unsafe { core::ptr::write_volatile(&mut v.seq, v.seq.wrapping_add(1)) };
}

/// Refresh cached whole-second monotonic base so vDSO clock_gettime avoids division.
#[inline]
pub fn tick(now_ns: u64) {
    if unsafe { VVAR_PFN } == 0 { return }
    let sec = now_ns / 1_000_000_000;
    let v = vvar();
    if sec != v.base_sec {
        unsafe { core::ptr::write_volatile(&mut v.base_sec, sec) };
    }
}

/// Map vvar + vDSO into `mm`; returns the vDSO base for AT_SYSINFO_EHDR.
pub fn map(mm: &Mm) -> KResult<u64> {
    let n = unsafe { NPAGES } as u64;
    let base = mm.mmap(0, (n + 1) * 4096, PROT_READ, MAP_SHARED, None, 0, VmaName::Vvar)?;
    let vdso = base + 4096;
    mm.mprotect(vdso, n * 4096, PROT_READ | PROT_EXEC)?;
    {
        let mut inner = mm.inner.write();
        if let Some(v) = inner.vmas.get_mut(&vdso) { v.name = VmaName::Vdso; }
    }
    unsafe {
        frame::get(VVAR_PFN);
        mm.map_frame(base, VVAR_PFN, PROT_READ)?;
        for i in 0..NPAGES {
            frame::get(IMAGE_PFNS[i]);
            mm.map_frame(vdso + i as u64 * 4096, IMAGE_PFNS[i], PROT_READ | PROT_EXEC)?;
        }
    }
    Ok(vdso)
}
