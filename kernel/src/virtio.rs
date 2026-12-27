//! virtio 1.x over PCI (modern interface only) and split virtqueues.
//!
//! Guest physical addresses go to the device directly: QEMU's virtio devices
//! see guest RAM without an IOMMU, and the direct map gives every page a
//! kernel virtual address. Ring memory is ordinary write-back RAM; virtio
//! requires coherent DMA, so only compiler/CPU ordering barriers are needed.
use alloc::sync::Arc;
use core::sync::atomic::{fence, Ordering};
use crate::mm::{frame, p2v};
use crate::pci::Dev;

pub const F_VERSION_1: u64 = 1 << 32;

const STATUS_ACK: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

/// The device's common, notify, ISR and device-specific config windows.
pub struct Transport {
    pub pci: Arc<Dev>,
    common: u64,
    notify: u64,
    notify_mult: u32,
    pub device: u64,
}

macro_rules! rw {
    ($get:ident, $set:ident, $t:ty, $off:expr) => {
        fn $get(&self) -> $t { unsafe { core::ptr::read_volatile((self.common + $off) as *const $t) } }
        #[allow(dead_code)]
        fn $set(&self, v: $t) { unsafe { core::ptr::write_volatile((self.common + $off) as *mut $t, v) } }
    };
}

impl Transport {
    rw!(dev_feature, _set_dev_feature, u32, 0x04);
    rw!(_drv_feature, set_drv_feature, u32, 0x0c);
    rw!(num_queues, _set_nq, u16, 0x12);
    rw!(status, set_status, u8, 0x14);
    rw!(queue_size, set_queue_size, u16, 0x18);
    rw!(_qmsix, set_queue_msix, u16, 0x1a);
    rw!(_qen, set_queue_enable, u16, 0x1c);
    rw!(queue_notify_off, _set_qno, u16, 0x1e);
    rw!(_cmsix, set_config_msix, u16, 0x10);

    fn sel(&self, off: u64, v: u32) { unsafe { core::ptr::write_volatile((self.common + off) as *mut u32, v) } }
    fn set_queue_sel(&self, q: u16) { unsafe { core::ptr::write_volatile((self.common + 0x16) as *mut u16, q) } }
    fn set_queue_addr(&self, off: u64, pa: u64) { unsafe { core::ptr::write_volatile((self.common + off) as *mut u64, pa) } }

    /// Find the vendor capabilities and map their windows; reset the device.
    pub fn new(pci: Arc<Dev>) -> Option<Transport> {
        let (mut common, mut notify, mut notify_mult, mut device) = (0, 0, 0, 0);
        for &(id, off) in &pci.caps {
            if id != 9 { continue }
            let typ = pci.r8(off + 3);
            let bar = pci.r8(off + 4) as usize;
            let o = pci.r32(off + 8) as u64;
            let len = pci.r32(off + 12) as u64;
            match typ {
                1 => common = pci.map_bar(bar, o, len),
                2 => { notify = pci.map_bar(bar, o, len); notify_mult = pci.r32(off + 16); }
                4 => device = pci.map_bar(bar, o, len),
                _ => {}
            }
        }
        if common == 0 || notify == 0 { return None }
        if !pci.enable() { return None }
        let t = Transport { pci, common, notify, notify_mult, device };
        t.set_status(0);
        while t.status() != 0 { core::hint::spin_loop() }
        t.set_status(STATUS_ACK | STATUS_DRIVER);
        Some(t)
    }

    /// Accept `want & offered`; returns the accepted set, or None if the device refuses.
    pub fn negotiate(&self, want: u64) -> Option<u64> {
        self.sel(0x00, 0);
        let lo = self.dev_feature() as u64;
        self.sel(0x00, 1);
        let hi = self.dev_feature() as u64;
        let got = (lo | hi << 32) & want;
        if got & F_VERSION_1 == 0 { return None }
        self.sel(0x08, 0);
        self.set_drv_feature(got as u32);
        self.sel(0x08, 1);
        self.set_drv_feature((got >> 32) as u32);
        self.set_status(self.status() | STATUS_FEATURES_OK);
        if self.status() & STATUS_FEATURES_OK == 0 { return None }
        Some(got)
    }

    pub fn queues(&self) -> u16 { self.num_queues() }

    /// Set up queue `q` with at most `max` entries, interrupting on MSI-X entry `msix`.
    pub fn queue(&self, q: u16, max: u16, msix: u16) -> Option<Queue> {
        self.set_queue_sel(q);
        let n = self.queue_size().min(max);
        if n == 0 { return None }
        self.set_queue_size(n);
        let vq = Queue::new(n)?;
        self.set_queue_addr(0x20, vq.desc_pa);
        self.set_queue_addr(0x28, vq.avail_pa);
        self.set_queue_addr(0x30, vq.used_pa);
        self.set_queue_msix(msix);
        let off = self.queue_notify_off() as u64;
        let mut vq = vq;
        vq.notify = (self.notify + off * self.notify_mult as u64) as *mut u16;
        vq.index = q;
        self.set_queue_enable(1);
        Some(vq)
    }

    pub fn config_msix(&self, v: u16) { self.set_config_msix(v) }
    pub fn ready(&self) { self.set_status(self.status() | STATUS_DRIVER_OK) }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc { addr: u64, len: u32, flags: u16, next: u16 }
const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;

/// A split virtqueue. Not internally locked: the owner serialises access.
pub struct Queue {
    size: u16,
    desc: *mut Desc,
    avail: *mut u16,   // flags, idx, ring[size], used_event
    used: *mut u8,     // flags u16, idx u16, ring[size] {id u32, len u32}, avail_event
    desc_pa: u64, avail_pa: u64, used_pa: u64,
    free_head: u16,
    pub num_free: u16,
    avail_idx: u16,
    last_used: u16,
    notify: *mut u16,
    index: u16,
}
unsafe impl Send for Queue {}

impl Queue {
    fn new(size: u16) -> Option<Queue> {
        let n = size as usize;
        let bytes = 16 * n + 6 + 2 * n;
        let used_off = (bytes + 4095) & !4095;
        let total = used_off + 6 + 8 * n;
        let order = (total.div_ceil(4096)).next_power_of_two().trailing_zeros() as usize;
        let pfn = frame::alloc_pages(order)?;
        frame::zero_pages(pfn, 1 << order);
        let pa = (pfn as u64) << 12;
        let va = p2v(pa);
        let desc = va as *mut Desc;
        for i in 0..n { unsafe { (*desc.add(i)).next = (i + 1) as u16 } }
        Some(Queue {
            size, desc,
            avail: (va + 16 * n as u64) as *mut u16,
            used: (va + used_off as u64) as *mut u8,
            desc_pa: pa, avail_pa: pa + 16 * n as u64, used_pa: pa + used_off as u64,
            free_head: 0, num_free: size, avail_idx: 0, last_used: 0,
            notify: core::ptr::null_mut(), index: 0,
        })
    }

    /// Queue a chain of buffers: `out` read by the device, then `inp` written by it.
    /// Returns the head descriptor id (the token handed back by `pop`).
    pub fn push(&mut self, out: &[(u64, u32)], inp: &[(u64, u32)]) -> Option<u16> {
        let total = (out.len() + inp.len()) as u16;
        if total == 0 || total > self.num_free { return None }
        let head = self.free_head;
        let mut idx = head;
        let mut last = head;
        for (i, &(pa, len)) in out.iter().chain(inp.iter()).enumerate() {
            let d = unsafe { &mut *self.desc.add(idx as usize) };
            d.addr = pa;
            d.len = len;
            d.flags = if i >= out.len() { DESC_WRITE } else { 0 } | if (i as u16) + 1 < total { DESC_NEXT } else { 0 };
            last = idx;
            idx = d.next;
        }
        self.free_head = unsafe { (*self.desc.add(last as usize)).next };
        self.num_free -= total;
        let slot = (self.avail_idx % self.size) as usize;
        unsafe { core::ptr::write_volatile(self.avail.add(2 + slot), head) };
        self.avail_idx = self.avail_idx.wrapping_add(1);
        fence(Ordering::Release);
        unsafe { core::ptr::write_volatile(self.avail.add(1), self.avail_idx) };
        Some(head)
    }

    /// Tell the device new buffers are available (skipped when it asked not to be told).
    pub fn kick(&self) {
        fence(Ordering::SeqCst);
        let flags = unsafe { core::ptr::read_volatile(self.used as *const u16) };
        if flags & 1 == 0 { unsafe { core::ptr::write_volatile(self.notify, self.index) } }
    }

    /// Next completed chain: (head token, bytes written by the device). Frees its descriptors.
    pub fn pop(&mut self) -> Option<(u16, u32)> {
        let idx = unsafe { core::ptr::read_volatile((self.used as *const u16).add(1)) };
        if idx == self.last_used { return None }
        fence(Ordering::Acquire);
        let slot = (self.last_used % self.size) as usize;
        let e = unsafe { self.used.add(4 + 8 * slot) as *const u32 };
        let (id, len) = unsafe { (core::ptr::read_volatile(e), core::ptr::read_volatile(e.add(1))) };
        self.last_used = self.last_used.wrapping_add(1);
        // return the chain to the free list
        let mut i = id as u16;
        let mut n = 1;
        loop {
            let d = unsafe { &*self.desc.add(i as usize) };
            if d.flags & DESC_NEXT == 0 { break }
            i = d.next;
            n += 1;
        }
        unsafe { (*self.desc.add(i as usize)).next = self.free_head };
        self.free_head = id as u16;
        self.num_free += n;
        Some((id as u16, len))
    }

    /// The descriptor id the next single-buffer push() will take.
    pub fn peek_free(&self) -> u16 { self.free_head }

    pub fn has_used(&self) -> bool {
        unsafe { core::ptr::read_volatile((self.used as *const u16).add(1)) != self.last_used }
    }

    /// The avail ring's flags word, for masking interrupts without the
    /// owner's lock (from an interrupt handler): see `set_interrupts`.
    pub fn avail_flags(&self) -> *mut u16 { self.avail }

    /// Ask the device not to interrupt (polling) or to interrupt again.
    pub fn set_interrupts(&mut self, on: bool) {
        unsafe { core::ptr::write_volatile(self.avail, if on { 0 } else { 1 }) };
        fence(Ordering::SeqCst);
    }
    pub fn size(&self) -> u16 { self.size }
}
