//! Coherent DMA memory for the GPU: physically contiguous, zeroed, write-back
//! cached (x86-64 PCIe snoops). Ferrite runs without an IOMMU (the VT-d
//! protected-memory regions are cleared at boot), so the bus address is the
//! physical address.
//!
//! Never freed: after a failed bring-up the GPU's firmware may still hold
//! these addresses, so a buffer outlives any boot attempt that used it.
use crate::mm::{frame, p2v};

pub struct Dma { pa: u64, len: usize }

impl Dma {
    /// `len` bytes (at least one page), aligned to its power-of-two size.
    pub fn new(len: u64) -> Option<Self> {
        let pages = len.div_ceil(4096).max(1) as usize;
        let order = pages.next_power_of_two().trailing_zeros() as usize;
        let pfn = frame::alloc_pages(order)?;
        frame::zero_pages(pfn, 1 << order);
        Some(Self { pa: (pfn as u64) << 12, len: len as usize })
    }
    /// `bytes` copied into a new buffer.
    pub fn with(bytes: &[u8]) -> Option<Self> {
        let d = Self::new(bytes.len() as u64)?;
        d.bytes().copy_from_slice(bytes);
        Some(d)
    }
    pub fn addr(&self) -> u64 { self.pa }
    pub fn len(&self) -> usize { self.len }
    #[allow(clippy::mut_from_ref)]
    pub fn bytes(&self) -> &mut [u8] { unsafe { core::slice::from_raw_parts_mut(p2v(self.pa) as *mut u8, self.len) } }
    pub fn rd32(&self, off: u64) -> u32 {
        let v = unsafe { core::ptr::read_volatile((p2v(self.pa) + off) as *const u32) };
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        v
    }
    pub fn wr32(&self, off: u64, v: u32) {
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        unsafe { core::ptr::write_volatile((p2v(self.pa) + off) as *mut u32, v) }
    }
}

/// The CPU view of any bus address (the mock GPU reads what the driver hands it).
#[allow(clippy::mut_from_ref)]
pub fn phys(pa: u64, len: usize) -> &'static mut [u8] { unsafe { core::slice::from_raw_parts_mut(p2v(pa) as *mut u8, len) } }
