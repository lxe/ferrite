//! What Ferrite may send to an NVMe drive. Every command passes `allowed` in
//! `QueueRing::submit`, the one place commands reach a submission queue, so a bug
//! anywhere above it (block layer, filesystems, a raw write to /dev/nvme0n1)
//! cannot reach a sector or a command this file does not permit.
//!
//! - Admin: Identify, I/O queue creation, Set Features "number of queues"
//!   (not saved), Get Features, and the error/SMART/firmware-slot logs.
//!   Format, Sanitize, namespace management, firmware download/commit, security
//!   send and every other admin command are refused.
//! - I/O: Read and Flush anywhere; Write only inside the namespace's
//!   `WriteFence`, if it has one. No Write Zeroes, Dataset Management (TRIM),
//!   Write Uncorrectable or anything else.
//!
//! A namespace gets a fence only from the kernel command line, and only for one
//! drive or partition named by identity, never by device order:
//! - `nvme.rw=PARTUUID=<guid>`: the GPT partition with that unique GUID, after
//!   both GPT copies pass their CRCs, agree with each other, and the partition
//!   lies within the usable area and overlaps no other partition.
//! - `nvme.rw=SERIAL=<serial>`: the whole namespace 1 of the controller with
//!   that serial number (a disk used only by ferrite, or a test VM).
//! Without a match the drive is read-only.
use alloc::string::String;
use alloc::vec::Vec;

pub const ADM_GET_LOG_PAGE: u8 = 0x02;
pub const ADM_CREATE_IOSQ: u8 = 0x01;
pub const ADM_CREATE_IOCQ: u8 = 0x05;
pub const ADM_IDENTIFY: u8 = 0x06;
pub const ADM_SET_FEATURES: u8 = 0x09;
pub const ADM_GET_FEATURES: u8 = 0x0a;
pub const FID_NUM_QUEUES: u32 = 0x07;
pub const NVM_FLUSH: u8 = 0x00;
pub const NVM_WRITE: u8 = 0x01;
pub const NVM_READ: u8 = 0x02;

/// The LBA range of one namespace that may be written, inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteFence { pub nsid: u32, pub first: u64, pub last: u64 }

impl WriteFence {
    /// `nlb0` is NVMe's 0-based block count.
    pub fn allows(&self, nsid: u32, slba: u64, nlb0: u64) -> bool {
        nsid == self.nsid && slba >= self.first && slba.checked_add(nlb0).is_some_and(|end| end <= self.last)
    }
}

/// The command words `allowed` looks at.
pub struct Cmd { pub cdw0: u32, pub nsid: u32, pub mptr: u64, pub cdw10: u32, pub cdw11: u32, pub cdw12: u32 }

pub fn allowed(admin: bool, c: &Cmd, fence: Option<WriteFence>) -> bool {
    // FUSE and PSDT must be 0 (no fused pairs, PRPs only) and there is no metadata
    if c.cdw0 & 0xff00 != 0 || c.mptr != 0 { return false }
    let op = c.cdw0 as u8;
    if admin {
        return match op {
            ADM_IDENTIFY | ADM_CREATE_IOSQ | ADM_CREATE_IOCQ | ADM_GET_FEATURES => true,
            // number of queues only, and never saved across power cycles (SV, bit 31)
            ADM_SET_FEATURES => c.cdw10 == FID_NUM_QUEUES,
            // error information, SMART / health, firmware slot information; no LSP, RAE
            ADM_GET_LOG_PAGE => matches!(c.cdw10 & 0xff, 0x01..=0x03) && c.cdw10 & 0xff00 == 0,
            _ => false,
        };
    }
    match op {
        NVM_READ | NVM_FLUSH => true,
        // NLB (bits 0..16), FUA (30) and LR (31) only: no protection info, directives or storage tags
        NVM_WRITE => c.cdw12 & 0x3fff_0000 == 0
            && fence.is_some_and(|f| f.allows(c.nsid, c.cdw10 as u64 | (c.cdw11 as u64) << 32, (c.cdw12 & 0xffff) as u64)),
        _ => false,
    }
}

/// The `nvme.rw=` grants on the kernel command line.
#[derive(Default)]
pub struct Grants { pub partuuids: Vec<String>, pub serials: Vec<String> }

pub fn grants(cmdline: &str) -> Grants {
    let mut g = Grants::default();
    for a in cmdline.split(' ').filter_map(|a| a.strip_prefix("nvme.rw=")).filter(|a| !a.ends_with('=')) {
        if let Some(u) = a.strip_prefix("PARTUUID=") { g.partuuids.push(u.to_ascii_lowercase()) }
        else if let Some(s) = a.strip_prefix("SERIAL=") { g.serials.push(String::from(s)) }
    }
    g
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 { c = if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 } }
    }
    !c
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).and_then(|s| s.try_into().ok()).map(u32::from_le_bytes).unwrap_or(0)
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).and_then(|s| s.try_into().ok()).map(u64::from_le_bytes).unwrap_or(0)
}

/// A GPT GUID as Linux prints PARTUUID (first three fields little-endian).
pub fn guid_str(g: &[u8]) -> String {
    alloc::format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u32_at(g, 0), u16::from_le_bytes([g[4], g[5]]), u16::from_le_bytes([g[6], g[7]]),
        g[8], g[9], g[10], g[11], g[12], g[13], g[14], g[15]
    )
}

/// One validated GPT header and its entry array.
struct Gpt { my_lba: u64, alt_lba: u64, first_usable: u64, last_usable: u64, disk_guid: [u8; 16], entries: Vec<u8>, entry_size: usize }

/// Reads and checks the header at `lba` and its entries (`read(lba, bytes)`).
fn gpt_at(lba: u64, bs: usize, blocks: u64, read: &mut dyn FnMut(u64, &mut [u8]) -> bool) -> Result<Gpt, &'static str> {
    let mut h = alloc::vec![0u8; bs];
    if !read(lba, &mut h) { return Err("header read failed") }
    if &h[0..8] != b"EFI PART" { return Err("no GPT signature") }
    let hsize = u32_at(&h, 12) as usize;
    if !(92..=bs).contains(&hsize) { return Err("bad header size") }
    let mut hc = h[..hsize].to_vec();
    hc[16..20].fill(0);
    if crc32(&hc) != u32_at(&h, 16) { return Err("header CRC mismatch") }
    let (my_lba, alt_lba) = (u64_at(&h, 24), u64_at(&h, 32));
    let (first_usable, last_usable) = (u64_at(&h, 40), u64_at(&h, 48));
    let (entries_lba, count, entry_size) = (u64_at(&h, 72), u32_at(&h, 80) as usize, u32_at(&h, 84) as usize);
    if my_lba != lba || alt_lba >= blocks || first_usable > last_usable || last_usable >= blocks {
        return Err("header fields out of range");
    }
    if !(128..=bs).contains(&entry_size) || entry_size % 8 != 0 || count == 0 || count > 1024 { return Err("bad entry array shape") }
    let bytes = count * entry_size;
    let nblk = bytes.div_ceil(bs);
    if entries_lba.checked_add(nblk as u64).is_none_or(|e| e > blocks) { return Err("entry array out of range") }
    let mut entries = alloc::vec![0u8; nblk * bs];
    if !read(entries_lba, &mut entries) { return Err("entry array read failed") }
    entries.truncate(bytes);
    if crc32(&entries) != u32_at(&h, 88) { return Err("entry array CRC mismatch") }
    let mut disk_guid = [0u8; 16];
    disk_guid.copy_from_slice(&h[56..72]);
    Ok(Gpt { my_lba, alt_lba, first_usable, last_usable, disk_guid, entries, entry_size })
}

/// The fence for the partition whose unique GUID is in `uuids`, on a namespace
/// of `blocks` blocks of `bs` bytes, if the GPT is fully consistent.
pub fn partition_fence(nsid: u32, bs: usize, blocks: u64, uuids: &[String], read: &mut dyn FnMut(u64, &mut [u8]) -> bool)
    -> Result<(WriteFence, String), &'static str> {
    let p = gpt_at(1, bs, blocks, read)?;
    let b = gpt_at(p.alt_lba, bs, blocks, read).map_err(|_| "backup GPT invalid")?;
    if b.alt_lba != 1 || b.my_lba != p.alt_lba || b.disk_guid != p.disk_guid || b.first_usable != p.first_usable
        || b.last_usable != p.last_usable || b.entry_size != p.entry_size || b.entries != p.entries {
        return Err("primary and backup GPT differ");
    }
    let parts: Vec<(u64, u64, String)> = p.entries.chunks(p.entry_size)
        .filter(|e| e[0..16].iter().any(|&x| x != 0))
        .map(|e| (u64_at(e, 32), u64_at(e, 40), guid_str(&e[16..32])))
        .collect();
    let mut hits = parts.iter().filter(|(_, _, g)| uuids.iter().any(|u| u == g));
    let Some((first, last, guid)) = hits.next() else { return Err("no granted partition on this disk") };
    if hits.next().is_some() { return Err("more than one granted partition") }
    if first > last || *first < p.first_usable || *last > p.last_usable { return Err("granted partition outside the usable area") }
    let overlaps = parts.iter().filter(|(f, l, _)| f <= last && first <= l).count();
    if overlaps != 1 { return Err("granted partition overlaps another") }
    Ok((WriteFence { nsid, first: *first, last: *last }, guid.clone()))
}
