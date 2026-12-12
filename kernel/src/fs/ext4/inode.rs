//! `Ext4Inode` and its VFS `Inode` implementation (cached reads/writes,
//! extent mapping, directory lookups/mutations, hardlinks/symlinks, fsync).
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{
    DirEntry, File, Inode, IoBuf, IoSrc, Stat,
    S_IFDIR, S_IFLNK, S_IFMT, S_IFREG,
};
use crate::mm::{frame, p2v};
use crate::sync::{RawRwLock, RawSpinLock, SleepMutex};
use super::buf::*;
use super::*;

#[derive(Clone)]
pub(super) struct InodeMeta {
    pub(super) mode: u32,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) nlink: u32,
    pub(super) size: u64,
    pub(super) blocks: u64,
    pub(super) flags: u32,
    pub(super) atime: i64,
    pub(super) mtime: i64,
    pub(super) ctime: i64,
    pub(super) i_block: [u8; 60],
}

pub(crate) struct Ext4Inode {
    pub(super) fs: Arc<Ext4Fs>,
    pub(super) ino: u32,
    pub(super) inner: RawSpinLock<InodeMeta>,
    pub(super) pages: RawRwLock<BTreeMap<u64, usize>>,
    /// Per-directory positive + negative dentry cache (`name -> Some(ino) | None`).
    pub(super) dentries: RawRwLock<BTreeMap<Vec<u8>, Option<u32>>>,
    /// True when `dentries` holds every live child of this directory (set on freshly
    /// created empty directories, cleared if `dentries` ever evicts on overflow).
    pub(super) dir_complete: AtomicBool,
    /// Serializes cold 256 KiB readahead per-inode so concurrent threads faulting
    /// on the same file don't issue overlapping duplicate NVMe reads.
    pub(super) ra_lock: SleepMutex<()>,
    /// Generation of the most recent uncommitted mutation on this inode.
    pub(super) dirty_gen: AtomicU64,
}

impl Drop for Ext4Inode {
    fn drop(&mut self) {
        for &pfn in self.pages.get_mut().values() {
            frame::put(pfn);
        }
    }
}

impl Ext4Inode {
    /// Zero-Arc-clone fast path walk over cached ext4 dentries & inodes.
    /// Returns `Ok(Some(r))` on hit, `Err(ENOENT/ENOTDIR/ENAMETOOLONG)` on cached error,
    /// or `Ok(None)` to fall back to standard VFS resolve (dentry miss, symlink, mountpoint).
    pub(crate) fn walk_fast<R>(&self, mut rest: &[u8], follow: bool, mut depth: u8, f: impl FnOnce(&Arc<Ext4Inode>) -> R) -> KResult<Option<R>> {
        let inodes = self.fs.inodes.read();
        let mut dir: &Ext4Inode = self;
        loop {
            if depth == 0 { return Ok(None); }
            let end = rest.iter().position(|&c| c == b'/').unwrap_or(rest.len());
            let comp = &rest[..end];
            if comp.is_empty() || comp == b"." || comp == b".." { return Ok(None); }
            if comp.len() > 255 { return Err(ENAMETOOLONG); }
            let cached = match dir.dentries.read().get(comp) {
                Some(&v) => v,
                None if dir.dir_complete.load(Ordering::Acquire) => return Err(ENOENT),
                None => return Ok(None),
            };
            let Some(child_ino) = cached else { return Err(ENOENT); };
            let Some(child) = inodes.get(&child_ino) else { return Ok(None); };
            // Fall back if crossing a mountpoint (e.g. /proc, /dev, /tmp, /sys)
            let ptr = Arc::as_ptr(child) as *const u8 as usize;
            if crate::fs::is_mountpoint_ptr(ptr) { return Ok(None); }
            let kind = child.inner.lock().mode & S_IFMT;
            let at_end = end == rest.len();
            if at_end {
                if follow && kind == S_IFLNK { return Ok(None); }
                return Ok(Some(f(child)));
            }
            if kind == S_IFDIR {
                dir = child;
                rest = &rest[end + 1..];
                depth -= 1;
            } else if kind == S_IFLNK {
                return Ok(None);
            } else {
                return Err(ENOTDIR);
            }
        }
    }

    #[inline]
    fn meta_copy(&self) -> InodeMeta { self.inner.lock().clone() }

    #[inline]
    fn mark_dirty(&self) {
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);
    }

    #[inline]
    fn dentry_set(&self, name: &[u8], val: Option<u32>) {
        let mut d = self.dentries.write();
        if let Some(slot) = d.get_mut(name) {
            *slot = val;
            return;
        }
        if d.len() >= DENTRY_CACHE_MAX {
            self.dir_complete.store(false, Ordering::Release);
            d.clear();
        }
        d.insert(name.to_vec(), val);
    }

    #[inline]
    fn dentry_remove(&self, name: &[u8]) {
        self.dentries.write().remove(name);
    }

    /// Remove `name` from the dentry cache when `dir_complete` is true (absence already
    /// proves ENOENT with zero heap allocation), else record a negative `None` entry.
    #[inline]
    fn dentry_remove_or_neg(&self, name: &[u8]) {
        if self.dir_complete.load(Ordering::Acquire) {
            self.dentries.write().remove(name);
        } else {
            self.dentry_set(name, None);
        }
    }

    fn resolve_block_from(&self, flags: u32, i_block: &[u8; 60], lblock: u32) -> KResult<Option<u64>> {
        Ok(self.resolve_run_from(flags, i_block, lblock, 1)?.map(|(p, _)| p))
    }

    /// Resolve `lblock` and return `(phys_block, contiguous_blocks)` clamped to `max_blks`.
    fn resolve_run_from(&self, flags: u32, i_block: &[u8; 60], lblock: u32, max_blks: u32) -> KResult<Option<(u64, u32)>> {
        if (flags & EXT4_EXTENTS_FL) != 0 {
            self.resolve_extent_run(i_block, lblock, max_blks)
        } else if (lblock as usize) < 12 {
            let b = u32_le(i_block, (lblock as usize) * 4) as u64;
            Ok(if b == 0 { None } else { Some((b, 1)) })
        } else {
            Err(EOPNOTSUPP)
        }
    }

    /// Iterative descent through the ext4 extent tree (`eh_magic == 0xF30A`),
    /// returning `(phys_start, contiguous_run_len)` clamped to `max_blks`.
    /// Zero heap allocations at every tree depth.
    fn resolve_extent_run(&self, root_block: &[u8; 60], lblock: u32, max_blks: u32) -> KResult<Option<(u64, u32)>> {
        let mut owned: Option<BlockBuf> = None;
        loop {
            let node_buf: &[u8] = owned.as_deref().unwrap_or(root_block);
            if node_buf.len() < 12 { return Err(EIO); }
            let magic = u16_le(node_buf, 0);
            let entries = u16_le(node_buf, 2) as usize;
            let depth = u16_le(node_buf, 6);
            if magic != EXT4_EH_MAGIC { return Err(EIO); }
            if entries == 0 { return Ok(None); }
            if 12 + entries * 12 > node_buf.len() { return Err(EIO); }

            if depth == 0 {
                let mut lo = 0usize;
                let mut hi = entries;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let off = 12 + mid * 12;
                    let ee_block = u32_le(node_buf, off);
                    let raw_len = u16_le(node_buf, off + 4);
                    let unwritten = raw_len > 32768;
                    let len = if unwritten { (raw_len - 32768) as u32 } else { raw_len as u32 };
                    if lblock < ee_block {
                        hi = mid;
                    } else if lblock >= ee_block.saturating_add(len) {
                        lo = mid + 1;
                    } else {
                        if unwritten { return Ok(None); }
                        let start_hi = u16_le(node_buf, off + 6) as u64;
                        let start_lo = u32_le(node_buf, off + 8) as u64;
                        let phys = (start_hi << 32) | start_lo;
                        let delta = lblock - ee_block;
                        let avail = (len - delta).min(max_blks.max(1));
                        return Ok(Some((phys + delta as u64, avail)));
                    }
                }
                return Ok(None);
            }

            // Internal index node: find largest `ei_block <= lblock`
            let mut chosen: Option<usize> = None;
            let mut lo = 0usize;
            let mut hi = entries;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let ei_block = u32_le(node_buf, 12 + mid * 12);
                if ei_block <= lblock {
                    chosen = Some(mid);
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let Some(idx) = chosen else { return Ok(None) };
            let off = 12 + idx * 12;
            let leaf_lo = u32_le(node_buf, off + 4) as u64;
            let leaf_hi = u16_le(node_buf, off + 8) as u64;
            let child_blk = (leaf_hi << 32) | leaf_lo;
            owned = Some(self.fs.read_block(child_blk)?);
        }
    }

    /// Recursive B-tree insert into an external extent block (`blk` at `depth`).
    /// Returns `(min_lblock_of_subtree, Option<new_right_sibling_index>)`.
    fn insert_into_extent_block_locked(
        &self,
        blk: u64,
        depth: u16,
        new_ext: Extent,
        meta: &mut InodeMeta,
    ) -> KResult<(u32, Option<ExtentIdx>)> {
        let max_entries = (self.fs.block_size - 12) / 12;
        if depth == 0 {
            let raw_leaf = self.fs.read_block(blk)?;
            let mut exts = parse_leaf_extents(&raw_leaf)?;
            merge_or_insert_extent(&mut exts, new_ext);
            if exts.len() <= max_entries {
                let mut leaf_buf = vec![0u8; self.fs.block_size];
                write_leaf_extents(&mut leaf_buf, &exts, max_entries as u16);
                self.fs.write_block(blk, &leaf_buf)?;
                return Ok((exts[0].ee_block, None));
            }
            let mid = exts.len() / 2;
            let right = exts.split_off(mid);
            let (new_leaf_blk, _) = self.fs.alloc_blocks(1)?;
            let mut left_buf = vec![0u8; self.fs.block_size];
            let mut right_buf = vec![0u8; self.fs.block_size];
            write_leaf_extents(&mut left_buf, &exts, max_entries as u16);
            write_leaf_extents(&mut right_buf, &right, max_entries as u16);
            if let Err(e) = self.fs.write_block(new_leaf_blk, &right_buf) {
                let _ = self.fs.free_blocks(new_leaf_blk, 1);
                return Err(e);
            }
            self.fs.write_block(blk, &left_buf)?;
            meta.blocks += self.fs.sectors_per_block();
            return Ok((
                exts[0].ee_block,
                Some(ExtentIdx { ei_block: right[0].ee_block, ei_leaf: new_leaf_blk }),
            ));
        }

        let raw_idx = self.fs.read_block(blk)?;
        let mut idxs = parse_index_entries(&raw_idx)?;
        if idxs.is_empty() { return Err(EIO); }
        let mut ci = 0usize;
        for (i, e) in idxs.iter().enumerate() {
            if e.ei_block <= new_ext.ee_block { ci = i; } else { break; }
        }
        let (child_min, split) =
            self.insert_into_extent_block_locked(idxs[ci].ei_leaf, depth - 1, new_ext, meta)?;
        let mut dirty = false;
        if idxs[ci].ei_block != child_min {
            idxs[ci].ei_block = child_min;
            dirty = true;
        }
        if let Some(right_idx) = split {
            idxs.insert(ci + 1, right_idx);
            dirty = true;
        }
        if !dirty {
            return Ok((idxs[0].ei_block, None));
        }
        if idxs.len() <= max_entries {
            let mut idx_buf = vec![0u8; self.fs.block_size];
            write_index_entries(&mut idx_buf, &idxs, max_entries as u16, depth);
            self.fs.write_block(blk, &idx_buf)?;
            return Ok((idxs[0].ei_block, None));
        }
        let mid = idxs.len() / 2;
        let right = idxs.split_off(mid);
        let (new_idx_blk, _) = self.fs.alloc_blocks(1)?;
        let mut left_buf = vec![0u8; self.fs.block_size];
        let mut right_buf = vec![0u8; self.fs.block_size];
        write_index_entries(&mut left_buf, &idxs, max_entries as u16, depth);
        write_index_entries(&mut right_buf, &right, max_entries as u16, depth);
        if let Err(e) = self.fs.write_block(new_idx_blk, &right_buf) {
            let _ = self.fs.free_blocks(new_idx_blk, 1);
            return Err(e);
        }
        self.fs.write_block(blk, &left_buf)?;
        meta.blocks += self.fs.sectors_per_block();
        Ok((
            idxs[0].ei_block,
            Some(ExtentIdx { ei_block: right[0].ei_block, ei_leaf: new_idx_blk }),
        ))
    }

    /// Insert `(lblock, pblock, count)` into `meta`'s extent tree (caller holds `fs.meta_lock`).
    /// Supports full multi-depth ext4 extent B-tree insertion, splits, and root promotion (`eh_depth` 0..=5).
    fn insert_extent_locked(&self, meta: &mut InodeMeta, lblock: u32, pblock: u64, count: u16) -> KResult<()> {
        if (meta.flags & EXT4_EXTENTS_FL) == 0 {
            if meta.blocks == 0 {
                init_empty_extent_root(&mut meta.i_block);
                meta.flags |= EXT4_EXTENTS_FL;
            } else {
                return Err(EOPNOTSUPP);
            }
        }
        let magic = u16_le(&meta.i_block, 0);
        if magic != EXT4_EH_MAGIC { return Err(EIO); }
        let depth = u16_le(&meta.i_block, 6);
        let new_ext = Extent { ee_block: lblock, ee_len_raw: count, ee_start: pblock };
        let max_entries = (self.fs.block_size - 12) / 12;

        if depth == 0 {
            let mut exts = parse_leaf_extents(&meta.i_block)?;
            merge_or_insert_extent(&mut exts, new_ext);
            if exts.len() <= 4 {
                write_leaf_extents(&mut meta.i_block, &exts, 4);
                return Ok(());
            }
            // Promote depth 0 -> depth 1: move all 5 extents into a newly allocated leaf block
            let (leaf_blk, _) = self.fs.alloc_blocks(1)?;
            let mut leaf_buf = vec![0u8; self.fs.block_size];
            write_leaf_extents(&mut leaf_buf, &exts, max_entries as u16);
            if let Err(e) = self.fs.write_block(leaf_blk, &leaf_buf) {
                let _ = self.fs.free_blocks(leaf_blk, 1);
                return Err(e);
            }
            meta.blocks += self.fs.sectors_per_block();
            let idx = [ExtentIdx { ei_block: exts[0].ee_block, ei_leaf: leaf_blk }];
            write_index_entries(&mut meta.i_block, &idx, 4, 1);
            return Ok(());
        }

        let mut idxs = parse_index_entries(&meta.i_block)?;
        if idxs.is_empty() { return Err(EIO); }
        let mut ci = 0usize;
        for (i, e) in idxs.iter().enumerate() {
            if e.ei_block <= lblock { ci = i; } else { break; }
        }
        let (child_min, split) =
            self.insert_into_extent_block_locked(idxs[ci].ei_leaf, depth - 1, new_ext, meta)?;
        let mut dirty = false;
        if idxs[ci].ei_block != child_min {
            idxs[ci].ei_block = child_min;
            dirty = true;
        }
        if let Some(right_idx) = split {
            idxs.insert(ci + 1, right_idx);
            dirty = true;
        }
        if !dirty {
            return Ok(());
        }
        if idxs.len() <= 4 {
            write_index_entries(&mut meta.i_block, &idxs, 4, depth);
            return Ok(());
        }
        // Root index full (>4 entries): promote tree depth -> depth + 1 (ext4 max depth 5)
        if depth >= 5 { return Err(EFBIG); }
        let (child_blk, _) = self.fs.alloc_blocks(1)?;
        let mut child_buf = vec![0u8; self.fs.block_size];
        write_index_entries(&mut child_buf, &idxs, max_entries as u16, depth);
        if let Err(e) = self.fs.write_block(child_blk, &child_buf) {
            let _ = self.fs.free_blocks(child_blk, 1);
            return Err(e);
        }
        meta.blocks += self.fs.sectors_per_block();
        let root_idx = [ExtentIdx { ei_block: idxs[0].ei_block, ei_leaf: child_blk }];
        write_index_entries(&mut meta.i_block, &root_idx, 4, depth + 1);
        Ok(())
    }

    fn free_all_extents_locked(&self, meta: &mut InodeMeta) -> KResult<()> {
        if (meta.flags & EXT4_EXTENTS_FL) != 0 {
            if u16_le(&meta.i_block, 0) == EXT4_EH_MAGIC {
                self.fs.free_extent_node(&meta.i_block)?;
            }
        } else {
            for i in 0..12 {
                let b = u32_le(&meta.i_block, i * 4) as u64;
                if b != 0 {
                    let _ = self.fs.free_blocks(b, 1);
                }
            }
        }
        init_empty_extent_root(&mut meta.i_block);
        meta.flags |= EXT4_EXTENTS_FL;
        meta.blocks = 0;
        Ok(())
    }

    fn clear_all_pages(&self) {
        let mut pages = self.pages.write();
        for &pfn in pages.values() {
            frame::put(pfn);
        }
        pages.clear();
    }

    fn sync_pages_write(&self, off: u64, data: &[u8]) {
        if data.is_empty() { return; }
        let pages = self.pages.read();
        if pages.is_empty() { return; }
        let mut done = 0usize;
        while done < data.len() {
            let cur = off + done as u64;
            let pg = cur / 4096;
            let in_pg = (cur % 4096) as usize;
            let take = (data.len() - done).min(4096 - in_pg);
            if let Some(&pfn) = pages.get(&pg) {
                let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
                dst[in_pg..in_pg + take].copy_from_slice(&data[done..done + take]);
            }
            done += take;
        }
    }

    fn trim_pages_to(&self, new_len: u64) {
        let mut pages = self.pages.write();
        let keep_pages = new_len.div_ceil(4096);
        let to_remove: Vec<u64> = pages.keys().copied().filter(|&k| k >= keep_pages).collect();
        for k in to_remove {
            if let Some(pfn) = pages.remove(&k) {
                frame::put(pfn);
            }
        }
        let rem = (new_len % 4096) as usize;
        if rem != 0 {
            if let Some(&pfn) = pages.get(&(new_len / 4096)) {
                let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
                dst[rem..].fill(0);
            }
        }
    }

    fn read_slice(&self, off: u64, dst: &mut [u8]) -> KResult<usize> {
        let (size, flags, i_block) = {
            let m = self.inner.lock();
            (m.size, m.flags, m.i_block)
        };
        if off >= size || dst.is_empty() { return Ok(0); }
        let want = dst.len().min((size - off) as usize);
        let bs = self.fs.block_size;
        let max_io_blks = ((256 * 1024) / bs).max(1) as u32;
        let mut done = 0usize;
        while done < want {
            let cur = off + done as u64;
            let lblock = (cur / bs as u64) as u32;
            let in_blk = (cur % bs as u64) as usize;
            let rem = want - done;

            if in_blk == 0 && rem >= bs {
                let want_blks = (rem / bs).min(max_io_blks as usize) as u32;
                match self.resolve_run_from(flags, &i_block, lblock, want_blks)? {
                    Some((pblk, run)) if run > 1 => {
                        let nblks = run as usize;
                        // Fast path: check if the whole run is already in block cache (one read lock)
                        let all_cached = {
                            let c = self.fs.cache.read();
                            let mut hit = true;
                            for i in 0..nblks {
                                if let Some(b) = c.map.get(&(pblk + i as u64)) {
                                    dst[done + i * bs..done + (i + 1) * bs].copy_from_slice(b);
                                } else {
                                    hit = false;
                                    break;
                                }
                            }
                            hit
                        };
                        let bytes = nblks * bs;
                        if !all_cached {
                            self.fs.read_bytes_raw(pblk * bs as u64, &mut dst[done..done + bytes])?;
                            self.fs.overlay_dirty_data(pblk, nblks, &mut dst[done..done + bytes]);
                            let mut bufs: Vec<BlockBuf> = Vec::with_capacity(nblks);
                            for i in 0..nblks {
                                bufs.push(BlockBuf::from_slice(&dst[done + i * bs..done + (i + 1) * bs])?);
                            }
                            let mut c = self.fs.cache.write();
                            for (i, b) in bufs.into_iter().enumerate() {
                                self.fs.cache_insert_locked(&mut c, pblk + i as u64, b);
                            }
                        }
                        done += bytes;
                        continue;
                    }
                    Some((pblk, _)) => {
                        let b = self.fs.read_block(pblk)?;
                        dst[done..done + bs].copy_from_slice(&b);
                        done += bs;
                        continue;
                    }
                    None => {
                        dst[done..done + bs].fill(0);
                        done += bs;
                        continue;
                    }
                }
            }

            let take = rem.min(bs - in_blk);
            match self.resolve_block_from(flags, &i_block, lblock)? {
                Some(pblk) => {
                    let b = self.fs.read_block(pblk)?;
                    dst[done..done + take].copy_from_slice(&b[in_blk..in_blk + take]);
                }
                None => dst[done..done + take].fill(0),
            }
            done += take;
        }
        Ok(done)
    }

    fn scan_dir(&self) -> KResult<Vec<DirEntry>> {
        let mut out = Vec::new();
        let (size, flags, i_block) = {
            let m = self.inner.lock();
            (m.size, m.flags, m.i_block)
        };
        let bs = self.fs.block_size as u64;
        let nblks = size.div_ceil(bs);
        for lblk in 0..nblks {
            let Some(pblk) = self.resolve_block_from(flags, &i_block, lblk as u32)? else { continue };
            let b = self.fs.read_block(pblk)?;
            let mut off = 0usize;
            while off + 8 <= b.len() {
                let ino = u32_le(&b, off);
                let rec_len = u16_le(&b, off + 4) as usize;
                let name_len = b[off + 6] as usize;
                let ftype = b[off + 7];
                if rec_len < 8 || off + rec_len > b.len() { break; }
                if ino != 0 && name_len > 0 && off + 8 + name_len <= b.len() {
                    let name = b[off + 8..off + 8 + name_len].to_vec();
                    if name != b"." && name != b".." {
                        let typ = match ftype {
                            1 => DT_REG,
                            2 => DT_DIR,
                            3 => DT_CHR,
                            4 => DT_BLK,
                            5 => DT_FIFO,
                            6 => DT_SOCK,
                            7 => DT_LNK,
                            _ => DT_UNKNOWN,
                        };
                        out.push(DirEntry { ino: ino as u64, typ, name });
                    }
                }
                off += rec_len;
            }
        }
        Ok(out)
    }

    /// Find a directory entry by name using an explicit `InodeMeta` snapshot
    /// (safe mid-transaction after `dir_add_entry_locked` has mutated `meta`),
    /// returning `(child_ino, pblk, entry_off, prev_off_in_block)`.
    fn find_dir_entry_from(&self, meta: &InodeMeta, target: &[u8]) -> KResult<Option<(u32, u64, usize, Option<usize>)>> {
        let bs = self.fs.block_size as u64;
        let nblks = meta.size.div_ceil(bs);
        for lblk in 0..nblks {
            let Some(pblk) = self.resolve_block_from(meta.flags, &meta.i_block, lblk as u32)? else { continue };
            let hit = self.fs.with_block_read(pblk, |b| {
                let mut off = 0usize;
                let mut prev: Option<usize> = None;
                while off + 8 <= b.len() {
                    let ino = u32_le(b, off);
                    let rec_len = u16_le(b, off + 4) as usize;
                    let name_len = b[off + 6] as usize;
                    if rec_len < 8 || off + rec_len > b.len() { break; }
                    if ino != 0 && name_len == target.len() && off + 8 + name_len <= b.len() {
                        if &b[off + 8..off + 8 + name_len] == target {
                            return Some((ino, pblk, off, prev));
                        }
                    }
                    prev = Some(off);
                    off += rec_len;
                }
                None
            })?;
            if hit.is_some() {
                return Ok(hit);
            }
        }
        Ok(None)
    }

    /// Find a directory entry by name (including `.` or `..`), returning
    /// `(child_ino, pblk, entry_off, prev_off_in_block)`.
    fn find_dir_entry(&self, target: &[u8]) -> KResult<Option<(u32, u64, usize, Option<usize>)>> {
        let meta = self.meta_copy();
        self.find_dir_entry_from(&meta, target)
    }

    /// Unlink a single directory entry at `(pblk, entry_off, prev_off)` on disk (in place).
    fn dir_remove_entry_at(&self, pblk: u64, entry_off: usize, prev_off: Option<usize>) -> KResult<()> {
        self.fs.modify_block(pblk, |b| {
            let rec_len = u16_le(b, entry_off + 4);
            if let Some(poff) = prev_off {
                let prev_len = u16_le(b, poff + 4);
                put_u16(b, poff + 4, prev_len + rec_len);
            } else {
                put_u32(b, entry_off, 0); // zero inode, keep rec_len tiling valid
            }
            Ok(())
        })
    }

    /// Insert `(child_ino, name, ftype)` into this directory in place (caller holds `fs.meta_lock`).
    fn dir_add_entry_locked(&self, meta: &mut InodeMeta, child_ino: u32, name: &[u8], ftype: u8) -> KResult<()> {
        let bs = self.fs.block_size;
        let need = dir_rec_len(name.len());
        let nblks = meta.size.div_ceil(bs as u64);

        // Clear HTree index flag on mutation so directory stays a valid linear dir for e2fsck.
        meta.flags &= !EXT4_INDEX_FL;

        for lblk in 0..nblks {
            let Some(pblk) = self.resolve_block_from(meta.flags, &meta.i_block, lblk as u32)? else { continue };
            let inserted = self.fs.modify_block_opt(pblk, |b| {
                let mut off = 0usize;
                while off + 8 <= bs {
                    let ino = u32_le(b, off);
                    let rec_len = u16_le(b, off + 4) as usize;
                    let nlen = b[off + 6] as usize;
                    if rec_len < 8 || (rec_len & 3) != 0 || off + rec_len > bs { break; }

                    if ino == 0 && rec_len >= need {
                        put_u32(b, off, child_ino);
                        b[off + 6] = name.len() as u8;
                        b[off + 7] = ftype;
                        b[off + 8..off + 8 + name.len()].copy_from_slice(name);
                        return Ok((true, true));
                    }
                    if ino != 0 {
                        let actual = dir_rec_len(nlen);
                        let slack = rec_len.saturating_sub(actual);
                        if slack >= need {
                            put_u16(b, off + 4, actual as u16);
                            let new_off = off + actual;
                            put_u32(b, new_off, child_ino);
                            put_u16(b, new_off + 4, slack as u16);
                            b[new_off + 6] = name.len() as u8;
                            b[new_off + 7] = ftype;
                            b[new_off + 8..new_off + 8 + name.len()].copy_from_slice(name);
                            return Ok((true, true));
                        }
                    }
                    off += rec_len;
                }
                Ok((false, false))
            })?;
            if inserted {
                return Ok(());
            }
        }

        // No space in existing blocks: allocate a new directory block
        let (pblk, _) = self.fs.alloc_blocks(1)?;
        let mut b = vec![0u8; bs];
        put_u32(&mut b, 0, child_ino);
        put_u16(&mut b, 4, bs as u16);
        b[6] = name.len() as u8;
        b[7] = ftype;
        b[8..8 + name.len()].copy_from_slice(name);
        if let Err(e) = self.fs.write_block(pblk, &b) {
            let _ = self.fs.free_blocks(pblk, 1);
            return Err(e);
        }
        if let Err(e) = self.insert_extent_locked(meta, nblks as u32, pblk, 1) {
            let _ = self.fs.free_blocks(pblk, 1);
            return Err(e);
        }
        meta.blocks += self.fs.sectors_per_block();
        meta.size = (nblks + 1) * (bs as u64);
        Ok(())
    }
}

impl Inode for Ext4Inode {
    fn stat(&self) -> Stat {
        let m = self.inner.lock();
        Stat {
            dev: self.fs.dev_id,
            ino: self.ino as u64,
            mode: m.mode,
            nlink: m.nlink,
            uid: m.uid,
            gid: m.gid,
            rdev: 0,
            size: m.size,
            blksize: self.fs.block_size as u32,
            blocks: m.blocks,
            atime: (m.atime, 0),
            mtime: (m.mtime, 0),
            ctime: (m.ctime, 0),
        }
    }

    #[inline]
    fn mode(&self) -> u32 { self.inner.lock().mode }

    fn fs_magic(&self) -> u64 { EXT4_SUPER_MAGIC as u64 }

    fn fs_stats(&self) -> Option<crate::fs::FsStats> {
        let fs = &self.fs;
        let sb_blk = 1024u64 / fs.block_size as u64;
        let sb_off = (1024u64 % fs.block_size as u64) as usize;
        let blk = fs.read_block(sb_blk).ok()?;
        let sb = &blk[sb_off..sb_off + 1024];
        let bfree_lo = u32_le(sb, 12) as u64;
        let bfree_hi = if fs.is_64bit { u32_le(sb, 344) as u64 } else { 0 };
        let bfree = bfree_lo | (bfree_hi << 32);
        let ffree = u32_le(sb, 16) as u64;
        Some(crate::fs::FsStats { bsize: fs.block_size as u64, blocks: fs.blocks_count, bfree, files: fs.inodes_count as u64, ffree, read_only: fs.read_only })
    }

    fn parent(&self) -> Option<Arc<dyn Inode>> {
        if !self.is_dir() { return None; }
        let (ino, _, _, _) = self.find_dir_entry(b"..").ok()??;
        self.fs.load_inode(ino).ok().map(|n| n as Arc<dyn Inode>)
    }

    fn read_at(&self, off: u64, buf: &mut IoBuf, _file: Option<&File>) -> KResult<usize> {
        let _ps = crate::prof::span(crate::prof::P::Ext4ReadAt);
        if self.is_dir() { return Err(EISDIR); }
        let (size, flags, i_block) = {
            let m = self.inner.lock();
            (m.size, m.flags, m.i_block)
        };
        if off >= size || buf.len() == 0 { return Ok(0); }
        let want = buf.len().min((size - off) as usize);

        // Coherent path when file has active mmap pages (rare for streaming reads)
        let has_pages = !self.pages.read().is_empty();
        if has_pages {
            let mut tmp = vec![0u8; want.min(256 * 1024)];
            let mut done = 0usize;
            while done < want {
                let chunk = (want - done).min(tmp.len());
                let cur_off = off + done as u64;
                let n = self.read_slice(cur_off, &mut tmp[..chunk])?;
                if n == 0 { break; }
                {
                    let pages = self.pages.read();
                    if !pages.is_empty() {
                        let mut pos = 0usize;
                        while pos < n {
                            let abs = cur_off + pos as u64;
                            let pg = abs / 4096;
                            let in_pg = (abs % 4096) as usize;
                            let take = (n - pos).min(4096 - in_pg);
                            if let Some(&pfn) = pages.get(&pg) {
                                let src = unsafe { core::slice::from_raw_parts(p2v((pfn as u64) << 12) as *const u8, 4096) };
                                tmp[pos..pos + take].copy_from_slice(&src[in_pg..in_pg + take]);
                            }
                            pos += take;
                        }
                    }
                }
                buf.put(done, &tmp[..n])?;
                done += n;
            }
            return Ok(done);
        }

        // Fast zero-double-copy path: scan BTreeMap range once, coalesce physically
        // contiguous runs (up to 1 MiB), and copy straight to user under ONE stac/clac
        // with zero per-block refcount churn.
        static ZERO_PAGE: [u8; 4096] = [0u8; 4096];
        let bs = self.fs.block_size;
        let max_io_blks = ((1024 * 1024) / bs).max(1) as u32;
        let mut miss_buf: Vec<u8> = Vec::new();
        let mut done = 0usize;

        while done < want {
            let cur = off + done as u64;
            let lblock = (cur / bs as u64) as u32;
            let in_blk = (cur % bs as u64) as usize;
            let rem = want - done;

            if in_blk == 0 && rem >= bs {
                let want_blks = (rem / bs).min(max_io_blks as usize) as u32;
                match self.resolve_run_from(flags, &i_block, lblock, want_blks)? {
                    Some((pblk, run)) if run > 1 => {
                        let n_check = (run as usize).min(256);
                        let mut runs = [crate::mm::uaccess::CopyRun { src: core::ptr::null(), len: 0 }; 256];
                        let mut fallback_runs: Vec<(RunSlice, usize, usize)> = Vec::new();
                        let mut fallback: Vec<BlockBuf> = Vec::new();
                        enum HitState { Copied, NeedFaultRuns, NeedFault, Miss }
                        let state = {
                            let c = self.fs.cache.read();
                            let end_blk = pblk + n_check as u64;
                            // Ultra-fast extent-run hit: O(log runs) lookup for contiguous 1 MiB runs
                            let mut run_hit = false;
                            if bs == 4096 && !c.runs.is_empty() {
                                let mut cur_b = pblk;
                                let mut nruns = 0usize;
                                let first = c.runs.range(..=pblk).next_back().map(|(&s, _)| s).unwrap_or(pblk);
                                for (&s, rs) in c.runs.range(first..end_blk) {
                                    let e = s + rs.len as u64;
                                    if e <= cur_b { continue; }
                                    if s > cur_b { break; }
                                    let delta = (cur_b - s) as usize;
                                    let take = (e.min(end_blk) - cur_b) as usize;
                                    runs[nruns] = crate::mm::uaccess::CopyRun {
                                        src: p2v((rs.pfn_at(delta) as u64) << 12) as *const u8,
                                        len: take * 4096,
                                    };
                                    nruns += 1;
                                    cur_b += take as u64;
                                    if cur_b == end_blk {
                                        run_hit = true;
                                        break;
                                    }
                                }
                                if run_hit {
                                    if buf.put_runs_nofault(done, &runs[..nruns], n_check * 4096) {
                                        HitState::Copied
                                    } else {
                                        let mut cur_b = pblk;
                                        for (&s, rs) in c.runs.range(first..end_blk) {
                                            let e = s + rs.len as u64;
                                            if e <= cur_b { continue; }
                                            if s > cur_b { break; }
                                            let delta = (cur_b - s) as usize;
                                            let take = (e.min(end_blk) - cur_b) as usize;
                                            fallback_runs.push((rs.clone(), delta, take));
                                            cur_b += take as u64;
                                            if cur_b == end_blk { break; }
                                        }
                                        HitState::NeedFaultRuns
                                    }
                                } else {
                                    HitState::Miss
                                }
                            } else {
                                HitState::Miss
                            }
                        };
                        let state = if matches!(state, HitState::Miss) {
                            let c = self.fs.cache.read();
                            let mut expected = pblk;
                            let end_blk = pblk + n_check as u64;
                            let mut nruns = 0usize;
                            let mut prev_pfn = usize::MAX;
                            for (&k, b) in c.map.range(pblk..end_blk) {
                                if k != expected {
                                    break;
                                }
                                if bs == 4096 && nruns > 0 && b.pfn == prev_pfn.wrapping_add(1) {
                                    runs[nruns - 1].len += 4096;
                                } else {
                                    runs[nruns] = crate::mm::uaccess::CopyRun {
                                        src: p2v((b.pfn as u64) << 12) as *const u8,
                                        len: bs,
                                    };
                                    nruns += 1;
                                }
                                prev_pfn = b.pfn;
                                expected += 1;
                            }
                            if expected == end_blk {
                                if buf.put_runs_nofault(done, &runs[..nruns], n_check * bs) {
                                    HitState::Copied
                                } else {
                                    fallback.reserve(n_check);
                                    for (_, b) in c.map.range(pblk..end_blk) {
                                        fallback.push(b.clone());
                                    }
                                    HitState::NeedFault
                                }
                            } else {
                                HitState::Miss
                            }
                        } else {
                            state
                        };
                        match state {
                            HitState::Copied => {
                                done += n_check * bs;
                                continue;
                            }
                            HitState::NeedFaultRuns => {
                                for (rs, delta, take) in &fallback_runs {
                                    let slice = unsafe {
                                        core::slice::from_raw_parts(p2v((rs.pfn_at(*delta) as u64) << 12) as *const u8, *take * 4096)
                                    };
                                    buf.put(done, slice)?;
                                    done += *take * 4096;
                                }
                                continue;
                            }
                            HitState::NeedFault => {
                                for b in &fallback {
                                    buf.put(done, b)?;
                                    done += bs;
                                }
                                continue;
                            }
                            HitState::Miss => {}
                        }
                        // Cache miss: single contiguous NVMe read + cache insert + direct copy
                        let n_miss = n_check.min(((256 * 1024) / bs).max(1));
                        let bytes = n_miss * bs;
                        if miss_buf.len() < bytes {
                            miss_buf.resize(bytes, 0);
                        }
                        self.fs.read_bytes_raw(pblk * bs as u64, &mut miss_buf[..bytes])?;
                        self.fs.overlay_dirty_data(pblk, n_miss, &mut miss_buf[..bytes]);
                        let mut bufs: Vec<BlockBuf> = Vec::with_capacity(n_miss);
                        for i in 0..n_miss {
                            bufs.push(BlockBuf::from_slice(&miss_buf[i * bs..(i + 1) * bs])?);
                        }
                        {
                            let mut c = self.fs.cache.write();
                            for (i, b) in bufs.into_iter().enumerate() {
                                self.fs.cache_insert_locked(&mut c, pblk + i as u64, b);
                            }
                        }
                        buf.put(done, &miss_buf[..bytes])?;
                        done += bytes;
                        continue;
                    }
                    Some((pblk, _)) => {
                        let b = self.fs.read_block(pblk)?;
                        buf.put(done, &b)?;
                        done += bs;
                        continue;
                    }
                    None => {
                        let mut zrem = bs;
                        while zrem > 0 {
                            let step = zrem.min(ZERO_PAGE.len());
                            buf.put(done, &ZERO_PAGE[..step])?;
                            done += step;
                            zrem -= step;
                        }
                        continue;
                    }
                }
            }

            let take = rem.min(bs - in_blk);
            match self.resolve_block_from(flags, &i_block, lblock)? {
                Some(pblk) => {
                    let b = self.fs.read_block(pblk)?;
                    buf.put(done, &b[in_blk..in_blk + take])?;
                }
                None => {
                    let mut zrem = take;
                    while zrem > 0 {
                        let step = zrem.min(ZERO_PAGE.len());
                        buf.put(done, &ZERO_PAGE[..step])?;
                        done += step;
                        zrem -= step;
                    }
                    continue;
                }
            }
            done += take;
        }
        Ok(done)
    }

    fn write_at(&self, off: u64, src: &IoSrc, _file: Option<&File>) -> KResult<usize> {
        let _ps = crate::prof::span(crate::prof::P::Ext4WriteAt);
        if self.fs.read_only { return Err(EROFS); }
        if self.is_dir() { return Err(EISDIR); }
        let total = src.len();
        if total == 0 { return Ok(0); }

        let bs = self.fs.block_size;
        let max_io_blks = ((1024 * 1024) / bs).max(1) as u32;
        let mut written = 0usize;

        // Zero-double-copy fast path for 4 KiB-aligned full-block writes (up to 1 MiB/chunk):
        // allocate one physically contiguous `ContigRun`, copy from user ONCE, and hand
        // `RunSlice` ownership straight into `cache.runs` + `tx.dirty_runs` (2 BTreeMap
        // inserts instead of 512, 1 Arc::clone instead of 256 per-page refcount atomics).
        if bs == 4096 && (off & 4095) == 0 && total >= 4096 {
            while total - written >= 4096 {
                let want_blks = ((total - written) / 4096).min(256);
                let Some(base_pfn) = frame::alloc_contig_individual(want_blks) else {
                    break; // fragmented RAM: fall through to standard RawChunk path
                };
                let run_arc = Arc::new(ContigRun { base_pfn, count: want_blks });
                let chunk_len = want_blks * 4096;
                let dst_slice = unsafe {
                    core::slice::from_raw_parts_mut(p2v((base_pfn as u64) << 12) as *mut u8, chunk_len)
                };
                // Copy from user ONCE before acquiring meta_lock
                src.get(written, dst_slice)?;
                let chunk_off = off + written as u64;

                let _mg = self.fs.meta_lock.lock();
                self.sync_pages_write(chunk_off, dst_slice);
                let meta = self.fs.with_tx(|| {
                    let mut meta = self.meta_copy();
                    let mut meta_changed = false;
                    let mut pg_idx = 0usize;
                    while pg_idx < want_blks {
                        let lblock = ((chunk_off / 4096) as u32) + pg_idx as u32;
                        let rem_blks = (want_blks - pg_idx) as u32;
                        if let Some((pblk, run)) = self.resolve_run_from(meta.flags, &meta.i_block, lblock, rem_blks)? {
                            let n = run as usize;
                            let rs = RunSlice { run: run_arc.clone(), off: pg_idx, len: n };
                            self.fs.write_data_run_slice(pblk, rs)?;
                            pg_idx += n;
                        } else {
                            let max_run = rem_blks.min(EXT4_MAX_INIT_EXTENT);
                            let mut run_want = 1u32;
                            while run_want < max_run {
                                if self.resolve_block_from(meta.flags, &meta.i_block, lblock + run_want)?.is_some() {
                                    break;
                                }
                                run_want += 1;
                            }
                            let (pblk, got) = self.fs.alloc_blocks(run_want)?;
                            let n = got as usize;
                            let write_res: KResult<()> = (|| {
                                let rs = RunSlice { run: run_arc.clone(), off: pg_idx, len: n };
                                self.fs.write_data_run_slice(pblk, rs)?;
                                pg_idx += n;
                                self.insert_extent_locked(&mut meta, lblock, pblk, got as u16)
                            })();
                            if let Err(e) = write_res {
                                let _ = self.fs.free_blocks(pblk, got);
                                return Err(e);
                            }
                            meta.blocks += (got as u64) * self.fs.sectors_per_block();
                            meta_changed = true;
                        }
                    }
                    let now = now_sec();
                    let end_off = chunk_off + chunk_len as u64;
                    if end_off > meta.size {
                        meta.size = end_off;
                        meta_changed = true;
                    }
                    if meta.mtime != now || meta.ctime != now {
                        meta.mtime = now;
                        meta.ctime = now;
                        meta_changed = true;
                    }
                    if meta_changed {
                        self.fs.write_inode_disk(self.ino, &meta)?;
                    }
                    Ok((meta, meta_changed))
                })?;
                if meta.1 {
                    *self.inner.lock() = meta.0;
                }
                self.mark_dirty();
                drop(_mg);
                written += chunk_len;
            }
            if written == total {
                return Ok(written);
            }
        }

        let rem_total = total - written;
        let mut stack_buf = core::mem::MaybeUninit::<[u8; 4096]>::uninit();
        let mut heap_chunk: Option<RawChunk> = if rem_total > 4096 {
            Some(RawChunk::new(rem_total.min(1024 * 1024))?)
        } else {
            None
        };
        let chunk_phys_base = heap_chunk.as_ref().map(|rc| rc.phys());
        let kbuf: &mut [u8] = match heap_chunk.as_mut() {
            Some(rc) => rc.as_mut_slice(),
            None => unsafe { core::slice::from_raw_parts_mut(stack_buf.as_mut_ptr() as *mut u8, rem_total) },
        };

        while written < total {
            let chunk_len = (total - written).min(kbuf.len());
            // Copy from user/kernel source BEFORE acquiring meta_lock
            src.get(written, &mut kbuf[..chunk_len])?;
            let chunk = &kbuf[..chunk_len];
            let chunk_off = off + written as u64;

            let _mg = self.fs.meta_lock.lock();
            let meta = self.fs.with_tx(|| {
                let mut meta = self.meta_copy();
                let mut meta_changed = false;
                let mut pos = 0usize;
                while pos < chunk_len {
                    let cur_off = chunk_off + pos as u64;
                    let lblock = (cur_off / bs as u64) as u32;
                    let in_blk = (cur_off % bs as u64) as usize;
                    let rem = chunk_len - pos;

                    let want_blks = if in_blk == 0 && rem >= bs { (rem / bs).min(max_io_blks as usize) as u32 } else { 1 };
                    if let Some((pblk, run)) = self.resolve_run_from(meta.flags, &meta.i_block, lblock, want_blks)? {
                        if in_blk == 0 && rem >= bs {
                            let bytes = (run as usize) * bs;
                            self.fs.write_data_run(pblk, &chunk[pos..pos + bytes], chunk_phys_base.map(|b| b + pos as u64))?;
                            pos += bytes;
                        } else {
                            let take = rem.min(bs - in_blk);
                            let mut b = BlockBuf::from_slice(&self.fs.read_block(pblk)?)?;
                            b.as_mut_slice_unique()[in_blk..in_blk + take].copy_from_slice(&chunk[pos..pos + take]);
                            self.fs.write_data_block_buf(pblk, b)?;
                            pos += take;
                        }
                    } else {
                        // Count consecutive unallocated logical blocks covered by this chunk
                        let max_run = ((in_blk + rem + bs - 1) / bs).min(EXT4_MAX_INIT_EXTENT as usize) as u32;
                        let mut run_want = 1u32;
                        while run_want < max_run {
                            if self.resolve_block_from(meta.flags, &meta.i_block, lblock + run_want)?.is_some() {
                                break;
                            }
                            run_want += 1;
                        }
                        let (pblk, got) = self.fs.alloc_blocks(run_want)?;
                        let write_res: KResult<()> = (|| {
                            let mut bi = 0usize;
                            while bi < got as usize {
                                let cur_in = if bi == 0 { in_blk } else { 0 };
                                let cur_rem = chunk_len - pos;
                                if cur_in == 0 && cur_rem >= bs {
                                    let full_blks = (cur_rem / bs).min(got as usize - bi).min(max_io_blks as usize);
                                    let bytes = full_blks * bs;
                                    self.fs.write_data_run(pblk + bi as u64, &chunk[pos..pos + bytes], chunk_phys_base.map(|b| b + pos as u64))?;
                                    pos += bytes;
                                    bi += full_blks;
                                } else {
                                    let take = cur_rem.min(bs - cur_in);
                                    let mut b = BlockBuf::new_uninit(bs)?;
                                    let s = b.as_mut_slice_unique();
                                    if cur_in > 0 { s[..cur_in].fill(0); }
                                    s[cur_in..cur_in + take].copy_from_slice(&chunk[pos..pos + take]);
                                    if cur_in + take < bs { s[cur_in + take..].fill(0); }
                                    self.fs.write_data_block_buf(pblk + bi as u64, b)?;
                                    pos += take;
                                    bi += 1;
                                }
                            }
                            self.insert_extent_locked(&mut meta, lblock, pblk, got as u16)
                        })();
                        if let Err(e) = write_res {
                            let _ = self.fs.free_blocks(pblk, got);
                            return Err(e);
                        }
                        meta.blocks += (got as u64) * self.fs.sectors_per_block();
                        meta_changed = true;
                    }
                }

                let now = now_sec();
                let end_off = chunk_off + chunk_len as u64;
                if end_off > meta.size {
                    meta.size = end_off;
                    meta_changed = true;
                }
                if meta.mtime != now || meta.ctime != now {
                    meta.mtime = now;
                    meta.ctime = now;
                    meta_changed = true;
                }
                if meta_changed {
                    self.fs.write_inode_disk(self.ino, &meta)?;
                }
                Ok((meta, meta_changed))
            })?;
            if meta.1 {
                *self.inner.lock() = meta.0;
            }
            self.mark_dirty();
            self.sync_pages_write(chunk_off, chunk);
            drop(_mg);

            written += chunk_len;
        }
        Ok(written)
    }

    fn truncate(&self, len: u64) -> KResult<()> {
        if self.fs.read_only { return Err(EROFS); }
        if self.is_dir() { return Err(EISDIR); }
        let _mg = self.fs.meta_lock.lock();
        let (meta, cleared_all, trimmed) = self.fs.with_tx(|| {
            let mut meta = self.meta_copy();
            let now = now_sec();

            if len == 0 {
                self.free_all_extents_locked(&mut meta)?;
                meta.size = 0;
                meta.mtime = now;
                meta.ctime = now;
                self.fs.write_inode_disk(self.ino, &meta)?;
                return Ok((meta, true, false));
            }

            let mut trimmed = false;
            if len < meta.size {
                let bs = self.fs.block_size as u64;
                // Zero tail of the new last partial block if allocated (`data=ordered`)
                let tail = (len % bs) as usize;
                if tail != 0 {
                    let last_lblk = (len / bs) as u32;
                    if let Some(pblk) = self.resolve_block_from(meta.flags, &meta.i_block, last_lblk)? {
                        let mut b = self.fs.read_block(pblk)?.to_vec();
                        b[tail..].fill(0);
                        self.fs.write_data_block(pblk, &b)?;
                    }
                }
                // Trim completely unused tail extents in depth-0 trees
                let keep_blks = len.div_ceil(bs) as u32;
                if (meta.flags & EXT4_EXTENTS_FL) != 0
                    && u16_le(&meta.i_block, 0) == EXT4_EH_MAGIC
                    && u16_le(&meta.i_block, 6) == 0
                {
                    let mut exts = parse_leaf_extents(&meta.i_block)?;
                    let mut kept = Vec::with_capacity(exts.len());
                    let mut freed_blks = 0u64;
                    for mut e in exts.drain(..) {
                        if e.ee_block >= keep_blks {
                            self.fs.free_blocks(e.ee_start, e.len())?;
                            freed_blks += e.len() as u64;
                        } else if e.ee_block + e.len() > keep_blks {
                            let new_l = keep_blks - e.ee_block;
                            let drop_l = e.len() - new_l;
                            self.fs.free_blocks(e.ee_start + new_l as u64, drop_l)?;
                            freed_blks += drop_l as u64;
                            e.ee_len_raw = if e.unwritten() { (new_l + 32768) as u16 } else { new_l as u16 };
                            kept.push(e);
                        } else {
                            kept.push(e);
                        }
                    }
                    if freed_blks > 0 {
                        write_leaf_extents(&mut meta.i_block, &kept, 4);
                        meta.blocks = meta.blocks.saturating_sub(freed_blks * self.fs.sectors_per_block());
                    }
                }
                trimmed = true;
            }

            meta.size = len;
            meta.mtime = now;
            meta.ctime = now;
            self.fs.write_inode_disk(self.ino, &meta)?;
            Ok((meta, false, trimmed))
        })?;
        *self.inner.lock() = meta;
        self.mark_dirty();
        if cleared_all {
            self.clear_all_pages();
        } else if trimmed {
            self.trim_pages_to(len);
        }
        Ok(())
    }

    fn get_cached_pages(&self, start_idx: u64, req_off: usize, out: &mut [usize]) -> usize {
        let _ps = crate::prof::span(crate::prof::P::Ext4GetPage);
        let pages = self.pages.read();
        if pages.is_empty() {
            return 0;
        }
        if out.len() == 1 {
            return if let Some(&pfn) = pages.get(&start_idx) {
                frame::get(pfn);
                out[0] = pfn;
                1
            } else {
                0
            };
        }
        let end_idx = start_idx.saturating_add(out.len() as u64);
        let mut count = 0usize;
        for (&idx, &pfn) in pages.range(start_idx..end_idx) {
            out[(idx - start_idx) as usize] = pfn;
            count += 1;
        }
        if out[req_off] == 0 {
            // Faulting page is not cached: clear scratch slots without taking any frame refs.
            if count > 0 {
                out.fill(0);
            }
            return 0;
        }
        for &pfn in out.iter() {
            if pfn != 0 {
                frame::get(pfn);
            }
        }
        count
    }

    fn get_page(&self, idx: u64) -> KResult<usize> {
        let _ps = crate::prof::span(crate::prof::P::Ext4GetPage);
        if let Some(&pfn) = self.pages.read().get(&idx) {
            frame::get(pfn);
            return Ok(pfn);
        }
        let pfn = if self.fs.block_size == 4096 {
            let (size, flags, i_block) = {
                let m = self.inner.lock();
                (m.size, m.flags, m.i_block)
            };
            let byte_off = idx * 4096;
            if byte_off >= size {
                frame::alloc_zeroed().ok_or(ENOMEM)?
            } else {
                let valid = ((size - byte_off) as usize).min(4096);
                let lblock = idx as u32;
                let file_blks = size.div_ceil(4096) as u32;
                let want_ra = (file_blks.saturating_sub(lblock)).min(READAHEAD_PAGES).max(1);
                match self.resolve_run_from(flags, &i_block, lblock, want_ra)? {
                    Some((pblk, run)) => {
                        // Fast path: check dirty_data / dirty_runs / block cache before taking ra_lock
                        let cached = {
                            let tx = self.fs.tx.lock();
                            tx.dirty_data.get(&pblk).cloned()
                                .or_else(|| runs_get(&tx.dirty_runs, pblk).map(|(rs, d)| rs.clone_block(d)))
                        }.or_else(|| {
                            let c = self.fs.cache.read();
                            c.map.get(&pblk).cloned()
                                .or_else(|| runs_get(&c.runs, pblk).map(|(rs, d)| rs.clone_block(d)))
                        });
                        if let Some(blk) = cached {
                            let pfn = if valid == 4096 {
                                frame::alloc_page().ok_or(ENOMEM)?
                            } else {
                                frame::alloc_zeroed().ok_or(ENOMEM)?
                            };
                            let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
                            dst[..valid].copy_from_slice(&blk[..valid]);
                            pfn
                        } else if run > 1 {
                            // Serialize cold 256 KiB readahead per inode so concurrent threads
                            // faulting on the same shared library don't issue overlapping NVMe reads;
                            // directly populate `self.pages` so subsequent faults hit in 30 ns with zero double-copy!
                            let _ra = self.ra_lock.lock();
                            if let Some(&existing) = self.pages.read().get(&idx) {
                                frame::get(existing);
                                return Ok(existing);
                            }
                            // Zero-copy scatter-gather NVMe DMA straight into the final page-cache frames:
                            // allocates `nblks` order-0 pages from per-CPU PCP, programs NVMe PRP list directly
                            // (zero bounce-buffer copy, zero RawChunk staging copy!), overlays dirty_data if any,
                            // and inserts all pages under one `self.pages.write()` lock!
                            let nblks = (run as usize).min(READAHEAD_PAGES as usize);
                            let mut pfns = [0usize; READAHEAD_PAGES as usize];
                            let mut allocated = 0usize;
                            while allocated < nblks {
                                let pg_off = (idx + allocated as u64) * 4096;
                                if pg_off >= size { break; }
                                match frame::alloc_page() {
                                    Some(p) => { pfns[allocated] = p; allocated += 1; }
                                    None => {
                                        for &p in &pfns[..allocated] { frame::free_pages(p, 0); }
                                        return Err(ENOMEM);
                                    }
                                }
                            }
                            if allocated == 0 {
                                return Err(EIO);
                            }
                            let dev_bs = self.fs.dev.block_size() as u64;
                            let dma_res = if 4096 % dev_bs == 0 {
                                self.fs.dev.read_pages_dma((pblk * 4096) / dev_bs, &pfns[..allocated])
                            } else {
                                let mut rc = RawChunk::new(allocated * 4096)?;
                                self.fs.read_bytes_raw(pblk * 4096, rc.as_mut_slice()).map(|()| {
                                    let src = rc.as_mut_slice();
                                    for i in 0..allocated {
                                        let pdst = unsafe { core::slice::from_raw_parts_mut(p2v((pfns[i] as u64) << 12) as *mut u8, 4096) };
                                        pdst.copy_from_slice(&src[i * 4096..(i + 1) * 4096]);
                                    }
                                })
                            };
                            if let Err(e) = dma_res {
                                for &p in &pfns[..allocated] { frame::free_pages(p, 0); }
                                return Err(e);
                            }
                            // Overlay any buffered dirty_data / dirty_runs blocks directly onto their target frames
                            {
                                let tx = self.fs.tx.lock();
                                if !tx.dirty_runs.is_empty() {
                                    let end_blk = pblk + allocated as u64;
                                    let first = tx.dirty_runs.range(..=pblk).next_back().map(|(&s, _)| s).unwrap_or(pblk);
                                    for (&s, rs) in tx.dirty_runs.range(first..end_blk) {
                                        let e = s + rs.len as u64;
                                        if e <= pblk { continue; }
                                        let ov_s = s.max(pblk);
                                        let ov_e = e.min(end_blk);
                                        for blk in ov_s..ov_e {
                                            let i = (blk - pblk) as usize;
                                            let pdst = unsafe { core::slice::from_raw_parts_mut(p2v((pfns[i] as u64) << 12) as *mut u8, 4096) };
                                            pdst.copy_from_slice(rs.page_slice((blk - s) as usize));
                                        }
                                    }
                                }
                                if !tx.dirty_data.is_empty() {
                                    let end_blk = pblk + allocated as u64;
                                    for (&dblk, dbuf) in tx.dirty_data.range(pblk..end_blk) {
                                        let i = (dblk - pblk) as usize;
                                        let pdst = unsafe { core::slice::from_raw_parts_mut(p2v((pfns[i] as u64) << 12) as *mut u8, 4096) };
                                        pdst.copy_from_slice(dbuf);
                                    }
                                }
                            }
                            // Zero tail of last partial EOF page if needed
                            let last_i = allocated - 1;
                            let last_off = (idx + last_i as u64) * 4096;
                            let last_valid = ((size - last_off) as usize).min(4096);
                            if last_valid < 4096 {
                                let pdst = unsafe { core::slice::from_raw_parts_mut(p2v((pfns[last_i] as u64) << 12) as *mut u8, 4096) };
                                pdst[last_valid..].fill(0);
                            }
                            let mut pages = self.pages.write();
                            let mut ret_pfn = None;
                            for i in 0..allocated {
                                let pg_idx = idx + i as u64;
                                let pg_pfn = pfns[i];
                                if let Some(&existing) = pages.get(&pg_idx) {
                                    frame::free_pages(pg_pfn, 0);
                                    if pg_idx == idx { ret_pfn = Some(existing); }
                                } else {
                                    pages.insert(pg_idx, pg_pfn);
                                    if pg_idx == idx { ret_pfn = Some(pg_pfn); }
                                }
                            }
                            let target = ret_pfn.ok_or(EIO)?;
                            frame::get(target);
                            return Ok(target);
                        } else {
                            let blk = self.fs.read_block(pblk)?;
                            let pfn = if valid == 4096 {
                                frame::alloc_page().ok_or(ENOMEM)?
                            } else {
                                frame::alloc_zeroed().ok_or(ENOMEM)?
                            };
                            let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
                            dst[..valid].copy_from_slice(&blk[..valid]);
                            pfn
                        }
                    }
                    None => frame::alloc_zeroed().ok_or(ENOMEM)?,
                }
            }
        } else {
            let pfn = frame::alloc_zeroed().ok_or(ENOMEM)?;
            let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
            if let Err(e) = self.read_slice(idx * 4096, dst) {
                frame::free_pages(pfn, 0);
                return Err(e);
            }
            pfn
        };
        let mut pages = self.pages.write();
        if let Some(&existing) = pages.get(&idx) {
            frame::free_pages(pfn, 0);
            frame::get(existing);
            return Ok(existing);
        }
        pages.insert(idx, pfn);
        frame::get(pfn); // caller ref + cache ref
        Ok(pfn)
    }

    fn writeback_pages(&self, pages: &[(u64, usize)]) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Writeback);
        if self.fs.read_only || pages.is_empty() { return Ok(()); }
        let file_size = self.meta_copy().size;
        if file_size == 0 { return Ok(()); }

        let mut sorted: Vec<(u64, usize)> = pages.to_vec();
        sorted.sort_unstable_by_key(|&(idx, _)| idx);
        sorted.dedup_by_key(|p| p.0);

        // Coalesce consecutive dirty pages into <=256 KiB writes (clips cleanly to file_size)
        let mut i = 0usize;
        let mut buf = Vec::with_capacity(256 * 1024);
        while i < sorted.len() {
            let start_idx = sorted[i].0;
            let start_off = start_idx.saturating_mul(4096);
            if start_off >= file_size { break; }

            buf.clear();
            let mut cur_idx = start_idx;
            while i < sorted.len() && sorted[i].0 == cur_idx && buf.len() < 256 * 1024 {
                let page_off = cur_idx.saturating_mul(4096);
                if page_off >= file_size { break; }
                let take = ((file_size - page_off) as usize).min(4096);
                let src = unsafe { core::slice::from_raw_parts(p2v((sorted[i].1 as u64) << 12) as *const u8, take) };
                buf.extend_from_slice(src);
                cur_idx += 1;
                i += 1;
            }
            if !buf.is_empty() {
                self.write_at(start_off, &IoSrc::K(&buf), None)?;
            }
        }
        Ok(())
    }

    fn lookup(&self, name: &[u8]) -> KResult<Arc<dyn Inode>> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Lookup);
        if !self.is_dir() { return Err(ENOTDIR); }
        let cached = {
            let d = self.dentries.read();
            if let Some(&c) = d.get(name) {
                Some(c)
            } else if self.dir_complete.load(Ordering::Acquire) {
                return Err(ENOENT);
            } else {
                None
            }
        };
        if let Some(c) = cached {
            return match c {
                Some(ino) => Ok(self.fs.load_inode(ino)? as Arc<dyn Inode>),
                None => Err(ENOENT),
            };
        }
        let found = self.find_dir_entry(name)?.map(|(ino, _, _, _)| ino);
        self.dentry_set(name, found);
        match found {
            Some(ino) => Ok(self.fs.load_inode(ino)? as Arc<dyn Inode>),
            None => Err(ENOENT),
        }
    }

    fn create(&self, name: &[u8], mode: u32, _rdev: u64) -> KResult<Arc<dyn Inode>> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Create);
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if name.is_empty() || name.len() > 255 || name.contains(&b'/') || name == b"." || name == b".." {
            return Err(EINVAL);
        }
        let kind = match mode & S_IFMT {
            0 => S_IFREG,
            S_IFREG => S_IFREG,
            S_IFDIR => S_IFDIR,
            crate::fs::S_IFSOCK => crate::fs::S_IFSOCK,
            crate::fs::S_IFIFO => crate::fs::S_IFIFO,
            _ => return Err(EOPNOTSUPP),
        };
        let is_dir = kind == S_IFDIR;
        let uses_extents = is_dir || kind == S_IFREG;
        let full_mode = kind | (mode & 0o7777);
        let pref_group = (self.ino - 1) / self.fs.inodes_per_group;

        let _mg = self.fs.meta_lock.lock();
        let (child_ino, child_meta, parent_meta) = self.fs.with_tx(|| {
            // Skip linear directory block scan when negative dentry or complete empty dir is cached
            let known_absent = {
                let d = self.dentries.read();
                match d.get(name) {
                    Some(&Some(_)) => return Err(EEXIST),
                    Some(&None) => true,
                    None => self.dir_complete.load(Ordering::Acquire),
                }
            };
            if !known_absent && self.find_dir_entry(name)?.is_some() {
                return Err(EEXIST);
            }

            let child_ino = self.fs.alloc_inode(is_dir, pref_group)?;
            let now = now_sec();
            let (uid, gid) = current_owner();
            let mut child_meta = InodeMeta {
                mode: full_mode,
                uid,
                gid,
                nlink: if is_dir { 2 } else { 1 },
                size: 0,
                blocks: 0,
                flags: if uses_extents { EXT4_EXTENTS_FL } else { 0 },
                atime: now,
                mtime: now,
                ctime: now,
                i_block: [0u8; 60],
            };
            if uses_extents {
                init_empty_extent_root(&mut child_meta.i_block);
            }

            let mut alloc_dir_blk = None;
            if is_dir {
                let bs = self.fs.block_size;
                let (dir_blk, _) = match self.fs.alloc_blocks(1) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = self.fs.free_inode(child_ino, true);
                        return Err(e);
                    }
                };
                alloc_dir_blk = Some(dir_blk);
                let mut dbuf = vec![0u8; bs];
                // `.` entry
                put_u32(&mut dbuf, 0, child_ino);
                put_u16(&mut dbuf, 4, 12);
                dbuf[6] = 1;
                dbuf[7] = EXT4_FT_DIR;
                dbuf[8] = b'.';
                // `..` entry
                put_u32(&mut dbuf, 12, self.ino);
                put_u16(&mut dbuf, 16, (bs - 12) as u16);
                dbuf[18] = 2;
                dbuf[19] = EXT4_FT_DIR;
                dbuf[20] = b'.';
                dbuf[21] = b'.';
                if let Err(e) = self.fs.write_block(dir_blk, &dbuf) {
                    let _ = self.fs.free_blocks(dir_blk, 1);
                    let _ = self.fs.free_inode(child_ino, true);
                    return Err(e);
                }
                let exts = [Extent { ee_block: 0, ee_len_raw: 1, ee_start: dir_blk }];
                write_leaf_extents(&mut child_meta.i_block, &exts, 4);
                child_meta.size = bs as u64;
                child_meta.blocks = self.fs.sectors_per_block();
            }

            if let Err(e) = self.fs.write_inode_disk(child_ino, &child_meta) {
                if let Some(b) = alloc_dir_blk { let _ = self.fs.free_blocks(b, 1); }
                let _ = self.fs.free_inode(child_ino, is_dir);
                return Err(e);
            }

            let mut parent_meta = self.meta_copy();
            let prev_parent = (parent_meta.size, parent_meta.nlink, parent_meta.flags, parent_meta.mtime, parent_meta.ctime);
            let ftype = mode_to_ft(kind);
            if let Err(e) = self.dir_add_entry_locked(&mut parent_meta, child_ino, name, ftype) {
                if let Some(b) = alloc_dir_blk { let _ = self.fs.free_blocks(b, 1); }
                let _ = self.fs.free_inode(child_ino, is_dir);
                return Err(e);
            }
            if is_dir {
                parent_meta.nlink = parent_meta.nlink.saturating_add(1);
            }
            parent_meta.mtime = now;
            parent_meta.ctime = now;
            if (parent_meta.size, parent_meta.nlink, parent_meta.flags, parent_meta.mtime, parent_meta.ctime) != prev_parent {
                self.fs.write_inode_disk(self.ino, &parent_meta)?;
            }
            Ok((child_ino, child_meta, parent_meta))
        })?;
        *self.inner.lock() = parent_meta;
        self.dentry_set(name, Some(child_ino));
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);

        let child = Arc::new(Ext4Inode {
            fs: self.fs.clone(),
            ino: child_ino,
            inner: RawSpinLock::new(child_meta),
            pages: RawRwLock::new(BTreeMap::new()),
            dentries: RawRwLock::new(BTreeMap::new()),
            dir_complete: AtomicBool::new(is_dir),
            ra_lock: SleepMutex::new(()),
            dirty_gen: AtomicU64::new(g),
        });
        self.fs.inodes.write().insert(child_ino, child.clone());
        Ok(child as Arc<dyn Inode>)
    }

    fn symlink(&self, name: &[u8], target: &[u8]) -> KResult<Arc<dyn Inode>> {
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if name.is_empty() || name.len() > 255 || name.contains(&b'/') || name == b"." || name == b".." || target.is_empty() {
            return Err(EINVAL);
        }
        let pref_group = (self.ino - 1) / self.fs.inodes_per_group;

        let _mg = self.fs.meta_lock.lock();
        let (child_ino, child_meta, parent_meta) = self.fs.with_tx(|| {
            let known_absent = {
                let d = self.dentries.read();
                match d.get(name) {
                    Some(&Some(_)) => return Err(EEXIST),
                    Some(&None) => true,
                    None => self.dir_complete.load(Ordering::Acquire),
                }
            };
            if !known_absent && self.find_dir_entry(name)?.is_some() {
                return Err(EEXIST);
            }
            let child_ino = self.fs.alloc_inode(false, pref_group)?;
            let now = now_sec();
            let (uid, gid) = current_owner();
            let mut child_meta = InodeMeta {
                mode: S_IFLNK | 0o777,
                uid,
                gid,
                nlink: 1,
                size: target.len() as u64,
                blocks: 0,
                flags: 0,
                atime: now,
                mtime: now,
                ctime: now,
                i_block: [0u8; 60],
            };

            let mut alloc_blk = None;
            if target.len() <= 60 {
                child_meta.i_block[..target.len()].copy_from_slice(target);
            } else {
                let bs = self.fs.block_size;
                if target.len() > bs {
                    let _ = self.fs.free_inode(child_ino, false);
                    return Err(ENAMETOOLONG);
                }
                let (blk, _) = match self.fs.alloc_blocks(1) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = self.fs.free_inode(child_ino, false);
                        return Err(e);
                    }
                };
                alloc_blk = Some(blk);
                let mut buf = vec![0u8; bs];
                buf[..target.len()].copy_from_slice(target);
                if let Err(e) = self.fs.write_block(blk, &buf) {
                    let _ = self.fs.free_blocks(blk, 1);
                    let _ = self.fs.free_inode(child_ino, false);
                    return Err(e);
                }
                child_meta.flags = EXT4_EXTENTS_FL;
                let exts = [Extent { ee_block: 0, ee_len_raw: 1, ee_start: blk }];
                write_leaf_extents(&mut child_meta.i_block, &exts, 4);
                child_meta.blocks = self.fs.sectors_per_block();
            }

            if let Err(e) = self.fs.write_inode_disk(child_ino, &child_meta) {
                if let Some(b) = alloc_blk { let _ = self.fs.free_blocks(b, 1); }
                let _ = self.fs.free_inode(child_ino, false);
                return Err(e);
            }

            let mut parent_meta = self.meta_copy();
            if let Err(e) = self.dir_add_entry_locked(&mut parent_meta, child_ino, name, EXT4_FT_SYMLINK) {
                if let Some(b) = alloc_blk { let _ = self.fs.free_blocks(b, 1); }
                let _ = self.fs.free_inode(child_ino, false);
                return Err(e);
            }
            parent_meta.mtime = now;
            parent_meta.ctime = now;
            self.fs.write_inode_disk(self.ino, &parent_meta)?;
            Ok((child_ino, child_meta, parent_meta))
        })?;
        *self.inner.lock() = parent_meta;
        self.dentry_set(name, Some(child_ino));
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);

        let child = Arc::new(Ext4Inode {
            fs: self.fs.clone(),
            ino: child_ino,
            inner: RawSpinLock::new(child_meta),
            pages: RawRwLock::new(BTreeMap::new()),
            dentries: RawRwLock::new(BTreeMap::new()),
            dir_complete: AtomicBool::new(false),
            ra_lock: SleepMutex::new(()),
            dirty_gen: AtomicU64::new(g),
        });
        self.fs.inodes.write().insert(child_ino, child.clone());
        Ok(child as Arc<dyn Inode>)
    }

    fn unlink(&self, name: &[u8], dir: bool) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Unlink);
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if name == b"." || name == b".." { return Err(EINVAL); }

        let _mg = self.fs.meta_lock.lock();
        let (parent_meta, child, child_meta, unlinked) = self.fs.with_tx(|| {
            let Some((child_ino, pblk, entry_off, prev_off)) = self.find_dir_entry(name)? else {
                return Err(ENOENT);
            };
            let child = self.fs.load_inode(child_ino)?;
            let child_is_dir = child.is_dir();
            if dir && !child_is_dir { return Err(ENOTDIR); }
            if !dir && child_is_dir { return Err(EISDIR); }
            if dir && !child.scan_dir()?.is_empty() {
                return Err(ENOTEMPTY);
            }

            // Remove directory entry from `pblk`
            self.dir_remove_entry_at(pblk, entry_off, prev_off)?;

            let now = now_sec();
            let mut parent_meta = self.meta_copy();
            let prev_parent = (parent_meta.nlink, parent_meta.flags, parent_meta.mtime, parent_meta.ctime);
            parent_meta.flags &= !EXT4_INDEX_FL;
            if dir {
                parent_meta.nlink = parent_meta.nlink.saturating_sub(1);
            }
            parent_meta.mtime = now;
            parent_meta.ctime = now;
            if (parent_meta.nlink, parent_meta.flags, parent_meta.mtime, parent_meta.ctime) != prev_parent {
                self.fs.write_inode_disk(self.ino, &parent_meta)?;
            }

            // Update child link count and reclaim extents + inode if nlink drops to 0
            let mut child_meta = child.meta_copy();
            child_meta.nlink = if dir { 0 } else { child_meta.nlink.saturating_sub(1) };
            let unlinked = child_meta.nlink == 0;
            if unlinked {
                if child_meta.blocks > 0 {
                    child.free_all_extents_locked(&mut child_meta)?;
                }
                child_meta.size = 0;
                self.fs.free_inode(child_ino, dir)?;
            } else {
                child_meta.ctime = now;
                self.fs.write_inode_disk(child_ino, &child_meta)?;
            }
            Ok((parent_meta, child, child_meta, unlinked))
        })?;
        *self.inner.lock() = parent_meta;
        *child.inner.lock() = child_meta;
        self.dentry_remove_or_neg(name);
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);
        child.dirty_gen.store(g, Ordering::Release);
        if unlinked {
            self.fs.inodes.write().remove(&child.ino);
            child.clear_all_pages();
            child.dir_complete.store(false, Ordering::Release);
            child.dentries.write().clear();
        }
        Ok(())
    }

    fn link(&self, name: &[u8], target: &Arc<dyn Inode>) -> KResult<()> {
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if name.is_empty() || name.len() > 255 || name.contains(&b'/') || name == b"." || name == b".." {
            return Err(EINVAL);
        }
        let tgt = target.as_any().downcast_ref::<Ext4Inode>().ok_or(EXDEV)?;
        if !Arc::ptr_eq(&self.fs, &tgt.fs) { return Err(EXDEV); }
        if tgt.is_dir() { return Err(EPERM); }

        let _mg = self.fs.meta_lock.lock();
        let (parent_meta, tgt_meta) = self.fs.with_tx(|| {
            let known_absent = {
                let d = self.dentries.read();
                match d.get(name) {
                    Some(&Some(_)) => return Err(EEXIST),
                    Some(&None) => true,
                    None => self.dir_complete.load(Ordering::Acquire),
                }
            };
            if !known_absent && self.find_dir_entry(name)?.is_some() {
                return Err(EEXIST);
            }
            let mut tgt_meta = tgt.meta_copy();
            if tgt_meta.nlink == 0 { return Err(ENOENT); }
            let ftype = mode_to_ft(tgt_meta.mode);
            let now = now_sec();

            let mut parent_meta = self.meta_copy();
            self.dir_add_entry_locked(&mut parent_meta, tgt.ino, name, ftype)?;
            parent_meta.mtime = now;
            parent_meta.ctime = now;
            self.fs.write_inode_disk(self.ino, &parent_meta)?;

            tgt_meta.nlink = tgt_meta.nlink.saturating_add(1);
            tgt_meta.ctime = now;
            self.fs.write_inode_disk(tgt.ino, &tgt_meta)?;
            Ok((parent_meta, tgt_meta))
        })?;
        *self.inner.lock() = parent_meta;
        *tgt.inner.lock() = tgt_meta;
        self.dentry_set(name, Some(tgt.ino));
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);
        tgt.dirty_gen.store(g, Ordering::Release);
        Ok(())
    }

    fn rename(&self, old: &[u8], newdir: &Arc<dyn Inode>, new: &[u8]) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Rename);
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if old.is_empty() || old.len() > 255 || old.contains(&b'/') || old == b"." || old == b".."
            || new.is_empty() || new.len() > 255 || new.contains(&b'/') || new == b"." || new == b".."
        {
            return Err(EINVAL);
        }
        let nd = newdir.as_any().downcast_ref::<Ext4Inode>().ok_or(EXDEV)?;
        if !Arc::ptr_eq(&self.fs, &nd.fs) { return Err(EXDEV); }
        if !nd.is_dir() { return Err(ENOTDIR); }
        let same_dir = self.ino == nd.ino;

        let _mg = self.fs.meta_lock.lock();
        let res = self.fs.with_tx(|| {
            let Some((src_ino, src_pblk, src_off, src_prev)) = self.find_dir_entry(old)? else {
                return Err(ENOENT);
            };
            if same_dir && old == new {
                return Ok(None);
            }
            let src = self.fs.load_inode(src_ino)?;
            let mut src_meta = src.meta_copy();
            let src_is_dir = (src_meta.mode & S_IFMT) == S_IFDIR;
            let src_ftype = mode_to_ft(src_meta.mode);

            // Prevent moving a directory into itself or a descendant
            if src_is_dir && !same_dir {
                let mut cur_ino = nd.ino;
                for _ in 0..256 {
                    if cur_ino == src_ino { return Err(EINVAL); }
                    if cur_ino == 2 { break; }
                    let cur = self.fs.load_inode(cur_ino)?;
                    let Some((p_ino, _, _, _)) = cur.find_dir_entry(b"..")? else { break; };
                    if p_ino == cur_ino { break; }
                    cur_ino = p_ino;
                }
            }

            let existing = {
                let d = nd.dentries.read();
                match d.get(new) {
                    Some(&None) => Some(None),
                    None if nd.dir_complete.load(Ordering::Acquire) => Some(None),
                    _ => None,
                }
            };
            let existing = match existing {
                Some(v) => v,
                None => nd.find_dir_entry(new)?,
            };
            let mut dst_info: Option<(Arc<Ext4Inode>, InodeMeta, bool, bool)> = None;
            if let Some((dst_ino, _, _, _)) = existing {
                if dst_ino == src_ino {
                    return Ok(None); // POSIX: renaming two links to same inode is a no-op
                }
                let dst = self.fs.load_inode(dst_ino)?;
                let dst_meta = dst.meta_copy();
                let dst_is_dir = (dst_meta.mode & S_IFMT) == S_IFDIR;
                if src_is_dir && !dst_is_dir { return Err(ENOTDIR); }
                if !src_is_dir && dst_is_dir { return Err(EISDIR); }
                if dst_is_dir && !dst.scan_dir()?.is_empty() { return Err(ENOTEMPTY); }
                dst_info = Some((dst, dst_meta, dst_is_dir, false));
            }

            let now = now_sec();
            let mut old_parent_meta = self.meta_copy();
            let prev_old_parent = (old_parent_meta.size, old_parent_meta.nlink, old_parent_meta.flags, old_parent_meta.mtime, old_parent_meta.ctime);
            let mut new_parent_meta = if same_dir { None } else { Some(nd.meta_copy()) };
            let prev_new_parent = new_parent_meta.as_ref().map(|m| (m.size, m.nlink, m.flags, m.mtime, m.ctime));

            // Fast path: same-directory rename to a non-existent name that fits in the existing dirent slot
            let mut renamed_in_place = false;
            if same_dir && existing.is_none() {
                let need = dir_rec_len(new.len());
                renamed_in_place = self.fs.modify_block_opt(src_pblk, |b| {
                    let rec_len = u16_le(b, src_off + 4) as usize;
                    if rec_len >= need {
                        b[src_off + 6] = new.len() as u8;
                        b[src_off + 7] = src_ftype;
                        b[src_off + 8..src_off + 8 + new.len()].copy_from_slice(new);
                        Ok((true, true))
                    } else {
                        Ok((false, false))
                    }
                })?;
                if renamed_in_place {
                    old_parent_meta.flags &= !EXT4_INDEX_FL;
                }
            }

            if !renamed_in_place {
                // 1. Install `new` -> `src_ino` in `nd`
                if let Some((_, dst_pblk, dst_off, _)) = existing {
                    // Overwrite existing target dirent in place (atomic, no block alloc needed)
                    self.fs.modify_block(dst_pblk, |b| {
                        put_u32(b, dst_off, src_ino);
                        b[dst_off + 7] = src_ftype;
                        Ok(())
                    })?;
                    if let Some(ref mut npm) = new_parent_meta {
                        npm.flags &= !EXT4_INDEX_FL;
                    } else {
                        old_parent_meta.flags &= !EXT4_INDEX_FL;
                    }
                } else if let Some(ref mut npm) = new_parent_meta {
                    nd.dir_add_entry_locked(npm, src_ino, new, src_ftype)?;
                } else {
                    self.dir_add_entry_locked(&mut old_parent_meta, src_ino, new, src_ftype)?;
                }

                // 2. Remove `old` from `self`
                if !same_dir && existing.is_none() {
                    self.dir_remove_entry_at(src_pblk, src_off, src_prev)?;
                } else {
                    let Some((_, rm_pblk, rm_off, rm_prev)) = self.find_dir_entry_from(&old_parent_meta, old)? else {
                        return Err(EIO);
                    };
                    self.dir_remove_entry_at(rm_pblk, rm_off, rm_prev)?;
                }
                old_parent_meta.flags &= !EXT4_INDEX_FL;
            }

            // 3. If moving a directory across parents, update its `..` entry
            if src_is_dir && !same_dir {
                if let Some((_, dd_pblk, dd_off, _)) = src.find_dir_entry_from(&src_meta, b"..")? {
                    self.fs.modify_block(dd_pblk, |b| {
                        put_u32(b, dd_off, nd.ino);
                        Ok(())
                    })?;
                }
            }

            // 4. Update parent nlinks and timestamps
            if src_is_dir {
                if let Some(ref mut npm) = new_parent_meta {
                    old_parent_meta.nlink = old_parent_meta.nlink.saturating_sub(1);
                    if existing.is_none() {
                        npm.nlink = npm.nlink.saturating_add(1);
                    }
                } else if existing.is_some() {
                    old_parent_meta.nlink = old_parent_meta.nlink.saturating_sub(1);
                }
            }
            old_parent_meta.mtime = now;
            old_parent_meta.ctime = now;
            if (old_parent_meta.size, old_parent_meta.nlink, old_parent_meta.flags, old_parent_meta.mtime, old_parent_meta.ctime) != prev_old_parent {
                self.fs.write_inode_disk(self.ino, &old_parent_meta)?;
            }
            if let Some(ref mut npm) = new_parent_meta {
                npm.mtime = now;
                npm.ctime = now;
                if Some((npm.size, npm.nlink, npm.flags, npm.mtime, npm.ctime)) != prev_new_parent {
                    self.fs.write_inode_disk(nd.ino, npm)?;
                }
            }

            if src_meta.ctime != now {
                src_meta.ctime = now;
                self.fs.write_inode_disk(src_ino, &src_meta)?;
            }

            // 5. Decrement / reclaim replaced destination inode if any
            if let Some((ref dst, ref mut dst_meta, dst_is_dir, ref mut unlinked)) = dst_info {
                dst_meta.nlink = if dst_is_dir { 0 } else { dst_meta.nlink.saturating_sub(1) };
                *unlinked = dst_meta.nlink == 0;
                if *unlinked {
                    if dst_meta.blocks > 0 {
                        dst.free_all_extents_locked(dst_meta)?;
                    }
                    dst_meta.size = 0;
                    self.fs.free_inode(dst.ino, dst_is_dir)?;
                } else {
                    dst_meta.ctime = now;
                    self.fs.write_inode_disk(dst.ino, dst_meta)?;
                }
            }

            Ok(Some((old_parent_meta, new_parent_meta, src, src_meta, dst_info)))
        })?;

        if let Some((old_parent_meta, new_parent_meta, src, src_meta, dst_info)) = res {
            let src_ino = src.ino;
            let src_is_dir = (src_meta.mode & S_IFMT) == S_IFDIR;
            *self.inner.lock() = old_parent_meta;
            if let Some(npm) = new_parent_meta {
                *nd.inner.lock() = npm;
            }
            *src.inner.lock() = src_meta;
            self.dentry_remove_or_neg(old);
            nd.dentry_set(new, Some(src_ino));
            if src_is_dir && !same_dir {
                src.dentry_remove(b"..");
            }
            let g = self.fs.next_dirty_gen();
            self.dirty_gen.store(g, Ordering::Release);
            nd.dirty_gen.store(g, Ordering::Release);
            src.dirty_gen.store(g, Ordering::Release);
            if let Some((dst, dst_meta, _, unlinked)) = dst_info {
                *dst.inner.lock() = dst_meta;
                dst.dirty_gen.store(g, Ordering::Release);
                if unlinked {
                    self.fs.inodes.write().remove(&dst.ino);
                    dst.clear_all_pages();
                    dst.dir_complete.store(false, Ordering::Release);
                    dst.dentries.write().clear();
                }
            }
        }
        Ok(())
    }

    fn readdir(&self, pos: u64) -> KResult<Option<(DirEntry, u64)>> {
        if !self.is_dir() { return Err(ENOTDIR); }
        let entries = self.scan_dir()?;
        let idx = pos as usize;
        Ok(entries.into_iter().nth(idx).map(|e| (e, pos + 1)))
    }

    fn readdir_batch(&self, pos: u64, is64: bool, dst: &mut [u8]) -> Option<KResult<(usize, u64)>> {
        if !self.is_dir() { return Some(Err(ENOTDIR)); }
        let (size, flags, i_block) = {
            let m = self.inner.lock();
            (m.size, m.flags, m.i_block)
        };
        let bs = self.fs.block_size as u64;
        if pos >= size {
            return Some(Ok((0, pos)));
        }
        let mut out_off = 0usize;
        let mut cur_pos = pos;
        let start_lblk = pos / bs;
        let nblks = size.div_ceil(bs);
        for lblk in start_lblk..nblks {
            let pblk = match self.resolve_block_from(flags, &i_block, lblk as u32) {
                Ok(Some(p)) => p,
                Ok(None) => { cur_pos = (lblk + 1) * bs; continue; }
                Err(e) => return Some(Err(e)),
            };
            let b = match self.fs.read_block(pblk) {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            let target_in_blk = if lblk == start_lblk { (pos % bs) as usize } else { 0 };
            let mut off = 0usize;
            while off + 8 <= b.len() {
                let ino = u32_le(&b, off);
                let rec_len = u16_le(&b, off + 4) as usize;
                let name_len = b[off + 6] as usize;
                let ftype = b[off + 7];
                if rec_len < 8 || off + rec_len > b.len() { break; }
                let next_off = off + rec_len;
                if off >= target_in_blk && ino != 0 && name_len > 0 && off + 8 + name_len <= b.len() {
                    let name = &b[off + 8..off + 8 + name_len];
                    let nl = name.len();
                    let reclen = if is64 { (19 + nl + 1 + 7) & !7 } else { (18 + nl + 2 + 7) & !7 };
                    if out_off + reclen > dst.len() {
                        return Some(if out_off == 0 { Err(EINVAL) } else { Ok((out_off, cur_pos)) });
                    }
                    let next_cookie = lblk * bs + next_off as u64;
                    let typ = match ftype {
                        1 => DT_REG,
                        2 => DT_DIR,
                        3 => DT_CHR,
                        4 => DT_BLK,
                        5 => DT_FIFO,
                        6 => DT_SOCK,
                        7 => DT_LNK,
                        _ => DT_UNKNOWN,
                    };
                    let r = &mut dst[out_off..out_off + reclen];
                    r[0..8].copy_from_slice(&(ino as u64).to_ne_bytes());
                    r[8..16].copy_from_slice(&next_cookie.to_ne_bytes());
                    r[16..18].copy_from_slice(&(reclen as u16).to_ne_bytes());
                    if is64 {
                        r[18] = typ;
                        r[19..19 + nl].copy_from_slice(name);
                        r[19 + nl..reclen].fill(0);
                    } else {
                        r[18..18 + nl].copy_from_slice(name);
                        r[18 + nl..reclen - 1].fill(0);
                        r[reclen - 1] = typ;
                    }
                    out_off += reclen;
                    cur_pos = next_cookie;
                } else if off >= target_in_blk {
                    cur_pos = lblk * bs + next_off as u64;
                }
                off = next_off;
            }
            cur_pos = (lblk + 1) * bs;
        }
        Some(Ok((out_off, cur_pos)))
    }

    fn readlink(&self) -> KResult<Vec<u8>> {
        let m = self.meta_copy();
        if (m.mode & S_IFMT) != S_IFLNK { return Err(EINVAL); }
        if m.blocks == 0 && m.size <= 60 {
            Ok(m.i_block[..m.size as usize].to_vec())
        } else {
            let mut out = vec![0u8; m.size as usize];
            let n = self.read_slice(0, &mut out)?;
            out.truncate(n);
            Ok(out)
        }
    }

    fn set_mode(&self, mode: u32) -> KResult<()> {
        if self.fs.read_only { return Err(EROFS); }
        let _mg = self.fs.meta_lock.lock();
        let m = self.fs.with_tx(|| {
            let mut m = self.meta_copy();
            m.mode = (m.mode & S_IFMT) | (mode & 0o7777);
            m.ctime = now_sec();
            self.fs.write_inode_disk(self.ino, &m)?;
            Ok(m)
        })?;
        *self.inner.lock() = m;
        self.mark_dirty();
        Ok(())
    }

    fn set_owner(&self, uid: u32, gid: u32) -> KResult<()> {
        if self.fs.read_only { return Err(EROFS); }
        let _mg = self.fs.meta_lock.lock();
        let m = self.fs.with_tx(|| {
            let mut m = self.meta_copy();
            if uid != u32::MAX { m.uid = uid; }
            if gid != u32::MAX { m.gid = gid; }
            m.ctime = now_sec();
            self.fs.write_inode_disk(self.ino, &m)?;
            Ok(m)
        })?;
        *self.inner.lock() = m;
        self.mark_dirty();
        Ok(())
    }

    fn set_times(&self, atime: Option<(i64, i64)>, mtime: Option<(i64, i64)>) -> KResult<()> {
        if self.fs.read_only { return Ok(()); }
        let _mg = self.fs.meta_lock.lock();
        let m = self.fs.with_tx(|| {
            let mut m = self.meta_copy();
            if let Some((s, _)) = atime { m.atime = s; }
            if let Some((s, _)) = mtime { m.mtime = s; }
            m.ctime = now_sec();
            self.fs.write_inode_disk(self.ino, &m)?;
            Ok(m)
        })?;
        *self.inner.lock() = m;
        self.mark_dirty();
        Ok(())
    }

    fn sync(&self) -> KResult<()> {
        if self.fs.read_only { return Ok(()); }
        let need = self.dirty_gen.load(Ordering::Acquire);
        if need <= self.fs.synced_gen.load(Ordering::Acquire) {
            return Ok(());
        }
        let _mg = self.fs.meta_lock.lock();
        if need <= self.fs.synced_gen.load(Ordering::Acquire) {
            return Ok(());
        }
        let target = self.fs.dirty_gen.load(Ordering::Acquire);
        let (committed, data_fua) = self.fs.flush_pending_locked(false)?;
        if !committed && !data_fua {
            self.fs.dev.flush()?;
        }
        self.fs.synced_gen.fetch_max(target, Ordering::Release);
        Ok(())
    }

    fn as_any(&self) -> &dyn Any { self }
}

