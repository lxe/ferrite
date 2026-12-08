//! Physical page allocator: binary buddy over all RAM, plus per-page refcounts
//! (used for copy-on-write and shared file pages).
use core::sync::atomic::{AtomicU32, Ordering};
use crate::sync::SpinLock;
use super::{p2v, PAGE_SIZE};

pub const MAX_ORDER: usize = 15; // up to 64 MiB contiguous blocks (needed for Blackwell GSP-RM DMA)

#[repr(C)]
pub struct PageMeta {
    pub refcount: AtomicU32,
    order: u8,     // valid when free
    free: u8,
    _pad: [u8; 2],
}

struct Buddy {
    heads: [usize; MAX_ORDER], // pfn of first free block, NONE if empty
    meta: *mut PageMeta,
    npages: usize,
    free_pages: usize,
    /// Contiguous RAM ranges `[start_pfn, end_pfn)` deferred from boot-time buddy
    /// insertion so large-RAM boots (16–128 GiB) don't touch every 4 MiB block up front.
    deferred: [(usize, usize); 128],
    ndeferred: usize,
}
unsafe impl Send for Buddy {}

const NONE: usize = usize::MAX;
const CARVE_CHUNK_PAGES: usize = 16384; // 64 MiB per on-demand buddy refill

#[repr(C)]
struct Link { next: usize, prev: usize }

static BUDDY: SpinLock<Buddy> = SpinLock::new(Buddy {
    heads: [NONE; MAX_ORDER],
    meta: core::ptr::null_mut(),
    npages: 0,
    free_pages: 0,
    deferred: [(0, 0); 128],
    ndeferred: 0,
});
static mut META: *mut PageMeta = core::ptr::null_mut();
static mut NPAGES: usize = 0;

#[inline(always)]
fn link(pfn: usize) -> &'static mut Link { unsafe { &mut *(p2v((pfn as u64) << 12) as *mut Link) } }

impl Buddy {
    #[inline] fn m(&self, pfn: usize) -> &mut PageMeta { unsafe { &mut *self.meta.add(pfn) } }
    fn push(&mut self, pfn: usize, order: usize) {
        let head = self.heads[order];
        let l = link(pfn);
        l.next = head; l.prev = NONE;
        if head != NONE { link(head).prev = pfn; }
        self.heads[order] = pfn;
        let m = self.m(pfn); m.free = 1; m.order = order as u8;
    }
    fn remove(&mut self, pfn: usize, order: usize) {
        let l = link(pfn);
        let (n, p) = (l.next, l.prev);
        if p != NONE { link(p).next = n } else { self.heads[order] = n }
        if n != NONE { link(n).prev = p }
        self.m(pfn).free = 0;
    }
    fn defer_range(&mut self, s: usize, e: usize) {
        if s >= e { return }
        if self.ndeferred < self.deferred.len() {
            self.deferred[self.ndeferred] = (s, e);
            self.ndeferred += 1;
            self.free_pages += e - s;
        } else {
            add_range_eager(self, s, e);
        }
    }
    /// Carve up to `CARVE_CHUNK_PAGES` (64 MiB) from any deferred range overlapping
    /// `[min_pfn, max_pfn)` into the live buddy free lists.
    fn carve_in_range(&mut self, min_pfn: usize, max_pfn: usize) -> bool {
        for i in 0..self.ndeferred {
            let (s, e) = self.deferred[i];
            let lo = s.max(min_pfn);
            let hi = e.min(max_pfn);
            if lo >= hi { continue }
            let take_hi = hi.min(lo + CARVE_CHUNK_PAGES);
            // Replace deferred[i] with up to two leftover pieces [s, lo) and [take_hi, e)
            let left = (s, lo);
            let right = (take_hi, e);
            self.ndeferred -= 1;
            self.deferred[i] = self.deferred[self.ndeferred];
            if left.0 < left.1 {
                if self.ndeferred < self.deferred.len() {
                    self.deferred[self.ndeferred] = left;
                    self.ndeferred += 1;
                } else {
                    add_range_uncounted(self, left.0, left.1);
                }
            }
            if right.0 < right.1 {
                if self.ndeferred < self.deferred.len() {
                    self.deferred[self.ndeferred] = right;
                    self.ndeferred += 1;
                } else {
                    add_range_uncounted(self, right.0, right.1);
                }
            }
            add_range_uncounted(self, lo, take_hi);
            return true;
        }
        false
    }
    fn alloc_raw(&mut self, order: usize) -> Option<usize> {
        if order >= MAX_ORDER { return None }
        let mut o = order;
        while o < MAX_ORDER && self.heads[o] == NONE { o += 1 }
        if o == MAX_ORDER { return None }
        let pfn = self.heads[o];
        self.remove(pfn, o);
        while o > order {
            o -= 1;
            self.push(pfn + (1 << o), o);
        }
        self.free_pages -= 1 << order;
        Some(pfn)
    }
    fn alloc(&mut self, order: usize) -> Option<usize> {
        loop {
            if let Some(pfn) = self.alloc_raw(order) { return Some(pfn) }
            if !self.carve_in_range(0, usize::MAX) { return None }
        }
    }
    fn alloc_in_range_raw(&mut self, order: usize, min_pfn: usize, max_pfn: usize) -> Option<usize> {
        if order >= MAX_ORDER { return None }
        let want = 1usize << order;
        if min_pfn.checked_add(want).is_none_or(|e| e > max_pfn) { return None }
        for o in order..MAX_ORDER {
            let mut cur = self.heads[o];
            let block_sz = 1usize << o;
            while cur != NONE {
                let next = link(cur).next;
                // Choose a sub-block of size `want` inside [cur, cur + block_sz) ∩ [min_pfn, max_pfn)
                let lo = cur.max((min_pfn + want - 1) & !(want - 1));
                let hi = (cur + block_sz).min(max_pfn);
                if lo + want <= hi {
                    self.remove(cur, o);
                    // Recursively split down to the sub-block starting at `lo`
                    let mut b_pfn = cur;
                    let mut b_ord = o;
                    while b_ord > order {
                        b_ord -= 1;
                        let half = 1usize << b_ord;
                        if lo >= b_pfn + half {
                            self.push(b_pfn, b_ord);
                            b_pfn += half;
                        } else {
                            self.push(b_pfn + half, b_ord);
                        }
                    }
                    self.free_pages -= want;
                    return Some(b_pfn);
                }
                cur = next;
            }
        }
        None
    }
    fn alloc_in_range(&mut self, order: usize, min_pfn: usize, max_pfn: usize) -> Option<usize> {
        loop {
            if let Some(pfn) = self.alloc_in_range_raw(order, min_pfn, max_pfn) { return Some(pfn) }
            if !self.carve_in_range(min_pfn, max_pfn) { return None }
        }
    }
    fn free_uncounted(&mut self, mut pfn: usize, mut order: usize) {
        while order + 1 < MAX_ORDER {
            let buddy = pfn ^ (1 << order);
            if buddy >= self.npages { break }
            let bm = self.m(buddy);
            if bm.free == 0 || bm.order as usize != order { break }
            self.remove(buddy, order);
            pfn &= !(1 << order);
            order += 1;
        }
        self.push(pfn, order);
    }
    fn free(&mut self, pfn: usize, order: usize) {
        self.free_pages += 1 << order;
        self.free_uncounted(pfn, order);
    }
}

const LOW_LIMIT_PFN: usize = 1 << 20; // 4 GiB (mapped by boot_pml4)
static mut DEFERRED_HIGH_META: bool = false;
static mut FULL_NPAGES: usize = 0;

/// Memory regions handed over by the boot protocol, minus reserved ranges.
/// Registers pages below 4 GiB first (before `paging::init` maps >4 GiB RAM);
/// call `init_high(regions)` right after `paging::init`.
pub fn init(regions: &[(u64, u64)]) {
    let max = regions.iter().map(|r| r.1).max().unwrap_or(0);
    let full_npages = (max as usize).div_ceil(PAGE_SIZE);
    let full_meta_bytes = full_npages * core::mem::size_of::<PageMeta>();

    // Find the largest <4 GiB region so large UEFI RAM maps + initramfs still fit PageMeta.
    let mut best_low = (0u64, 0u64);
    for r in regions {
        let start = (r.0 + 4095) & !4095;
        let end = r.1.min(4u64 << 30);
        if end > start && (end - start) > (best_low.1 - best_low.0) {
            best_low = (start, end);
        }
    }
    let avail_low = (best_low.1 - best_low.0) as usize;
    let (npages, meta_bytes, deferred) = if avail_low >= full_meta_bytes + PAGE_SIZE {
        (full_npages, full_meta_bytes, false)
    } else {
        // Temporary low-RAM metadata (<4 GiB, 8 MiB) until paging::init maps >=4 GiB RAM!
        let low_np = full_npages.min(LOW_LIMIT_PFN);
        let low_bytes = low_np * core::mem::size_of::<PageMeta>();
        assert!(avail_low >= low_bytes + PAGE_SIZE, "no room for low page metadata below 4 GiB");
        (low_np, low_bytes, true)
    };
    let ms = best_low.0;
    let me = ms + ((meta_bytes as u64 + 4095) & !4095);
    let meta = p2v(ms) as *mut PageMeta;
    unsafe {
        core::ptr::write_bytes(meta as *mut u8, 0, meta_bytes);
        META = meta;
        NPAGES = npages;
        DEFERRED_HIGH_META = deferred;
        FULL_NPAGES = full_npages;
    }
    let mut b = BUDDY.lock();
    b.meta = meta;
    b.npages = npages;
    for r in regions {
        let mut s = ((r.0 + 4095) >> 12) as usize;
        let e = ((r.1 >> 12) as usize).min(LOW_LIMIT_PFN);
        if s >= e { continue }
        let (a, z) = ((ms >> 12) as usize, (me >> 12) as usize);
        if s < z && e > a {
            b.defer_range(s, a.max(s));
            s = z.max(s);
        }
        b.defer_range(s, e);
    }
    // Seed one initial 64 MiB chunk below 4 GiB so early boot allocations hit hot lists
    b.carve_in_range(0, LOW_LIMIT_PFN);
}

/// Register RAM pages at or above 4 GiB after `paging::init` has installed
/// the full direct map. If `PageMeta` didn't fit below 4 GiB (e.g. 128 GiB RAM
/// + large initramfs), relocates `PageMeta` into >=4 GiB RAM first.
pub fn init_high(regions: &[(u64, u64)]) {
    let mut b = BUDDY.lock();
    let mut skip_high = (0usize, 0usize);
    if unsafe { DEFERRED_HIGH_META } {
        let full_np = unsafe { FULL_NPAGES };
        let full_bytes = full_np * core::mem::size_of::<PageMeta>();
        let mut best_hi = (0u64, 0u64);
        for r in regions {
            let start = ((r.0 + 4095) & !4095).max(4u64 << 30);
            let end = r.1;
            if end > start && (end - start) > (best_hi.1 - best_hi.0) {
                best_hi = (start, end);
            }
        }
        assert!((best_hi.1 - best_hi.0) as usize >= full_bytes + PAGE_SIZE, "no room for high PageMeta");
        let hms = best_hi.0;
        let hme = hms + ((full_bytes as u64 + 4095) & !4095);
        let new_meta = p2v(hms) as *mut PageMeta;
        unsafe {
            core::ptr::write_bytes(new_meta as *mut u8, 0, full_bytes);
            core::ptr::copy_nonoverlapping(META, new_meta, NPAGES);
            META = new_meta;
            NPAGES = full_np;
            DEFERRED_HIGH_META = false;
        }
        b.meta = new_meta;
        b.npages = full_np;
        skip_high = ((hms >> 12) as usize, (hme >> 12) as usize);
    }
    for r in regions {
        let mut s = (((r.0 + 4095) >> 12) as usize).max(LOW_LIMIT_PFN);
        let e = (r.1 >> 12) as usize;
        if s >= e { continue }
        let (a, z) = skip_high;
        if z > a && s < z && e > a {
            b.defer_range(s, a.max(s));
            s = z.max(s);
        }
        if s < e {
            b.defer_range(s, e);
        }
    }
}

fn add_range_eager(b: &mut Buddy, mut s: usize, e: usize) {
    while s < e {
        let mut order = 0;
        while order + 1 < MAX_ORDER && s & ((1 << (order + 1)) - 1) == 0 && s + (1 << (order + 1)) <= e { order += 1 }
        b.free(s, order);
        s += 1 << order;
    }
}

fn add_range_uncounted(b: &mut Buddy, mut s: usize, e: usize) {
    while s < e {
        let mut order = 0;
        while order + 1 < MAX_ORDER && s & ((1 << (order + 1)) - 1) == 0 && s + (1 << (order + 1)) <= e { order += 1 }
        b.free_uncounted(s, order);
        s += 1 << order;
    }
}

#[inline]
pub fn meta(pfn: usize) -> &'static PageMeta { unsafe { &*META.add(pfn) } }

/// Per-CPU cache of free order-0 (4 KiB) and order-9 (2 MiB huge) pages:
/// hot 4 KiB and 2 MiB THP alloc/free hit only this CPU's cache-line-isolated
/// list with zero global buddy contention across cores.
const PCP_HIGH: usize = 512;
const PCP_BATCH: usize = 128;
const PCP_HUGE_HIGH: usize = 16;
struct Pcp {
    n: usize,
    pfns: [usize; PCP_HIGH],
    nhuge: usize,
    huge: [usize; PCP_HUGE_HIGH],
}
static PCPS: [crate::sync::CachePadded<SpinLock<Pcp>>; crate::arch::smp::MAX_CPUS] =
    [const { crate::sync::CachePadded::new(SpinLock::new(Pcp { n: 0, pfns: [0; PCP_HIGH], nhuge: 0, huge: [0; PCP_HUGE_HIGH] })) }; crate::arch::smp::MAX_CPUS];

#[inline(always)]
fn my_pcp() -> &'static SpinLock<Pcp> {
    let c = (crate::arch::gdt::cpu_id_safe() as usize) & (crate::arch::smp::MAX_CPUS - 1);
    &PCPS[c].0
}

/// Allocate 2^order contiguous pages, refcount 1. Contents undefined.
pub fn alloc_pages(order: usize) -> Option<usize> {
    let pfn = if order == 0 {
        let mut p = my_pcp().lock();
        if p.n == 0 {
            let mut b = BUDDY.lock();
            while p.n < PCP_BATCH {
                match b.alloc(0) { Some(x) => { let n = p.n; p.pfns[n] = x; p.n += 1; } None => break }
            }
        }
        if p.n == 0 { return None }
        p.n -= 1;
        p.pfns[p.n]
    } else {
        BUDDY.lock().alloc(order)?
    };
    meta(pfn).refcount.store(1, Ordering::Relaxed);
    Some(pfn)
}
/// Allocate 2^order contiguous pages whose PFN range lies strictly inside
/// `[min_pfn, max_pfn)` (used by `kexec` to stage segments below 4 GiB and
/// disjoint from the target kernel's physical address range).
pub fn alloc_pages_in_range(order: usize, min_pfn: usize, max_pfn: usize) -> Option<usize> {
    let pfn = BUDDY.lock().alloc_in_range(order, min_pfn, max_pfn)?;
    meta(pfn).refcount.store(1, Ordering::Relaxed);
    Some(pfn)
}

pub fn alloc_page() -> Option<usize> { alloc_pages(0) }
/// Allocate `count` physically contiguous 4 KiB pages (`1..=512`), each initialized
/// with its own refcount == 1 so every page can be independently `get`/`put` while
/// supporting contiguous zero-bounce DMA and merged user-copies. Unused buddy tail
/// pages are returned immediately to the buddy allocator.
pub fn alloc_contig_individual(count: usize) -> Option<usize> {
    if count == 0 || count > (1 << (MAX_ORDER - 1)) { return None; }
    if count == 1 { return alloc_page(); }
    let order = count.next_power_of_two().trailing_zeros() as usize;
    let base = BUDDY.lock().alloc(order)?;
    let total = 1usize << order;
    for i in 0..count {
        meta(base + i).refcount.store(1, Ordering::Relaxed);
    }
    if count < total {
        let mut p = base + count;
        let end = base + total;
        let mut b = BUDDY.lock();
        while p < end {
            let mut o = 0;
            while o + 1 < MAX_ORDER && (p & ((1 << (o + 1)) - 1)) == 0 && p + (1 << (o + 1)) <= end {
                o += 1;
            }
            b.free(p, o);
            p += 1 << o;
        }
    }
    Some(base)
}
pub fn alloc_zeroed() -> Option<usize> {
    let pfn = alloc_page()?;
    zero_page(pfn);
    Some(pfn)
}
#[inline]
pub fn zero_pages(pfn: usize, n: usize) {
    // ERMS rep stosb: 64-byte full-cache-line zero-fill microcode on Raptor Lake
    unsafe { core::arch::asm!("rep stosb", inout("rdi") p2v((pfn as u64) << 12) => _, inout("rcx") n * PAGE_SIZE => _, in("al") 0u8, options(nostack)) };
}
/// Zero a 2 MiB huge page with hybrid clearing (matching Linux `folio_zero_user`):
/// the faulting 64 KiB window around `fault_off` is zeroed temporally via ERMS
/// `rep stosb` so immediate user reads/writes hit L1/L2, while the remaining
/// 1,984 KiB is streamed with 256-bit AVX2 `vmovntdq` (48 GB/s, zero L2 eviction).
/// Saves and restores `ymm0` without `vzeroupper` in non-preemptive kernel context.
#[inline(never)]
pub fn zero_huge_hybrid(pfn: usize, fault_off: usize) {
    const HUGE_BYTES: usize = 512 * PAGE_SIZE;
    const HOT_WIN: usize = 64 * 1024;
    let base = p2v((pfn as u64) << 12);
    let hot_start = (fault_off & !(HOT_WIN - 1)).min(HUGE_BYTES - HOT_WIN) as u64;
    let hot_end = hot_start + HOT_WIN as u64;
    let end = base + HUGE_BYTES as u64;

    #[repr(C, align(32))]
    struct YmmSave([u8; 32]);
    let mut saved = core::mem::MaybeUninit::<YmmSave>::uninit();
    unsafe {
        core::arch::asm!(
            "vmovdqu [{save}], ymm0",
            "vpxor ymm0, ymm0, ymm0",
            // Prefix [base .. base + hot_start)
            "cmp {p1}, {e1}",
            "jae 3f",
            ".p2align 5",
            "2:",
            "vmovntdq [{p1}], ymm0",
            "vmovntdq [{p1} + 32], ymm0",
            "vmovntdq [{p1} + 64], ymm0",
            "vmovntdq [{p1} + 96], ymm0",
            "add {p1}, 128",
            "cmp {p1}, {e1}",
            "jb 2b",
            "3:",
            // Suffix [base + hot_end .. end)
            "cmp {p2}, {e2}",
            "jae 5f",
            ".p2align 5",
            "4:",
            "vmovntdq [{p2}], ymm0",
            "vmovntdq [{p2} + 32], ymm0",
            "vmovntdq [{p2} + 64], ymm0",
            "vmovntdq [{p2} + 96], ymm0",
            "add {p2}, 128",
            "cmp {p2}, {e2}",
            "jb 4b",
            "5:",
            "sfence",
            "vmovdqu ymm0, [{save}]",
            save = in(reg) saved.as_mut_ptr(),
            p1 = inout(reg) base => _,
            e1 = in(reg) base + hot_start,
            p2 = inout(reg) base + hot_end => _,
            e2 = in(reg) end,
            options(nostack)
        );
        // Temporal ERMS zeroing of the faulting 64 KiB window last so it stays hot in L1/L2
        core::arch::asm!(
            "rep stosb",
            inout("rdi") base + hot_start => _,
            inout("rcx") HOT_WIN => _,
            in("al") 0u8,
            options(nostack)
        );
    }
}
/// A zeroed, naturally aligned 2 MiB block whose 512 pages are refcounted
/// individually (each starts at 1), keeping the 64 KiB window around `fault_off`
/// warm in L1/L2 while streaming the rest non-temporally.
pub fn alloc_huge_at(fault_off: usize) -> Option<usize> {
    let pfn = {
        let mut p = my_pcp().lock();
        if p.nhuge > 0 {
            p.nhuge -= 1;
            Some(p.huge[p.nhuge])
        } else {
            None
        }
    };
    let pfn = match pfn {
        Some(x) => x,
        None => BUDDY.lock().alloc(9)?,
    };
    for i in 0..512 { meta(pfn + i).refcount.store(1, Ordering::Relaxed); }
    zero_huge_hybrid(pfn, fault_off);
    Some(pfn)
}
/// Drop one reference to a 2 MiB block of 512 contiguous pages. When this
/// caller is the sole owner (all refcounts == 1), returns the order-9 block
/// straight to this CPU's huge-page cache (or buddy on overflow), bypassing
/// order-0 PCP and avoiding order-9 fragmentation.
pub fn put_huge(pfn: usize) {
    debug_assert!(pfn + 512 <= npages(), "frame::put_huge oob pfn={:#x}", pfn);
    let mut all_one = true;
    for k in 0..512 {
        if meta(pfn + k).refcount.load(Ordering::Acquire) != 1 {
            all_one = false;
            break;
        }
    }
    if all_one {
        for k in 0..512 { meta(pfn + k).refcount.store(0, Ordering::Relaxed); }
        let mut p = my_pcp().lock();
        if p.nhuge == PCP_HUGE_HIGH {
            let mut b = BUDDY.lock();
            for _ in 0..(PCP_HUGE_HIGH / 2) {
                p.nhuge -= 1;
                b.free(p.huge[p.nhuge], 9);
            }
        }
        let idx = p.nhuge;
        p.huge[idx] = pfn;
        p.nhuge += 1;
        return;
    }
    for k in 0..512 { put(pfn + k); }
}
#[inline]
pub fn zero_page(pfn: usize) {
    // ERMS rep stosb: fast-string microcode on Raptor Lake
    unsafe { core::arch::asm!("rep stosb", inout("rdi") p2v((pfn as u64) << 12) => _, inout("rcx") PAGE_SIZE => _, in("al") 0u8, options(nostack)) };
}
pub fn free_pages(pfn: usize, order: usize) {
    if order == 0 {
        let mut p = my_pcp().lock();
        if p.n == PCP_HIGH {
            let mut b = BUDDY.lock();
            for _ in 0..PCP_BATCH { p.n -= 1; let x = p.pfns[p.n]; b.free(x, 0); }
        }
        let n = p.n; p.pfns[n] = pfn; p.n += 1;
        return;
    }
    BUDDY.lock().free(pfn, order)
}

/// Return a batch of zero-refcount order-0 pages to this CPU's PCP under a single lock.
pub fn free_pages_batch(pfns: &[usize]) {
    if pfns.is_empty() { return }
    let mut p = my_pcp().lock();
    for &pfn in pfns {
        if p.n == PCP_HIGH {
            let mut b = BUDDY.lock();
            for _ in 0..PCP_BATCH { p.n -= 1; let x = p.pfns[p.n]; b.free(x, 0); }
        }
        let n = p.n;
        p.pfns[n] = pfn;
        p.n += 1;
    }
}

/// Stack-allocated batch of pages whose refcount dropped to 0, flushed to PCP
/// under one lock (mirrors Linux's `free_unref_page_list` / folio batching).
pub struct FreeBatch {
    pfns: [usize; 64],
    n: usize,
}
impl FreeBatch {
    #[inline] pub const fn new() -> Self { Self { pfns: [0; 64], n: 0 } }
    #[inline]
    pub fn put(&mut self, pfn: usize) {
        debug_assert!(pfn < npages(), "frame::put oob pfn={:#x}", pfn);
        let prev = meta(pfn).refcount.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "frame::put double free pfn={:#x}", pfn);
        if prev == 1 {
            self.pfns[self.n] = pfn;
            self.n += 1;
            if self.n == self.pfns.len() { self.flush(); }
        }
    }
    #[inline]
    pub fn flush(&mut self) {
        if self.n > 0 {
            free_pages_batch(&self.pfns[..self.n]);
            self.n = 0;
        }
    }
}
impl Drop for FreeBatch {
    #[inline]
    fn drop(&mut self) { self.flush(); }
}

/// Per-CPU cache of order-2 (16 KiB) kernel stacks (Linux `cached_stacks` in
/// `kernel/fork.c`): avoids buddy splitting/coalescing and cross-CPU lock
/// contention on parallel fork+exit.
const KSTACK_CACHE_CAP: usize = 8;
struct KStackCache { n: usize, pfns: [usize; KSTACK_CACHE_CAP] }
static KSTACK_CACHES: [crate::sync::CachePadded<SpinLock<KStackCache>>; crate::arch::smp::MAX_CPUS] =
    [const { crate::sync::CachePadded::new(SpinLock::new(KStackCache { n: 0, pfns: [0; KSTACK_CACHE_CAP] })) }; crate::arch::smp::MAX_CPUS];

#[inline(always)]
fn my_kstack_cache() -> &'static SpinLock<KStackCache> {
    let c = (crate::arch::gdt::cpu_id_safe() as usize) & (crate::arch::smp::MAX_CPUS - 1);
    &KSTACK_CACHES[c].0
}

pub fn alloc_kstack(order: usize) -> Option<usize> {
    if order == 2 {
        let mut c = my_kstack_cache().lock();
        if c.n > 0 {
            c.n -= 1;
            let pfn = c.pfns[c.n];
            meta(pfn).refcount.store(1, Ordering::Relaxed);
            return Some(pfn);
        }
    }
    alloc_pages(order)
}
pub fn free_kstack(pfn: usize, order: usize) {
    if order == 2 {
        let mut c = my_kstack_cache().lock();
        if c.n < KSTACK_CACHE_CAP {
            let n = c.n;
            c.pfns[n] = pfn;
            c.n += 1;
            return;
        }
    }
    free_pages(pfn, order);
}

#[inline]
pub fn get(pfn: usize) { meta(pfn).refcount.fetch_add(1, Ordering::Relaxed); }
/// Drop one reference to a single page; frees it at zero.
#[inline]
pub fn put(pfn: usize) {
    debug_assert!(pfn < npages(), "frame::put oob pfn={:#x}", pfn);
    let prev = meta(pfn).refcount.fetch_sub(1, Ordering::AcqRel);
    debug_assert!(prev > 0, "frame::put double free pfn={:#x}", pfn);
    if prev == 1 { free_pages(pfn, 0) }
}
#[inline]
pub fn refcount(pfn: usize) -> u32 { meta(pfn).refcount.load(Ordering::Acquire) }

pub fn stats() -> (usize, usize) {
    let ncpus = (crate::arch::smp::online_cpus() as usize).min(crate::arch::smp::MAX_CPUS);
    let mut n = 0usize;
    let mut ks = 0usize;
    for i in 0..ncpus {
        let p = PCPS[i].0.lock();
        n += p.n + p.nhuge * 512;
        ks += KSTACK_CACHES[i].0.lock().n * 4;
    }
    let b = BUDDY.lock();
    (b.npages, b.free_pages + n + ks)
}
#[allow(dead_code)]
pub fn npages() -> usize { unsafe { NPAGES } }
