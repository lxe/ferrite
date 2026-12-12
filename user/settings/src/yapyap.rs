//! YapYap configuration (`~/.config/yapyap/config.toml`), live daemon control,
//! server health check (Bearer token via stdin, never argv), and local whisperd detection.

use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const WHISPERD_RELEASE_TAG: &str = "v0.1.4";
pub const WHISPERD_RELEASE_BASE: &str =
    "https://github.com/lxe/whisperd/releases/download/v0.1.4";
pub const WHISPERCPP_HF_BASE: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";

#[derive(Clone, Copy)]
pub struct WhisperModelInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub filename: &'static str,
    pub size_bytes: u64,
    pub size_label: &'static str,
}

pub const WHISPER_MODELS: &[WhisperModelInfo] = &[
    WhisperModelInfo {
        id: "large-v3-turbo",
        label: "Large v3 Turbo (FP16 · 1.6 GB)",
        filename: "ggml-large-v3-turbo.bin",
        size_bytes: 1_620_000_000,
        size_label: "1.6 GB",
    },
    WhisperModelInfo {
        id: "large-v3-turbo-q8_0",
        label: "Large v3 Turbo (Q8 · 874 MB)",
        filename: "ggml-large-v3-turbo-q8_0.bin",
        size_bytes: 874_000_000,
        size_label: "874 MB",
    },
    WhisperModelInfo {
        id: "large-v3-turbo-q5_0",
        label: "Large v3 Turbo (Q5 · 574 MB)",
        filename: "ggml-large-v3-turbo-q5_0.bin",
        size_bytes: 574_000_000,
        size_label: "574 MB",
    },
    WhisperModelInfo {
        id: "small-q8_0",
        label: "Small (Q8 · 264 MB · CPU)",
        filename: "ggml-small-q8_0.bin",
        size_bytes: 264_000_000,
        size_label: "264 MB",
    },
    WhisperModelInfo {
        id: "base-q8_0",
        label: "Base (Q8 · 82 MB · Lightweight)",
        filename: "ggml-base-q8_0.bin",
        size_bytes: 82_000_000,
        size_label: "82 MB",
    },
];

#[derive(Clone, Debug, Default)]
pub struct DownloadProgress {
    pub active: bool,
    pub fraction: f64,
    pub message: String,
    pub done: Option<Result<String, String>>,
}

#[derive(Clone, Debug)]
pub struct YapYapConfig {
    pub server_url: String,
    pub server_token: String,
    pub server_language: String,
    pub server_prompt: String,
    pub server_timeout_secs: u64,
    pub hotkey_chord: Vec<String>,
    pub capture_target: String,
    pub output_mode: String,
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

impl Default for YapYapConfig {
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

unsafe extern "C" {
    fn getuid() -> u32;
    fn kill(pid: i32, sig: i32) -> i32;
}

fn read_live_pid(path: &PathBuf) -> Option<i32> {
    let raw = fs::read_to_string(path).ok()?;
    let pid: i32 = raw.trim().parse().ok()?;
    if pid > 1 && unsafe { kill(pid, 0) } == 0 { Some(pid) } else { None }
}

pub fn daemon_pid() -> Option<i32> {
    read_live_pid(&runtime_dir().join("ferrite-yapyap.pid"))
}

pub fn local_server_pid() -> Option<i32> {
    read_live_pid(&runtime_dir().join("ferrite-whisperd.pid"))
}

pub fn dictation_data_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("ferrite").join("dictation");
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/home/lxe".into());
    PathBuf::from(home).join(".local/share/ferrite/dictation")
}

pub fn has_nvidia_gpu() -> bool {
    PathBuf::from("/dev/nvidia0").exists() || PathBuf::from("/dev/nvidiactl").exists()
}

pub fn find_whisperd_bin() -> Option<(PathBuf, &'static str)> {
    let base = dictation_data_dir();
    let home = env::var("HOME").unwrap_or_else(|_| "/home/lxe".into());
    let candidates: [(PathBuf, &str); 5] = [
        (base.join("runtime/linux-x64-cuda/whisperd"), "CUDA"),
        (base.join("runtime/linux-x64-cpu/whisperd"), "CPU"),
        (PathBuf::from(&home).join(".local/bin/whisperd"), if has_nvidia_gpu() { "CUDA" } else { "CPU" }),
        (PathBuf::from("/usr/local/bin/whisperd"), if has_nvidia_gpu() { "CUDA" } else { "CPU" }),
        (PathBuf::from("/usr/bin/whisperd"), if has_nvidia_gpu() { "CUDA" } else { "CPU" }),
    ];
    candidates.into_iter().find(|(p, _)| p.is_file())
}

pub fn find_model_info(id: &str) -> &'static WhisperModelInfo {
    WHISPER_MODELS
        .iter()
        .find(|m| m.id == id)
        .unwrap_or(&WHISPER_MODELS[1])
}

pub fn model_path(id: &str) -> PathBuf {
    dictation_data_dir().join("models").join(find_model_info(id).filename)
}

pub fn is_model_installed(id: &str) -> bool {
    fs::metadata(model_path(id)).is_ok_and(|m| m.len() > 10_000_000)
}

pub fn local_status(model_id: &str) -> (bool, String) {
    let rt = find_whisperd_bin();
    let model_ok = is_model_installed(model_id);
    let info = find_model_info(model_id);
    match (rt, model_ok) {
        (Some((_, backend)), true) => (
            true,
            format!("Ready · {backend} whisperd & {} installed", info.id),
        ),
        (Some((_, backend)), false) => (
            false,
            format!("{backend} whisperd ready · model not downloaded ({})", info.size_label),
        ),
        (None, true) => (
            false,
            format!("Model installed · whisperd runtime not downloaded ({})", if has_nvidia_gpu() { "CUDA" } else { "CPU" }),
        ),
        (None, false) => (
            false,
            format!(
                "Downloads {} whisperd ({}) + model ({})",
                if has_nvidia_gpu() { "CUDA" } else { "CPU" },
                WHISPERD_RELEASE_TAG,
                info.size_label
            ),
        ),
    }
}

fn format_mb(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1_000_000_000.0)
    } else {
        format!("{:.0} MB", bytes as f64 / 1_000_000.0)
    }
}

fn curl_download_with_progress(
    url: &str,
    dest: &PathBuf,
    expected_bytes: u64,
    label: &str,
    prog: &Arc<Mutex<DownloadProgress>>,
    base_frac: f64,
    span_frac: f64,
) -> Result<(), String> {
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))?;
    }
    let part = dest.with_extension("part");
    let _ = fs::remove_file(&part);
    let mut child = Command::new("curl")
        .args(["-fSL", "--retry", "2", "--connect-timeout", "15", "-o"])
        .arg(&part)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl failed to start: {e}"))?;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    fs::rename(&part, dest).map_err(|e| format!("rename failed: {e}"))?;
                    return Ok(());
                }
                let _ = fs::remove_file(&part);
                let mut err = String::new();
                if let Some(mut se) = child.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut se, &mut err);
                }
                let brief = err.lines().last().unwrap_or("Download failed").trim();
                return Err(brief.to_string());
            }
            Ok(None) => {
                let got = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
                let pct = if expected_bytes > 0 {
                    (got as f64 / expected_bytes as f64).clamp(0.0, 0.99)
                } else {
                    0.5
                };
                if let Ok(mut g) = prog.lock() {
                    g.fraction = (base_frac + span_frac * pct).clamp(0.0, 0.99);
                    g.message = format!(
                        "{label} · {} / {} ({:.0}%)",
                        format_mb(got),
                        format_mb(expected_bytes),
                        pct * 100.0
                    );
                }
                std::thread::sleep(Duration::from_millis(220));
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                return Err(format!("wait failed: {e}"));
            }
        }
    }
}

pub fn download_local_assets(model_id: &str, prog: Arc<Mutex<DownloadProgress>>) {
    let base = dictation_data_dir();
    let info = find_model_info(model_id);
    let need_rt = find_whisperd_bin().is_none();
    let need_model = !is_model_installed(model_id);

    if need_rt {
        let backends: &[&str] = if has_nvidia_gpu() { &["cuda", "cpu"] } else { &["cpu"] };
        let mut installed = false;
        let mut last_err = String::from("Could not download whisperd runtime");
        for &backend in backends {
            let url = format!("{WHISPERD_RELEASE_BASE}/whisperd-linux-x64-{backend}.tar.gz");
            let tgz = base.join(format!("whisperd-linux-x64-{backend}.tar.gz"));
            let est = if backend == "cuda" { 95_000_000 } else { 15_000_000 };
            if let Ok(mut g) = prog.lock() {
                g.message = format!("Downloading whisperd ({})…", backend.to_uppercase());
            }
            let rt_span = if need_model { 0.25 } else { 0.95 };
            match curl_download_with_progress(
                &url,
                &tgz,
                est,
                &format!("Downloading whisperd ({})", backend.to_uppercase()),
                &prog,
                0.0,
                rt_span,
            ) {
                Ok(()) => {
                    let rt_dir = base.join(format!("runtime/linux-x64-{backend}"));
                    let _ = fs::create_dir_all(&rt_dir);
                    if let Ok(mut g) = prog.lock() {
                        g.message = format!("Extracting whisperd ({})…", backend.to_uppercase());
                    }
                    let status = Command::new("tar")
                        .args(["-xzf"])
                        .arg(&tgz)
                        .arg("-C")
                        .arg(&rt_dir)
                        .status();
                    let _ = fs::remove_file(&tgz);
                    if status.is_ok_and(|s| s.success()) {
                        let bin = rt_dir.join("whisperd");
                        if bin.is_file() {
                            let _ = fs::set_permissions(&bin, fs::Permissions::from_mode(0o755));
                            installed = true;
                            break;
                        }
                    }
                    last_err = format!("Failed to extract whisperd ({backend})");
                }
                Err(e) => last_err = e,
            }
        }
        if !installed {
            if let Ok(mut g) = prog.lock() {
                g.active = false;
                g.done = Some(Err(last_err));
            }
            return;
        }
    }

    if need_model {
        let dest = model_path(model_id);
        let url = format!("{WHISPERCPP_HF_BASE}/{}", info.filename);
        let base_f = if need_rt { 0.25 } else { 0.0 };
        let span_f = 1.0 - base_f;
        if let Err(e) = curl_download_with_progress(
            &url,
            &dest,
            info.size_bytes,
            &format!("Downloading {}", info.id),
            &prog,
            base_f,
            span_f,
        ) {
            if let Ok(mut g) = prog.lock() {
                g.active = false;
                g.done = Some(Err(e));
            }
            return;
        }
    }

    if let Ok(mut g) = prog.lock() {
        g.active = false;
        g.fraction = 1.0;
        g.message = format!("Ready · {} installed", info.id);
        g.done = Some(Ok(format!("Installed local Whisper ({})", info.id)));
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct DaemonLiveState {
    pub running: bool,
    pub pid: Option<i32>,
    pub recording: bool,
    pub transcribing: bool,
    pub last_text: String,
    pub last_error: String,
    pub local_server_running: bool,
}

fn json_str(json: &str, key: &str) -> String {
    let needle = format!("\"{key}\":\"");
    let Some(start) = json.find(&needle).map(|i| i + needle.len()) else {
        return String::new();
    };
    let mut out = String::new();
    let mut chars = json[start..].chars();
    while let Some(c) = chars.next() {
        if c == '"' { break }
        if c == '\\' {
            if let Some(esc) = chars.next() {
                match esc {
                    'n' => out.push(' '),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => out.push(other),
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn read_live_state() -> DaemonLiveState {
    let pid = daemon_pid();
    let lspid = local_server_pid();
    let uid = unsafe { getuid() };
    let st_path = runtime_dir().join(format!("yapyap-state-{uid}.json"));
    let raw = fs::read_to_string(&st_path).unwrap_or_default();
    DaemonLiveState {
        running: pid.is_some(),
        pid,
        recording: pid.is_some() && raw.contains("\"recording\":true"),
        transcribing: pid.is_some() && raw.contains("\"transcribing\":true"),
        last_text: json_str(&raw, "last_text"),
        last_error: json_str(&raw, "last_error"),
        local_server_running: lspid.is_some(),
    }
}

fn strip_comment(s: &str) -> &str {
    let (mut in_dq, mut in_sq, mut esc) = (false, false, false);
    for (i, ch) in s.char_indices() {
        if esc { esc = false; continue; }
        match ch {
            '\\' if in_dq => esc = true,
            '"' if !in_sq => in_dq = !in_dq,
            '\'' if !in_dq => in_sq = !in_sq,
            '#' if !in_dq && !in_sq => return s[..i].trim(),
            _ => {}
        }
    }
    s.trim()
}

fn unquote(val: &str) -> String {
    let v = val.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        return v[1..v.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
            .replace("\\n", "\n");
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].to_string();
    }
    v.to_string()
}

pub fn load_config() -> YapYapConfig {
    let mut cfg = YapYapConfig::default();
    let Ok(raw) = fs::read_to_string(config_path()) else {
        return cfg;
    };
    let mut section = String::new();
    for line in raw.lines() {
        let cleaned = strip_comment(line);
        if cleaned.is_empty() { continue }
        if cleaned.starts_with('[') && cleaned.ends_with(']') {
            section = cleaned[1..cleaned.len() - 1].trim().to_string();
            continue;
        }
        let Some((k, v)) = cleaned.split_once('=') else { continue };
        let (key, val) = (k.trim(), v.trim());
        match (section.as_str(), key) {
            ("server", "url") => {
                let u = unquote(val);
                if !u.is_empty() { cfg.server_url = u.trim_end_matches('/').to_string(); }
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
                let inner = val.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(val);
                let arr: Vec<String> = inner.split(',').map(unquote).filter(|s| !s.is_empty()).collect();
                if !arr.is_empty() { cfg.hotkey_chord = arr; }
            }
            ("capture", "target") => cfg.capture_target = unquote(val),
            ("output", "mode") => {
                let m = unquote(val);
                if matches!(m.as_str(), "type" | "stdout") { cfg.output_mode = m; }
            }
            ("output", "clipboard") => cfg.output_clipboard = val == "true",
            ("output", "burst_events") => {
                if let Ok(n) = val.parse::<usize>() { cfg.output_burst_events = n.max(4); }
            }
            ("output", "burst_pause_ms") => {
                if let Ok(n) = val.parse::<f64>() { cfg.output_burst_pause_ms = n.clamp(0.0, 50.0); }
            }
            ("ducking", "enabled") => cfg.ducking_enabled = val == "true",
            ("ducking", "volume") => {
                if let Ok(n) = val.parse::<f64>() { cfg.ducking_volume = n.clamp(0.0, 1.0); }
            }
            ("ferrite", "autostart") => cfg.autostart = val == "true",
            ("ferrite", "local_server") => cfg.local_server_enabled = val == "true",
            ("ferrite", "local_port") => {
                if let Ok(n) = val.parse::<u16>() {
                    if n >= 1024 { cfg.local_server_port = n; }
                }
            }
            ("ferrite", "local_model") => {
                let m = unquote(val);
                if !m.is_empty() { cfg.local_model = m; }
            }
            _ => {}
        }
    }
    cfg
}

fn toml_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn save_config(cfg: &YapYapConfig) -> Result<(), String> {
    let path = config_path();
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))?;
    }
    let chord: Vec<String> = cfg.hotkey_chord.iter().map(|k| toml_esc(k)).collect();
    let content = format!(
        "# YapYap client settings (Ferrite OS & lxe/yapyap compatible)\n\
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
        toml_esc(cfg.server_url.trim_end_matches('/')),
        toml_esc(&cfg.server_token),
        toml_esc(&cfg.server_language),
        toml_esc(&cfg.server_prompt),
        cfg.server_timeout_secs,
        chord.join(", "),
        toml_esc(&cfg.capture_target),
        toml_esc(&cfg.output_mode),
        cfg.output_clipboard,
        cfg.output_burst_events,
        cfg.output_burst_pause_ms,
        cfg.ducking_enabled,
        cfg.ducking_volume,
        cfg.autostart,
        cfg.local_server_enabled,
        cfg.local_server_port,
        toml_esc(&cfg.local_model),
    );
    fs::write(&path, content).map_err(|e| format!("write {}: {e}", path.display()))?;
    if !cfg.server_token.is_empty() {
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn find_yapyap_bin() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| "/home/lxe".into());
    let local = PathBuf::from(&home).join(".local/bin/ferrite-yapyap");
    if local.is_file() {
        return local;
    }
    let sys = PathBuf::from("/usr/local/bin/ferrite-yapyap");
    if sys.is_file() {
        return sys;
    }
    PathBuf::from("ferrite-yapyap")
}

pub fn run_ctl(args: &[&str]) -> (bool, String) {
    let bin = find_yapyap_bin();
    match Command::new(&bin)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if !err.is_empty() {
                if !s.is_empty() { s.push(' '); }
                s.push_str(&err);
            }
            (o.status.success(), s)
        }
        Err(e) => (false, format!("ferrite-yapyap not found ({e})")),
    }
}

pub fn test_server_connection(url: &str, token: &str) -> Result<String, String> {
    let base = url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("Enter a server URL first".into());
    }
    let start = Instant::now();
    let target = format!("{base}/v1/models");
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut cfg = format!("url = \"{}\"\n", esc(&target));
    if !token.trim().is_empty() {
        cfg.push_str(&format!("header = \"Authorization: Bearer {}\"\n", esc(token.trim())));
    }
    let mut child = Command::new("curl")
        .args(["-sS", "--max-time", "5", "-w", "\n__CODE__:%{http_code}", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl unavailable: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("curl failed: {e}"))?;
    let ms = start.elapsed().as_millis();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { "Connection failed".into() } else { err });
    }
    let full = String::from_utf8_lossy(&out.stdout);
    let (body, code_s) = full.rsplit_once("\n__CODE__:").unwrap_or((&full, "0"));
    let code = code_s.trim().parse::<u16>().unwrap_or(0);
    if code == 200 {
        let model = json_str(body, "id");
        if !model.is_empty() {
            Ok(format!("Connected · {model} ({ms} ms)"))
        } else {
            Ok(format!("Connected ({ms} ms)"))
        }
    } else if code == 401 || code == 403 {
        Err(format!("Auth rejected (HTTP {code})"))
    } else {
        Err(format!("HTTP {code}"))
    }
}

pub fn evdev_key_from_xkb_keycode(hw_keycode: u16) -> Option<&'static str> {
    // On Linux Wayland/XKB, GdkEventKey.hardware_keycode == Linux evdev code + 8.
    let code = hw_keycode.checked_sub(8)?;
    let name = match code {
        1 => "KEY_ESC",
        14 => "KEY_BACKSPACE",
        15 => "KEY_TAB",
        16 => "KEY_Q", 17 => "KEY_W", 18 => "KEY_E", 19 => "KEY_R", 20 => "KEY_T",
        21 => "KEY_Y", 22 => "KEY_U", 23 => "KEY_I", 24 => "KEY_O", 25 => "KEY_P",
        28 => "KEY_ENTER",
        29 => "KEY_LEFTCTRL",
        30 => "KEY_A", 31 => "KEY_S", 32 => "KEY_D", 33 => "KEY_F", 34 => "KEY_G",
        35 => "KEY_H", 36 => "KEY_J", 37 => "KEY_K", 38 => "KEY_L",
        41 => "KEY_GRAVE",
        42 => "KEY_LEFTSHIFT",
        44 => "KEY_Z", 45 => "KEY_X", 46 => "KEY_C", 47 => "KEY_V", 48 => "KEY_B",
        49 => "KEY_N", 50 => "KEY_M",
        54 => "KEY_RIGHTSHIFT",
        56 => "KEY_LEFTALT",
        57 => "KEY_SPACE",
        58 => "KEY_CAPSLOCK",
        59 => "KEY_F1", 60 => "KEY_F2", 61 => "KEY_F3", 62 => "KEY_F4",
        63 => "KEY_F5", 64 => "KEY_F6", 65 => "KEY_F7", 66 => "KEY_F8",
        67 => "KEY_F9", 68 => "KEY_F10", 87 => "KEY_F11", 88 => "KEY_F12",
        70 => "KEY_SCROLLLOCK",
        97 => "KEY_RIGHTCTRL",
        100 => "KEY_RIGHTALT",
        119 => "KEY_PAUSE",
        125 => "KEY_LEFTMETA",
        126 => "KEY_RIGHTMETA",
        127 => "KEY_COMPOSE",
        183 => "KEY_F13", 184 => "KEY_F14", 185 => "KEY_F15", 186 => "KEY_F16",
        _ => return None,
    };
    Some(name)
}

pub fn human_key_name(key: &str) -> String {
    match key {
        "KEY_LEFTCTRL" => "Left Ctrl".into(),
        "KEY_RIGHTCTRL" => "Right Ctrl".into(),
        "KEY_LEFTALT" => "Left Alt".into(),
        "KEY_RIGHTALT" => "Right Alt".into(),
        "KEY_LEFTSHIFT" => "Left Shift".into(),
        "KEY_RIGHTSHIFT" => "Right Shift".into(),
        "KEY_LEFTMETA" => "Left Super".into(),
        "KEY_RIGHTMETA" => "Right Super".into(),
        "KEY_CAPSLOCK" => "Caps Lock".into(),
        "KEY_SCROLLLOCK" => "Scroll Lock".into(),
        "KEY_PAUSE" => "Pause".into(),
        "KEY_SPACE" => "Space".into(),
        "KEY_COMPOSE" => "Compose".into(),
        "KEY_GRAVE" => "`".into(),
        other => other.strip_prefix("KEY_").unwrap_or(other).to_string(),
    }
}

pub fn format_chord_human(chord: &[String]) -> String {
    if chord.is_empty() {
        return "Click to record…".into();
    }
    chord.iter().map(|k| human_key_name(k)).collect::<Vec<_>>().join(" + ")
}
