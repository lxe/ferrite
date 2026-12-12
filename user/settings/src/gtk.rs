//! Minimal GTK3 / GDK / GLib FFI + Ferrite-Dark widget builders.
#![allow(dead_code)]

use std::ffi::{CStr, CString, c_char, c_double, c_int, c_uint, c_ulong, c_void};
use std::ptr;

#[repr(C)]
pub struct GList {
    pub data: *mut c_void,
    pub next: *mut GList,
    pub prev: *mut GList,
}

#[repr(C)]
pub struct GdkEventKey {
    pub typ: c_int,
    pub window: *mut c_void,
    pub send_event: i8,
    pub time: u32,
    pub state: u32,
    pub keyval: u32,
    pub length: c_int,
    pub string: *mut c_char,
    pub hardware_keycode: u16,
    pub group: u8,
    pub is_modifier: u32,
}

#[repr(C)]
pub struct GdkEventScroll {
    pub typ: c_int,
    pub window: *mut c_void,
    pub send_event: i8,
    pub time: u32,
    pub x: c_double,
    pub y: c_double,
    pub state: u32,
    pub direction: c_int,
    pub device: *mut c_void,
    pub x_root: c_double,
    pub y_root: c_double,
    pub delta_x: c_double,
    pub delta_y: c_double,
}

#[repr(C)]
pub struct GdkEventButton {
    pub typ: c_int,
    pub window: *mut c_void,
    pub send_event: i8,
    pub time: u32,
    pub x: c_double,
    pub y: c_double,
    pub axes: *mut c_double,
    pub state: u32,
    pub button: c_uint,
    pub device: *mut c_void,
    pub x_root: c_double,
    pub y_root: c_double,
}

pub const GDK_BUTTON_PRESS: c_int = 4;
pub const GDK_BUTTON_PRESS_MASK: c_int = 1 << 8;
pub const GDK_SCROLL_UP: c_int = 0;
pub const GDK_SCROLL_DOWN: c_int = 1;
pub const GDK_SCROLL_SMOOTH: c_int = 4;
pub const GDK_SCROLL_MASK: c_int = 1 << 21;
pub const GDK_SMOOTH_SCROLL_MASK: c_int = 1 << 23;

pub const GTK_WINDOW_TOPLEVEL: c_int = 0;
pub const GTK_ORIENTATION_HORIZONTAL: c_int = 0;
pub const GTK_ORIENTATION_VERTICAL: c_int = 1;
pub const GTK_ALIGN_FILL: c_int = 0;
pub const GTK_ALIGN_START: c_int = 1;
pub const GTK_ALIGN_END: c_int = 2;
pub const GTK_ALIGN_CENTER: c_int = 3;
pub const GTK_ALIGN_BASELINE: c_int = 4;
pub const GTK_POLICY_AUTOMATIC: c_int = 1;
pub const GTK_POLICY_NEVER: c_int = 2;
pub const GTK_SELECTION_SINGLE: c_int = 1;
pub const GTK_SELECTION_NONE: c_int = 0;
pub const GTK_ICON_SIZE_MENU: c_int = 1;
pub const GTK_ICON_SIZE_BUTTON: c_int = 4;
pub const GTK_ICON_SIZE_DND: c_int = 5;
pub const GTK_STACK_TRANSITION_CROSSFADE: c_int = 1;
pub const GTK_STYLE_PROVIDER_PRIORITY_APPLICATION: c_uint = 600;
pub const GTK_STYLE_PROVIDER_PRIORITY_USER: c_uint = 800;
pub const GTK_ENTRY_ICON_PRIMARY: c_int = 0;
pub const GTK_ENTRY_ICON_SECONDARY: c_int = 1;

pub const GTK_STATE_FLAG_ACTIVE: c_uint = 1 << 0;
pub const GTK_STATE_FLAG_PRELIGHT: c_uint = 1 << 1;
pub const GTK_STATE_FLAG_SELECTED: c_uint = 1 << 2;
pub const GTK_STATE_FLAG_INSENSITIVE: c_uint = 1 << 3;
pub const GTK_STATE_FLAG_CHECKED: c_uint = 1 << 11;

pub const GDK_CONTROL_MASK: u32 = 1 << 2;
pub const GDK_KEY_ESCAPE: u32 = 0xff1b;
pub const GDK_KEY_SLASH: u32 = 0x002f;
pub const GDK_KEY_Q: u32 = 0x0071;
pub const GDK_KEY_W: u32 = 0x0077;
pub const GDK_KEY_F: u32 = 0x0066;

unsafe extern "C" {
    pub fn g_set_prgname(prgname: *const c_char);
    pub fn g_set_application_name(name: *const c_char);
    pub fn g_free(ptr: *mut c_void);
    pub fn g_list_free(list: *mut GList);
    pub fn g_object_unref(obj: *mut c_void);
    pub fn g_object_set_data_full(
        obj: *mut c_void,
        key: *const c_char,
        data: *mut c_void,
        destroy: Option<extern "C" fn(*mut c_void)>,
    );
    pub fn g_object_get_data(obj: *mut c_void, key: *const c_char) -> *mut c_void;
    pub fn g_signal_connect_data(
        instance: *mut c_void,
        signal: *const c_char,
        handler: *const c_void,
        data: *mut c_void,
        destroy: *const c_void,
        flags: c_int,
    ) -> c_ulong;
    pub fn g_timeout_add(
        ms: c_uint,
        func: extern "C" fn(*mut c_void) -> c_int,
        data: *mut c_void,
    ) -> c_uint;
    pub fn g_idle_add(
        func: extern "C" fn(*mut c_void) -> c_int,
        data: *mut c_void,
    ) -> c_uint;

    pub fn gtk_init(argc: *mut c_int, argv: *mut *mut *mut c_char);
    pub fn gtk_main();
    pub fn gtk_main_quit();

    pub fn gdk_screen_get_default() -> *mut c_void;
    pub fn gdk_screen_get_rgba_visual(screen: *mut c_void) -> *mut c_void;
    pub fn gtk_css_provider_new() -> *mut c_void;
    pub fn gtk_css_provider_load_from_data(
        p: *mut c_void,
        data: *const c_char,
        len: isize,
        err: *mut *mut c_void,
    ) -> c_int;
    pub fn gtk_style_context_add_provider_for_screen(
        screen: *mut c_void,
        prov: *mut c_void,
        prio: c_uint,
    );

    pub fn gtk_window_new(typ: c_int) -> *mut c_void;
    pub fn gtk_window_set_title(win: *mut c_void, title: *const c_char);
    pub fn gtk_window_set_default_size(win: *mut c_void, w: c_int, h: c_int);
    pub fn gtk_window_set_resizable(win: *mut c_void, resizable: c_int);
    pub fn gtk_window_set_decorated(win: *mut c_void, decorated: c_int);
    pub fn gtk_window_set_titlebar(win: *mut c_void, titlebar: *mut c_void);
    pub fn gtk_window_set_icon_name(win: *mut c_void, name: *const c_char);
    pub fn gtk_window_begin_move_drag(
        win: *mut c_void,
        button: c_int,
        root_x: c_int,
        root_y: c_int,
        timestamp: u32,
    );
    pub fn gtk_window_begin_resize_drag(
        win: *mut c_void,
        edge: c_int,
        button: c_int,
        root_x: c_int,
        root_y: c_int,
        timestamp: u32,
    );

    pub fn gtk_box_new(orientation: c_int, spacing: c_int) -> *mut c_void;
    pub fn gtk_box_pack_start(
        b: *mut c_void,
        child: *mut c_void,
        expand: c_int,
        fill: c_int,
        pad: c_uint,
    );
    pub fn gtk_box_pack_end(
        b: *mut c_void,
        child: *mut c_void,
        expand: c_int,
        fill: c_int,
        pad: c_uint,
    );

    pub fn gtk_container_add(c: *mut c_void, w: *mut c_void);
    pub fn gtk_container_set_border_width(c: *mut c_void, bw: c_uint);
    pub fn gtk_container_get_children(c: *mut c_void) -> *mut GList;

    pub fn gtk_widget_destroy(w: *mut c_void);
    pub fn gtk_widget_show(w: *mut c_void);
    pub fn gtk_widget_hide(w: *mut c_void);
    pub fn gtk_widget_show_all(w: *mut c_void);
    pub fn gtk_widget_get_visible(w: *mut c_void) -> c_int;
    pub fn gtk_widget_set_visible(w: *mut c_void, visible: c_int);
    pub fn gtk_widget_set_no_show_all(w: *mut c_void, no_show: c_int);
    pub fn gtk_widget_set_sensitive(w: *mut c_void, s: c_int);
    pub fn gtk_widget_set_halign(w: *mut c_void, align: c_int);
    pub fn gtk_widget_set_valign(w: *mut c_void, align: c_int);
    pub fn gtk_widget_set_hexpand(w: *mut c_void, expand: c_int);
    pub fn gtk_widget_set_vexpand(w: *mut c_void, expand: c_int);
    pub fn gtk_widget_set_size_request(w: *mut c_void, width: c_int, height: c_int);
    pub fn gtk_widget_set_margin_top(w: *mut c_void, m: c_int);
    pub fn gtk_widget_set_margin_bottom(w: *mut c_void, m: c_int);
    pub fn gtk_widget_set_margin_start(w: *mut c_void, m: c_int);
    pub fn gtk_widget_set_margin_end(w: *mut c_void, m: c_int);
    pub fn gtk_widget_add_events(w: *mut c_void, events: c_int);
    pub fn gtk_widget_set_visual(w: *mut c_void, visual: *mut c_void);
    pub fn gtk_widget_set_app_paintable(w: *mut c_void, paintable: c_int);
    pub fn gtk_widget_grab_focus(w: *mut c_void);
    pub fn gtk_widget_queue_draw(w: *mut c_void);
    pub fn gtk_widget_has_focus(w: *mut c_void) -> c_int;
    pub fn gtk_widget_set_tooltip_text(w: *mut c_void, text: *const c_char);
    pub fn gtk_widget_get_style_context(w: *mut c_void) -> *mut c_void;
    pub fn gtk_widget_get_allocated_width(w: *mut c_void) -> c_int;
    pub fn gtk_widget_get_allocated_height(w: *mut c_void) -> c_int;
    pub fn gtk_widget_get_state_flags(w: *mut c_void) -> c_uint;
    pub fn gtk_style_context_add_class(ctx: *mut c_void, name: *const c_char);
    pub fn gtk_style_context_remove_class(ctx: *mut c_void, name: *const c_char);
    pub fn gtk_style_context_has_class(ctx: *mut c_void, name: *const c_char) -> c_int;

    pub fn cairo_save(cr: *mut c_void);
    pub fn cairo_restore(cr: *mut c_void);
    pub fn cairo_set_operator(cr: *mut c_void, op: c_int);
    pub fn cairo_paint(cr: *mut c_void);
    pub fn cairo_clip(cr: *mut c_void);
    pub fn cairo_reset_clip(cr: *mut c_void);
    pub fn cairo_new_path(cr: *mut c_void);
    pub fn cairo_move_to(cr: *mut c_void, x: c_double, y: c_double);
    pub fn cairo_line_to(cr: *mut c_void, x: c_double, y: c_double);
    pub fn cairo_curve_to(
        cr: *mut c_void,
        x1: c_double,
        y1: c_double,
        x2: c_double,
        y2: c_double,
        x3: c_double,
        y3: c_double,
    );
    pub fn cairo_close_path(cr: *mut c_void);
    pub fn cairo_set_source_rgba(cr: *mut c_void, r: c_double, g: c_double, b: c_double, a: c_double);
    pub fn cairo_set_source(cr: *mut c_void, pat: *mut c_void);
    pub fn cairo_set_line_width(cr: *mut c_void, w: c_double);
    pub fn cairo_rectangle(cr: *mut c_void, x: c_double, y: c_double, w: c_double, h: c_double);
    pub fn cairo_fill(cr: *mut c_void);
    pub fn cairo_fill_preserve(cr: *mut c_void);
    pub fn cairo_stroke(cr: *mut c_void);
    pub fn cairo_pattern_create_linear(x0: c_double, y0: c_double, x1: c_double, y1: c_double) -> *mut c_void;
    pub fn cairo_pattern_add_color_stop_rgba(
        pat: *mut c_void,
        offset: c_double,
        r: c_double,
        g: c_double,
        b: c_double,
        a: c_double,
    );
    pub fn cairo_pattern_destroy(pat: *mut c_void);

    pub fn gtk_label_new(text: *const c_char) -> *mut c_void;
    pub fn gtk_label_set_text(lbl: *mut c_void, text: *const c_char);
    pub fn gtk_label_set_line_wrap(lbl: *mut c_void, wrap: c_int);
    pub fn gtk_label_set_xalign(lbl: *mut c_void, xalign: f32);
    pub fn gtk_label_set_selectable(lbl: *mut c_void, selectable: c_int);
    pub fn gtk_label_set_ellipsize(lbl: *mut c_void, mode: c_int);

    pub fn gtk_image_new_from_icon_name(icon_name: *const c_char, size: c_int) -> *mut c_void;
    pub fn gtk_image_set_pixel_size(img: *mut c_void, px: c_int);
    pub fn gtk_icon_theme_get_default() -> *mut c_void;
    pub fn gtk_icon_theme_prepend_search_path(theme: *mut c_void, path: *const c_char);

    pub fn gtk_button_new() -> *mut c_void;
    pub fn gtk_button_new_with_label(label: *const c_char) -> *mut c_void;
    pub fn gtk_button_new_from_icon_name(icon_name: *const c_char, size: c_int) -> *mut c_void;
    pub fn gtk_button_set_label(btn: *mut c_void, label: *const c_char);
    pub fn gtk_button_set_image(btn: *mut c_void, image: *mut c_void);
    pub fn gtk_button_set_always_show_image(btn: *mut c_void, always: c_int);

    pub fn gtk_switch_new() -> *mut c_void;
    pub fn gtk_switch_set_active(sw: *mut c_void, active: c_int);
    pub fn gtk_switch_get_active(sw: *mut c_void) -> c_int;

    pub fn gtk_check_button_new_with_label(label: *const c_char) -> *mut c_void;
    pub fn gtk_toggle_button_set_active(tb: *mut c_void, active: c_int);
    pub fn gtk_toggle_button_get_active(tb: *mut c_void) -> c_int;

    pub fn gtk_entry_new() -> *mut c_void;
    pub fn gtk_entry_set_text(e: *mut c_void, text: *const c_char);
    pub fn gtk_entry_get_text(e: *mut c_void) -> *const c_char;
    pub fn gtk_entry_set_placeholder_text(e: *mut c_void, text: *const c_char);
    pub fn gtk_entry_set_visibility(e: *mut c_void, visible: c_int);
    pub fn gtk_entry_get_visibility(e: *mut c_void) -> c_int;
    pub fn gtk_entry_set_width_chars(e: *mut c_void, chars: c_int);
    pub fn gtk_entry_set_alignment(e: *mut c_void, xalign: f32);
    pub fn gtk_entry_set_icon_from_icon_name(
        e: *mut c_void,
        pos: c_int,
        icon_name: *const c_char,
    );
    pub fn gtk_entry_set_icon_activatable(e: *mut c_void, pos: c_int, activatable: c_int);
    pub fn gtk_entry_set_icon_tooltip_text(e: *mut c_void, pos: c_int, tooltip: *const c_char);

    pub fn gtk_combo_box_text_new() -> *mut c_void;
    pub fn gtk_combo_box_text_append(cb: *mut c_void, id: *const c_char, text: *const c_char);
    pub fn gtk_combo_box_text_remove_all(cb: *mut c_void);
    pub fn gtk_combo_box_set_active_id(cb: *mut c_void, id: *const c_char) -> c_int;
    pub fn gtk_combo_box_get_active_id(cb: *mut c_void) -> *const c_char;
    pub fn gtk_combo_box_set_active(cb: *mut c_void, idx: c_int);
    pub fn gtk_combo_box_get_active(cb: *mut c_void) -> c_int;

    pub fn gtk_scale_new_with_range(
        orient: c_int,
        min: c_double,
        max: c_double,
        step: c_double,
    ) -> *mut c_void;
    pub fn gtk_scale_set_draw_value(scale: *mut c_void, draw: c_int);
    pub fn gtk_range_set_value(range: *mut c_void, val: c_double);
    pub fn gtk_range_get_value(range: *mut c_void) -> c_double;

    pub fn gtk_spin_button_new_with_range(
        min: c_double,
        max: c_double,
        step: c_double,
    ) -> *mut c_void;
    pub fn gtk_spin_button_set_value(sb: *mut c_void, val: c_double);
    pub fn gtk_spin_button_get_value_as_int(sb: *mut c_void) -> c_int;

    pub fn gtk_progress_bar_new() -> *mut c_void;
    pub fn gtk_progress_bar_set_fraction(pb: *mut c_void, frac: c_double);
    pub fn gtk_progress_bar_set_show_text(pb: *mut c_void, show: c_int);
    pub fn gtk_progress_bar_set_text(pb: *mut c_void, text: *const c_char);

    pub fn gtk_separator_new(orient: c_int) -> *mut c_void;

    pub fn gtk_scrolled_window_new(hadj: *mut c_void, vadj: *mut c_void) -> *mut c_void;
    pub fn gtk_scrolled_window_set_policy(sw: *mut c_void, hpol: c_int, vpol: c_int);

    pub fn gtk_stack_new() -> *mut c_void;
    pub fn gtk_stack_add_named(stack: *mut c_void, child: *mut c_void, name: *const c_char);
    pub fn gtk_stack_set_visible_child_name(stack: *mut c_void, name: *const c_char);
    pub fn gtk_stack_set_transition_type(stack: *mut c_void, typ: c_int);
    pub fn gtk_stack_set_transition_duration(stack: *mut c_void, ms: c_uint);

    pub fn gtk_list_box_new() -> *mut c_void;
    pub fn gtk_list_box_set_selection_mode(lb: *mut c_void, mode: c_int);
    pub fn gtk_list_box_select_row(lb: *mut c_void, row: *mut c_void);
    pub fn gtk_list_box_row_new() -> *mut c_void;

    pub fn gtk_event_box_new() -> *mut c_void;
    pub fn gtk_event_box_set_visible_window(eb: *mut c_void, vis: c_int);
    pub fn gtk_grid_new() -> *mut c_void;
    pub fn gtk_grid_set_row_spacing(g: *mut c_void, sp: c_uint);
    pub fn gtk_grid_set_column_spacing(g: *mut c_void, sp: c_uint);
    pub fn gtk_grid_set_column_homogeneous(g: *mut c_void, hom: c_int);
    pub fn gtk_grid_attach(
        g: *mut c_void,
        child: *mut c_void,
        left: c_int,
        top: c_int,
        width: c_int,
        height: c_int,
    );
    pub fn gtk_header_bar_set_show_close_button(hb: *mut c_void, show: c_int);
    pub fn gtk_header_bar_set_title(hb: *mut c_void, title: *const c_char);
}

pub fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_else(|_| CString::new("").unwrap())
}

pub fn add_class(w: *mut c_void, cls: &str) {
    let c = cstr(cls);
    unsafe {
        gtk_style_context_add_class(gtk_widget_get_style_context(w), c.as_ptr());
        gtk_widget_queue_draw(w);
    }
}

pub fn remove_class(w: *mut c_void, cls: &str) {
    let c = cstr(cls);
    unsafe {
        gtk_style_context_remove_class(gtk_widget_get_style_context(w), c.as_ptr());
        gtk_widget_queue_draw(w);
    }
}

pub fn set_label(w: *mut c_void, text: &str) {
    let c = cstr(text);
    unsafe { gtk_label_set_text(w, c.as_ptr()) };
}

pub fn set_btn_label(w: *mut c_void, text: &str) {
    let c = cstr(text);
    unsafe { gtk_button_set_label(w, c.as_ptr()) };
}

pub fn get_entry_text(e: *mut c_void) -> String {
    unsafe {
        let p = gtk_entry_get_text(e);
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

pub fn set_entry_text(e: *mut c_void, text: &str) {
    let c = cstr(text);
    unsafe { gtk_entry_set_text(e, c.as_ptr()) };
}

pub fn get_combo_id(cb: *mut c_void) -> Option<String> {
    unsafe {
        let p = gtk_combo_box_get_active_id(cb);
        if p.is_null() {
            None
        } else {
            Some(CStr::from_ptr(p).to_string_lossy().into_owned())
        }
    }
}

pub fn set_combo_id(cb: *mut c_void, id: &str) {
    let c = cstr(id);
    unsafe {
        gtk_combo_box_set_active_id(cb, c.as_ptr());
    }
}

pub fn combo_append(cb: *mut c_void, id: &str, text: &str) {
    let id_c = cstr(id);
    let txt_c = cstr(text);
    unsafe { gtk_combo_box_text_append(cb, id_c.as_ptr(), txt_c.as_ptr()) };
}

pub fn connect(obj: *mut c_void, sig: &str, cb: *const c_void, data: *mut c_void) {
    let s = cstr(sig);
    unsafe { g_signal_connect_data(obj, s.as_ptr(), cb, data, ptr::null(), 0) };
}

pub fn connect_after(obj: *mut c_void, sig: &str, cb: *const c_void, data: *mut c_void) {
    let s = cstr(sig);
    unsafe { g_signal_connect_data(obj, s.as_ptr(), cb, data, ptr::null(), 1) };
}

pub fn init_ferrite_icon_paths() {
    unsafe {
        let theme = gtk_icon_theme_get_default();
        if theme.is_null() {
            return;
        }
        let mut dirs: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(std::path::PathBuf::from(&home).join(".local/share/icons/Ferrite-Icons/symbolic/actions"));
        }
        dirs.push(std::path::PathBuf::from("/usr/share/icons/Ferrite-Icons/symbolic/actions"));
        // Also support running straight from a source build checkout
        if let Ok(exe) = std::env::current_exe() {
            if let Some(root) = exe.parent().and_then(|p| p.parent()).and_then(|p| p.parent()).and_then(|p| p.parent()) {
                dirs.push(root.join("rootfs/icons/Ferrite-Icons/symbolic/actions"));
            }
        }
        dirs.push(std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../rootfs/icons/Ferrite-Icons/symbolic/actions")));
        for d in dirs.into_iter().rev() {
            if d.is_dir() {
                let c = cstr(&d.to_string_lossy());
                gtk_icon_theme_prepend_search_path(theme, c.as_ptr());
            }
        }
    }
}

pub fn make_icon(name: &str, px: i32) -> *mut c_void {
    let c = cstr(name);
    unsafe {
        let img = gtk_image_new_from_icon_name(c.as_ptr(), GTK_ICON_SIZE_MENU);
        gtk_image_set_pixel_size(img, px);
        img
    }
}

pub fn make_icon_button(icon_name: &str, label: &str, cls: Option<&str>) -> *mut c_void {
    unsafe {
        let btn = if label.is_empty() {
            let ic = cstr(icon_name);
            let b = gtk_button_new_from_icon_name(ic.as_ptr(), GTK_ICON_SIZE_MENU);
            add_class(b, "image-button");
            b
        } else if icon_name.is_empty() {
            let lc = cstr(label);
            gtk_button_new_with_label(lc.as_ptr())
        } else {
            let b = gtk_button_new();
            let hb = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 8);
            gtk_widget_set_halign(hb, GTK_ALIGN_CENTER);
            let img = make_icon(icon_name, 14);
            let lc = cstr(label);
            let lbl = gtk_label_new(lc.as_ptr());
            gtk_box_pack_start(hb, img, 0, 0, 0);
            gtk_box_pack_start(hb, lbl, 0, 0, 0);
            gtk_container_add(b, hb);
            b
        };
        if let Some(c) = cls {
            add_class(btn, c);
        }
        btn
    }
}

pub fn set_icon_btn_label(btn: *mut c_void, text: &str) {
    unsafe {
        let list = gtk_container_get_children(btn);
        if !list.is_null() {
            let child = (*list).data;
            let inner = gtk_container_get_children(child);
            if !inner.is_null() && !(*inner).next.is_null() {
                let lbl = (*(*inner).next).data;
                set_label(lbl, text);
                g_list_free(inner);
                g_list_free(list);
                return;
            }
            if !inner.is_null() {
                g_list_free(inner);
            }
        }
        if !list.is_null() {
            g_list_free(list);
        }
        set_btn_label(btn, text);
    }
}

pub fn make_label(text: &str, cls: &str) -> *mut c_void {
    let c = cstr(text);
    unsafe {
        let l = gtk_label_new(c.as_ptr());
        gtk_label_set_xalign(l, 0.0);
        gtk_widget_set_halign(l, GTK_ALIGN_START);
        if !cls.is_empty() {
            add_class(l, cls);
        }
        l
    }
}

pub fn make_group(title: &str) -> *mut c_void {
    unsafe {
        let group = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        add_class(group, "sh-group");
        if !title.is_empty() {
            let hdr = make_label(title, "sh-group-title");
            gtk_box_pack_start(group, hdr, 0, 0, 0);
        }
        group
    }
}

/// Cardless SettingsRow: hairline top border, title + muted subtitle on the left,
/// aligned control widget on the right.
pub fn make_row(title: &str, subtitle: &str, control: *mut c_void) -> *mut c_void {
    unsafe {
        let row = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 20);
        add_class(row, "sh-row");

        let text_col = gtk_box_new(GTK_ORIENTATION_VERTICAL, 2);
        gtk_widget_set_valign(text_col, GTK_ALIGN_CENTER);
        gtk_widget_set_hexpand(text_col, 1);

        let t_lbl = make_label(title, "sh-row-title");
        gtk_box_pack_start(text_col, t_lbl, 0, 0, 0);

        if !subtitle.is_empty() {
            let s_lbl = make_label(subtitle, "sh-row-subtitle");
            gtk_label_set_line_wrap(s_lbl, 1);
            gtk_box_pack_start(text_col, s_lbl, 0, 0, 0);
        }

        gtk_box_pack_start(row, text_col, 1, 1, 0);
        if !control.is_null() {
            gtk_widget_set_valign(control, GTK_ALIGN_CENTER);
            gtk_box_pack_end(row, control, 0, 0, 0);
        }
        row
    }
}

pub fn make_pill(text: &str, variant: &str) -> *mut c_void {
    let lbl = make_label(text, "sh-pill");
    add_class(lbl, variant);
    unsafe {
        gtk_widget_set_valign(lbl, GTK_ALIGN_CENTER);
    }
    lbl
}

pub fn clear_box(container: *mut c_void) {
    unsafe {
        let list = gtk_container_get_children(container);
        let mut cur = list;
        while !cur.is_null() {
            gtk_widget_destroy((*cur).data);
            cur = (*cur).next;
        }
        g_list_free(list);
    }
}

pub fn has_class(w: *mut c_void, cls: &str) -> bool {
    let c = cstr(cls);
    unsafe { gtk_style_context_has_class(gtk_widget_get_style_context(w), c.as_ptr()) != 0 }
}

/// Trace a G2-smooth continuous superellipse squircle (n ≈ 4.3).
pub unsafe fn squircle_path(cr: *mut c_void, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let p = (r * 1.32).min(w * 0.5).min(h * 0.5);
    let k = p * 0.16;
    unsafe {
        cairo_new_path(cr);
        cairo_move_to(cr, x + p, y);
        cairo_line_to(cr, x + w - p, y);
        cairo_curve_to(cr, x + w - k, y, x + w, y + k, x + w, y + p);
        cairo_line_to(cr, x + w, y + h - p);
        cairo_curve_to(cr, x + w, y + h - k, x + w - k, y + h, x + w - p, y + h);
        cairo_line_to(cr, x + p, y + h);
        cairo_curve_to(cr, x + k, y + h, x, y + h - k, x, y + h - p);
        cairo_line_to(cr, x, y + p);
        cairo_curve_to(cr, x, y + k, x + k, y, x + p, y);
        cairo_close_path(cr);
    }
}

#[repr(usize)]
#[derive(Clone, Copy)]
pub enum SquircleKind {
    Cta = 1,
    Button = 2,
    Chord = 3,
    Card = 4,
    Inset = 5,
    Search = 6,
    NavRow = 7,
}

extern "C" fn on_squircle_draw(w: *mut c_void, cr: *mut c_void, data: *mut c_void) -> c_int {
    unsafe {
        let aw = gtk_widget_get_allocated_width(w) as f64;
        let ah = gtk_widget_get_allocated_height(w) as f64;
        if aw < 4.0 || ah < 4.0 {
            return 0;
        }
        let kind = data as usize;
        let st = gtk_widget_get_state_flags(w);
        let hover = (st & GTK_STATE_FLAG_PRELIGHT) != 0;
        let active = (st & (GTK_STATE_FLAG_ACTIVE | GTK_STATE_FLAG_CHECKED)) != 0;
        let selected = (st & GTK_STATE_FLAG_SELECTED) != 0;
        let disabled = (st & GTK_STATE_FLAG_INSENSITIVE) != 0;

        let alpha_mul = if disabled { 0.45 } else { 1.0 };

        // (radius, fill rgba, top border rgba, base border rgba)
        let (r, fill, b_top, b_base): (f64, (f64, f64, f64, f64), (f64, f64, f64, f64), (f64, f64, f64, f64)) =
            match kind {
                // Primary Save & Apply CTA: refined dropdown-matched raised obsidian + crisp specular rim
                1 => {
                    if active {
                        (10.0, (0.114, 0.125, 0.161, 1.0), (1.0, 1.0, 1.0, 0.16), (1.0, 1.0, 1.0, 0.11))
                    } else if hover {
                        (10.0, (0.173, 0.192, 0.243, 1.0), (1.0, 1.0, 1.0, 0.28), (1.0, 1.0, 1.0, 0.18))
                    } else {
                        (10.0, (0.145, 0.161, 0.204, 1.0), (1.0, 1.0, 1.0, 0.20), (1.0, 1.0, 1.0, 0.12))
                    }
                }
                // Secondary action button (supports destructive-action when stopping mic test)
                2 => {
                    if has_class(w, "destructive-action") {
                        if hover {
                            (10.0, (0.957, 0.247, 0.369, 0.22), (0.992, 0.643, 0.686, 0.48), (0.957, 0.247, 0.369, 0.36))
                        } else {
                            (10.0, (0.957, 0.247, 0.369, 0.14), (0.992, 0.643, 0.686, 0.34), (0.957, 0.247, 0.369, 0.26))
                        }
                    } else if active {
                        (10.0, (0.110, 0.122, 0.153, 1.0), (1.0, 1.0, 1.0, 0.14), (1.0, 1.0, 1.0, 0.09))
                    } else if hover {
                        (10.0, (0.157, 0.173, 0.212, 1.0), (1.0, 1.0, 1.0, 0.20), (1.0, 1.0, 1.0, 0.12))
                    } else {
                        (10.0, (0.125, 0.137, 0.169, 1.0), (1.0, 1.0, 1.0, 0.13), (1.0, 1.0, 1.0, 0.08))
                    }
                }
                // Click-to-record hotkey chord button
                3 => {
                    if has_class(w, "recording") {
                        (10.0, (0.506, 0.549, 0.973, 0.14), (0.506, 0.549, 0.973, 0.60), (0.506, 0.549, 0.973, 0.42))
                    } else if hover {
                        (10.0, (0.098, 0.110, 0.141, 1.0), (1.0, 1.0, 1.0, 0.18), (1.0, 1.0, 1.0, 0.12))
                    } else {
                        (10.0, (0.063, 0.071, 0.094, 1.0), (1.0, 1.0, 1.0, 0.11), (1.0, 1.0, 1.0, 0.08))
                    }
                }
                // Bento sensor card
                4 => (15.0, (0.094, 0.106, 0.133, 1.0), (1.0, 1.0, 1.0, 0.10), (1.0, 1.0, 1.0, 0.055)),
                // Inset stepper container
                5 => (10.0, (0.063, 0.071, 0.094, 1.0), (1.0, 1.0, 1.0, 0.10), (1.0, 1.0, 1.0, 0.075)),
                // Sidebar search box
                6 => (11.0, (0.110, 0.122, 0.149, 1.0), (1.0, 1.0, 1.0, 0.10), (1.0, 1.0, 1.0, 0.06)),
                // Navigation rail row
                _ => {
                    if selected {
                        (10.0, (1.0, 1.0, 1.0, 0.10), (1.0, 1.0, 1.0, 0.12), (1.0, 1.0, 1.0, 0.04))
                    } else if hover {
                        (10.0, (1.0, 1.0, 1.0, 0.048), (1.0, 1.0, 1.0, 0.04), (1.0, 1.0, 1.0, 0.0))
                    } else {
                        return 0;
                    }
                }
            };

        cairo_save(cr);
        squircle_path(cr, 0.5, 0.5, aw - 1.0, ah - 1.0, r);
        cairo_set_source_rgba(cr, fill.0, fill.1, fill.2, fill.3 * alpha_mul);
        cairo_fill_preserve(cr);

        if b_top.3 > 0.001 || b_base.3 > 0.001 {
            let pat = cairo_pattern_create_linear(0.0, 0.5, 0.0, ah - 0.5);
            cairo_pattern_add_color_stop_rgba(pat, 0.0, b_top.0, b_top.1, b_top.2, b_top.3 * alpha_mul);
            cairo_pattern_add_color_stop_rgba(pat, 0.32, b_base.0, b_base.1, b_base.2, b_base.3 * alpha_mul);
            cairo_pattern_add_color_stop_rgba(pat, 1.0, b_base.0, b_base.1, b_base.2, b_base.3 * 0.85 * alpha_mul);
            cairo_set_source(cr, pat);
            cairo_set_line_width(cr, 1.0);
            cairo_stroke(cr);
            cairo_pattern_destroy(pat);
        } else {
            cairo_new_path(cr);
        }
        cairo_restore(cr);
        0
    }
}

extern "C" fn on_squircle_state_changed(w: *mut c_void, _prev: c_uint, _data: *mut c_void) {
    unsafe { gtk_widget_queue_draw(w) };
}

pub fn attach_squircle(w: *mut c_void, kind: SquircleKind) {
    add_class(w, "sh-sq");
    connect(w, "draw", on_squircle_draw as *const c_void, (kind as usize) as *mut c_void);
    connect(w, "state-flags-changed", on_squircle_state_changed as *const c_void, ptr::null_mut());
}

const CAIRO_OPERATOR_CLEAR: c_int = 0;
const CAIRO_OPERATOR_OVER: c_int = 2;
pub const WINDOW_SHADOW_PAD: c_int = 22;

struct WindowChrome {
    rail: *mut c_void,
    footer_bar: *mut c_void,
}

extern "C" fn on_window_squircle_draw(w: *mut c_void, cr: *mut c_void, data: *mut c_void) -> c_int {
    unsafe {
        let aw = gtk_widget_get_allocated_width(w) as f64;
        let ah = gtk_widget_get_allocated_height(w) as f64;
        let pad = WINDOW_SHADOW_PAD as f64;
        if aw <= pad * 2.0 + 8.0 || ah <= pad * 2.0 + 8.0 {
            return 0;
        }
        let chrome = &*(data as *const WindowChrome);
        let footer_vis = !chrome.footer_bar.is_null() && gtk_widget_get_visible(chrome.footer_bar) != 0;
        let rail_w = if !chrome.rail.is_null() {
            (gtk_widget_get_allocated_width(chrome.rail) as f64).max(200.0)
        } else {
            240.0
        };

        cairo_save(cr);
        cairo_set_operator(cr, CAIRO_OPERATOR_CLEAR);
        cairo_paint(cr);
        cairo_set_operator(cr, CAIRO_OPERATOR_OVER);

        let bx = pad;
        let by = pad;
        let bw = aw - pad * 2.0;
        let bh = ah - pad * 2.0;

        // 1. Soft multi-pass obsidian drop shadow
        let layers = 10;
        for i in (1..=layers).rev() {
            let t = i as f64 / layers as f64;
            let spread = t * (pad - 3.0);
            let y_off = t * 6.0;
            let alpha = 0.10 * (1.0 - t * 0.72) * (1.0 - t * 0.72);
            squircle_path(
                cr,
                bx - spread,
                by - spread + y_off,
                bw + spread * 2.0,
                bh + spread * 2.0,
                16.0 + spread * 0.65,
            );
            cairo_set_source_rgba(cr, 0.0, 0.0, 0.0, alpha);
            cairo_fill(cr);
        }

        // 2. Atomic two-tone obsidian background clipped strictly to the G2 squircle
        cairo_save(cr);
        squircle_path(cr, bx + 0.5, by + 0.5, bw - 1.0, bh - 1.0, 16.0);
        cairo_clip(cr);

        // Main content canvas (#15171d)
        cairo_set_source_rgba(cr, 0.082, 0.090, 0.114, 1.0);
        cairo_rectangle(cr, bx, by, bw, bh);
        cairo_fill(cr);

        // Left navigation rail (#101218) matched to rail's exact allocated width
        cairo_set_source_rgba(cr, 0.063, 0.071, 0.094, 1.0);
        cairo_rectangle(cr, bx, by, rail_w, bh);
        cairo_fill(cr);

        // Right footer bar (#101218, exact 56px height matching rail footer) when visible
        let foot_h = 56.0;
        if footer_vis {
            cairo_set_source_rgba(cr, 0.063, 0.071, 0.094, 1.0);
            cairo_rectangle(cr, bx + rail_w, by + bh - foot_h, bw - rail_w, foot_h);
            cairo_fill(cr);
            // Continuous hairline across right footer
            cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.055);
            cairo_rectangle(cr, bx + rail_w, by + bh - foot_h, bw - rail_w, 1.0);
            cairo_fill(cr);
        }

        // Left rail footer top hairline (always at exact y = by + bh - 56)
        cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.055);
        cairo_rectangle(cr, bx, by + bh - foot_h, rail_w, 1.0);
        cairo_fill(cr);

        // Vertical rail divider hairline at exact rail edge
        cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.055);
        cairo_rectangle(cr, bx + rail_w - 1.0, by, 1.0, bh);
        cairo_fill(cr);

        cairo_restore(cr);

        // 3. Crisp 1px vertical specular squircle rim border
        squircle_path(cr, bx + 0.5, by + 0.5, bw - 1.0, bh - 1.0, 16.0);
        let pat = cairo_pattern_create_linear(0.0, by + 0.5, 0.0, by + bh - 0.5);
        cairo_pattern_add_color_stop_rgba(pat, 0.0, 1.0, 1.0, 1.0, 0.16);
        cairo_pattern_add_color_stop_rgba(pat, 0.25, 1.0, 1.0, 1.0, 0.085);
        cairo_pattern_add_color_stop_rgba(pat, 1.0, 1.0, 1.0, 1.0, 0.06);
        cairo_set_source(cr, pat);
        cairo_set_line_width(cr, 1.0);
        cairo_stroke(cr);
        cairo_pattern_destroy(pat);

        cairo_restore(cr);
        0
    }
}

/// Enable transparent RGBA visual + atomic G2 superellipse squircle surface, shadow & rim.
pub fn attach_window_squircle(
    window: *mut c_void,
    content: *mut c_void,
    rail: *mut c_void,
    footer_bar: *mut c_void,
) {
    unsafe {
        let screen = gdk_screen_get_default();
        if !screen.is_null() {
            let vis = gdk_screen_get_rgba_visual(screen);
            if !vis.is_null() {
                gtk_widget_set_visual(window, vis);
            }
        }
        gtk_widget_set_app_paintable(window, 1);
        gtk_window_set_decorated(window, 0);
        gtk_widget_set_margin_top(content, WINDOW_SHADOW_PAD);
        gtk_widget_set_margin_bottom(content, WINDOW_SHADOW_PAD);
        gtk_widget_set_margin_start(content, WINDOW_SHADOW_PAD);
        gtk_widget_set_margin_end(content, WINDOW_SHADOW_PAD);
    }
    let chrome = Box::into_raw(Box::new(WindowChrome { rail, footer_bar })) as *mut c_void;
    connect(window, "draw", on_window_squircle_draw as *const c_void, chrome);
}
