//! sysfs: device topology, attributes, and writable `uevent` files backing
//! Linux's `kobject_uevent` ABI (used by `udevd`/`eudev`/`libudev`/`libinput`/tools).
#![deny(unsafe_code)]
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use crate::errno::*;
use crate::fs::{self, File, Inode, IoBuf, IoSrc, Stat, S_IFDIR, S_IFREG, tmpfs::TmpDir};

static ROOT: crate::sync::Once<Arc<TmpDir>> = crate::sync::Once::new();

pub fn put_file(dir: &Arc<dyn Inode>, name: &[u8], data: &[u8]) {
    let _ = dir.unlink(name, false);
    if let Ok(f) = dir.create(name, S_IFREG | 0o444, 0) {
        let _ = f.write_at(0, &IoSrc::K(data), None);
    }
}

/// Live sysfs `uevent` attribute file:
/// - `read()` returns `KEY=VALUE\n` lines (matching Linux `dev_uevent` / `class_uevent`).
/// - `write("add" | "change" | "remove" [UUID [K=V ...]])` emits a real kernel
///   `NETLINK_KOBJECT_UEVENT` multicast packet (used by `udevadm trigger`).
struct SysfsUevent {
    ino: u64,
    devpath: String,
    subsystem: String,
    props: Vec<(String, String)>,
    rendered: Vec<u8>,
}

impl SysfsUevent {
    fn new(devpath: String, subsystem: String, props: Vec<(String, String)>) -> Arc<Self> {
        let mut rendered = Vec::new();
        for (k, v) in &props {
            rendered.extend_from_slice(k.as_bytes());
            rendered.push(b'=');
            rendered.extend_from_slice(v.as_bytes());
            rendered.push(b'\n');
        }
        Arc::new(Self {
            ino: fs::alloc_ino(),
            devpath,
            subsystem,
            props,
            rendered,
        })
    }

    fn emit(&self, action: &str, extra: &[(&str, &str)]) {
        let mut kvs: Vec<(&str, &str)> = Vec::with_capacity(self.props.len() + extra.len());
        for (k, v) in &self.props {
            kvs.push((k.as_str(), v.as_str()));
        }
        for &pair in extra {
            kvs.push(pair);
        }
        crate::net::netlink::emit_kobject_uevent(action, &self.devpath, &self.subsystem, &kvs);
    }
}

impl Inode for SysfsUevent {
    fn stat(&self) -> Stat {
        Stat {
            dev: 5,
            ino: self.ino,
            mode: S_IFREG | 0o644,
            nlink: 1,
            size: self.rendered.len() as u64,
            blksize: 4096,
            ..Default::default()
        }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let off = off as usize;
        if off >= self.rendered.len() {
            return Ok(0);
        }
        let n = (self.rendered.len() - off).min(buf.len());
        buf.put(0, &self.rendered[off..off + n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        let len = src.len();
        let take = len.min(1024);
        let mut raw = alloc::vec![0u8; take];
        if take > 0 {
            src.get(0, &mut raw)?;
        }
        let text = core::str::from_utf8(&raw).unwrap_or("").trim();
        let mut parts = text.split_ascii_whitespace();
        let action = match parts.next().unwrap_or("") {
            "add" => "add",
            "remove" => "remove",
            "change" => "change",
            "move" => "move",
            "online" => "online",
            "offline" => "offline",
            "bind" => "bind",
            "unbind" => "unbind",
            "" => return Ok(len),
            _ => return Err(EINVAL),
        };
        let mut extra_owned: Vec<(String, String)> = Vec::new();
        if let Some(uuid) = parts.next() {
            extra_owned.push(("SYNTH_UUID".to_string(), uuid.to_string()));
            for tok in parts {
                if let Some((k, v)) = tok.split_once('=') {
                    extra_owned.push((format!("SYNTH_ARG_{k}"), v.to_string()));
                }
            }
        }
        let extra_refs: Vec<(&str, &str)> = extra_owned.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.emit(action, &extra_refs);
        Ok(len)
    }
    fn truncate(&self, _size: u64) -> KResult<()> { Ok(()) }
    fn fs_magic(&self) -> u64 { 0x6265_6572 } // SYSFS_MAGIC
    fn as_any(&self) -> &dyn Any { self }
}

/// Install a writable `uevent` file in `dir` and emit an initial `ACTION=add`
/// kernel uevent so running udev daemons see newly attached devices immediately.
pub fn put_uevent(dir: &Arc<dyn Inode>, devpath: &str, subsystem: &str, props: &[(&str, &str)]) {
    let owned: Vec<(String, String)> = props.iter().map(|&(k, v)| (k.to_string(), v.to_string())).collect();
    let node = SysfsUevent::new(devpath.to_string(), subsystem.to_string(), owned);
    if let Some(td) = dir.as_any().downcast_ref::<TmpDir>() {
        td.insert(b"uevent", node.clone());
    } else {
        put_file(dir, b"uevent", &node.rendered);
    }
    node.emit("add", &[]);
}

pub fn init() {
    let r = TmpDir::new_root_fs(0o755, 5, 0x6265_6572); // SYSFS_MAGIC
    for d in ["devices", "bus", "class", "kernel", "module", "fs", "firmware", "block", "dev"] {
        let _ = r.create(d.as_bytes(), S_IFDIR | 0o755, 0);
    }
    // Expose online CPUs under /sys/devices/system/cpu/{online,possible,present,cpuN}
    if let Ok(devices) = r.lookup(b"devices") {
        if let Ok(system) = devices.create(b"system", S_IFDIR | 0o755, 0) {
            if let Ok(cpu_dir) = system.create(b"cpu", S_IFDIR | 0o755, 0) {
                let n = crate::arch::smp::online_cpus().max(1);
                let range = if n == 1 {
                    format!("0\n")
                } else {
                    format!("0-{}\n", n - 1)
                };
                put_file(&cpu_dir, b"online", range.as_bytes());
                put_file(&cpu_dir, b"possible", range.as_bytes());
                put_file(&cpu_dir, b"present", range.as_bytes());
                for i in 0..n {
                    let cname = format!("cpu{}", i);
                    if let Ok(cd) = cpu_dir.create(cname.as_bytes(), S_IFDIR | 0o755, 0) {
                        put_file(&cd, b"online", b"1\n");
                    }
                }
            }
        }
    }
    ROOT.set(r);
}

pub fn root() -> Arc<dyn Inode> { ROOT.get().clone() }

/// The directory at `path` under /sys (components split on '/'), created as needed.
pub fn mkdirs(path: &str) -> Arc<dyn Inode> {
    let mut d = root();
    for c in path.split('/').filter(|c| !c.is_empty()) {
        let next = d
            .lookup(c.as_bytes())
            .or_else(|_| d.create(c.as_bytes(), S_IFDIR | 0o755, 0))
            .or_else(|_| d.lookup(c.as_bytes()));
        match next {
            Ok(dir) => d = dir,
            Err(_) => break,
        }
    }
    d
}
