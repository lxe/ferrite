//! Keyboard & Mouse settings for labwc (`~/.config/labwc/{rc.xml,environment}` preferred,
//! falling back to `/etc/xdg/labwc`), live `labwc --reconfigure`, and evdev device listing.

use crate::audio::write_system_file;
use std::env;
use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub const XKB_LAYOUTS: &[(&str, &str)] = &[
    ("us", "English (US)"),
    ("gb", "English (UK)"),
    ("de", "German (DE)"),
    ("fr", "French (FR)"),
    ("es", "Spanish (ES)"),
    ("it", "Italian (IT)"),
    ("pt", "Portuguese (PT)"),
    ("nl", "Dutch (NL)"),
    ("se", "Swedish (SE)"),
    ("no", "Norwegian (NO)"),
    ("pl", "Polish (PL)"),
    ("ru", "Russian (RU)"),
    ("ua", "Ukrainian (UA)"),
    ("jp", "Japanese (JP)"),
    ("kr", "Korean (KR)"),
    ("ca", "Canadian (CA)"),
];

pub const XKB_VARIANTS: &[(&str, &str)] = &[
    ("", "Default"),
    ("intl", "International (dead keys)"),
    ("altgr-intl", "International (AltGr)"),
    ("colemak", "Colemak"),
    ("dvorak", "Dvorak"),
    ("workman", "Workman"),
    ("mac", "Macintosh"),
];

pub const CAPS_OPTIONS: &[(&str, &str)] = &[
    ("", "Default (Caps Lock)"),
    ("caps:none", "Disabled (best for push-to-talk)"),
    ("compose:caps", "Compose Key"),
    ("caps:escape", "Additional Escape"),
    ("caps:swapescape", "Swap Escape & Caps Lock"),
    ("ctrl:nocaps", "Additional Control"),
    ("ctrl:swapcaps", "Swap Control & Caps Lock"),
    ("caps:backspace", "Additional Backspace"),
    ("caps:super", "Additional Super"),
];

#[derive(Clone, Debug)]
pub struct InputSettings {
    pub xkb_layout: String,
    pub xkb_variant: String,
    pub caps_option: String,
    pub swap_lalt_lwin: bool,
    pub swap_lalt_lctl: bool,
    pub repeat_rate: i32,
    pub repeat_delay: i32,
    pub numlock: bool,

    pub accel_profile: String, // "flat" | "adaptive"
    pub pointer_speed: f64,    // -1.0 ..= 1.0
    pub scroll_factor: f64,    // 0.2 ..= 5.0
    pub natural_scroll: bool,
    pub left_handed: bool,
    pub middle_emulation: bool,
    pub double_click_time: i32,
}

impl Default for InputSettings {
    fn default() -> Self {
        Self {
            xkb_layout: "us".into(),
            xkb_variant: String::new(),
            caps_option: String::new(),
            swap_lalt_lwin: false,
            swap_lalt_lctl: false,
            repeat_rate: 25,
            repeat_delay: 600,
            numlock: false,
            accel_profile: "flat".into(),
            pointer_speed: 0.0,
            scroll_factor: 1.0,
            natural_scroll: false,
            left_handed: false,
            middle_emulation: false,
            double_click_time: 500,
        }
    }
}

fn labwc_dir() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| "/home/lxe".into());
    let user_dir = PathBuf::from(&home).join(".config/labwc");
    if user_dir.join("rc.xml").is_file() {
        return user_dir;
    }
    let sys_dir = PathBuf::from("/etc/xdg/labwc");
    if sys_dir.join("rc.xml").is_file() {
        return sys_dir;
    }
    user_dir
}

fn extract_tag_in<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim())
}

fn extract_section<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)?;
    let end = xml[start..].find(&close)? + start + close.len();
    Some(&xml[start..end])
}

pub fn load_settings() -> InputSettings {
    let mut s = InputSettings::default();
    let dir = labwc_dir();

    if let Ok(env_text) = fs::read_to_string(dir.join("environment")) {
        for line in env_text.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') { continue }
            let Some((k, v)) = t.split_once('=') else { continue };
            let (key, val) = (k.trim(), v.trim());
            match key {
                "XKB_DEFAULT_LAYOUT" if !val.is_empty() => s.xkb_layout = val.to_string(),
                "XKB_DEFAULT_VARIANT" => s.xkb_variant = val.to_string(),
                "XKB_DEFAULT_OPTIONS" => {
                    for tok in val.split(',').map(str::trim).filter(|x| !x.is_empty()) {
                        if CAPS_OPTIONS.iter().any(|(code, _)| !code.is_empty() && *code == tok) {
                            s.caps_option = tok.to_string();
                        } else if tok == "altwin:swap_lalt_lwin" {
                            s.swap_lalt_lwin = true;
                        } else if tok == "ctrl:swap_lalt_lctl" {
                            s.swap_lalt_lctl = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if let Ok(rc) = fs::read_to_string(dir.join("rc.xml")) {
        if let Some(kbd) = extract_section(&rc, "keyboard") {
            if let Some(v) = extract_tag_in(kbd, "repeatRate").and_then(|x| x.parse::<i32>().ok()) {
                s.repeat_rate = v.clamp(10, 100);
            }
            if let Some(v) = extract_tag_in(kbd, "repeatDelay").and_then(|x| x.parse::<i32>().ok()) {
                s.repeat_delay = v.clamp(100, 1000);
            }
            if let Some(v) = extract_tag_in(kbd, "numlock") {
                s.numlock = matches!(v.to_ascii_lowercase().as_str(), "yes" | "true" | "1");
            }
        }
        if let Some(mouse) = extract_section(&rc, "mouse") {
            if let Some(v) = extract_tag_in(mouse, "doubleClickTime").and_then(|x| x.parse::<i32>().ok()) {
                s.double_click_time = v.clamp(150, 1200);
            }
        }
        if let Some(libin) = extract_section(&rc, "libinput") {
            if let Some(v) = extract_tag_in(libin, "accelProfile") {
                if v == "flat" || v == "adaptive" { s.accel_profile = v.to_string(); }
            }
            if let Some(v) = extract_tag_in(libin, "pointerSpeed").and_then(|x| x.parse::<f64>().ok()) {
                s.pointer_speed = v.clamp(-1.0, 1.0);
            }
            if let Some(v) = extract_tag_in(libin, "scrollFactor").and_then(|x| x.parse::<f64>().ok()) {
                s.scroll_factor = v.clamp(0.1, 5.0);
            }
            if let Some(v) = extract_tag_in(libin, "naturalScroll") {
                s.natural_scroll = matches!(v.to_ascii_lowercase().as_str(), "yes" | "true" | "1");
            }
            if let Some(v) = extract_tag_in(libin, "leftHanded") {
                s.left_handed = matches!(v.to_ascii_lowercase().as_str(), "yes" | "true" | "1");
            }
            if let Some(v) = extract_tag_in(libin, "middleEmulation") {
                s.middle_emulation = matches!(v.to_ascii_lowercase().as_str(), "yes" | "true" | "1");
            }
        }
    }
    s
}

fn strip_simple_tags(block: &str, tags: &[&str]) -> String {
    let mut out = String::with_capacity(block.len());
    for line in block.lines() {
        let t = line.trim();
        let is_managed = tags
            .iter()
            .any(|tag| t.starts_with(&format!("<{tag}>")) && t.ends_with(&format!("</{tag}>")));
        if !is_managed {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !block.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

pub fn apply_settings(s: &InputSettings) -> Result<String, String> {
    let dir = labwc_dir();
    let _ = fs::create_dir_all(&dir);
    let env_path = dir.join("environment");
    let rc_path = dir.join("rc.xml");

    // 1. Update environment
    let existing = fs::read_to_string(&env_path).unwrap_or_default();
    let mut out_env = String::new();
    for line in existing.lines() {
        let t = line.trim();
        if t.starts_with("XKB_DEFAULT_LAYOUT=")
            || t.starts_with("XKB_DEFAULT_VARIANT=")
            || t.starts_with("XKB_DEFAULT_OPTIONS=")
            || t == "# Managed by ferrite-settings"
            || t == "# Managed by ferrite-input"
        {
            continue;
        }
        out_env.push_str(line);
        out_env.push('\n');
    }
    let mut opts = Vec::new();
    if !s.caps_option.trim().is_empty() { opts.push(s.caps_option.trim()); }
    if s.swap_lalt_lwin { opts.push("altwin:swap_lalt_lwin"); }
    if s.swap_lalt_lctl { opts.push("ctrl:swap_lalt_lctl"); }
    let layout = if s.xkb_layout.trim().is_empty() { "us" } else { s.xkb_layout.trim() };
    out_env.push_str("# Managed by ferrite-settings\n");
    out_env.push_str(&format!("XKB_DEFAULT_LAYOUT={layout}\n"));
    out_env.push_str(&format!("XKB_DEFAULT_VARIANT={}\n", s.xkb_variant.trim()));
    out_env.push_str(&format!("XKB_DEFAULT_OPTIONS={}\n", opts.join(",")));

    if !write_system_file(&env_path.to_string_lossy(), &out_env) {
        return Err(format!("Cannot write {}", env_path.display()));
    }

    // 2. Update rc.xml if present
    if let Ok(rc) = fs::read_to_string(&rc_path) {
        let mut updated = rc;
        if let (Some(ks), Some(ke_rel)) = (updated.find("<keyboard>"), updated.find("</keyboard>")) {
            let ke = ke_rel + "</keyboard>".len();
            if ks < ke {
                let cleaned = strip_simple_tags(&updated[ks..ke], &["repeatRate", "repeatDelay", "numlock"]);
                let insert_block = format!(
                    "    <repeatRate>{}</repeatRate>\n    <repeatDelay>{}</repeatDelay>\n    <numlock>{}</numlock>\n",
                    s.repeat_rate.clamp(10, 100),
                    s.repeat_delay.clamp(100, 1000),
                    if s.numlock { "yes" } else { "no" },
                );
                let after = cleaned
                    .find("<default/>")
                    .and_then(|p| cleaned[p..].find('\n').map(|n| p + n + 1))
                    .or_else(|| cleaned.find('\n').map(|n| n + 1))
                    .unwrap_or("<keyboard>".len());
                let new_kbd = format!("{}{}{}", &cleaned[..after], insert_block, &cleaned[after..]);
                updated = format!("{}{}{}", &updated[..ks], new_kbd, &updated[ke..]);
            }
        }
        if let (Some(ms), Some(me_rel)) = (updated.find("<mouse>"), updated.find("</mouse>")) {
            let me = me_rel + "</mouse>".len();
            if ms < me {
                let cleaned = strip_simple_tags(&updated[ms..me], &["doubleClickTime"]);
                let insert_line = format!(
                    "    <doubleClickTime>{}</doubleClickTime>\n",
                    s.double_click_time.clamp(150, 1200)
                );
                let after = cleaned
                    .find("<default/>")
                    .and_then(|p| cleaned[p..].find('\n').map(|n| p + n + 1))
                    .or_else(|| cleaned.find('\n').map(|n| n + 1))
                    .unwrap_or("<mouse>".len());
                let new_mouse = format!("{}{}{}", &cleaned[..after], insert_line, &cleaned[after..]);
                updated = format!("{}{}{}", &updated[..ms], new_mouse, &updated[me..]);
            }
        }
        let dev_xml = format!(
            "<device category=\"default\">\n      \
             <accelProfile>{}</accelProfile>\n      \
             <pointerSpeed>{:.2}</pointerSpeed>\n      \
             <naturalScroll>{}</naturalScroll>\n      \
             <leftHanded>{}</leftHanded>\n      \
             <middleEmulation>{}</middleEmulation>\n      \
             <scrollFactor>{:.2}</scrollFactor>\n    \
             </device>",
            if s.accel_profile == "adaptive" { "adaptive" } else { "flat" },
            s.pointer_speed.clamp(-1.0, 1.0),
            if s.natural_scroll { "yes" } else { "no" },
            if s.left_handed { "yes" } else { "no" },
            if s.middle_emulation { "yes" } else { "no" },
            s.scroll_factor.clamp(0.1, 5.0),
        );
        if let Some(ls) = updated.find("<libinput>") {
            if let Some(le_off) = updated[ls..].find("</libinput>") {
                let le = ls + le_off + "</libinput>".len();
                let lib_block = &updated[ls..le];
                let new_lib = if let Some(ds) = lib_block.find("<device category=\"default\">") {
                    if let Some(de_off) = lib_block[ds..].find("</device>") {
                        let de = ds + de_off + "</device>".len();
                        format!("{}{}{}", &lib_block[..ds], dev_xml, &lib_block[de..])
                    } else {
                        format!("<libinput>\n    {dev_xml}\n  </libinput>")
                    }
                } else {
                    format!("<libinput>\n    {dev_xml}\n  </libinput>")
                };
                updated = format!("{}{}{}", &updated[..ls], new_lib, &updated[le..]);
            }
        } else if let Some(end_pos) = updated.rfind("</labwc_config>") {
            let block = format!("  <libinput>\n    {dev_xml}\n  </libinput>\n");
            updated = format!("{}{}{}", &updated[..end_pos], block, &updated[end_pos..]);
        }
        if !write_system_file(&rc_path.to_string_lossy(), &updated) {
            return Err(format!("Cannot write {}", rc_path.display()));
        }
    }

    let reconf = Command::new("labwc")
        .arg("--reconfigure")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|st| st.success())
        .unwrap_or(false);
    if reconf {
        Ok("Applied and reloaded labwc".into())
    } else {
        Ok(format!("Saved to {} (labwc not active)", dir.display()))
    }
}

const O_NONBLOCK: c_int = 0x800;
const EVIOCGNAME_256: c_ulong = 0x8100_4506;
const EVIOCGBIT_EV_8: c_ulong = 0x8008_4520;
const EVIOCGBIT_KEY_96: c_ulong = 0x8060_4521;

unsafe extern "C" {
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
}

pub fn list_input_devices() -> Vec<(String, String, &'static str)> {
    let Ok(rd) = fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    let mut entries: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("event"))
        .collect();
    entries.sort();

    let mut out = Vec::new();
    for fname in entries {
        let path = format!("/dev/input/{fname}");
        let Ok(file) = OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(&path) else {
            continue;
        };
        let fd = file.as_raw_fd();
        let mut name_buf = [0u8; 256];
        let mut ev_bits = [0u8; 8];
        let mut key_bits = [0u8; 96];
        unsafe {
            if ioctl(fd, EVIOCGNAME_256, name_buf.as_mut_ptr() as *mut c_void) < 0 {
                continue;
            }
            let _ = ioctl(fd, EVIOCGBIT_EV_8, ev_bits.as_mut_ptr() as *mut c_void);
            let _ = ioctl(fd, EVIOCGBIT_KEY_96, key_bits.as_mut_ptr() as *mut c_void);
        }
        name_buf[255] = 0;
        let name = unsafe { CStr::from_ptr(name_buf.as_ptr() as *const c_char) }
            .to_string_lossy()
            .trim()
            .to_string();
        if name.is_empty() { continue }
        let has_rel = (ev_bits[0] & (1 << 2)) != 0;
        let has_kbd = ((key_bits[30 / 8] & (1 << (30 % 8))) != 0)
            && ((key_bits[28 / 8] & (1 << (28 % 8))) != 0);
        let kind = match (has_kbd, has_rel) {
            (true, true) => "Keyboard & Mouse",
            (true, false) => "Keyboard",
            (false, true) => "Mouse",
            (false, false) => continue,
        };
        out.push((fname, name, kind));
    }
    out
}
