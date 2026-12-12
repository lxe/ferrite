//! `ferrite-settings` — Unified GTK3 System Settings for Ferrite OS.
//!
//! Styled with Ferrite-Dark's OKLCH hue-268 Obsidian palette:
//! 240 px `#101218` navigation rail with live search (`/`) + symbolic icons,
//! `#15171d` cardless content pane with hairline-divided setting rows,
//! monochrome porcelain controls, and live kernel/ALSA/labwc/hwmon integration.

mod audio;
mod gtk;
mod input;
mod system;
mod yapyap;

use audio::{CardInfo, PcmDevice, VolumeState};
use gtk::*;
use input::InputSettings;
use std::env;
use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use system::{DisplayInfo, RaplTracker};
use yapyap::{DownloadProgress, YapYapConfig};

const THEME_CSS: &str = include_str!("../../rootfs/theme/gtk-3.0/gtk.css");

const APP_CSS: &str = r#"
window.ferrite-settings {
  background-color: transparent;
}

.sh-right-pane {
  background-color: #15171d;
}

.sh-drag-pill {
  min-width: 36px;
  min-height: 4px;
  border-radius: 9999px;
  background-color: rgba(255, 255, 255, 0.14);
}

.sh-drag-pill:hover {
  background-color: rgba(255, 255, 255, 0.26);
}

.sh-shortcut-key {
  padding: 3px 9px 4px 9px;
  border-radius: 7px;
  background-color: #101218;
  border: 1px solid rgba(255, 255, 255, 0.09);
  color: #c6c9d0;
  font-size: 12px;
  font-weight: 500;
}

.sh-about-hero {
  padding: 20px 22px;
  margin-bottom: 18px;
}

.sh-about-name {
  color: #eef0f5;
  font-size: 20px;
  font-weight: 600;
}

.sh-about-sub {
  color: #8e929c;
  font-size: 13px;
}

.sh-rail {
  background-color: #101218;
  border-right: 1px solid rgba(255, 255, 255, 0.055);
}

.sh-search-wrap {
  margin: 0;
  padding: 0 8px 0 10px;
  min-height: 36px;
}

.sh-search-wrap entry {
  border: none;
  background-color: transparent;
  box-shadow: none;
  min-height: 32px;
  padding: 0 6px;
  font-size: 13px;
}

.sh-search-wrap entry:focus {
  border: none;
  background-color: transparent;
  box-shadow: none;
}

.sh-keycap {
  min-width: 22px;
  min-height: 22px;
  padding: 0 6px;
  border-radius: 6px;
  background-color: rgba(255, 255, 255, 0.06);
  color: #646770;
  font-size: 11px;
  font-weight: 600;
}

.sh-search-clear {
  min-width: 22px;
  min-height: 22px;
  padding: 0;
  border-radius: 9999px;
  color: #8e929c;
}

.sh-search-clear:hover {
  color: #eef0f5;
  background-color: rgba(255, 255, 255, 0.08);
}

list.sh-nav-list > row.sh-nav-sec-row,
list.sh-nav-list > row.sh-nav-sec-row:hover {
  padding: 0;
  margin: 0;
  background-color: transparent;
  background-image: none;
  border: none;
}

.sh-nav-section {
  color: #646770;
  font-size: 11.5px;
  font-weight: 500;
  margin: 14px 10px 6px 10px;
}

.sh-nav-list,
list.sh-nav-list {
  padding: 0 12px;
  background-color: transparent;
}

list.sh-nav-list > row.sh-nav-row,
list.sh-nav-list > row.sh-nav-row:hover,
list.sh-nav-list > row.sh-nav-row:selected,
list.sh-nav-list > row.sh-nav-row:selected:hover,
list.sh-nav-list > row.sh-nav-row:selected:focus {
  padding: 0;
  margin: 0;
  border: none;
  border-radius: 0;
  background-color: transparent;
  background-image: none;
  box-shadow: none;
  color: #eef0f5;
}

.sh-nav-item {
  min-height: 36px;
  padding: 0 10px;
}

.sh-nav-icon {
  color: #8e929c;
}

.sh-nav-row:selected .sh-nav-icon {
  color: #eef0f5;
}

.sh-nav-label {
  color: #8e929c;
  font-size: 13.5px;
  font-weight: 400;
}

.sh-nav-row:hover .sh-nav-label {
  color: #c6c9d0;
}

.sh-nav-row:selected .sh-nav-label {
  color: #eef0f5;
  font-weight: 500;
}

.sh-rail-footer {
  min-height: 56px;
  padding: 0 18px;
  background-color: #101218;
  border-top: 1px solid rgba(255, 255, 255, 0.055);
}

.sh-brand-title {
  color: #c6c9d0;
  font-size: 12.5px;
  font-weight: 600;
}

.sh-brand-sub {
  color: #646770;
  font-size: 11px;
}

.sh-pane-header {
  padding: 18px 26px 12px 32px;
  background-color: #15171d;
}

.sh-pane-title {
  color: #eef0f5;
  font-size: 19px;
  font-weight: 600;
}

.sh-close-btn {
  min-width: 30px;
  min-height: 30px;
  padding: 0;
  border-radius: 8px;
}

.sh-close-btn:hover {
  background-color: rgba(244, 63, 94, 0.80);
  color: #ffffff;
}

.sh-pane-body {
  padding: 4px 32px 10px 32px;
}

.sh-group {
  margin-bottom: 18px;
}

.sh-group-title {
  color: #8e929c;
  font-size: 12.5px;
  font-weight: 500;
  margin-bottom: 8px;
}

.sh-row {
  padding: 13px 0;
  border-top: 1px solid rgba(255, 255, 255, 0.055);
}

.sh-row-title {
  color: #eef0f5;
  font-size: 14px;
  font-weight: 500;
}

.sh-row-subtitle {
  color: #8e929c;
  font-size: 12.5px;
  font-weight: 400;
}

.sh-value-mono {
  color: #eef0f5;
  font-size: 13px;
  font-weight: 500;
}

.sh-value-muted {
  color: #8e929c;
  font-size: 13px;
}

.sh-text-muted-sm {
  color: #8e929c;
  font-size: 12.5px;
  font-weight: 500;
}

.sh-text-success {
  color: #34d399;
  font-size: 12.5px;
  font-weight: 500;
}

.sh-text-danger {
  color: #fb7185;
  font-size: 12.5px;
  font-weight: 500;
}

.sh-mute-btn {
  min-width: 30px;
  min-height: 30px;
  padding: 0;
  border-radius: 7px;
  color: #c6c9d0;
}

.sh-mute-btn.muted {
  color: #fb7185;
}

.sh-pill {
  border-radius: 9999px;
  padding: 3px 11px 5px 11px;
  font-size: 11.5px;
  font-weight: 500;
}

.sh-pill-neutral {
  background-color: rgba(255, 255, 255, 0.07);
  color: #c6c9d0;
}

.sh-pill-success {
  background-color: rgba(16, 185, 129, 0.15);
  color: #6ee7b7;
}

.sh-pill-warn {
  background-color: rgba(245, 158, 11, 0.15);
  color: #fcd34d;
}

.sh-pill-danger {
  background-color: rgba(244, 63, 94, 0.16);
  color: #fda4af;
}

.sh-pill-info {
  background-color: rgba(96, 165, 250, 0.16);
  color: #93c5fd;
}

.sh-meter-box {
  padding: 12px 0;
  border-top: 1px solid rgba(255, 255, 255, 0.055);
}

.sh-meter-inline {
  padding: 2px 0 10px 0;
}

.sh-status-bar {
  min-height: 56px;
  padding: 0 28px 0 32px;
  background-color: #101218;
  border-top: 1px solid rgba(255, 255, 255, 0.055);
}

.sh-seg-track {
  min-height: 34px;
  padding: 3px;
}

button.sh-seg-btn {
  min-height: 28px;
  padding: 2px 12px;
  border: none;
  border-radius: 7px;
  background-color: transparent;
  background-image: none;
  box-shadow: none;
  color: #8e929c;
  font-size: 13px;
  font-weight: 500;
}

button.sh-seg-btn:hover {
  color: #c6c9d0;
  background-color: rgba(255, 255, 255, 0.04);
}

button.sh-seg-btn.seg-active,
button.sh-seg-btn.seg-active:hover {
  background-color: #252934;
  color: #eef0f5;
  box-shadow: 0 1px 2px rgba(0, 0, 0, 0.30), inset 0 1px 0 rgba(255, 255, 255, 0.09);
}

.sh-status-text {
  color: #8e929c;
  font-size: 12px;
}

.sh-sq,
.sh-sq:hover,
.sh-sq:active,
.sh-sq:checked,
.sh-sq:focus,
button.sh-sq,
button.sh-sq:hover,
button.sh-sq:active,
button.sh-sq:checked,
button.sh-sq.suggested-action,
button.sh-sq.suggested-action:hover,
button.sh-sq.suggested-action:active,
button.sh-sq.destructive-action,
button.sh-sq.destructive-action:hover {
  background-color: transparent;
  background-image: none;
  border-color: transparent;
  box-shadow: none;
}

button.sh-sq {
  min-height: 32px;
  padding: 5px 14px;
  border: none;
  color: #eef0f5;
}

button.sh-sq.suggested-action {
  min-height: 28px;
  padding: 3px 14px;
  font-size: 13px;
  font-weight: 500;
  color: #eef0f5;
}

button.sh-sq.suggested-action:hover {
  color: #ffffff;
}

button.sh-sq.destructive-action {
  color: #fda4af;
}

button.sh-sq.destructive-action:hover {
  color: #fecdd3;
}

button.sh-chord-btn.recording {
  color: #c7d2fe;
}

.sh-device-row {
  padding: 10px 0;
  border-top: 1px solid rgba(255, 255, 255, 0.055);
}

.sh-stepper {
  min-height: 32px;
}

.sh-stepper button {
  min-width: 30px;
  min-height: 30px;
  padding: 0;
  border: none;
  border-radius: 0;
  background-color: transparent;
  box-shadow: none;
  outline: none;
  color: #8e929c;
}

.sh-stepper button:hover {
  background-color: rgba(255, 255, 255, 0.06);
  color: #eef0f5;
}

.sh-stepper button.step-minus {
  border-right: 1px solid rgba(255, 255, 255, 0.06);
  border-radius: 7px 0 0 7px;
}

.sh-stepper button.step-plus {
  border-left: 1px solid rgba(255, 255, 255, 0.06);
  border-radius: 0 7px 7px 0;
}

.sh-stepper entry,
.sh-stepper entry:focus {
  min-height: 28px;
  min-width: 42px;
  padding: 0 2px 0 8px;
  border: none;
  border-radius: 0;
  background-color: transparent;
  box-shadow: none;
  outline: none;
  color: #eef0f5;
  font-size: 13px;
  font-weight: 500;
}

.sh-stepper-unit {
  padding: 2px 10px 0 2px;
  color: #646770;
  font-size: 12px;
}

.sh-chord-btn {
  min-height: 32px;
  padding: 4px 12px;
  color: #eef0f5;
}

.sh-bento-card {
  padding: 16px 18px;
}

.sh-bento-label {
  color: #8e929c;
  font-size: 12px;
  font-weight: 500;
}

.sh-bento-metric {
  color: #eef0f5;
  font-size: 24px;
  font-weight: 600;
  margin-top: 6px;
  margin-bottom: 4px;
}

.sh-bento-sub {
  color: #8e929c;
  font-size: 12px;
  margin-top: 4px;
}

.sh-bento-bar trough {
  min-height: 5px;
  border-radius: 9999px;
  background-color: rgba(255, 255, 255, 0.08);
}

.sh-bento-bar progress {
  min-height: 5px;
  border-radius: 9999px;
  background-color: #34d399;
}

.sh-bento-bar.bar-info progress {
  background-color: #60a5fa;
}

.sh-bento-bar.bar-warn progress {
  background-color: #fbbf24;
}

.sh-bento-bar.bar-danger progress {
  background-color: #fb7185;
}

.sh-bento-kv-row {
  padding: 6px 0;
  border-top: 1px solid rgba(255, 255, 255, 0.05);
}
"#;

#[derive(Clone, Copy)]
struct NavPage {
    id: &'static str,
    title: &'static str,
    icon: &'static str,
    section: &'static str,
    keywords: &'static str,
}

const PAGES: &[NavPage] = &[
    NavPage {
        id: "sound",
        title: "Sound",
        icon: "ferrite-sound-symbolic",
        section: "Desktop",
        keywords: "sound audio volume mute speaker output microphone mic input alsa mixer",
    },
    NavPage {
        id: "dictation",
        title: "Dictation",
        icon: "ferrite-mic-symbolic",
        section: "Desktop",
        keywords: "dictation yapyap voice speech whisper server token hotkey ducking",
    },
    NavPage {
        id: "keyboard",
        title: "Keyboard",
        icon: "ferrite-keyboard-symbolic",
        section: "Desktop",
        keywords: "keyboard layout caps lock repeat rate delay numlock swap alt super xkb",
    },
    NavPage {
        id: "mouse",
        title: "Mouse",
        icon: "ferrite-mouse-symbolic",
        section: "Desktop",
        keywords: "mouse pointer acceleration flat adaptive speed scroll natural libinput",
    },
    NavPage {
        id: "shortcuts",
        title: "Shortcuts",
        icon: "ferrite-shortcuts-symbolic",
        section: "Desktop",
        keywords: "shortcuts keybindings hotkeys keys super alt tab snap close terminal launcher",
    },
    NavPage {
        id: "display",
        title: "Display",
        icon: "ferrite-display-symbolic",
        section: "System",
        keywords: "display monitor resolution scale hidpi fractional refresh wlr-randr",
    },
    NavPage {
        id: "sensors",
        title: "Sensors",
        icon: "ferrite-sensors-symbolic",
        section: "System",
        keywords: "sensors temperature cpu fan wattage rapl nvme memory thermal telemetry",
    },
    NavPage {
        id: "about",
        title: "About",
        icon: "ferrite-info-symbolic",
        section: "System",
        keywords: "about system os kernel processor cpu uptime ferrite version",
    },
];

struct StepperState {
    val: i32,
    min: i32,
    max: i32,
    step: i32,
    entry: *mut c_void,
}

impl StepperState {
    fn sync_from_entry(&mut self) {
        let raw = get_entry_text(self.entry);
        if let Ok(parsed) = raw.trim().parse::<i32>() {
            self.val = parsed.clamp(self.min, self.max);
        }
        set_entry_text(self.entry, &self.val.to_string());
    }
    fn value(&mut self) -> i32 {
        self.sync_from_entry();
        self.val
    }
    fn bump(&mut self, delta: i32) {
        self.sync_from_entry();
        self.val = (self.val + delta).clamp(self.min, self.max);
        set_entry_text(self.entry, &self.val.to_string());
    }
}

fn make_stepper(initial: i32, min: i32, max: i32, step: i32, unit: &'static str) -> (*mut c_void, *mut StepperState) {
    unsafe {
        let ebox = gtk_event_box_new();
        gtk_event_box_set_visible_window(ebox, 0);
        gtk_widget_add_events(ebox, GDK_SCROLL_MASK | GDK_SMOOTH_SCROLL_MASK);

        let box_w = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 0);
        add_class(box_w, "sh-stepper");
        attach_squircle(box_w, SquircleKind::Inset);
        gtk_widget_set_size_request(box_w, 156, 34);

        let btn_minus = make_icon_button("ferrite-minus-symbolic", "", None);
        add_class(btn_minus, "step-minus");

        let entry = gtk_entry_new();
        gtk_entry_set_width_chars(entry, 4);
        gtk_entry_set_alignment(entry, 1.0);
        gtk_widget_set_valign(entry, GTK_ALIGN_BASELINE);
        set_entry_text(entry, &initial.clamp(min, max).to_string());
        gtk_widget_add_events(entry, GDK_SCROLL_MASK | GDK_SMOOTH_SCROLL_MASK);

        let unit_lbl = make_label(unit, "sh-stepper-unit");
        gtk_widget_set_size_request(unit_lbl, 28, -1);
        gtk_widget_set_valign(unit_lbl, GTK_ALIGN_BASELINE);

        let btn_plus = make_icon_button("ferrite-plus-symbolic", "", None);
        add_class(btn_plus, "step-plus");

        gtk_box_pack_start(box_w, btn_minus, 0, 0, 0);
        gtk_box_pack_start(box_w, entry, 1, 1, 0);
        gtk_box_pack_start(box_w, unit_lbl, 0, 0, 0);
        gtk_box_pack_start(box_w, btn_plus, 0, 0, 0);
        gtk_container_add(ebox, box_w);

        let st = Box::into_raw(Box::new(StepperState {
            val: initial.clamp(min, max),
            min,
            max,
            step,
            entry,
        }));
        connect(btn_minus, "clicked", on_stepper_minus as *const c_void, st as *mut c_void);
        connect(btn_plus, "clicked", on_stepper_plus as *const c_void, st as *mut c_void);
        connect(entry, "activate", on_stepper_commit as *const c_void, st as *mut c_void);
        connect(entry, "focus-out-event", on_stepper_focus_out as *const c_void, st as *mut c_void);
        connect(entry, "scroll-event", on_stepper_scroll as *const c_void, st as *mut c_void);
        connect(ebox, "scroll-event", on_stepper_scroll as *const c_void, st as *mut c_void);
        (ebox, st)
    }
}

extern "C" fn on_stepper_minus(_btn: *mut c_void, data: *mut c_void) {
    let st = unsafe { &mut *(data as *mut StepperState) };
    st.bump(-st.step);
}

extern "C" fn on_stepper_plus(_btn: *mut c_void, data: *mut c_void) {
    let st = unsafe { &mut *(data as *mut StepperState) };
    st.bump(st.step);
}

extern "C" fn on_stepper_commit(_entry: *mut c_void, data: *mut c_void) {
    let st = unsafe { &mut *(data as *mut StepperState) };
    st.sync_from_entry();
}

extern "C" fn on_stepper_focus_out(_entry: *mut c_void, _ev: *mut c_void, data: *mut c_void) -> c_int {
    let st = unsafe { &mut *(data as *mut StepperState) };
    st.sync_from_entry();
    0
}

extern "C" fn on_stepper_scroll(_w: *mut c_void, ev: *mut GdkEventScroll, data: *mut c_void) -> c_int {
    let st = unsafe { &mut *(data as *mut StepperState) };
    let e = unsafe { &*ev };
    match e.direction {
        GDK_SCROLL_UP => { st.bump(st.step); 1 }
        GDK_SCROLL_DOWN => { st.bump(-st.step); 1 }
        GDK_SCROLL_SMOOTH => {
            if e.delta_y < -0.05 { st.bump(st.step); 1 }
            else if e.delta_y > 0.05 { st.bump(-st.step); 1 }
            else { 0 }
        }
        _ => 0,
    }
}

struct NavEntry {
    page: NavPage,
    row: *mut c_void,
}

struct App {
    window: *mut c_void,
    search_entry: *mut c_void,
    search_keycap: *mut c_void,
    search_clear_btn: *mut c_void,
    nav_list: *mut c_void,
    nav_entries: Vec<NavEntry>,
    stack: *mut c_void,
    pane_title: *mut c_void,
    footer_bar: *mut c_void,
    status_label: *mut c_void,
    active_page: &'static str,

    updating_ui: bool,

    // Sound widgets & state
    vol_scale: *mut c_void,
    vol_val_lbl: *mut c_void,
    mute_btn: *mut c_void,
    out_combo: *mut c_void,
    in_combo: *mut c_void,
    chime_btn: *mut c_void,
    mic_test_btn: *mut c_void,
    mic_bar: *mut c_void,
    mic_pct_lbl: *mut c_void,
    mic_err_lbl: *mut c_void,

    cards: Vec<CardInfo>,
    outputs: Vec<PcmDevice>,
    inputs: Vec<PcmDevice>,
    mix_card: Option<u32>,
    vol: VolumeState,
    target_is_auto: bool,
    target: Option<(u32, u32)>,
    capture_target: Option<(u32, u32)>,
    last_out_sig: String,
    last_in_sig: String,
    playing_chime: Arc<AtomicBool>,
    mic_stop: Option<Arc<AtomicBool>>,
    mic_hear: Arc<AtomicBool>,
    mic_level_milli: Arc<AtomicU32>,
    mic_status: Arc<Mutex<String>>,

    // Dictation (YapYap) widgets & state
    yy_cfg: YapYapConfig,
    yy_state_pill: *mut c_void,
    yy_daemon_sw: *mut c_void,
    yy_autostart_sw: *mut c_void,
    yy_url_entry: *mut c_void,
    yy_token_entry: *mut c_void,
    yy_test_btn: *mut c_void,
    yy_test_lbl: *mut c_void,
    yy_seg_remote: *mut c_void,
    yy_seg_local: *mut c_void,
    yy_remote_box: *mut c_void,
    yy_local_box: *mut c_void,
    yy_local_model_combo: *mut c_void,
    yy_local_status_lbl: *mut c_void,
    yy_local_dl_btn: *mut c_void,
    yy_local_dl_bar: *mut c_void,
    yy_dl_prog: Arc<Mutex<DownloadProgress>>,
    yy_chord_btn: *mut c_void,
    yy_chord_recording: bool,
    yy_chord_held: Vec<String>,
    yy_chord_captured: Vec<String>,
    yy_mic_combo: *mut c_void,
    yy_mode_combo: *mut c_void,
    yy_duck_sw: *mut c_void,
    yy_duck_scale: *mut c_void,
    yy_duck_val_lbl: *mut c_void,
    yy_last_lbl: *mut c_void,
    yy_testing: Arc<AtomicBool>,
    yy_test_result: Arc<Mutex<Option<(bool, String)>>>,

    // Keyboard & Mouse widgets & state
    inp: InputSettings,
    kb_layout_combo: *mut c_void,
    kb_variant_combo: *mut c_void,
    kb_caps_combo: *mut c_void,
    kb_swap_win_sw: *mut c_void,
    kb_swap_ctl_sw: *mut c_void,
    kb_rate_step: *mut StepperState,
    kb_delay_step: *mut StepperState,
    kb_numlock_sw: *mut c_void,

    ms_accel_combo: *mut c_void,
    ms_speed_scale: *mut c_void,
    ms_speed_lbl: *mut c_void,
    ms_scroll_scale: *mut c_void,
    ms_scroll_lbl: *mut c_void,
    ms_natural_sw: *mut c_void,
    ms_left_sw: *mut c_void,
    ms_middle_sw: *mut c_void,
    ms_dblclick_step: *mut StepperState,

    // Display widgets & state
    disp: DisplayInfo,
    disp_mode_combo: *mut c_void,
    disp_scale_combo: *mut c_void,

    // System & Sensors widgets & state
    rapl: RaplTracker,
    sys_os_lbl: *mut c_void,
    sys_kernel_lbl: *mut c_void,
    sys_cpu_lbl: *mut c_void,
    sys_uptime_lbl: *mut c_void,
    bento_temp_val: *mut c_void,
    bento_temp_sub: *mut c_void,
    bento_temp_bar: *mut c_void,
    bento_pwr_val: *mut c_void,
    bento_pwr_sub: *mut c_void,
    bento_pwr_bar: *mut c_void,
    bento_mem_val: *mut c_void,
    bento_mem_sub: *mut c_void,
    bento_mem_bar: *mut c_void,
    bento_nvme_val: *mut c_void,
    bento_nvme_sub: *mut c_void,
    bento_nvme_bar: *mut c_void,
    bento_board_card: *mut c_void,
    bento_board_box: *mut c_void,
}

fn set_status(app: &App, msg: &str) {
    set_label(app.status_label, msg);
}

fn set_pill(w: *mut c_void, text: &str, variant: &str) {
    set_label(w, text);
    for c in ["sh-pill-neutral", "sh-pill-success", "sh-pill-warn", "sh-pill-danger", "sh-pill-info"] {
        remove_class(w, c);
    }
    add_class(w, variant);
}

fn page_has_save_cta(page_id: &str) -> bool {
    matches!(page_id, "dictation" | "keyboard" | "mouse" | "display")
}

fn update_footer_cta(app: &mut App, page_id: &'static str) {
    app.active_page = page_id;
    unsafe {
        gtk_widget_set_visible(app.footer_bar, if page_has_save_cta(page_id) { 1 } else { 0 });
    }
}

fn select_page(app: &mut App, page_id: &str) {
    let target = match page_id {
        "input" => "keyboard",
        "yapyap" => "dictation",
        "system" => "sensors",
        other => other,
    };
    if let Some(page) = app.nav_entries.iter().find(|e| e.page.id == target).map(|e| (e.page, e.row)) {
        let id_c = cstr(page.0.id);
        unsafe {
            gtk_list_box_select_row(app.nav_list, page.1);
            gtk_stack_set_visible_child_name(app.stack, id_c.as_ptr());
        }
        set_label(app.pane_title, page.0.title);
        update_footer_cta(app, page.0.id);
    }
}

// ---------------- Sound Logic ----------------

fn stop_mic(app: &mut App) {
    if let Some(flag) = app.mic_stop.take() {
        flag.store(true, Ordering::Release);
    }
    app.mic_level_milli.store(0, Ordering::Release);
    if let Ok(mut s) = app.mic_status.lock() {
        s.clear();
    }
    set_icon_btn_label(app.mic_test_btn, "Test Microphone");
    remove_class(app.mic_test_btn, "destructive-action");
}

fn start_mic(app: &mut App) {
    let Some((card, dev)) = app.capture_target else {
        set_status(app, "No microphone capture device detected");
        return;
    };
    stop_mic(app);
    let stop = Arc::new(AtomicBool::new(false));
    app.mic_stop = Some(stop.clone());
    if let Ok(mut s) = app.mic_status.lock() {
        *s = format!("Opening hw:{card},{dev}...");
    }
    set_icon_btn_label(app.mic_test_btn, "Stop Test");
    add_class(app.mic_test_btn, "destructive-action");
    audio::spawn_mic_monitor(
        card,
        dev,
        stop,
        app.mic_hear.clone(),
        app.mic_level_milli.clone(),
        app.mic_status.clone(),
    );
}

fn refresh_sound(app: &mut App) {
    app.cards = audio::parse_cards();
    let (outs, ins) = audio::parse_pcm_devices(&app.cards);
    app.outputs = outs;
    app.inputs = ins;
    app.mix_card = app.cards.iter().find(|c| c.driver == "FerriteMix").map(|c| c.number);

    let (is_auto, target) = audio::read_mix_target();
    app.target_is_auto = is_auto;
    app.target = target;
    app.capture_target = audio::read_asound_capture_target()
        .filter(|&(c, d)| app.inputs.iter().any(|i| i.card == c && i.device == d))
        .or_else(|| app.inputs.first().map(|i| (i.card, i.device)));
    app.vol = audio::read_volume_state(app.mix_card);

    // Rebuild output dropdown only when devices/target change
    let mut out_sig = format!("a={is_auto}:{target:?}|");
    for o in &app.outputs {
        out_sig.push_str(&format!("{}:{}:{}|", o.spec(), o.card_name, o.pcm_name));
    }
    if out_sig != app.last_out_sig {
        app.last_out_sig = out_sig;
        app.updating_ui = true;
        unsafe { gtk_combo_box_text_remove_all(app.out_combo) };
        let auto_txt = match app.target {
            Some((tc, td)) => app
                .outputs
                .iter()
                .find(|o| o.card == tc && o.device == td)
                .map(|o| format!("Auto — {}", o.card_name))
                .unwrap_or_else(|| format!("Auto (hw:{tc},{td})")),
            None => "Auto (Best Available)".into(),
        };
        combo_append(app.out_combo, "auto", &auto_txt);
        for o in &app.outputs {
            combo_append(app.out_combo, &o.spec(), &o.display_label());
        }
        if app.target_is_auto {
            set_combo_id(app.out_combo, "auto");
        } else if let Some((tc, td)) = app.target {
            set_combo_id(app.out_combo, &format!("{tc},{td}"));
        }
        app.updating_ui = false;
    }

    // Rebuild input & yapyap mic dropdowns when devices change
    let mut in_sig = format!("c={:?}|", app.capture_target);
    for i in &app.inputs {
        in_sig.push_str(&format!("{}:{}:{}|", i.spec(), i.card_name, i.pcm_name));
    }
    if in_sig != app.last_in_sig {
        app.last_in_sig = in_sig;
        app.updating_ui = true;
        unsafe {
            gtk_combo_box_text_remove_all(app.in_combo);
            gtk_combo_box_text_remove_all(app.yy_mic_combo);
        }
        combo_append(app.yy_mic_combo, "", "System default");
        for i in &app.inputs {
            let short = format!("{} [hw:{}]", i.card_name, i.spec());
            combo_append(app.in_combo, &i.spec(), &short);
            combo_append(app.yy_mic_combo, &format!("hw:{}", i.spec()), &short);
        }
        if let Some((cc, cd)) = app.capture_target {
            set_combo_id(app.in_combo, &format!("{cc},{cd}"));
        } else {
            combo_append(app.in_combo, "none", "No microphones detected");
            set_combo_id(app.in_combo, "none");
        }
        set_combo_id(app.yy_mic_combo, &app.yy_cfg.capture_target);
        app.updating_ui = false;
    }

    // Sync volume controls
    app.updating_ui = true;
    unsafe {
        gtk_widget_set_sensitive(app.vol_scale, if app.vol.available { 1 } else { 0 });
        gtk_widget_set_sensitive(app.mute_btn, if app.vol.available { 1 } else { 0 });
        gtk_range_set_value(app.vol_scale, app.vol.pct as f64);
        let icon_name = if app.vol.muted || app.vol.pct == 0 {
            "ferrite-sound-muted-symbolic"
        } else {
            "ferrite-sound-symbolic"
        };
        gtk_button_set_image(app.mute_btn, make_icon(icon_name, 16));
    }
    if app.vol.muted {
        add_class(app.mute_btn, "muted");
    } else {
        remove_class(app.mute_btn, "muted");
    }
    let vtxt = if app.vol.muted {
        "Muted".into()
    } else {
        format!("{}%", app.vol.pct)
    };
    set_label(app.vol_val_lbl, &vtxt);
    app.updating_ui = false;
}

extern "C" fn on_mic_meter_tick(data: *mut c_void) -> c_int {
    let app = unsafe { &mut *(data as *mut App) };
    let active = app.mic_stop.as_ref().is_some_and(|f| !f.load(Ordering::Acquire));
    if !active {
        if app.mic_stop.is_some() {
            app.mic_stop = None;
            set_icon_btn_label(app.mic_test_btn, "Test Microphone");
            remove_class(app.mic_test_btn, "destructive-action");
        }
        let st = app.mic_status.lock().map(|g| g.clone()).unwrap_or_default();
        unsafe {
            gtk_progress_bar_set_fraction(app.mic_bar, 0.0);
            gtk_widget_set_visible(app.mic_err_lbl, if st.is_empty() { 0 } else { 1 });
        }
        set_label(app.mic_pct_lbl, "—");
        if !st.is_empty() {
            set_label(app.mic_err_lbl, &st);
        }
        return 1;
    }
    let lvl = app.mic_level_milli.load(Ordering::Acquire).min(1000);
    let pct = (lvl + 5) / 10;
    let st = app.mic_status.lock().map(|g| g.clone()).unwrap_or_default();
    let is_warn = !st.is_empty() && !st.starts_with("Listening") && !st.starts_with("Opening");
    unsafe {
        gtk_progress_bar_set_fraction(app.mic_bar, (lvl as f64) / 1000.0);
        gtk_widget_set_visible(app.mic_err_lbl, if is_warn { 1 } else { 0 });
    }
    set_label(app.mic_pct_lbl, &format!("{pct}%"));
    if is_warn {
        set_label(app.mic_err_lbl, &st);
    }
    1
}

// ---------------- Dictation & System Poll ----------------

fn refresh_yapyap_state(app: &mut App) {
    let st = yapyap::read_live_state();
    if st.recording {
        set_pill(app.yy_state_pill, "Recording", "sh-pill-danger");
    } else if st.transcribing {
        set_pill(app.yy_state_pill, "Transcribing", "sh-pill-warn");
    } else if st.running {
        let pid_s = st.pid.map(|p| format!("Running · PID {p}")).unwrap_or_else(|| "Running".into());
        set_pill(app.yy_state_pill, &pid_s, "sh-pill-success");
    } else {
        set_pill(app.yy_state_pill, "Stopped", "sh-pill-neutral");
    }
    app.updating_ui = true;
    unsafe { gtk_switch_set_active(app.yy_daemon_sw, if st.running { 1 } else { 0 }) };
    app.updating_ui = false;
    if !st.last_error.is_empty() {
        set_label(app.yy_last_lbl, &st.last_error);
    } else if !st.last_text.is_empty() {
        set_label(app.yy_last_lbl, &format!("\"{}\"", st.last_text));
    } else if st.running {
        set_label(app.yy_last_lbl, "Hold hotkey chord to dictate");
    } else {
        set_label(app.yy_last_lbl, "Inactive");
    }

    // Consume async server test result if finished
    if let Ok(mut guard) = app.yy_test_result.lock() {
        if let Some((ok, msg)) = guard.take() {
            app.yy_testing.store(false, Ordering::Release);
            unsafe {
                gtk_widget_set_sensitive(app.yy_test_btn, 1);
            }
            set_icon_btn_label(app.yy_test_btn, "Test Connection");
            set_label(app.yy_test_lbl, &msg);
            remove_class(app.yy_test_lbl, "sh-text-muted-sm");
            remove_class(app.yy_test_lbl, "sh-text-success");
            remove_class(app.yy_test_lbl, "sh-text-danger");
            add_class(app.yy_test_lbl, if ok { "sh-text-success" } else { "sh-text-danger" });
            let status_s = if ok { msg } else { format!("YapYap test: {msg}") };
            set_status(app, &status_s);
        }
    }

    // Poll local Whisper download progress
    let mut dl_finished: Option<Result<String, String>> = None;
    if let Ok(mut prog) = app.yy_dl_prog.lock() {
        if prog.active {
            unsafe {
                gtk_widget_set_visible(app.yy_local_dl_bar, 1);
                gtk_progress_bar_set_fraction(app.yy_local_dl_bar, prog.fraction.clamp(0.0, 1.0));
                gtk_widget_set_sensitive(app.yy_local_dl_btn, 0);
                gtk_widget_set_sensitive(app.yy_local_model_combo, 0);
            }
            set_label(app.yy_local_status_lbl, &prog.message);
            remove_class(app.yy_local_status_lbl, "sh-text-success");
            remove_class(app.yy_local_status_lbl, "sh-text-danger");
            add_class(app.yy_local_status_lbl, "sh-text-muted-sm");
        } else if let Some(res) = prog.done.take() {
            dl_finished = Some(res);
        }
    }
    if let Some(res) = dl_finished {
        unsafe {
            gtk_widget_set_visible(app.yy_local_dl_bar, 0);
            gtk_widget_set_sensitive(app.yy_local_dl_btn, 1);
            gtk_widget_set_sensitive(app.yy_local_model_combo, 1);
        }
        rebuild_local_model_combo(app);
        refresh_local_whisper_ui(app);
        match res {
            Ok(msg) => set_status(app, &msg),
            Err(err) => {
                set_label(app.yy_local_status_lbl, &err);
                remove_class(app.yy_local_status_lbl, "sh-text-success");
                remove_class(app.yy_local_status_lbl, "sh-text-muted-sm");
                add_class(app.yy_local_status_lbl, "sh-text-danger");
                set_status(app, &format!("Download failed: {err}"));
            }
        }
    }
}

fn rebuild_local_model_combo(app: &mut App) {
    app.updating_ui = true;
    unsafe { gtk_combo_box_text_remove_all(app.yy_local_model_combo) };
    for m in yapyap::WHISPER_MODELS {
        let lbl = if yapyap::is_model_installed(m.id) {
            format!("{} · Installed", m.label)
        } else {
            m.label.to_string()
        };
        combo_append(app.yy_local_model_combo, m.id, &lbl);
    }
    set_combo_id(app.yy_local_model_combo, &app.yy_cfg.local_model);
    app.updating_ui = false;
}

fn refresh_local_whisper_ui(app: &App) {
    let local = app.yy_cfg.local_server_enabled;
    unsafe {
        gtk_widget_set_visible(app.yy_remote_box, if local { 0 } else { 1 });
        gtk_widget_set_visible(app.yy_local_box, if local { 1 } else { 0 });
    }
    if local {
        remove_class(app.yy_seg_remote, "seg-active");
        add_class(app.yy_seg_local, "seg-active");
    } else {
        add_class(app.yy_seg_remote, "seg-active");
        remove_class(app.yy_seg_local, "seg-active");
    }
    let dl_active = app.yy_dl_prog.lock().is_ok_and(|g| g.active);
    if !dl_active {
        let (ready, msg) = yapyap::local_status(&app.yy_cfg.local_model);
        set_label(app.yy_local_status_lbl, &msg);
        remove_class(app.yy_local_status_lbl, "sh-text-success");
        remove_class(app.yy_local_status_lbl, "sh-text-danger");
        remove_class(app.yy_local_status_lbl, "sh-text-muted-sm");
        add_class(app.yy_local_status_lbl, if ready { "sh-text-success" } else { "sh-text-muted-sm" });
        set_icon_btn_label(app.yy_local_dl_btn, if ready { "Re-verify" } else { "Download" });
        unsafe { gtk_widget_set_visible(app.yy_local_dl_btn, if ready { 0 } else { 1 }) };
    }
}

fn set_bar_tone(bar: *mut c_void, frac: f64, warn: f64, danger: f64, default_info: bool) {
    for c in ["bar-info", "bar-warn", "bar-danger"] {
        remove_class(bar, c);
    }
    if frac >= danger {
        add_class(bar, "bar-danger");
    } else if frac >= warn {
        add_class(bar, "bar-warn");
    } else if default_info {
        add_class(bar, "bar-info");
    }
    unsafe { gtk_progress_bar_set_fraction(bar, frac.clamp(0.0, 1.0)) };
}

fn make_bento_card(icon: &str, title: &str) -> (*mut c_void, *mut c_void, *mut c_void, *mut c_void) {
    unsafe {
        let card = gtk_box_new(GTK_ORIENTATION_VERTICAL, 4);
        add_class(card, "sh-bento-card");
        attach_squircle(card, SquircleKind::Card);
        gtk_widget_set_hexpand(card, 1);

        let top = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 8);
        let ico = make_icon(icon, 14);
        add_class(ico, "sh-nav-icon");
        let lbl = make_label(title, "sh-bento-label");
        gtk_box_pack_start(top, ico, 0, 0, 0);
        gtk_box_pack_start(top, lbl, 1, 1, 0);
        gtk_box_pack_start(card, top, 0, 0, 0);

        let val = make_label("—", "sh-bento-metric");
        gtk_box_pack_start(card, val, 0, 0, 0);

        let bar = gtk_progress_bar_new();
        add_class(bar, "sh-bento-bar");
        gtk_progress_bar_set_show_text(bar, 0);
        gtk_widget_set_margin_top(bar, 4);
        gtk_widget_set_margin_bottom(bar, 4);
        gtk_box_pack_start(card, bar, 0, 0, 0);

        let sub = make_label("", "sh-bento-sub");
        gtk_box_pack_start(card, sub, 0, 0, 0);

        (card, val, sub, bar)
    }
}

fn refresh_sensors(app: &mut App) {
    let snap = system::read_sensors(&mut app.rapl);
    set_label(app.sys_os_lbl, &snap.os_name);
    set_label(app.sys_kernel_lbl, &snap.kernel_ver);
    let cpu_s = if snap.cpu_model.is_empty() {
        format!("{} logical CPUs", snap.cpu_cores)
    } else {
        format!("{} ({} CPUs)", snap.cpu_model, snap.cpu_cores)
    };
    set_label(app.sys_cpu_lbl, &cpu_s);
    set_label(app.sys_uptime_lbl, &snap.uptime_str);

    // Card 1: CPU Thermal
    if let Some(pkg) = snap.pkg_temp_c {
        set_label(app.bento_temp_val, &format!("{pkg:.1}°C"));
        let peak_s = snap
            .max_core_temp_c
            .map(|c| format!("Peak core {c:.1}°C · TjMax 100°C"))
            .unwrap_or_else(|| "Intel coretemp MSR".into());
        set_label(app.bento_temp_sub, &peak_s);
        set_bar_tone(app.bento_temp_bar, pkg / 100.0, 0.72, 0.88, false);
    } else {
        set_label(app.bento_temp_val, "—");
        set_label(app.bento_temp_sub, "No coretemp sensor");
        set_bar_tone(app.bento_temp_bar, 0.0, 0.72, 0.88, false);
    }

    // Card 2: Power & Clock
    match (snap.cpu_watts, snap.cpu_freq_mhz) {
        (Some(w), Some(mhz)) => {
            set_label(app.bento_pwr_val, &format!("{w:.1} W"));
            set_label(app.bento_pwr_sub, &format!("Clock {:.2} GHz ({mhz} MHz)", mhz as f64 / 1000.0));
            set_bar_tone(app.bento_pwr_bar, w / 220.0, 0.65, 0.85, true);
        }
        (None, Some(mhz)) => {
            set_label(app.bento_pwr_val, &format!("{:.2} GHz", mhz as f64 / 1000.0));
            set_label(app.bento_pwr_sub, &format!("{mhz} MHz · Live CPU clock"));
            set_bar_tone(app.bento_pwr_bar, mhz as f64 / 5400.0, 0.85, 0.96, true);
        }
        (Some(w), None) => {
            set_label(app.bento_pwr_val, &format!("{w:.1} W"));
            set_label(app.bento_pwr_sub, "Intel RAPL package power");
            set_bar_tone(app.bento_pwr_bar, w / 220.0, 0.65, 0.85, true);
        }
        (None, None) => {
            set_label(app.bento_pwr_val, "—");
            set_label(app.bento_pwr_sub, "RAPL & cpufreq");
            set_bar_tone(app.bento_pwr_bar, 0.0, 0.8, 0.95, true);
        }
    }

    // Card 3: Memory
    if snap.mem_total_gb > 0.0 {
        let frac = snap.mem_used_gb / snap.mem_total_gb;
        set_label(app.bento_mem_val, &format!("{:.1} GiB", snap.mem_used_gb));
        set_label(
            app.bento_mem_sub,
            &format!("{:.0}% of {:.1} GiB total", frac * 100.0, snap.mem_total_gb),
        );
        set_bar_tone(app.bento_mem_bar, frac, 0.78, 0.92, true);
    }

    // Card 4: NVMe Thermal
    if let Some((first_name, first_t)) = snap.nvme_temps.first() {
        set_label(app.bento_nvme_val, &format!("{first_t:.1}°C"));
        let rest = if snap.nvme_temps.len() > 1 {
            snap.nvme_temps
                .iter()
                .map(|(n, t)| format!("{n} {t:.0}°C"))
                .collect::<Vec<_>>()
                .join(" · ")
        } else {
            format!("{first_name} SMART composite")
        };
        set_label(app.bento_nvme_sub, &rest);
        set_bar_tone(app.bento_nvme_bar, *first_t / 85.0, 0.75, 0.90, false);
    } else {
        set_label(app.bento_nvme_val, "—");
        set_label(app.bento_nvme_sub, "No NVMe SMART hwmon");
        set_bar_tone(app.bento_nvme_bar, 0.0, 0.75, 0.90, false);
    }

    // Card 5: Fans, Board Temps & Voltages (Super-I/O NCT6687D)
    clear_box(app.bento_board_box);
    let has_board = !snap.fans.is_empty() || !snap.board_temps.is_empty() || !snap.voltages.is_empty();
    unsafe { gtk_widget_set_visible(app.bento_board_card, if has_board { 1 } else { 0 }) };
    if has_board {
        unsafe {
            for (name, rpm) in &snap.fans {
                let r = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
                add_class(r, "sh-bento-kv-row");
                gtk_box_pack_start(r, make_label(name, "sh-bento-label"), 1, 1, 0);
                gtk_box_pack_end(r, make_label(&format!("{rpm} RPM"), "sh-value-mono"), 0, 0, 0);
                gtk_box_pack_start(app.bento_board_box, r, 0, 0, 0);
            }
            for (name, temp) in snap.board_temps.iter().take(4) {
                let r = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
                add_class(r, "sh-bento-kv-row");
                gtk_box_pack_start(r, make_label(name, "sh-bento-label"), 1, 1, 0);
                gtk_box_pack_end(r, make_label(&format!("{temp:.1}°C"), "sh-value-mono"), 0, 0, 0);
                gtk_box_pack_start(app.bento_board_box, r, 0, 0, 0);
            }
            for (name, v) in snap.voltages.iter().take(3) {
                let r = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
                add_class(r, "sh-bento-kv-row");
                gtk_box_pack_start(r, make_label(name, "sh-bento-label"), 1, 1, 0);
                gtk_box_pack_end(r, make_label(&format!("{v:.3} V"), "sh-value-mono"), 0, 0, 0);
                gtk_box_pack_start(app.bento_board_box, r, 0, 0, 0);
            }
            gtk_widget_show_all(app.bento_board_box);
        }
    }
}

extern "C" fn on_slow_poll(data: *mut c_void) -> c_int {
    let app = unsafe { &mut *(data as *mut App) };
    refresh_sound(app);
    refresh_yapyap_state(app);
    refresh_sensors(app);
    1
}

// ---------------- Signal Callbacks ----------------

extern "C" fn on_nav_selected(_lb: *mut c_void, row: *mut c_void, data: *mut c_void) {
    if row.is_null() {
        return;
    }
    let app = unsafe { &mut *(data as *mut App) };
    if let Some(page) = app.nav_entries.iter().find(|e| e.row == row).map(|e| e.page) {
        let id_c = cstr(page.id);
        unsafe { gtk_stack_set_visible_child_name(app.stack, id_c.as_ptr()) };
        set_label(app.pane_title, page.title);
        update_footer_cta(app, page.id);
    }
}

extern "C" fn on_search_changed(entry: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    let q = get_entry_text(entry).trim().to_ascii_lowercase();
    let has_text = !q.is_empty();
    unsafe {
        gtk_widget_set_visible(app.search_keycap, if has_text { 0 } else { 1 });
        gtk_widget_set_visible(app.search_clear_btn, if has_text { 1 } else { 0 });
    }
    let mut first_match: Option<*mut c_void> = None;
    for ne in &app.nav_entries {
        let visible = !has_text
            || ne.page.title.to_ascii_lowercase().contains(&q)
            || ne.page.keywords.contains(&q);
        unsafe { gtk_widget_set_visible(ne.row, if visible { 1 } else { 0 }) };
        if visible && first_match.is_none() {
            first_match = Some(ne.row);
        }
    }
    if has_text {
        if let Some(r) = first_match {
            unsafe { gtk_list_box_select_row(app.nav_list, r) };
        }
    }
}

extern "C" fn on_search_clear_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    set_entry_text(app.search_entry, "");
    unsafe { gtk_widget_grab_focus(app.search_entry) };
}

extern "C" fn on_vol_changed(range: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.updating_ui || !app.vol.available {
        return;
    }
    let pct = unsafe { gtk_range_get_value(range) }.round().clamp(0.0, 100.0) as u32;
    app.vol.pct = pct;
    if app.vol.muted && pct > 0 {
        app.vol.muted = false;
        remove_class(app.mute_btn, "muted");
    }
    unsafe {
        let icon_name = if app.vol.muted || pct == 0 {
            "ferrite-sound-muted-symbolic"
        } else {
            "ferrite-sound-symbolic"
        };
        gtk_button_set_image(app.mute_btn, make_icon(icon_name, 16));
    }
    set_label(app.vol_val_lbl, &format!("{pct}%"));
    audio::apply_volume(app.vol, app.mix_card, pct, app.vol.muted);
}

extern "C" fn on_mute_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.updating_ui || !app.vol.available {
        return;
    }
    app.vol.muted = !app.vol.muted;
    if app.vol.muted {
        add_class(app.mute_btn, "muted");
    } else {
        remove_class(app.mute_btn, "muted");
    }
    unsafe {
        let icon_name = if app.vol.muted || app.vol.pct == 0 {
            "ferrite-sound-muted-symbolic"
        } else {
            "ferrite-sound-symbolic"
        };
        gtk_button_set_image(app.mute_btn, make_icon(icon_name, 16));
    }
    let vtxt = if app.vol.muted { "Muted".into() } else { format!("{}%", app.vol.pct) };
    set_label(app.vol_val_lbl, &vtxt);
    audio::apply_volume(app.vol, app.mix_card, app.vol.pct, app.vol.muted);
}

extern "C" fn on_output_changed(cb: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.updating_ui {
        return;
    }
    if let Some(spec) = get_combo_id(cb) {
        if audio::set_mix_target(&spec) {
            set_status(app, &format!("Switched playback output to {spec}"));
        } else {
            set_status(app, &format!("Selected output {spec} (FerriteMix active on Ferrite OS)"));
        }
    }
}

extern "C" fn on_input_changed(cb: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.updating_ui {
        return;
    }
    if let Some(spec) = get_combo_id(cb) {
        if let Some((cs, ds)) = spec.split_once(',') {
            if let (Ok(c), Ok(d)) = (cs.parse::<u32>(), ds.parse::<u32>()) {
                app.capture_target = Some((c, d));
                audio::write_asound_capture_target(c, d, &app.cards);
                set_status(app, &format!("Default microphone set to hw:{c},{d}"));
                if app.mic_stop.is_some() {
                    start_mic(app);
                }
            }
        }
    }
}

extern "C" fn on_chime_done(data: *mut c_void) -> c_int {
    let app = unsafe { &mut *(data as *mut App) };
    app.playing_chime.store(false, Ordering::Release);
    unsafe { gtk_widget_set_sensitive(app.chime_btn, 1) };
    set_icon_btn_label(app.chime_btn, "Play L/R Chime");
    0
}

extern "C" fn on_chime_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.playing_chime.swap(true, Ordering::AcqRel) {
        return;
    }
    unsafe { gtk_widget_set_sensitive(app.chime_btn, 0) };
    set_icon_btn_label(app.chime_btn, "Playing…");
    let addr = data as usize;
    audio::play_test_chime(move || unsafe {
        g_idle_add(on_chime_done, addr as *mut c_void);
    });
}

extern "C" fn on_mic_test_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.mic_stop.as_ref().is_some_and(|f| !f.load(Ordering::Acquire)) {
        stop_mic(app);
    } else {
        start_mic(app);
    }
}

extern "C" fn on_mic_hear_toggled(sw: *mut c_void, _pspec: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    let on = unsafe { gtk_switch_get_active(sw) } != 0;
    app.mic_hear.store(on, Ordering::Release);
}

// ---------------- Dictation Callbacks ----------------

fn collect_yapyap_from_ui(app: &mut App) {
    let url = get_entry_text(app.yy_url_entry).trim().to_string();
    if !url.is_empty() {
        app.yy_cfg.server_url = url.trim_end_matches('/').to_string();
    }
    app.yy_cfg.server_token = get_entry_text(app.yy_token_entry).trim().to_string();
    app.yy_cfg.autostart = unsafe { gtk_switch_get_active(app.yy_autostart_sw) } != 0;
    app.yy_cfg.ducking_enabled = unsafe { gtk_switch_get_active(app.yy_duck_sw) } != 0;
    app.yy_cfg.ducking_volume =
        (unsafe { gtk_range_get_value(app.yy_duck_scale) } / 100.0).clamp(0.0, 1.0);
    if let Some(model) = get_combo_id(app.yy_local_model_combo) {
        if !model.is_empty() {
            app.yy_cfg.local_model = model;
        }
    }
    if let Some(mic) = get_combo_id(app.yy_mic_combo) {
        app.yy_cfg.capture_target = mic;
    }
    if let Some(mode) = get_combo_id(app.yy_mode_combo) {
        app.yy_cfg.output_mode = mode;
    }
}

extern "C" fn on_yy_mode_remote_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    app.yy_cfg.local_server_enabled = false;
    refresh_local_whisper_ui(app);
}

extern "C" fn on_yy_mode_local_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    app.yy_cfg.local_server_enabled = true;
    refresh_local_whisper_ui(app);
}

extern "C" fn on_yy_local_model_changed(cb: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.updating_ui {
        return;
    }
    if let Some(id) = get_combo_id(cb) {
        if !id.is_empty() {
            app.yy_cfg.local_model = id;
            refresh_local_whisper_ui(app);
        }
    }
}

extern "C" fn on_yy_local_download_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    {
        let Ok(mut prog) = app.yy_dl_prog.lock() else { return };
        if prog.active {
            return;
        }
        prog.active = true;
        prog.fraction = 0.02;
        prog.message = "Starting download…".into();
        prog.done = None;
    }
    unsafe {
        gtk_widget_set_visible(app.yy_local_dl_bar, 1);
        gtk_progress_bar_set_fraction(app.yy_local_dl_bar, 0.02);
        gtk_widget_set_sensitive(app.yy_local_dl_btn, 0);
        gtk_widget_set_sensitive(app.yy_local_model_combo, 0);
    }
    set_label(app.yy_local_status_lbl, "Starting download…");
    let model_id = app.yy_cfg.local_model.clone();
    let prog_arc = app.yy_dl_prog.clone();
    thread::spawn(move || {
        yapyap::download_local_assets(&model_id, prog_arc);
    });
}

extern "C" fn on_yy_chord_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.yy_chord_recording {
        app.yy_chord_recording = false;
        app.yy_chord_held.clear();
        app.yy_chord_captured.clear();
        remove_class(app.yy_chord_btn, "recording");
        set_icon_btn_label(app.yy_chord_btn, &yapyap::format_chord_human(&app.yy_cfg.hotkey_chord));
    } else {
        app.yy_chord_recording = true;
        app.yy_chord_held.clear();
        app.yy_chord_captured.clear();
        add_class(app.yy_chord_btn, "recording");
        set_icon_btn_label(app.yy_chord_btn, "Press keys… (Esc to cancel)");
        set_status(app, "Hold your desired hotkey chord, then release");
    }
}

extern "C" fn on_yy_duck_changed(range: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    let pct = unsafe { gtk_range_get_value(range) }.round().clamp(0.0, 100.0) as u32;
    set_label(app.yy_duck_val_lbl, &format!("{pct}%"));
}

extern "C" fn on_yy_token_icon_press(entry: *mut c_void, pos: c_int, _ev: *mut c_void, _data: *mut c_void) {
    if pos != GTK_ENTRY_ICON_SECONDARY {
        return;
    }
    unsafe {
        let vis = gtk_entry_get_visibility(entry) != 0;
        gtk_entry_set_visibility(entry, if vis { 0 } else { 1 });
        let icon = cstr(if vis { "ferrite-eye-symbolic" } else { "ferrite-eye-off-symbolic" });
        gtk_entry_set_icon_from_icon_name(entry, GTK_ENTRY_ICON_SECONDARY, icon.as_ptr());
        let tip = cstr(if vis { "Show token" } else { "Hide token" });
        gtk_entry_set_icon_tooltip_text(entry, GTK_ENTRY_ICON_SECONDARY, tip.as_ptr());
    }
}

extern "C" fn on_yy_test_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.yy_testing.swap(true, Ordering::AcqRel) {
        return;
    }
    collect_yapyap_from_ui(app);
    let url = app.yy_cfg.server_url.clone();
    let tok = app.yy_cfg.server_token.clone();
    let res_slot = app.yy_test_result.clone();
    unsafe {
        gtk_widget_set_sensitive(app.yy_test_btn, 0);
    }
    remove_class(app.yy_test_lbl, "sh-text-success");
    remove_class(app.yy_test_lbl, "sh-text-danger");
    add_class(app.yy_test_lbl, "sh-text-muted-sm");
    set_icon_btn_label(app.yy_test_btn, "Testing…");
    set_label(app.yy_test_lbl, "Connecting…");
    thread::spawn(move || {
        let outcome = match yapyap::test_server_connection(&url, &tok) {
            Ok(m) => (true, m),
            Err(e) => (false, e),
        };
        if let Ok(mut g) = res_slot.lock() {
            *g = Some(outcome);
        }
    });
}

fn save_current_yapyap(app: &mut App) {
    collect_yapyap_from_ui(app);
    match yapyap::save_config(&app.yy_cfg) {
        Ok(()) => {
            if yapyap::daemon_pid().is_some() {
                let (_, msg) = yapyap::run_ctl(&["restart"]);
                set_status(app, &format!("Saved YapYap config & restarted daemon ({msg})"));
            } else {
                set_status(app, "Saved ~/.config/yapyap/config.toml");
            }
            refresh_yapyap_state(app);
        }
        Err(e) => set_status(app, &format!("Save failed: {e}")),
    }
}

extern "C" fn on_yy_daemon_toggled(sw: *mut c_void, _pspec: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    if app.updating_ui {
        return;
    }
    let want_on = unsafe { gtk_switch_get_active(sw) } != 0;
    if want_on {
        collect_yapyap_from_ui(app);
        let _ = yapyap::save_config(&app.yy_cfg);
        let (ok, msg) = yapyap::run_ctl(&["start"]);
        let st_s = if ok { format!("YapYap: {msg}") } else { msg };
        set_status(app, &st_s);
    } else {
        let (_, msg) = yapyap::run_ctl(&["stop"]);
        set_status(app, &msg);
    }
    refresh_yapyap_state(app);
}

// ---------------- Keyboard & Mouse Callbacks ----------------

fn collect_input_from_ui(app: &mut App) {
    app.inp.xkb_layout = get_combo_id(app.kb_layout_combo).unwrap_or_else(|| "us".into());
    app.inp.xkb_variant = get_combo_id(app.kb_variant_combo).unwrap_or_default();
    app.inp.caps_option = get_combo_id(app.kb_caps_combo).unwrap_or_default();
    app.inp.swap_lalt_lwin = unsafe { gtk_switch_get_active(app.kb_swap_win_sw) } != 0;
    app.inp.swap_lalt_lctl = unsafe { gtk_switch_get_active(app.kb_swap_ctl_sw) } != 0;
    app.inp.repeat_rate = unsafe { (*app.kb_rate_step).value() };
    app.inp.repeat_delay = unsafe { (*app.kb_delay_step).value() };
    app.inp.numlock = unsafe { gtk_switch_get_active(app.kb_numlock_sw) } != 0;

    app.inp.accel_profile = get_combo_id(app.ms_accel_combo).unwrap_or_else(|| "flat".into());
    app.inp.pointer_speed = unsafe { gtk_range_get_value(app.ms_speed_scale) };
    app.inp.scroll_factor = unsafe { gtk_range_get_value(app.ms_scroll_scale) };
    app.inp.natural_scroll = unsafe { gtk_switch_get_active(app.ms_natural_sw) } != 0;
    app.inp.left_handed = unsafe { gtk_switch_get_active(app.ms_left_sw) } != 0;
    app.inp.middle_emulation = unsafe { gtk_switch_get_active(app.ms_middle_sw) } != 0;
    app.inp.double_click_time = unsafe { (*app.ms_dblclick_step).value() };
}

fn save_current_input(app: &mut App) {
    collect_input_from_ui(app);
    match input::apply_settings(&app.inp) {
        Ok(msg) => set_status(app, &msg),
        Err(e) => set_status(app, &format!("Input apply error: {e}")),
    }
}

extern "C" fn on_ms_speed_changed(range: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    let v = unsafe { gtk_range_get_value(range) };
    set_label(app.ms_speed_lbl, &format!("{:+.2}", v));
}

extern "C" fn on_ms_scroll_changed(range: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    let v = unsafe { gtk_range_get_value(range) };
    set_label(app.ms_scroll_lbl, &format!("{:.1}×", v));
}

// ---------------- Display Callback ----------------

fn save_current_display(app: &mut App) {
    let mode = get_combo_id(app.disp_mode_combo);
    let scale = get_combo_id(app.disp_scale_combo).unwrap_or_else(|| "1.3333334".into());
    match system::apply_display_scale(&app.disp.output_name, mode.as_deref(), &scale) {
        Ok(msg) => set_status(app, &msg),
        Err(e) => set_status(app, &e),
    }
}

extern "C" fn on_footer_save_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    match app.active_page {
        "dictation" => save_current_yapyap(app),
        "keyboard" | "mouse" => save_current_input(app),
        "display" => save_current_display(app),
        _ => {}
    }
}

// ---------------- Lifecycle & Shortcuts ----------------

extern "C" fn on_window_drag_press(_w: *mut c_void, ev: *mut GdkEventButton, data: *mut c_void) -> c_int {
    let app = unsafe { &*(data as *const App) };
    let e = unsafe { &*ev };
    if e.typ == GDK_BUTTON_PRESS && e.button == 1 {
        unsafe {
            gtk_window_begin_move_drag(
                app.window,
                e.button as c_int,
                e.x_root.round() as c_int,
                e.y_root.round() as c_int,
                e.time,
            );
        }
        return 1;
    }
    0
}

extern "C" fn on_window_edge_press(w: *mut c_void, ev: *mut GdkEventButton, _data: *mut c_void) -> c_int {
    let e = unsafe { &*ev };
    if e.typ != GDK_BUTTON_PRESS || e.button != 1 {
        return 0;
    }
    let aw = unsafe { gtk_widget_get_allocated_width(w) } as f64;
    let ah = unsafe { gtk_widget_get_allocated_height(w) } as f64;
    let m = 7.0;
    let left = e.x < m;
    let right = e.x > aw - m;
    let top = e.y < m;
    let bottom = e.y > ah - m;
    let edge = match (top, bottom, left, right) {
        (true, _, true, _) => Some(0),  // NORTH_WEST
        (true, _, _, true) => Some(2),  // NORTH_EAST
        (true, _, _, _) => Some(1),     // NORTH
        (_, true, true, _) => Some(5),  // SOUTH_WEST
        (_, true, _, true) => Some(7),  // SOUTH_EAST
        (_, true, _, _) => Some(6),     // SOUTH
        (_, _, true, _) => Some(3),     // WEST
        (_, _, _, true) => Some(4),     // EAST
        _ => None,
    };
    if let Some(ed) = edge {
        unsafe {
            gtk_window_begin_resize_drag(
                w,
                ed,
                e.button as c_int,
                e.x_root.round() as c_int,
                e.y_root.round() as c_int,
                e.time,
            );
        }
        return 1;
    }
    0
}

extern "C" fn on_close_clicked(_btn: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    stop_mic(app);
    unsafe { gtk_widget_destroy(app.window) };
}

extern "C" fn on_destroy(_w: *mut c_void, data: *mut c_void) {
    let app = unsafe { &mut *(data as *mut App) };
    stop_mic(app);
    unsafe { gtk_main_quit() };
}

extern "C" fn on_key_press(w: *mut c_void, ev: *mut GdkEventKey, data: *mut c_void) -> c_int {
    let app = unsafe { &mut *(data as *mut App) };
    let e = unsafe { &*ev };
    if app.yy_chord_recording {
        if e.keyval == GDK_KEY_ESCAPE {
            app.yy_chord_recording = false;
            app.yy_chord_held.clear();
            app.yy_chord_captured.clear();
            remove_class(app.yy_chord_btn, "recording");
            set_icon_btn_label(app.yy_chord_btn, &yapyap::format_chord_human(&app.yy_cfg.hotkey_chord));
            set_status(app, "Hotkey recording cancelled");
            return 1;
        }
        if let Some(kname) = yapyap::evdev_key_from_xkb_keycode(e.hardware_keycode) {
            let ks = kname.to_string();
            if !app.yy_chord_held.contains(&ks) {
                app.yy_chord_held.push(ks.clone());
            }
            if !app.yy_chord_captured.contains(&ks) {
                app.yy_chord_captured.push(ks);
            }
            set_icon_btn_label(app.yy_chord_btn, &yapyap::format_chord_human(&app.yy_chord_captured));
        }
        return 1;
    }
    if (e.state & GDK_CONTROL_MASK) != 0 && (e.keyval == GDK_KEY_Q || e.keyval == GDK_KEY_W) {
        stop_mic(app);
        unsafe { gtk_widget_destroy(w) };
        return 1;
    }
    if ((e.state & GDK_CONTROL_MASK) != 0 && e.keyval == GDK_KEY_F)
        || (e.keyval == GDK_KEY_SLASH && unsafe { gtk_widget_has_focus(app.search_entry) } == 0)
    {
        unsafe { gtk_widget_grab_focus(app.search_entry) };
        return 1;
    }
    if e.keyval == GDK_KEY_ESCAPE {
        let txt = get_entry_text(app.search_entry);
        if !txt.is_empty() {
            set_entry_text(app.search_entry, "");
            return 1;
        }
        stop_mic(app);
        unsafe { gtk_widget_destroy(w) };
        return 1;
    }
    0
}

extern "C" fn on_key_release(_w: *mut c_void, ev: *mut GdkEventKey, data: *mut c_void) -> c_int {
    let app = unsafe { &mut *(data as *mut App) };
    if !app.yy_chord_recording {
        return 0;
    }
    let e = unsafe { &*ev };
    if let Some(kname) = yapyap::evdev_key_from_xkb_keycode(e.hardware_keycode) {
        app.yy_chord_held.retain(|k| k != kname);
    }
    if app.yy_chord_held.is_empty() && !app.yy_chord_captured.is_empty() {
        app.yy_cfg.hotkey_chord = app.yy_chord_captured.clone();
        app.yy_chord_recording = false;
        app.yy_chord_captured.clear();
        remove_class(app.yy_chord_btn, "recording");
        let pretty = yapyap::format_chord_human(&app.yy_cfg.hotkey_chord);
        set_icon_btn_label(app.yy_chord_btn, &pretty);
        set_status(app, &format!("Hotkey set to {pretty} — click Save & Apply"));
    }
    1
}

// ---------------- Page Builders ----------------

fn wrap_scroll(body: *mut c_void) -> *mut c_void {
    unsafe {
        let sw = gtk_scrolled_window_new(ptr::null_mut(), ptr::null_mut());
        gtk_scrolled_window_set_policy(sw, GTK_POLICY_NEVER, GTK_POLICY_AUTOMATIC);
        gtk_container_add(sw, body);
        sw
    }
}

fn make_page_box() -> *mut c_void {
    unsafe {
        let b = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        add_class(b, "sh-pane-body");
        b
    }
}

fn main() {
    audio::silence_alsa_stderr();

    let mut initial_page = String::from("sound");
    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--page" || a == "-p" {
            if let Some(p) = args.next() {
                initial_page = p.to_ascii_lowercase();
            }
        }
    }

    unsafe {
        let prg = cstr("ferrite-settings");
        let app_name = cstr("Ferrite Settings");
        g_set_prgname(prg.as_ptr());
        g_set_application_name(app_name.as_ptr());

        let mut argc: c_int = 0;
        let mut argv: *mut *mut c_char = ptr::null_mut();
        gtk_init(&mut argc, &mut argv);
        init_ferrite_icon_paths();

        // Load Ferrite-Dark base theme + layout CSS
        let full_css = format!("{THEME_CSS}\n{APP_CSS}");
        let prov = gtk_css_provider_new();
        let css_c = cstr(&full_css);
        gtk_css_provider_load_from_data(prov, css_c.as_ptr(), -1, ptr::null_mut());
        gtk_style_context_add_provider_for_screen(
            gdk_screen_get_default(),
            prov,
            GTK_STYLE_PROVIDER_PRIORITY_USER,
        );
        g_object_unref(prov);

        let window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
        add_class(window, "ferrite-settings");
        attach_window_squircle(window);
        gtk_widget_add_events(window, GDK_BUTTON_PRESS_MASK);
        let title_c = cstr("Settings");
        gtk_window_set_title(window, title_c.as_ptr());
        let icon_c = cstr("ferrite-os");
        gtk_window_set_icon_name(window, icon_c.as_ptr());
        gtk_window_set_default_size(window, 900, 640);
        gtk_window_set_resizable(window, 1);

        // Borderless clean split-pane layout
        let root_h = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 0);
        gtk_container_add(window, root_h);

        // ---- Left 240px Navigation Rail ----
        let rail = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        add_class(rail, "sh-rail");
        gtk_widget_set_size_request(rail, 240, -1);
        gtk_box_pack_start(root_h, rail, 0, 0, 0);

        // Search box with `/` badge
        let search_wrap = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 6);
        add_class(search_wrap, "sh-search-wrap");
        gtk_widget_set_margin_top(search_wrap, 18);
        gtk_widget_set_margin_bottom(search_wrap, 12);
        gtk_widget_set_margin_start(search_wrap, 14);
        gtk_widget_set_margin_end(search_wrap, 14);
        attach_squircle(search_wrap, SquircleKind::Search);
        let search_ico = make_icon("ferrite-search-symbolic", 15);
        add_class(search_ico, "sh-nav-icon");
        let search_entry = gtk_entry_new();
        let ph_c = cstr("Search settings...");
        gtk_entry_set_placeholder_text(search_entry, ph_c.as_ptr());
        let search_keycap = make_label("/", "sh-keycap");
        gtk_label_set_xalign(search_keycap, 0.5);
        gtk_widget_set_halign(search_keycap, GTK_ALIGN_CENTER);
        gtk_widget_set_valign(search_keycap, GTK_ALIGN_CENTER);
        let search_clear_btn = make_icon_button("ferrite-clear-symbolic", "", Some("flat"));
        add_class(search_clear_btn, "sh-search-clear");
        gtk_widget_set_valign(search_clear_btn, GTK_ALIGN_CENTER);
        let clr_tip = cstr("Clear search");
        gtk_widget_set_tooltip_text(search_clear_btn, clr_tip.as_ptr());
        gtk_widget_show_all(search_clear_btn);
        gtk_widget_set_no_show_all(search_clear_btn, 1);
        gtk_widget_set_visible(search_clear_btn, 0);
        gtk_box_pack_start(search_wrap, search_ico, 0, 0, 0);
        gtk_box_pack_start(search_wrap, search_entry, 1, 1, 0);
        gtk_box_pack_end(search_wrap, search_clear_btn, 0, 0, 0);
        gtk_box_pack_end(search_wrap, search_keycap, 0, 0, 0);
        gtk_box_pack_start(rail, search_wrap, 0, 0, 0);

        let nav_list = gtk_list_box_new();
        add_class(nav_list, "sh-nav-list");
        gtk_list_box_set_selection_mode(nav_list, GTK_SELECTION_SINGLE);

        let mut nav_entries: Vec<NavEntry> = Vec::new();
        let mut last_section = "";
        for &page in PAGES {
            if page.section != last_section {
                last_section = page.section;
                let sec_row = gtk_list_box_row_new();
                add_class(sec_row, "sh-nav-sec-row");
                gtk_widget_set_sensitive(sec_row, 0);
                let sec_lbl = make_label(page.section, "sh-nav-section");
                gtk_container_add(sec_row, sec_lbl);
                gtk_container_add(nav_list, sec_row);
            }
            let row = gtk_list_box_row_new();
            add_class(row, "sh-nav-row");
            gtk_widget_set_margin_top(row, 1);
            gtk_widget_set_margin_bottom(row, 1);
            attach_squircle(row, SquircleKind::NavRow);
            let hb = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
            add_class(hb, "sh-nav-item");
            let ico = make_icon(page.icon, 16);
            add_class(ico, "sh-nav-icon");
            let lbl = make_label(page.title, "sh-nav-label");
            gtk_box_pack_start(hb, ico, 0, 0, 0);
            gtk_box_pack_start(hb, lbl, 1, 1, 0);
            gtk_container_add(row, hb);
            gtk_container_add(nav_list, row);
            nav_entries.push(NavEntry { page, row });
        }
        gtk_box_pack_start(rail, nav_list, 1, 1, 0);

        // Rail bottom Ferrite identity footer (exact 56px height matching right action footer, draggable)
        let rail_foot_ebox = gtk_event_box_new();
        gtk_event_box_set_visible_window(rail_foot_ebox, 0);
        gtk_widget_add_events(rail_foot_ebox, GDK_BUTTON_PRESS_MASK);
        let rail_foot = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
        add_class(rail_foot, "sh-rail-footer");
        gtk_widget_set_size_request(rail_foot, -1, 56);
        let foot_ico = make_icon("ferrite-logo-symbolic", 18);
        add_class(foot_ico, "sh-nav-icon");
        gtk_widget_set_valign(foot_ico, GTK_ALIGN_CENTER);
        let foot_col = gtk_box_new(GTK_ORIENTATION_VERTICAL, 1);
        gtk_widget_set_valign(foot_col, GTK_ALIGN_CENTER);
        gtk_box_pack_start(foot_col, make_label("Ferrite OS", "sh-brand-title"), 0, 0, 0);
        gtk_box_pack_start(foot_col, make_label("System Settings", "sh-brand-sub"), 0, 0, 0);
        gtk_box_pack_start(rail_foot, foot_ico, 0, 0, 0);
        gtk_box_pack_start(rail_foot, foot_col, 1, 1, 0);
        gtk_container_add(rail_foot_ebox, rail_foot);
        gtk_box_pack_end(rail, rail_foot_ebox, 0, 0, 0);

        // ---- Right Content Pane ----
        let right_v = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        add_class(right_v, "sh-right-pane");
        gtk_box_pack_start(root_h, right_v, 1, 1, 0);

        // Top Pane Header (draggable move bar + centered subtle drag grip pill + close button)
        let hdr_ebox = gtk_event_box_new();
        gtk_event_box_set_visible_window(hdr_ebox, 0);
        gtk_widget_add_events(hdr_ebox, GDK_BUTTON_PRESS_MASK);
        let hdr = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 12);
        add_class(hdr, "sh-pane-header");
        let pane_title = make_label("Sound", "sh-pane-title");
        gtk_widget_set_valign(pane_title, GTK_ALIGN_CENTER);
        let drag_pill = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 0);
        add_class(drag_pill, "sh-drag-pill");
        gtk_widget_set_halign(drag_pill, GTK_ALIGN_CENTER);
        gtk_widget_set_valign(drag_pill, GTK_ALIGN_CENTER);
        let drag_tip = cstr("Drag to move window");
        gtk_widget_set_tooltip_text(hdr_ebox, drag_tip.as_ptr());
        let close_btn = make_icon_button("ferrite-close-symbolic", "", Some("flat"));
        add_class(close_btn, "sh-close-btn");
        gtk_widget_set_valign(close_btn, GTK_ALIGN_CENTER);
        gtk_box_pack_start(hdr, pane_title, 0, 0, 0);
        gtk_box_pack_start(hdr, drag_pill, 1, 0, 0);
        gtk_box_pack_end(hdr, close_btn, 0, 0, 0);
        gtk_container_add(hdr_ebox, hdr);
        gtk_box_pack_start(right_v, hdr_ebox, 0, 0, 0);

        // Stack of pages
        let stack = gtk_stack_new();
        gtk_stack_set_transition_type(stack, GTK_STACK_TRANSITION_CROSSFADE);
        gtk_stack_set_transition_duration(stack, 140);
        gtk_box_pack_start(right_v, stack, 1, 1, 0);

        // ================= PAGE 1: SOUND =================
        let sound_body = make_page_box();

        let grp_out = make_group("Output");
        let out_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(out_combo, 280, -1);
        gtk_box_pack_start(
            grp_out,
            make_row("Output device", "", out_combo),
            0, 0, 0,
        );

        let vol_ctrl = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
        let mute_btn = make_icon_button("ferrite-sound-symbolic", "", Some("flat"));
        add_class(mute_btn, "sh-mute-btn");
        let mute_tip = cstr("Toggle mute");
        gtk_widget_set_tooltip_text(mute_btn, mute_tip.as_ptr());
        let vol_scale = gtk_scale_new_with_range(GTK_ORIENTATION_HORIZONTAL, 0.0, 100.0, 1.0);
        gtk_scale_set_draw_value(vol_scale, 0);
        gtk_widget_set_size_request(vol_scale, 195, -1);
        let vol_val_lbl = make_label("100%", "sh-value-mono");
        gtk_widget_set_size_request(vol_val_lbl, 46, -1);
        gtk_label_set_xalign(vol_val_lbl, 1.0);
        gtk_box_pack_start(vol_ctrl, mute_btn, 0, 0, 0);
        gtk_box_pack_start(vol_ctrl, vol_scale, 1, 1, 0);
        gtk_box_pack_start(vol_ctrl, vol_val_lbl, 0, 0, 0);
        gtk_box_pack_start(
            grp_out,
            make_row("Master volume", "", vol_ctrl),
            0, 0, 0,
        );

        let chime_btn = make_icon_button("ferrite-play-symbolic", "Play L/R Chime", None);
        attach_squircle(chime_btn, SquircleKind::Button);
        gtk_box_pack_start(
            grp_out,
            make_row("Channel test", "", chime_btn),
            0, 0, 0,
        );
        gtk_box_pack_start(sound_body, grp_out, 0, 0, 0);

        let grp_in = make_group("Microphone");
        let in_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(in_combo, 280, -1);
        gtk_box_pack_start(
            grp_in,
            make_row("Input device", "", in_combo),
            0, 0, 0,
        );

        let mic_hear_switch = gtk_switch_new();
        gtk_box_pack_start(
            grp_in,
            make_row("Hear microphone", "Play mic through speakers during test", mic_hear_switch),
            0, 0, 0,
        );

        let mic_test_btn = make_icon_button("ferrite-mic-symbolic", "Test Microphone", None);
        attach_squircle(mic_test_btn, SquircleKind::Button);
        gtk_box_pack_start(
            grp_in,
            make_row("Input monitor", "", mic_test_btn),
            0, 0, 0,
        );

        let meter_row = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 12);
        add_class(meter_row, "sh-meter-inline");
        let mic_bar = gtk_progress_bar_new();
        gtk_progress_bar_set_show_text(mic_bar, 0);
        gtk_widget_set_valign(mic_bar, GTK_ALIGN_CENTER);
        let mic_pct_lbl = make_label("—", "sh-value-mono");
        gtk_widget_set_size_request(mic_pct_lbl, 38, -1);
        gtk_label_set_xalign(mic_pct_lbl, 1.0);
        gtk_box_pack_start(meter_row, mic_bar, 1, 1, 0);
        gtk_box_pack_end(meter_row, mic_pct_lbl, 0, 0, 0);
        gtk_box_pack_start(grp_in, meter_row, 0, 0, 0);

        let mic_err_lbl = make_label("", "sh-row-subtitle");
        gtk_widget_set_no_show_all(mic_err_lbl, 1);
        gtk_widget_set_visible(mic_err_lbl, 0);
        gtk_widget_set_margin_top(mic_err_lbl, 6);
        gtk_box_pack_start(grp_in, mic_err_lbl, 0, 0, 0);
        gtk_box_pack_start(sound_body, grp_in, 0, 0, 0);

        let p_sound = cstr("sound");
        gtk_stack_add_named(stack, wrap_scroll(sound_body), p_sound.as_ptr());

        // ================= PAGE 2: DICTATION (YAPYAP) =================
        let yy_cfg = yapyap::load_config();
        let dict_body = make_page_box();

        let grp_yy_svc = make_group("Service");
        let yy_daemon_sw = gtk_switch_new();
        gtk_box_pack_start(
            grp_yy_svc,
            make_row("YapYap dictation", "Push-to-talk voice dictation", yy_daemon_sw),
            0, 0, 0,
        );

        let yy_autostart_sw = gtk_switch_new();
        gtk_switch_set_active(yy_autostart_sw, if yy_cfg.autostart { 1 } else { 0 });
        gtk_box_pack_start(
            grp_yy_svc,
            make_row("Start at login", "", yy_autostart_sw),
            0, 0, 0,
        );

        let yy_state_pill = make_pill("Stopped", "sh-pill-neutral");
        let yy_last_lbl = make_label("Checking daemon status…", "sh-row-subtitle");
        gtk_label_set_line_wrap(yy_last_lbl, 1);
        let yy_last_box = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
        add_class(yy_last_box, "sh-meter-box");
        gtk_box_pack_start(yy_last_box, yy_state_pill, 0, 0, 0);
        gtk_box_pack_start(yy_last_box, yy_last_lbl, 1, 1, 0);
        gtk_box_pack_start(grp_yy_svc, yy_last_box, 0, 0, 0);
        gtk_box_pack_start(dict_body, grp_yy_svc, 0, 0, 0);

        let grp_yy_srv = make_group("Transcription Server");

        // Local vs Remote segmented toggle
        let seg_track = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 3);
        add_class(seg_track, "sh-seg-track");
        attach_squircle(seg_track, SquircleKind::Inset);
        gtk_widget_set_size_request(seg_track, 290, 34);
        let yy_seg_remote = make_icon_button("", "Remote server", Some("sh-seg-btn"));
        let yy_seg_local = make_icon_button("", "Local Whisper", Some("sh-seg-btn"));
        gtk_box_pack_start(seg_track, yy_seg_remote, 1, 1, 0);
        gtk_box_pack_start(seg_track, yy_seg_local, 1, 1, 0);
        gtk_box_pack_start(
            grp_yy_srv,
            make_row("Mode", "", seg_track),
            0, 0, 0,
        );

        // Remote server container
        let yy_remote_box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        let yy_url_entry = gtk_entry_new();
        gtk_widget_set_size_request(yy_url_entry, 290, -1);
        set_entry_text(yy_url_entry, &yy_cfg.server_url);
        let url_ph = cstr("http://127.0.0.1:8122");
        gtk_entry_set_placeholder_text(yy_url_entry, url_ph.as_ptr());
        gtk_box_pack_start(
            yy_remote_box,
            make_row("Server URL", "", yy_url_entry),
            0, 0, 0,
        );

        let yy_token_entry = gtk_entry_new();
        gtk_widget_set_size_request(yy_token_entry, 290, -1);
        gtk_entry_set_visibility(yy_token_entry, 0);
        set_entry_text(yy_token_entry, &yy_cfg.server_token);
        let tok_ph = cstr("Optional bearer token");
        gtk_entry_set_placeholder_text(yy_token_entry, tok_ph.as_ptr());
        let eye_ic = cstr("ferrite-eye-symbolic");
        let eye_tip = cstr("Show token");
        gtk_entry_set_icon_from_icon_name(yy_token_entry, GTK_ENTRY_ICON_SECONDARY, eye_ic.as_ptr());
        gtk_entry_set_icon_activatable(yy_token_entry, GTK_ENTRY_ICON_SECONDARY, 1);
        gtk_entry_set_icon_tooltip_text(yy_token_entry, GTK_ENTRY_ICON_SECONDARY, eye_tip.as_ptr());
        gtk_box_pack_start(
            yy_remote_box,
            make_row("API token", "Saved locally (mode 0600)", yy_token_entry),
            0, 0, 0,
        );

        let test_ctrl = gtk_box_new(GTK_ORIENTATION_VERTICAL, 6);
        let yy_test_btn = make_icon_button("ferrite-network-symbolic", "Test Connection", None);
        attach_squircle(yy_test_btn, SquircleKind::Button);
        gtk_widget_set_halign(yy_test_btn, GTK_ALIGN_END);
        let yy_test_lbl = make_label(" ", "sh-text-muted-sm");
        gtk_label_set_xalign(yy_test_lbl, 1.0);
        gtk_widget_set_halign(yy_test_lbl, GTK_ALIGN_END);
        gtk_box_pack_start(test_ctrl, yy_test_btn, 0, 0, 0);
        gtk_box_pack_start(test_ctrl, yy_test_lbl, 0, 0, 0);
        gtk_box_pack_start(
            yy_remote_box,
            make_row("Connection check", "", test_ctrl),
            0, 0, 0,
        );
        gtk_widget_show_all(yy_remote_box);
        gtk_widget_set_no_show_all(yy_remote_box, 1);
        gtk_box_pack_start(grp_yy_srv, yy_remote_box, 0, 0, 0);

        // Local Whisper container
        let yy_local_box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        let yy_local_model_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(yy_local_model_combo, 290, -1);
        gtk_box_pack_start(
            yy_local_box,
            make_row("Whisper model", "", yy_local_model_combo),
            0, 0, 0,
        );

        let dl_ctrl = gtk_box_new(GTK_ORIENTATION_VERTICAL, 6);
        let yy_local_dl_btn = make_icon_button("ferrite-download-symbolic", "Download", None);
        attach_squircle(yy_local_dl_btn, SquircleKind::Button);
        gtk_widget_set_halign(yy_local_dl_btn, GTK_ALIGN_END);
        gtk_widget_show_all(yy_local_dl_btn);
        gtk_widget_set_no_show_all(yy_local_dl_btn, 1);
        let yy_local_status_lbl = make_label(" ", "sh-text-muted-sm");
        gtk_label_set_xalign(yy_local_status_lbl, 1.0);
        gtk_widget_set_halign(yy_local_status_lbl, GTK_ALIGN_END);
        let yy_local_dl_bar = gtk_progress_bar_new();
        add_class(yy_local_dl_bar, "sh-bento-bar");
        add_class(yy_local_dl_bar, "bar-info");
        gtk_progress_bar_set_show_text(yy_local_dl_bar, 0);
        gtk_widget_set_size_request(yy_local_dl_bar, 290, -1);
        gtk_widget_set_no_show_all(yy_local_dl_bar, 1);
        gtk_widget_set_visible(yy_local_dl_bar, 0);
        gtk_box_pack_start(dl_ctrl, yy_local_dl_btn, 0, 0, 0);
        gtk_box_pack_start(dl_ctrl, yy_local_status_lbl, 0, 0, 0);
        gtk_box_pack_start(dl_ctrl, yy_local_dl_bar, 0, 0, 0);
        gtk_box_pack_start(
            yy_local_box,
            make_row("Runtime & model", "~/.local/share/ferrite/dictation", dl_ctrl),
            0, 0, 0,
        );
        gtk_widget_show_all(yy_local_box);
        gtk_widget_set_no_show_all(yy_local_box, 1);
        gtk_box_pack_start(grp_yy_srv, yy_local_box, 0, 0, 0);
        gtk_box_pack_start(dict_body, grp_yy_srv, 0, 0, 0);

        let grp_yy_beh = make_group("Hotkey & Audio");
        let yy_chord_btn = make_icon_button(
            "ferrite-keyboard-symbolic",
            &yapyap::format_chord_human(&yy_cfg.hotkey_chord),
            Some("sh-chord-btn"),
        );
        attach_squircle(yy_chord_btn, SquircleKind::Chord);
        gtk_widget_set_size_request(yy_chord_btn, 290, -1);
        gtk_box_pack_start(
            grp_yy_beh,
            make_row("Push-to-talk hotkey", "Click, then hold keys to record", yy_chord_btn),
            0, 0, 0,
        );

        let yy_mic_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(yy_mic_combo, 290, -1);
        gtk_box_pack_start(
            grp_yy_beh,
            make_row("Dictation microphone", "", yy_mic_combo),
            0, 0, 0,
        );

        let yy_mode_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(yy_mode_combo, 290, -1);
        combo_append(yy_mode_combo, "type", "Type (Wayland keyboard)");
        combo_append(yy_mode_combo, "stdout", "Print to stdout");
        set_combo_id(yy_mode_combo, &yy_cfg.output_mode);
        gtk_box_pack_start(
            grp_yy_beh,
            make_row("Output mode", "", yy_mode_combo),
            0, 0, 0,
        );

        let yy_duck_sw = gtk_switch_new();
        gtk_switch_set_active(yy_duck_sw, if yy_cfg.ducking_enabled { 1 } else { 0 });
        gtk_box_pack_start(
            grp_yy_beh,
            make_row("Audio ducking", "Lower playback volume while speaking", yy_duck_sw),
            0, 0, 0,
        );

        let duck_ctrl = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
        let yy_duck_scale = gtk_scale_new_with_range(GTK_ORIENTATION_HORIZONTAL, 0.0, 100.0, 5.0);
        gtk_scale_set_draw_value(yy_duck_scale, 0);
        gtk_widget_set_size_request(yy_duck_scale, 160, -1);
        let duck_pct = (yy_cfg.ducking_volume * 100.0).round() as u32;
        gtk_range_set_value(yy_duck_scale, duck_pct as f64);
        let yy_duck_val_lbl = make_label(&format!("{duck_pct}%"), "sh-value-mono");
        gtk_widget_set_size_request(yy_duck_val_lbl, 42, -1);
        gtk_label_set_xalign(yy_duck_val_lbl, 1.0);
        gtk_box_pack_start(duck_ctrl, yy_duck_scale, 1, 1, 0);
        gtk_box_pack_start(duck_ctrl, yy_duck_val_lbl, 0, 0, 0);
        gtk_box_pack_start(
            grp_yy_beh,
            make_row("Ducking level", "", duck_ctrl),
            0, 0, 0,
        );
        gtk_box_pack_start(dict_body, grp_yy_beh, 0, 0, 0);

        let p_dict = cstr("dictation");
        gtk_stack_add_named(stack, wrap_scroll(dict_body), p_dict.as_ptr());

        // ================= PAGE 3: KEYBOARD =================
        let inp = input::load_settings();
        let kb_body = make_page_box();

        let grp_kb_lay = make_group("Layout & Modifiers");
        let kb_layout_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(kb_layout_combo, 260, -1);
        for &(code, label) in input::XKB_LAYOUTS {
            combo_append(kb_layout_combo, code, label);
        }
        if !input::XKB_LAYOUTS.iter().any(|&(c, _)| c == inp.xkb_layout) && !inp.xkb_layout.is_empty() {
            combo_append(kb_layout_combo, &inp.xkb_layout, &inp.xkb_layout);
        }
        set_combo_id(kb_layout_combo, if inp.xkb_layout.is_empty() { "us" } else { &inp.xkb_layout });
        gtk_box_pack_start(
            grp_kb_lay,
            make_row("Keyboard layout", "", kb_layout_combo),
            0, 0, 0,
        );

        let kb_variant_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(kb_variant_combo, 260, -1);
        for &(code, label) in input::XKB_VARIANTS {
            combo_append(kb_variant_combo, code, label);
        }
        if !input::XKB_VARIANTS.iter().any(|&(c, _)| c == inp.xkb_variant) && !inp.xkb_variant.is_empty() {
            combo_append(kb_variant_combo, &inp.xkb_variant, &inp.xkb_variant);
        }
        set_combo_id(kb_variant_combo, &inp.xkb_variant);
        gtk_box_pack_start(
            grp_kb_lay,
            make_row("Layout variant", "", kb_variant_combo),
            0, 0, 0,
        );

        let kb_caps_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(kb_caps_combo, 260, -1);
        for &(code, label) in input::CAPS_OPTIONS {
            combo_append(kb_caps_combo, code, label);
        }
        set_combo_id(kb_caps_combo, &inp.caps_option);
        gtk_box_pack_start(
            grp_kb_lay,
            make_row("Caps Lock behavior", "", kb_caps_combo),
            0, 0, 0,
        );

        let kb_swap_win_sw = gtk_switch_new();
        gtk_switch_set_active(kb_swap_win_sw, if inp.swap_lalt_lwin { 1 } else { 0 });
        gtk_box_pack_start(
            grp_kb_lay,
            make_row("Swap Left Alt and Super", "macOS-style modifier layout", kb_swap_win_sw),
            0, 0, 0,
        );

        let kb_swap_ctl_sw = gtk_switch_new();
        gtk_switch_set_active(kb_swap_ctl_sw, if inp.swap_lalt_lctl { 1 } else { 0 });
        gtk_box_pack_start(
            grp_kb_lay,
            make_row("Swap Left Alt and Control", "", kb_swap_ctl_sw),
            0, 0, 0,
        );
        gtk_box_pack_start(kb_body, grp_kb_lay, 0, 0, 0);

        let grp_kb_rep = make_group("Repeat & Boot State");
        let (kb_rate_w, kb_rate_step) = make_stepper(inp.repeat_rate, 10, 100, 5, "/s");
        gtk_box_pack_start(
            grp_kb_rep,
            make_row("Repeat rate", "", kb_rate_w),
            0, 0, 0,
        );

        let (kb_delay_w, kb_delay_step) = make_stepper(inp.repeat_delay, 100, 1000, 25, "ms");
        gtk_box_pack_start(
            grp_kb_rep,
            make_row("Repeat delay", "", kb_delay_w),
            0, 0, 0,
        );

        let kb_numlock_sw = gtk_switch_new();
        gtk_switch_set_active(kb_numlock_sw, if inp.numlock { 1 } else { 0 });
        gtk_box_pack_start(
            grp_kb_rep,
            make_row("NumLock on login", "", kb_numlock_sw),
            0, 0, 0,
        );
        gtk_box_pack_start(kb_body, grp_kb_rep, 0, 0, 0);

        let p_kb = cstr("keyboard");
        gtk_stack_add_named(stack, wrap_scroll(kb_body), p_kb.as_ptr());

        // ================= PAGE 4: MOUSE =================
        let ms_body = make_page_box();

        let grp_ms_ptr = make_group("Pointer & Acceleration");
        let ms_accel_combo = gtk_combo_box_text_new();
        combo_append(ms_accel_combo, "flat", "Flat (raw 1:1 tracking)");
        combo_append(ms_accel_combo, "adaptive", "Adaptive acceleration");
        set_combo_id(ms_accel_combo, &inp.accel_profile);
        gtk_box_pack_start(
            grp_ms_ptr,
            make_row("Acceleration profile", "", ms_accel_combo),
            0, 0, 0,
        );

        let spd_ctrl = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
        let ms_speed_scale = gtk_scale_new_with_range(GTK_ORIENTATION_HORIZONTAL, -1.0, 1.0, 0.05);
        gtk_scale_set_draw_value(ms_speed_scale, 0);
        gtk_widget_set_size_request(ms_speed_scale, 180, -1);
        gtk_range_set_value(ms_speed_scale, inp.pointer_speed);
        let ms_speed_lbl = make_label(&format!("{:+.2}", inp.pointer_speed), "sh-value-mono");
        gtk_widget_set_size_request(ms_speed_lbl, 46, -1);
        gtk_label_set_xalign(ms_speed_lbl, 1.0);
        gtk_box_pack_start(spd_ctrl, ms_speed_scale, 1, 1, 0);
        gtk_box_pack_start(spd_ctrl, ms_speed_lbl, 0, 0, 0);
        gtk_box_pack_start(
            grp_ms_ptr,
            make_row("Pointer speed", "", spd_ctrl),
            0, 0, 0,
        );

        let scr_ctrl = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
        let ms_scroll_scale = gtk_scale_new_with_range(GTK_ORIENTATION_HORIZONTAL, 0.2, 4.0, 0.1);
        gtk_scale_set_draw_value(ms_scroll_scale, 0);
        gtk_widget_set_size_request(ms_scroll_scale, 180, -1);
        gtk_range_set_value(ms_scroll_scale, inp.scroll_factor);
        let ms_scroll_lbl = make_label(&format!("{:.1}×", inp.scroll_factor), "sh-value-mono");
        gtk_widget_set_size_request(ms_scroll_lbl, 46, -1);
        gtk_label_set_xalign(ms_scroll_lbl, 1.0);
        gtk_box_pack_start(scr_ctrl, ms_scroll_scale, 1, 1, 0);
        gtk_box_pack_start(scr_ctrl, ms_scroll_lbl, 0, 0, 0);
        gtk_box_pack_start(
            grp_ms_ptr,
            make_row("Scroll wheel speed", "", scr_ctrl),
            0, 0, 0,
        );
        gtk_box_pack_start(ms_body, grp_ms_ptr, 0, 0, 0);

        let grp_ms_btn = make_group("Scrolling & Buttons");
        let ms_natural_sw = gtk_switch_new();
        gtk_switch_set_active(ms_natural_sw, if inp.natural_scroll { 1 } else { 0 });
        gtk_box_pack_start(
            grp_ms_btn,
            make_row("Natural scrolling", "", ms_natural_sw),
            0, 0, 0,
        );

        let ms_left_sw = gtk_switch_new();
        gtk_switch_set_active(ms_left_sw, if inp.left_handed { 1 } else { 0 });
        gtk_box_pack_start(
            grp_ms_btn,
            make_row("Left-handed buttons", "", ms_left_sw),
            0, 0, 0,
        );

        let ms_middle_sw = gtk_switch_new();
        gtk_switch_set_active(ms_middle_sw, if inp.middle_emulation { 1 } else { 0 });
        gtk_box_pack_start(
            grp_ms_btn,
            make_row("Middle-click emulation", "Left + right click together", ms_middle_sw),
            0, 0, 0,
        );

        let (ms_dblclick_w, ms_dblclick_step) = make_stepper(inp.double_click_time, 150, 1200, 25, "ms");
        gtk_box_pack_start(
            grp_ms_btn,
            make_row("Double-click interval", "", ms_dblclick_w),
            0, 0, 0,
        );
        gtk_box_pack_start(ms_body, grp_ms_btn, 0, 0, 0);

        let grp_ms_dev = make_group("Detected Input Devices");
        let ms_devices_box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        let devs = input::list_input_devices();
        if devs.is_empty() {
            gtk_box_pack_start(
                ms_devices_box,
                make_label("No readable /dev/input/event* devices (requires input group)", "sh-row-subtitle"),
                0, 0, 4,
            );
        } else {
            for (node, name, kind) in devs {
                let drow = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 10);
                add_class(drow, "sh-device-row");
                let icon_name = if kind.contains("Keyboard") {
                    "ferrite-keyboard-symbolic"
                } else {
                    "ferrite-mouse-symbolic"
                };
                let ico = make_icon(icon_name, 14);
                add_class(ico, "sh-nav-icon");
                let nm = make_label(&name, "sh-row-title");
                let meta = make_label(&format!("{kind} · {node}"), "sh-value-muted");
                gtk_box_pack_start(drow, ico, 0, 0, 0);
                gtk_box_pack_start(drow, nm, 1, 1, 0);
                gtk_box_pack_end(drow, meta, 0, 0, 0);
                gtk_box_pack_start(ms_devices_box, drow, 0, 0, 0);
            }
        }
        gtk_box_pack_start(grp_ms_dev, ms_devices_box, 0, 0, 0);
        gtk_box_pack_start(ms_body, grp_ms_dev, 0, 0, 0);

        let p_ms = cstr("mouse");
        gtk_stack_add_named(stack, wrap_scroll(ms_body), p_ms.as_ptr());

        // ================= PAGE 5: SHORTCUTS =================
        let sc_body = make_page_box();
        let add_sc_group = |title: &str, items: &[(&str, &str)]| {
            let g = make_group(title);
            for &(action, keys) in items {
                let kcap = make_label(keys, "sh-shortcut-key");
                gtk_box_pack_start(g, make_row(action, "", kcap), 0, 0, 0);
            }
            gtk_box_pack_start(sc_body, g, 0, 0, 0);
        };
        add_sc_group(
            "Applications",
            &[
                ("App launcher", "Super + D  /  Alt + Space"),
                ("Terminal", "Super + Enter"),
                ("Files", "Super + E"),
                ("Settings", "Super + ,"),
                ("Browser (Helium)", "Super + B"),
                ("Antigravity CLI", "Super + A"),
                ("Screenshot", "Super + Shift + S"),
            ],
        );
        add_sc_group(
            "Windows",
            &[
                ("Switch windows", "Alt + Tab"),
                ("Snap left / right", "Super + ← / →"),
                ("Maximize / restore", "Super + ↑ / ↓"),
                ("Fullscreen", "Super + F"),
                ("Close window", "Super + Q"),
                ("Drag borderless window", "Alt + Left Drag"),
            ],
        );
        add_sc_group(
            "Desktop",
            &[
                ("Toggle taskbar", "Super + /"),
                ("Reload compositor config", "Super + Shift + C"),
                ("Exit to shell", "Super + Shift + E"),
            ],
        );
        let p_sc = cstr("shortcuts");
        gtk_stack_add_named(stack, wrap_scroll(sc_body), p_sc.as_ptr());

        // ================= PAGE 6: DISPLAY =================
        let disp = system::query_display();
        let disp_body = make_page_box();

        let grp_disp = make_group("Primary Monitor");
        let out_summary = if disp.model.is_empty() {
            disp.output_name.clone()
        } else {
            format!("{} ({})", disp.output_name, disp.model)
        };
        let disp_out_lbl = make_label(&out_summary, "sh-value-mono");
        gtk_box_pack_start(
            grp_disp,
            make_row("Active output", "", disp_out_lbl),
            0, 0, 0,
        );

        let disp_mode_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(disp_mode_combo, 220, -1);
        if disp.modes.is_empty() {
            combo_append(disp_mode_combo, "Auto", "Auto");
            set_combo_id(disp_mode_combo, "Auto");
        } else {
            for m in &disp.modes {
                combo_append(disp_mode_combo, m, m);
            }
            if !disp.current_mode.is_empty() {
                set_combo_id(disp_mode_combo, &disp.current_mode);
            } else {
                gtk_combo_box_set_active(disp_mode_combo, 0);
            }
        }
        gtk_box_pack_start(
            grp_disp,
            make_row("Resolution & refresh", "", disp_mode_combo),
            0, 0, 0,
        );

        let disp_scale_combo = gtk_combo_box_text_new();
        gtk_widget_set_size_request(disp_scale_combo, 220, -1);
        for &(val, lbl) in &[
            ("1", "1.00× (Native 1:1)"),
            ("1.25", "1.25×"),
            ("1.3333334", "1.333× (Exact 4/3 HiDPI)"),
            ("1.5", "1.50×"),
            ("2", "2.00× (Retina)"),
        ] {
            combo_append(disp_scale_combo, val, lbl);
        }
        let scale_match = if disp.current_scale.starts_with("1.33") {
            "1.3333334"
        } else if disp.current_scale.starts_with("1.25") {
            "1.25"
        } else if disp.current_scale.starts_with("1.5") {
            "1.5"
        } else if disp.current_scale.starts_with("2") {
            "2"
        } else {
            "1"
        };
        set_combo_id(disp_scale_combo, scale_match);
        gtk_box_pack_start(
            grp_disp,
            make_row("Display scale", "", disp_scale_combo),
            0, 0, 0,
        );
        gtk_box_pack_start(disp_body, grp_disp, 0, 0, 0);

        let p_disp = cstr("display");
        gtk_stack_add_named(stack, wrap_scroll(disp_body), p_disp.as_ptr());

        // ================= PAGE 7: SENSORS =================
        let sens_body = make_page_box();

        let grp_sens = make_group("Hardware Telemetry");
        let bento = gtk_grid_new();
        gtk_grid_set_row_spacing(bento, 12);
        gtk_grid_set_column_spacing(bento, 12);
        gtk_grid_set_column_homogeneous(bento, 1);

        let (c_temp, bento_temp_val, bento_temp_sub, bento_temp_bar) =
            make_bento_card("ferrite-thermometer-symbolic", "CPU Thermal");
        let (c_pwr, bento_pwr_val, bento_pwr_sub, bento_pwr_bar) =
            make_bento_card("ferrite-zap-symbolic", "Power & Clock");
        let (c_mem, bento_mem_val, bento_mem_sub, bento_mem_bar) =
            make_bento_card("ferrite-memory-symbolic", "Memory");
        let (c_nvme, bento_nvme_val, bento_nvme_sub, bento_nvme_bar) =
            make_bento_card("ferrite-nvme-symbolic", "NVMe Storage");

        gtk_grid_attach(bento, c_temp, 0, 0, 1, 1);
        gtk_grid_attach(bento, c_pwr, 1, 0, 1, 1);
        gtk_grid_attach(bento, c_mem, 0, 1, 1, 1);
        gtk_grid_attach(bento, c_nvme, 1, 1, 1, 1);

        let bento_board_card = gtk_box_new(GTK_ORIENTATION_VERTICAL, 6);
        add_class(bento_board_card, "sh-bento-card");
        attach_squircle(bento_board_card, SquircleKind::Card);
        gtk_widget_set_no_show_all(bento_board_card, 1);
        let b_hdr = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 8);
        let b_ico = make_icon("ferrite-fan-symbolic", 15);
        add_class(b_ico, "sh-nav-icon");
        gtk_box_pack_start(b_hdr, b_ico, 0, 0, 0);
        gtk_box_pack_start(b_hdr, make_label("Fans, Board & Voltages", "sh-bento-label"), 1, 1, 0);
        gtk_box_pack_start(bento_board_card, b_hdr, 0, 0, 0);
        let bento_board_box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        gtk_box_pack_start(bento_board_card, bento_board_box, 0, 0, 0);
        gtk_widget_show_all(b_hdr);
        gtk_grid_attach(bento, bento_board_card, 0, 2, 2, 1);

        gtk_box_pack_start(grp_sens, bento, 0, 0, 0);
        gtk_box_pack_start(sens_body, grp_sens, 0, 0, 0);

        let p_sens = cstr("sensors");
        gtk_stack_add_named(stack, wrap_scroll(sens_body), p_sens.as_ptr());

        // ================= PAGE 8: ABOUT =================
        let about_body = make_page_box();

        let about_hero = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 16);
        add_class(about_hero, "sh-about-hero");
        attach_squircle(about_hero, SquircleKind::Card);
        let hero_ico = make_icon("ferrite-os", 48);
        let hero_col = gtk_box_new(GTK_ORIENTATION_VERTICAL, 3);
        gtk_widget_set_valign(hero_col, GTK_ALIGN_CENTER);
        gtk_box_pack_start(hero_col, make_label("Ferrite OS", "sh-about-name"), 0, 0, 0);
        gtk_box_pack_start(hero_col, make_label("Standalone x86_64 Rust kernel & Wayland desktop", "sh-about-sub"), 0, 0, 0);
        gtk_box_pack_start(about_hero, hero_ico, 0, 0, 0);
        gtk_box_pack_start(about_hero, hero_col, 1, 1, 0);
        gtk_box_pack_start(about_body, about_hero, 0, 0, 0);

        let grp_about = make_group("System");
        let sys_os_lbl = make_label("Ferrite OS", "sh-value-mono");
        let sys_kernel_lbl = make_label("—", "sh-value-mono");
        let sys_cpu_lbl = make_label("—", "sh-value-mono");
        let sys_uptime_lbl = make_label("—", "sh-value-mono");
        gtk_box_pack_start(grp_about, make_row("Operating system", "", sys_os_lbl), 0, 0, 0);
        gtk_box_pack_start(grp_about, make_row("Kernel", "", sys_kernel_lbl), 0, 0, 0);
        gtk_box_pack_start(grp_about, make_row("Processor", "", sys_cpu_lbl), 0, 0, 0);
        gtk_box_pack_start(grp_about, make_row("Uptime", "", sys_uptime_lbl), 0, 0, 0);
        gtk_box_pack_start(about_body, grp_about, 0, 0, 0);

        let p_about = cstr("about");
        gtk_stack_add_named(stack, wrap_scroll(about_body), p_about.as_ptr());

        // Docked full-bleed footer bar: exact 56px height matching sidebar footer, only shown on editable pages
        let footer_bar = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 12);
        add_class(footer_bar, "sh-status-bar");
        gtk_widget_set_size_request(footer_bar, -1, 56);
        let status_label = make_label("", "sh-status-text");
        gtk_widget_set_valign(status_label, GTK_ALIGN_CENTER);
        let save_btn = make_icon_button("ferrite-save-symbolic", "Save & Apply", Some("suggested-action"));
        attach_squircle(save_btn, SquircleKind::Cta);
        gtk_widget_set_valign(save_btn, GTK_ALIGN_CENTER);
        gtk_box_pack_start(footer_bar, status_label, 1, 1, 0);
        gtk_box_pack_end(footer_bar, save_btn, 0, 0, 0);
        gtk_widget_show_all(footer_bar);
        gtk_widget_set_no_show_all(footer_bar, 1);
        gtk_widget_set_visible(footer_bar, 0);
        gtk_box_pack_end(right_v, footer_bar, 0, 0, 0);

        // Allocate state
        let app_ptr = Box::into_raw(Box::new(App {
            window,
            search_entry,
            search_keycap,
            search_clear_btn,
            nav_list,
            nav_entries,
            stack,
            pane_title,
            footer_bar,
            status_label,
            active_page: "sound",
            updating_ui: false,

            vol_scale,
            vol_val_lbl,
            mute_btn,
            out_combo,
            in_combo,
            chime_btn,
            mic_test_btn,
            mic_bar,
            mic_pct_lbl,
            mic_err_lbl,
            cards: Vec::new(),
            outputs: Vec::new(),
            inputs: Vec::new(),
            mix_card: None,
            vol: VolumeState { available: false, via_proc: false, pct: 100, muted: false },
            target_is_auto: true,
            target: None,
            capture_target: None,
            last_out_sig: String::new(),
            last_in_sig: String::new(),
            playing_chime: Arc::new(AtomicBool::new(false)),
            mic_stop: None,
            mic_hear: Arc::new(AtomicBool::new(false)),
            mic_level_milli: Arc::new(AtomicU32::new(0)),
            mic_status: Arc::new(Mutex::new(String::new())),

            yy_cfg,
            yy_state_pill,
            yy_daemon_sw,
            yy_autostart_sw,
            yy_url_entry,
            yy_token_entry,
            yy_test_btn,
            yy_test_lbl,
            yy_seg_remote,
            yy_seg_local,
            yy_remote_box,
            yy_local_box,
            yy_local_model_combo,
            yy_local_status_lbl,
            yy_local_dl_btn,
            yy_local_dl_bar,
            yy_dl_prog: Arc::new(Mutex::new(DownloadProgress::default())),
            yy_chord_btn,
            yy_chord_recording: false,
            yy_chord_held: Vec::new(),
            yy_chord_captured: Vec::new(),
            yy_mic_combo,
            yy_mode_combo,
            yy_duck_sw,
            yy_duck_scale,
            yy_duck_val_lbl,
            yy_last_lbl,
            yy_testing: Arc::new(AtomicBool::new(false)),
            yy_test_result: Arc::new(Mutex::new(None)),

            inp,
            kb_layout_combo,
            kb_variant_combo,
            kb_caps_combo,
            kb_swap_win_sw,
            kb_swap_ctl_sw,
            kb_rate_step,
            kb_delay_step,
            kb_numlock_sw,

            ms_accel_combo,
            ms_speed_scale,
            ms_speed_lbl,
            ms_scroll_scale,
            ms_scroll_lbl,
            ms_natural_sw,
            ms_left_sw,
            ms_middle_sw,
            ms_dblclick_step,

            disp,
            disp_mode_combo,
            disp_scale_combo,

            rapl: RaplTracker::new(),
            sys_os_lbl,
            sys_kernel_lbl,
            sys_cpu_lbl,
            sys_uptime_lbl,
            bento_temp_val,
            bento_temp_sub,
            bento_temp_bar,
            bento_pwr_val,
            bento_pwr_sub,
            bento_pwr_bar,
            bento_mem_val,
            bento_mem_sub,
            bento_mem_bar,
            bento_nvme_val,
            bento_nvme_sub,
            bento_nvme_bar,
            bento_board_card,
            bento_board_box,
        }));
        let app_void = app_ptr as *mut c_void;

        // Wire signals
        connect(window, "destroy", on_destroy as *const c_void, app_void);
        connect(window, "button-press-event", on_window_edge_press as *const c_void, app_void);
        connect(hdr_ebox, "button-press-event", on_window_drag_press as *const c_void, app_void);
        connect(rail_foot_ebox, "button-press-event", on_window_drag_press as *const c_void, app_void);
        connect(window, "key-press-event", on_key_press as *const c_void, app_void);
        connect(window, "key-release-event", on_key_release as *const c_void, app_void);
        connect(close_btn, "clicked", on_close_clicked as *const c_void, app_void);
        connect(nav_list, "row-selected", on_nav_selected as *const c_void, app_void);
        connect(search_entry, "changed", on_search_changed as *const c_void, app_void);
        connect(search_clear_btn, "clicked", on_search_clear_clicked as *const c_void, app_void);

        connect(vol_scale, "value-changed", on_vol_changed as *const c_void, app_void);
        connect(mute_btn, "clicked", on_mute_clicked as *const c_void, app_void);
        connect(out_combo, "changed", on_output_changed as *const c_void, app_void);
        connect(in_combo, "changed", on_input_changed as *const c_void, app_void);
        connect(chime_btn, "clicked", on_chime_clicked as *const c_void, app_void);
        connect(mic_test_btn, "clicked", on_mic_test_clicked as *const c_void, app_void);
        connect(mic_hear_switch, "notify::active", on_mic_hear_toggled as *const c_void, app_void);

        connect(yy_chord_btn, "clicked", on_yy_chord_clicked as *const c_void, app_void);
        connect(yy_duck_scale, "value-changed", on_yy_duck_changed as *const c_void, app_void);
        connect(yy_token_entry, "icon-press", on_yy_token_icon_press as *const c_void, app_void);
        connect(yy_test_btn, "clicked", on_yy_test_clicked as *const c_void, app_void);
        connect(yy_seg_remote, "clicked", on_yy_mode_remote_clicked as *const c_void, app_void);
        connect(yy_seg_local, "clicked", on_yy_mode_local_clicked as *const c_void, app_void);
        connect(yy_local_model_combo, "changed", on_yy_local_model_changed as *const c_void, app_void);
        connect(yy_local_dl_btn, "clicked", on_yy_local_download_clicked as *const c_void, app_void);
        connect(yy_daemon_sw, "notify::active", on_yy_daemon_toggled as *const c_void, app_void);

        connect(ms_speed_scale, "value-changed", on_ms_speed_changed as *const c_void, app_void);
        connect(ms_scroll_scale, "value-changed", on_ms_scroll_changed as *const c_void, app_void);
        connect(save_btn, "clicked", on_footer_save_clicked as *const c_void, app_void);

        let app_ref = &mut *app_ptr;
        rebuild_local_model_combo(app_ref);
        refresh_local_whisper_ui(app_ref);
        refresh_sound(app_ref);
        refresh_yapyap_state(app_ref);
        refresh_sensors(app_ref);
        select_page(app_ref, &initial_page);

        g_timeout_add(1100, on_slow_poll, app_void);
        g_timeout_add(60, on_mic_meter_tick, app_void);

        gtk_widget_show_all(window);
        gtk_main();

        drop(Box::from_raw(app_ptr));
    }
}
