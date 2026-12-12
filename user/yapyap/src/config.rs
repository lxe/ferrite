//! `~/.config/yapyap/config.toml` parser & serializer, compatible with `lxe/yapyap`.

use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub server_url: String,
    pub server_token: String,
    pub server_language: String,
    pub server_prompt: String,
    pub server_timeout_secs: u64,
    pub hotkey_chord: Vec<String>,
    pub capture_target: String,
    pub output_mode: String, // "type" | "stdout"
    pub output_clipboard: bool,
    pub output_burst_events: usize,
    pub output_burst_pause_ms: f64,
    pub ducking_enabled: bool,
    pub ducking_volume: f64,
    pub autostart: bool,
    pub local_server_enabled: bool,
    pub local_server_port: u16,
    pub local_model: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: "http://127.0.0.1:8122".into(),
            server_token: String::new(),
            server_language: String::new(),
            server_prompt: String::new(),
            server_timeout_secs: 60,
            hotkey_chord: vec!["KEY_LEFTCTRL".into(), "KEY_LEFTALT".into()],
            capture_target: String::new(),
            output_mode: "type".into(),
            output_clipboard: false,
            output_burst_events: 16,
            output_burst_pause_ms: 1.0,
            ducking_enabled: true,
            ducking_volume: 0.5,
            autostart: true,
            local_server_enabled: false,
            local_server_port: 8122,
            local_model: "large-v3-turbo-q8_0".into(),
        }
    }
}

pub fn config_path() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("yapyap").join("config.toml");
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/home/lxe".into());
    PathBuf::from(home).join(".config").join("yapyap").join("config.toml")
}

pub fn runtime_dir() -> PathBuf {
    if let Ok(d) = env::var("XDG_RUNTIME_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    PathBuf::from("/tmp")
}

pub fn state_path() -> PathBuf {
    let uid = unsafe { libc_getuid() };
    runtime_dir().join(format!("yapyap-state-{uid}.json"))
}

pub fn pid_path() -> PathBuf {
    runtime_dir().join("ferrite-yapyap.pid")
}

unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

fn strip_inline_comment(s: &str) -> &str {
    let mut in_sq = false;
    let mut in_dq = false;
    let mut esc = false;
    for (i, ch) in s.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match ch {
            '\\' if in_dq => esc = true,
            '"' if !in_sq => in_dq = !in_dq,
            '\'' if !in_dq => in_sq = !in_sq,
            '#' if !in_sq && !in_dq => return s[..i].trim(),
            _ => {}
        }
    }
    s.trim()
}

fn unquote(val: &str) -> String {
    let v = val.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].to_string();
    }
    v.to_string()
}

fn parse_string_array(val: &str) -> Vec<String> {
    let v = val.trim();
    let inner = v.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(v);
    let mut out = Vec::new();
    for part in inner.split(',') {
        let item = unquote(part);
        if !item.is_empty() {
            out.push(item);
        }
    }
    out
}

pub fn load_config() -> Config {
    let path = config_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return Config::default();
    };
    parse_config(&raw)
}

pub fn parse_config(raw: &str) -> Config {
    let mut cfg = Config::default();
    let mut section = String::new();

    for line in raw.lines() {
        let cleaned = strip_inline_comment(line);
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.starts_with('[') && cleaned.ends_with(']') {
            section = cleaned[1..cleaned.len() - 1].trim().to_string();
            continue;
        }
        let Some((k, v)) = cleaned.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match (section.as_str(), key) {
            ("server", "url") => {
                let u = unquote(val);
                if !u.is_empty() {
                    cfg.server_url = u.trim_end_matches('/').to_string();
                }
            }
            ("server", "token") => cfg.server_token = unquote(val),
            ("server", "language") => cfg.server_language = unquote(val),
            ("server", "prompt") => cfg.server_prompt = unquote(val),
            ("server", "timeout") => {
                if let Ok(n) = val.parse::<f64>() {
                    cfg.server_timeout_secs = n.clamp(5.0, 300.0) as u64;
                }
            }
            ("hotkey", "chord") => {
                let arr = parse_string_array(val);
                if !arr.is_empty() {
                    cfg.hotkey_chord = arr;
                }
            }
            ("capture", "target") => cfg.capture_target = unquote(val),
            ("output", "mode") => {
                let m = unquote(val);
                if matches!(m.as_str(), "type" | "stdout" | "paste") {
                    cfg.output_mode = m;
                }
            }
            ("output", "clipboard") => cfg.output_clipboard = val == "true",
            ("output", "burst_events") => {
                if let Ok(n) = val.parse::<usize>() {
                    cfg.output_burst_events = n.max(4);
                }
            }
            ("output", "burst_pause_ms") => {
                if let Ok(n) = val.parse::<f64>() {
                    cfg.output_burst_pause_ms = n.clamp(0.0, 50.0);
                }
            }
            ("ducking", "enabled") => cfg.ducking_enabled = val == "true",
            ("ducking", "volume") => {
                if let Ok(n) = val.parse::<f64>() {
                    cfg.ducking_volume = n.clamp(0.0, 1.0);
                }
            }
            ("ferrite", "autostart") => cfg.autostart = val == "true",
            ("ferrite", "local_server") => cfg.local_server_enabled = val == "true",
            ("ferrite", "local_port") => {
                if let Ok(n) = val.parse::<u16>() {
                    if n >= 1024 {
                        cfg.local_server_port = n;
                    }
                }
            }
            ("ferrite", "local_model") => {
                let m = unquote(val);
                if !m.is_empty() {
                    cfg.local_model = m;
                }
            }
            _ => {}
        }
    }
    cfg
}

fn toml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn save_config(cfg: &Config) -> std::io::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let chord_items: Vec<String> = cfg.hotkey_chord.iter().map(|k| toml_escape(k)).collect();
    let content = format!(
        "# Yap Yap client settings (Ferrite OS & lxe/yapyap compatible)\n\
         \n\
         [server]\n\
         url = {}\n\
         token = {}\n\
         language = {}\n\
         prompt = {}\n\
         timeout = {}\n\
         \n\
         [hotkey]\n\
         chord = [{}]\n\
         \n\
         [capture]\n\
         target = {}\n\
         \n\
         [output]\n\
         mode = {}\n\
         clipboard = {}\n\
         burst_events = {}\n\
         burst_pause_ms = {:.2}\n\
         \n\
         [ducking]\n\
         enabled = {}\n\
         volume = {:.2}\n\
         \n\
         [ferrite]\n\
         autostart = {}\n\
         local_server = {}\n\
         local_port = {}\n\
         local_model = {}\n",
        toml_escape(cfg.server_url.trim_end_matches('/')),
        toml_escape(&cfg.server_token),
        toml_escape(&cfg.server_language),
        toml_escape(&cfg.server_prompt),
        cfg.server_timeout_secs,
        chord_items.join(", "),
        toml_escape(&cfg.capture_target),
        toml_escape(&cfg.output_mode),
        cfg.output_clipboard,
        cfg.output_burst_events,
        cfg.output_burst_pause_ms,
        cfg.ducking_enabled,
        cfg.ducking_volume,
        cfg.autostart,
        cfg.local_server_enabled,
        cfg.local_server_port,
        toml_escape(&cfg.local_model),
    );
    fs::write(&path, content)
}

pub fn write_status(active: bool, recording: bool, transcribing: bool, last_text: &str, last_error: &str) {
    let path = state_path();
    let tmp = path.with_extension("json.tmp");
    let esc = |s: &str| {
        let mut out = String::with_capacity(s.len());
        for c in s.chars().take(240) {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => {}
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {}
                c => out.push(c),
            }
        }
        out
    };
    let json = format!(
        "{{\"active\":{},\"recording\":{},\"transcribing\":{},\"last_text\":\"{}\",\"last_error\":\"{}\"}}\n",
        active,
        recording,
        transcribing,
        esc(last_text),
        esc(last_error),
    );
    if fs::write(&tmp, json).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}
