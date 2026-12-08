//! Kernel heap: Bonwick two-magazine ("sheaf") per-CPU slab allocator over
//! per-class barns (Linux 7.0 SLUB sheaves / Bonwick 2001 magazine exchange).
//!
//! Architecture:
//! - 8 power-of-two size classes (`16 ..= 2048 B`); larger allocations go straight
//!   to buddy (`frame::alloc_pages`) or `vmalloc`.
//! - Each CPU owns two contiguous pointer arrays (`main` + `spare` sheaves,
//!   `SHEAF_CAP = 32` objects each) per size class: hot alloc/dealloc never touch
//!   freed object memory (zero cold pointer-chasing) and swap `main <-> spare` in
//!   O(1) without touching any shared lock.
//! - Each size class owns its own cacheline-padded `Barn` depot (`BARNS[CLASSES]`),
//!   eliminating cross-class lock contention and bounding per-CPU hoarding.
use core::alloc::{GlobalAlloc, Layout};
use core::mem;
use crate::sync::{CachePadded, SpinLock};
use super::{frame, p2v, v2p, PAGE_SIZE};

const CLASSES: usize = 8; // 16 ..= 2048
const SHEAF_CAP: usize = 32;
const BARN_MAX_SHEAVES: usize = 16;

#[derive(Clone, Copy)]
struct Sheaf {
    objs: [usize; SHEAF_CAP],
    len: usize,
}

impl Sheaf {
    const fn new() -> Self {
        Self { objs: [0; SHEAF_CAP], len: 0 }
    }
    #[inline(always)]
    fn is_empty(&self) -> bool { self.len == 0 }
    #[inline(always)]
    fn is_full(&self) -> bool { self.len == SHEAF_CAP }
    #[inline(always)]
    fn pop(&mut self) -> usize {
        self.len -= 1;
        self.objs[self.len]
    }
    #[inline(always)]
    fn push(&mut self, p: usize) {
        self.objs[self.len] = p;
        self.len += 1;
    }
}

struct CpuClass {
    main: Sheaf,
    spare: Sheaf,
}

impl CpuClass {
    const fn new() -> Self {
        Self { main: Sheaf::new(), spare: Sheaf::new() }
    }
}

struct CpuHeap {
    classes: [CpuClass; CLASSES],
}

impl CpuHeap {
    const fn new() -> Self {
        Self { classes: [const { CpuClass::new() }; CLASSES] }
    }
}

struct Barn {
    full: [Sheaf; BARN_MAX_SHEAVES],
    nfull: usize,
    /// Overflow intrusive freelist for surplus objects beyond `BARN_MAX_SHEAVES`.
    overflow: usize,
}

impl Barn {
    const fn new() -> Self {
        Self {
            full: [const { Sheaf::new() }; BARN_MAX_SHEAVES],
            nfull: 0,
            overflow: 0,
        }
    }

    fn take_sheaf(&mut self) -> Option<Sheaf> {
        if self.nfull > 0 {
            self.nfull -= 1;
            return Some(self.full[self.nfull]);
        }
        if self.overflow != 0 {
            let mut s = Sheaf::new();
            while !s.is_full() && self.overflow != 0 {
                let p = self.overflow;
                self.overflow = unsafe { *(p as *const usize) };
                s.push(p);
            }
            return Some(s);
        }
        None
    }

    fn put_sheaf(&mut self, mut s: Sheaf) {
        if s.is_empty() { return; }
        if self.nfull < BARN_MAX_SHEAVES {
            self.full[self.nfull] = s;
            self.nfull += 1;
        } else {
            while !s.is_empty() {
                let p = s.pop();
                unsafe { *(p as *mut usize) = self.overflow };
                self.overflow = p;
            }
        }
    }
}

static BARNS: [CachePadded<SpinLock<Barn>>; CLASSES] =
    [const { CachePadded::new(SpinLock::new(Barn::new())) }; CLASSES];
static CPU_HEAPS: [CachePadded<SpinLock<CpuHeap>>; crate::arch::smp::MAX_CPUS] =
    [const { CachePadded::new(SpinLock::new(CpuHeap::new())) }; crate::arch::smp::MAX_CPUS];

pub struct KAlloc;

#[inline(always)]
fn class_of(size: usize) -> usize {
    let s = size.max(16).next_power_of_two();
    s.trailing_zeros() as usize - 4
}

#[inline(always)]
fn my_heap() -> &'static SpinLock<CpuHeap> {
    let c = (crate::arch::gdt::cpu_id_safe() as usize) & (crate::arch::smp::MAX_CPUS - 1);
    &CPU_HEAPS[c].0
}

unsafe impl GlobalAlloc for KAlloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let size = l.size().max(l.align());
        if size > 2048 {
            let order = (size.div_ceil(PAGE_SIZE)).next_power_of_two().trailing_zeros() as usize;
            if order >= 10 { return super::vmalloc::vmalloc(size).unwrap_or(core::ptr::null_mut()) }
            return match frame::alloc_pages(order) {
                Some(pfn) => p2v((pfn as u64) << 12) as *mut u8,
                None => core::ptr::null_mut(),
            };
        }
        let c = class_of(size);
        let mut h = my_heap().lock();
        let cc = &mut h.classes[c];
        if !cc.main.is_empty() {
            return cc.main.pop() as *mut u8;
        }
        if !cc.spare.is_empty() {
            mem::swap(&mut cc.main, &mut cc.spare);
            return cc.main.pop() as *mut u8;
        }
        // Both per-CPU sheaves empty: fetch a full sheaf from this class's barn
        if let Some(s) = BARNS[c].0.lock().take_sheaf() {
            cc.main = s;
            return cc.main.pop() as *mut u8;
        }
        // Carve a fresh 4 KiB slab page into `main` (overflow goes to `spare` / barn)
        let Some(pfn) = frame::alloc_page() else { return core::ptr::null_mut() };
        let base = p2v((pfn as u64) << 12) as usize;
        let sz = 16 << c;
        let mut off = 0usize;
        let mut extra = Sheaf::new();
        while off < PAGE_SIZE {
            let addr = base + off;
            if !cc.main.is_full() {
                cc.main.push(addr);
            } else if !cc.spare.is_full() {
                cc.spare.push(addr);
            } else {
                extra.push(addr);
                if extra.is_full() {
                    BARNS[c].0.lock().put_sheaf(extra);
                    extra = Sheaf::new();
                }
            }
            off += sz;
        }
        if !extra.is_empty() {
            BARNS[c].0.lock().put_sheaf(extra);
        }
        cc.main.pop() as *mut u8
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let size = l.size().max(l.align());
        if size > 2048 {
            if super::vmalloc::is_vmalloc(p as u64) { return super::vmalloc::vfree(p) }
            let order = (size.div_ceil(PAGE_SIZE)).next_power_of_two().trailing_zeros() as usize;
            frame::free_pages((v2p(p as u64) >> 12) as usize, order);
            return;
        }
        let c = class_of(size);
        let mut h = my_heap().lock();
        let cc = &mut h.classes[c];
        if !cc.main.is_full() {
            cc.main.push(p as usize);
            return;
        }
        if !cc.spare.is_full() {
            mem::swap(&mut cc.main, &mut cc.spare);
            cc.main.push(p as usize);
            return;
        }
        // Both per-CPU sheaves full: return `main` to this class's barn in O(1)
        let full = mem::replace(&mut cc.main, Sheaf::new());
        cc.main.push(p as usize);
        drop(h);
        BARNS[c].0.lock().put_sheaf(full);
    }
}

#[global_allocator]
static GLOBAL: KAlloc = KAlloc;
