// ferrite-bar: Native fractional-scale (wp_fractional_scale_v1 + wp_viewporter +
// zwlr_layer_shell_v1) shortcut cheatsheet & quick-launch bar for Ferrite OS.
// Renders at exact 1:1 physical pixels on any HiDPI / fractional scale (e.g. 1.333x on 7680x2160).
#define _GNU_SOURCE
#include <cairo/cairo.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <pango/pangocairo.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>

#include "fractional-scale-v1-client-protocol.h"
#include "viewporter-client-protocol.h"
#include "wlr-layer-shell-unstable-v1-client-protocol.h"

#define BAR_HEIGHT 33

typedef struct {
    const char *label;
    const char *cmd; // NULL => hide/exit
    double x, y, w, h;
} Button;

static Button buttons[] = {
    { "Hide",     NULL, 0, 0, 0, 0 },
    { "Settings", "ferrite-settings", 0, 0, 0, 0 },
    { "Apps",     "fuzzel", 0, 0, 0, 0 },
    { "Helium",   "helium-ferrite", 0, 0, 0, 0 },
    { "Term",     "foot", 0, 0, 0, 0 },
    { "AGY",      "foot sh -lc 'if command -v resume >/dev/null 2>&1; then resume; else cd \"$HOME/ferrite\" 2>/dev/null; agy -c; fi; exec zsh'", 0, 0, 0, 0 },
};
static const int N_BUTTONS = (int)(sizeof(buttons) / sizeof(buttons[0]));

typedef struct {
    const char *key;
    const char *desc;
} Hint;

static const Hint hints[] = {
    { "Super+,", "Settings" },
    { "Super+Enter", "Term" },
    { "Super+D", "Apps" },
    { "Super+B", "Helium" },
    { "Super+Shift+S", "Shot" },
    { "Alt+Tab", "Switch" },
    { "Super+Left/Right", "Snap" },
    { "Super+Q", "Close" },
    { "Super+/", "Bar" },
};
static const int N_HINTS = (int)(sizeof(hints) / sizeof(hints[0]));

static struct wl_display *display;
static struct wl_compositor *compositor;
static struct wl_shm *shm;
static struct wl_seat *seat;
static struct wl_pointer *pointer;
static struct zwlr_layer_shell_v1 *layer_shell;
static struct wp_viewporter *viewporter;
static struct wp_fractional_scale_manager_v1 *frac_mgr;

static struct wl_surface *surface;
static struct zwlr_layer_surface_v1 *layer_surface;
static struct wp_viewport *viewport;
static struct wp_fractional_scale_v1 *frac_scale;

static uint32_t logical_w = 0;
static uint32_t logical_h = BAR_HEIGHT;
static uint32_t scale120 = 120; // 120 = 1.0x, 160 = 1.3333x, 240 = 2.0x
static int hover_btn = -1;
static double ptr_x = -1, ptr_y = -1;
static bool configured = false;
static bool running = true;
static bool need_redraw = false;

static void spawn_cmd(const char *cmd) {
    pid_t pid = fork();
    if (pid == 0) {
        setsid();
        execl("/bin/sh", "sh", "-c", cmd, (char *)NULL);
        _exit(127);
    }
}

static void rounded_rect(cairo_t *cr, double x, double y, double w, double h, double r) {
    cairo_new_sub_path(cr);
    cairo_arc(cr, x + w - r, y + r, r, -M_PI / 2.0, 0);
    cairo_arc(cr, x + w - r, y + h - r, r, 0, M_PI / 2.0);
    cairo_arc(cr, x + r, y + h - r, r, M_PI / 2.0, M_PI);
    cairo_arc(cr, x + r, y + r, r, M_PI, 3.0 * M_PI / 2.0);
    cairo_close_path(cr);
}

static void buf_release(void *data, struct wl_buffer *buf) {
    (void)data;
    wl_buffer_destroy(buf);
}
static const struct wl_buffer_listener buf_listener = { .release = buf_release };

static void render(void) {
    if (!configured || logical_w == 0 || logical_h == 0) return;
    need_redraw = false;

    double scale = (double)scale120 / 120.0;
    int pw = (int)lround((double)logical_w * scale);
    int ph = (int)lround((double)logical_h * scale);
    if (pw < 1) pw = 1;
    if (ph < 1) ph = 1;
    int stride = pw * 4;
    size_t sz = (size_t)stride * (size_t)ph;

    int fd = memfd_create("ferrite-bar", MFD_CLOEXEC);
    if (fd < 0) return;
    if (ftruncate(fd, (off_t)sz) < 0) { close(fd); return; }
    void *data = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (data == MAP_FAILED) { close(fd); return; }

    struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, (int32_t)sz);
    struct wl_buffer *buf = wl_shm_pool_create_buffer(pool, 0, pw, ph, stride, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    wl_buffer_add_listener(buf, &buf_listener, NULL);

    cairo_surface_t *cs = cairo_image_surface_create_for_data(
        (unsigned char *)data, CAIRO_FORMAT_ARGB32, pw, ph, stride);
    cairo_t *cr = cairo_create(cs);

    cairo_font_options_t *fo = cairo_font_options_create();
    cairo_font_options_set_antialias(fo, CAIRO_ANTIALIAS_GRAY);
    cairo_font_options_set_hint_style(fo, CAIRO_HINT_STYLE_SLIGHT);
    cairo_font_options_set_hint_metrics(fo, CAIRO_HINT_METRICS_OFF);
    cairo_set_font_options(cr, fo);
    cairo_scale(cr, scale, scale);

    // Surface rail (#101218, 97% opaque)
    cairo_set_operator(cr, CAIRO_OPERATOR_SOURCE);
    cairo_set_source_rgba(cr, 0x10 / 255.0, 0x12 / 255.0, 0x18 / 255.0, 0.97);
    cairo_paint(cr);
    cairo_set_operator(cr, CAIRO_OPERATOR_OVER);

    // Hairline 1px top border (rgba(255,255,255,0.055) over rail -> #1d1f25)
    cairo_set_source_rgb(cr, 0x1d / 255.0, 0x1f / 255.0, 0x25 / 255.0);
    cairo_rectangle(cr, 0, 0, logical_w, 1.0);
    cairo_fill(cr);

    PangoLayout *layout = pango_cairo_create_layout(cr);
    PangoFontDescription *fd_reg = pango_font_description_from_string("Inter 9.5");
    PangoFontDescription *fd_bold = pango_font_description_from_string("Inter Medium 9.5");
    pango_cairo_context_set_font_options(pango_layout_get_context(layout), fo);

    // Draw right-aligned action buttons first so we know max X for shortcut hints
    double rx = (double)logical_w - 8.0;
    double btn_h = (double)logical_h - 8.0;
    double btn_y = 4.0;
    for (int i = 0; i < N_BUTTONS; i++) {
        pango_layout_set_font_description(layout, fd_bold);
        pango_layout_set_text(layout, buttons[i].label, -1);
        int tw = 0, th = 0;
        pango_layout_get_pixel_size(layout, &tw, &th);
        double bw = (double)tw + 16.0;
        rx -= bw;
        buttons[i].x = rx;
        buttons[i].y = btn_y;
        buttons[i].w = bw;
        buttons[i].h = btn_h;

        bool hov = (i == hover_btn);
        bool is_hide = (buttons[i].cmd == NULL);
        rounded_rect(cr, rx, btn_y, bw, btn_h, 6.0);
        if (hov) {
            if (is_hide) cairo_set_source_rgba(cr, 0xf4 / 255.0, 0x3f / 255.0, 0x5e / 255.0, 0.24);
            else         cairo_set_source_rgb(cr, 0x24 / 255.0, 0x28 / 255.0, 0x30 / 255.0);
        } else {
            cairo_set_source_rgb(cr, 0x20 / 255.0, 0x23 / 255.0, 0x2b / 255.0);
        }
        cairo_fill_preserve(cr);
        cairo_set_line_width(cr, 1.0);
        if (hov && is_hide) cairo_set_source_rgba(cr, 0xfb / 255.0, 0x71 / 255.0, 0x85 / 255.0, 0.45);
        else if (hov)       cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.14);
        else                cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.075);
        cairo_stroke(cr);

        if (is_hide) cairo_set_source_rgb(cr, 0xfd / 255.0, 0xa4 / 255.0, 0xaf / 255.0);
        else if (hov) cairo_set_source_rgb(cr, 0xee / 255.0, 0xf0 / 255.0, 0xf5 / 255.0);
        else         cairo_set_source_rgb(cr, 0xc6 / 255.0, 0xc9 / 255.0, 0xd0 / 255.0);
        cairo_move_to(cr, rx + 8.0, btn_y + (btn_h - (double)th) / 2.0);
        pango_cairo_show_layout(cr, layout);
        rx -= 6.0;
    }

    // Draw left-aligned shortcut cheatsheet (clipped before buttons so zero overlap ever)
    double max_hint_x = rx - 8.0;
    double x = 10.0;
    for (int i = 0; i < N_HINTS; i++) {
        pango_layout_set_font_description(layout, fd_bold);
        pango_layout_set_text(layout, hints[i].key, -1);
        int kw = 0, kh = 0;
        pango_layout_get_pixel_size(layout, &kw, &kh);

        pango_layout_set_font_description(layout, fd_reg);
        pango_layout_set_text(layout, hints[i].desc, -1);
        int dw = 0, dh = 0;
        pango_layout_get_pixel_size(layout, &dw, &dh);

        double item_w = (double)kw + 10.0 + 5.0 + (double)dw + 14.0;
        if (x + item_w > max_hint_x) break;

        // Subtle keycap pill (white/6% over rail)
        double pill_w = (double)kw + 10.0;
        double pill_h = (double)logical_h - 10.0;
        double pill_y = 5.0;
        rounded_rect(cr, x, pill_y, pill_w, pill_h, 5.0);
        cairo_set_source_rgb(cr, 0x1c / 255.0, 0x1f / 255.0, 0x26 / 255.0);
        cairo_fill(cr);

        pango_layout_set_font_description(layout, fd_bold);
        pango_layout_set_text(layout, hints[i].key, -1);
        cairo_set_source_rgb(cr, 0xee / 255.0, 0xf0 / 255.0, 0xf5 / 255.0);
        cairo_move_to(cr, x + 5.0, pill_y + (pill_h - (double)kh) / 2.0);
        pango_cairo_show_layout(cr, layout);

        // Description label (ink-muted #8e929c)
        pango_layout_set_font_description(layout, fd_reg);
        pango_layout_set_text(layout, hints[i].desc, -1);
        cairo_set_source_rgb(cr, 0x8e / 255.0, 0x92 / 255.0, 0x9c / 255.0);
        cairo_move_to(cr, x + pill_w + 5.0, ((double)logical_h - (double)dh) / 2.0);
        pango_cairo_show_layout(cr, layout);

        x += item_w;
    }

    pango_font_description_free(fd_reg);
    pango_font_description_free(fd_bold);
    g_object_unref(layout);
    cairo_font_options_destroy(fo);
    cairo_destroy(cr);
    cairo_surface_destroy(cs);
    munmap(data, sz);

    if (viewport) {
        wp_viewport_set_destination(viewport, (int32_t)logical_w, (int32_t)logical_h);
    } else {
        wl_surface_set_buffer_scale(surface, (int32_t)lround(scale));
    }
    wl_surface_attach(surface, buf, 0, 0);
    wl_surface_damage_buffer(surface, 0, 0, pw, ph);
    wl_surface_commit(surface);
}

static int hit_button(double x, double y) {
    for (int i = 0; i < N_BUTTONS; i++) {
        if (x >= buttons[i].x && x <= buttons[i].x + buttons[i].w &&
            y >= buttons[i].y && y <= buttons[i].y + buttons[i].h) {
            return i;
        }
    }
    return -1;
}

static void ptr_enter(void *d, struct wl_pointer *p, uint32_t s, struct wl_surface *sf, wl_fixed_t x, wl_fixed_t y) {
    (void)d; (void)p; (void)s; (void)sf;
    ptr_x = wl_fixed_to_double(x);
    ptr_y = wl_fixed_to_double(y);
    int h = hit_button(ptr_x, ptr_y);
    if (h != hover_btn) { hover_btn = h; need_redraw = true; }
}
static void ptr_leave(void *d, struct wl_pointer *p, uint32_t s, struct wl_surface *sf) {
    (void)d; (void)p; (void)s; (void)sf;
    ptr_x = ptr_y = -1;
    if (hover_btn != -1) { hover_btn = -1; need_redraw = true; }
}
static void ptr_motion(void *d, struct wl_pointer *p, uint32_t t, wl_fixed_t x, wl_fixed_t y) {
    (void)d; (void)p; (void)t;
    ptr_x = wl_fixed_to_double(x);
    ptr_y = wl_fixed_to_double(y);
    int h = hit_button(ptr_x, ptr_y);
    if (h != hover_btn) { hover_btn = h; need_redraw = true; }
}
static void ptr_button(void *d, struct wl_pointer *p, uint32_t s, uint32_t t, uint32_t btn, uint32_t st) {
    (void)d; (void)p; (void)s; (void)t;
    if (btn == 272 && st == WL_POINTER_BUTTON_STATE_PRESSED) {
        int i = hit_button(ptr_x, ptr_y);
        if (i >= 0) {
            if (buttons[i].cmd == NULL) running = false;
            else spawn_cmd(buttons[i].cmd);
        }
    }
}
static void ptr_axis(void *d, struct wl_pointer *p, uint32_t t, uint32_t a, wl_fixed_t v) { (void)d;(void)p;(void)t;(void)a;(void)v; }
static void ptr_frame(void *d, struct wl_pointer *p) { (void)d;(void)p; }
static void ptr_axis_source(void *d, struct wl_pointer *p, uint32_t s) { (void)d;(void)p;(void)s; }
static void ptr_axis_stop(void *d, struct wl_pointer *p, uint32_t t, uint32_t a) { (void)d;(void)p;(void)t;(void)a; }
static void ptr_axis_discrete(void *d, struct wl_pointer *p, uint32_t a, int32_t d2) { (void)d;(void)p;(void)a;(void)d2; }

static const struct wl_pointer_listener pointer_listener = {
    .enter = ptr_enter, .leave = ptr_leave, .motion = ptr_motion, .button = ptr_button,
    .axis = ptr_axis, .frame = ptr_frame, .axis_source = ptr_axis_source,
    .axis_stop = ptr_axis_stop, .axis_discrete = ptr_axis_discrete,
};

static void seat_caps(void *d, struct wl_seat *s, uint32_t caps) {
    (void)d;
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && !pointer) {
        pointer = wl_seat_get_pointer(s);
        wl_pointer_add_listener(pointer, &pointer_listener, NULL);
    }
}
static void seat_name(void *d, struct wl_seat *s, const char *n) { (void)d;(void)s;(void)n; }
static const struct wl_seat_listener seat_listener = { .capabilities = seat_caps, .name = seat_name };

static void on_preferred_scale(void *d, struct wp_fractional_scale_v1 *fs, uint32_t s120) {
    (void)d; (void)fs;
    if (s120 > 0 && s120 != scale120) {
        scale120 = s120;
        need_redraw = true;
    }
}
static const struct wp_fractional_scale_v1_listener frac_listener = {
    .preferred_scale = on_preferred_scale,
};

static void layer_configure(void *d, struct zwlr_layer_surface_v1 *ls, uint32_t serial, uint32_t w, uint32_t h) {
    (void)d;
    zwlr_layer_surface_v1_ack_configure(ls, serial);
    if (w > 0) logical_w = w;
    if (h > 0) logical_h = h;
    configured = true;
    need_redraw = true;
}
static void layer_closed(void *d, struct zwlr_layer_surface_v1 *ls) {
    (void)d; (void)ls;
    running = false;
}
static const struct zwlr_layer_surface_v1_listener layer_listener = {
    .configure = layer_configure, .closed = layer_closed,
};

static void reg_global(void *d, struct wl_registry *reg, uint32_t name, const char *iface, uint32_t ver) {
    (void)d; (void)ver;
    if (strcmp(iface, wl_compositor_interface.name) == 0) {
        compositor = wl_registry_bind(reg, name, &wl_compositor_interface, 4);
    } else if (strcmp(iface, wl_shm_interface.name) == 0) {
        shm = wl_registry_bind(reg, name, &wl_shm_interface, 1);
    } else if (strcmp(iface, wl_seat_interface.name) == 0) {
        seat = wl_registry_bind(reg, name, &wl_seat_interface, 5);
        wl_seat_add_listener(seat, &seat_listener, NULL);
    } else if (strcmp(iface, zwlr_layer_shell_v1_interface.name) == 0) {
        layer_shell = wl_registry_bind(reg, name, &zwlr_layer_shell_v1_interface, 1);
    } else if (strcmp(iface, wp_viewporter_interface.name) == 0) {
        viewporter = wl_registry_bind(reg, name, &wp_viewporter_interface, 1);
    } else if (strcmp(iface, wp_fractional_scale_manager_v1_interface.name) == 0) {
        frac_mgr = wl_registry_bind(reg, name, &wp_fractional_scale_manager_v1_interface, 1);
    }
}
static void reg_remove(void *d, struct wl_registry *reg, uint32_t name) { (void)d;(void)reg;(void)name; }
static const struct wl_registry_listener reg_listener = { .global = reg_global, .global_remove = reg_remove };

int main(void) {
    signal(SIGCHLD, SIG_IGN);
    display = wl_display_connect(NULL);
    if (!display) {
        fprintf(stderr, "ferrite-bar: cannot connect to Wayland display\n");
        return 1;
    }
    struct wl_registry *reg = wl_display_get_registry(display);
    wl_registry_add_listener(reg, &reg_listener, NULL);
    wl_display_roundtrip(display);
    if (!compositor || !shm || !layer_shell) {
        fprintf(stderr, "ferrite-bar: missing required Wayland globals\n");
        return 1;
    }

    surface = wl_compositor_create_surface(compositor);
    if (viewporter) viewport = wp_viewporter_get_viewport(viewporter, surface);
    if (frac_mgr) {
        frac_scale = wp_fractional_scale_manager_v1_get_fractional_scale(frac_mgr, surface);
        wp_fractional_scale_v1_add_listener(frac_scale, &frac_listener, NULL);
    }

    layer_surface = zwlr_layer_shell_v1_get_layer_surface(
        layer_shell, surface, NULL, ZWLR_LAYER_SHELL_V1_LAYER_TOP, "ferrite-bar");
    zwlr_layer_surface_v1_set_size(layer_surface, 0, BAR_HEIGHT);
    zwlr_layer_surface_v1_set_anchor(
        layer_surface,
        ZWLR_LAYER_SURFACE_V1_ANCHOR_BOTTOM |
        ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT |
        ZWLR_LAYER_SURFACE_V1_ANCHOR_RIGHT);
    zwlr_layer_surface_v1_set_exclusive_zone(layer_surface, BAR_HEIGHT);
    zwlr_layer_surface_v1_set_keyboard_interactivity(layer_surface, 0);
    zwlr_layer_surface_v1_add_listener(layer_surface, &layer_listener, NULL);
    wl_surface_commit(surface);

    while (running && wl_display_dispatch(display) != -1) {
        if (need_redraw) render();
    }
    return 0;
}
