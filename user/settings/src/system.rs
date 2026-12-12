//! Display (`wlr-randr` / Hyprland fallback) and live System & Hardware Sensors
//! (`/sys/class/hwmon/*`, `/sys/devices/system/cpu/cpu0/cpufreq`, Intel RAPL wattage,
//! `/proc/uptime`, `/proc/meminfo`, `/proc/version`).

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct DisplayInfo {
    pub output_name: String,
    pub model: String,
    pub current_mode: String,
    pub current_scale: String,
    pub modes: Vec<String>,
    pub backend: String, // "wlr-randr" | "hyprctl" | "drm"
}

pub fn query_display() -> DisplayInfo {
    if let Ok(out) = Command::new("wlr-randr").stdout(Stdio::piped()).stderr(Stdio::null()).output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut info = DisplayInfo { backend: "wlr-randr".into(), ..Default::default() };
            let mut in_modes = false;
            for line in text.lines() {
                if !line.starts_with(' ') && !line.is_empty() && info.output_name.is_empty() {
                    let mut parts = line.splitn(2, ' ');
                    info.output_name = parts.next().unwrap_or("").trim().to_string();
                    info.model = parts.next().unwrap_or("").trim().trim_matches('"').to_string();
                    continue;
                }
                let t = line.trim();
                if t == "Modes:" {
                    in_modes = true;
                    continue;
                }
                if t.starts_with("Position:") || t.starts_with("Transform:") || t.starts_with("Scale:") {
                    in_modes = false;
                }
                if let Some(sc) = t.strip_prefix("Scale:") {
                    info.current_scale = sc.trim().to_string();
                } else if in_modes && t.contains(" px, ") {
                    // e.g. "7680x2160 px, 119.999001 Hz (preferred, current)"
                    let res = t.split(" px").next().unwrap_or("").trim();
                    let hz_part = t.split(" px, ").nth(1).unwrap_or("");
                    let hz_f: f64 = hz_part.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(60.0);
                    let mode_str = format!("{res}@{:.0}Hz", hz_f.round());
                    if t.contains("current") {
                        info.current_mode = mode_str.clone();
                    }
                    if !info.modes.contains(&mode_str) && info.modes.len() < 12 {
                        info.modes.push(mode_str);
                    }
                }
            }
            if !info.output_name.is_empty() {
                return info;
            }
        }
    }

    // Fallback for Hyprland demo on host
    if let Ok(out) = Command::new("hyprctl").args(["monitors"]).stdout(Stdio::piped()).stderr(Stdio::null()).output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut info = DisplayInfo { backend: "hyprctl".into(), ..Default::default() };
            for line in text.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("Monitor ") {
                    info.output_name = rest.split_whitespace().next().unwrap_or("").to_string();
                } else if let Some(desc) = t.strip_prefix("description:") {
                    info.model = desc.trim().to_string();
                } else if t.contains('@') && t.contains(" at ") && info.current_mode.is_empty() {
                    let m = t.split(" at ").next().unwrap_or("").trim();
                    if let Some((res, hz)) = m.split_once('@') {
                        let hz_r = hz.parse::<f64>().map(|v| format!("{:.0}Hz", v.round())).unwrap_or_else(|_| hz.into());
                        info.current_mode = format!("{res}@{hz_r}");
                        info.modes.push(info.current_mode.clone());
                    }
                } else if let Some(sc) = t.strip_prefix("scale:") {
                    info.current_scale = sc.trim().to_string();
                }
            }
            if !info.output_name.is_empty() {
                return info;
            }
        }
    }

    DisplayInfo {
        output_name: "DRM-1".into(),
        model: "Primary Display".into(),
        current_mode: "Auto".into(),
        current_scale: "1.3333334".into(),
        modes: vec!["7680x2160@120Hz".into(), "5120x1440@120Hz".into(), "3840x2160@120Hz".into()],
        backend: "drm".into(),
    }
}

pub fn apply_display_scale(output: &str, mode: Option<&str>, scale: &str) -> Result<String, String> {
    if output.is_empty() {
        return Err("No active output detected".into());
    }
    let mut args = vec!["--output", output, "--scale", scale];
    if let Some(m) = mode {
        if !m.is_empty() && m != "Auto" {
            args.push("--mode");
            args.push(m);
        }
    }
    match Command::new("wlr-randr").args(&args).output() {
        Ok(o) if o.status.success() => Ok(format!("Applied scale {scale}× on {output}")),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            Err(if err.is_empty() { "wlr-randr failed".into() } else { err })
        }
        Err(_) => Err("wlr-randr unavailable (active on Ferrite labwc/Sway)".into()),
    }
}

#[derive(Clone, Debug, Default)]
pub struct SensorSnapshot {
    pub kernel_ver: String,
    pub os_name: String,
    pub cpu_model: String,
    pub cpu_cores: usize,
    pub cpu_freq_mhz: Option<u32>,
    pub cpu_watts: Option<f64>,
    pub mem_used_gb: f64,
    pub mem_total_gb: f64,
    pub uptime_str: String,
    pub pkg_temp_c: Option<f64>,
    pub max_core_temp_c: Option<f64>,
    pub nvme_temps: Vec<(String, f64)>,
    pub board_temps: Vec<(String, f64)>,
    pub fans: Vec<(String, u32)>,
    pub voltages: Vec<(String, f64)>,
}

pub struct RaplTracker {
    last_uj: Option<u64>,
    last_t: Option<Instant>,
}

impl RaplTracker {
    pub fn new() -> Self {
        Self { last_uj: None, last_t: None }
    }

    pub fn sample_watts(&mut self) -> Option<f64> {
        let paths = [
            "/sys/class/powercap/intel-rapl:0/energy_uj",
            "/sys/class/powercap/intel-rapl/intel-rapl:0/energy_uj",
        ];
        let uj = paths
            .iter()
            .find_map(|p| fs::read_to_string(p).ok()?.trim().parse::<u64>().ok())?;
        let now = Instant::now();
        let watts = match (self.last_uj, self.last_t) {
            (Some(prev_uj), Some(prev_t)) => {
                let dt = now.duration_since(prev_t).as_secs_f64();
                if dt >= 0.15 && uj >= prev_uj {
                    Some(((uj - prev_uj) as f64 / 1_000_000.0) / dt)
                } else {
                    None
                }
            }
            _ => None,
        };
        self.last_uj = Some(uj);
        self.last_t = Some(now);
        watts
    }
}

pub fn read_sensors(rapl: &mut RaplTracker) -> SensorSnapshot {
    let mut s = SensorSnapshot::default();

    // OS name
    if let Ok(os) = fs::read_to_string("/usr/lib/os-release")
        .or_else(|_| fs::read_to_string("/etc/os-release"))
    {
        for line in os.lines() {
            if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
                s.os_name = v.trim_matches('"').to_string();
                break;
            }
        }
    }
    if s.os_name.is_empty() {
        s.os_name = "Ferrite OS".into();
    }

    // Kernel version
    if let Ok(rel) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        s.kernel_ver = rel.trim().to_string();
    } else if let Ok(v) = fs::read_to_string("/proc/version") {
        s.kernel_ver = v.split_whitespace().take(3).collect::<Vec<_>>().join(" ");
    }

    // CPU model & count
    if let Ok(ci) = fs::read_to_string("/proc/cpuinfo") {
        for line in ci.lines() {
            if line.starts_with("processor") {
                s.cpu_cores += 1;
            } else if s.cpu_model.is_empty() && line.starts_with("model name") {
                if let Some((_, val)) = line.split_once(':') {
                    s.cpu_model = val.trim().to_string();
                }
            }
        }
    }

    // Live CPU frequency
    if let Ok(khz) = fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq") {
        if let Ok(v) = khz.trim().parse::<u64>() {
            s.cpu_freq_mhz = Some((v / 1000) as u32);
        }
    }

    // Intel RAPL package wattage
    s.cpu_watts = rapl.sample_watts();

    // Memory
    if let Ok(mi) = fs::read_to_string("/proc/meminfo") {
        let mut total_kb = 0u64;
        let mut avail_kb = 0u64;
        for line in mi.lines() {
            if let Some(r) = line.strip_prefix("MemTotal:") {
                total_kb = r.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
            } else if let Some(r) = line.strip_prefix("MemAvailable:") {
                avail_kb = r.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
            }
        }
        if total_kb > 0 {
            s.mem_total_gb = total_kb as f64 / (1024.0 * 1024.0);
            s.mem_used_gb = total_kb.saturating_sub(avail_kb) as f64 / (1024.0 * 1024.0);
        }
    }

    // Uptime
    if let Ok(up) = fs::read_to_string("/proc/uptime") {
        let secs = up.split_whitespace().next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) as u64;
        let days = secs / 86400;
        let hrs = (secs % 86400) / 3600;
        let mins = (secs % 3600) / 60;
        s.uptime_str = if days > 0 {
            format!("{days}d {hrs}h {mins}m")
        } else if hrs > 0 {
            format!("{hrs}h {mins}m")
        } else {
            format!("{mins}m {}s", secs % 60)
        };
    }

    // Walk /sys/class/hwmon/hwmon*
    if let Ok(rd) = fs::read_dir("/sys/class/hwmon") {
        let mut dirs: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for dir in dirs {
            let name = fs::read_to_string(dir.join("name")).unwrap_or_default().trim().to_string();
            match name.as_str() {
                "coretemp" => {
                    for i in 1..=32 {
                        let inp = dir.join(format!("temp{i}_input"));
                        if !Path::new(&inp).exists() { continue }
                        let Ok(mc) = fs::read_to_string(&inp).ok().and_then(|x| x.trim().parse::<i64>().ok()).ok_or(()) else {
                            continue;
                        };
                        let c = mc as f64 / 1000.0;
                        let lbl = fs::read_to_string(dir.join(format!("temp{i}_label")))
                            .unwrap_or_default()
                            .trim()
                            .to_string();
                        if lbl.contains("Package") || i == 1 {
                            s.pkg_temp_c = Some(c);
                        } else {
                            s.max_core_temp_c = Some(s.max_core_temp_c.map_or(c, |m| m.max(c)));
                        }
                    }
                }
                "nvme" => {
                    if let Ok(raw) = fs::read_to_string(dir.join("temp1_input")) {
                        if let Ok(mc) = raw.trim().parse::<i64>() {
                            let idx = s.nvme_temps.len();
                            s.nvme_temps.push((format!("NVMe {idx}"), mc as f64 / 1000.0));
                        }
                    }
                }
                n if n.starts_with("nct6") || n.starts_with("it87") => {
                    for i in 1..=10 {
                        let fin = dir.join(format!("fan{i}_input"));
                        if let Ok(raw) = fs::read_to_string(&fin) {
                            if let Ok(rpm) = raw.trim().parse::<u32>() {
                                if rpm > 0 {
                                    let lbl = fs::read_to_string(dir.join(format!("fan{i}_label")))
                                        .unwrap_or_else(|_| format!("Fan {i}"))
                                        .trim()
                                        .to_string();
                                    s.fans.push((lbl, rpm));
                                }
                            }
                        }
                    }
                    for i in 1..=8 {
                        let tin = dir.join(format!("temp{i}_input"));
                        if let Ok(raw) = fs::read_to_string(&tin) {
                            if let Ok(mc) = raw.trim().parse::<i64>() {
                                let c = mc as f64 / 1000.0;
                                if c > 5.0 && c < 120.0 {
                                    let lbl = fs::read_to_string(dir.join(format!("temp{i}_label")))
                                        .unwrap_or_else(|_| format!("Board {i}"))
                                        .trim()
                                        .to_string();
                                    s.board_temps.push((lbl, c));
                                }
                            }
                        }
                    }
                    for i in 0..=4 {
                        let vin = dir.join(format!("in{i}_input"));
                        if let Ok(raw) = fs::read_to_string(&vin) {
                            if let Ok(mv) = raw.trim().parse::<i64>() {
                                if mv > 200 {
                                    let lbl = fs::read_to_string(dir.join(format!("in{i}_label")))
                                        .unwrap_or_else(|_| format!("in{i}"))
                                        .trim()
                                        .to_string();
                                    s.voltages.push((lbl, mv as f64 / 1000.0));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    s
}
