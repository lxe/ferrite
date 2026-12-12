//! ALSA + `/proc/asound` backend: FerriteMix volume/mute, output routing, mic selection,
//! non-blocking live mic level monitor (with optional loopback), and stereo L/R test chime.

use crate::gtk::cstr;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const SND_PCM_STREAM_PLAYBACK: c_int = 0;
const SND_PCM_STREAM_CAPTURE: c_int = 1;
const SND_PCM_NONBLOCK: c_int = 1;
const SND_PCM_FORMAT_S16_LE: c_int = 2;
const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
const SND_MIXER_SCHN_FRONT_LEFT: c_int = 0;
const EAGAIN: c_long = 11;
const EPIPE: c_long = 32;

unsafe extern "C" {
    fn snd_lib_error_set_handler(
        handler: Option<extern "C" fn(*const c_char, c_int, *const c_char, c_int, *const c_char)>,
    );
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
    fn snd_pcm_writei(pcm: *mut c_void, buf: *const c_void, size: c_ulong) -> c_long;
    fn snd_pcm_readi(pcm: *mut c_void, buf: *mut c_void, size: c_ulong) -> c_long;
    fn snd_pcm_wait(pcm: *mut c_void, timeout: c_int) -> c_int;
    fn snd_pcm_prepare(pcm: *mut c_void) -> c_int;
    fn snd_pcm_start(pcm: *mut c_void) -> c_int;
    fn snd_pcm_drop(pcm: *mut c_void) -> c_int;
    fn snd_pcm_drain(pcm: *mut c_void) -> c_int;
    fn snd_pcm_close(pcm: *mut c_void) -> c_int;

    fn snd_mixer_open(mixer: *mut *mut c_void, mode: c_int) -> c_int;
    fn snd_mixer_attach(mixer: *mut c_void, name: *const c_char) -> c_int;
    fn snd_mixer_selem_register(
        mixer: *mut c_void,
        opts: *mut c_void,
        classp: *mut *mut c_void,
    ) -> c_int;
    fn snd_mixer_load(mixer: *mut c_void) -> c_int;
    fn snd_mixer_close(mixer: *mut c_void) -> c_int;
    fn snd_mixer_first_elem(mixer: *mut c_void) -> *mut c_void;
    fn snd_mixer_elem_next(elem: *mut c_void) -> *mut c_void;
    fn snd_mixer_selem_has_playback_volume(elem: *mut c_void) -> c_int;
    fn snd_mixer_selem_get_playback_volume_range(
        elem: *mut c_void,
        min: *mut c_long,
        max: *mut c_long,
    ) -> c_int;
    fn snd_mixer_selem_get_playback_volume(
        elem: *mut c_void,
        ch: c_int,
        val: *mut c_long,
    ) -> c_int;
    fn snd_mixer_selem_set_playback_volume_all(elem: *mut c_void, val: c_long) -> c_int;
    fn snd_mixer_selem_has_playback_switch(elem: *mut c_void) -> c_int;
    fn snd_mixer_selem_get_playback_switch(
        elem: *mut c_void,
        ch: c_int,
        val: *mut c_int,
    ) -> c_int;
    fn snd_mixer_selem_set_playback_switch_all(elem: *mut c_void, val: c_int) -> c_int;
}

extern "C" fn quiet_alsa_err(
    _file: *const c_char,
    _line: c_int,
    _func: *const c_char,
    _err: c_int,
    _fmt: *const c_char,
) {
}

pub fn silence_alsa_stderr() {
    unsafe { snd_lib_error_set_handler(Some(quiet_alsa_err)) };
}

#[derive(Clone, Debug)]
pub struct CardInfo {
    pub number: u32,
    pub id: String,
    pub driver: String,
    pub shortname: String,
}

#[derive(Clone, Debug)]
pub struct PcmDevice {
    pub card: u32,
    pub device: u32,
    pub pcm_id: String,
    pub pcm_name: String,
    pub card_name: String,
}

impl PcmDevice {
    pub fn spec(&self) -> String {
        format!("{},{}", self.card, self.device)
    }
    pub fn display_label(&self) -> String {
        let pdesc = if !self.pcm_name.is_empty() {
            &self.pcm_name
        } else {
            &self.pcm_id
        };
        format!("{} — {}  [hw:{},{}]", self.card_name, pdesc, self.card, self.device)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct VolumeState {
    pub available: bool,
    pub via_proc: bool,
    pub pct: u32,
    pub muted: bool,
}

pub fn write_system_file(path: &str, content: &str) -> bool {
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

pub fn parse_cards() -> Vec<CardInfo> {
    let Ok(text) = fs::read_to_string("/proc/asound/cards") else {
        return Vec::new();
    };
    let mut cards = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let Some((num_part, rest)) = trimmed.split_once('[') else { continue };
        let Ok(number) = num_part.trim().parse::<u32>() else { continue };
        let Some((id_part, after_bracket)) = rest.split_once("]:") else { continue };
        let id = id_part.trim().to_string();
        let after = after_bracket.trim();
        let (driver, shortname) = match after.split_once(" - ") {
            Some((d, s)) => (d.trim().to_string(), s.trim().to_string()),
            None => (String::new(), after.to_string()),
        };
        cards.push(CardInfo { number, id, driver, shortname });
    }
    cards
}

pub fn parse_pcm_devices(cards: &[CardInfo]) -> (Vec<PcmDevice>, Vec<PcmDevice>) {
    let Ok(text) = fs::read_to_string("/proc/asound/pcm") else {
        return (Vec::new(), Vec::new());
    };
    let mut outputs = Vec::new();
    let mut inputs = Vec::new();
    for line in text.lines() {
        let Some((cd_part, rest)) = line.split_once(':') else { continue };
        let Some((c_str, d_str)) = cd_part.trim().split_once('-') else { continue };
        let (Ok(card), Ok(device)) = (c_str.trim().parse::<u32>(), d_str.trim().parse::<u32>())
        else {
            continue;
        };
        let ci = cards.iter().find(|c| c.number == card);
        if ci.is_some_and(|c| c.driver == "FerriteMix") {
            continue;
        }
        let parts: Vec<&str> = rest.split(" : ").map(str::trim).collect();
        let pcm_id = parts.first().copied().unwrap_or("").to_string();
        let pcm_name = parts.get(1).copied().unwrap_or("").to_string();
        let card_name = ci
            .map(|c| if !c.shortname.is_empty() { c.shortname.clone() } else { c.id.clone() })
            .unwrap_or_else(|| format!("Card {card}"));

        let dev = PcmDevice { card, device, pcm_id, pcm_name, card_name };
        if line.contains("playback ") {
            outputs.push(dev.clone());
        }
        if line.contains("capture ") {
            inputs.push(dev);
        }
    }
    (outputs, inputs)
}

pub fn read_mix_target() -> (bool, Option<(u32, u32)>) {
    let Ok(raw) = fs::read_to_string("/proc/asound/mix_target") else {
        return (true, None);
    };
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix("auto") {
        let resolved = rest
            .trim()
            .strip_prefix('(')
            .and_then(|x| x.strip_suffix(')'))
            .and_then(|x| x.split_once(','))
            .and_then(|(c, d)| Some((c.trim().parse().ok()?, d.trim().parse().ok()?)));
        return (true, resolved);
    }
    let manual = s
        .split_once(',')
        .and_then(|(c, d)| Some((c.trim().parse().ok()?, d.trim().parse().ok()?)));
    (false, manual)
}

pub fn set_mix_target(spec: &str) -> bool {
    if !std::path::Path::new("/proc/asound/mix_target").exists() {
        return false;
    }
    write_system_file("/proc/asound/mix_target", &format!("{spec}\n"))
}

pub fn read_asound_capture_target() -> Option<(u32, u32)> {
    let home = std::env::var("HOME").unwrap_or_default();
    let candidates = [format!("{home}/.asoundrc"), "/etc/asound.conf".to_string()];
    for path in candidates {
        let Ok(text) = fs::read_to_string(&path) else { continue };
        let mut in_capture = false;
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with("capture.pcm") {
                in_capture = true;
            } else if in_capture && t.starts_with('}') {
                in_capture = false;
            } else if in_capture && t.contains("slave.pcm") {
                if let Some(hw) = t.split("hw:").nth(1) {
                    let spec = hw.trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace());
                    if let Some((c, d)) = spec.split_once(',') {
                        if let (Ok(cn), Ok(dn)) = (c.trim().parse::<u32>(), d.trim().parse::<u32>()) {
                            return Some((cn, dn));
                        }
                    }
                }
            }
        }
    }
    None
}

pub fn write_asound_capture_target(card: u32, dev: u32, cards: &[CardInfo]) {
    let Some(mix_card) = cards.iter().find(|c| c.driver == "FerriteMix").map(|c| c.number) else {
        // Not running on FerriteMix (e.g. host Linux with PipeWire): do not overwrite /etc/asound.conf
        return;
    };
    let conf = format!(
        "pcm.!default {{\n    type asym\n    playback.pcm {{\n        type plug\n        slave.pcm \"hw:{mix_card},0\"\n    }}\n    capture.pcm {{\n        type plug\n        slave.pcm \"hw:{card},{dev}\"\n    }}\n}}\nctl.!default {{\n    type hw\n    card {mix_card}\n}}\n"
    );
    let _ = write_system_file("/etc/asound.conf", &conf);
}

pub fn read_volume_state(mix_card: Option<u32>) -> VolumeState {
    if let Ok(raw) = fs::read_to_string("/proc/asound/mix_volume") {
        let s = raw.trim();
        let mut parts = s.split_whitespace();
        if let Some(first) = parts.next() {
            if let Ok(v) = first.trim_end_matches('%').parse::<u32>() {
                let muted = s.contains("mute") || s.contains("off");
                return VolumeState { available: true, via_proc: true, pct: v.min(100), muted };
            }
        }
    }
    let cname = match mix_card {
        Some(n) => format!("hw:{n}"),
        None => "default".into(),
    };
    unsafe {
        let mut mx: *mut c_void = ptr::null_mut();
        let cn = cstr(&cname);
        if snd_mixer_open(&mut mx, 0) == 0 {
            if snd_mixer_attach(mx, cn.as_ptr()) == 0
                && snd_mixer_selem_register(mx, ptr::null_mut(), ptr::null_mut()) == 0
                && snd_mixer_load(mx) == 0
            {
                let mut elem = snd_mixer_first_elem(mx);
                while !elem.is_null() {
                    if snd_mixer_selem_has_playback_volume(elem) != 0 {
                        let (mut vmin, mut vmax, mut vcur) = (0 as c_long, 100 as c_long, 100 as c_long);
                        snd_mixer_selem_get_playback_volume_range(elem, &mut vmin, &mut vmax);
                        snd_mixer_selem_get_playback_volume(elem, SND_MIXER_SCHN_FRONT_LEFT, &mut vcur);
                        let mut sw: c_int = 1;
                        if snd_mixer_selem_has_playback_switch(elem) != 0 {
                            snd_mixer_selem_get_playback_switch(elem, SND_MIXER_SCHN_FRONT_LEFT, &mut sw);
                        }
                        let pct = if vmax > vmin {
                            (((vcur - vmin) * 100) / (vmax - vmin)).clamp(0, 100) as u32
                        } else {
                            100
                        };
                        snd_mixer_close(mx);
                        return VolumeState { available: true, via_proc: false, pct, muted: sw == 0 };
                    }
                    elem = snd_mixer_elem_next(elem);
                }
            }
            snd_mixer_close(mx);
        }
    }
    VolumeState { available: false, via_proc: false, pct: 100, muted: false }
}

pub fn apply_volume(vol: VolumeState, mix_card: Option<u32>, pct: u32, muted: bool) {
    if !vol.available {
        return;
    }
    let pct = pct.min(100);
    if vol.via_proc {
        let payload = if muted { format!("{pct} muted\n") } else { format!("{pct}\n") };
        let _ = write_system_file("/proc/asound/mix_volume", &payload);
        return;
    }
    let cname = match mix_card {
        Some(n) => format!("hw:{n}"),
        None => "default".into(),
    };
    unsafe {
        let mut mx: *mut c_void = ptr::null_mut();
        let cn = cstr(&cname);
        if snd_mixer_open(&mut mx, 0) == 0 {
            if snd_mixer_attach(mx, cn.as_ptr()) == 0
                && snd_mixer_selem_register(mx, ptr::null_mut(), ptr::null_mut()) == 0
                && snd_mixer_load(mx) == 0
            {
                let mut elem = snd_mixer_first_elem(mx);
                while !elem.is_null() {
                    if snd_mixer_selem_has_playback_volume(elem) != 0 {
                        let (mut vmin, mut vmax) = (0 as c_long, 100 as c_long);
                        snd_mixer_selem_get_playback_volume_range(elem, &mut vmin, &mut vmax);
                        let v = vmin + (vmax - vmin) * (pct as c_long) / 100;
                        snd_mixer_selem_set_playback_volume_all(elem, v);
                        if snd_mixer_selem_has_playback_switch(elem) != 0 {
                            snd_mixer_selem_set_playback_switch_all(elem, if muted { 0 } else { 1 });
                        }
                        break;
                    }
                    elem = snd_mixer_elem_next(elem);
                }
            }
            snd_mixer_close(mx);
        }
    }
}

#[allow(dead_code)]
pub fn read_mixer_stream_summary(mix_card: Option<u32>) -> (bool, String) {
    let Some(mc) = mix_card else {
        return (false, "ALSA default mixer active".into());
    };
    let mut active = 0usize;
    let mut open = 0usize;
    for sub in 0..8 {
        let p = format!("/proc/asound/card{mc}/pcm0p/sub{sub}/status");
        if let Ok(st) = fs::read_to_string(&p) {
            if st.starts_with("closed") {
                continue;
            }
            open += 1;
            if st.contains("RUNNING") {
                active += 1;
            }
        }
    }
    if active > 0 {
        (true, format!("FerriteMix active · {active} client(s) streaming"))
    } else if open > 0 {
        (false, format!("FerriteMix ready · {open} client(s) paused"))
    } else {
        (false, "FerriteMix idle · ready for playback".into())
    }
}

pub fn play_test_chime<F: FnOnce() + Send + 'static>(on_done: F) {
    thread::spawn(move || {
        unsafe {
            let mut pcm: *mut c_void = ptr::null_mut();
            let dev = cstr("default");
            if snd_pcm_open(&mut pcm, dev.as_ptr(), SND_PCM_STREAM_PLAYBACK, 0) == 0 {
                if snd_pcm_set_params(
                    pcm,
                    SND_PCM_FORMAT_S16_LE,
                    SND_PCM_ACCESS_RW_INTERLEAVED,
                    2,
                    48_000,
                    1,
                    100_000,
                ) == 0
                {
                    let rate = 48_000usize;
                    let seg = rate * 32 / 100;
                    let total = seg * 2;
                    let mut buf = vec![0i16; total * 2];
                    for i in 0..seg {
                        let t = (i as f64) / (rate as f64);
                        let env = if i < 1200 {
                            (i as f64) / 1200.0
                        } else if i > seg - 2400 {
                            ((seg - i) as f64) / 2400.0
                        } else {
                            1.0
                        };
                        let s_l = (2.0 * std::f64::consts::PI * 440.0 * t).sin() * env * 8500.0;
                        buf[i * 2] = s_l as i16;
                        let s_r = (2.0 * std::f64::consts::PI * 554.365 * t).sin() * env * 8500.0;
                        buf[(seg + i) * 2 + 1] = s_r as i16;
                    }
                    let mut written = 0usize;
                    while written < total {
                        let n = snd_pcm_writei(
                            pcm,
                            buf[written * 2..].as_ptr() as *const c_void,
                            (total - written) as c_ulong,
                        );
                        if n == -EPIPE {
                            snd_pcm_prepare(pcm);
                            continue;
                        }
                        if n < 0 {
                            break;
                        }
                        written += n as usize;
                    }
                    snd_pcm_drain(pcm);
                }
                snd_pcm_close(pcm);
            }
        }
        on_done();
    });
}

pub fn spawn_mic_monitor(
    card: u32,
    dev: u32,
    stop: Arc<AtomicBool>,
    hear: Arc<AtomicBool>,
    level_milli: Arc<AtomicU32>,
    status: Arc<Mutex<String>>,
) {
    thread::spawn(move || unsafe {
        let mut pcm: *mut c_void = ptr::null_mut();
        let candidates = [format!("plughw:{card},{dev}"), format!("hw:{card},{dev}")];
        let mut opened = false;
        let mut last_rc = 0;
        for name in &candidates {
            let name_c = cstr(name);
            let rc = snd_pcm_open(&mut pcm, name_c.as_ptr(), SND_PCM_STREAM_CAPTURE, SND_PCM_NONBLOCK);
            if rc == 0 && !pcm.is_null() {
                opened = true;
                break;
            }
            last_rc = rc;
        }
        if !opened {
            if let Ok(mut s) = status.lock() {
                *s = format!("Cannot open hw:{card},{dev} (err {last_rc})");
            }
            stop.store(true, Ordering::Release);
            return;
        }

        let configs: &[(u32, u32, c_int)] = &[
            (48_000, 2, 1),
            (48_000, 2, 0),
            (44_100, 2, 1),
            (48_000, 1, 1),
            (16_000, 1, 1),
        ];
        let mut configured = None;
        for &(rate, ch, resample) in configs {
            if snd_pcm_set_params(
                pcm,
                SND_PCM_FORMAT_S16_LE,
                SND_PCM_ACCESS_RW_INTERLEAVED,
                ch,
                rate,
                resample,
                80_000,
            ) == 0
            {
                let _ = snd_pcm_prepare(pcm);
                let _ = snd_pcm_start(pcm);
                configured = Some((rate, ch));
                break;
            }
        }
        let Some((rate, channels)) = configured else {
            if let Ok(mut s) = status.lock() {
                *s = format!("Capture setup failed on hw:{card},{dev}");
            }
            snd_pcm_close(pcm);
            stop.store(true, Ordering::Release);
            return;
        };

        let mut play_pcm: *mut c_void = ptr::null_mut();
        let mut buf = vec![0i16; 1024 * channels as usize];
        let mut smooth = 0.0f64;
        let mut idle_ticks = 0u32;
        let mut got_any = false;
        if let Ok(mut s) = status.lock() {
            *s = format!("Listening on hw:{card},{dev} ({rate} Hz, {channels}ch)");
        }

        while !stop.load(Ordering::Acquire) {
            let want_hear = hear.load(Ordering::Acquire);
            if want_hear && play_pcm.is_null() {
                let def_c = cstr("default");
                if snd_pcm_open(&mut play_pcm, def_c.as_ptr(), SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK) == 0 {
                    if snd_pcm_set_params(
                        play_pcm,
                        SND_PCM_FORMAT_S16_LE,
                        SND_PCM_ACCESS_RW_INTERLEAVED,
                        channels,
                        rate,
                        1,
                        80_000,
                    ) != 0
                    {
                        snd_pcm_close(play_pcm);
                        play_pcm = ptr::null_mut();
                    }
                }
            } else if !want_hear && !play_pcm.is_null() {
                snd_pcm_drop(play_pcm);
                snd_pcm_close(play_pcm);
                play_pcm = ptr::null_mut();
            }

            let n = snd_pcm_readi(pcm, buf.as_mut_ptr() as *mut c_void, 1024);
            if n == -EAGAIN {
                let w = snd_pcm_wait(pcm, 60);
                if w <= 0 {
                    idle_ticks += 1;
                    if !got_any && idle_ticks >= 25 {
                        if let Ok(mut s) = status.lock() {
                            *s = format!("No frames from hw:{card},{dev} — check mute button or replug");
                        }
                    }
                }
                continue;
            }
            if n == -EPIPE {
                let _ = snd_pcm_prepare(pcm);
                let _ = snd_pcm_start(pcm);
                continue;
            }
            if n < 0 {
                if let Ok(mut s) = status.lock() {
                    *s = format!("Capture stopped (err {n})");
                }
                break;
            }
            if n == 0 {
                thread::sleep(Duration::from_millis(8));
                continue;
            }

            if !got_any {
                got_any = true;
                if let Ok(mut s) = status.lock() {
                    s.clear();
                }
            }
            idle_ticks = 0;
            let samples = (n as usize) * (channels as usize);
            let mut peak = 0i32;
            for &s in &buf[..samples] {
                peak = peak.max((s as i32).abs());
            }
            let norm = ((peak as f64) / 22_000.0).clamp(0.0, 1.0).sqrt();
            smooth = smooth * 0.45 + norm * 0.55;
            level_milli.store((smooth * 1000.0) as u32, Ordering::Release);

            if !play_pcm.is_null() {
                let w = snd_pcm_writei(play_pcm, buf.as_ptr() as *const c_void, n as c_ulong);
                if w == -EPIPE {
                    snd_pcm_prepare(play_pcm);
                }
            }
        }
        if !play_pcm.is_null() {
            snd_pcm_drop(play_pcm);
            snd_pcm_close(play_pcm);
        }
        snd_pcm_drop(pcm);
        snd_pcm_close(pcm);
        level_milli.store(0, Ordering::Release);
        stop.store(true, Ordering::Release);
    });
}
