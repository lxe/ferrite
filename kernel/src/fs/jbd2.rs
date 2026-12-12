//! Minimalist ext4 JBD2 (Journaling Block Device 2) metadata journal.
#![deny(unsafe_code)]
//!
//! Supports Linux-compatible JBD2 superblock v1/v2 (`s_incompat` up to
//! `REVOKE | 64BIT`), full 3-pass crash recovery (`PASS_SCAN -> PASS_REVOKE ->
//! PASS_REPLAY`), `JBD2_FLAG_ESCAPE` magic escaping, and `data=ordered` atomic
//! metadata transactions with NVMe/block `flush()` barriers.
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use crate::blk::BlockDevice;
use crate::errno::*;

const JBD2_MAGIC: u32 = 0xC03B_3998;

const JBD2_DESCRIPTOR_BLOCK: u32 = 1;
const JBD2_COMMIT_BLOCK: u32 = 2;
const JBD2_SUPERBLOCK_V1: u32 = 3;
const JBD2_SUPERBLOCK_V2: u32 = 4;
const JBD2_REVOKE_BLOCK: u32 = 5;

const JBD2_FLAG_ESCAPE: u16 = 0x01;
const JBD2_FLAG_SAME_UUID: u16 = 0x02;
const JBD2_FLAG_LAST_TAG: u16 = 0x08;

const JBD2_FEATURE_INCOMPAT_REVOKE: u32 = 0x01;
const JBD2_FEATURE_INCOMPAT_64BIT: u32 = 0x02;
const JBD2_SUPPORTED_INCOMPAT: u32 = JBD2_FEATURE_INCOMPAT_REVOKE | JBD2_FEATURE_INCOMPAT_64BIT;

#[inline]
fn be16(b: &[u8], o: usize) -> u16 { u16::from_be_bytes([b[o], b[o + 1]]) }
#[inline]
fn be32(b: &[u8], o: usize) -> u32 { u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
#[inline]
fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7]])
}
#[inline]
fn put_be16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_be_bytes()); }
#[inline]
fn put_be32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_be_bytes()); }
#[inline]
fn put_be64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_be_bytes()); }

#[derive(Clone, Copy)]
pub struct JournalExtent {
    pub logical: u32,
    pub phys: u64,
    pub len: u32,
}

pub struct Journal {
    dev: Arc<dyn BlockDevice>,
    block_size: usize,
    extents: Vec<JournalExtent>,
    sb_raw: Vec<u8>,
    maxlen: u32,
    first: u32,
    sequence: u32,
    head: u32,
    start: u32,
    incompat: u32,
    uuid: [u8; 16],
    uncheckpointed: u32,
    journaled_blks: BTreeSet<u64>,
    uncheckpointed_home: BTreeMap<u64, Vec<u8>>,
    /// Reusable scratch buffers for `commit_tx` / `checkpoint` (zero per-commit heap allocs).
    desc_buf: Vec<u8>,
    run_buf: Vec<u8>,
}

#[derive(Clone, Copy)]
struct ReplayTag {
    fs_blk: u64,
    jdata_blk: u32,
    escaped: bool,
}

struct ScannedTx {
    seq: u32,
    tags: Vec<ReplayTag>,
}

impl Journal {
    #[inline]
    fn is_64bit(&self) -> bool { (self.incompat & JBD2_FEATURE_INCOMPAT_64BIT) != 0 }

    #[inline]
    fn tag_base_size(&self) -> usize { if self.is_64bit() { 12 } else { 8 } }

    #[inline]
    fn next_jblk(&self, cur: u32) -> u32 {
        let n = cur + 1;
        if n >= self.maxlen { self.first } else { n }
    }

    fn map_jblk(&self, jblk: u32) -> KResult<u64> {
        let idx = self.extents.partition_point(|e| e.logical.saturating_add(e.len) <= jblk);
        if idx < self.extents.len() {
            let e = self.extents[idx];
            if jblk >= e.logical && jblk < e.logical.saturating_add(e.len) {
                return Ok(e.phys + (jblk - e.logical) as u64);
            }
        }
        Err(EIO)
    }

    fn read_fs_block(&self, fs_blk: u64, dst: &mut [u8]) -> KResult<()> {
        let dev_bs = self.dev.block_size() as u64;
        let byte_off = fs_blk * self.block_size as u64;
        if byte_off % dev_bs != 0 || (dst.len() as u64) % dev_bs != 0 {
            return Err(EIO);
        }
        self.dev.read_blocks(byte_off / dev_bs, dst)
    }

    fn write_fs_block(&self, fs_blk: u64, src: &[u8]) -> KResult<()> {
        let dev_bs = self.dev.block_size() as u64;
        let byte_off = fs_blk * self.block_size as u64;
        if byte_off % dev_bs != 0 || (src.len() as u64) % dev_bs != 0 {
            return Err(EIO);
        }
        self.dev.write_blocks(byte_off / dev_bs, src)
    }

    fn read_jblk(&self, jblk: u32, dst: &mut [u8]) -> KResult<()> {
        let p = self.map_jblk(jblk)?;
        self.read_fs_block(p, dst)
    }

    fn write_jblk(&self, jblk: u32, src: &[u8]) -> KResult<()> {
        let p = self.map_jblk(jblk)?;
        self.write_fs_block(p, src)
    }

    fn write_jblk_fua(&self, jblk: u32, src: &[u8]) -> KResult<()> {
        let p = self.map_jblk(jblk)?;
        let dev_bs = self.dev.block_size() as u64;
        let byte_off = p * self.block_size as u64;
        if byte_off % dev_bs != 0 || (src.len() as u64) % dev_bs != 0 {
            return Err(EIO);
        }
        self.dev.write_blocks_fua(byte_off / dev_bs, src)
    }

    #[inline]
    pub fn is_journaled(&self, fs_blk: u64) -> bool {
        self.journaled_blks.contains(&fs_blk)
    }

    #[inline]
    pub fn supports_revoke(&self) -> bool {
        (self.incompat & JBD2_FEATURE_INCOMPAT_REVOKE) != 0
    }

    fn write_sb(&mut self) -> KResult<()> {
        put_be32(&mut self.sb_raw, 24, self.sequence);
        put_be32(&mut self.sb_raw, 28, self.start);
        let p = self.map_jblk(0)?;
        self.write_fs_block(p, &self.sb_raw)
    }

    /// Parse descriptor block tags (non-CSUM_V3 format).
    fn parse_descriptor_tags(&self, blk: &[u8]) -> Vec<(u64, bool)> {
        let mut out = Vec::new();
        let mut off = 12usize;
        let base_sz = self.tag_base_size();
        while off + base_sz <= self.block_size {
            let blk_lo = be32(blk, off) as u64;
            let flags = be16(blk, off + 6);
            let blk_hi = if self.is_64bit() { be32(blk, off + 8) as u64 } else { 0 };
            let fs_blk = (blk_hi << 32) | blk_lo;
            out.push((fs_blk, (flags & JBD2_FLAG_ESCAPE) != 0));
            off += base_sz;
            if (flags & JBD2_FLAG_SAME_UUID) == 0 {
                off += 16;
            }
            if (flags & JBD2_FLAG_LAST_TAG) != 0 {
                break;
            }
        }
        out
    }

    /// Open journal inode 8's extent map and perform full 3-pass JBD2 recovery
    /// if `s_start != 0`. Returns `(Journal, replayed_txs, replayed_blocks)`.
    pub fn open_and_recover(
        dev: Arc<dyn BlockDevice>,
        block_size: usize,
        extents: Vec<JournalExtent>,
    ) -> KResult<(Self, u32, u32)> {
        if extents.is_empty() || block_size < 1024 {
            return Err(EINVAL);
        }
        let mut sb_raw = vec![0u8; block_size];
        let mut j = Journal {
            dev,
            block_size,
            extents,
            sb_raw: Vec::new(),
            maxlen: 0,
            first: 1,
            sequence: 1,
            head: 1,
            start: 0,
            incompat: 0,
            uuid: [0; 16],
            uncheckpointed: 0,
            journaled_blks: BTreeSet::new(),
            uncheckpointed_home: BTreeMap::new(),
            desc_buf: vec![0u8; block_size],
            run_buf: Vec::new(),
        };
        j.read_jblk(0, &mut sb_raw)?;
        let magic = be32(&sb_raw, 0);
        let btype = be32(&sb_raw, 4);
        if magic != JBD2_MAGIC || (btype != JBD2_SUPERBLOCK_V1 && btype != JBD2_SUPERBLOCK_V2) {
            return Err(EINVAL);
        }
        let j_bs = be32(&sb_raw, 12) as usize;
        let maxlen = be32(&sb_raw, 16);
        let first = be32(&sb_raw, 20);
        let sequence = be32(&sb_raw, 24);
        let start = be32(&sb_raw, 28);
        let incompat = if btype == JBD2_SUPERBLOCK_V2 { be32(&sb_raw, 40) } else { 0 };
        if j_bs != block_size || first == 0 || maxlen <= first + 4 {
            return Err(EINVAL);
        }
        if (incompat & !JBD2_SUPPORTED_INCOMPAT) != 0 {
            return Err(EOPNOTSUPP);
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&sb_raw[48..64]);

        j.sb_raw = sb_raw;
        j.maxlen = maxlen;
        j.first = first;
        j.sequence = sequence.max(1);
        j.head = first;
        j.start = start;
        j.incompat = incompat;
        j.uuid = uuid;

        let mut replayed_txs = 0u32;
        let mut replayed_blks = 0u32;
        if j.start != 0 && j.start >= j.first && j.start < j.maxlen {
            let (txs, blks) = j.recover()?;
            replayed_txs = txs;
            replayed_blks = blks;
        } else if j.start != 0 {
            // Corrupt start pointer: refuse unsafe R/W mount
            return Err(EIO);
        }
        Ok((j, replayed_txs, replayed_blks))
    }

    /// Standard 3-pass JBD2 recovery: PASS_SCAN -> PASS_REVOKE -> PASS_REPLAY.
    fn recover(&mut self) -> KResult<(u32, u32)> {
        let mut blk = vec![0u8; self.block_size];
        let mut cur = self.start;
        let mut seq = self.sequence;
        let mut visited = 0u32;
        let max_scan = self.maxlen - self.first;

        // Pass 1: PASS_SCAN — find all complete committed transactions
        let mut committed: Vec<ScannedTx> = Vec::new();
        let mut pending_tags: Vec<ReplayTag> = Vec::new();
        let mut revoke_blocks: Vec<(u32, u32)> = Vec::new(); // (jblk, tx_seq)

        while visited < max_scan {
            self.read_jblk(cur, &mut blk)?;
            if be32(&blk, 0) != JBD2_MAGIC {
                break;
            }
            let btype = be32(&blk, 4);
            let bseq = be32(&blk, 8);
            if bseq != seq {
                break;
            }
            match btype {
                JBD2_DESCRIPTOR_BLOCK => {
                    let tags = self.parse_descriptor_tags(&blk);
                    cur = self.next_jblk(cur);
                    visited += 1;
                    if visited + tags.len() as u32 > max_scan {
                        break;
                    }
                    for (fs_blk, escaped) in tags {
                        pending_tags.push(ReplayTag { fs_blk, jdata_blk: cur, escaped });
                        cur = self.next_jblk(cur);
                        visited += 1;
                    }
                }
                JBD2_REVOKE_BLOCK => {
                    revoke_blocks.push((cur, seq));
                    cur = self.next_jblk(cur);
                    visited += 1;
                }
                JBD2_COMMIT_BLOCK => {
                    let tags = core::mem::take(&mut pending_tags);
                    committed.push(ScannedTx { seq, tags });
                    seq = seq.wrapping_add(1);
                    if seq == 0 { seq = 1; }
                    cur = self.next_jblk(cur);
                    visited += 1;
                }
                _ => break,
            }
        }

        // Pass 2: PASS_REVOKE — build map of fs_blk -> highest committed revoke seq
        let max_commit_seq = committed.last().map(|t| t.seq);
        let mut revoked: BTreeMap<u64, u32> = BTreeMap::new();
        if let Some(max_seq) = max_commit_seq {
            let entry_sz = if self.is_64bit() { 8 } else { 4 };
            for (r_jblk, r_seq) in revoke_blocks {
                // Only honor revoke blocks belonging to committed transactions
                if seq_after(r_seq, max_seq) { continue; }
                self.read_jblk(r_jblk, &mut blk)?;
                let count = (be32(&blk, 12) as usize).min(self.block_size);
                let mut off = 16usize;
                while off + entry_sz <= count {
                    let fs_blk = if entry_sz == 8 { be64(&blk, off) } else { be32(&blk, off) as u64 };
                    let entry = revoked.entry(fs_blk).or_insert(r_seq);
                    if seq_after(r_seq, *entry) { *entry = r_seq; }
                    off += entry_sz;
                }
            }
        }

        // Pass 3: PASS_REPLAY — apply non-revoked blocks from committed transactions
        let mut replayed_blks = 0u32;
        for tx in &committed {
            for tag in &tx.tags {
                if let Some(&r_seq) = revoked.get(&tag.fs_blk) {
                    if !seq_after(tx.seq, r_seq) {
                        continue;
                    }
                }
                self.read_jblk(tag.jdata_blk, &mut blk)?;
                if tag.escaped {
                    put_be32(&mut blk, 0, JBD2_MAGIC);
                }
                self.write_fs_block(tag.fs_blk, &blk)?;
                replayed_blks += 1;
            }
        }

        // Persist replayed home blocks, then mark journal clean
        { let _f = crate::prof::span(crate::prof::P::Jbd2Flush); self.dev.flush()?; }
        self.sequence = seq;
        self.start = 0;
        self.head = self.first;
        self.uncheckpointed = 0;
        self.write_sb()?;
        { let _f = crate::prof::span(crate::prof::P::Jbd2Flush); self.dev.flush()?; }

        Ok((committed.len() as u32, replayed_blks))
    }

    /// Atomically journal a batch of dirty metadata blocks (plus optional JBD2
    /// `REVOKE` blocks for freed previously-journaled blocks).
    ///
    /// Caller must already have written any associated file data blocks to disk
    /// (`data=ordered` semantics). Once the commit block is flushed to the journal
    /// ring, the transaction is durable & crash-recoverable; home-location writes
    /// are coalesced and deferred until `checkpoint()` (unless `checkpoint_now` is
    /// true or the deferred set reaches 512 blocks). Returns `Ok(true)` if a
    /// checkpoint was performed at the end of this commit.
    pub fn commit_tx(&mut self, dirty: &BTreeMap<u64, Vec<u8>>, revokes: &[u64], checkpoint_now: bool) -> KResult<bool> {
        let _ps = crate::prof::span(crate::prof::P::Jbd2Commit);
        if dirty.is_empty() && revokes.is_empty() {
            return Ok(false);
        }
        let ring_cap = self.maxlen - self.first;
        let bs = self.block_size;
        let base_sz = self.tag_base_size();
        let max_tags_per_desc = 1 + (bs - 12 - base_sz - 16) / base_sz;
        let num_blks = dirty.len();
        let num_descs = if num_blks > 0 { num_blks.div_ceil(max_tags_per_desc) } else { 0 };
        let revoke_entry_sz = if self.is_64bit() { 8 } else { 4 };
        let max_revokes_per_blk = (bs - 16) / revoke_entry_sz;
        let emit_revokes = !revokes.is_empty() && self.supports_revoke();
        let num_revoke_blks = if emit_revokes { revokes.len().div_ceil(max_revokes_per_blk) } else { 0 };
        let needed = (num_descs + num_blks + num_revoke_blks + 1) as u32;
        if needed >= ring_cap / 2 {
            return Err(ENOSPC);
        }

        // Checkpoint before wrapping past 25% of the ring (keeps room & bounds replay)
        if self.uncheckpointed + needed >= ring_cap / 4 {
            self.checkpoint()?;
        }

        // Transition journal from clean -> active (`s_start = head`)
        if self.start == 0 {
            self.start = self.head;
            self.write_sb()?;
            { let _f = crate::prof::span(crate::prof::P::Jbd2Flush); self.dev.flush()?; }
        }

        let seq = self.sequence;
        let entries: Vec<(u64, &[u8])> = dirty.iter().map(|(&k, v)| (k, v.as_slice())).collect();
        let mut cursor = self.head;
        let max_run_blks = ((256 * 1024) / bs).max(1);
        let mut desc_buf = core::mem::take(&mut self.desc_buf);
        if desc_buf.len() != bs { desc_buf.resize(bs, 0); }
        let mut run_buf = core::mem::take(&mut self.run_buf);
        run_buf.clear();
        let want_cap = (num_descs + num_blks + num_revoke_blks).min(max_run_blks) * bs;
        if run_buf.capacity() < want_cap {
            run_buf.reserve(want_cap - run_buf.len());
        }
        let mut run_start_phys: u64 = 0;
        let mut run_blks: usize = 0;

        let commit_io = (|| -> KResult<()> {
            // 1. Write descriptor block(s) + metadata payload copies into journal ring,
            //    coalescing contiguous physical journal blocks into multi-block NVMe writes.
            for chunk in entries.chunks(max_tags_per_desc) {
                desc_buf.fill(0);
                put_be32(&mut desc_buf, 0, JBD2_MAGIC);
                put_be32(&mut desc_buf, 4, JBD2_DESCRIPTOR_BLOCK);
                put_be32(&mut desc_buf, 8, seq);

                let mut off = 12usize;
                for (idx, &(fs_blk, data)) in chunk.iter().enumerate() {
                    let mut flags = 0u16;
                    if data.len() >= 4 && be32(data, 0) == JBD2_MAGIC {
                        flags |= JBD2_FLAG_ESCAPE;
                    }
                    if idx > 0 {
                        flags |= JBD2_FLAG_SAME_UUID;
                    }
                    if idx + 1 == chunk.len() {
                        flags |= JBD2_FLAG_LAST_TAG;
                    }
                    put_be32(&mut desc_buf, off, (fs_blk & 0xffff_ffff) as u32);
                    put_be16(&mut desc_buf, off + 4, 0); // checksum (none)
                    put_be16(&mut desc_buf, off + 6, flags);
                    if self.is_64bit() {
                        put_be32(&mut desc_buf, off + 8, (fs_blk >> 32) as u32);
                    }
                    off += base_sz;
                    if idx == 0 {
                        desc_buf[off..off + 16].copy_from_slice(&self.uuid);
                        off += 16;
                    }
                }

                let dp = self.map_jblk(cursor)?;
                if run_blks > 0 && (dp != run_start_phys + run_blks as u64 || run_blks >= max_run_blks) {
                    self.write_fs_block(run_start_phys, &run_buf)?;
                    run_buf.clear();
                    run_blks = 0;
                }
                if run_blks == 0 { run_start_phys = dp; }
                run_buf.extend_from_slice(&desc_buf);
                run_blks += 1;
                cursor = self.next_jblk(cursor);

                for &(_, data) in chunk {
                    let p = self.map_jblk(cursor)?;
                    if run_blks > 0 && (p != run_start_phys + run_blks as u64 || run_blks >= max_run_blks) {
                        self.write_fs_block(run_start_phys, &run_buf)?;
                        run_buf.clear();
                        run_blks = 0;
                    }
                    if run_blks == 0 { run_start_phys = p; }
                    let start_len = run_buf.len();
                    run_buf.extend_from_slice(data);
                    if data.len() >= 4 && be32(data, 0) == JBD2_MAGIC {
                        run_buf[start_len..start_len + 4].fill(0);
                    }
                    run_blks += 1;
                    cursor = self.next_jblk(cursor);
                }
            }

            // 1b. Emit JBD2_REVOKE_BLOCK(s) coalesced into the same contiguous journal write
            //     so freed previously-journaled blocks never require an immediate checkpoint.
            if emit_revokes {
                for rchunk in revokes.chunks(max_revokes_per_blk) {
                    desc_buf.fill(0);
                    put_be32(&mut desc_buf, 0, JBD2_MAGIC);
                    put_be32(&mut desc_buf, 4, JBD2_REVOKE_BLOCK);
                    put_be32(&mut desc_buf, 8, seq);
                    let r_count = 16 + rchunk.len() * revoke_entry_sz;
                    put_be32(&mut desc_buf, 12, r_count as u32);
                    let mut off = 16usize;
                    for &fs_blk in rchunk {
                        if revoke_entry_sz == 8 {
                            put_be64(&mut desc_buf, off, fs_blk);
                        } else {
                            put_be32(&mut desc_buf, off, fs_blk as u32);
                        }
                        off += revoke_entry_sz;
                    }
                    let rp = self.map_jblk(cursor)?;
                    if run_blks > 0 && (rp != run_start_phys + run_blks as u64 || run_blks >= max_run_blks) {
                        self.write_fs_block(run_start_phys, &run_buf)?;
                        run_buf.clear();
                        run_blks = 0;
                    }
                    if run_blks == 0 { run_start_phys = rp; }
                    run_buf.extend_from_slice(&desc_buf);
                    run_blks += 1;
                    cursor = self.next_jblk(cursor);
                }
            }

            if run_blks > 0 {
                self.write_fs_block(run_start_phys, &run_buf)?;
                run_buf.clear();
            }

            // 2. Barrier #1: ensure all data blocks + descriptor + payload + revoke blocks are durable
            { let _f = crate::prof::span(crate::prof::P::Jbd2Flush); self.dev.flush()?; }

            // 3. Write commit block with FUA (Force Unit Access): commits atomically
            //    to durable media in a single NVMe command (saves a full FLUSH barrier).
            desc_buf.fill(0);
            put_be32(&mut desc_buf, 0, JBD2_MAGIC);
            put_be32(&mut desc_buf, 4, JBD2_COMMIT_BLOCK);
            put_be32(&mut desc_buf, 8, seq);
            self.write_jblk_fua(cursor, &desc_buf)?;
            cursor = self.next_jblk(cursor);
            Ok(())
        })();
        self.desc_buf = desc_buf;
        self.run_buf = run_buf;
        commit_io?;

        self.sequence = seq.wrapping_add(1);
        if self.sequence == 0 { self.sequence = 1; }
        self.head = cursor;
        self.uncheckpointed += needed;
        for &(fs_blk, data) in &entries {
            self.journaled_blks.insert(fs_blk);
            if let Some(existing) = self.uncheckpointed_home.get_mut(&fs_blk) {
                existing.copy_from_slice(data);
            } else {
                self.uncheckpointed_home.insert(fs_blk, data.to_vec());
            }
        }
        if emit_revokes {
            for &fs_blk in revokes {
                self.journaled_blks.remove(&fs_blk);
                self.uncheckpointed_home.remove(&fs_blk);
            }
        }

        let force_cp = checkpoint_now || (!revokes.is_empty() && !emit_revokes) || self.uncheckpointed_home.len() >= 512;
        if force_cp {
            self.checkpoint()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Flush all deferred home-location writes (coalesced into contiguous runs)
    /// and reset journal `s_start = 0` (clean).
    pub fn checkpoint(&mut self) -> KResult<()> {
        if !self.uncheckpointed_home.is_empty() {
            let bs = self.block_size;
            let max_run_blks = ((256 * 1024) / bs).max(1);
            let entries: Vec<(u64, Vec<u8>)> = core::mem::take(&mut self.uncheckpointed_home).into_iter().collect();
            let mut run_buf: Vec<u8> = Vec::new();
            let mut i = 0usize;
            while i < entries.len() {
                let start_blk = entries[i].0;
                let mut j = i + 1;
                while j < entries.len() && entries[j].0 == start_blk + (j - i) as u64 && (j - i) < max_run_blks {
                    j += 1;
                }
                if j == i + 1 {
                    self.write_fs_block(start_blk, &entries[i].1)?;
                } else {
                    run_buf.clear();
                    run_buf.reserve((j - i) * bs);
                    for k in i..j {
                        run_buf.extend_from_slice(&entries[k].1);
                    }
                    self.write_fs_block(start_blk, &run_buf)?;
                }
                i = j;
            }
        }
        if self.start == 0 {
            self.journaled_blks.clear();
            return Ok(());
        }
        { let _f = crate::prof::span(crate::prof::P::Jbd2Flush); self.dev.flush()?; }
        self.start = 0;
        self.head = self.first;
        self.uncheckpointed = 0;
        self.journaled_blks.clear();
        self.write_sb()?;
        { let _f = crate::prof::span(crate::prof::P::Jbd2Flush); self.dev.flush()?; }
        Ok(())
    }
}

/// RFC 1982 / JBD2 wrapping sequence comparison: true if `a` is strictly after `b`.
#[inline]
fn seq_after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}
