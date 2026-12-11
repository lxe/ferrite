//! Minimal read-write `FAT32` (`vfat`) filesystem driver.
//!
//! Supports standard BPB parsing, FAT32 cluster chains, Long File Name (LFN)
//! + 8.3 directory entries, file reads/writes, `O_CREAT`, `O_TRUNC`, `mkdir`,
//! `unlink`, and `mmap()` (`get_page`) for USB drives, NVMe, and UEFI ESPs.
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use crate::blk::BlockDevice;
use crate::errno::*;
use crate::fs::{self, DirEntry, File, Inode, IoBuf, IoSrc, Stat, DT_DIR, DT_REG, S_IFDIR, S_IFMT, S_IFREG};
use crate::mm::{frame, p2v};
use crate::sync::SpinLock;

const ATTR_DIR: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LFN: u8 = 0x0F;
const FAT32_MASK: u32 = 0x0FFF_FFFF;
const FAT32_EOC: u32 = 0x0FFF_FFF8;

#[inline]
fn u16_le(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
#[inline]
fn u32_le(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

struct Fat32Fs {
    dev: Arc<dyn BlockDevice>,
    dev_id: u64,
    bytes_per_sec: usize,
    sec_per_clus: usize,
    clus_bytes: usize,
    rsvd_secs: u64,
    num_fats: u64,
    fat_secs: u64,
    data_start_byte: u64,
    root_clus: u32,
    total_clus: u32,
    next_free: core::sync::atomic::AtomicU32,
    io_lock: SpinLock<()>,
}

#[derive(Clone)]
struct FatDirEntry {
    name: Vec<u8>,
    is_dir: bool,
    first_clus: u32,
    size: u32,
    dir_clus: u32,
    entry_off: usize, // byte offset of 8.3 entry within dir's cluster chain
}

impl Fat32Fs {
    fn read_bytes(&self, off: u64, dst: &mut [u8]) -> KResult<()> {
        let bs = self.dev.block_size() as u64;
        let mut done = 0usize;
        let mut buf = vec![0u8; (64 * 1024).max(bs as usize)];
        while done < dst.len() {
            let cur = off + done as u64;
            let lba = cur / bs;
            let in_sec = (cur % bs) as usize;
            let rem = dst.len() - done;
            let nsec = ((in_sec + rem + bs as usize - 1) / bs as usize).min(buf.len() / bs as usize);
            let io_len = nsec * bs as usize;
            self.dev.read_blocks(lba, &mut buf[..io_len])?;
            let take = rem.min(io_len - in_sec);
            dst[done..done + take].copy_from_slice(&buf[in_sec..in_sec + take]);
            done += take;
        }
        Ok(())
    }

    fn write_bytes(&self, off: u64, src: &[u8]) -> KResult<()> {
        let bs = self.dev.block_size() as u64;
        let mut done = 0usize;
        let mut buf = vec![0u8; (64 * 1024).max(bs as usize)];
        while done < src.len() {
            let cur = off + done as u64;
            let lba = cur / bs;
            let in_sec = (cur % bs) as usize;
            let rem = src.len() - done;
            let nsec = ((in_sec + rem + bs as usize - 1) / bs as usize).min(buf.len() / bs as usize);
            let io_len = nsec * bs as usize;
            let take = rem.min(io_len - in_sec);
            if in_sec != 0 || (in_sec + take) != io_len {
                self.dev.read_blocks(lba, &mut buf[..io_len])?;
            }
            buf[in_sec..in_sec + take].copy_from_slice(&src[done..done + take]);
            self.dev.write_blocks(lba, &buf[..io_len])?;
            done += take;
        }
        Ok(())
    }

    #[inline]
    fn clus_off(&self, clus: u32) -> u64 {
        self.data_start_byte + ((clus - 2) as u64) * (self.clus_bytes as u64)
    }

    fn fat_get(&self, clus: u32) -> KResult<u32> {
        let off = self.rsvd_secs * self.bytes_per_sec as u64 + (clus as u64) * 4;
        let mut b = [0u8; 4];
        self.read_bytes(off, &mut b)?;
        Ok(u32::from_le_bytes(b) & FAT32_MASK)
    }

    fn fat_set(&self, clus: u32, val: u32) -> KResult<()> {
        for f in 0..self.num_fats {
            let off = (self.rsvd_secs + f * self.fat_secs) * self.bytes_per_sec as u64 + (clus as u64) * 4;
            let mut cur = [0u8; 4];
            self.read_bytes(off, &mut cur)?;
            let merged = (u32::from_le_bytes(cur) & !FAT32_MASK) | (val & FAT32_MASK);
            self.write_bytes(off, &merged.to_le_bytes())?;
        }
        Ok(())
    }

    fn alloc_cluster(&self, prev: Option<u32>, zero: bool) -> KResult<u32> {
        let fat_base = self.rsvd_secs * self.bytes_per_sec as u64;
        let max_clus = self.total_clus + 2;
        let hint = self.next_free.load(core::sync::atomic::Ordering::Relaxed).clamp(2, max_clus - 1);
        let mut chunk = [0u8; 4096];
        for pass in 0..2 {
            let mut c = if pass == 0 { hint } else { 2 };
            let end = if pass == 0 { max_clus } else { hint };
            while c < end {
                let chunk_start = c & !1023;
                let off = fat_base + (chunk_start as u64) * 4;
                self.read_bytes(off, &mut chunk)?;
                let start_i = (c - chunk_start) as usize;
                for i in start_i..1024 {
                    let cand = chunk_start + i as u32;
                    if cand >= end { break; }
                    let val = u32_le(&chunk, i * 4) & FAT32_MASK;
                    if val == 0 {
                        self.fat_set(cand, 0x0FFF_FFFF)?;
                        if let Some(p) = prev {
                            self.fat_set(p, cand)?;
                        }
                        self.next_free.store(if cand + 1 < max_clus { cand + 1 } else { 2 }, core::sync::atomic::Ordering::Relaxed);
                        if zero {
                            let zeros = vec![0u8; self.clus_bytes];
                            self.write_bytes(self.clus_off(cand), &zeros)?;
                        }
                        return Ok(cand);
                    }
                }
                c = chunk_start + 1024;
            }
        }
        Err(ENOSPC)
    }

    fn free_chain(&self, start: u32) -> KResult<()> {
        let mut c = start;
        let mut guard = 0usize;
        while c >= 2 && c < FAT32_EOC && guard < self.total_clus as usize {
            let next = self.fat_get(c)?;
            self.fat_set(c, 0)?;
            c = next;
            guard += 1;
        }
        Ok(())
    }

    fn chain_of(&self, start: u32) -> KResult<Vec<u32>> {
        let mut out = Vec::new();
        let mut c = start;
        while c >= 2 && c < FAT32_EOC && out.len() < self.total_clus as usize {
            out.push(c);
            c = self.fat_get(c)?;
        }
        Ok(out)
    }

    fn read_chain(&self, start: u32) -> KResult<Vec<u8>> {
        let chain = self.chain_of(start)?;
        let mut out = vec![0u8; chain.len() * self.clus_bytes];
        for (i, &c) in chain.iter().enumerate() {
            self.read_bytes(self.clus_off(c), &mut out[i * self.clus_bytes..(i + 1) * self.clus_bytes])?;
        }
        Ok(out)
    }

    fn parse_dir(&self, dir_clus: u32) -> KResult<Vec<FatDirEntry>> {
        let data = self.read_chain(dir_clus)?;
        let mut out = Vec::new();
        let mut lfn_parts: Vec<(u8, Vec<u16>)> = Vec::new();
        let mut off = 0usize;
        while off + 32 <= data.len() {
            let e = &data[off..off + 32];
            if e[0] == 0x00 { break; }
            if e[0] == 0xE5 {
                lfn_parts.clear();
                off += 32;
                continue;
            }
            let attr = e[11];
            if attr == ATTR_LFN {
                if (e[0] & 0x40) != 0 {
                    lfn_parts.clear();
                }
                let seq = e[0] & 0x1F;
                let mut u16s = Vec::with_capacity(13);
                for &p in &[1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30] {
                    let v = u16_le(e, p);
                    if v == 0 || v == 0xFFFF { break; }
                    u16s.push(v);
                }
                lfn_parts.push((seq, u16s));
                off += 32;
                continue;
            }
            if (attr & 0x08) != 0 {
                // Volume label
                lfn_parts.clear();
                off += 32;
                continue;
            }
            let name = if !lfn_parts.is_empty() {
                lfn_parts.sort_by_key(|(s, _)| *s);
                let mut s = String::new();
                for (_, part) in lfn_parts.drain(..) {
                    for ch in core::char::decode_utf16(part) {
                        s.push(ch.unwrap_or('?'));
                    }
                }
                s.into_bytes()
            } else {
                decode_83(&e[0..11])
            };
            if name != b"." && name != b".." {
                let clus_hi = u16_le(e, 20) as u32;
                let clus_lo = u16_le(e, 26) as u32;
                let first_clus = (clus_hi << 16) | clus_lo;
                let size = u32_le(e, 28);
                out.push(FatDirEntry {
                    name,
                    is_dir: (attr & ATTR_DIR) != 0,
                    first_clus,
                    size,
                    dir_clus,
                    entry_off: off,
                });
            }
            off += 32;
        }
        Ok(out)
    }

    fn update_dir_entry(&self, dir_clus: u32, entry_off: usize, first_clus: u32, size: u32) -> KResult<()> {
        let chain = self.chain_of(dir_clus)?;
        let ci = entry_off / self.clus_bytes;
        let co = entry_off % self.clus_bytes;
        let &c = chain.get(ci).ok_or(EIO)?;
        let base = self.clus_off(c) + co as u64;
        self.write_bytes(base + 20, &((first_clus >> 16) as u16).to_le_bytes())?;
        self.write_bytes(base + 26, &((first_clus & 0xffff) as u16).to_le_bytes())?;
        self.write_bytes(base + 28, &size.to_le_bytes())?;
        Ok(())
    }
}

fn decode_83(raw: &[u8]) -> Vec<u8> {
    let base = core::str::from_utf8(&raw[0..8]).unwrap_or("").trim_end();
    let ext = core::str::from_utf8(&raw[8..11]).unwrap_or("").trim_end();
    let mut out = Vec::with_capacity(12);
    for b in base.bytes() { out.push(b.to_ascii_lowercase()); }
    if !ext.is_empty() {
        out.push(b'.');
        for b in ext.bytes() { out.push(b.to_ascii_lowercase()); }
    }
    out
}

fn encode_83(name: &[u8]) -> [u8; 11] {
    let mut out = [b' '; 11];
    let dot = name.iter().rposition(|&b| b == b'.');
    let (base, ext) = match dot {
        Some(p) if p > 0 => (&name[..p], &name[p + 1..]),
        _ => (name, &[][..]),
    };
    let mut j = 0;
    for &b in base {
        if j >= 8 { break; }
        if b != b' ' && b != b'.' {
            out[j] = b.to_ascii_uppercase();
            j += 1;
        }
    }
    let mut k = 0;
    for &b in ext {
        if k >= 3 { break; }
        if b != b' ' && b != b'.' {
            out[8 + k] = b.to_ascii_uppercase();
            k += 1;
        }
    }
    out
}

fn lfn_checksum(short: &[u8; 11]) -> u8 {
    let mut sum = 0u8;
    for &b in short {
        sum = sum.rotate_right(1).wrapping_add(b);
    }
    sum
}

fn eq_ci(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

struct FatNodeState {
    first_clus: u32,
    size: u32,
    chain: Vec<u32>,
}

struct Fat32Inode {
    fs: Arc<Fat32Fs>,
    ino: u64,
    is_dir: bool,
    dir_clus: u32,
    entry_off: Option<usize>,
    state: SpinLock<FatNodeState>,
}

impl Fat32Inode {
    fn from_entry(fs: &Arc<Fat32Fs>, e: &FatDirEntry) -> Arc<Self> {
        let ino = if e.first_clus != 0 {
            e.first_clus as u64
        } else {
            ((e.dir_clus as u64) << 32) | (e.entry_off as u64) | 0x8000_0000
        };
        Arc::new(Self {
            fs: fs.clone(),
            ino,
            is_dir: e.is_dir,
            dir_clus: e.dir_clus,
            entry_off: Some(e.entry_off),
            state: SpinLock::new(FatNodeState { first_clus: e.first_clus, size: e.size, chain: Vec::new() }),
        })
    }

    fn read_slice(&self, off: u64, dst: &mut [u8]) -> KResult<usize> {
        let _g = self.fs.io_lock.lock();
        let mut st = self.state.lock();
        let (first_clus, size) = (st.first_clus, st.size as u64);
        if off >= size || dst.is_empty() || first_clus < 2 { return Ok(0); }
        if st.chain.is_empty() {
            st.chain = self.fs.chain_of(first_clus)?;
        }
        let want = dst.len().min((size - off) as usize);
        let cb = self.fs.clus_bytes as u64;
        let mut done = 0usize;
        while done < want {
            let cur = off + done as u64;
            let ci = (cur / cb) as usize;
            let co = (cur % cb) as usize;
            let Some(&c) = st.chain.get(ci) else { break };
            // Coalesce contiguous clusters into one single block read!
            let mut run = 1usize;
            if co == 0 {
                while ci + run < st.chain.len()
                    && st.chain[ci + run] == c + run as u32
                    && (run + 1) * self.fs.clus_bytes <= (want - done)
                    && (run + 1) * self.fs.clus_bytes <= 256 * 1024
                {
                    run += 1;
                }
            }
            let take = (want - done).min(run * self.fs.clus_bytes - co);
            self.fs.read_bytes(self.fs.clus_off(c) + co as u64, &mut dst[done..done + take])?;
            done += take;
        }
        Ok(done)
    }
}

impl Inode for Fat32Inode {
    fn stat(&self) -> Stat {
        let sz = self.state.lock().size as u64;
        Stat {
            dev: self.fs.dev_id,
            ino: self.ino,
            mode: if self.is_dir { S_IFDIR | 0o755 } else { S_IFREG | 0o644 },
            nlink: 1,
            size: sz,
            blksize: self.fs.clus_bytes as u32,
            blocks: sz.div_ceil(512),
            ..Default::default()
        }
    }

    fn read_at(&self, off: u64, buf: &mut IoBuf, _file: Option<&File>) -> KResult<usize> {
        if self.is_dir { return Err(EISDIR); }
        let mut tmp = vec![0u8; buf.len().min(64 * 1024)];
        let mut done = 0usize;
        let want = buf.len();
        while done < want {
            let chunk = (want - done).min(tmp.len());
            let n = self.read_slice(off + done as u64, &mut tmp[..chunk])?;
            if n == 0 { break; }
            buf.put(done, &tmp[..n])?;
            done += n;
        }
        Ok(done)
    }

    fn write_at(&self, off: u64, src: &IoSrc, _file: Option<&File>) -> KResult<usize> {
        if self.is_dir { return Err(EISDIR); }
        if src.len() == 0 { return Ok(0); }
        let _g = self.fs.io_lock.lock();
        let mut st = self.state.lock();
        let end = off.checked_add(src.len() as u64).ok_or(EFBIG)?;
        if end > u32::MAX as u64 { return Err(EFBIG); }

        let cb = self.fs.clus_bytes as u64;
        let need_clus = end.div_ceil(cb) as usize;
        if st.chain.is_empty() && st.first_clus >= 2 {
            st.chain = self.fs.chain_of(st.first_clus)?;
        }
        while st.chain.len() < need_clus {
            let prev = st.chain.last().copied();
            let c = self.fs.alloc_cluster(prev, false)?;
            if st.first_clus == 0 { st.first_clus = c; }
            st.chain.push(c);
        }

        let mut tmp = vec![0u8; src.len().min(256 * 1024)];
        let mut done = 0usize;
        while done < src.len() {
            let cur = off + done as u64;
            let ci = (cur / cb) as usize;
            let co = (cur % cb) as usize;
            let c = st.chain[ci];
            let mut run = 1usize;
            if co == 0 {
                while ci + run < st.chain.len()
                    && st.chain[ci + run] == c + run as u32
                    && (run + 1) * self.fs.clus_bytes <= (src.len() - done)
                    && (run + 1) * self.fs.clus_bytes <= tmp.len()
                {
                    run += 1;
                }
            }
            let take = (src.len() - done).min(run * self.fs.clus_bytes - co).min(tmp.len());
            src.get(done, &mut tmp[..take])?;
            self.fs.write_bytes(self.fs.clus_off(c) + co as u64, &tmp[..take])?;
            done += take;
        }

        if end as u32 > st.size { st.size = end as u32; }
        if let Some(eoff) = self.entry_off {
            self.fs.update_dir_entry(self.dir_clus, eoff, st.first_clus, st.size)?;
        }
        Ok(done)
    }

    fn truncate(&self, len: u64) -> KResult<()> {
        if self.is_dir { return Err(EISDIR); }
        let _g = self.fs.io_lock.lock();
        let mut st = self.state.lock();
        if len == 0 && st.first_clus >= 2 {
            self.fs.free_chain(st.first_clus)?;
            st.first_clus = 0;
            st.chain.clear();
        }
        st.size = len.min(u32::MAX as u64) as u32;
        if let Some(eoff) = self.entry_off {
            self.fs.update_dir_entry(self.dir_clus, eoff, st.first_clus, st.size)?;
        }
        Ok(())
    }

    fn get_page(&self, idx: u64) -> KResult<usize> {
        let pfn = frame::alloc_zeroed().ok_or(ENOMEM)?;
        let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
        if let Err(e) = self.read_slice(idx * 4096, dst) {
            frame::free_pages(pfn, 0);
            return Err(e);
        }
        Ok(pfn)
    }

    fn lookup(&self, name: &[u8]) -> KResult<Arc<dyn Inode>> {
        if !self.is_dir { return Err(ENOTDIR); }
        let _g = self.fs.io_lock.lock();
        let clus = self.state.lock().first_clus;
        for e in self.fs.parse_dir(clus)? {
            if eq_ci(&e.name, name) {
                return Ok(Fat32Inode::from_entry(&self.fs, &e) as Arc<dyn Inode>);
            }
        }
        Err(ENOENT)
    }

    fn readdir(&self, pos: u64) -> KResult<Option<(DirEntry, u64)>> {
        if !self.is_dir { return Err(ENOTDIR); }
        let _g = self.fs.io_lock.lock();
        let clus = self.state.lock().first_clus;
        let entries = self.fs.parse_dir(clus)?;
        let idx = pos as usize;
        if idx >= entries.len() {
            Ok(None)
        } else {
            let e = &entries[idx];
            Ok(Some((
                DirEntry {
                    ino: if e.first_clus != 0 { e.first_clus as u64 } else { (idx + 10) as u64 },
                    typ: if e.is_dir { DT_DIR } else { DT_REG },
                    name: e.name.clone(),
                },
                pos + 1,
            )))
        }
    }

    fn create(&self, name: &[u8], mode: u32, _rdev: u64) -> KResult<Arc<dyn Inode>> {
        if !self.is_dir { return Err(ENOTDIR); }
        let is_dir = (mode & S_IFMT) == S_IFDIR;
        let _g = self.fs.io_lock.lock();
        let dir_clus = self.state.lock().first_clus;
        if self.fs.parse_dir(dir_clus)?.iter().any(|e| eq_ci(&e.name, name)) {
            return Err(EEXIST);
        }

        // Build LFN + 8.3 directory entries
        let short = encode_83(name);
        let csum = lfn_checksum(&short);
        let utf16: Vec<u16> = core::str::from_utf8(name).unwrap_or("file").encode_utf16().collect();
        let n_lfn = utf16.len().div_ceil(13);
        let need_slots = n_lfn + 1;

        let mut chain = self.fs.chain_of(dir_clus)?;
        let mut data = self.fs.read_chain(dir_clus)?;
        // Find contiguous free run of `need_slots` 32-byte slots
        let mut run = 0usize;
        let mut start_off = None;
        let mut off = 0usize;
        while off + 32 <= data.len() {
            let b0 = data[off];
            if b0 == 0x00 || b0 == 0xE5 {
                if run == 0 { start_off = Some(off); }
                run += 1;
                if run == need_slots { break; }
            } else {
                run = 0;
                start_off = None;
            }
            off += 32;
        }
        let base_off = if let Some(off) = start_off.filter(|_| run >= need_slots) {
            off
        } else {
            let new_c = self.fs.alloc_cluster(chain.last().copied(), true)?;
            chain.push(new_c);
            let old_len = data.len();
            data.resize(old_len + self.fs.clus_bytes, 0);
            old_len
        };

        let first_clus = if is_dir {
            let c = self.fs.alloc_cluster(None, true)?;
            // Initialize `.` and `..` in new directory cluster
            let mut dot = [0u8; 64];
            dot[0..11].copy_from_slice(b".          ");
            dot[11] = ATTR_DIR;
            dot[20..22].copy_from_slice(&((c >> 16) as u16).to_le_bytes());
            dot[26..28].copy_from_slice(&((c & 0xffff) as u16).to_le_bytes());
            dot[32..43].copy_from_slice(b"..         ");
            dot[43] = ATTR_DIR;
            let parent_c = if dir_clus == self.fs.root_clus { 0 } else { dir_clus };
            dot[52..54].copy_from_slice(&((parent_c >> 16) as u16).to_le_bytes());
            dot[58..60].copy_from_slice(&((parent_c & 0xffff) as u16).to_le_bytes());
            self.fs.write_bytes(self.fs.clus_off(c), &dot)?;
            c
        } else {
            0
        };

        // Write LFN slots in reverse order (last chunk first with bit 0x40 set)
        let mut cur_off = base_off;
        for seq in (1..=n_lfn).rev() {
            let mut slot = [0xFFu8; 32];
            slot[0] = (seq as u8) | if seq == n_lfn { 0x40 } else { 0 };
            slot[11] = ATTR_LFN;
            slot[12] = 0;
            slot[13] = csum;
            slot[26] = 0;
            slot[27] = 0;
            let chunk_start = (seq - 1) * 13;
            let positions = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
            for (k, &p) in positions.iter().enumerate() {
                let idx = chunk_start + k;
                let v = if idx < utf16.len() {
                    utf16[idx]
                } else if idx == utf16.len() {
                    0x0000
                } else {
                    0xFFFF
                };
                slot[p..p + 2].copy_from_slice(&v.to_le_bytes());
            }
            let ci = cur_off / self.fs.clus_bytes;
            let co = cur_off % self.fs.clus_bytes;
            self.fs.write_bytes(self.fs.clus_off(chain[ci]) + co as u64, &slot)?;
            cur_off += 32;
        }

        // Write 8.3 entry
        let mut ent = [0u8; 32];
        ent[0..11].copy_from_slice(&short);
        ent[11] = if is_dir { ATTR_DIR } else { ATTR_ARCHIVE };
        ent[20..22].copy_from_slice(&((first_clus >> 16) as u16).to_le_bytes());
        ent[26..28].copy_from_slice(&((first_clus & 0xffff) as u16).to_le_bytes());
        let ci = cur_off / self.fs.clus_bytes;
        let co = cur_off % self.fs.clus_bytes;
        self.fs.write_bytes(self.fs.clus_off(chain[ci]) + co as u64, &ent)?;

        let fe = FatDirEntry {
            name: name.to_vec(),
            is_dir,
            first_clus,
            size: 0,
            dir_clus,
            entry_off: cur_off,
        };
        Ok(Fat32Inode::from_entry(&self.fs, &fe) as Arc<dyn Inode>)
    }

    fn unlink(&self, name: &[u8], dir: bool) -> KResult<()> {
        if !self.is_dir { return Err(ENOTDIR); }
        let _g = self.fs.io_lock.lock();
        let dir_clus = self.state.lock().first_clus;
        let entries = self.fs.parse_dir(dir_clus)?;
        let Some(e) = entries.into_iter().find(|x| eq_ci(&x.name, name)) else {
            return Err(ENOENT);
        };
        if e.is_dir && !dir { return Err(EISDIR); }
        if !e.is_dir && dir { return Err(ENOTDIR); }
        if e.is_dir && !self.fs.parse_dir(e.first_clus)?.is_empty() {
            return Err(ENOTEMPTY);
        }
        if e.first_clus >= 2 {
            self.fs.free_chain(e.first_clus)?;
        }
        let chain = self.fs.chain_of(dir_clus)?;
        let data = self.fs.read_chain(dir_clus)?;
        // Mark 8.3 entry and any immediately preceding LFN slots deleted (0xE5)
        let mut del_off = e.entry_off;
        loop {
            let ci = del_off / self.fs.clus_bytes;
            let co = del_off % self.fs.clus_bytes;
            self.fs.write_bytes(self.fs.clus_off(chain[ci]) + co as u64, &[0xE5])?;
            if del_off < 32 { break; }
            let prev = del_off - 32;
            if data[prev] != 0xE5 && data[prev + 11] == ATTR_LFN {
                del_off = prev;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn as_any(&self) -> &dyn Any { self }
}

/// Mount a `FAT32` (`vfat`) filesystem backed by `dev` and return its root directory inode.
pub fn mount(dev: Arc<dyn BlockDevice>) -> KResult<Arc<dyn Inode>> {
    let bs_dev = dev.block_size() as usize;
    let mut sec = vec![0u8; bs_dev.max(512)];
    dev.read_blocks(0, &mut sec)?;
    if sec[510] != 0x55 || sec[511] != 0xAA { return Err(EINVAL); }
    let bytes_per_sec = u16_le(&sec, 11) as usize;
    let sec_per_clus = sec[13] as usize;
    let rsvd_secs = u16_le(&sec, 14) as u64;
    let num_fats = sec[16] as u64;
    let fat_sz_16 = u16_le(&sec, 22);
    let fat_secs = u32_le(&sec, 36) as u64;
    let root_clus = u32_le(&sec, 44);
    let total_secs = {
        let s16 = u16_le(&sec, 19) as u64;
        if s16 != 0 { s16 } else { u32_le(&sec, 32) as u64 }
    };
    if bytes_per_sec < 512 || sec_per_clus == 0 || fat_sz_16 != 0 || fat_secs == 0 || root_clus < 2 {
        return Err(EINVAL);
    }
    let data_start_sec = rsvd_secs + num_fats * fat_secs;
    if total_secs <= data_start_sec { return Err(EINVAL); }
    let total_clus = ((total_secs - data_start_sec) / sec_per_clus as u64) as u32;

    let fs = Arc::new(Fat32Fs {
        dev,
        dev_id: fs::alloc_ino(),
        bytes_per_sec,
        sec_per_clus,
        clus_bytes: bytes_per_sec * sec_per_clus,
        rsvd_secs,
        num_fats,
        fat_secs,
        data_start_byte: data_start_sec * bytes_per_sec as u64,
        root_clus,
        total_clus,
        next_free: core::sync::atomic::AtomicU32::new(2),
        io_lock: SpinLock::new(()),
    });
    Ok(Arc::new(Fat32Inode {
        fs,
        ino: root_clus as u64,
        is_dir: true,
        dir_clus: root_clus,
        entry_off: None,
        state: SpinLock::new(FatNodeState { first_clus: root_clus, size: 0, chain: Vec::new() }),
    }) as Arc<dyn Inode>)
}
