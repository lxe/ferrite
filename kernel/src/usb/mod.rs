//! USB Core: enumeration, descriptor parsing, `/sys/bus/usb/devices/*` & `/dev/bus/usb/*` (for `lsusb`).
pub mod hid;
pub mod hid_parse;
pub mod msc;
pub mod uvc;
pub mod xhci;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use crate::errno::*;
use crate::fs::{self, dev::mkdev, File, Inode, IoBuf, IoSrc, Stat, S_IFCHR, S_IFDIR, S_IFREG};
use crate::sync::SpinLock;
use xhci::Xhci;

struct UsbDevNode {
    busnum: u8,
    devnum: u8,
    raw_descriptors: Vec<u8>,
    ino: u64,
}

impl Inode for UsbDevNode {
    fn stat(&self) -> Stat {
        Stat {
            dev: 5,
            ino: self.ino,
            mode: S_IFCHR | 0o664,
            nlink: 1,
            rdev: mkdev(189, (self.busnum as u64 - 1) * 128 + (self.devnum as u64 - 1)),
            size: self.raw_descriptors.len() as u64,
            blksize: 4096,
            ..Default::default()
        }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { true }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let o = off as usize;
        if o >= self.raw_descriptors.len() { return Ok(0) }
        let n = buf.len().min(self.raw_descriptors.len() - o);
        buf.put(0, &self.raw_descriptors[o..o + n])?;
        Ok(n)
    }
    fn ioctl(&self, _f: &File, _cmd: u32, _arg: u64) -> KResult<i64> { Err(ENOTTY) }
    fn as_any(&self) -> &dyn Any { self }
}

/// Enumerated USB device snapshot exposed to external class drivers (e.g. `sound::usb_audio`).
#[derive(Clone)]
pub struct UsbDeviceInfo {
    pub xhci: Arc<Xhci>,
    pub slot: u8,
    pub port: u8,
    pub speed: u8,
    pub vid: u16,
    pub pid: u16,
    pub dev_class: u8,
    pub name: String,
    pub config_desc: Vec<u8>,
}

static USB_DEVS: SpinLock<Vec<UsbDeviceInfo>> = SpinLock::new(Vec::new());

/// Return all enumerated USB devices (for class drivers like UAC1/UAC2 USB Audio).
pub fn devices() -> Vec<UsbDeviceInfo> { USB_DEVS.lock().clone() }

/// Issue standard USB `SET_INTERFACE(iface, alt_setting)` control request.
pub fn set_interface(xhci: &Arc<Xhci>, slot: u8, iface: u8, alt: u8) -> Result<(), u8> {
    let setup = [0x01, 0x0B, alt, 0x00, iface, 0x00, 0x00, 0x00];
    xhci.control_xfer(slot, setup, false, &mut []).map(|_| ())
}

static USB_NODES: SpinLock<Vec<Arc<UsbDevNode>>> = SpinLock::new(Vec::new());

fn open_usbfs(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let min = rdev & 0xff;
    let bus = (min / 128) as u8 + 1;
    let dev = (min % 128) as u8 + 1;
    let nodes = USB_NODES.lock();
    nodes.iter().find(|n| n.busnum == bus && n.devnum == dev)
        .cloned()
        .map(|n| n as Arc<dyn Inode>)
        .ok_or(ENXIO)
}

fn put_sysfs(dir: &Arc<dyn Inode>, name: &[u8], data: &[u8]) {
    if let Ok(f) = dir.create(name, S_IFREG | 0o444, 0) {
        let _ = f.write_at(0, &IoSrc::K(data), None);
    }
}

fn register_sysfs_device(
    real_devs_dir: &Arc<dyn Inode>,
    bus_devs_dir: &Arc<dyn Inode>,
    sys_name: &str,
    busnum: u8,
    devnum: u8,
    speed_str: &str,
    vid: u16,
    pid: u16,
    dev_class: u8,
    manufacturer: &str,
    product: &str,
    raw_descriptors: Vec<u8>,
) {
    let minor = (busnum as u64 - 1) * 128 + (devnum as u64 - 1);
    if let Ok(d) = real_devs_dir.create(sys_name.as_bytes(), S_IFDIR | 0o755, 0) {
        let uevent = format!(
            "MAJOR=189\nMINOR={}\nDEVNAME=bus/usb/{:03}/{:03}\nDEVTYPE=usb_device\nDRIVER=usb\nPRODUCT={:x}/{:x}/100\nTYPE={}/0/0\nBUSNUM={:03}\nDEVNUM={:03}\n",
            minor, busnum, devnum, vid, pid, dev_class, busnum, devnum
        );
        put_sysfs(&d, b"uevent", uevent.as_bytes());
        let _ = d.symlink(b"subsystem", b"../../bus/usb");
        put_sysfs(&d, b"busnum", format!("{}\n", busnum).as_bytes());
        put_sysfs(&d, b"devnum", format!("{}\n", devnum).as_bytes());
        put_sysfs(&d, b"dev", format!("189:{}\n", minor).as_bytes());
        put_sysfs(&d, b"speed", format!("{}\n", speed_str).as_bytes());
        put_sysfs(&d, b"idVendor", format!("{:04x}\n", vid).as_bytes());
        put_sysfs(&d, b"idProduct", format!("{:04x}\n", pid).as_bytes());
        put_sysfs(&d, b"bDeviceClass", format!("{:02x}\n", dev_class).as_bytes());
        put_sysfs(&d, b"bConfigurationValue", b"1\n");
        if !manufacturer.is_empty() {
            put_sysfs(&d, b"manufacturer", format!("{}\n", manufacturer).as_bytes());
        }
        if !product.is_empty() {
            put_sysfs(&d, b"product", format!("{}\n", product).as_bytes());
        }
        put_sysfs(&d, b"descriptors", &raw_descriptors);
        let link_target = format!("../../../devices/usb/{}", sys_name);
        let _ = bus_devs_dir.symlink(sys_name.as_bytes(), link_target.as_bytes());
    }
    let node = Arc::new(UsbDevNode {
        busnum,
        devnum,
        raw_descriptors,
        ino: fs::alloc_ino(),
    });
    USB_NODES.lock().push(node);
    let dev_path = format!("bus/usb/{:03}/{:03}", busnum, devnum);
    let _ = fs::dev::mknod(
        dev_path.as_bytes(),
        S_IFCHR | 0o664,
        mkdev(189, minor),
    );
}

fn get_string_desc(xhci: &Arc<Xhci>, slot: u8, idx: u8) -> String {
    if idx == 0 { return String::new() }
    let mut buf = [0u8; 128];
    let setup = [0x80, 0x06, idx, 0x03, 0x09, 0x04, 128, 0x00]; // GET_DESCRIPTOR(STRING, lang=0x0409)
    let Ok(n) = xhci.control_xfer(slot, setup, true, &mut buf) else { return String::new() };
    if n < 2 || buf[1] != 0x03 { return String::new() }
    let dlen = (buf[0] as usize).min(n);
    let mut out = String::new();
    let mut i = 2;
    while i + 1 < dlen {
        let ch = u16::from_le_bytes([buf[i], buf[i + 1]]);
        if ch >= 0x20 && ch < 0x7f { out.push(ch as u8 as char); }
        i += 2;
    }
    out
}

fn speed_to_str(speed: u8) -> &'static str {
    match speed {
        2 => "1.5",
        1 => "12",
        3 => "480",
        4 => "5000",
        5 => "10000",
        _ => "12",
    }
}

fn make_root_hub_descriptors() -> Vec<u8> {
    // Standard 18-byte USB 3.0 Root Hub device descriptor + 25-byte config descriptor
    let dev: [u8; 18] = [
        18, 0x01, 0x00, 0x03, 0x09, 0x00, 0x03, 0x09,
        0x6b, 0x1d, // idVendor = 0x1d6b (Linux Foundation)
        0x03, 0x00, // idProduct = 0x0003 (3.0 root hub)
        0x07, 0x03, 0x03, 0x02, 0x01, 0x01,
    ];
    let cfg: [u8; 25] = [
        9, 0x02, 25, 0, 1, 1, 0, 0xe0, 0,
        9, 0x04, 0, 0, 1, 0x09, 0x00, 0x00, 0,
        7, 0x05, 0x81, 0x03, 4, 0, 12,
    ];
    let mut out = Vec::with_capacity(43);
    out.extend_from_slice(&dev);
    out.extend_from_slice(&cfg);
    out
}

fn enumerate_device(
    ctrl: &Arc<Xhci>,
    sysfs_dirs: &KResult<(Arc<dyn Inode>, Arc<dyn Inode>)>,
    root_port: u8,
    route_string: u32,
    depth: u8,
    speed: u8,
    parent_hub_slot: u8,
    parent_port: u8,
    sys_name: String,
    next_devnum: &mut u8,
) -> Option<u8> {
    let slot = ctrl.enable_slot()?;
    if !ctrl.address_device_ex(slot, root_port, route_string, speed, parent_hub_slot, parent_port) {
        ctrl.disable_slot(slot);
        return None;
    }

    // Read first 8 bytes of device descriptor to check bMaxPacketSize0 (for FS devices with mps < 64)
    let mut dev_desc = [0u8; 18];
    let get_dev8 = [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 8, 0];
    if let Err(cc) = ctrl.control_xfer(slot, get_dev8, true, &mut dev_desc[..8]) {
        crate::println!("usb {}: GET_DEV_DESC(8) failed (slot={}, speed={}, cc={})", sys_name, slot, speed, cc);
        ctrl.disable_slot(slot);
        return None;
    }
    if speed == 1 && dev_desc[7] > 0 && dev_desc[7] != 64 {
        let _ = ctrl.update_ep0_mps(slot, dev_desc[7] as u16);
    }
    let get_dev18 = [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0];
    if let Err(cc) = ctrl.control_xfer(slot, get_dev18, true, &mut dev_desc) {
        crate::println!("usb {}: GET_DEV_DESC(18) failed (slot={}, speed={}, cc={})", sys_name, slot, speed, cc);
        ctrl.disable_slot(slot);
        return None;
    }

    let vid = u16::from_le_bytes([dev_desc[8], dev_desc[9]]);
    let pid = u16::from_le_bytes([dev_desc[10], dev_desc[11]]);
    let dev_class = dev_desc[4];
    let mfg = get_string_desc(ctrl, slot, dev_desc[14]);
    let prod = get_string_desc(ctrl, slot, dev_desc[15]);

    // Read 9-byte config header, then full config descriptor
    let mut cfg_hdr = [0u8; 9];
    let get_cfg9 = [0x80, 0x06, 0x00, 0x02, 0x00, 0x00, 9, 0];
    if ctrl.control_xfer(slot, get_cfg9, true, &mut cfg_hdr).is_err() { ctrl.disable_slot(slot); return None }
    let total_len = (u16::from_le_bytes([cfg_hdr[2], cfg_hdr[3]]) as usize).clamp(9, 4096);
    let mut cfg_buf = vec![0u8; total_len];
    let get_cfg_all = [0x80, 0x06, 0x00, 0x02, 0x00, 0x00, total_len as u8, (total_len >> 8) as u8];
    let Ok(cfg_got) = ctrl.control_xfer(slot, get_cfg_all, true, &mut cfg_buf) else { ctrl.disable_slot(slot); return None };
    cfg_buf.truncate(cfg_got);
    let cfg_val = cfg_buf.get(5).copied().unwrap_or(1);

    // SET_CONFIGURATION
    let set_cfg = [0x00, 0x09, cfg_val, 0x00, 0x00, 0x00, 0x00, 0x00];
    let _ = ctrl.control_xfer(slot, set_cfg, false, &mut []);

    let devnum = *next_devnum;
    *next_devnum = next_devnum.saturating_add(1);
    let display_name = if !prod.is_empty() {
        if !mfg.is_empty() && !prod.starts_with(&mfg) { format!("{} {}", mfg, prod) } else { prod.clone() }
    } else {
        format!("USB Device {:04x}:{:04x}", vid, pid)
    };
    crate::println!(
        "usb {}: slot {} dev {} ({} Mbps) {:04x}:{:04x} \"{}\"",
        sys_name, slot, devnum, speed_to_str(speed), vid, pid, display_name
    );

    let dev_info = UsbDeviceInfo {
        xhci: ctrl.clone(),
        slot,
        port: root_port,
        speed,
        vid,
        pid,
        dev_class,
        name: display_name.clone(),
        config_desc: cfg_buf.clone(),
    };
    USB_DEVS.lock().push(dev_info.clone());

    let mut raw_desc = Vec::with_capacity(18 + cfg_buf.len());
    raw_desc.extend_from_slice(&dev_desc);
    raw_desc.extend_from_slice(&cfg_buf);
    if let Ok((rdir, bdir)) = sysfs_dirs {
        register_sysfs_device(
            rdir, bdir, &sys_name, 1, devnum, speed_to_str(speed),
            vid, pid, dev_class, &mfg, &prod, raw_desc,
        );
    }

    // External USB Hub (class 0x09): configure hub context and recursively enumerate downstream ports!
    if dev_class == 0x09 && depth < 4 {
        let mut hub_desc = [0u8; 16];
        let desc_type: u8 = if speed >= 4 { 0x2A } else { 0x29 }; // SS Hub vs USB2 Hub
        let get_hub = [0xA0, 0x06, 0x00, desc_type, 0x00, 0x00, 16, 0x00];
        if ctrl.control_xfer(slot, get_hub, true, &mut hub_desc).is_ok() && hub_desc[2] > 0 {
            let nports = hub_desc[2].min(15);
            let pwr_ms = ((hub_desc[5] as u64) * 2).clamp(20, 200);
            if speed >= 4 {
                let set_depth = [0x20, 0x0C, depth, 0x00, 0x00, 0x00, 0x00, 0x00]; // SET_HUB_DEPTH
                let _ = ctrl.control_xfer(slot, set_depth, false, &mut []);
            }
            if ctrl.configure_hub(slot, nports, speed) {
                for hp in 1..=nports {
                    let pwr = [0x23, 0x03, 8, 0, hp, 0, 0, 0]; // SET_FEATURE(PORT_POWER)
                    let _ = ctrl.control_xfer(slot, pwr, false, &mut []);
                }
                // Wait power-on-to-power-good plus USB 2.0 connect-debounce (150 ms)
                // so slow-booting USB DACs/peripherals behind hubs finish pulling up D+.
                ctrl.sleep_ms(pwr_ms + 150);
                for hp in 1..=nports {
                    let mut st = [0u8; 4];
                    let get_st = [0xA3, 0x00, 0, 0, hp, 0, 4, 0]; // GET_PORT_STATUS
                    if ctrl.control_xfer(slot, get_st, true, &mut st).is_err() { continue }
                    let status = u16::from_le_bytes([st[0], st[1]]);
                    if status & 1 == 0 { continue } // PORT_CONNECTION == 0
                    // Reset downstream port (USB2 needs PORT_RESET; USB3 may already be enabled)
                    if status & 2 == 0 {
                        let rst = [0x23, 0x03, 4, 0, hp, 0, 0, 0]; // SET_FEATURE(PORT_RESET)
                        let _ = ctrl.control_xfer(slot, rst, false, &mut []);
                        ctrl.sleep_ms(50);
                        let clr = [0x23, 0x01, 20, 0, hp, 0, 0, 0]; // CLEAR_FEATURE(C_PORT_RESET)
                        let _ = ctrl.control_xfer(slot, clr, false, &mut []);
                        if ctrl.control_xfer(slot, get_st, true, &mut st).is_err() { continue }
                    }
                    let status2 = u16::from_le_bytes([st[0], st[1]]);
                    if status2 & 2 == 0 { continue } // PORT_ENABLE == 0
                    let child_speed = if speed >= 4 {
                        4 // SuperSpeed
                    } else if status2 & (1 << 9) != 0 {
                        2 // Low-Speed
                    } else if status2 & (1 << 10) != 0 {
                        3 // High-Speed
                    } else {
                        1 // Full-Speed
                    };
                    let child_route = route_string | ((hp as u32 & 0xf) << (depth * 4));
                    // xHCI 1.2 §6.2.2: TT Hub Slot/Port for a LS/FS downstream device MUST be
                    // the nearest upstream High-Speed hub (including nested HS hubs like 1-8 -> 1-8.2).
                    let (tt_slot, tt_port) = if speed == 3 {
                        (slot, hp)
                    } else {
                        (parent_hub_slot, parent_port)
                    };
                    let child_name = format!("{}.{}", sys_name, hp);
                    enumerate_device(
                        ctrl, sysfs_dirs, root_port, child_route, depth + 1,
                        child_speed, tt_slot, tt_port, child_name, next_devnum,
                    );
                }
            }
        }
        return Some(slot);
    }

    // Walk interfaces & endpoints in config descriptor to bind class drivers (HID & MSC)
    let mut pos = 0usize;
    let mut cur_if: Option<(u8, u8, u8, u8)> = None; // (num, class, subclass, proto)
    let mut cur_hid_rlen: u16 = 0;
    let mut msc_in: Option<(u8, u16)> = None;
    let mut msc_out: Option<(u8, u16)> = None;
    let mut hid_attached = false;

    while pos + 2 <= cfg_buf.len() {
        let dlen = cfg_buf[pos] as usize;
        let dtype = cfg_buf[pos + 1];
        if dlen < 2 || pos + dlen > cfg_buf.len() { break }
        if dtype == 4 && dlen >= 9 {
            if let (Some((_, 0x08, 0x06, 0x50)), Some((ei, em)), Some((eo, om))) = (cur_if, msc_in, msc_out) {
                msc::attach(ctrl, slot, speed, display_name.clone(), ei, em, eo, om);
            }
            cur_if = Some((cfg_buf[pos + 2], cfg_buf[pos + 5], cfg_buf[pos + 6], cfg_buf[pos + 7]));
            cur_hid_rlen = 0;
            msc_in = None;
            msc_out = None;
            hid_attached = false;
        } else if dtype == 0x21 && dlen >= 9 {
            // USB HID class descriptor: walk (bDescriptorType, wDescriptorLength) pairs
            let n_desc = cfg_buf[pos + 5] as usize;
            for k in 0..n_desc {
                let off = pos + 6 + k * 3;
                if off + 3 <= pos + dlen && cfg_buf[off] == 0x22 {
                    cur_hid_rlen = u16::from_le_bytes([cfg_buf[off + 1], cfg_buf[off + 2]]);
                    break;
                }
            }
        } else if dtype == 5 && dlen >= 7 {
            let ep_addr = cfg_buf[pos + 2];
            let attrs = cfg_buf[pos + 3] & 0x3;
            let mps = u16::from_le_bytes([cfg_buf[pos + 4], cfg_buf[pos + 5]]) & 0x7ff;
            let interval = cfg_buf[pos + 6];
            if let Some((if_num, cls, sub, proto)) = cur_if {
                if cls == 0x03 && !hid_attached && attrs == 3 && (ep_addr & 0x80) != 0 {
                    hid::attach(ctrl, slot, root_port, speed, vid, pid, display_name.clone(), if_num, sub, proto, cur_hid_rlen, ep_addr, mps, interval);
                    hid_attached = true;
                }
                if cls == 0x08 && sub == 0x06 && proto == 0x50 && attrs == 2 {
                    if (ep_addr & 0x80) != 0 { msc_in = Some((ep_addr, mps)); }
                    else { msc_out = Some((ep_addr, mps)); }
                }
            }
        }
        pos += dlen;
    }
    if let (Some((_, 0x08, 0x06, 0x50)), Some((ei, em)), Some((eo, om))) = (cur_if, msc_in, msc_out) {
        msc::attach(ctrl, slot, speed, display_name, ei, em, eo, om);
    }
    // Bind USB Audio (UAC1/UAC2) and USB Video (UVC/V4L2) class drivers dynamically
    crate::sound::usb_audio::probe_device(&dev_info);
    uvc::probe_device(&dev_info);
    Some(slot)
}

struct UsbHostState {
    ctrl: Arc<Xhci>,
    sysfs_dirs: Option<(Arc<dyn Inode>, Arc<dyn Inode>)>,
    next_devnum: u8,
    root_slots: alloc::collections::BTreeMap<u8, (u8, String)>,
}

static USB_HOST: SpinLock<Option<UsbHostState>> = SpinLock::new(None);
static USB_WORKER_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static USB_PORT_Q: SpinLock<alloc::collections::VecDeque<u8>> = SpinLock::new(alloc::collections::VecDeque::new());
static USB_PORT_WQ: crate::task::wait::WaitQueue = crate::task::wait::WaitQueue::new();

pub fn worker_ready() -> bool {
    USB_WORKER_READY.load(core::sync::atomic::Ordering::Acquire)
}

/// Queue a hotplug port-change event onto USB's own dedicated `usb_worker` thread
/// (IRQ-safe; never touches the shared `kworker` used by NVIDIA RM/NVKMS timers).
pub fn enqueue_port_change(port: u8) {
    {
        let mut q = USB_PORT_Q.lock();
        if !q.contains(&port) { q.push_back(port); }
    }
    USB_PORT_WQ.wake_all();
}

/// Deferred hotplug handler invoked on `kworker` from xHCI Port Status Change Event TRBs.
pub fn handle_port_change(port: u8) {
    let (ctrl, sysfs_pair) = {
        let g = USB_HOST.lock();
        let Some(st) = g.as_ref() else { return };
        (st.ctrl.clone(), st.sysfs_dirs.clone())
    };
    let status = ctrl.port_status(port);
    let csc = (status & (1 << 17)) != 0;
    let ped = (status & 2) != 0;
    ctrl.clear_port_change_bits(port);
    let connected = (status & 1) != 0;

    let already = USB_HOST.lock().as_ref().map(|st| st.root_slots.contains_key(&port)).unwrap_or(false);
    // Tear down any existing slot on disconnect OR on a rapid unplug+replug where CSC fired
    // (or PED dropped) before usb_worker ran.
    if !connected || (already && (csc || !ped)) {
        let removed = USB_HOST.lock().as_mut().and_then(|st| st.root_slots.remove(&port));
        if let Some((slot, sys_name)) = removed {
            USB_DEVS.lock().retain(|d| d.slot != slot);
            crate::sound::usb_audio::disconnect(slot);
            uvc::disconnect(slot);
            ctrl.disable_slot(slot);
            if let Some((rdir, bdir)) = &sysfs_pair {
                let _ = bdir.unlink(sys_name.as_bytes(), false);
                let _ = rdir.unlink(sys_name.as_bytes(), true);
            }
            crate::println!("usb: hotplug disconnect port {} (slot {}, {})", port, slot, sys_name);
        }
        if !connected {
            return;
        }
    } else if already {
        return;
    }

    // USB 2.0 T_ATTDB connect-debounce: physical plug-in fires Port Status Change on
    // first electrical contact before the device stabilizes and pulls up D+/D-.
    ctrl.sleep_ms(150);
    ctrl.clear_port_change_bits(port);
    if (ctrl.port_status(port) & 1) == 0 { return; }

    let speed = ctrl.probe_and_reset_port(port).or_else(|| {
        ctrl.sleep_ms(150);
        ctrl.clear_port_change_bits(port);
        ctrl.probe_and_reset_port(port)
    });
    if let Some(speed) = speed {
        let sys_name = format!("1-{}", port);
        let mut devnum = {
            let mut g = USB_HOST.lock();
            let Some(st) = g.as_mut() else { return };
            let n = st.next_devnum;
            st.next_devnum = st.next_devnum.saturating_add(1);
            n
        };
        let sys_res = sysfs_pair.ok_or(ENOENT);
        if let Some(slot) = enumerate_device(&ctrl, &sys_res, port, 0, 0, speed, 0, 0, sys_name.clone(), &mut devnum) {
            if let Some(st) = USB_HOST.lock().as_mut() {
                st.next_devnum = st.next_devnum.max(devnum);
                st.root_slots.insert(port, (slot, sys_name));
            }
            crate::println!("usb: hotplug attach port {} (slot {})", port, slot);
        }
    }
}

pub fn init() {
    let Some(ctrl) = xhci::init() else { return };
    fs::dev::register_chrdev(189, "usb_device", open_usbfs);

    // Create /sys/devices/usb and /sys/bus/usb/devices (symlinks to /sys/devices/usb/* for libudev/lsusb)
    let sysfs_dirs = (|| -> KResult<(Arc<dyn Inode>, Arc<dyn Inode>)> {
        let sys = crate::sysfs::root();
        let devices = sys.lookup(b"devices")?;
        let real_usb = match devices.lookup(b"usb") {
            Ok(d) => d,
            Err(_) => devices.create(b"usb", S_IFDIR | 0o755, 0)?,
        };
        let bus = sys.lookup(b"bus")?;
        let usb = match bus.lookup(b"usb") {
            Ok(d) => d,
            Err(_) => bus.create(b"usb", S_IFDIR | 0o755, 0)?,
        };
        let bus_devs = match usb.lookup(b"devices") {
            Ok(d) => d,
            Err(_) => usb.create(b"devices", S_IFDIR | 0o755, 0)?,
        };
        Ok((real_usb, bus_devs))
    })();

    if let Ok((rdir, bdir)) = &sysfs_dirs {
        register_sysfs_device(
            rdir, bdir, "usb1", 1, 1, "5000", 0x1d6b, 0x0003, 0x09,
            "Ferrite OS", "xHCI Host Controller", make_root_hub_descriptors(),
        );
    }

    let mut next_devnum: u8 = 2;
    let mut root_slots = alloc::collections::BTreeMap::new();
    // Only scan synchronously during early boot if rootfs is on USB mass storage (`root=/dev/sd*`);
    // otherwise defer port enumeration + USB 2.0 debounce to a parallel kthread (`start_async_probe`)
    // that runs concurrently with NVIDIA GSP-RM boot (cuts ~400 ms off boot and captures late USB2 ports).
    let need_sync_scan = crate::cmdline().split(' ').any(|a| a.starts_with("root=/dev/sd"));
    if need_sync_scan {
        for port in 1..=ctrl.max_ports {
            let Some(speed) = ctrl.probe_and_reset_port(port) else { continue };
            let sys_name = format!("1-{}", port);
            if let Some(slot) = enumerate_device(&ctrl, &sysfs_dirs, port, 0, 0, speed, 0, 0, sys_name.clone(), &mut next_devnum) {
                root_slots.insert(port, (slot, sys_name));
            }
        }
    }
    *USB_HOST.lock() = Some(UsbHostState {
        ctrl,
        sysfs_dirs: sysfs_dirs.ok(),
        next_devnum,
        root_slots,
    });
}

/// Spawn USB's own dedicated `usb_worker` kernel thread to enumerate all root ports +
/// hubs after the 250 ms USB 2.0 connect-debounce window, then service hotplug events.
/// Completely isolated from `kworker` so USB never blocks NVIDIA RM/NVKMS timers!
pub fn start_async_probe() {
    let has_ctrl = USB_HOST.lock().is_some();
    if !has_ctrl { return }
    USB_WORKER_READY.store(true, core::sync::atomic::Ordering::Release);
    crate::task::kthread::spawn("usb_worker", || {
        let (ctrl, sysfs_pair) = {
            let g = USB_HOST.lock();
            let Some(st) = g.as_ref() else { return };
            (st.ctrl.clone(), st.sysfs_dirs.clone())
        };
        // Wait out remaining USB 2.0 connect-debounce window (250 ms from xHCI RUN=1)
        let started = ctrl.started_ns.load(core::sync::atomic::Ordering::Acquire);
        let target = started.saturating_add(250_000_000);
        let now = crate::time::now();
        if now < target {
            let wq = crate::task::wait::WaitQueue::new();
            let _ = crate::task::wait::wait_until(&[&wq], Some(target), || -> Option<()> { None });
        }
        // Drain any Port Status Change events buffered before usb_worker started
        let _ = ctrl.take_pending_ports();
        USB_PORT_Q.lock().clear();
        let sys_res = sysfs_pair.ok_or(ENOENT);
        for port in 1..=ctrl.max_ports {
            let already = USB_HOST.lock().as_ref().map(|st| st.root_slots.contains_key(&port)).unwrap_or(false);
            if already { continue }
            let Some(speed) = ctrl.probe_and_reset_port(port) else { continue };
            let sys_name = format!("1-{}", port);
            let mut devnum = {
                let mut g = USB_HOST.lock();
                let Some(st) = g.as_mut() else { return };
                let n = st.next_devnum;
                st.next_devnum = st.next_devnum.saturating_add(1);
                n
            };
            if let Some(slot) = enumerate_device(&ctrl, &sys_res, port, 0, 0, speed, 0, 0, sys_name.clone(), &mut devnum) {
                if let Some(st) = USB_HOST.lock().as_mut() {
                    st.next_devnum = st.next_devnum.max(devnum);
                    st.root_slots.insert(port, (slot, sys_name));
                }
            }
        }
        // Service ongoing USB hotplug events on this dedicated thread
        loop {
            let port = crate::task::wait::wait_until(&[&USB_PORT_WQ], None, || {
                USB_PORT_Q.lock().pop_front()
            });
            if let Ok(p) = port {
                handle_port_change(p);
            }
        }
    });
}
