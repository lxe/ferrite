//! Native ALSA PCM audio capture + 16 kHz mono WAV encoding + FerriteMix ducking.

use std::ffi::{CString, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SND_PCM_STREAM_CAPTURE: c_int = 1;
const SND_PCM_NONBLOCK: c_int = 1;
const SND_PCM_FORMAT_S16_LE: c_int = 2;
const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
const EAGAIN: c_long = 11;
const EPIPE: c_long = 32;

pub const TARGET_SAMPLE_RATE: u32 = 16_000;

unsafe extern "C" {
    fn snd_lib_error_set_handler(handler: Option<extern "C" fn(*const c_char, c_int, *const c_char, c_int, *const c_char)>);
    fn snd_pcm_open(pcmp: *mut *mut c_void, name: *const c_char, stream: c_int, mode: c_int) -> c_int;
    fn snd_pcm_set_params(
        pcm: *mut c_void,
        format: c_int,
        access: c_int,
        channels: c_uint,
        rate: c_uint,
        soft_resample: c_int,
        latency: c_uint,
    ) -> c_int;
    fn snd_pcm_start(pcm: *mut c_void) -> c_int;
    fn snd_pcm_wait(pcm: *mut c_void, timeout_ms: c_int) -> c_int;
    fn snd_pcm_readi(pcm: *mut c_void, buf: *mut c_void, size: c_ulong) -> c_long;
    fn snd_pcm_prepare(pcm: *mut c_void) -> c_int;
    fn snd_pcm_close(pcm: *mut c_void) -> c_int;
}

extern "C" fn quiet_alsa_err(_file: *const c_char, _line: c_int, _func: *const c_char, _err: c_int, _fmt: *const c_char) {}

fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_else(|_| CString::new("").unwrap())
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct CaptureDevice {
    pub card: u32,
    pub device: u32,
    pub label: String,
    pub alsa_name: String,
}

pub fn list_capture_devices() -> Vec<CaptureDevice> {
    let mut cards: Vec<(u32, String)> = Vec::new();
    if let Ok(text) = fs::read_to_string("/proc/asound/cards") {
        for line in text.lines() {
            let t = line.trim_start();
            let Some(first) = t.split_whitespace().next() else { continue };
            let Ok(num) = first.parse::<u32>() else { continue };
            let name = t.split(" - ").nth(1).unwrap_or(t).trim().to_string();
            cards.push((num, name));
        }
    }
    let mut out = Vec::new();
    let Ok(text) = fs::read_to_string("/proc/asound/pcm") else {
        return out;
    };
    for line in text.lines() {
        if !line.contains("capture ") {
            continue;
        }
        let Some((id_part, rest)) = line.split_once(':') else { continue };
        let Some((c_str, d_str)) = id_part.trim().split_once('-') else { continue };
        let (Ok(card), Ok(device)) = (c_str.parse::<u32>(), d_str.parse::<u32>()) else { continue };
        let pcm_name = rest.split(" : ").nth(1).unwrap_or("Capture").trim();
        let card_name = cards
            .iter()
            .find(|(n, _)| *n == card)
            .map(|(_, s)| s.as_str())
            .unwrap_or("ALSA");
        out.push(CaptureDevice {
            card,
            device,
            label: format!("hw:{card},{device} — {card_name} ({pcm_name})"),
            alsa_name: format!("hw:{card},{device}"),
        });
    }
    out
}

pub fn read_default_asound_capture() -> Option<String> {
    let text = fs::read_to_string("/etc/asound.conf").ok()?;
    let mut in_cap = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("capture.pcm") {
            in_cap = true;
        } else if in_cap && t.starts_with('}') {
            in_cap = false;
        } else if in_cap && t.contains("slave.pcm") {
            if let Some(hw) = t.split("hw:").nth(1) {
                let spec = hw.trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace());
                if !spec.is_empty() {
                    return Some(format!("hw:{spec}"));
                }
            }
        }
    }
    None
}

fn open_capture_pcm(device_name: &str) -> Result<(*mut c_void, u32, u32), String> {
    unsafe { snd_lib_error_set_handler(Some(quiet_alsa_err)) };
    let c_name = cstr(device_name);
    let mut pcm: *mut c_void = ptr::null_mut();
    let rc = unsafe {
        snd_pcm_open(
            &mut pcm,
            c_name.as_ptr(),
            SND_PCM_STREAM_CAPTURE,
            SND_PCM_NONBLOCK,
        )
    };
    if rc != 0 || pcm.is_null() {
        return Err(format!("snd_pcm_open({device_name}) failed (rc={rc})"));
    }

    // Prefer native 48kHz stereo first on hw: devices, 16kHz mono first on plug/default.
    let hw_candidates: &[(u32, u32, c_int)] = &[
        (48_000, 2, 0),
        (44_100, 2, 0),
        (48_000, 1, 0),
        (16_000, 1, 1),
        (48_000, 2, 1),
        (44_100, 1, 1),
    ];
    let plug_candidates: &[(u32, u32, c_int)] = &[
        (16_000, 1, 1),
        (48_000, 2, 1),
        (48_000, 1, 1),
        (44_100, 2, 1),
    ];
    let candidates = if device_name.starts_with("hw:") {
        hw_candidates
    } else {
        plug_candidates
    };
    for &(rate, channels, resample) in candidates {
        let rc = unsafe {
            snd_pcm_set_params(
                pcm,
                SND_PCM_FORMAT_S16_LE,
                SND_PCM_ACCESS_RW_INTERLEAVED,
                channels,
                rate,
                resample,
                50_000,
            )
        };
        if rc == 0 {
            let _ = unsafe { snd_pcm_prepare(pcm) };
            let _ = unsafe { snd_pcm_start(pcm) };
            return Ok((pcm, rate, channels));
        }
    }
    unsafe { snd_pcm_close(pcm) };
    Err(format!("could not configure capture params on {device_name}"))
}

fn downsample_to_16k_mono(samples: &[i16], src_rate: u32, channels: u32) -> Vec<i16> {
    let ch = channels.max(1) as usize;
    let frames = samples.len() / ch;
    if frames == 0 {
        return Vec::new();
    }
    let mut mono = Vec::with_capacity(frames);
    if ch == 1 {
        mono.extend_from_slice(&samples[..frames]);
    } else {
        for f in 0..frames {
            let mut sum = 0i32;
            for c in 0..ch {
                sum += samples[f * ch + c] as i32;
            }
            mono.push((sum / ch as i32) as i16);
        }
    }
    if src_rate == TARGET_SAMPLE_RATE {
        return mono;
    }
    // Clean box/linear decimation to 16 kHz.
    let ratio = src_rate as f64 / TARGET_SAMPLE_RATE as f64;
    let out_len = ((mono.len() as f64) / ratio) as usize;
    let mut out = Vec::with_capacity(out_len);
    if src_rate == 48_000 {
        // Exact 3:1 average (anti-aliased for speech).
        for chunk in mono.chunks_exact(3) {
            let avg = (chunk[0] as i32 + chunk[1] as i32 + chunk[2] as i32) / 3;
            out.push(avg as i16);
        }
    } else {
        for i in 0..out_len {
            let pos = i as f64 * ratio;
            let idx = pos as usize;
            let frac = pos - idx as f64;
            let a = mono[idx.min(mono.len() - 1)] as f64;
            let b = mono[(idx + 1).min(mono.len() - 1)] as f64;
            out.push((a + (b - a) * frac).round().clamp(-32768.0, 32767.0) as i16);
        }
    }
    out
}

pub fn pcm16_to_wav(samples_16k_mono: &[i16]) -> Vec<u8> {
    let data_bytes = (samples_16k_mono.len() * 2) as u32;
    let riff_size = 36 + data_bytes;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // 1 channel (mono)
    wav.extend_from_slice(&TARGET_SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(TARGET_SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples_16k_mono {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

pub struct RecordingResult {
    pub wav: Vec<u8>,
    pub duration_secs: f64,
    pub peak_level: f32,
    pub device_used: String,
    pub error: Option<String>,
}

pub struct Recorder {
    target: String,
    stop_flag: Option<Arc<AtomicBool>>,
    handle: Option<JoinHandle<RecordingResult>>,
}

impl Recorder {
    pub fn new(target: String) -> Self {
        Self {
            target,
            stop_flag: None,
            handle: None,
        }
    }

    pub fn is_recording(&self) -> bool {
        self.handle.is_some()
    }

    pub fn start(&mut self) {
        if self.handle.is_some() {
            return;
        }
        let flag = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&flag);
        let target = self.target.clone();
        self.stop_flag = Some(flag);
        self.handle = Some(thread::spawn(move || capture_loop(&target, &stop, None)));
    }

    pub fn stop(&mut self) -> RecordingResult {
        if let Some(flag) = self.stop_flag.take() {
            flag.store(true, Ordering::Release);
        }
        if let Some(handle) = self.handle.take() {
            match handle.join() {
                Ok(r) => return r,
                Err(_) => {
                    return RecordingResult {
                        wav: Vec::new(),
                        duration_secs: 0.0,
                        peak_level: 0.0,
                        device_used: self.target.clone(),
                        error: Some("capture thread panicked".into()),
                    };
                }
            }
        }
        RecordingResult {
            wav: Vec::new(),
            duration_secs: 0.0,
            peak_level: 0.0,
            device_used: self.target.clone(),
            error: None,
        }
    }
}

pub fn record_fixed(target: &str, duration: Duration) -> RecordingResult {
    let stop = AtomicBool::new(false);
    capture_loop(target, &stop, Some(duration))
}

fn candidate_devices(target: &str) -> Vec<String> {
    let mut devs = Vec::new();
    let t = target.trim();
    if !t.is_empty() && t != "auto" {
        devs.push(t.to_string());
        if let Some(rest) = t.strip_prefix("hw:") {
            devs.push(format!("plughw:{rest}"));
        }
        return devs;
    }
    if let Some(def) = read_default_asound_capture() {
        devs.push(def);
    }
    for d in list_capture_devices() {
        if !devs.contains(&d.alsa_name) {
            devs.push(d.alsa_name);
        }
    }
    if !devs.iter().any(|d| d == "default") {
        devs.push("default".into());
    }
    devs
}

fn capture_loop(target: &str, stop: &AtomicBool, max_dur: Option<Duration>) -> RecordingResult {
    let candidates = candidate_devices(target);
    let mut last_err = String::from("no ALSA capture devices found");

    for dev in &candidates {
        let Ok((pcm, rate, channels)) = open_capture_pcm(dev) else {
            last_err = format!("failed to open {dev}");
            continue;
        };

        let chunk_frames: usize = (rate as usize / 25).max(256); // ~40 ms chunks
        let mut raw_buf = vec![0i16; chunk_frames * channels as usize];
        let mut captured: Vec<i16> = Vec::with_capacity(rate as usize * channels as usize * 4);
        let mut io_errors = 0u32;
        let started = Instant::now();
        let mut got_any_audio = false;
        let is_auto = target.trim().is_empty() || target.trim() == "auto";

        while !stop.load(Ordering::Acquire) {
            if let Some(limit) = max_dur {
                if started.elapsed() >= limit {
                    break;
                }
            }
            if !got_any_audio && started.elapsed() >= Duration::from_millis(if is_auto { 400 } else { 1200 }) {
                last_err = format!("no audio frames received from {dev} (timed out)");
                break;
            }
            let w = unsafe { snd_pcm_wait(pcm, 50) };
            if w == 0 {
                continue;
            }
            let n = unsafe {
                snd_pcm_readi(
                    pcm,
                    raw_buf.as_mut_ptr() as *mut c_void,
                    chunk_frames as c_ulong,
                )
            };
            if n == -EAGAIN {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            if n == -EPIPE {
                unsafe {
                    snd_pcm_prepare(pcm);
                    snd_pcm_start(pcm);
                }
                continue;
            }
            if n < 0 {
                io_errors += 1;
                last_err = format!("ALSA read error on {dev} (rc={n})");
                if !got_any_audio && io_errors >= 2 {
                    break;
                }
                if io_errors >= 8 {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
                continue;
            }
            if n > 0 {
                got_any_audio = true;
                let samples = n as usize * channels as usize;
                captured.extend_from_slice(&raw_buf[..samples]);
            }
        }
        unsafe { snd_pcm_close(pcm) };

        if got_any_audio {
            let mono_16k = downsample_to_16k_mono(&captured, rate, channels);
            let peak = mono_16k
                .iter()
                .map(|&s| (s as i32).abs())
                .max()
                .unwrap_or(0) as f32
                / 32768.0;
            let duration_secs = mono_16k.len() as f64 / TARGET_SAMPLE_RATE as f64;
            let wav = pcm16_to_wav(&mono_16k);
            return RecordingResult {
                wav,
                duration_secs,
                peak_level: peak,
                device_used: dev.clone(),
                error: None,
            };
        }
        // If auto mode and this device failed with EIO (e.g. UAC1 quirk), try next capture device!
        if !target.trim().is_empty() && target.trim() != "auto" {
            break;
        }
    }

    RecordingResult {
        wav: Vec::new(),
        duration_secs: 0.0,
        peak_level: 0.0,
        device_used: target.to_string(),
        error: Some(last_err),
    }
}

// ---------------- Optional FerriteMix Audio Ducking ----------------

pub struct FerriteDucker {
    enabled: bool,
    factor: f64,
    saved_volume: Option<String>,
}

impl FerriteDucker {
    pub fn new(enabled: bool, factor: f64) -> Self {
        Self {
            enabled,
            factor: factor.clamp(0.0, 1.0),
            saved_volume: None,
        }
    }

    pub fn duck(&mut self) {
        if !self.enabled || self.saved_volume.is_some() {
            return;
        }
        let Ok(raw) = fs::read_to_string("/proc/asound/mix_volume") else {
            return;
        };
        let trimmed = raw.trim().to_string();
        let Some(first) = trimmed.split_whitespace().next() else { return };
        let Ok(pct) = first.trim_end_matches('%').parse::<u32>() else { return };
        if trimmed.contains("mute") {
            return;
        }
        let lowered = ((pct as f64) * self.factor).round().clamp(0.0, 100.0) as u32;
        if write_proc_file("/proc/asound/mix_volume", &format!("{lowered}\n")) {
            self.saved_volume = Some(format!("{pct}\n"));
        }
    }

    pub fn restore(&mut self) {
        if let Some(orig) = self.saved_volume.take() {
            let _ = write_proc_file("/proc/asound/mix_volume", &orig);
        }
    }
}

fn write_proc_file(path: &str, content: &str) -> bool {
    if fs::write(path, content).is_ok() {
        return true;
    }
    let Ok(mut child) = Command::new("sudo")
        .args(["-n", "tee", path])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(content.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}
