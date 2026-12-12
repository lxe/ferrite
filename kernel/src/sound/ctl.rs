//! /dev/snd/controlC<n>: the control device (sound/core/control.c plus the
//! PCM ioctls pcm.c registers on it). No mixer elements yet: ELEM_LIST
//! reports zero, which alsa-lib and amixer handle as an empty mixer.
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

impl CtlFile {
    pub fn new(card: Arc<Card>, rdev: u64) -> Arc<dyn Inode> {
        Arc::new(CtlFile { card, ino: alloc_ino(), rdev, subscribed: AtomicBool::new(false), prefer_subdevice: AtomicI32::new(-1), wq: WaitQueue::new() })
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
            ELEM_LIST => {
                // offset, space, used, count, pids: no elements
                let mut b = [0u8; 16];
                uaccess::copy_from_user(&mut b, arg)?;
                b[8..16].fill(0);
                uaccess::copy_to_user(arg, &b)?;
                Ok(0)
            }
            ELEM_INFO | ELEM_READ | ELEM_WRITE | TLV_READ => Err(ENOENT),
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
