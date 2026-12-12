//! `ferrite-yapyap` — Native Rust push-to-talk YapYap dictation daemon & CLI for Ferrite OS.
//!
//! Subcommands:
//!   ferrite-yapyap run                Run push-to-talk daemon (reads ~/.config/yapyap/config.toml)
//!   ferrite-yapyap check              Verify server, Wayland virtual keyboard, keyboards & ALSA mic
//!   ferrite-yapyap transcribe <file>  Transcribe a WAV file using the configured server
//!   ferrite-yapyap type <text...>     Inject text into the focused Wayland window
//!   ferrite-yapyap test-mic [secs]    Record from mic, print peak level & transcribe if server is up
//!   ferrite-yapyap init-config        Write default ~/.config/yapyap/config.toml if missing

mod api;
mod audio;
mod config;
mod evdev;
mod typer;

use crate::audio::{FerriteDucker, Recorder, list_capture_devices, record_fixed};
use crate::config::{Config, config_path, load_config, pid_path, save_config, write_status};
use crate::evdev::{ChordListener, list_matching_keyboards};
use crate::typer::WaylandTyper;

use std::env;
use std::ffi::c_int;
use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const MIN_RECORDING_SECS: f64 = 0.28;
const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn setsid() -> c_int;
}

extern "C" fn handle_signal(_sig: c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn read_live_pid(path: &std::path::Path) -> Option<i32> {
    let raw = fs::read_to_string(path).ok()?;
    let pid: i32 = raw.trim().parse().ok()?;
    if pid > 1 && unsafe { kill(pid, 0) } == 0 {
        Some(pid)
    } else {
        None
    }
}

fn local_server_pid_path() -> std::path::PathBuf {
    config::runtime_dir().join("ferrite-whisperd.pid")
}

fn dictation_data_dir() -> std::path::PathBuf {
    if let Ok(xdg) = env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return std::path::PathBuf::from(xdg).join("ferrite/dictation");
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/home/lxe".into());
    std::path::PathBuf::from(home).join(".local/share/ferrite/dictation")
}

fn find_local_whisperd(preferred_model: &str) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let home = env::var("HOME").unwrap_or_else(|_| "/home/lxe".into());
    let base = dictation_data_dir();
    let bin = [
        base.join("runtime/linux-x64-cuda/whisperd"),
        base.join("runtime/linux-x64-cpu/whisperd"),
        std::path::PathBuf::from(&home).join(".local/bin/whisperd"),
        std::path::PathBuf::from("/usr/local/bin/whisperd"),
        std::path::PathBuf::from("/usr/bin/whisperd"),
    ]
    .into_iter()
    .find(|p| p.is_file())?;

    let models_dir = base.join("models");
    if !preferred_model.is_empty() {
        let p = models_dir.join(format!("ggml-{preferred_model}.bin"));
        if p.is_file() {
            return Some((bin, p));
        }
    }
    let preferred = [
        "ggml-large-v3-turbo.bin",
        "ggml-large-v3-turbo-q8_0.bin",
        "ggml-large-v3-turbo-q5_0.bin",
        "ggml-small-q8_0.bin",
        "ggml-base-q8_0.bin",
    ];
    for m in preferred {
        let p = models_dir.join(m);
        if p.is_file() {
            return Some((bin, p));
        }
    }
    if let Ok(rd) = fs::read_dir(&models_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|ext| ext == "bin") {
                return Some((bin, p));
            }
        }
    }
    None
}

fn stop_pid_file(path: &std::path::Path) -> bool {
    let Some(pid) = read_live_pid(path) else {
        let _ = fs::remove_file(path);
        return false;
    };
    unsafe { kill(pid, SIGTERM) };
    for _ in 0..25 {
        if unsafe { kill(pid, 0) } != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    let _ = fs::remove_file(path);
    true
}

fn cmd_local_server(cfg: &Config, action: &str) -> i32 {
    let pid_file = local_server_pid_path();
    match action {
        "status" => {
            if let Some(pid) = read_live_pid(&pid_file) {
                println!("running pid={pid} port={}", cfg.local_server_port);
                0
            } else if let Some((bin, model)) = find_local_whisperd(&cfg.local_model) {
                println!("stopped available bin={} model={}", bin.display(), model.display());
                1
            } else {
                println!("unavailable");
                2
            }
        }
        "stop" => {
            stop_pid_file(&pid_file);
            println!("local whisperd stopped");
            0
        }
        "start" => {
            if let Some(pid) = read_live_pid(&pid_file) {
                println!("local whisperd already running (pid={pid})");
                return 0;
            }
            let Some((bin, model)) = find_local_whisperd(&cfg.local_model) else {
                eprintln!("no local whisperd runtime/model found under {}", dictation_data_dir().display());
                return 1;
            };
            let log_path = config::runtime_dir().join("ferrite-whisperd.log");
            let log_file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&log_path);
            let mut cmd = std::process::Command::new(&bin);
            let model_name = model
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("whisper")
                .trim_start_matches("ggml-");
            let device = if bin.to_string_lossy().contains("cuda") { "CUDA" } else { "CPU" };
            cmd.args([
                "--model-path",
                &model.to_string_lossy(),
                "--model-name",
                model_name,
                "--device",
                device,
                "--host",
                "127.0.0.1",
                "--port",
                &cfg.local_server_port.to_string(),
            ]);
            if !cfg.server_token.trim().is_empty() {
                cmd.env("WHISPERD_TOKEN", cfg.server_token.trim());
            }
            if let Ok(f) = log_file {
                if let Ok(f2) = f.try_clone() {
                    cmd.stdout(std::process::Stdio::from(f));
                    cmd.stderr(std::process::Stdio::from(f2));
                }
            }
            cmd.stdin(std::process::Stdio::null());
            unsafe {
                cmd.pre_exec(|| {
                    setsid();
                    Ok(())
                });
            }
            match cmd.spawn() {
                Ok(child) => {
                    let _ = fs::write(&pid_file, format!("{}\n", child.id()));
                    println!("started local whisperd (pid={}, port={})", child.id(), cfg.local_server_port);
                    0
                }
                Err(e) => {
                    eprintln!("failed to start whisperd: {e}");
                    1
                }
            }
        }
        _ => {
            eprintln!("usage: ferrite-yapyap local-server <start|stop|status>");
            2
        }
    }
}

fn cmd_daemon_start() -> i32 {
    ensure_wayland_env();
    let pf = pid_path();
    if let Some(pid) = read_live_pid(&pf) {
        println!("ferrite-yapyap already running (pid={pid})");
        return 0;
    }
    let exe = env::current_exe().unwrap_or_else(|_| {
        let home = env::var("HOME").unwrap_or_else(|_| "/home/lxe".into());
        std::path::PathBuf::from(home).join(".local/bin/ferrite-yapyap")
    });
    let log_path = config::runtime_dir().join("ferrite-yapyap.log");
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("run").stdin(std::process::Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            setsid();
            Ok(())
        });
    }
    if let Ok(f) = fs::OpenOptions::new().create(true).write(true).truncate(true).open(&log_path) {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(std::process::Stdio::from(f));
            cmd.stderr(std::process::Stdio::from(f2));
        }
    }
    match cmd.spawn() {
        Ok(child) => {
            let _ = fs::write(&pf, format!("{}\n", child.id()));
            println!("started ferrite-yapyap (pid={})", child.id());
            0
        }
        Err(e) => {
            eprintln!("failed to spawn ferrite-yapyap: {e}");
            1
        }
    }
}

fn cmd_daemon_stop() -> i32 {
    let pf = pid_path();
    stop_pid_file(&pf);
    write_status(false, false, false, "", "");
    println!("stopped ferrite-yapyap");
    0
}

fn cmd_daemon_status() -> i32 {
    let pf = pid_path();
    if let Some(pid) = read_live_pid(&pf) {
        let state = fs::read_to_string(config::state_path()).unwrap_or_default();
        println!("running pid={pid} {}", state.trim());
        0
    } else {
        println!("stopped");
        1
    }
}

fn ensure_wayland_env() {
    if env::var("WAYLAND_DISPLAY").ok().filter(|s| !s.is_empty()).is_some() {
        return;
    }
    let rt = config::runtime_dir();
    if let Ok(rd) = fs::read_dir(&rt) {
        let mut socks: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with("wayland-") && !n.ends_with(".lock") {
                    Some(n)
                } else {
                    None
                }
            })
            .collect();
        socks.sort();
        if let Some(first) = socks.first() {
            unsafe { env::set_var("WAYLAND_DISPLAY", first) };
        }
    }
}

fn cmd_check(cfg: &Config) -> i32 {
    ensure_wayland_env();
    let mut ok = true;
    println!("Config:   {}", config_path().display());
    println!("Hotkey:   {}", cfg.hotkey_chord.join(" + "));
    println!("Server:   {}", cfg.server_url);

    let kbds = list_matching_keyboards(&cfg.hotkey_chord);
    if kbds.is_empty() {
        println!("Keyboard: FAIL (no readable keyboard with chord keys; check 'input' group)");
        ok = false;
    } else {
        println!("Keyboard: OK ({} device(s): {})", kbds.len(), kbds[0].1);
    }

    if typer::check_available() {
        println!("Wayland:  OK (zwp_virtual_keyboard_manager_v1 available)");
    } else {
        println!("Wayland:  FAIL (cannot bind zwp_virtual_keyboard_manager_v1)");
        ok = false;
    }

    let mics = list_capture_devices();
    let target = if cfg.capture_target.is_empty() { "auto" } else { &cfg.capture_target };
    if mics.is_empty() {
        println!("Audio:    WARN (no ALSA capture devices found)");
    } else {
        println!("Audio:    OK (target={target}, {} capture device(s))", mics.len());
    }

    match api::check_server(&cfg.server_url, &cfg.server_token) {
        Ok((model, ms)) => println!("Server:   OK (model={model}, {ms} ms)"),
        Err(e) => {
            println!("Server:   FAIL ({e})");
            ok = false;
        }
    }
    if ok { 0 } else { 1 }
}

fn cmd_transcribe(cfg: &Config, path: &str) -> i32 {
    let wav = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error reading {path}: {e}");
            return 1;
        }
    };
    let mut streamed = false;
    let res = api::transcribe_wav(
        &cfg.server_url,
        &wav,
        &cfg.server_token,
        &cfg.server_language,
        &cfg.server_prompt,
        cfg.server_timeout_secs,
        true,
        |delta| {
            streamed = true;
            print!("{delta}");
            let _ = std::io::stdout().flush();
        },
    );
    match res {
        Ok(text) => {
            if streamed {
                println!();
            } else {
                println!("{text}");
            }
            0
        }
        Err(e) => {
            eprintln!("transcription failed: {e}");
            1
        }
    }
}

fn cmd_type(cfg: &Config, text: &str) -> i32 {
    ensure_wayland_env();
    match WaylandTyper::connect(cfg.output_burst_events, cfg.output_burst_pause_ms) {
        Ok(mut t) => match t.type_text(text) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("type error: {e}");
                1
            }
        },
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn cmd_test_mic(cfg: &Config, secs: f64) -> i32 {
    let dur = Duration::from_secs_f64(secs.clamp(0.5, 10.0));
    let res = record_fixed(&cfg.capture_target, dur);
    if let Some(err) = res.error {
        println!("ERROR|{err}");
        return 1;
    }
    let pct = (res.peak_level.sqrt() * 100.0).round().clamp(0.0, 100.0) as u32;
    let transcript = match api::transcribe_wav(
        &cfg.server_url,
        &res.wav,
        &cfg.server_token,
        &cfg.server_language,
        &cfg.server_prompt,
        cfg.server_timeout_secs.min(15),
        false,
        |_| {},
    ) {
        Ok(t) => t,
        Err(e) => format!("[server: {e}]"),
    };
    println!(
        "OK|device={}|dur={:.2}s|peak={}%|text={}",
        res.device_used,
        res.duration_secs,
        pct,
        transcript.replace('\n', " ")
    );
    0
}

fn cmd_run(cfg: Config) -> i32 {
    ensure_wayland_env();
    unsafe {
        signal(SIGINT, handle_signal);
        signal(SIGTERM, handle_signal);
    }

    let pid_file = pid_path();
    let _ = fs::write(&pid_file, format!("{}\n", std::process::id()));

    let mut listener = match ChordListener::new(&cfg.hotkey_chord) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[ferrite-yapyap] {e}");
            write_status(false, false, false, "", &e);
            let _ = fs::remove_file(&pid_file);
            return 1;
        }
    };

    let (tx, rx) = mpsc::channel::<Option<audio::RecordingResult>>();
    let worker_cfg = cfg.clone();
    let worker = thread::spawn(move || {
        let mut typer: Option<WaylandTyper> = if worker_cfg.output_mode == "type" {
            match WaylandTyper::connect(
                worker_cfg.output_burst_events,
                worker_cfg.output_burst_pause_ms,
            ) {
                Ok(t) => Some(t),
                Err(e) => {
                    eprintln!("[ferrite-yapyap] wayland virtual keyboard init failed: {e}");
                    None
                }
            }
        } else {
            None
        };

        while let Ok(Some(rec)) = rx.recv() {
            if let Some(err) = rec.error {
                eprintln!("[ferrite-yapyap] capture failed: {err}");
                write_status(true, false, false, "", &err);
                continue;
            }
            if rec.duration_secs < MIN_RECORDING_SECS || rec.wav.len() <= 44 {
                eprintln!("[ferrite-yapyap] ignored short {:.2}s tap", rec.duration_secs);
                write_status(true, false, false, "", "");
                continue;
            }

            write_status(true, false, true, "", "");
            let start = Instant::now();
            let mut streamed_any = false;
            let mut first_piece = true;
            let use_type = worker_cfg.output_mode == "type";

            if use_type && typer.is_none() {
                typer = WaylandTyper::connect(
                    worker_cfg.output_burst_events,
                    worker_cfg.output_burst_pause_ms,
                )
                .ok();
            }

            let result = api::transcribe_wav(
                &worker_cfg.server_url,
                &rec.wav,
                &worker_cfg.server_token,
                &worker_cfg.server_language,
                &worker_cfg.server_prompt,
                worker_cfg.server_timeout_secs,
                use_type,
                |piece| {
                    let text = if first_piece {
                        first_piece = false;
                        piece.trim_start()
                    } else {
                        piece
                    };
                    if text.is_empty() {
                        return;
                    }
                    streamed_any = true;
                    if let Some(t) = typer.as_mut() {
                        if t.type_text(text).is_err() {
                            // Reconnect once if compositor restarted
                            typer = WaylandTyper::connect(
                                worker_cfg.output_burst_events,
                                worker_cfg.output_burst_pause_ms,
                            )
                            .ok();
                            if let Some(t2) = typer.as_mut() {
                                let _ = t2.type_text(text);
                            }
                        }
                    }
                },
            );

            match result {
                Ok(text) => {
                    let clean = text.trim();
                    if !clean.is_empty() {
                        if use_type && !streamed_any {
                            if let Some(t) = typer.as_mut() {
                                if t.type_text(clean).is_err() {
                                    typer = WaylandTyper::connect(
                                        worker_cfg.output_burst_events,
                                        worker_cfg.output_burst_pause_ms,
                                    )
                                    .ok();
                                    if let Some(t2) = typer.as_mut() {
                                        let _ = t2.type_text(clean);
                                    }
                                }
                            }
                        } else if !use_type {
                            println!("{clean}");
                            let _ = std::io::stdout().flush();
                        }
                    }
                    eprintln!(
                        "[ferrite-yapyap] {:.1}s speech ({}) -> {} chars in {} ms",
                        rec.duration_secs,
                        rec.device_used,
                        clean.len(),
                        start.elapsed().as_millis()
                    );
                    write_status(true, false, false, clean, "");
                }
                Err(e) => {
                    eprintln!("[ferrite-yapyap] transcription error: {e}");
                    write_status(true, false, false, "", &e);
                }
            }
        }
    });

    let recorder = Arc::new(Mutex::new(Recorder::new(cfg.capture_target.clone())));
    let ducker = Arc::new(Mutex::new(FerriteDucker::new(
        cfg.ducking_enabled,
        cfg.ducking_volume,
    )));

    write_status(true, false, false, "", "");
    eprintln!(
        "[ferrite-yapyap] active: hold {} to dictate -> {}",
        cfg.hotkey_chord.join("+"),
        cfg.server_url
    );

    let rec_p = Arc::clone(&recorder);
    let duck_p = Arc::clone(&ducker);
    let rec_r = Arc::clone(&recorder);
    let duck_r = Arc::clone(&ducker);
    let tx_r = tx.clone();

    listener.run(
        || STOP_REQUESTED.load(Ordering::SeqCst),
        move || {
            if let Ok(mut d) = duck_p.lock() {
                d.duck();
            }
            if let Ok(mut r) = rec_p.lock() {
                r.start();
            }
            write_status(true, true, false, "", "");
            eprintln!("[ferrite-yapyap] recording...");
        },
        move || {
            let res = if let Ok(mut r) = rec_r.lock() {
                r.stop()
            } else {
                return;
            };
            if let Ok(mut d) = duck_r.lock() {
                d.restore();
            }
            write_status(true, false, false, "", "");
            let _ = tx_r.send(Some(res));
        },
    );

    if let Ok(mut r) = recorder.lock() {
        if r.is_recording() {
            let _ = r.stop();
        }
    }
    if let Ok(mut d) = ducker.lock() {
        d.restore();
    }
    let _ = tx.send(None);
    let _ = worker.join();
    write_status(false, false, false, "", "");
    let _ = fs::remove_file(&pid_file);
    0
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut cfg = load_config();
    if cfg.local_server_enabled {
        cfg.server_url = format!("http://127.0.0.1:{}", cfg.local_server_port);
    }
    let code = match args.first().map(String::as_str) {
        None | Some("run") => cmd_run(cfg),
        Some("start") => {
            if cfg.local_server_enabled {
                let _ = cmd_local_server(&cfg, "start");
            }
            cmd_daemon_start()
        }
        Some("stop") => {
            let _ = cmd_local_server(&cfg, "stop");
            cmd_daemon_stop()
        }
        Some("restart") => {
            let _ = cmd_local_server(&cfg, "stop");
            if cfg.local_server_enabled {
                let _ = cmd_local_server(&cfg, "start");
            }
            let _ = cmd_daemon_stop();
            cmd_daemon_start()
        }
        Some("status") => cmd_daemon_status(),
        Some("autostart") => {
            if cfg.local_server_enabled {
                let _ = cmd_local_server(&cfg, "start");
            }
            if cfg.autostart {
                cmd_daemon_start()
            } else {
                0
            }
        }
        Some("local-server") => {
            let action = args.get(1).map(String::as_str).unwrap_or("status");
            cmd_local_server(&cfg, action)
        }
        Some("check") => cmd_check(&cfg),
        Some("init-config") => {
            let path = config_path();
            if path.exists() {
                println!("Config already exists: {}", path.display());
                0
            } else {
                match save_config(&cfg) {
                    Ok(()) => {
                        println!("Created {}", path.display());
                        0
                    }
                    Err(e) => {
                        eprintln!("failed to write config: {e}");
                        1
                    }
                }
            }
        }
        Some("transcribe") => {
            if let Some(p) = args.get(1) {
                cmd_transcribe(&cfg, p)
            } else {
                eprintln!("usage: ferrite-yapyap transcribe <file.wav>");
                2
            }
        }
        Some("type") => {
            let text = args[1..].join(" ");
            cmd_type(&cfg, &text)
        }
        Some("test-mic") => {
            let secs = args.get(1).and_then(|s| s.parse::<f64>().ok()).unwrap_or(2.0);
            cmd_test_mic(&cfg, secs)
        }
        Some("-h" | "--help" | "help") => {
            println!(
                "ferrite-yapyap — Native Rust YapYap dictation client for Ferrite OS\n\
                 \n\
                 Usage:\n\
                   ferrite-yapyap run                        Run push-to-talk daemon in foreground\n\
                   ferrite-yapyap start|stop|restart|status  Control background daemon\n\
                   ferrite-yapyap local-server <start|stop|status>  Manage local CUDA whisperd\n\
                   ferrite-yapyap autostart                  Start enabled services on login\n\
                   ferrite-yapyap check                      Check server, Wayland VKB & mic\n\
                   ferrite-yapyap transcribe <wav>           Transcribe a WAV file\n\
                   ferrite-yapyap type <text>                Type text into the focused Wayland window\n\
                   ferrite-yapyap test-mic [secs]            Record & test mic + server\n\
                   ferrite-yapyap init-config                Create default ~/.config/yapyap/config.toml"
            );
            0
        }
        Some(other) => {
            eprintln!("unknown command: {other} (try --help)");
            2
        }
    };
    std::process::exit(code);
}
