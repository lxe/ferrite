//! Structured kernel boot logger and `fbcon` truecolor presentation layer.
#![deny(unsafe_code)]
//!
//! Design invariant:
//! - COM1 serial, `/proc/kmsg` (RAM log ring), `/var/log/ferrite-*.log`, and all
//!   automated QEMU tests receive 100% pure plain text (zero ANSI escape codes).
//! - The visual framebuffer console (`fbcon`) renders structured boot stages,
//!   monotonic timestamps, status pills (`OK`, `..`, `WARN`, `FAIL`), and
//!   domain-colored aligned subsystem columns matching Ferrite's Sway/foot
//!   palette (`#08050e` background, `#e5e0ef` foreground, `#f59fff` accent).
//! - High-volume low-level dumps (`ram:`, per-device `pci:` lines) stay in serial
//!   and `/proc/kmsg` but are collapsed on `fbcon` unless `ferrite.verbose` is set.
use alloc::{format, string::String};
use core::sync::atomic::{AtomicBool, Ordering};

static VERBOSE: AtomicBool = AtomicBool::new(false);
static QUIET: AtomicBool = AtomicBool::new(false);

pub fn init_from_cmdline(cmdline: &str) {
    let v = cmdline.split(' ').any(|a| a == "ferrite.verbose" || a == "verbose");
    let q = !v && cmdline.split(' ').any(|a| a == "quiet" || a == "ferrite.quiet");
    VERBOSE.store(v, Ordering::Release);
    QUIET.store(q, Ordering::Release);
}

#[inline]
pub fn is_verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

#[inline]
pub fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

// Truecolor ANSI helpers matched to Ferrite's Sway/foot theme (#08050e / #e5e0ef / #f59fff)
const RST: &str = "\x1b[0m";
const FG_TEXT: &str = "\x1b[38;2;229;224;239m";   // #e5e0ef main text
const FG_MUTED: &str = "\x1b[38;2;114;104;138m";  // #72688a timestamps / rules
const FG_ACCENT: &str = "\x1b[38;2;245;159;255m"; // #f59fff Ferrite pink accent
const FG_LAV: &str = "\x1b[38;2;196;181;253m";    // #c4b5fd core / ferrite
const FG_GREEN: &str = "\x1b[38;2;126;240;166m";  // #7ef0a6 OK / NVIDIA
const FG_AMBER: &str = "\x1b[38;2;255;209;128m";  // #ffd180 WARN / storage
const FG_RED: &str = "\x1b[38;2;255;107;138m";    // #ff6b8a FAIL / panic
const FG_CYAN: &str = "\x1b[38;2;124;231;240m";   // #7ce7f0 network / inet
const FG_BLUE: &str = "\x1b[38;2;141;180;255m";   // #8db4ff usb / audio

const BG_HDR: &str = "\x1b[48;2;22;16;36m";       // #161024 subtle header band
const BG_OK: &str = "\x1b[48;2;18;44;30m";        // subtle emerald pill
const BG_STEP: &str = "\x1b[48;2;42;18;48m";      // subtle magenta pill
const BG_WARN: &str = "\x1b[48;2;48;36;14m";      // subtle amber pill
const BG_FAIL: &str = "\x1b[48;2;54;16;26m";      // subtle crimson pill

/// Emit the Ferrite OS branded top header directly to `fbcon`.
pub fn format_banner(backend: &str, width: u32, height: u32, cols: u16, rows: u16) -> String {
    let w = (cols as usize).clamp(48, 100);
    let rule = "=".repeat(w.saturating_sub(2));
    let title = format!("  FERRITE OS  7.3.6-ferrite   |   Rust x86_64   |   {} {}x{} ({}x{})", backend, width, height, cols, rows);
    let pad = w.saturating_sub(2 + title.len());
    let spaces = " ".repeat(pad);
    format!(
        "\r\n {FG_ACCENT}{rule}{RST}\r\n {BG_HDR}{FG_ACCENT}  FERRITE OS{FG_TEXT}  7.3.6-ferrite   {FG_MUTED}|{FG_TEXT}   Rust x86_64   {FG_MUTED}|{FG_TEXT}   {FG_CYAN}{backend} {width}x{height}{FG_MUTED} ({cols}x{rows}){spaces}{RST}\r\n {FG_ACCENT}{rule}{RST}\r\n"
    )
}

/// Announce a major boot stage: plain text to serial/`kmsg`, structured section rule on `fbcon`.
pub fn stage(idx: u8, total: u8, title: &str) {
    crate::console::write_plain_and_styled(
        &format!("ferrite: [{idx}/{total}] {title}\n"),
        &format!(
            "\r\n  {FG_MUTED}--{RST} {BG_STEP}{FG_ACCENT} {idx}/{total} {RST} {FG_ACCENT}{title}{RST} {FG_MUTED}----------------------------------------------------{RST}\r\n"
        ),
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Badge {
    Ok,
    Step,
    Warn,
    Fail,
    Info,
}

fn infer_badge(subsys: &str, msg: &str) -> Badge {
    // Non-fatal Linux-only /dev/nvidia-caps sysfs capability notice in OpenRM
    if subsys == "NVRM" && msg.contains("RM Access Sys Cap") {
        return Badge::Info;
    }
    if msg.contains("FAILED")
        || msg.contains("ERROR")
        || msg.contains("PANIC")
        || msg.contains("failed")
        || msg.contains("Xid")
    {
        return Badge::Fail;
    }
    if msg.contains("WARNING")
        || msg.contains("WARN")
        || msg.contains("BLOCKLISTED")
        || msg.contains("link=down")
        || msg.contains("no active")
        || msg.contains("read-only")
        || msg.contains("skipped")
    {
        return Badge::Warn;
    }
    if msg.contains("READY")
        || msg.contains("-> true")
        || msg.contains("link=up")
        || msg.contains("configured ")
        || msg.contains("mounted root")
        || msg.contains("journal enabled")
        || msg.contains("writable")
        || msg.contains("loaded firmware")
        || msg.contains("enabled ")
        || msg.contains("online")
        || msg.contains("ready (")
        || subsys == "fb0"
        || subsys == "drm"
        || subsys == "nv_rs"
        || subsys == "nvme0" && msg.contains("I/O queue")
    {
        return Badge::Ok;
    }
    if msg.contains("probing")
        || msg.contains("calling ")
        || msg.contains("initializing")
        || msg.contains("starting")
        || msg.contains("Loading ")
        || msg.contains("detaching")
    {
        return Badge::Step;
    }
    Badge::Info
}

fn subsys_color(subsys: &str) -> &'static str {
    if subsys.starts_with("nvidia") || subsys == "NVRM" || subsys == "nv_rs" {
        FG_GREEN
    } else if subsys == "drm" || subsys == "fb0" {
        FG_ACCENT
    } else if subsys.starts_with("nvme") || subsys == "blk" || subsys == "ext4" || subsys == "fat32" {
        FG_AMBER
    } else if subsys == "igc" || subsys == "inet" || subsys.starts_with("virtio") || subsys == "nic" {
        FG_CYAN
    } else if subsys == "xhci" || subsys.starts_with("usb") || subsys == "hda" || subsys == "sound" {
        FG_BLUE
    } else {
        FG_LAV
    }
}

/// Suppress high-volume early memory/PCI dumps on `fbcon` unless `ferrite.verbose` is set
/// (they are always preserved verbatim in COM1 serial, `/proc/kmsg`, and `/var/log/`).
pub fn should_hide_on_fbcon(line: &str) -> bool {
    if is_verbose() {
        return false;
    }
    if is_quiet() {
        return true;
    }
    if line.starts_with("ram: 0x") {
        return true;
    }
    if line.starts_with("pci: 0000:") && line.contains(" class ") && !line.contains("BLOCKLISTED") {
        return true;
    }
    // Keep GPT partition list compact unless verbose (the mounted root line shows the active partition)
    if line.starts_with("blk: /dev/nvme0n1p") {
        return true;
    }
    false
}

/// Format a single plain kernel log line into a styled truecolor `fbcon` line.
/// Returns `None` if the line should be suppressed on `fbcon` (quiet mode).
pub fn render_fbcon_line(raw: &str) -> Option<String> {
    let line = raw.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return Some(String::from("\r\n"));
    }
    // Already styled (ANSI escape) or panic banner: pass cleanly
    if line.starts_with('\x1b') {
        return Some(format!("{line}\r\n"));
    }
    if line.starts_with("================") || line.starts_with("panicked at ") {
        return Some(format!("{FG_RED}{line}{RST}\r\n"));
    }
    if should_hide_on_fbcon(line) {
        return None;
    }

    let ns = crate::time::now();
    let secs = ns / 1_000_000_000;
    let ms = (ns % 1_000_000_000) / 1_000_000;

    // Parse "subsys: message" when prefix looks like a subsystem tag
    let (subsys, body) = match line.find(": ") {
        Some(i) if i > 0 && i <= 18 && !line[..i].contains('/') => (&line[..i], &line[i + 2..]),
        _ => ("kernel", line),
    };

    let badge = infer_badge(subsys, body);
    let badge_str = match badge {
        Badge::Ok => format!("{BG_OK}{FG_GREEN}  OK  {RST}"),
        Badge::Step => format!("{BG_STEP}{FG_ACCENT} .... {RST}"),
        Badge::Warn => format!("{BG_WARN}{FG_AMBER} WARN {RST}"),
        Badge::Fail => format!("{BG_FAIL}{FG_RED} FAIL {RST}"),
        Badge::Info => format!("{FG_MUTED}  --  {RST}"),
    };
    let scol = subsys_color(subsys);
    let body_col = match badge {
        Badge::Fail => FG_RED,
        Badge::Warn => FG_AMBER,
        _ => FG_TEXT,
    };

    Some(format!(
        " {FG_MUTED}[{secs:>3}.{ms:03}]{RST} {badge_str} {scol}{subsys:<15}{RST} {body_col}{body}{RST}\r\n"
    ))
}
