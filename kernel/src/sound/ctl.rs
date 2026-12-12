//! /dev/snd/controlC<n>: the control device (sound/core/control.c plus the
//! PCM ioctls pcm.c registers on it). Exposes Master Playback Volume & Switch
//! mixer elements on `FerriteMix` so `amixer`, `alsamixer`, and desktop mixers
//! control kernel master gain directly.
use alloc::sync::Arc;
use core::any::Any;
use core::sync::atomic::{AtomicI32, AtomicBool, Ordering};
use crate::errno::*;
use crate::fs::{alloc_ino, File, Inode, Stat, S_IFCHR};
use crate::mm::uaccess;
use crate::task::wait::{wait_until, WaitQueue};
use super::Card;

pub const CTL_VERSION: u32 = 0x0002000a;

const PVERSION: u32 = 0x80045500;
const CARD_INFO: u32 = 0x81785501;
const ELEM_LIST: u32 = 0xc0505510;
const ELEM_INFO: u32 = 0xc1105511;
const ELEM_READ: u32 = 0xc4c85512;
const ELEM_WRITE: u32 = 0xc4c85513;
const SUBSCRIBE_EVENTS: u32 = 0xc0045516;
const TLV_READ: u32 = 0xc008551a;
const HWDEP_NEXT_DEVICE: u32 = 0xc0045520;
const PCM_NEXT_DEVICE: u32 = 0x80045530;
const PCM_INFO: u32 = 0xc1205531;
const PCM_PREFER_SUBDEVICE: u32 = 0x40045532;
const RAWMIDI_NEXT_DEVICE: u32 = 0xc0045540;
const UMP_NEXT_DEVICE: u32 = 0xc0045543;
const POWER: u32 = 0xc00455d0;
const POWER_STATE: u32 = 0x800455d1;

pub struct CtlFile {
    card: Arc<Card>,
    ino: u64,
    rdev: u64,
    subscribed: AtomicBool,
    prefer_subdevice: AtomicI32,
    /// readers of events wait here (no mixer elements yet, so nothing wakes them but signals)
    wq: WaitQueue,
}

/// sizeof(struct snd_ctl_event)
const EVENT_SIZE: usize = 72;

const ELEM_IFACE_MIXER: i32 = 2;
const ELEM_TYPE_BOOLEAN: i32 = 1;
const ELEM_TYPE_INTEGER: i32 = 2;
const ELEM_ACCESS_RW: u32 = 1 | 2; // READ | WRITE

const MIXER_ELEMS: &[(u32, &str, i32, i64, i64)] = &[
    (1, "Master Playback Volume", ELEM_TYPE_INTEGER, 0, 100),
    (2, "Master Playback Switch", ELEM_TYPE_BOOLEAN, 0, 1),
];

fn write_elem_id(dst: &mut [u8], numid: u32, name: &str) {
    dst[..64].fill(0);
    dst[0..4].copy_from_slice(&numid.to_le_bytes());
    dst[4..8].copy_from_slice(&ELEM_IFACE_MIXER.to_le_bytes());
    cpy(&mut dst[16..60], name);
}

fn match_mixer_elem(id_bytes: &[u8]) -> Option<u32> {
    let numid = u32::from_le_bytes([id_bytes[0], id_bytes[1], id_bytes[2], id_bytes[3]]);
    if numid != 0 {
        return MIXER_ELEMS.iter().find(|e| e.0 == numid).map(|e| e.0);
    }
    let iface = i32::from_le_bytes([id_bytes[4], id_bytes[5], id_bytes[6], id_bytes[7]]);
    if iface != ELEM_IFACE_MIXER {
        return None;
    }
    let name_slice = &id_bytes[16..60];
    let end = name_slice.iter().position(|&b| b == 0).unwrap_or(name_slice.len());
    let name = core::str::from_utf8(&name_slice[..end]).ok()?;
    MIXER_ELEMS.iter().find(|e| e.1 == name).map(|e| e.0)
}

impl CtlFile {
    pub fn new(card: Arc<Card>, rdev: u64) -> Arc<dyn Inode> {
        Arc::new(CtlFile { card, ino: alloc_ino(), rdev, subscribed: AtomicBool::new(false), prefer_subdevice: AtomicI32::new(-1), wq: WaitQueue::new() })
    }
    fn has_mix_elems(&self) -> bool {
        self.card.driver == "FerriteMix"
    }
    fn elem_list(&self, arg: u64) -> KResult<i64> {
        let mut b = [0u8; 24];
        uaccess::copy_from_user(&mut b, arg)?;
        let offset = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
        let space = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as usize;
        let pids_ptr = u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]);
        let elems: &[(u32, &str, i32, i64, i64)] = if self.has_mix_elems() { MIXER_ELEMS } else { &[] };
        let count = elems.len() as u32;
        let mut used = 0u32;
        if pids_ptr != 0 && space > 0 && offset < elems.len() {
            let take = space.min(elems.len() - offset);
            for (i, &(numid, name, _, _, _)) in elems[offset..offset + take].iter().enumerate() {
                let mut id = [0u8; 64];
                write_elem_id(&mut id, numid, name);
                uaccess::copy_to_user(pids_ptr + (i as u64) * 64, &id)?;
            }
            used = take as u32;
        }
        b[8..12].copy_from_slice(&used.to_le_bytes());
        b[12..16].copy_from_slice(&count.to_le_bytes());
        uaccess::copy_to_user(arg, &b[..16])?;
        Ok(0)
    }
    fn elem_info(&self, arg: u64) -> KResult<i64> {
        if !self.has_mix_elems() { return Err(ENOENT) }
        let mut id_in = [0u8; 64];
        uaccess::copy_from_user(&mut id_in, arg)?;
        let numid = match_mixer_elem(&id_in).ok_or(ENOENT)?;
        let &(_, name, typ, vmin, vmax) = MIXER_ELEMS.iter().find(|e| e.0 == numid).ok_or(ENOENT)?;
        let mut info = [0u8; 272];
        write_elem_id(&mut info[0..64], numid, name);
        info[64..68].copy_from_slice(&typ.to_le_bytes());
        info[68..72].copy_from_slice(&ELEM_ACCESS_RW.to_le_bytes());
        info[72..76].copy_from_slice(&1u32.to_le_bytes()); // count = 1
        info[76..80].copy_from_slice(&(-1i32).to_le_bytes()); // owner = -1
        if typ == ELEM_TYPE_INTEGER {
            info[80..88].copy_from_slice(&vmin.to_le_bytes());
            info[88..96].copy_from_slice(&vmax.to_le_bytes());
            info[96..104].copy_from_slice(&1i64.to_le_bytes());
        }
        uaccess::copy_to_user(arg, &info)?;
        Ok(0)
    }
    fn elem_read(&self, arg: u64) -> KResult<i64> {
        if !self.has_mix_elems() { return Err(ENOENT) }
        let mut id_in = [0u8; 64];
        uaccess::copy_from_user(&mut id_in, arg)?;
        let numid = match_mixer_elem(&id_in).ok_or(ENOENT)?;
        let &(_, name, _, _, _) = MIXER_ELEMS.iter().find(|e| e.0 == numid).ok_or(ENOENT)?;
        let mut id_out = [0u8; 64];
        write_elem_id(&mut id_out, numid, name);
        uaccess::copy_to_user(arg, &id_out)?;
        let val: i64 = match numid {
            1 => super::mixer::master_volume() as i64,
            2 => if super::mixer::master_muted() { 0 } else { 1 },
            _ => return Err(ENOENT),
        };
        uaccess::copy_to_user(arg + 72, &val.to_le_bytes())?;
        Ok(0)
    }
    fn elem_write(&self, arg: u64) -> KResult<i64> {
        if !self.has_mix_elems() { return Err(ENOENT) }
        let mut id_in = [0u8; 64];
        uaccess::copy_from_user(&mut id_in, arg)?;
        let numid = match_mixer_elem(&id_in).ok_or(ENOENT)?;
        let mut raw_val = [0u8; 8];
        uaccess::copy_from_user(&mut raw_val, arg + 72)?;
        let val = i64::from_le_bytes(raw_val);
        match numid {
            1 => super::mixer::set_master_volume(val.clamp(0, 100) as u32),
            2 => super::mixer::set_master_muted(val == 0),
            _ => return Err(ENOENT),
        }
        Ok(0)
    }
    fn card_info(&self, arg: u64) -> KResult<i64> {
        let c = &self.card;
        let mut b = [0u8; 376];
        b[0..4].copy_from_slice(&(c.number as i32).to_le_bytes());
        cpy(&mut b[8..24], &c.id);
        cpy(&mut b[24..40], &c.driver);
        cpy(&mut b[40..72], &c.shortname);
        cpy(&mut b[72..152], &c.longname);
        cpy(&mut b[168..248], &c.mixername);
        cpy(&mut b[248..376], &c.components);
        uaccess::copy_to_user(arg, &b)?;
        Ok(0)
    }
}

/// strscpy into a fixed field: truncated, always NUL-terminated.
pub fn cpy(dst: &mut [u8], s: &str) {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
    dst[n..].fill(0);
}

impl Inode for CtlFile {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o660, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        match cmd {
            PVERSION => { uaccess::write(arg, &CTL_VERSION)?; Ok(0) }
            CARD_INFO => self.card_info(arg),
            ELEM_LIST => self.elem_list(arg),
            ELEM_INFO => self.elem_info(arg),
            ELEM_READ => self.elem_read(arg),
            ELEM_WRITE => self.elem_write(arg),
            TLV_READ => Err(ENOENT),
            SUBSCRIBE_EVENTS => {
                let v: i32 = uaccess::read(arg)?;
                match v {
                    0 => self.subscribed.store(false, Ordering::Relaxed),
                    v if v > 0 => self.subscribed.store(true, Ordering::Relaxed),
                    _ => { let s = self.subscribed.load(Ordering::Relaxed) as i32; uaccess::write(arg, &s)?; }
                }
                Ok(0)
            }
            POWER => Err(ENOPROTOOPT),
            POWER_STATE => { uaccess::write(arg, &0u32)?; Ok(0) } // SNDRV_CTL_POWER_D0
            PCM_NEXT_DEVICE => {
                let dev: i32 = uaccess::read(arg)?;
                // snd_pcm_next: the lowest device number above `dev`
                let next = self.card.pcms.iter().map(|p| p.device as i32).filter(|&d| d > dev).min().unwrap_or(-1);
                uaccess::write(arg, &next)?;
                Ok(0)
            }
            PCM_INFO => {
                let mut hdr = [0u8; 12];
                uaccess::copy_from_user(&mut hdr, arg)?;
                let dev = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                let sub = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                let stream = i32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                if !(0..=1).contains(&stream) { return Err(EINVAL) }
                let p = self.card.pcms.iter().find(|p| p.device == dev).ok_or(ENXIO)?;
                let subs = &p.streams[stream as usize];
                if subs.is_empty() { return Err(ENOENT) }
                let s = subs.get(sub as usize).ok_or(ENXIO)?;
                let avail = subs.iter().filter(|x| !x.opened()).count() as u32;
                uaccess::copy_to_user(arg, &s.info_bytes_with_avail(avail))?;
                Ok(0)
            }
            PCM_PREFER_SUBDEVICE => { let v: i32 = uaccess::read(arg)?; self.prefer_subdevice.store(v, Ordering::Relaxed); Ok(0) }
            // snd-hwdep is part of the sound core here: no hwdep devices
            HWDEP_NEXT_DEVICE => { uaccess::write(arg, &-1i32)?; Ok(0) }
            // no rawmidi/ump support: Linux without those modules answers ENOTTY
            RAWMIDI_NEXT_DEVICE | UMP_NEXT_DEVICE => Err(ENOTTY),
            _ => Err(ENOTTY),
        }
    }
    /// snd_ctl_read. Events only come from mixer elements, so none ever
    /// arrive: a non-blocking read gets EAGAIN and a blocking one sleeps
    /// until a signal interrupts it, as on Linux with an idle mixer.
    fn read_at(&self, _off: u64, buf: &mut crate::fs::IoBuf, f: Option<&File>) -> KResult<usize> {
        if !self.subscribed.load(Ordering::Relaxed) { return Err(EBADFD) }
        if buf.len() < EVENT_SIZE { return Err(EINVAL) }
        if f.map(|f| f.nonblock()).unwrap_or(false) { return Err(EAGAIN) }
        wait_until(&[&self.wq], None, || None::<()>)?;
        Err(EAGAIN)
    }
    fn poll(&self, _f: &File) -> u32 { 0 }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn as_any(&self) -> &dyn Any { self }
}
