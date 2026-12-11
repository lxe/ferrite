//! newc cpio unpacker for the initramfs (plain, zstd, and gzip).
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::errno::*;
use super::*;

fn hex(b: &[u8]) -> u64 { b.iter().fold(0, |a, &c| a * 16 + (c as char).to_digit(16).unwrap_or(0) as u64) }

fn is_zstd_magic(d: &[u8]) -> bool {
    if d.len() < 4 { return false }
    let m = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
    m == 0xfd2f_b528 || (m & 0xffff_fff0) == 0x184d_2a50
}

fn is_gzip_magic(d: &[u8]) -> bool {
    d.len() >= 10 && d[0] == 0x1f && d[1] == 0x8b && d[2] == 8
}

/// Sum of declared content sizes across concatenated zstd frames, if every frame
/// declares one, so we can pre-reserve the output buffer in one shot.
fn zstd_declared_size(mut d: &[u8]) -> Option<usize> {
    let mut total = 0u64;
    while !d.is_empty() {
        if d.len() < 8 { return None }
        let magic = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
        if (magic & 0xffff_fff0) == 0x184d_2a50 {
            let len = u32::from_le_bytes([d[4], d[5], d[6], d[7]]) as usize;
            d = d.get(8 + len..)?;
            continue;
        }
        if magic != 0xfd2f_b528 { return None }
        let fhd = d[4];
        let fcs_flag = fhd >> 6;
        let single = fhd & 0x20 != 0;
        let checksum = fhd & 0x04 != 0;
        let did_len = [0usize, 1, 2, 4][(fhd & 3) as usize];
        let fcs_len = match (fcs_flag, single) { (0, false) => return None, (0, true) => 1, (1, _) => 2, (2, _) => 4, _ => 8 };
        let mut o = 5 + usize::from(!single) + did_len;
        let f = d.get(o..o + fcs_len)?;
        let mut fcs = 0u64;
        for (i, &b) in f.iter().enumerate() { fcs |= (b as u64) << (8 * i); }
        if fcs_len == 2 { fcs += 256; }
        total = total.checked_add(fcs)?;
        o += fcs_len;
        loop {
            let h = d.get(o..o + 3)?;
            let h = h[0] as u32 | ((h[1] as u32) << 8) | ((h[2] as u32) << 16);
            let body = match (h >> 1) & 3 { 1 => 1, 3 => return None, _ => (h >> 3) as usize };
            o += 3 + body;
            if h & 1 != 0 { break }
        }
        if checksum { o += 4; }
        d = d.get(o..)?;
    }
    usize::try_from(total).ok()
}

fn decompress_zstd(src: &[u8]) -> KResult<Vec<u8>> {
    use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
    use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
    use ruzstd::io::Read;

    let cap = zstd_declared_size(src).unwrap_or_else(|| src.len().saturating_mul(4));
    let mut out = Vec::with_capacity(cap);
    let mut fd = FrameDecoder::new();
    let mut s = src;
    let mut chunk = alloc::vec![0u8; 64 * 1024];
    while !s.is_empty() {
        // Stop cleanly if trailing zero padding or another archive follows.
        if !is_zstd_magic(s) { break }
        match fd.reset(&mut s) {
            Ok(()) => {}
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame { length, .. })) => {
                s = s.get(length as usize..).ok_or(EINVAL)?;
                continue;
            }
            Err(_) => return Err(EINVAL),
        }
        loop {
            fd.decode_blocks(&mut s, BlockDecodingStrategy::UptoBytes(1 << 20)).map_err(|_| EINVAL)?;
            loop {
                let n = fd.read(&mut chunk).map_err(|_| EINVAL)?;
                if n == 0 { break }
                out.extend_from_slice(&chunk[..n]);
            }
            if fd.is_finished() && fd.can_collect() == 0 { break }
        }
        if let (Some(want), Some(got)) = (fd.get_checksum_from_data(), fd.get_calculated_checksum()) {
            if want != got {
                crate::println!("initramfs: zstd checksum mismatch ({want:#x} != {got:#x})");
                return Err(EINVAL);
            }
        }
    }
    Ok(out)
}

const CRC32_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = if (c & 1) != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            j += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

#[inline]
fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    for &b in data {
        c = CRC32_TABLE[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

fn decompress_gzip(src: &[u8]) -> KResult<Vec<u8>> {
    use miniz_oxide::inflate::stream::{inflate, InflateState};
    use miniz_oxide::{DataFormat, MZFlush, MZStatus};

    let mut out = Vec::with_capacity(src.len().saturating_mul(4));
    let mut s = src;
    let mut chunk = alloc::vec![0u8; 64 * 1024];
    while !s.is_empty() {
        if !is_gzip_magic(s) { break }
        let flg = s[3];
        if flg & 0xe0 != 0 { return Err(EINVAL) } // reserved flags
        let mut o = 10usize;
        if flg & 0x04 != 0 { // FEXTRA
            if o + 2 > s.len() { return Err(EINVAL) }
            let xlen = u16::from_le_bytes([s[o], s[o + 1]]) as usize;
            o += 2 + xlen;
        }
        if flg & 0x08 != 0 { // FNAME
            while o < s.len() && s[o] != 0 { o += 1; }
            o += 1;
        }
        if flg & 0x10 != 0 { // FCOMMENT
            while o < s.len() && s[o] != 0 { o += 1; }
            o += 1;
        }
        if o > s.len() { return Err(EINVAL) }
        if flg & 0x02 != 0 { // FHCRC (RFC 1952 §2.3.1.2: low 16 bits of CRC32 over header bytes)
            if o + 2 > s.len() { return Err(EINVAL) }
            let want = u16::from_le_bytes([s[o], s[o + 1]]);
            let got = (crc32_update(0, &s[..o]) & 0xffff) as u16;
            if want != got {
                crate::println!("initramfs: gzip FHCRC mismatch ({want:#06x} != {got:#06x})");
                return Err(EINVAL);
            }
            o += 2;
        }
        s = &s[o..];

        let mut state = InflateState::new_boxed(DataFormat::Raw);
        let mut member_out = 0u32;
        let mut member_crc = 0u32;
        loop {
            let res = inflate(&mut state, s, &mut chunk, MZFlush::None);
            s = &s[res.bytes_consumed..];
            if res.bytes_written > 0 {
                let produced = &chunk[..res.bytes_written];
                member_crc = crc32_update(member_crc, produced);
                out.extend_from_slice(produced);
                member_out = member_out.wrapping_add(res.bytes_written as u32);
            }
            match res.status {
                Ok(MZStatus::StreamEnd) => break,
                Ok(MZStatus::Ok) => {
                    if res.bytes_consumed == 0 && res.bytes_written == 0 {
                        return Err(EINVAL);
                    }
                }
                _ => return Err(EINVAL),
            }
        }
        // RFC 1952 8-byte trailer: CRC32 (4 bytes) + ISIZE mod 2^32 (4 bytes)
        if s.len() < 8 { return Err(EINVAL) }
        let crc_want = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
        if crc_want != member_crc {
            crate::println!("initramfs: gzip CRC32 mismatch ({crc_want:#010x} != {member_crc:#010x})");
            return Err(EINVAL);
        }
        let isize_want = u32::from_le_bytes([s[4], s[5], s[6], s[7]]);
        if isize_want != member_out {
            crate::println!("initramfs: gzip ISIZE mismatch ({isize_want} != {member_out})");
            return Err(EINVAL);
        }
        s = &s[8..];
        // Skip zero padding between concatenated gzip initramfs members
        while s.first() == Some(&0) { s = &s[1..]; }
    }
    Ok(out)
}

pub fn unpack(data: &[u8]) -> KResult<usize> {
    if is_zstd_magic(data) {
        let plain = decompress_zstd(data)?;
        crate::println!("ferrite: initramfs: decompressed zstd {} -> {} bytes", data.len(), plain.len());
        return unpack_raw(&plain);
    }
    if is_gzip_magic(data) {
        let plain = decompress_gzip(data)?;
        crate::println!("ferrite: initramfs: decompressed gzip {} -> {} bytes", data.len(), plain.len());
        return unpack_raw(&plain);
    }
    unpack_raw(data)
}

fn unpack_raw(data: &[u8]) -> KResult<usize> {
    let mut off = 0;
    let mut n = 0;
    while off + 110 <= data.len() {
        let h = &data[off..off + 110];
        if &h[..6] != b"070701" && &h[..6] != b"070702" {
            // skip zero padding between concatenated archives
            if h[0] == 0 { off += 4; continue }
            // handle concatenated compressed archive following an uncompressed cpio
            let rem = &data[off..];
            if is_zstd_magic(rem) || is_gzip_magic(rem) {
                n += unpack(rem)?;
                break;
            }
            return Err(EINVAL);
        }
        let mode = hex(&h[14..22]) as u32;
        let uid = hex(&h[22..30]) as u32;
        let gid = hex(&h[30..38]) as u32;
        let mtime = hex(&h[46..54]) as i64;
        let fsize = hex(&h[54..62]) as usize;
        let rmaj = hex(&h[78..86]);
        let rmin = hex(&h[86..94]);
        let nsize = hex(&h[94..102]) as usize;
        if nsize == 0 { return Err(EINVAL) }
        let name_start = off + 110;
        let name_end = name_start.checked_add(nsize).ok_or(EINVAL)?;
        if name_end > data.len() { return Err(EINVAL) }
        let name = &data[name_start..name_end - 1];
        let data_start = (name_end + 3) & !3;
        let data_end = data_start.checked_add(fsize).ok_or(EINVAL)?;
        if data_end > data.len() { return Err(EINVAL) }
        let body = &data[data_start..data_end];
        off = (data_end + 3) & !3;
        if name == b"TRAILER!!!" { continue }
        let path: Vec<u8> = if name.starts_with(b"/") { name.to_vec() } else { let mut p = b"/".to_vec(); p.extend_from_slice(name); p };
        if path == b"/." || path == b"/" { continue }
        let (dir, _, last) = match resolve_parent(None, &path) { Ok(x) => x, Err(_) => continue };
        let node: KResult<Arc<dyn Inode>> = match mode & S_IFMT {
            S_IFDIR => match dir.lookup(&last) { Ok(d) => Ok(d), Err(_) => dir.create(&last, mode, 0) },
            S_IFREG => {
                let _ = dir.unlink(&last, false);
                let f = dir.create(&last, mode, 0)?;
                if let Some(t) = f.as_any().downcast_ref::<tmpfs::TmpFile>() { t.set_contents(body); }
                Ok(f)
            }
            S_IFLNK => { let _ = dir.unlink(&last, false); dir.symlink(&last, body) }
            S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK => { let _ = dir.unlink(&last, false); dir.create(&last, mode, (rmaj << 8) | rmin) }
            _ => continue,
        };
        if let Ok(i) = node {
            let _ = i.set_owner(uid, gid);
            let _ = i.set_mode(mode & 0o7777);
            let _ = i.set_times(Some((mtime, 0)), Some((mtime, 0)));
        }
        n += 1;
    }
    Ok(n)
}
