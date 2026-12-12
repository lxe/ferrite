//! Linux input subsystem (`evdev` -> `/dev/input/eventN`, char major 13, minor 64+N).
#![deny(unsafe_code)]
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{self, dev::mkdev, File, Inode, IoBuf, IoSrc, Stat, POLLIN, POLLRDNORM, S_IFCHR};
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;
pub const BTN_FORWARD: u16 = 0x115;
pub const BTN_BACK: u16 = 0x116;
pub const BTN_TASK: u16 = 0x117;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct InputEvent {
    pub tv_sec: i64,
    pub tv_usec: i64,
    pub typ: u16,
    pub code: u16,
    pub value: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct InputId {
    pub bustype: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

pub const BUS_USB: u16 = 0x03;

const RING_CAP: usize = 2048;

struct DevRing {
    events: VecDeque<(u64, InputEvent)>,
    seq: u64,
    /// Sequence number of the last completed `EV_SYN/SYN_REPORT` frame so readers
    /// never observe partial frames missing `SYN_REPORT` under high-rate 1000 Hz mice.
    ready_seq: u64,
}

pub struct InputDevice {
    pub idx: u32,
    pub name: String,
    pub phys: String,
    pub id: InputId,
    pub ev_bits: u64,
    pub key_bits: [u64; 12], // covers codes 0..768 (keys + mouse buttons)
    pub rel_bits: u64,
    ring: SpinLock<DevRing>,
    wq: WaitQueue,
    /// EVIOCGRAB owner (the open file's inode number), 0 when not grabbed:
    /// only the owner sees events, and a grabbed keyboard stops feeding the console.
    grab: AtomicU64,
}

impl InputDevice {
    pub fn push(&self, typ: u16, code: u16, value: i32) {
        let ns = crate::time::now();
        let ev = InputEvent {
            tv_sec: (ns / 1_000_000_000) as i64,
            tv_usec: ((ns % 1_000_000_000) / 1_000) as i64,
            typ,
            code,
            value,
        };
        let is_sync = typ == EV_SYN && code == SYN_REPORT;
        {
            let mut r = self.ring.lock();
            r.seq += 1;
            let s = r.seq;
            if r.events.len() >= RING_CAP { r.events.pop_front(); }
            r.events.push_back((s, ev));
            if is_sync {
                r.ready_seq = s;
            }
        }
        if is_sync {
            self.wq.wake_all();
        }
    }

    pub fn sync(&self) {
        self.push(EV_SYN, SYN_REPORT, 0);
    }

    pub fn grabbed(&self) -> bool { self.grab.load(Ordering::Acquire) != 0 }

    pub fn set_key_bit(&mut self, code: u16) {
        let idx = (code / 64) as usize;
        if idx < self.key_bits.len() {
            self.key_bits[idx] |= 1u64 << (code % 64);
        }
    }
}

struct EvdevOpen {
    dev: Arc<InputDevice>,
    cursor: AtomicU64,
    ino: u64,
}

impl EvdevOpen {
    fn grabbed_by_other(&self) -> bool {
        let g = self.dev.grab.load(Ordering::Acquire);
        g != 0 && g != self.ino
    }
}

/// Closing the grabbing file releases the grab.
impl Drop for EvdevOpen {
    fn drop(&mut self) {
        let _ = self.dev.grab.compare_exchange(self.ino, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

impl Inode for EvdevOpen {
    fn stat(&self) -> Stat {
        Stat {
            dev: 5,
            ino: self.ino,
            mode: S_IFCHR | 0o666,
            nlink: 1,
            rdev: mkdev(13, 64 + self.dev.idx as u64),
            blksize: 4096,
            ..Default::default()
        }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        let ev_sz = core::mem::size_of::<InputEvent>();
        if buf.len() < ev_sz { return Err(EINVAL) }
        let max_ev = buf.len() / ev_sz;
        let nonblock = file.map(|f| f.nonblock()).unwrap_or(false);
        let batch: Vec<InputEvent> = wait_until(&[&self.dev.wq], None, || {
            let cur = self.cursor.load(Ordering::Acquire);
            let r = self.dev.ring.lock();
            if self.grabbed_by_other() {
                // events go to the grabbing client only
                self.cursor.store(r.ready_seq, Ordering::Release);
                return if nonblock { Some(Err(EAGAIN)) } else { None };
            }
            let ready = r.ready_seq;
            let mut out = Vec::new();
            let mut last_seq = cur;
            for &(s, ev) in r.events.iter() {
                if s > cur && s <= ready {
                    out.push(ev);
                    last_seq = s;
                    if out.len() >= max_ev { break }
                }
            }
            if !out.is_empty() {
                self.cursor.store(last_seq, Ordering::Release);
                return Some(Ok(out));
            }
            if nonblock { return Some(Err(EAGAIN)) }
            None
        })??;
        let mut bytes = Vec::with_capacity(batch.len() * ev_sz);
        for ev in &batch {
            bytes.extend_from_slice(&ev.tv_sec.to_ne_bytes());
            bytes.extend_from_slice(&ev.tv_usec.to_ne_bytes());
            bytes.extend_from_slice(&ev.typ.to_ne_bytes());
            bytes.extend_from_slice(&ev.code.to_ne_bytes());
            bytes.extend_from_slice(&ev.value.to_ne_bytes());
        }
        buf.put(0, &bytes)?;
        Ok(bytes.len())
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> { Ok(src.len()) }
    fn poll(&self, _f: &File) -> u32 {
        let cur = self.cursor.load(Ordering::Acquire);
        let r = self.dev.ring.lock();
        if r.ready_seq > cur && !self.grabbed_by_other() { POLLIN | POLLRDNORM } else { 0 }
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.dev.wq) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        let dir = (cmd >> 30) & 3;
        let size = ((cmd >> 16) & 0x3fff) as usize;
        let typ = ((cmd >> 8) & 0xff) as u8;
        let nr = (cmd & 0xff) as u8;
        if typ != b'E' { return Err(ENOTTY) }
        match nr {
            0x01 => { // EVIOCGVERSION
                uaccess::write(arg, &0x010001i32)?;
                Ok(0)
            }
            0x02 => { // EVIOCGID
                uaccess::write(arg, &self.dev.id)?;
                Ok(0)
            }
            0x06 => { // EVIOCGNAME(len)
                let mut b = self.dev.name.as_bytes().to_vec();
                b.push(0);
                let n = b.len().min(size);
                uaccess::copy_to_user(arg, &b[..n])?;
                Ok(n as i64)
            }
            0x07 => { // EVIOCGPHYS(len)
                let mut b = self.dev.phys.as_bytes().to_vec();
                b.push(0);
                let n = b.len().min(size);
                uaccess::copy_to_user(arg, &b[..n])?;
                Ok(n as i64)
            }
            0x08 | 0x09 => { // EVIOCGUNIQ / EVIOCGPROP
                let n = size.min(64);
                let z = [0u8; 64];
                uaccess::copy_to_user(arg, &z[..n])?;
                Ok(n as i64)
            }
            0x18..=0x1b => { // EVIOCGKEY / EVIOCGLED / EVIOCGSND / EVIOCGSW
                let n = size.min(96);
                let z = [0u8; 96];
                uaccess::copy_to_user(arg, &z[..n])?;
                Ok(n as i64)
            }
            0x20..=0x3f if dir == 2 => { // EVIOCGBIT(ev, len)
                let ev = (nr - 0x20) as u16;
                let mut tmp = [0u8; 96];
                match ev {
                    0 => tmp[..8].copy_from_slice(&self.dev.ev_bits.to_le_bytes()),
                    1 => {
                        for (i, w) in self.dev.key_bits.iter().enumerate() {
                            tmp[i * 8..(i + 1) * 8].copy_from_slice(&w.to_le_bytes());
                        }
                    }
                    2 => tmp[..8].copy_from_slice(&self.dev.rel_bits.to_le_bytes()),
                    _ => {}
                }
                let n = size.min(tmp.len());
                uaccess::copy_to_user(arg, &tmp[..n])?;
                Ok(n as i64)
            }
            0x90 => { // EVIOCGRAB: arg 1 grabs, 0 releases
                if arg != 0 {
                    self.dev.grab.compare_exchange(0, self.ino, Ordering::AcqRel, Ordering::Acquire).map_err(|_| EBUSY)?;
                } else {
                    self.dev.grab.compare_exchange(self.ino, 0, Ordering::AcqRel, Ordering::Acquire).map_err(|_| EINVAL)?;
                }
                self.dev.wq.wake_all();
                Ok(0)
            }
            0xa0 => Ok(0), // EVIOCSCLOCKID
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

static DEVS: SpinLock<Vec<Arc<InputDevice>>> = SpinLock::new(Vec::new());
static REGISTERED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn open_input(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let min = rdev & 0xff;
    if min < 64 { return Err(ENXIO) }
    let idx = (min - 64) as usize;
    let devs = DEVS.lock();
    let dev = devs.get(idx).cloned().ok_or(ENXIO)?;
    let seq = dev.ring.lock().ready_seq;
    Ok(Arc::new(EvdevOpen {
        dev,
        cursor: AtomicU64::new(seq),
        ino: fs::alloc_ino(),
    }))
}

fn format_bitmap(words: &[u64]) -> String {
    let mut hi = words.len();
    while hi > 0 && words[hi - 1] == 0 {
        hi -= 1;
    }
    if hi == 0 {
        return String::from("0");
    }
    let mut s = String::new();
    for i in (0..hi).rev() {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(&format!("{:x}", words[i]));
    }
    s
}

fn register_sysfs_input(dev: &InputDevice) {
    let idx = dev.idx;
    let minor = 64 + idx;
    let in_dir = crate::sysfs::mkdirs(&format!("devices/virtual/input/input{idx}"));
    let ev_dir = crate::sysfs::mkdirs(&format!("devices/virtual/input/input{idx}/event{idx}"));
    let id_dir = crate::sysfs::mkdirs(&format!("devices/virtual/input/input{idx}/id"));
    let cap_dir = crate::sysfs::mkdirs(&format!("devices/virtual/input/input{idx}/capabilities"));

    let ev_hex = format_bitmap(&[dev.ev_bits]);
    let key_hex = format_bitmap(&dev.key_bits);
    let rel_hex = format_bitmap(&[dev.rel_bits]);
    let prod = format!("{:x}/{:x}/{:x}/{:x}", dev.id.bustype, dev.id.vendor, dev.id.product, dev.id.version);
    let modalias = format!("input:b{:04X}v{:04X}p{:04X}e{:04X}-e0,1,kramlsfw", dev.id.bustype, dev.id.vendor, dev.id.product, dev.id.version);

    crate::sysfs::put_file(&in_dir, b"name", format!("{}\n", dev.name).as_bytes());
    crate::sysfs::put_file(&in_dir, b"phys", format!("{}\n", dev.phys).as_bytes());
    crate::sysfs::put_file(&in_dir, b"uniq", b"\n");
    crate::sysfs::put_file(&in_dir, b"properties", b"0\n");
    crate::sysfs::put_file(&in_dir, b"modalias", format!("{modalias}\n").as_bytes());
    let _ = in_dir.unlink(b"subsystem", false);
    let _ = in_dir.symlink(b"subsystem", b"../../../../class/input");

    crate::sysfs::put_file(&id_dir, b"bustype", format!("{:04x}\n", dev.id.bustype).as_bytes());
    crate::sysfs::put_file(&id_dir, b"vendor", format!("{:04x}\n", dev.id.vendor).as_bytes());
    crate::sysfs::put_file(&id_dir, b"product", format!("{:04x}\n", dev.id.product).as_bytes());
    crate::sysfs::put_file(&id_dir, b"version", format!("{:04x}\n", dev.id.version).as_bytes());

    crate::sysfs::put_file(&cap_dir, b"ev", format!("{ev_hex}\n").as_bytes());
    crate::sysfs::put_file(&cap_dir, b"key", format!("{key_hex}\n").as_bytes());
    crate::sysfs::put_file(&cap_dir, b"rel", format!("{rel_hex}\n").as_bytes());
    for zero_cap in ["abs", "msc", "led", "snd", "ff", "sw"] {
        crate::sysfs::put_file(&cap_dir, zero_cap.as_bytes(), b"0\n");
    }

    let quoted_name = format!("\"{}\"", dev.name);
    let quoted_phys = format!("\"{}\"", dev.phys);
    let mut in_props: Vec<(&str, &str)> = alloc::vec![
        ("PRODUCT", prod.as_str()),
        ("NAME", quoted_name.as_str()),
        ("PHYS", quoted_phys.as_str()),
        ("PROP", "0"),
        ("EV", ev_hex.as_str()),
    ];
    if key_hex != "0" { in_props.push(("KEY", key_hex.as_str())); }
    if rel_hex != "0" { in_props.push(("REL", rel_hex.as_str())); }
    in_props.push(("MODALIAS", modalias.as_str()));

    let class_in = crate::sysfs::mkdirs("class/input");
    let _ = class_in.unlink(format!("input{idx}").as_bytes(), false);
    let _ = class_in.symlink(format!("input{idx}").as_bytes(), format!("../../devices/virtual/input/input{idx}").as_bytes());

    crate::sysfs::put_uevent(&in_dir, &format!("/devices/virtual/input/input{idx}"), "input", &in_props);

    let dev_s = format!("13:{minor}\n");
    let minor_s = format!("{minor}");
    let devname_s = format!("input/event{idx}");
    crate::sysfs::put_file(&ev_dir, b"dev", dev_s.as_bytes());
    let _ = ev_dir.unlink(b"device", false);
    let _ = ev_dir.symlink(b"device", format!("../../input{idx}").as_bytes());
    let _ = ev_dir.unlink(b"subsystem", false);
    let _ = ev_dir.symlink(b"subsystem", b"../../../../../class/input");

    let _ = class_in.unlink(format!("event{idx}").as_bytes(), false);
    let _ = class_in.symlink(format!("event{idx}").as_bytes(), format!("../../devices/virtual/input/input{idx}/event{idx}").as_bytes());

    let dev_char = crate::sysfs::mkdirs("dev/char");
    let char_key = format!("13:{minor}");
    let _ = dev_char.unlink(char_key.as_bytes(), false);
    let _ = dev_char.symlink(char_key.as_bytes(), format!("../../devices/virtual/input/input{idx}/event{idx}").as_bytes());

    crate::sysfs::put_uevent(
        &ev_dir,
        &format!("/devices/virtual/input/input{idx}/event{idx}"),
        "input",
        &[("MAJOR", "13"), ("MINOR", minor_s.as_str()), ("DEVNAME", devname_s.as_str())],
    );
}

pub fn register(mut dev: InputDevice) -> Arc<InputDevice> {
    if !REGISTERED.swap(true, Ordering::AcqRel) {
        fs::dev::register_chrdev(13, "input", open_input);
    }
    let mut devs = DEVS.lock();
    let idx = devs.len() as u32;
    dev.idx = idx;
    let arc = Arc::new(dev);
    devs.push(arc.clone());
    drop(devs);
    let path = format!("input/event{}", idx);
    let _ = fs::dev::mknod(path.as_bytes(), S_IFCHR | 0o666, mkdev(13, 64 + idx as u64));
    register_sysfs_input(&arc);
    crate::println!("input: /dev/{} -> \"{}\" ({:04x}:{:04x})", path, arc.name, arc.id.vendor, arc.id.product);
    arc
}

pub fn new_device(name: String, phys: String, id: InputId) -> InputDevice {
    InputDevice {
        idx: 0,
        name,
        phys,
        id,
        ev_bits: 1u64 << EV_SYN,
        key_bits: [0; 12],
        rel_bits: 0,
        ring: SpinLock::new(DevRing { events: VecDeque::new(), seq: 0, ready_seq: 0 }),
        grab: AtomicU64::new(0),
        wq: WaitQueue::new(),
    }
}
