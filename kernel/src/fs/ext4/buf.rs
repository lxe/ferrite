//! Block buffers, contiguous DMA runs, LRU block cache, and on-disk ext4 metadata structs.
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use crate::errno::*;
use crate::mm::{frame, p2v};
use super::*;

pub(super) struct BlockBuf {
    pub(super) pfn: usize,
    pub(super) len: u16,
}

impl BlockBuf {
    #[inline]
    pub(super) fn from_slice(data: &[u8]) -> KResult<Self> {
        debug_assert!(data.len() <= 4096);
        let pfn = frame::alloc_page().ok_or(ENOMEM)?;
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), p2v((pfn as u64) << 12) as *mut u8, data.len());
        }
        Ok(Self { pfn, len: data.len() as u16 })
    }
    #[inline]
    pub(super) fn new_uninit(len: usize) -> KResult<Self> {
        debug_assert!(len <= 4096);
        let pfn = frame::alloc_page().ok_or(ENOMEM)?;
        Ok(Self { pfn, len: len as u16 })
    }
    #[inline]
    pub(super) fn from_pfn(pfn: usize, len: usize) -> Self {
        debug_assert!(len <= 4096);
        Self { pfn, len: len as u16 }
    }
    #[inline]
    pub(super) fn as_slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(p2v((self.pfn as u64) << 12) as *const u8, self.len as usize) }
    }
    #[inline]
    pub(super) fn as_mut_slice_unique(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(p2v((self.pfn as u64) << 12) as *mut u8, self.len as usize) }
    }
}

impl core::ops::Deref for BlockBuf {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] { self.as_slice() }
}

impl Clone for BlockBuf {
    #[inline]
    fn clone(&self) -> Self {
        frame::get(self.pfn);
        Self { pfn: self.pfn, len: self.len }
    }
}

impl Drop for BlockBuf {
    #[inline]
    fn drop(&mut self) {
        frame::put(self.pfn);
    }
}

/// Uninitialized contiguous physical-page staging buffer (up to 256 KiB) for
/// NVMe/user I/O where every byte is overwritten before reading (skips `rep stosb`).
pub(super) struct RawChunk {
    pub(super) pfn: usize,
    pub(super) order: usize,
    pub(super) len: usize,
}

impl RawChunk {
    pub(super) fn new(len: usize) -> KResult<Self> {
        let pages = len.div_ceil(4096).max(1);
        let order = pages.next_power_of_two().trailing_zeros() as usize;
        let pfn = frame::alloc_pages(order).ok_or(ENOMEM)?;
        Ok(Self { pfn, order, len })
    }
    #[inline]
    pub(super) fn phys(&self) -> u64 { (self.pfn as u64) << 12 }
    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(p2v((self.pfn as u64) << 12) as *mut u8, self.len) }
    }
}

impl Drop for RawChunk {
    fn drop(&mut self) {
        frame::free_pages(self.pfn, self.order);
    }
}

/// Refcounted physically contiguous multi-page block run (`count` x 4 KiB frames).
/// Eliminates per-4K BTreeMap inserts and refcount churn on multi-megabyte sequential I/O.
pub(super) struct ContigRun {
    pub(super) base_pfn: usize,
    pub(super) count: usize,
}

impl Drop for ContigRun {
    fn drop(&mut self) {
        let mut batch = frame::FreeBatch::new();
        for i in 0..self.count {
            batch.put(self.base_pfn + i);
        }
        batch.flush();
    }
}

#[derive(Clone)]
pub(super) struct RunSlice {
    pub(super) run: Arc<ContigRun>,
    pub(super) off: usize,
    pub(super) len: usize,
}

impl RunSlice {
    #[inline] pub(super) fn pfn(&self) -> usize { self.run.base_pfn + self.off }
    #[inline] pub(super) fn pfn_at(&self, delta: usize) -> usize { self.run.base_pfn + self.off + delta }
    #[inline] pub(super) fn page_slice(&self, delta: usize) -> &[u8] {
        unsafe { core::slice::from_raw_parts(p2v((self.pfn_at(delta) as u64) << 12) as *const u8, 4096) }
    }
    #[inline] pub(super) fn clone_block(&self, delta: usize) -> BlockBuf {
        let p = self.pfn_at(delta);
        frame::get(p);
        BlockBuf::from_pfn(p, 4096)
    }
}

#[inline]
pub(super) fn runs_get(runs: &BTreeMap<u64, RunSlice>, blk: u64) -> Option<(&RunSlice, usize)> {
    let (&s, rs) = runs.range(..=blk).next_back()?;
    let delta = (blk - s) as usize;
    (delta < rs.len).then_some((rs, delta))
}

pub(super) fn runs_punch(runs: &mut BTreeMap<u64, RunSlice>, cut_s: u64, cut_len: u64) -> usize {
    if runs.is_empty() || cut_len == 0 { return 0; }
    let cut_e = cut_s.saturating_add(cut_len);
    let first = runs.range(..=cut_s).next_back().map(|(&s, _)| s).unwrap_or(cut_s);
    let mut keys: Vec<u64> = Vec::new();
    for (&s, rs) in runs.range(first..cut_e) {
        if s + rs.len as u64 > cut_s {
            keys.push(s);
        }
    }
    if keys.is_empty() { return 0; }
    let mut removed = 0usize;
    for s in keys {
        let Some(rs) = runs.remove(&s) else { continue };
        let e = s + rs.len as u64;
        let ov_s = s.max(cut_s);
        let ov_e = e.min(cut_e);
        removed += (ov_e - ov_s) as usize;
        if s < cut_s {
            let left_len = (cut_s - s) as usize;
            runs.insert(s, RunSlice { run: rs.run.clone(), off: rs.off, len: left_len });
        }
        if e > cut_e {
            let right_off = rs.off + (cut_e - s) as usize;
            let right_len = (e - cut_e) as usize;
            runs.insert(cut_e, RunSlice { run: rs.run, off: right_off, len: right_len });
        }
    }
    removed
}

pub(super) fn runs_overlay(runs: &BTreeMap<u64, RunSlice>, start_blk: u64, nblks: usize, dst: &mut [u8]) {
    if runs.is_empty() || nblks == 0 { return; }
    let end_blk = start_blk + nblks as u64;
    let first = runs.range(..=start_blk).next_back().map(|(&s, _)| s).unwrap_or(start_blk);
    for (&s, rs) in runs.range(first..end_blk) {
        let e = s + rs.len as u64;
        if e <= start_blk { continue; }
        let ov_s = s.max(start_blk);
        let ov_e = e.min(end_blk);
        let cnt = (ov_e - ov_s) as usize;
        let src_delta = (ov_s - s) as usize;
        let dst_off = ((ov_s - start_blk) as usize) * 4096;
        let src_ptr = p2v((rs.pfn_at(src_delta) as u64) << 12) as *const u8;
        unsafe {
            core::ptr::copy_nonoverlapping(src_ptr, dst.as_mut_ptr().add(dst_off), cnt * 4096);
        }
    }
}

#[derive(Default)]
pub(super) struct BlockCache {
    pub(super) map: BTreeMap<u64, BlockBuf>,
    pub(super) runs: BTreeMap<u64, RunSlice>,
    pub(super) runs_blocks: usize,
    pub(super) fifo: VecDeque<u64>,
    pub(super) runs_fifo: VecDeque<u64>,
}

#[inline]
pub(super) fn u16_le(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
#[inline]
pub(super) fn u32_le(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
#[inline]
pub(super) fn put_u16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()); }
#[inline]
pub(super) fn put_u32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
#[inline]
pub(super) fn dir_rec_len(name_len: usize) -> usize { (8 + name_len + 3) & !3 }
#[inline]
pub(super) fn current_owner() -> (u32, u32) {
    if crate::arch::gdt::percpu().current != 0 {
        let c = crate::task::current().proc.creds();
        (c.euid, c.egid)
    } else {
        (0, 0)
    }
}
#[inline]
pub(super) fn now_sec() -> i64 { (crate::time::realtime() / 1_000_000_000) as i64 }

#[derive(Clone, Copy)]
pub(super) struct GroupDesc {
    pub(super) block_bitmap: u64,
    pub(super) inode_bitmap: u64,
    pub(super) inode_table: u64,
    pub(super) free_blocks: u32,
    pub(super) free_inodes: u32,
    pub(super) used_dirs: u32,
    pub(super) flags: u16,
    pub(super) itable_unused: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Extent {
    pub(super) ee_block: u32,
    pub(super) ee_len_raw: u16, // > 32768 means unwritten
    pub(super) ee_start: u64,
}

impl Extent {
    #[inline]
    pub(super) fn unwritten(self) -> bool { self.ee_len_raw > 32768 }
    #[inline]
    pub(super) fn len(self) -> u32 {
        if self.unwritten() { (self.ee_len_raw - 32768) as u32 } else { self.ee_len_raw as u32 }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ExtentIdx {
    pub(super) ei_block: u32,
    pub(super) ei_leaf: u64,
}

pub(super) fn init_empty_extent_root(i_block: &mut [u8; 60]) {
    i_block.fill(0);
    put_u16(i_block, 0, EXT4_EH_MAGIC);
    put_u16(i_block, 2, 0); // eh_entries
    put_u16(i_block, 4, 4); // eh_max
    put_u16(i_block, 6, 0); // eh_depth
    put_u32(i_block, 8, 0); // eh_generation
}

pub(super) fn parse_leaf_extents(buf: &[u8]) -> KResult<Vec<Extent>> {
    if buf.len() < 12 || u16_le(buf, 0) != EXT4_EH_MAGIC || u16_le(buf, 6) != 0 {
        return Err(EIO);
    }
    let entries = u16_le(buf, 2) as usize;
    if 12 + entries * 12 > buf.len() { return Err(EIO); }
    let mut out = Vec::with_capacity(entries + 1);
    for i in 0..entries {
        let o = 12 + i * 12;
        let ee_block = u32_le(buf, o);
        let ee_len_raw = u16_le(buf, o + 4);
        let start_hi = u16_le(buf, o + 6) as u64;
        let start_lo = u32_le(buf, o + 8) as u64;
        out.push(Extent { ee_block, ee_len_raw, ee_start: (start_hi << 32) | start_lo });
    }
    Ok(out)
}

pub(super) fn write_leaf_extents(buf: &mut [u8], exts: &[Extent], max_entries: u16) {
    buf.fill(0);
    put_u16(buf, 0, EXT4_EH_MAGIC);
    put_u16(buf, 2, exts.len() as u16);
    put_u16(buf, 4, max_entries);
    put_u16(buf, 6, 0);
    put_u32(buf, 8, 0);
    for (i, e) in exts.iter().enumerate() {
        let o = 12 + i * 12;
        put_u32(buf, o, e.ee_block);
        put_u16(buf, o + 4, e.ee_len_raw);
        put_u16(buf, o + 6, ((e.ee_start >> 32) & 0xffff) as u16);
        put_u32(buf, o + 8, (e.ee_start & 0xffff_ffff) as u32);
    }
}

pub(super) fn parse_index_entries(buf: &[u8]) -> KResult<Vec<ExtentIdx>> {
    if buf.len() < 12 || u16_le(buf, 0) != EXT4_EH_MAGIC { return Err(EIO); }
    let entries = u16_le(buf, 2) as usize;
    if 12 + entries * 12 > buf.len() { return Err(EIO); }
    let mut out = Vec::with_capacity(entries + 1);
    for i in 0..entries {
        let o = 12 + i * 12;
        let ei_block = u32_le(buf, o);
        let leaf_lo = u32_le(buf, o + 4) as u64;
        let leaf_hi = u16_le(buf, o + 8) as u64;
        out.push(ExtentIdx { ei_block, ei_leaf: (leaf_hi << 32) | leaf_lo });
    }
    Ok(out)
}

pub(super) fn write_index_entries(buf: &mut [u8], idxs: &[ExtentIdx], max_entries: u16, depth: u16) {
    buf.fill(0);
    put_u16(buf, 0, EXT4_EH_MAGIC);
    put_u16(buf, 2, idxs.len() as u16);
    put_u16(buf, 4, max_entries);
    put_u16(buf, 6, depth);
    put_u32(buf, 8, 0);
    for (i, e) in idxs.iter().enumerate() {
        let o = 12 + i * 12;
        put_u32(buf, o, e.ei_block);
        put_u32(buf, o + 4, (e.ei_leaf & 0xffff_ffff) as u32);
        put_u16(buf, o + 8, ((e.ei_leaf >> 32) & 0xffff) as u16);
        put_u16(buf, o + 10, 0);
    }
}

pub(super) fn merge_or_insert_extent(exts: &mut Vec<Extent>, new_ext: Extent) {
    let ins = exts.partition_point(|e| e.ee_block < new_ext.ee_block);
    // Try merging with preceding extent
    if ins > 0 {
        let prev = exts[ins - 1];
        if !prev.unwritten()
            && prev.ee_block.saturating_add(prev.len()) == new_ext.ee_block
            && prev.ee_start.saturating_add(prev.len() as u64) == new_ext.ee_start
            && prev.len() + new_ext.len() <= EXT4_MAX_INIT_EXTENT
        {
            exts[ins - 1].ee_len_raw = (prev.len() + new_ext.len()) as u16;
            // Also check if this bridges cleanly into `exts[ins]`
            if ins < exts.len() {
                let merged = exts[ins - 1];
                let next = exts[ins];
                if !next.unwritten()
                    && merged.ee_block.saturating_add(merged.len()) == next.ee_block
                    && merged.ee_start.saturating_add(merged.len() as u64) == next.ee_start
                    && merged.len() + next.len() <= EXT4_MAX_INIT_EXTENT
                {
                    exts[ins - 1].ee_len_raw = (merged.len() + next.len()) as u16;
                    exts.remove(ins);
                }
            }
            return;
        }
    }
    // Try merging with following extent
    if ins < exts.len() {
        let next = exts[ins];
        if !next.unwritten()
            && new_ext.ee_block.saturating_add(new_ext.len()) == next.ee_block
            && new_ext.ee_start.saturating_add(new_ext.len() as u64) == next.ee_start
            && new_ext.len() + next.len() <= EXT4_MAX_INIT_EXTENT
        {
            exts[ins].ee_block = new_ext.ee_block;
            exts[ins].ee_start = new_ext.ee_start;
            exts[ins].ee_len_raw = (new_ext.len() + next.len()) as u16;
            return;
        }
    }
    exts.insert(ins, new_ext);
}

#[derive(Default)]
pub(super) struct TxState {
    pub(super) op_active: bool,
    pub(super) op_dirty: BTreeMap<u64, Vec<u8>>,
    pub(super) op_freed: Vec<u64>,
    pub(super) pending_dirty: BTreeMap<u64, Vec<u8>>,
    pub(super) pending_freed: BTreeSet<u64>,
    pub(super) pending_since_ns: u64,
    pub(super) dirty_data: BTreeMap<u64, BlockBuf>,
    pub(super) dirty_runs: BTreeMap<u64, RunSlice>,
    pub(super) dirty_runs_blocks: usize,
    pub(super) committed_meta: BTreeMap<u64, BlockBuf>,
}

