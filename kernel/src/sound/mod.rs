//! ALSA: the sound core. Cards with PCM devices, the character devices
//! under /dev/snd (major 116, Linux's static minor scheme), and
//! /proc/asound. Drivers (virtio_snd today, Intel HDA later) describe their
//! streams through `pcm::Backend` and register a `Card`; everything user
//! space sees (the control and PCM ioctls, the ring buffer, pointers and
//! states) lives in ctl.rs and pcm.rs.
pub mod params;
pub mod pcm;
pub mod ctl;
pub mod virtio_snd;
pub mod hda;
pub mod usb_audio;
pub mod mixer;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::errno::*;
use crate::fs::{Inode, S_IFCHR, S_IFDIR};
use crate::sync::SpinLock;
use crate::task::wait::WaitQueue;
use pcm::Substream;

pub const MAJOR: u64 = 116;
/// SNDRV_DEVICE_TYPE_*: minor = card * 32 + type (+ device)
const MINOR_CONTROL: u64 = 0;
const MINOR_PCM_PLAYBACK: u64 = 16;
const MINOR_PCM_CAPTURE: u64 = 24;

pub const PLAYBACK: usize = 0;
pub const CAPTURE: usize = 1;

/// One PCM device: one or more substreams per direction.
pub struct Pcm {
    pub device: u32,
    pub id: String,
    pub name: String,
    pub dev_class: u32,
    pub dev_subclass: u32,
    pub streams: [Vec<Arc<Substream>>; 2],
}

pub struct Card {
    pub number: u32,
    pub id: String,
    pub driver: String,
    pub shortname: String,
    pub longname: String,
    pub mixername: String,
    pub components: String,
    pub pcms: Vec<Pcm>,
}

static CARDS: SpinLock<Vec<Arc<Card>>> = SpinLock::new(Vec::new());
pub fn card(n: u32) -> Option<Arc<Card>> { CARDS.lock().iter().find(|c| c.number == n).cloned() }
pub fn cards_snapshot() -> Vec<Arc<Card>> { CARDS.lock().clone() }
pub fn next_card_number() -> u32 {
    let cs = CARDS.lock();
    (0..32u32).find(|&n| !cs.iter().any(|c| c.number == n)).unwrap_or(cs.len() as u32)
}

/// snd_card_set_id from the short name: its last word, letters and digits only.
pub fn card_id_from_name(name: &str) -> String {
    let last = name.split(' ').filter(|w| !w.is_empty()).last().unwrap_or("Card");
    let id: String = last.chars().filter(|c| c.is_ascii_alphanumeric()).take(15).collect();
    if id.is_empty() { "Default".into() } else { id }
}

/// A sleeping lock for process context (Linux's mutex): serialises the
/// operations that call into a driver and may wait for the device.
pub struct Mutex { locked: AtomicBool, wq: WaitQueue }
pub struct MutexGuard<'a>(&'a Mutex);
impl Mutex {
    pub const fn new() -> Mutex { Mutex { locked: AtomicBool::new(false), wq: WaitQueue::new() } }
    pub fn lock(&self) -> MutexGuard<'_> {
        crate::task::wait::wait_uninterruptible(&[&self.wq], || {
            self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok().map(|_| ())
        });
        MutexGuard(self)
    }
}
impl Drop for MutexGuard<'_> {
    fn drop(&mut self) { self.0.locked.store(false, Ordering::Release); self.0.wq.wake_one(); }
}

/// chrdev open for major 116.
fn open(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let minor = rdev & 0xff;
    let (n, typ) = ((minor / 32) as u32, minor % 32);
    let c = card(n).ok_or(ENODEV)?;
    match typ {
        MINOR_CONTROL => Ok(ctl::CtlFile::new(c, rdev)),
        t if (MINOR_PCM_PLAYBACK..MINOR_PCM_PLAYBACK + 8).contains(&t) || (MINOR_PCM_CAPTURE..MINOR_PCM_CAPTURE + 8).contains(&t) => {
            let (dir, dev) = if t >= MINOR_PCM_CAPTURE { (CAPTURE, t - MINOR_PCM_CAPTURE) } else { (PLAYBACK, t - MINOR_PCM_PLAYBACK) };
            let subs = c.pcms.iter().find(|p| p.device as u64 == dev).map(|p| p.streams[dir].clone()).unwrap_or_default();
            if subs.is_empty() { return Err(ENODEV) }
            Ok(pcm::PcmFile::new_multi(subs, rdev))
        }
        _ => Err(ENODEV),
    }
}

/// Probe sound hardware. Called once at boot after PCI and /dev are up.
pub fn init() {
    virtio_snd::probe();
    hda::probe();
    usb_audio::probe();
    mixer::init();
}

/// Make a card visible: /dev/snd nodes and /proc/asound entries.
pub fn register_card(card: Card) {
    let card = Arc::new(card);
    let first = {
        let mut cs = CARDS.lock();
        cs.push(card.clone());
        cs.len() == 1
    };
    if first { crate::fs::dev::register_chrdev(MAJOR, "alsa", open); }
    let n = card.number as u64;
    let mk = |name: String, minor: u64| {
        let _ = crate::fs::dev::unlink(name.as_bytes());
        let _ = crate::fs::dev::mknod(name.as_bytes(), S_IFCHR | 0o666, crate::fs::dev::mkdev(MAJOR, minor));
    };
    mk(format!("snd/controlC{}", n), n * 32 + MINOR_CONTROL);
    for p in &card.pcms {
        // static minors give each direction 8 devices; more would collide
        if p.device >= 8 { crate::println!("snd: card {} PCM device {} has no minor number", n, p.device); continue }
        if !p.streams[PLAYBACK].is_empty() { mk(format!("snd/pcmC{}D{}p", n, p.device), n * 32 + MINOR_PCM_PLAYBACK + p.device as u64); }
        if !p.streams[CAPTURE].is_empty() { mk(format!("snd/pcmC{}D{}c", n, p.device), n * 32 + MINOR_PCM_CAPTURE + p.device as u64); }
    }
    procfs(&card, first);
}

/// Remove a hot-unplugged card: wake/disconnect all substreams, unlink `/dev/snd/*` and `/proc/asound/card<n>`.
pub fn unregister_card(card_no: u32) {
    let removed = {
        let mut cs = CARDS.lock();
        cs.iter().position(|c| c.number == card_no).map(|i| cs.remove(i))
    };
    let Some(card) = removed else { return };
    let n = card.number;
    let _ = crate::fs::dev::unlink(format!("snd/controlC{}", n).as_bytes());
    for p in &card.pcms {
        for sub in &p.streams[PLAYBACK] { sub.disconnect(); }
        for sub in &p.streams[CAPTURE] { sub.disconnect(); }
        if p.device < 8 {
            if !p.streams[PLAYBACK].is_empty() {
                let _ = crate::fs::dev::unlink(format!("snd/pcmC{}D{}p", n, p.device).as_bytes());
            }
            if !p.streams[CAPTURE].is_empty() {
                let _ = crate::fs::dev::unlink(format!("snd/pcmC{}D{}c", n, p.device).as_bytes());
            }
        }
    }
    if let Some(root) = ASOUND.try_get() {
        root.remove_entry(format!("card{}", n).as_bytes());
        root.remove_entry(card.id.as_bytes());
    }
}

// ---------------- /proc/asound ----------------

static ASOUND: crate::sync::Once<Arc<crate::fs::tmpfs::TmpDir>> = crate::sync::Once::new();

fn procgen(f: impl Fn() -> String + Send + Sync + 'static) -> Arc<dyn Inode> {
    crate::fs::proc::ProcFile::new(0o444, alloc::boxed::Box::new(move || Ok(f().into_bytes())))
}
fn subdir(d: &Arc<dyn Inode>, name: &[u8]) -> Option<Arc<dyn Inode>> { d.create(name, S_IFDIR | 0o555, 0).ok() }
fn put(d: &Arc<dyn Inode>, name: &[u8], node: Arc<dyn Inode>) {
    if let Some(t) = d.as_any().downcast_ref::<crate::fs::tmpfs::TmpDir>() { t.insert(name, node) }
}

/// /proc/asound/cards (sound/core/init.c card_info_read)
fn cards_text() -> String {
    let cs = CARDS.lock();
    if cs.is_empty() { return "--- no soundcards ---\n".into() }
    cs.iter().map(|c| format!("{:2} [{:<15}]: {} - {}\n                      {}\n", c.number, c.id, c.driver, c.shortname, c.longname)).collect()
}
/// /proc/asound/pcm (pcm.c snd_pcm_proc_read)
fn pcm_text() -> String {
    let mut s = String::new();
    for c in CARDS.lock().iter() {
        for p in &c.pcms {
            s += &format!("{:02}-{:02}: {} : {}", c.number, p.device, p.id, p.name);
            if !p.streams[PLAYBACK].is_empty() { s += &format!(" : playback {}", p.streams[PLAYBACK].len()); }
            if !p.streams[CAPTURE].is_empty() { s += &format!(" : capture {}", p.streams[CAPTURE].len()); }
            s += "\n";
        }
    }
    s
}
/// /proc/asound/devices (sound.c snd_minor_info_read), sorted by minor
fn devices_text() -> String {
    let mut v: Vec<(u64, String)> = Vec::new();
    for c in CARDS.lock().iter() {
        let n = c.number as u64;
        v.push((n * 32, format!("{:3}: [{:2}]   : control\n", n * 32, n)));
        for p in &c.pcms {
            for (dir, base, what) in [(PLAYBACK, MINOR_PCM_PLAYBACK, "digital audio playback"), (CAPTURE, MINOR_PCM_CAPTURE, "digital audio capture")] {
                if !p.streams[dir].is_empty() {
                    let m = n * 32 + base + p.device as u64;
                    v.push((m, format!("{:3}: [{:2}-{:2}]: {}\n", m, n, p.device, what)));
                }
            }
        }
    }
    v.sort_by_key(|x| x.0);
    v.into_iter().map(|x| x.1).collect()
}

fn procfs(card: &Arc<Card>, first: bool) {
    if first {
        let root = crate::fs::tmpfs::TmpDir::new_root_mode(0o555);
        root.insert(b"cards", procgen(cards_text));
        root.insert(b"pcm", procgen(pcm_text));
        root.insert(b"devices", procgen(devices_text));
        root.insert(b"version", procgen(|| format!("Advanced Linux Sound Architecture Driver Version k{}.\n", crate::syscall::misc::RELEASE)));
        ASOUND.set(root.clone());
        crate::fs::proc::register_root_entry("asound", root);
    }
    let root: Arc<dyn Inode> = ASOUND.get().clone();
    let cname = format!("card{}", card.number);
    let Some(cd) = subdir(&root, cname.as_bytes()) else { return };
    let _ = root.symlink(card.id.as_bytes(), cname.as_bytes());
    let id = card.id.clone();
    put(&cd, b"id", procgen(move || format!("{}\n", id)));
    for p in &card.pcms {
        for (dir, ch) in [(PLAYBACK, 'p'), (CAPTURE, 'c')] {
            let subs = &p.streams[dir];
            let Some(first_sub) = subs.first() else { continue };
            let Some(pd) = subdir(&cd, format!("pcm{}{}", p.device, ch).as_bytes()) else { continue };
            let s1 = first_sub.clone();
            put(&pd, b"info", procgen(move || s1.info_text()));
            for (si, s) in subs.iter().enumerate() {
                let Some(sd) = subdir(&pd, format!("sub{}", si).as_bytes()) else { continue };
                let (a, b, c, d) = (s.clone(), s.clone(), s.clone(), s.clone());
                put(&sd, b"info", procgen(move || a.info_text()));
                put(&sd, b"hw_params", procgen(move || b.hw_params_text()));
                put(&sd, b"sw_params", procgen(move || c.sw_params_text()));
                put(&sd, b"status", procgen(move || d.status_text()));
            }
        }
    }
}

pub(crate) fn register_asound_entry(name: &[u8], node: Arc<dyn Inode>) {
    if let Some(root) = ASOUND.try_get() {
        root.insert(name, node);
    }
}
