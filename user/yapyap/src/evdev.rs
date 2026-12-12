//! Pure-Rust Linux evdev keyboard chord listener (no external crates).

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char, c_int, c_short, c_ulong, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::time::{Duration, Instant};

const O_NONBLOCK: c_int = 0x800;
const EV_KEY: u16 = 0x01;
const POLLIN: c_short = 0x0001;
const POLLERR: c_short = 0x0008;
const POLLHUP: c_short = 0x0010;

// Linux ioctl numbers for evdev on x86_64:
// EVIOCGNAME(256) = _IOC(_IOC_READ, 'E', 0x06, 256) = 0x8100_4506
// EVIOCGBIT(EV_KEY=1, 96) = _IOC(_IOC_READ, 'E', 0x21, 96) = 0x8060_4521
const EVIOCGNAME_256: c_ulong = 0x8100_4506;
const EVIOCGBIT_KEY_96: c_ulong = 0x8060_4521;

#[repr(C)]
#[derive(Clone, Copy)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    tv_sec: i64,
    tv_usec: i64,
    type_: u16,
    code: u16,
    value: i32,
}

unsafe extern "C" {
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
}

pub fn key_name_to_code(name: &str) -> Option<u16> {
    let n = name.trim().to_ascii_uppercase();
    let k = n.strip_prefix("KEY_").unwrap_or(&n);
    Some(match k {
        "ESC" | "ESCAPE" => 1,
        "1" => 2, "2" => 3, "3" => 4, "4" => 5, "5" => 6,
        "6" => 7, "7" => 8, "8" => 9, "9" => 10, "0" => 11,
        "MINUS" => 12, "EQUAL" => 13, "BACKSPACE" => 14, "TAB" => 15,
        "Q" => 16, "W" => 17, "E" => 18, "R" => 19, "T" => 20,
        "Y" => 21, "U" => 22, "I" => 23, "O" => 24, "P" => 25,
        "LEFTBRACE" => 26, "RIGHTBRACE" => 27, "ENTER" => 28,
        "LEFTCTRL" => 29,
        "A" => 30, "S" => 31, "D" => 32, "F" => 33, "G" => 34,
        "H" => 35, "J" => 36, "K" => 37, "L" => 38,
        "SEMICOLON" => 39, "APOSTROPHE" => 40, "GRAVE" => 41,
        "LEFTSHIFT" => 42, "BACKSLASH" => 43,
        "Z" => 44, "X" => 45, "C" => 46, "V" => 47, "B" => 48, "N" => 49, "M" => 50,
        "COMMA" => 51, "DOT" => 52, "SLASH" => 53,
        "RIGHTSHIFT" => 54, "KPASTERISK" => 55, "LEFTALT" => 56, "SPACE" => 57,
        "CAPSLOCK" => 58,
        "F1" => 59, "F2" => 60, "F3" => 61, "F4" => 62, "F5" => 63,
        "F6" => 64, "F7" => 65, "F8" => 66, "F9" => 67, "F10" => 68,
        "NUMLOCK" => 69, "SCROLLLOCK" => 70,
        "F11" => 87, "F12" => 88,
        "RIGHTCTRL" => 97, "RIGHTALT" => 100,
        "HOME" => 102, "UP" => 103, "PAGEUP" => 104,
        "LEFT" => 105, "RIGHT" => 106, "END" => 107, "DOWN" => 108, "PAGEDOWN" => 109,
        "INSERT" => 110, "DELETE" => 111,
        "PAUSE" => 119,
        "LEFTMETA" => 125, "RIGHTMETA" => 126, "COMPOSE" => 127, "MENU" => 139,
        "F13" => 183, "F14" => 184, "F15" => 185, "F16" => 186,
        "F17" => 187, "F18" => 188, "F19" => 189, "F20" => 190,
        "F21" => 191, "F22" => 192, "F23" => 193, "F24" => 194,
        other => other.parse::<u16>().ok()?,
    })
}

pub fn device_name(fd: RawFd) -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { ioctl(fd, EVIOCGNAME_256, buf.as_mut_ptr() as *mut c_void) };
    if rc < 0 {
        return String::new();
    }
    buf[255] = 0;
    unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) }
        .to_string_lossy()
        .trim()
        .to_string()
}

pub fn device_has_keys(fd: RawFd, needed: &HashSet<u16>) -> bool {
    let mut bits = [0u8; 96];
    let rc = unsafe { ioctl(fd, EVIOCGBIT_KEY_96, bits.as_mut_ptr() as *mut c_void) };
    if rc < 0 {
        return false;
    }
    needed.iter().all(|&code| {
        let byte = (code as usize) / 8;
        let bit = (code as usize) % 8;
        byte < bits.len() && (bits[byte] & (1 << bit)) != 0
    })
}

pub fn list_matching_keyboards(chord: &[String]) -> Vec<(String, String)> {
    let needed: HashSet<u16> = chord.iter().filter_map(|s| key_name_to_code(s)).collect();
    if needed.is_empty() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.starts_with("event") {
            continue;
        }
        let path = format!("/dev/input/{fname}");
        let Ok(file) = OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(&path) else {
            continue;
        };
        let fd = file.as_raw_fd();
        if device_has_keys(fd, &needed) {
            let name = device_name(fd);
            if !name.contains("yapyap") && !name.contains("virtual") {
                out.push((path, name));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

struct OpenDev {
    path: String,
    name: String,
    file: File,
}

pub struct ChordListener {
    chord: HashSet<u16>,
    held: HashSet<u16>,
    active: bool,
    devices: HashMap<RawFd, OpenDev>,
    paths: HashSet<String>,
}

impl ChordListener {
    pub fn new(chord_names: &[String]) -> Result<Self, String> {
        let mut chord = HashSet::new();
        for name in chord_names {
            let code = key_name_to_code(name)
                .ok_or_else(|| format!("unknown evdev key name: {name}"))?;
            chord.insert(code);
        }
        if chord.is_empty() {
            return Err("hotkey chord cannot be empty".into());
        }
        Ok(Self {
            chord,
            held: HashSet::new(),
            active: false,
            devices: HashMap::new(),
            paths: HashSet::new(),
        })
    }

    fn scan(&mut self) {
        let Ok(rd) = fs::read_dir("/dev/input") else {
            return;
        };
        for entry in rd.flatten() {
            let fname = entry.file_name().to_string_lossy().to_string();
            if !fname.starts_with("event") {
                continue;
            }
            let path = format!("/dev/input/{fname}");
            if self.paths.contains(&path) {
                continue;
            }
            let Ok(mut file) = OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(&path) else {
                continue;
            };
            let fd = file.as_raw_fd();
            let name = device_name(fd);
            if name.contains("yapyap") || name.contains("virtual") || !device_has_keys(fd, &self.chord) {
                continue;
            }
            // Drain any stale queued events before watching.
            let mut drain = [0u8; 512];
            while file.read(&mut drain).is_ok_and(|n| n > 0) {}
            eprintln!("[ferrite-yapyap] watching {name} ({path})");
            self.paths.insert(path.clone());
            self.devices.insert(fd, OpenDev { path, name, file });
        }
    }

    pub fn run<FP, FR, FS>(
        &mut self,
        mut should_stop: FS,
        mut on_press: FP,
        mut on_release: FR,
    ) where
        FS: FnMut() -> bool,
        FP: FnMut(),
        FR: FnMut(),
    {
        self.scan();
        if self.devices.is_empty() {
            eprintln!("[ferrite-yapyap] warning: no readable keyboard with chord keys yet (is user in 'input' group?)");
        }
        let mut next_scan = Instant::now() + Duration::from_secs(2);
        let ev_size = std::mem::size_of::<InputEvent>();
        let mut buf = vec![0u8; ev_size * 32];

        while !should_stop() {
            let mut pfds: Vec<PollFd> = self
                .devices
                .keys()
                .map(|&fd| PollFd { fd, events: POLLIN, revents: 0 })
                .collect();

            if pfds.is_empty() {
                std::thread::sleep(Duration::from_millis(250));
            } else {
                let rc = unsafe { poll(pfds.as_mut_ptr(), pfds.len() as c_ulong, 200) };
                if rc > 0 {
                    let mut dead = Vec::new();
                    for pfd in &pfds {
                        if (pfd.revents & (POLLERR | POLLHUP)) != 0 {
                            dead.push(pfd.fd);
                            continue;
                        }
                        if (pfd.revents & POLLIN) == 0 {
                            continue;
                        }
                        let mut events = Vec::new();
                        if let Some(dev) = self.devices.get_mut(&pfd.fd) {
                            loop {
                                match dev.file.read(&mut buf) {
                                    Ok(0) => {
                                        dead.push(pfd.fd);
                                        break;
                                    }
                                    Ok(n) => {
                                        let count = n / ev_size;
                                        for i in 0..count {
                                            let ev = unsafe {
                                                std::ptr::read_unaligned(
                                                    buf.as_ptr().add(i * ev_size) as *const InputEvent,
                                                )
                                            };
                                            if ev.type_ == EV_KEY && (ev.value == 0 || ev.value == 1) {
                                                events.push((ev.code, ev.value == 1));
                                            }
                                        }
                                    }
                                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                    Err(_) => {
                                        dead.push(pfd.fd);
                                        break;
                                    }
                                }
                            }
                        }
                        for (code, pressed) in events {
                            if !self.chord.contains(&code) {
                                continue;
                            }
                            if pressed {
                                self.held.insert(code);
                            } else {
                                self.held.remove(&code);
                            }
                            if !self.active && self.held == self.chord {
                                self.active = true;
                                on_press();
                            } else if self.active && self.held != self.chord {
                                self.active = false;
                                on_release();
                            }
                        }
                    }
                    for fd in dead {
                        if let Some(dev) = self.devices.remove(&fd) {
                            eprintln!("[ferrite-yapyap] keyboard {} detached", dev.name);
                            self.paths.remove(&dev.path);
                        }
                    }
                }
            }

            if Instant::now() >= next_scan {
                self.scan();
                next_scan = Instant::now() + Duration::from_secs(2);
            }
        }
    }
}
