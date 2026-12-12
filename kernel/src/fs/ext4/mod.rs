//! Minimal modern extent-only `ext4` filesystem driver (read-write + `mmap`/`execve`).
#![deny(unsafe_code)]
//!
//! Designed without legacy `buffer_head` layers, `ext2` indirect-block writes, or
//! JBD2 journal complexity:
//! - Superblock (`offset 1024`, magic `0xEF53`), 32/64-byte Block Group Descriptors.
//! - 64-bit Extent Tree binary-search traversal (`eh_magic == 0xF30A`, depth 0..5),
//!   contiguous block allocation, extent merging, and clean promotion from depth 0
//!   (inline `i_block`, up to 4 extents) to depth 1 (external leaf blocks + splits).
//! - Full read-write `write_at`, `truncate`, `create` (regular files & directories),
//!   `unlink`/`rmdir`, `symlink`, and inode metadata updates on clean unchecksummed
//!   ext4 (`mkfs.ext4 -O ^has_journal,^metadata_csum`). Filesystems with
//!   `METADATA_CSUM` or dirty `INCOMPAT_RECOVER` mount read-only (`EROFS` on writes)
//!   so existing checksummed/journaled disks remain safe for read + direct ELF exec.
//! - Bounded per-mount block cache + coherent `get_page()` page cache for `mmap`/`execve`.
#[allow(unsafe_code)]
mod buf;
#[allow(unsafe_code)]
mod inode;
use buf::*;
pub(crate) use inode::Ext4Inode;
use inode::InodeMeta;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::blk::BlockDevice;
use crate::errno::*;
use crate::fs::{
    self, jbd2, Inode, DT_BLK, DT_CHR, DT_DIR, DT_FIFO, DT_LNK, DT_REG, DT_SOCK, DT_UNKNOWN,
    S_IFDIR, S_IFLNK, S_IFMT, S_IFREG,
};
use crate::mm::frame;
use crate::sync::{RawRwLock, RawSpinLock, SleepMutex, SpinLock};

const EXT4_SUPER_MAGIC: u16 = 0xEF53;
const EXT4_INDEX_FL: u32 = 0x0000_1000;
const EXT4_EXTENTS_FL: u32 = 0x0008_0000;
const EXT4_EH_MAGIC: u16 = 0xF30A;

const EXT4_COMPAT_HAS_JOURNAL: u32 = 0x0004;
const EXT4_INCOMPAT_RECOVER: u32 = 0x0004;
const EXT4_INCOMPAT_64BIT: u32 = 0x0080;

const EXT4_RO_COMPAT_EXTRA_ISIZE: u32 = 0x0040;
const EXT4_RO_COMPAT_METADATA_CSUM: u32 = 0x0400;

const EXT4_BG_INODE_UNINIT: u16 = 0x0001;
const EXT4_BG_BLOCK_UNINIT: u16 = 0x0002;

const EXT4_FT_REG_FILE: u8 = 1;
const EXT4_FT_DIR: u8 = 2;
const EXT4_FT_CHRDEV: u8 = 3;
const EXT4_FT_BLKDEV: u8 = 4;
const EXT4_FT_FIFO: u8 = 5;
const EXT4_FT_SOCK: u8 = 6;
const EXT4_FT_SYMLINK: u8 = 7;

fn mode_to_ft(mode: u32) -> u8 {
    match mode & S_IFMT {
        S_IFREG => EXT4_FT_REG_FILE,
        S_IFDIR => EXT4_FT_DIR,
        S_IFLNK => EXT4_FT_SYMLINK,
        crate::fs::S_IFCHR => EXT4_FT_CHRDEV,
        crate::fs::S_IFBLK => EXT4_FT_BLKDEV,
        crate::fs::S_IFIFO => EXT4_FT_FIFO,
        crate::fs::S_IFSOCK => EXT4_FT_SOCK,
        _ => 0,
    }
}

const COMPOUND_TX_MAX_BLKS: usize = 512; // auto-commit compound JBD2 tx at 512 dirty metadata blocks (2 MiB)
const COMPOUND_TX_MAX_NS: u64 = 5_000_000_000; // max 5 s dirty metadata age (matches Linux ext4 commit=5)
const READAHEAD_PAGES: u32 = 256; // 1 MiB contiguous demand-paging readahead (= NVMe MAX_DMA_BYTES)
const DENTRY_CACHE_MAX: usize = 4096; // max cached dentries (positive + negative) per directory
const EXT4_MAX_INIT_EXTENT: u32 = 32768;

/// Zero-heap-allocation, refcounted physical-page block buffer (`len <= 4096`).
/// Backed directly by a single order-0 frame with intrusive atomic refcount (`frame::get`/`put`),
/// hitting the lock-free per-CPU PCP cache and halving block cache RAM vs `Arc<[u8]>`.
static MOUNTED_EXT4: SpinLock<Vec<Weak<Ext4Fs>>> = SpinLock::new(Vec::new());

/// Returns true if no mounted ext4 filesystem currently has a held `meta_lock`
/// or `MOUNTED_EXT4` spinlock, so panic-time log persistence can safely run
/// without risk of deadlocking on a lock held by a halted CPU.
pub fn is_panic_safe() -> bool {
    let Some(m) = MOUNTED_EXT4.try_lock() else { return false };
    for w in m.iter() {
        if let Some(fs) = w.upgrade() {
            if !fs.read_only && fs.meta_lock.is_locked() {
                return false;
            }
        }
    }
    true
}

/// Flush all mounted journaled ext4 filesystems (committing any open compound
/// JBD2 transaction). When `clear_recover` is true (clean unmount / shutdown /
/// reboot / kexec), also checkpoints the journal and clears `EXT4_INCOMPAT_RECOVER`
/// in the superblock so Linux `e2fsck` sees a cleanly unmounted volume.
/// Returns `true` if at least one writable ext4 filesystem was flushed.
pub fn sync_all(clear_recover: bool) -> bool {
    let live: Vec<Arc<Ext4Fs>> = {
        let mut m = MOUNTED_EXT4.lock();
        m.retain(|w| w.strong_count() > 0);
        m.iter().filter_map(|w| w.upgrade()).collect()
    };
    let mut flushed_any = false;
    for fs in live {
        if fs.read_only { continue; }
        let _mg = fs.meta_lock.lock();
        let target = fs.dirty_gen.load(Ordering::Acquire);
        let (committed, flushed_data_fua) = fs.flush_pending_locked(clear_recover).unwrap_or((false, false));
        if clear_recover {
            if let Some(j) = fs.journal.lock().as_mut() {
                if j.checkpoint().is_ok() {
                    fs.tx.lock().committed_meta.clear();
                }
            }
            if fs.recover_set.load(Ordering::Relaxed) {
                if fs.set_incompat_recover(false).is_ok() {
                    fs.recover_set.store(false, Ordering::Relaxed);
                }
            }
            fs.synced_gen.fetch_max(target, Ordering::Release);
            flushed_any = true;
        } else if !committed && !flushed_data_fua {
            // Unflushed/streamed data with no pending metadata: single NVMe flush suffices
            let _ = fs.dev.flush();
            fs.synced_gen.fetch_max(target, Ordering::Release);
            flushed_any = true;
        } else {
            // commit_tx() or FUA data flush already ensured durability
            fs.synced_gen.fetch_max(target, Ordering::Release);
            flushed_any = true;
        }
    }
    flushed_any
}

struct Ext4Fs {
    dev: Arc<dyn BlockDevice>,
    dev_id: u64,
    block_size: usize,
    blocks_count: u64,
    inodes_count: u32,
    first_data_block: u32,
    first_ino: u32,
    blocks_per_group: u32,
    inodes_per_group: u32,
    num_groups: u32,
    inode_size: usize,
    extra_isize: u16,
    desc_size: usize,
    is_64bit: bool,
    read_only: bool,
    journaled: bool,
    gdt_block: u64,
    next_alloc_group: AtomicU32,
    next_alloc_bit: AtomicU32,
    next_alloc_inode_group: AtomicU32,
    next_alloc_inode_bit: AtomicU32,
    dirty_gen: AtomicU64,
    synced_gen: AtomicU64,
    recover_set: AtomicBool,
    meta_lock: SleepMutex<()>,
    journal: SleepMutex<Option<jbd2::Journal>>,
    tx: RawSpinLock<TxState>,
    cache: RawRwLock<BlockCache>,
    cache_max_blocks: usize,
    dirty_data_max_blocks: usize,
    inodes: RawRwLock<BTreeMap<u32, Arc<Ext4Inode>>>,
}

impl Ext4Fs {
    #[inline]
    fn sectors_per_block(&self) -> u64 { (self.block_size / 512) as u64 }

    #[inline]
    fn next_dirty_gen(&self) -> u64 {
        self.dirty_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn read_bytes_raw(&self, byte_off: u64, dst: &mut [u8]) -> KResult<()> {
        let bs = self.dev.block_size() as u64;
        if byte_off % bs == 0 && (dst.len() as u64) % bs == 0 {
            return self.dev.read_blocks(byte_off / bs, dst);
        }
        let mut done = 0usize;
        let mut sec_buf = vec![0u8; (64 * 1024).max(bs as usize)];
        while done < dst.len() {
            let cur = byte_off + done as u64;
            let lba = cur / bs;
            let in_sec = (cur % bs) as usize;
            let rem = dst.len() - done;
            let nsec = ((in_sec + rem + bs as usize - 1) / bs as usize).min(sec_buf.len() / bs as usize);
            let io_len = nsec * bs as usize;
            self.dev.read_blocks(lba, &mut sec_buf[..io_len])?;
            let copy = rem.min(io_len - in_sec);
            dst[done..done + copy].copy_from_slice(&sec_buf[in_sec..in_sec + copy]);
            done += copy;
        }
        Ok(())
    }

    fn write_bytes_raw(&self, byte_off: u64, src: &[u8]) -> KResult<()> {
        let bs = self.dev.block_size() as u64;
        if byte_off % bs == 0 && (src.len() as u64) % bs == 0 {
            return self.dev.write_blocks(byte_off / bs, src);
        }
        let mut done = 0usize;
        let mut sec_buf = vec![0u8; (64 * 1024).max(bs as usize)];
        while done < src.len() {
            let cur = byte_off + done as u64;
            let lba = cur / bs;
            let in_sec = (cur % bs) as usize;
            let rem = src.len() - done;
            let nsec = ((in_sec + rem + bs as usize - 1) / bs as usize).min(sec_buf.len() / bs as usize);
            let io_len = nsec * bs as usize;
            let copy = rem.min(io_len - in_sec);
            if in_sec != 0 || (in_sec + copy) != io_len {
                self.dev.read_blocks(lba, &mut sec_buf[..io_len])?;
            }
            sec_buf[in_sec..in_sec + copy].copy_from_slice(&src[done..done + copy]);
            self.dev.write_blocks(lba, &sec_buf[..io_len])?;
            done += copy;
        }
        Ok(())
    }

    fn cache_evict_to(&self, c: &mut BlockCache, want_free: usize) {
        let mut spins = 0usize;
        while c.map.len() + c.runs_blocks + want_free > self.cache_max_blocks {
            // Prefer evicting large sequential runs first if single-block map is small, else FIFO
            if c.runs_blocks > 0 && (c.map.len() < self.cache_max_blocks / 4 || c.fifo.is_empty()) {
                if let Some(rk) = c.runs_fifo.pop_front() {
                    if let Some(rs) = c.runs.remove(&rk) {
                        c.runs_blocks = c.runs_blocks.saturating_sub(rs.len);
                        continue;
                    }
                    continue;
                } else if let Some(&rk) = c.runs.keys().next() {
                    if let Some(rs) = c.runs.remove(&rk) {
                        c.runs_blocks = c.runs_blocks.saturating_sub(rs.len);
                        continue;
                    }
                }
            }
            let Some(k) = c.fifo.pop_front() else {
                if let Some(&rk) = c.runs.keys().next() {
                    if let Some(rs) = c.runs.remove(&rk) {
                        c.runs_blocks = c.runs_blocks.saturating_sub(rs.len);
                        continue;
                    }
                }
                if let Some(&v) = c.map.keys().next_back() { c.map.remove(&v); } else { break; }
                continue;
            };
            if k < 256 && spins < 256 {
                if c.map.contains_key(&k) {
                    c.fifo.push_back(k);
                }
                spins += 1;
                continue;
            }
            c.map.remove(&k);
        }
    }

    fn cache_insert_locked(&self, c: &mut BlockCache, blk: u64, buf: BlockBuf) {
        if !c.runs.is_empty() {
            c.runs_blocks -= runs_punch(&mut c.runs, blk, 1);
        }
        if let Some(slot) = c.map.get_mut(&blk) {
            *slot = buf;
            return;
        }
        self.cache_evict_to(c, 1);
        c.map.insert(blk, buf);
        c.fifo.push_back(blk);
    }

    fn cache_insert_run_locked(&self, c: &mut BlockCache, start_blk: u64, rs: RunSlice) {
        let len = rs.len;
        let end_blk = start_blk + len as u64;
        if !c.runs.is_empty() {
            c.runs_blocks -= runs_punch(&mut c.runs, start_blk, len as u64);
        }
        if !c.map.is_empty() {
            let mut rm: Vec<u64> = Vec::new();
            for (&k, _) in c.map.range(start_blk..end_blk) {
                rm.push(k);
            }
            for k in rm {
                c.map.remove(&k);
            }
        }
        self.cache_evict_to(c, len);
        c.runs.insert(start_blk, rs);
        c.runs_fifo.push_back(start_blk);
        c.runs_blocks += len;
    }

    fn cache_insert(&self, blk: u64, buf: BlockBuf) {
        let mut c = self.cache.write();
        self.cache_insert_locked(&mut c, blk, buf);
    }

    /// Overlay any buffered `dirty_data` / `dirty_runs` blocks onto a freshly read disk buffer covering `[start_blk, start_blk + nblks)`.
    fn overlay_dirty_data(&self, start_blk: u64, nblks: usize, buf: &mut [u8]) {
        let bs = self.block_size;
        let tx = self.tx.lock();
        if bs == 4096 && !tx.dirty_runs.is_empty() {
            runs_overlay(&tx.dirty_runs, start_blk, nblks, buf);
        }
        if tx.dirty_data.is_empty() { return; }
        let end_blk = start_blk + nblks as u64;
        for (&blk, dbuf) in tx.dirty_data.range(start_blk..end_blk) {
            let off = ((blk - start_blk) as usize) * bs;
            buf[off..off + bs].copy_from_slice(dbuf);
        }
    }

    /// Read-only zero-copy borrow of block `blk`: invokes `f(&[u8])` directly on
    /// `tx.op_dirty`, `tx.pending_dirty`, `tx.dirty_data`, `tx.dirty_runs`, or `cache`
    /// without allocating a temporary `BlockBuf` or copying 4 KiB.
    fn with_block_read<R>(&self, blk: u64, f: impl FnOnce(&[u8]) -> R) -> KResult<R> {
        {
            let tx = self.tx.lock();
            if tx.op_active {
                if let Some(b) = tx.op_dirty.get(&blk) {
                    return Ok(f(b));
                }
            }
            if let Some(b) = tx.pending_dirty.get(&blk) {
                return Ok(f(b));
            }
            if let Some(b) = tx.dirty_data.get(&blk) {
                return Ok(f(b));
            }
            if let Some((rs, delta)) = runs_get(&tx.dirty_runs, blk) {
                return Ok(f(rs.page_slice(delta)));
            }
        }
        {
            let c = self.cache.read();
            if let Some(b) = c.map.get(&blk) {
                return Ok(f(b));
            }
            if let Some((rs, delta)) = runs_get(&c.runs, blk) {
                return Ok(f(rs.page_slice(delta)));
            }
        }
        let b = self.read_block(blk)?;
        Ok(f(&b))
    }

    fn read_block(&self, blk: u64) -> KResult<BlockBuf> {
        // Always serve uncommitted JBD2 metadata and buffered dirty data before cache or disk.
        {
            let tx = self.tx.lock();
            if tx.op_active {
                if let Some(b) = tx.op_dirty.get(&blk) {
                    return BlockBuf::from_slice(b);
                }
            }
            if let Some(b) = tx.pending_dirty.get(&blk) {
                return BlockBuf::from_slice(b);
            }
            if let Some(b) = tx.dirty_data.get(&blk) {
                return Ok(b.clone());
            }
            if let Some((rs, delta)) = runs_get(&tx.dirty_runs, blk) {
                return Ok(rs.clone_block(delta));
            }
        }
        {
            let c = self.cache.read();
            if let Some(b) = c.map.get(&blk) {
                return Ok(b.clone());
            }
            if let Some((rs, delta)) = runs_get(&c.runs, blk) {
                return Ok(rs.clone_block(delta));
            }
        }
        // Check deferred uncheckpointed JBD2 metadata only on cache miss (zero cost on hit).
        // Clone & drop `tx` before `cache_insert` so `tx` and `cache` are never nested.
        let committed = self.tx.lock().committed_meta.get(&blk).cloned();
        if let Some(b) = committed {
            self.cache_insert(blk, b.clone());
            return Ok(b);
        }
        let _ps = crate::prof::span(crate::prof::P::Ext4ReadMiss);
        let mut buf = BlockBuf::new_uninit(self.block_size)?;
        let dev_bs = self.dev.block_size() as u64;
        if self.block_size == 4096 && 4096 % dev_bs == 0 {
            self.dev.read_pages_dma((blk * 4096) / dev_bs, &[buf.pfn])?;
        } else {
            self.read_bytes_raw(blk * self.block_size as u64, buf.as_mut_slice_unique())?;
        }
        self.cache_insert(blk, buf.clone());
        Ok(buf)
    }

    /// Modify a metadata block in place when inside an active JBD2 op (`tx.op_active`),
    /// avoiding redundant 4 KiB allocations and copies on repeated superblock/GDT/inode/dir edits.
    /// Closure returns `(did_modify, result)`; if `did_modify` is false the block is not dirtied.
    fn modify_block_opt<R>(&self, blk: u64, f: impl FnOnce(&mut [u8]) -> KResult<(bool, R)>) -> KResult<R> {
        if self.journaled {
            // Fast path: already in `tx.op_dirty` -> mutate in place (0 allocs, 0 copies)
            let existing = {
                let mut tx = self.tx.lock();
                if tx.op_active {
                    if let Some(buf) = tx.op_dirty.get_mut(&blk) {
                        let (_, r) = f(buf)?;
                        return Ok(r);
                    }
                    // Clone from pending_dirty if present (still 0 disk/cache lock)
                    tx.pending_dirty.get(&blk).cloned()
                } else {
                    None
                }
            };
            if let Some(mut buf) = existing {
                let (dirty, r) = f(&mut buf)?;
                if dirty {
                    self.tx.lock().op_dirty.insert(blk, buf);
                }
                return Ok(r);
            }
            // First touch in this compound tx: read once, mutate, store in `op_dirty` only if modified
            let mut buf = self.read_block(blk)?.to_vec();
            let (dirty, r) = f(&mut buf)?;
            if dirty {
                self.write_block(blk, &buf)?;
            }
            return Ok(r);
        }
        let mut buf = self.read_block(blk)?.to_vec();
        let (dirty, r) = f(&mut buf)?;
        if dirty {
            self.write_block_direct(blk, &buf)?;
        }
        Ok(r)
    }

    fn modify_block(&self, blk: u64, f: impl FnOnce(&mut [u8]) -> KResult<()>) -> KResult<()> {
        self.modify_block_opt(blk, |b| { f(b)?; Ok((true, ())) })
    }

    /// Immediate unbuffered single-block write (for superblock flags and non-journaled mounts).
    fn write_block_direct(&self, blk: u64, data: &[u8]) -> KResult<()> {
        if data.len() != self.block_size { return Err(EINVAL); }
        self.write_bytes_raw(blk * self.block_size as u64, data)?;
        self.cache_insert(blk, BlockBuf::from_slice(data)?);
        Ok(())
    }

    fn write_bytes_raw_fua(&self, byte_off: u64, src: &[u8]) -> KResult<bool> {
        let bs = self.dev.block_size() as u64;
        if byte_off % bs == 0 && (src.len() as u64) % bs == 0 {
            self.dev.write_blocks_fua(byte_off / bs, src)?;
            return Ok(true);
        }
        self.write_bytes_raw(byte_off, src)?;
        Ok(false)
    }

    /// Flush all deferred `data=ordered` file data blocks (`dirty_runs` + `dirty_data`)
    /// to NVMe via pipelined zero-copy `write_phys_batch` (up to 64 x 1 MiB commands per
    /// single SQ doorbell ring). Caller MUST hold `meta_lock`.
    fn flush_dirty_data_locked(&self, use_fua: bool) -> KResult<(bool, bool)> {
        let (runs, entries): (Vec<(u64, RunSlice)>, Vec<(u64, BlockBuf)>) = {
            let tx = self.tx.lock();
            if tx.dirty_runs.is_empty() && tx.dirty_data.is_empty() {
                return Ok((false, false));
            }
            (
                tx.dirty_runs.iter().map(|(&k, v)| (k, v.clone())).collect(),
                tx.dirty_data.iter().map(|(&k, v)| (k, v.clone())).collect(),
            )
        };
        let bs = self.block_size;
        let dev_bs = self.dev.block_size() as u64;
        let mut all_fua = use_fua;
        if bs == 4096 && dev_bs > 0 && 4096 % dev_bs == 0 {
            let spb = 4096 / dev_bs;
            let max_run = 256usize; // 1 MiB per NVMe command
            let mut batch: Vec<(u64, u64, usize)> = Vec::with_capacity(runs.len() + entries.len());
            for &(start_blk, ref rs) in &runs {
                let mut off = 0usize;
                while off < rs.len {
                    let take = (rs.len - off).min(max_run);
                    batch.push(((start_blk + off as u64) * spb, (rs.pfn_at(off) as u64) << 12, take * 4096));
                    off += take;
                }
            }
            let mut i = 0usize;
            while i < entries.len() {
                let start_blk = entries[i].0;
                let start_pfn = entries[i].1.pfn;
                let mut j = i + 1;
                while j < entries.len()
                    && (j - i) < max_run
                    && entries[j].0 == start_blk + (j - i) as u64
                    && entries[j].1.pfn == start_pfn + (j - i)
                {
                    j += 1;
                }
                batch.push((start_blk * spb, (start_pfn as u64) << 12, (j - i) * 4096));
                i = j;
            }
            self.dev.write_phys_batch(&batch, use_fua)?;
        } else {
            let max_run = ((256 * 1024) / bs).max(1);
            let mut run_buf: Vec<u8> = Vec::new();
            let mut i = 0usize;
            while i < entries.len() {
                let start_blk = entries[i].0;
                let mut j = i + 1;
                while j < entries.len() && entries[j].0 == start_blk + (j - i) as u64 && (j - i) < max_run {
                    j += 1;
                }
                if j == i + 1 {
                    if use_fua {
                        if !self.write_bytes_raw_fua(start_blk * bs as u64, &entries[i].1)? { all_fua = false; }
                    } else {
                        self.write_bytes_raw(start_blk * bs as u64, &entries[i].1)?;
                    }
                } else {
                    run_buf.clear();
                    run_buf.reserve((j - i) * bs);
                    for k in i..j {
                        run_buf.extend_from_slice(&entries[k].1);
                    }
                    if use_fua {
                        if !self.write_bytes_raw_fua(start_blk * bs as u64, &run_buf)? { all_fua = false; }
                    } else {
                        self.write_bytes_raw(start_blk * bs as u64, &run_buf)?;
                    }
                }
                i = j;
            }
        }
        let mut tx = self.tx.lock();
        if !runs.is_empty() {
            for (start_blk, rs) in runs {
                tx.dirty_runs_blocks = tx.dirty_runs_blocks.saturating_sub(
                    runs_punch(&mut tx.dirty_runs, start_blk, rs.len as u64),
                );
            }
        }
        for (blk, _) in entries {
            tx.dirty_data.remove(&blk);
        }
        Ok((true, all_fua))
    }

    fn write_data_block_buf(&self, blk: u64, arc: BlockBuf) -> KResult<()> {
        if arc.len as usize != self.block_size { return Err(EINVAL); }
        if !self.journaled {
            return self.write_block_direct(blk, &arc);
        }
        self.cache_insert(blk, arc.clone());
        let need_flush = {
            let mut tx = self.tx.lock();
            if !tx.dirty_runs.is_empty() {
                tx.dirty_runs_blocks = tx.dirty_runs_blocks.saturating_sub(runs_punch(&mut tx.dirty_runs, blk, 1));
            }
            tx.dirty_data.insert(blk, arc);
            tx.dirty_data.len() + tx.dirty_runs_blocks >= self.dirty_data_max_blocks
        };
        if need_flush {
            self.flush_dirty_data_locked(false)?;
        }
        Ok(())
    }

    /// Zero-copy extent-level handoff of a physically contiguous `RunSlice` (up to 1 MiB)
    /// into `cache.runs` and `tx.dirty_runs` (2 BTreeMap inserts instead of 512, 1 atomic
    /// `Arc::clone` instead of 256 per-page `frame::get`s). Caller MUST hold `meta_lock`.
    fn write_data_run_slice(&self, start_blk: u64, rs: RunSlice) -> KResult<()> {
        if rs.len == 0 { return Ok(()); }
        let count = rs.len;
        if !self.journaled {
            let dev_bs = self.dev.block_size() as u64;
            let bytes = count * 4096;
            if dev_bs > 0 && 4096 % dev_bs == 0 {
                self.dev.write_phys_dma((start_blk * 4096) / dev_bs, (rs.pfn() as u64) << 12, bytes, false)?;
            } else {
                crate::mm::with_frame_bytes(rs.pfn(), bytes, |slice| {
                    self.write_bytes_raw(start_blk * 4096, slice)
                })?;
            }
            let mut c = self.cache.write();
            self.cache_insert_run_locked(&mut c, start_blk, rs);
            return Ok(());
        }
        let need_flush = {
            let mut c = self.cache.write();
            self.cache_insert_run_locked(&mut c, start_blk, rs.clone());
            drop(c);
            let mut tx = self.tx.lock();
            let end_blk = start_blk + count as u64;
            if !tx.dirty_runs.is_empty() {
                tx.dirty_runs_blocks = tx.dirty_runs_blocks.saturating_sub(
                    runs_punch(&mut tx.dirty_runs, start_blk, count as u64),
                );
            }
            if !tx.dirty_data.is_empty() {
                let mut rm: Vec<u64> = Vec::new();
                for (&k, _) in tx.dirty_data.range(start_blk..end_blk) {
                    rm.push(k);
                }
                for k in rm {
                    tx.dirty_data.remove(&k);
                }
            }
            tx.dirty_runs.insert(start_blk, rs);
            tx.dirty_runs_blocks += count;
            tx.dirty_data.len() + tx.dirty_runs_blocks >= self.dirty_data_max_blocks
        };
        if need_flush {
            self.flush_dirty_data_locked(false)?;
        }
        Ok(())
    }

    /// File data block write (caller holds `meta_lock`): on journaled mounts, buffers
    /// in RAM (`dirty_data`) and flushes in coalesced runs BEFORE any JBD2 metadata
    /// commit (`data=ordered`), discarding dead writes automatically on `unlink`/`truncate`.
    fn write_data_block(&self, blk: u64, data: &[u8]) -> KResult<()> {
        if data.len() != self.block_size { return Err(EINVAL); }
        if !self.journaled {
            return self.write_block_direct(blk, data);
        }
        self.write_data_block_buf(blk, BlockBuf::from_slice(data)?)
    }

    /// Multi-block contiguous data write (`data.len() == count * block_size`, up to 1 MiB).
    /// Buffers in RAM (`dirty_data`) on journaled mounts so `fsync()` flushes via pipelined
    /// NVMe batches and temporary unlinked files incur zero disk I/O.
    fn write_data_run(&self, start_blk: u64, data: &[u8], phys_base: Option<u64>) -> KResult<()> {
        let bs = self.block_size;
        if data.is_empty() || data.len() % bs != 0 { return Err(EINVAL); }
        let nblks = data.len() / bs;
        if !self.journaled {
            let dev_bs = self.dev.block_size() as u64;
            if let Some(pa) = phys_base.filter(|&p| (p & 4095) == 0 && bs == 4096 && 4096 % dev_bs == 0) {
                self.dev.write_phys_dma((start_blk * 4096) / dev_bs, pa, data.len(), false)?;
            } else {
                self.write_bytes_raw(start_blk * bs as u64, data)?;
            }
            let mut bufs: Vec<BlockBuf> = Vec::with_capacity(nblks);
            for i in 0..nblks {
                bufs.push(BlockBuf::from_slice(&data[i * bs..(i + 1) * bs])?);
            }
            let mut c = self.cache.write();
            for (i, b) in bufs.into_iter().enumerate() {
                self.cache_insert_locked(&mut c, start_blk + i as u64, b);
            }
            return Ok(());
        }
        let mut bufs: Vec<BlockBuf> = Vec::with_capacity(nblks);
        for i in 0..nblks {
            bufs.push(BlockBuf::from_slice(&data[i * bs..(i + 1) * bs])?);
        }
        {
            let mut c = self.cache.write();
            for (i, b) in bufs.iter().enumerate() {
                self.cache_insert_locked(&mut c, start_blk + i as u64, b.clone());
            }
        }
        let need_flush = {
            let mut tx = self.tx.lock();
            if !tx.dirty_runs.is_empty() {
                tx.dirty_runs_blocks = tx.dirty_runs_blocks.saturating_sub(
                    runs_punch(&mut tx.dirty_runs, start_blk, nblks as u64),
                );
            }
            for (i, b) in bufs.into_iter().enumerate() {
                tx.dirty_data.insert(start_blk + i as u64, b);
            }
            tx.dirty_data.len() + tx.dirty_runs_blocks >= self.dirty_data_max_blocks
        };
        if need_flush {
            self.flush_dirty_data_locked(false)?;
        }
        Ok(())
    }

    /// Metadata block write: buffered in the active JBD2 transaction when
    /// journaling is enabled (skipping redundant cache updates until commit),
    /// otherwise written directly to disk.
    fn write_block(&self, blk: u64, data: &[u8]) -> KResult<()> {
        if data.len() != self.block_size { return Err(EINVAL); }
        {
            let mut tx = self.tx.lock();
            if tx.op_active {
                tx.op_dirty.insert(blk, data.to_vec());
                return Ok(());
            }
        }
        self.write_block_direct(blk, data)
    }

    fn set_incompat_recover(&self, enable: bool) -> KResult<()> {
        let sb_blk = 1024u64 / self.block_size as u64;
        let sb_off = (1024u64 % self.block_size as u64) as usize;
        let mut blk_buf = self.read_block(sb_blk)?.to_vec();
        let sb = &mut blk_buf[sb_off..sb_off + 1024];
        let mut incompat = u32_le(sb, 96);
        let new_incompat = if enable { incompat | EXT4_INCOMPAT_RECOVER } else { incompat & !EXT4_INCOMPAT_RECOVER };
        if new_incompat != incompat {
            incompat = new_incompat;
            put_u32(sb, 96, incompat);
            self.write_block_direct(sb_blk, &blk_buf)?;
            self.dev.flush()?;
        }
        Ok(())
    }

    /// Flush deferred `data=ordered` file data blocks and commit any buffered compound
    /// JBD2 transaction to disk (caller holds `meta_lock`).
    /// Returns `Ok((committed_jbd2, data_durable_via_fua))`.
    fn flush_pending_locked(&self, checkpoint_now: bool) -> KResult<(bool, bool)> {
        let has_meta = !self.tx.lock().pending_dirty.is_empty();
        // When there is no pending JBD2 metadata (data-only overwrite + fsync),
        // write dirty data with NVMe FUA to achieve durability in a single command!
        let (flushed_data, data_fua) = self.flush_dirty_data_locked(!has_meta && !checkpoint_now)?;
        let (dirty, freed) = {
            let tx = self.tx.lock();
            if tx.pending_dirty.is_empty() {
                return Ok((false, flushed_data && data_fua));
            }
            (tx.pending_dirty.clone(), tx.pending_freed.clone())
        };
        let commit_res = {
            let mut jg = self.journal.lock();
            if let Some(j) = jg.as_mut() {
                // Collect freed blocks that overlap previously-journaled metadata;
                // emit a coalesced JBD2 REVOKE block instead of forcing a full checkpoint!
                let mut revokes: Vec<u64> = Vec::new();
                for &b in &freed {
                    if j.is_journaled(b) || dirty.contains_key(&b) {
                        revokes.push(b);
                    }
                }
                j.commit_tx(&dirty, &revokes, checkpoint_now)
            } else {
                Ok(true)
            }
        };
        // Prepare cached BlockBufs for committed metadata outside the locks
        let mut cached_meta: Vec<(u64, BlockBuf)> = Vec::new();
        if commit_res.is_ok() {
            cached_meta.reserve(dirty.len());
            for (&blk, data) in &dirty {
                if let Ok(b) = BlockBuf::from_slice(data) {
                    cached_meta.push((blk, b));
                }
            }
        }
        let did_cp = match commit_res {
            Ok(cp) => cp,
            Err(e) => {
                {
                    let mut tx = self.tx.lock();
                    tx.pending_dirty.clear();
                    tx.pending_freed.clear();
                    tx.pending_since_ns = 0;
                }
                for &blk in dirty.keys() { self.invalidate_block(blk); }
                return Err(e);
            }
        };
        {
            let mut c = self.cache.write();
            for (blk, b) in &cached_meta {
                self.cache_insert_locked(&mut c, *blk, b.clone());
            }
        }
        {
            let mut tx = self.tx.lock();
            tx.pending_dirty.clear();
            tx.pending_freed.clear();
            tx.pending_since_ns = 0;
            if did_cp {
                tx.committed_meta.clear();
            } else {
                for (blk, b) in cached_meta {
                    tx.committed_meta.insert(blk, b);
                }
                for &b in &freed {
                    tx.committed_meta.remove(&b);
                }
            }
        }
        Ok((true, false))
    }

    /// Run a metadata mutation inside an atomic JBD2 compound transaction (caller holds `meta_lock`).
    /// Failed ops roll back cleanly without disturbing previously merged ops; completed ops
    /// batch into the open compound transaction and auto-commit on size/age thresholds or sync/fsync.
    fn with_tx<R>(&self, f: impl FnOnce() -> KResult<R>) -> KResult<R> {
        if self.journal.lock().is_none() {
            return f();
        }
        if !self.recover_set.load(Ordering::Relaxed) {
            self.set_incompat_recover(true)?;
            self.recover_set.store(true, Ordering::Relaxed);
        }
        {
            let mut tx = self.tx.lock();
            tx.op_active = true;
            tx.op_dirty.clear();
            tx.op_freed.clear();
        }
        let res = f();
        match res {
            Ok(v) => {
                let now = crate::time::now();
                let should_commit = {
                    let mut tx = self.tx.lock();
                    tx.op_active = false;
                    let op_dirty = core::mem::take(&mut tx.op_dirty);
                    let op_freed = core::mem::take(&mut tx.op_freed);
                    if !op_dirty.is_empty() {
                        if tx.pending_dirty.is_empty() {
                            tx.pending_since_ns = now;
                        }
                        tx.pending_dirty.extend(op_dirty);
                    }
                    for b in op_freed {
                        tx.pending_freed.insert(b);
                    }
                    !tx.pending_dirty.is_empty()
                        && (tx.pending_dirty.len() >= COMPOUND_TX_MAX_BLKS
                            || now.saturating_sub(tx.pending_since_ns) >= COMPOUND_TX_MAX_NS)
                };
                if should_commit {
                    self.flush_pending_locked(false)?;
                }
                Ok(v)
            }
            Err(e) => {
                // Roll back only the aborted operation's dirty metadata (cache was untouched)
                let mut tx = self.tx.lock();
                tx.op_active = false;
                tx.op_dirty.clear();
                tx.op_freed.clear();
                Err(e)
            }
        }
    }

    /// Collect all physical extents of an extent-tree inode (used to map journal inode 8).
    fn collect_inode_extents(&self, ino: u32) -> KResult<Vec<jbd2::JournalExtent>> {
        if ino == 0 || ino > self.inodes_count { return Err(ENOENT); }
        let group = (ino - 1) / self.inodes_per_group;
        let idx = ((ino - 1) % self.inodes_per_group) as u64;
        let gd = self.read_gdt(group)?;
        let byte_off = gd.inode_table * self.block_size as u64 + idx * self.inode_size as u64;
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let raw = self.read_block(blk)?;
        if off + 128 > raw.len() { return Err(EIO); }
        let d = &raw[off..off + 128];
        let flags = u32_le(d, 32);
        if (flags & EXT4_EXTENTS_FL) == 0 {
            return Err(EOPNOTSUPP);
        }
        let mut i_block = [0u8; 60];
        i_block.copy_from_slice(&d[40..100]);
        let mut out = Vec::new();
        self.collect_extent_node(&i_block, &mut out, 0)?;
        out.sort_by_key(|e| e.logical);
        Ok(out)
    }

    fn collect_extent_node(&self, buf: &[u8], out: &mut Vec<jbd2::JournalExtent>, level: usize) -> KResult<()> {
        if level > 6 || buf.len() < 12 || u16_le(buf, 0) != EXT4_EH_MAGIC {
            return Err(EIO);
        }
        let depth = u16_le(buf, 6);
        if depth == 0 {
            for e in parse_leaf_extents(buf)? {
                out.push(jbd2::JournalExtent {
                    logical: e.ee_block,
                    phys: e.ee_start,
                    len: e.len(),
                });
            }
            return Ok(());
        }
        for idx in parse_index_entries(buf)? {
            let child = self.read_block(idx.ei_leaf)?;
            self.collect_extent_node(&child, out, level + 1)?;
        }
        Ok(())
    }

    fn invalidate_block(&self, blk: u64) {
        let mut c = self.cache.write();
        c.map.remove(&blk);
        if !c.runs.is_empty() {
            c.runs_blocks = c.runs_blocks.saturating_sub(runs_punch(&mut c.runs, blk, 1));
        }
    }

    fn read_gdt(&self, group: u32) -> KResult<GroupDesc> {
        let byte_off = self.gdt_block * self.block_size as u64 + (group as u64) * (self.desc_size as u64);
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let b = self.read_block(blk)?;
        let has_hi = self.is_64bit && self.desc_size >= 64;
        let block_bitmap = (u32_le(&b, off) as u64) | if has_hi { (u32_le(&b, off + 32) as u64) << 32 } else { 0 };
        let inode_bitmap = (u32_le(&b, off + 4) as u64) | if has_hi { (u32_le(&b, off + 36) as u64) << 32 } else { 0 };
        let inode_table = (u32_le(&b, off + 8) as u64) | if has_hi { (u32_le(&b, off + 40) as u64) << 32 } else { 0 };
        let free_blocks = (u16_le(&b, off + 12) as u32) | if has_hi { (u16_le(&b, off + 44) as u32) << 16 } else { 0 };
        let free_inodes = (u16_le(&b, off + 14) as u32) | if has_hi { (u16_le(&b, off + 46) as u32) << 16 } else { 0 };
        let used_dirs = (u16_le(&b, off + 16) as u32) | if has_hi { (u16_le(&b, off + 48) as u32) << 16 } else { 0 };
        let flags = u16_le(&b, off + 18);
        let itable_unused = (u16_le(&b, off + 28) as u32) | if has_hi { (u16_le(&b, off + 50) as u32) << 16 } else { 0 };
        Ok(GroupDesc { block_bitmap, inode_bitmap, inode_table, free_blocks, free_inodes, used_dirs, flags, itable_unused })
    }

    fn write_gdt(&self, group: u32, gd: &GroupDesc) -> KResult<()> {
        let byte_off = self.gdt_block * self.block_size as u64 + (group as u64) * (self.desc_size as u64);
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let has_hi = self.is_64bit && self.desc_size >= 64;
        self.modify_block(blk, |b| {
            put_u16(b, off + 12, (gd.free_blocks & 0xffff) as u16);
            put_u16(b, off + 14, (gd.free_inodes & 0xffff) as u16);
            put_u16(b, off + 16, (gd.used_dirs & 0xffff) as u16);
            put_u16(b, off + 18, gd.flags);
            put_u16(b, off + 28, (gd.itable_unused & 0xffff) as u16);
            if has_hi {
                put_u16(b, off + 44, ((gd.free_blocks >> 16) & 0xffff) as u16);
                put_u16(b, off + 46, ((gd.free_inodes >> 16) & 0xffff) as u16);
                put_u16(b, off + 48, ((gd.used_dirs >> 16) & 0xffff) as u16);
                put_u16(b, off + 50, ((gd.itable_unused >> 16) & 0xffff) as u16);
            }
            Ok(())
        })
    }

    fn adjust_sb_counts(&self, delta_blocks: i64, delta_inodes: i64) -> KResult<()> {
        let sb_blk = 1024u64 / self.block_size as u64;
        let sb_off = (1024u64 % self.block_size as u64) as usize;
        let is_64 = self.is_64bit;
        self.modify_block(sb_blk, |blk_buf| {
            let sb = &mut blk_buf[sb_off..sb_off + 1024];
            if delta_blocks != 0 {
                let cur_lo = u32_le(sb, 12) as u64;
                let cur_hi = if is_64 { u32_le(sb, 344) as u64 } else { 0 };
                let cur = cur_lo | (cur_hi << 32);
                let next = if delta_blocks < 0 {
                    cur.saturating_sub((-delta_blocks) as u64)
                } else {
                    cur.saturating_add(delta_blocks as u64)
                };
                put_u32(sb, 12, (next & 0xffff_ffff) as u32);
                if is_64 {
                    put_u32(sb, 344, ((next >> 32) & 0xffff_ffff) as u32);
                }
            }
            if delta_inodes != 0 {
                let cur = u32_le(sb, 16) as u64;
                let next = if delta_inodes < 0 {
                    cur.saturating_sub((-delta_inodes) as u64)
                } else {
                    cur.saturating_add(delta_inodes as u64)
                };
                put_u32(sb, 16, next as u32);
            }
            Ok(())
        })
    }

    /// Allocate a contiguous run of `1..=want` physical blocks (caller holds `meta_lock`).
    /// Never reallocates blocks freed in an uncommitted compound JBD2 transaction
    /// (preserves `data=ordered` crash safety); flushes & retries once if needed.
    fn alloc_blocks(&self, want: u32) -> KResult<(u64, u32)> {
        let _ps = crate::prof::span(crate::prof::P::Ext4AllocBlk);
        if want == 0 { return Err(EINVAL); }
        for attempt in 0..2 {
            let start_g = self.next_alloc_group.load(Ordering::Relaxed) % self.num_groups.max(1);
            for step in 0..self.num_groups {
                let g = (start_g + step) % self.num_groups;
                let mut gd = self.read_gdt(g)?;
                if gd.free_blocks == 0 { continue; }
                let group_start = self.first_data_block as u64 + (g as u64) * (self.blocks_per_group as u64);
                if group_start >= self.blocks_count { continue; }
                let group_blocks = ((self.blocks_count - group_start).min(self.blocks_per_group as u64)) as usize;
                let group_end = group_start + group_blocks as u64;
                let hint_bit = if step == 0 {
                    (self.next_alloc_bit.load(Ordering::Relaxed) as usize).min(group_blocks)
                } else {
                    0
                };

                // Helper to scan `[from..to)` in `bmp`, avoiding `pending_freed`/`op_freed`,
                // mark `[start_bit..end_bit)` allocated in place, and return `Some((start_bit, got))`.
                let scan_and_set = |bmp: &mut [u8], pf: &BTreeSet<u64>, of: &[u64]| -> Option<(usize, u32)> {
                    let has_freed = pf.range(group_start..group_end).next().is_some()
                        || of.iter().any(|&b| b >= group_start && b < group_end);
                    let is_blocked = |bit: usize| -> bool {
                        if !has_freed { return false; }
                        let p = group_start + bit as u64;
                        pf.contains(&p) || of.contains(&p)
                    };
                    let find_in = |lo: usize, hi: usize| -> Option<usize> {
                        if lo >= hi { return None; }
                        let mut bit = lo;
                        while bit < hi && (bit & 7) != 0 {
                            if (bmp[bit / 8] & (1u8 << (bit & 7))) == 0 && !is_blocked(bit) {
                                return Some(bit);
                            }
                            bit += 1;
                        }
                        let end_byte = hi / 8;
                        let mut bi = bit / 8;
                        while bi < end_byte {
                            let v = bmp[bi];
                            if v != 0xff {
                                if !has_freed {
                                    return Some(bi * 8 + (!v).trailing_zeros() as usize);
                                }
                                let mut inv = !v;
                                while inv != 0 {
                                    let tz = inv.trailing_zeros() as usize;
                                    let cand = bi * 8 + tz;
                                    if !is_blocked(cand) { return Some(cand); }
                                    inv &= inv - 1;
                                }
                            }
                            bi += 1;
                        }
                        bit = end_byte * 8;
                        while bit < hi {
                            if (bmp[bit / 8] & (1u8 << (bit & 7))) == 0 && !is_blocked(bit) {
                                return Some(bit);
                            }
                            bit += 1;
                        }
                        None
                    };
                    let start_bit = find_in(hint_bit, group_blocks).or_else(|| find_in(0, hint_bit))?;
                    let max_end = group_blocks.min(start_bit + want as usize);
                    let mut end_bit = start_bit;
                    while end_bit < max_end
                        && (bmp[end_bit / 8] & (1u8 << (end_bit & 7))) == 0
                        && !is_blocked(end_bit)
                    {
                        end_bit += 1;
                    }
                    let got = (end_bit - start_bit) as u32;
                    if got == 0 { return None; }
                    for b in start_bit..end_bit {
                        bmp[b / 8] |= 1u8 << (b & 7);
                    }
                    Some((start_bit, got))
                };

                let found = if (gd.flags & EXT4_BG_BLOCK_UNINIT) != 0 {
                    let mut bmp = vec![0u8; self.block_size];
                    let res = {
                        let tx = self.tx.lock();
                        scan_and_set(&mut bmp, &tx.pending_freed, &tx.op_freed)
                    };
                    if res.is_some() {
                        self.write_block(gd.block_bitmap, &bmp)?;
                    }
                    res
                } else if self.journaled {
                    // Fast in-place path inside `tx.op_dirty` (0 allocs, 0 copies)
                    let mut res_opt: Option<Option<(usize, u32)>> = None;
                    let mut existing: Option<Vec<u8>> = None;
                    {
                        let mut tx = self.tx.lock();
                        if tx.op_active {
                            let tx_ref = &mut *tx;
                            if let Some(buf) = tx_ref.op_dirty.get_mut(&gd.block_bitmap) {
                                res_opt = Some(scan_and_set(buf, &tx_ref.pending_freed, &tx_ref.op_freed));
                            } else if let Some(pb) = tx_ref.pending_dirty.get(&gd.block_bitmap) {
                                existing = Some(pb.clone());
                            }
                        }
                    }
                    if let Some(r) = res_opt {
                        r
                    } else {
                        let mut bmp = match existing {
                            Some(v) => v,
                            None => self.read_block(gd.block_bitmap)?.to_vec(),
                        };
                        let res = {
                            let tx = self.tx.lock();
                            scan_and_set(&mut bmp, &tx.pending_freed, &tx.op_freed)
                        };
                        if res.is_some() {
                            self.write_block(gd.block_bitmap, &bmp)?;
                        }
                        res
                    }
                } else {
                    let mut bmp = self.read_block(gd.block_bitmap)?.to_vec();
                    let empty_pf = BTreeSet::new();
                    let res = scan_and_set(&mut bmp, &empty_pf, &[]);
                    if res.is_some() {
                        self.write_block_direct(gd.block_bitmap, &bmp)?;
                    }
                    res
                };

                let Some((start_bit, got)) = found else { continue };
                gd.free_blocks = gd.free_blocks.saturating_sub(got);
                gd.flags &= !EXT4_BG_BLOCK_UNINIT;
                self.write_gdt(g, &gd)?;
                self.adjust_sb_counts(-(got as i64), 0)?;
                self.next_alloc_group.store(g, Ordering::Relaxed);
                let next_b = start_bit + got as usize;
                self.next_alloc_bit.store(if next_b >= group_blocks { 0 } else { next_b as u32 }, Ordering::Relaxed);
                return Ok((group_start + start_bit as u64, got));
            }
            if attempt == 0 && !self.tx.lock().pending_freed.is_empty() {
                let _ = self.flush_pending_locked(true)?;
                continue;
            }
            break;
        }
        Err(ENOSPC)
    }

    /// Free `count` physical blocks starting at `start` (caller holds `meta_lock`).
    fn free_blocks(&self, mut start: u64, mut count: u32) -> KResult<()> {
        while count > 0 {
            if start < self.first_data_block as u64 || start >= self.blocks_count {
                return Err(EINVAL);
            }
            let rel = start - self.first_data_block as u64;
            let g = (rel / self.blocks_per_group as u64) as u32;
            let bit = (rel % self.blocks_per_group as u64) as u32;
            let n = count.min(self.blocks_per_group - bit);

            let mut gd = self.read_gdt(g)?;
            let mut freed = 0u32;
            let mut inline_freed = [0u64; 16];
            let mut inline_n = 0usize;
            let mut overflow_freed: Vec<u64> = Vec::new();
            self.modify_block_opt(gd.block_bitmap, |bmp| {
                for b in bit..(bit + n) {
                    let bi = (b / 8) as usize;
                    let mask = 1u8 << (b % 8);
                    let pblk = start + (b - bit) as u64;
                    if (bmp[bi] & mask) != 0 {
                        bmp[bi] &= !mask;
                        freed += 1;
                        if inline_n < inline_freed.len() {
                            inline_freed[inline_n] = pblk;
                            inline_n += 1;
                        } else {
                            overflow_freed.push(pblk);
                        }
                    }
                }
                Ok((freed > 0, ()))
            })?;
            // Invalidate cached data blocks in a single cache write lock
            {
                let mut c = self.cache.write();
                if !c.runs.is_empty() {
                    c.runs_blocks = c.runs_blocks.saturating_sub(runs_punch(&mut c.runs, start, n as u64));
                }
                for i in 0..n as u64 {
                    c.map.remove(&(start + i));
                }
            }
            if freed > 0 {
                {
                    let mut tx = self.tx.lock();
                    if !tx.dirty_runs.is_empty() {
                        tx.dirty_runs_blocks = tx.dirty_runs_blocks.saturating_sub(runs_punch(&mut tx.dirty_runs, start, n as u64));
                    }
                    for &pblk in &inline_freed[..inline_n] {
                        tx.dirty_data.remove(&pblk);
                        if tx.op_active { tx.op_freed.push(pblk); }
                    }
                    for &pblk in &overflow_freed {
                        tx.dirty_data.remove(&pblk);
                        if tx.op_active { tx.op_freed.push(pblk); }
                    }
                }
                gd.free_blocks = gd.free_blocks.saturating_add(freed);
                self.write_gdt(g, &gd)?;
                self.adjust_sb_counts(freed as i64, 0)?;
            }
            start += n as u64;
            count -= n;
        }
        Ok(())
    }

    /// Allocate a free inode number and zero its on-disk inode slot (caller holds `meta_lock`).
    /// Prefers `pref_group` (parent directory's block group) for metadata cache locality.
    fn alloc_inode(&self, is_dir: bool, pref_group: u32) -> KResult<u32> {
        let start_g = pref_group % self.num_groups.max(1);
        let cached_g = self.next_alloc_inode_group.load(Ordering::Relaxed);
        for step in 0..self.num_groups {
            let g = (start_g + step) % self.num_groups;
            let mut gd = self.read_gdt(g)?;
            if gd.free_inodes == 0 { continue; }
            let min_bit = if g == 0 { self.first_ino.saturating_sub(1) as usize } else { 0 };
            let max_bit = (self.inodes_per_group as usize)
                .min(self.inodes_count.saturating_sub(g * self.inodes_per_group) as usize);
            if min_bit >= max_bit { continue; }
            let hint_bit = if g == cached_g {
                (self.next_alloc_inode_bit.load(Ordering::Relaxed) as usize).clamp(min_bit, max_bit)
            } else {
                min_bit
            };

            let scan_inode = |bmp: &mut [u8]| -> Option<(u32, u32)> {
                let find_in = |lo: usize, hi: usize| -> Option<usize> {
                    if lo >= hi { return None; }
                    let mut bit = lo;
                    while bit < hi && (bit & 7) != 0 {
                        if (bmp[bit / 8] & (1u8 << (bit & 7))) == 0 { return Some(bit); }
                        bit += 1;
                    }
                    let end_byte = hi / 8;
                    let mut bi = bit / 8;
                    while bi < end_byte {
                        let v = bmp[bi];
                        if v != 0xff {
                            return Some(bi * 8 + (!v).trailing_zeros() as usize);
                        }
                        bi += 1;
                    }
                    bit = end_byte * 8;
                    while bit < hi {
                        if (bmp[bit / 8] & (1u8 << (bit & 7))) == 0 { return Some(bit); }
                        bit += 1;
                    }
                    None
                };
                let bit = find_in(hint_bit, max_bit).or_else(|| find_in(min_bit, hint_bit))?;
                bmp[bit / 8] |= 1u8 << (bit & 7);
                let ino = g * self.inodes_per_group + bit as u32 + 1;
                Some((bit as u32, ino))
            };

            let found = if (gd.flags & EXT4_BG_INODE_UNINIT) != 0 {
                let mut bmp = vec![0u8; self.block_size];
                let r = scan_inode(&mut bmp);
                if r.is_some() {
                    self.write_block(gd.inode_bitmap, &bmp)?;
                }
                r
            } else {
                self.modify_block_opt(gd.inode_bitmap, |bmp| {
                    let r = scan_inode(bmp);
                    Ok((r.is_some(), r))
                })?
            };
            let Some((idx, ino)) = found else { continue };

            gd.free_inodes = gd.free_inodes.saturating_sub(1);
            if is_dir {
                gd.used_dirs = gd.used_dirs.saturating_add(1);
            }
            gd.flags &= !EXT4_BG_INODE_UNINIT;
            let used_limit = self.inodes_per_group.saturating_sub(gd.itable_unused);
            if idx >= used_limit {
                gd.itable_unused = self.inodes_per_group.saturating_sub(idx + 1);
            }
            self.write_gdt(g, &gd)?;
            self.adjust_sb_counts(0, -1)?;

            // Zero the entire on-disk inode slot in place before initialization
            let byte_off = gd.inode_table * self.block_size as u64 + (idx as u64) * (self.inode_size as u64);
            let blk = byte_off / self.block_size as u64;
            let off = (byte_off % self.block_size as u64) as usize;
            let isz = self.inode_size;
            self.modify_block(blk, |raw| {
                raw[off..off + isz].fill(0);
                Ok(())
            })?;
            self.next_alloc_inode_group.store(g, Ordering::Relaxed);
            self.next_alloc_inode_bit.store(if (idx as usize) + 1 >= max_bit { min_bit as u32 } else { idx + 1 }, Ordering::Relaxed);
            return Ok(ino);
        }
        Err(ENOSPC)
    }

    /// Free an inode: clear disk slot + set `i_dtime`, clear inode bitmap, update GDT & superblock.
    fn free_inode(&self, ino: u32, is_dir: bool) -> KResult<()> {
        if ino < self.first_ino || ino > self.inodes_count { return Err(EINVAL); }
        let g = (ino - 1) / self.inodes_per_group;
        let idx = (ino - 1) % self.inodes_per_group;
        let mut gd = self.read_gdt(g)?;

        // Clear inode fields on disk and set non-zero i_dtime so e2fsck is happy
        let byte_off = gd.inode_table * self.block_size as u64 + (idx as u64) * (self.inode_size as u64);
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let isz = self.inode_size;
        let dtime = now_sec().max(1) as u32;
        self.modify_block(blk, |raw| {
            raw[off..off + isz].fill(0);
            put_u32(raw, off + 20, dtime); // i_dtime
            Ok(())
        })?;

        // Clear inode bitmap bit in place
        let bi = (idx / 8) as usize;
        let mask = 1u8 << (idx % 8);
        let cleared = self.modify_block_opt(gd.inode_bitmap, |bmp| {
            if (bmp[bi] & mask) != 0 {
                bmp[bi] &= !mask;
                Ok((true, true))
            } else {
                Ok((false, false))
            }
        })?;
        if cleared {
            gd.free_inodes = gd.free_inodes.saturating_add(1);
            if is_dir {
                gd.used_dirs = gd.used_dirs.saturating_sub(1);
            }
            self.write_gdt(g, &gd)?;
            self.adjust_sb_counts(0, 1)?;
            // Reuse recently freed inode slot in the active group so short-lived
            // create/unlink bursts stay hot in a single inode-table block.
            if g == self.next_alloc_inode_group.load(Ordering::Relaxed) {
                self.next_alloc_inode_bit.fetch_min(idx, Ordering::Relaxed);
            }
        }
        self.inodes.write().remove(&ino);
        Ok(())
    }

    fn write_inode_disk(&self, ino: u32, m: &InodeMeta) -> KResult<()> {
        let g = (ino - 1) / self.inodes_per_group;
        let idx = ((ino - 1) % self.inodes_per_group) as u64;
        let gd = self.read_gdt(g)?;
        let byte_off = gd.inode_table * self.block_size as u64 + idx * (self.inode_size as u64);
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let isz = self.inode_size;
        let extra = self.extra_isize;
        self.modify_block(blk, |raw| {
            if off + 128 > raw.len() { return Err(EIO); }
            let d = &mut raw[off..off + isz];
            put_u16(d, 0, (m.mode & 0xffff) as u16);
            put_u16(d, 2, (m.uid & 0xffff) as u16);
            put_u32(d, 4, (m.size & 0xffff_ffff) as u32);
            put_u32(d, 8, m.atime as u32);
            put_u32(d, 12, m.ctime as u32);
            put_u32(d, 16, m.mtime as u32);
            put_u32(d, 20, 0); // i_dtime == 0 for live inodes
            put_u16(d, 24, (m.gid & 0xffff) as u16);
            put_u16(d, 26, (m.nlink & 0xffff) as u16);
            put_u32(d, 28, (m.blocks & 0xffff_ffff) as u32);
            put_u32(d, 32, m.flags);
            d[40..100].copy_from_slice(&m.i_block);
            if (m.mode & S_IFMT) == S_IFREG {
                put_u32(d, 108, ((m.size >> 32) & 0xffff_ffff) as u32);
            }
            put_u16(d, 120, ((m.uid >> 16) & 0xffff) as u16);
            put_u16(d, 122, ((m.gid >> 16) & 0xffff) as u16);
            if isz > 128 && extra > 0 && u16_le(d, 128) == 0 {
                put_u16(d, 128, extra);
            }
            Ok(())
        })
    }

    /// Read an inode-table block with 32 KiB (8-block = 128-inode) contiguous NVMe
    /// readahead on cold cache miss, amortizing `git`/`cargo` inode storms by up to 8x.
    fn read_itable_block(&self, blk: u64, itable_end: u64) -> KResult<BlockBuf> {
        {
            let tx = self.tx.lock();
            if tx.op_active {
                if let Some(b) = tx.op_dirty.get(&blk) {
                    return BlockBuf::from_slice(b);
                }
            }
            if let Some(b) = tx.pending_dirty.get(&blk) {
                return BlockBuf::from_slice(b);
            }
        }
        if let Some(b) = self.cache.read().map.get(&blk) {
            return Ok(b.clone());
        }
        let committed = self.tx.lock().committed_meta.get(&blk).cloned();
        if let Some(b) = committed {
            self.cache_insert(blk, b.clone());
            return Ok(b);
        }
        let dev_bs = self.dev.block_size() as u64;
        let ra = (itable_end.saturating_sub(blk)).min(8) as usize;
        if ra > 1 && self.block_size == 4096 && dev_bs > 0 && 4096 % dev_bs == 0 {
            let _ps = crate::prof::span(crate::prof::P::Ext4ReadMiss);
            let mut pfns = [0usize; 8];
            let mut allocated = 0usize;
            while allocated < ra {
                match frame::alloc_page() {
                    Some(p) => { pfns[allocated] = p; allocated += 1; }
                    None => break,
                }
            }
            if allocated > 0 {
                if self.dev.read_pages_dma((blk * 4096) / dev_bs, &pfns[..allocated]).is_ok() {
                    let mut target: Option<BlockBuf> = None;
                    let mut c = self.cache.write();
                    for i in 0..allocated {
                        let b = BlockBuf::from_pfn(pfns[i], 4096);
                        let bno = blk + i as u64;
                        if i == 0 {
                            target = Some(b.clone());
                        }
                        if !c.map.contains_key(&bno) {
                            self.cache_insert_locked(&mut c, bno, b);
                        }
                    }
                    if let Some(t) = target {
                        return Ok(t);
                    }
                } else {
                    for &p in &pfns[..allocated] {
                        frame::put(p);
                    }
                }
            }
        }
        self.read_block(blk)
    }

    fn load_inode(self: &Arc<Self>, ino: u32) -> KResult<Arc<Ext4Inode>> {
        if ino == 0 || ino > self.inodes_count { return Err(ENOENT); }
        if let Some(cached) = self.inodes.read().get(&ino) {
            return Ok(cached.clone());
        }
        let group = (ino - 1) / self.inodes_per_group;
        let idx = ((ino - 1) % self.inodes_per_group) as u64;
        let gd = self.read_gdt(group)?;
        let byte_off = gd.inode_table * self.block_size as u64 + idx * self.inode_size as u64;
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let itable_blks = ((self.inodes_per_group as u64) * (self.inode_size as u64)).div_ceil(self.block_size as u64);
        let raw = self.read_itable_block(blk, gd.inode_table + itable_blks)?;
        if off + 128 > raw.len() { return Err(EIO); }
        let d = &raw[off..off + 128];

        let mode = u16_le(d, 0) as u32;
        let uid = (u16_le(d, 2) as u32) | ((u16_le(d, 120) as u32) << 16);
        let size_lo = u32_le(d, 4) as u64;
        let atime = u32_le(d, 8) as i64;
        let ctime = u32_le(d, 12) as i64;
        let mtime = u32_le(d, 16) as i64;
        let gid = (u16_le(d, 24) as u32) | ((u16_le(d, 122) as u32) << 16);
        let nlink = u16_le(d, 26) as u32;
        let blocks = u32_le(d, 28) as u64;
        let flags = u32_le(d, 32);
        let size_hi = if (mode & S_IFMT) == S_IFREG { u32_le(d, 108) as u64 } else { 0 };
        let size = size_lo | (size_hi << 32);
        let mut i_block = [0u8; 60];
        i_block.copy_from_slice(&d[40..100]);

        let node = Arc::new(Ext4Inode {
            fs: self.clone(),
            ino,
            inner: RawSpinLock::new(InodeMeta {
                mode,
                uid,
                gid,
                nlink,
                size,
                blocks,
                flags,
                atime,
                mtime,
                ctime,
                i_block,
            }),
            pages: RawRwLock::new(BTreeMap::new()),
            dentries: RawRwLock::new(BTreeMap::new()),
            dir_complete: AtomicBool::new(false),
            ra_lock: SleepMutex::new(()),
            dirty_gen: AtomicU64::new(0),
        });
        let mut map = self.inodes.write();
        if let Some(existing) = map.get(&ino) {
            return Ok(existing.clone());
        }
        map.insert(ino, node.clone());
        Ok(node)
    }

    fn free_extent_node(&self, node_buf: &[u8]) -> KResult<()> {
        if node_buf.len() < 12 || u16_le(node_buf, 0) != EXT4_EH_MAGIC { return Err(EIO); }
        let entries = u16_le(node_buf, 2) as usize;
        let depth = u16_le(node_buf, 6);
        if 12 + entries * 12 > node_buf.len() { return Err(EIO); }
        if depth == 0 {
            for i in 0..entries {
                let o = 12 + i * 12;
                let raw_len = u16_le(node_buf, o + 4);
                let len = if raw_len > 32768 { (raw_len - 32768) as u32 } else { raw_len as u32 };
                let start_hi = u16_le(node_buf, o + 6) as u64;
                let start_lo = u32_le(node_buf, o + 8) as u64;
                let phys = (start_hi << 32) | start_lo;
                if len > 0 {
                    self.free_blocks(phys, len)?;
                }
            }
        } else {
            for i in 0..entries {
                let o = 12 + i * 12;
                let leaf_lo = u32_le(node_buf, o + 4) as u64;
                let leaf_hi = u16_le(node_buf, o + 8) as u64;
                let child_blk = (leaf_hi << 32) | leaf_lo;
                let child_buf = self.read_block(child_blk)?;
                self.free_extent_node(&child_buf)?;
                self.free_blocks(child_blk, 1)?;
            }
        }
        Ok(())
    }
}

/// Mount an `ext4` filesystem backed by `dev` and return its root directory inode.
pub fn mount(dev: Arc<dyn BlockDevice>) -> KResult<Arc<dyn Inode>> {
    let mut sb = [0u8; 1024];
    let bs_dev = dev.block_size() as u64;
    let lba = 1024 / bs_dev;
    let off = (1024 % bs_dev) as usize;
    let nsec = ((off + 1024 + bs_dev as usize - 1) / bs_dev as usize).max(1);
    let mut tmp = vec![0u8; nsec * bs_dev as usize];
    dev.read_blocks(lba, &mut tmp)?;
    sb.copy_from_slice(&tmp[off..off + 1024]);

    if u16_le(&sb, 56) != EXT4_SUPER_MAGIC {
        return Err(EINVAL);
    }
    let inodes_count = u32_le(&sb, 0);
    let blocks_lo = u32_le(&sb, 4) as u64;
    let first_data_block = u32_le(&sb, 20);
    let log_bs = u32_le(&sb, 24);
    if log_bs > 6 { return Err(EINVAL); }
    let block_size = 1024usize << log_bs;
    let blocks_per_group = u32_le(&sb, 32);
    let inodes_per_group = u32_le(&sb, 40);
    if blocks_per_group == 0 || inodes_per_group == 0 || inodes_count == 0 {
        return Err(EINVAL);
    }
    let rev = u32_le(&sb, 76);
    let first_ino = if rev >= 1 { u32_le(&sb, 84).max(11) } else { 11 };
    let inode_size = if rev >= 1 { (u16_le(&sb, 88) as usize).max(128) } else { 128 };
    let compat = u32_le(&sb, 92);
    let incompat = u32_le(&sb, 96);
    let ro_compat = u32_le(&sb, 100);
    let has_journal = (compat & EXT4_COMPAT_HAS_JOURNAL) != 0;
    let journal_inum = if has_journal { u32_le(&sb, 224) } else { 0 };
    let is_64bit = (incompat & EXT4_INCOMPAT_64BIT) != 0;
    let blocks_hi = if is_64bit { u32_le(&sb, 336) as u64 } else { 0 };
    let blocks_count = blocks_lo | (blocks_hi << 32);
    if blocks_count <= first_data_block as u64 { return Err(EINVAL); }
    let num_groups = (blocks_count - first_data_block as u64).div_ceil(blocks_per_group as u64) as u32;

    let raw_desc_sz = if is_64bit { u16_le(&sb, 254) as usize } else { 32 };
    let desc_size = if raw_desc_sz >= 32 { raw_desc_sz } else { 32 };
    let gdt_block = if block_size == 1024 { 2 } else { 1 };

    let extra_isize = if (ro_compat & EXT4_RO_COMPAT_EXTRA_ISIZE) != 0 && inode_size > 128 {
        let min_es = u16_le(&sb, 348);
        let want_es = u16_le(&sb, 350);
        want_es.max(min_es).min((inode_size - 128) as u16)
    } else {
        0
    };

    let dev_ro = !dev.writable(0, dev.num_blocks());
    if dev_ro { crate::println!("ext4: {} is read-only (no write grant); mounting read-only", dev.name()) }
    let csum_ro = (ro_compat & EXT4_RO_COMPAT_METADATA_CSUM) != 0;
    let needs_recover = (incompat & EXT4_INCOMPAT_RECOVER) != 0;

    let total_pages = frame::npages();
    let cache_max_blocks = if total_pages >= 1_048_576 {
        131_072 // 512 MiB block cache on >= 4 GiB RAM
    } else if total_pages >= 524_288 {
        65_536 // 256 MiB block cache on >= 2 GiB RAM
    } else if total_pages >= 131_072 {
        16_384 // 64 MiB block cache on >= 512 MiB RAM
    } else {
        2_048  // 8 MiB block cache on small VMs
    };

    let mut fs_inner = Ext4Fs {
        dev: dev.clone(),
        dev_id: fs::alloc_ino(),
        block_size,
        blocks_count,
        inodes_count,
        first_data_block,
        first_ino,
        blocks_per_group,
        inodes_per_group,
        num_groups,
        inode_size,
        extra_isize,
        desc_size,
        is_64bit,
        read_only: dev_ro || csum_ro,
        journaled: false,
        gdt_block,
        next_alloc_group: AtomicU32::new(0),
        next_alloc_bit: AtomicU32::new(0),
        next_alloc_inode_group: AtomicU32::new(0),
        next_alloc_inode_bit: AtomicU32::new(0),
        dirty_gen: AtomicU64::new(1),
        synced_gen: AtomicU64::new(1),
        recover_set: AtomicBool::new(needs_recover),
        meta_lock: SleepMutex::new(()),
        journal: SleepMutex::new(None),
        tx: RawSpinLock::new(TxState::default()),
        cache: RawRwLock::new(BlockCache::default()),
        cache_max_blocks,
        dirty_data_max_blocks: (cache_max_blocks / 4).clamp(1024, 32_768),
        inodes: RawRwLock::new(BTreeMap::new()),
    };

    if !fs_inner.read_only && has_journal && journal_inum != 0 {
        match fs_inner.collect_inode_extents(journal_inum)
            .and_then(|exts| jbd2::Journal::open_and_recover(dev.clone(), block_size, exts))
        {
            Ok((j, txs, blks)) => {
                if txs > 0 || needs_recover {
                    {
                        let mut c = fs_inner.cache.write();
                        c.map.clear();
                        c.fifo.clear();
                    }
                    let _ = fs_inner.set_incompat_recover(false);
                    fs_inner.recover_set.store(false, Ordering::Relaxed);
                }
                if txs > 0 {
                    crate::println!("ext4: {} jbd2 recovered {} tx(s) ({} blocks)", dev.name(), txs, blks);
                } else {
                    crate::println!("ext4: {} jbd2 journal enabled (data=ordered)", dev.name());
                }
                *fs_inner.journal.lock() = Some(j);
                fs_inner.journaled = true;
            }
            Err(e) => {
                crate::println!("ext4: {} journal unsupported/corrupt ({:?}); mounting read-only", dev.name(), e);
                fs_inner.read_only = true;
            }
        }
    } else if needs_recover {
        fs_inner.read_only = true;
    }

    if fs_inner.read_only && !dev_ro {
        crate::println!(
            "ext4: mounting {} read-only (ro_compat={:#x}, incompat={:#x}; format with -O ^metadata_csum for R/W)",
            dev.name(), ro_compat, incompat
        );
    }

    let fs = Arc::new(fs_inner);
    if !fs.read_only && fs.journal.lock().is_some() {
        MOUNTED_EXT4.lock().push(Arc::downgrade(&fs));
    }
    let root = fs.load_inode(2)?;
    Ok(root as Arc<dyn Inode>)
}
