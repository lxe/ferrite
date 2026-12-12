//! Wayland `zwp_virtual_keyboard_v1` typer using dynamically generated XKB keymaps.
//! Works across every Wayland client (foot, Helium/Chromium, Antigravity/Electron, GTK3, etc.)
//! without requiring `/dev/uinput`.

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void};
use std::thread;
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn vkb_connect() -> *mut c_void;
    fn vkb_set_keymap(h: *mut c_void, keymap_str: *const c_char, len: usize) -> c_int;
    fn vkb_key(h: *mut c_void, time_ms: u32, key: u32, state: u32) -> c_int;
    fn vkb_modifiers(h: *mut c_void, depressed: u32, latched: u32, locked: u32, group: u32) -> c_int;
    fn vkb_roundtrip(h: *mut c_void) -> c_int;
    fn vkb_disconnect(h: *mut c_void);
}

const MAX_KEYMAP_SLOTS: usize = 200;

fn char_to_keysym_name(ch: char) -> String {
    match ch {
        ' ' => "space".into(),
        '\t' => "Tab".into(),
        '\n' | '\r' => "Return".into(),
        '!' => "exclam".into(),
        '"' => "quotedbl".into(),
        '#' => "numbersign".into(),
        '$' => "dollar".into(),
        '%' => "percent".into(),
        '&' => "ampersand".into(),
        '\'' => "apostrophe".into(),
        '(' => "parenleft".into(),
        ')' => "parenright".into(),
        '*' => "asterisk".into(),
        '+' => "plus".into(),
        ',' => "comma".into(),
        '-' => "minus".into(),
        '.' => "period".into(),
        '/' => "slash".into(),
        ':' => "colon".into(),
        ';' => "semicolon".into(),
        '<' => "less".into(),
        '=' => "equal".into(),
        '>' => "greater".into(),
        '?' => "question".into(),
        '@' => "at".into(),
        '[' => "bracketleft".into(),
        '\\' => "backslash".into(),
        ']' => "bracketright".into(),
        '^' => "asciicircum".into(),
        '_' => "underscore".into(),
        '`' => "grave".into(),
        '{' => "braceleft".into(),
        '|' => "bar".into(),
        '}' => "braceright".into(),
        '~' => "asciitilde".into(),
        '0'..='9' | 'a'..='z' | 'A'..='Z' => ch.to_string(),
        other => format!("U{:04X}", other as u32),
    }
}

fn build_xkb_keymap(chars: &[char]) -> String {
    let mut s = String::with_capacity(2048 + chars.len() * 48);
    s.push_str("xkb_keymap {\n");
    s.push_str("xkb_keycodes \"ferrite_vkb\" {\n");
    s.push_str("    minimum = 8;\n");
    s.push_str("    maximum = 255;\n");
    for (idx, _) in chars.iter().enumerate() {
        let xkb_code = idx + 9; // evdev keycode = idx + 1
        s.push_str(&format!("    <K{idx:03}> = {xkb_code};\n"));
    }
    s.push_str("};\n");
    s.push_str("xkb_types \"ferrite_vkb\" {\n");
    s.push_str("    type \"ONE_LEVEL\" {\n");
    s.push_str("        modifiers = none;\n");
    s.push_str("        level_name[Level1] = \"Any\";\n");
    s.push_str("    };\n");
    s.push_str("};\n");
    s.push_str("xkb_compatibility \"ferrite_vkb\" {\n");
    s.push_str("    interpret Any+AnyOf(all) {\n");
    s.push_str("        action = SetMods(modifiers=modMapMods,clearLocks);\n");
    s.push_str("    };\n");
    s.push_str("};\n");
    s.push_str("xkb_symbols \"ferrite_vkb\" {\n");
    s.push_str("    name[group1] = \"Ferrite Virtual Keyboard\";\n");
    for (idx, &ch) in chars.iter().enumerate() {
        let sym = char_to_keysym_name(ch);
        s.push_str(&format!("    key <K{idx:03}> {{ [ {sym} ] }};\n"));
    }
    s.push_str("};\n");
    s.push_str("};\n");
    s
}

pub struct WaylandTyper {
    handle: *mut c_void,
    started: Instant,
    burst_events: usize,
    burst_pause: Duration,
    current_map: HashMap<char, u32>,
    ordered_chars: Vec<char>,
}

impl WaylandTyper {
    pub fn connect(burst_events: usize, burst_pause_ms: f64) -> Result<Self, String> {
        let handle = unsafe { vkb_connect() };
        if handle.is_null() {
            return Err("could not bind zwp_virtual_keyboard_manager_v1 on WAYLAND_DISPLAY".into());
        }
        let mut typer = Self {
            handle,
            started: Instant::now(),
            burst_events: burst_events.max(4),
            burst_pause: Duration::from_secs_f64((burst_pause_ms / 1000.0).max(0.0)),
            current_map: HashMap::new(),
            ordered_chars: Vec::new(),
        };
        // Pre-load full printable ASCII + space/tab/enter once so normal English typing
        // never needs to swap keymaps mid-utterance!
        let mut base: Vec<char> = vec![' ', '\n', '\t'];
        for b in 0x21u8..=0x7eu8 {
            base.push(b as char);
        }
        typer.install_chars(&base)?;
        Ok(typer)
    }

    fn install_chars(&mut self, chars: &[char]) -> Result<(), String> {
        let km = build_xkb_keymap(chars);
        let rc = unsafe { vkb_set_keymap(self.handle, km.as_ptr() as *const c_char, km.len()) };
        if rc != 0 {
            return Err("zwp_virtual_keyboard_v1.keymap failed".into());
        }
        unsafe {
            vkb_modifiers(self.handle, 0, 0, 0, 0);
            vkb_roundtrip(self.handle);
        }
        self.current_map.clear();
        self.ordered_chars.clear();
        for (idx, &ch) in chars.iter().enumerate() {
            // evdev keycode = idx + 1 (since xkb keycode = evdev + 8 = idx + 9)
            self.current_map.insert(ch, (idx + 1) as u32);
            self.ordered_chars.push(ch);
        }
        // Small settle so compositor + focused app digest the new keymap before first key.
        thread::sleep(Duration::from_millis(8));
        Ok(())
    }

    fn ensure_chars(&mut self, text: &str) -> Result<(), String> {
        let mut missing = Vec::new();
        for ch in text.chars() {
            if ch == '\r' {
                continue;
            }
            if !self.current_map.contains_key(&ch) && !missing.contains(&ch) {
                missing.push(ch);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        if self.ordered_chars.len() + missing.len() <= MAX_KEYMAP_SLOTS {
            let mut next = self.ordered_chars.clone();
            next.extend(missing);
            self.install_chars(&next)
        } else {
            // Rebuild keymap with base ASCII + unique chars from this text
            let mut next = Vec::new();
            for ch in text.chars() {
                if ch != '\r' && !next.contains(&ch) && next.len() < MAX_KEYMAP_SLOTS {
                    next.push(ch);
                }
            }
            self.install_chars(&next)
        }
    }

    pub fn type_text(&mut self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        self.ensure_chars(text)?;
        unsafe { vkb_modifiers(self.handle, 0, 0, 0, 0) };
        let mut sent = 0usize;
        for ch in text.chars() {
            if ch == '\r' {
                continue;
            }
            let Some(&code) = self.current_map.get(&ch) else {
                continue;
            };
            let ts = self.started.elapsed().as_millis() as u32;
            unsafe {
                if vkb_key(self.handle, ts, code, 1) != 0 {
                    return Err("wayland virtual keyboard disconnected".into());
                }
                if vkb_key(self.handle, ts + 1, code, 0) != 0 {
                    return Err("wayland virtual keyboard disconnected".into());
                }
            }
            sent += 2;
            if sent >= self.burst_events {
                unsafe { vkb_roundtrip(self.handle) };
                if !self.burst_pause.is_zero() {
                    thread::sleep(self.burst_pause);
                }
                sent = 0;
            }
        }
        unsafe { vkb_roundtrip(self.handle) };
        Ok(())
    }
}

impl Drop for WaylandTyper {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { vkb_disconnect(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

pub fn check_available() -> bool {
    let h = unsafe { vkb_connect() };
    if h.is_null() {
        return false;
    }
    unsafe { vkb_disconnect(h) };
    true
}
