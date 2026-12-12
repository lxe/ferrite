// ferrite-bar: Native fractional-scale Wayland taskbar + system tray for Ferrite OS.
// Uses wp_fractional_scale_v1 + wp_viewporter + zwlr_layer_shell_v1 +
// zwlr_foreign_toplevel_management_v1 for crisp 1:1 physical pixel rendering,
// live window management (click to minimize / restore, middle-click to close),
// and right-side system tray (Dictation, Volume + wheel, Thermal, Settings, Clock).
#define _GNU_SOURCE
#include <cairo/cairo.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/input-event-codes.h>
#include <math.h>
#include <pango/pangocairo.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>

#include "fractional-scale-v1-client-protocol.h"
#include "viewporter-client-protocol.h"
#include "wlr-foreign-toplevel-management-unstable-v1-client-protocol.h"
#include "wlr-layer-shell-unstable-v1-client-protocol.h"

#define BAR_HEIGHT 38
#define MAX_WINDOWS 32
#define MAX_TRAY_ITEMS 6

typedef struct {
    struct zwlr_foreign_toplevel_handle_v1 *handle;
    char title[128];
    char app_id[64];
    bool activated;
    bool minimized;
    bool pending_activated;
    bool pending_minimized;
    double x, y, w, h;
} WindowItem;

typedef enum {
    TRAY_DICTATION = 0,
    TRAY_VOLUME,
    TRAY_THERMAL,
    TRAY_SETTINGS,
    TRAY_CLOCK,
} TrayKind;

typedef struct {
    TrayKind kind;
    char text[64];
    double x, y, w, h;
    bool visible;
} TrayItem;

static struct wl_display *display;
static struct wl_compositor *compositor;
static struct wl_shm *shm;
static struct wl_seat *seat;
static struct wl_pointer *pointer;
static struct zwlr_layer_shell_v1 *layer_shell;
static struct zwlr_foreign_toplevel_manager_v1 *toplevel_mgr;
static struct wp_viewporter *viewporter;
static struct wp_fractional_scale_manager_v1 *frac_mgr;

static struct wl_surface *surface;
static struct zwlr_layer_surface_v1 *layer_surface;
static struct wp_viewport *viewport;
static struct wp_fractional_scale_v1 *frac_scale;

static WindowItem windows[MAX_WINDOWS];
static int n_windows = 0;

static double launcher_x = 0, launcher_y = 0, launcher_w = 0, launcher_h = 0;
static TrayItem tray[MAX_TRAY_ITEMS];
static int n_tray = 0;

static uint32_t logical_w = 0;
static uint32_t logical_h = BAR_HEIGHT;
static uint32_t scale120 = 120;
static double ptr_x = -1, ptr_y = -1;
static bool configured = false;
static bool needs_redraw = false;
static bool running = true;

// Cached telemetry state (refreshed ~1 Hz)
static int cached_vol_pct = -1;
static bool cached_vol_muted = false;
static int cached_temp_c = -1;
static int cached_yy_state = 0; // 0=stopped, 1=running, 2=recording, 3=transcribing

static void spawn_cmd(const char *cmd) {
    pid_t pid = fork();
    if (pid == 0) {
        setsid();
        int fd = open("/dev/null", O_RDWR);
        if (fd >= 0) {
            dup2(fd, 0);
            dup2(fd, 1);
            dup2(fd, 2);
            if (fd > 2) close(fd);
        }
        execl("/bin/sh", "sh", "-c", cmd, (char *)NULL);
        _exit(127);
    }
}

static int create_shm_file(size_t size) {
    char path[64];
    snprintf(path, sizeof(path), "/tmp/ferrite-bar-%d-%u", (int)getpid(), (unsigned)rand());
    int fd = open(path, O_RDWR | O_CREAT | O_EXCL, 0600);
    if (fd < 0) return -1;
    unlink(path);
    if (ftruncate(fd, (off_t)size) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static void squircle_path(cairo_t *cr, double x, double y, double w, double h, double r) {
    double p = r * 1.30;
    if (p > w * 0.5) p = w * 0.5;
    if (p > h * 0.5) p = h * 0.5;
    double k = p * 0.16;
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

static bool hit_rect(double x, double y, double rx, double ry, double rw, double rh) {
    return rw > 0 && rh > 0 && x >= rx && x <= rx + rw && y >= ry && y <= ry + rh;
}

// ---------------- System Telemetry Probes ----------------

static void read_volume(void) {
    FILE *f = fopen("/proc/asound/mix_volume", "r");
    if (!f) {
        cached_vol_pct = -1;
        return;
    }
    char buf[64] = {0};
    if (fgets(buf, sizeof(buf), f)) {
        int pct = -1;
        char rest[32] = {0};
        if (sscanf(buf, "%d %31s", &pct, rest) >= 1 && pct >= 0 && pct <= 100) {
            cached_vol_pct = pct;
            cached_vol_muted = (strstr(buf, "muted") != NULL || strstr(buf, "off") != NULL || pct == 0);
        }
    }
    fclose(f);
}

static void bump_volume(int delta) {
    if (cached_vol_pct < 0) return;
    int nv = cached_vol_pct + delta;
    if (nv < 0) nv = 0;
    if (nv > 100) nv = 100;
    FILE *f = fopen("/proc/asound/mix_volume", "w");
    if (f) {
        fprintf(f, "%d\n", nv);
        fclose(f);
        cached_vol_pct = nv;
        cached_vol_muted = (nv == 0);
        needs_redraw = true;
    }
}

static void read_cpu_temp(void) {
    DIR *d = opendir("/sys/class/hwmon");
    if (!d) {
        cached_temp_c = -1;
        return;
    }
    int best = -1;
    struct dirent *ent;
    while ((ent = readdir(d)) != NULL) {
        if (ent->d_name[0] == '.') continue;
        char p[320], name[64] = {0};
        snprintf(p, sizeof(p), "/sys/class/hwmon/%s/name", ent->d_name);
        FILE *nf = fopen(p, "r");
        if (!nf) continue;
        if (fgets(name, sizeof(name), nf)) {
            name[strcspn(name, "\r\n")] = 0;
        }
        fclose(nf);
        bool is_cpu = (strcmp(name, "coretemp") == 0 || strcmp(name, "k10temp") == 0 ||
                       strcmp(name, "zenpower") == 0);
        if (!is_cpu && best >= 0) continue;
        snprintf(p, sizeof(p), "/sys/class/hwmon/%s/temp1_input", ent->d_name);
        FILE *tf = fopen(p, "r");
        if (!tf) continue;
        long millic = 0;
        if (fscanf(tf, "%ld", &millic) == 1 && millic > 0 && millic < 150000) {
            best = (int)((millic + 500) / 1000);
            if (is_cpu) {
                fclose(tf);
                break;
            }
        }
        fclose(tf);
    }
    closedir(d);
    cached_temp_c = best;
}

static void read_dictation_state(void) {
    const char *rt = getenv("XDG_RUNTIME_DIR");
    if (!rt || !*rt) rt = "/tmp";
    char pid_path[256], st_path[256];
    snprintf(pid_path, sizeof(pid_path), "%s/ferrite-yapyap.pid", rt);
    FILE *pf = fopen(pid_path, "r");
    int pid = 0;
    if (pf) {
        if (fscanf(pf, "%d", &pid) != 1) pid = 0;
        fclose(pf);
    }
    if (pid <= 1 || kill(pid, 0) != 0) {
        cached_yy_state = 0;
        return;
    }
    cached_yy_state = 1;
    snprintf(st_path, sizeof(st_path), "%s/yapyap-state-%u.json", rt, (unsigned)getuid());
    FILE *sf = fopen(st_path, "r");
    if (sf) {
        char buf[512] = {0};
        size_t n = fread(buf, 1, sizeof(buf) - 1, sf);
        buf[n] = 0;
        fclose(sf);
        if (strstr(buf, "\"recording\":true")) cached_yy_state = 2;
        else if (strstr(buf, "\"transcribing\":true")) cached_yy_state = 3;
    }
}

static void refresh_telemetry(void) {
    read_volume();
    read_cpu_temp();
    read_dictation_state();
}

// ---------------- Vector Icons (1.5px stroke, matching Ferrite-Icons) ----------------

static void draw_counter_logo(cairo_t *cr, double cx, double cy, double s) {
    // Stylized geometric 04-Counter two-piece isometric F mark
    cairo_save(cr);
    cairo_translate(cr, cx - s * 0.5, cy - s * 0.5);
    double u = s / 16.0;

    // Upper-left L-beam (porcelain)
    cairo_set_source_rgba(cr, 0.933, 0.941, 0.961, 0.94);
    cairo_new_path(cr);
    cairo_move_to(cr, 2.0 * u, 4.6 * u);
    cairo_line_to(cr, 8.0 * u, 1.3 * u);
    cairo_line_to(cr, 10.6 * u, 2.8 * u);
    cairo_line_to(cr, 5.2 * u, 5.8 * u);
    cairo_line_to(cr, 5.2 * u, 13.0 * u);
    cairo_line_to(cr, 2.0 * u, 11.2 * u);
    cairo_close_path(cr);
    cairo_fill(cr);

    // Lower-right counter hook (ember accent)
    cairo_set_source_rgba(cr, 0.922, 0.369, 0.157, 0.95);
    cairo_new_path(cr);
    cairo_move_to(cr, 7.6 * u, 7.4 * u);
    cairo_line_to(cr, 13.8 * u, 4.0 * u);
    cairo_line_to(cr, 13.8 * u, 11.4 * u);
    cairo_line_to(cr, 7.8 * u, 14.8 * u);
    cairo_line_to(cr, 7.8 * u, 11.8 * u);
    cairo_line_to(cr, 11.5 * u, 9.7 * u);
    cairo_line_to(cr, 11.5 * u, 7.6 * u);
    cairo_line_to(cr, 7.6 * u, 9.8 * u);
    cairo_close_path(cr);
    cairo_fill(cr);
    cairo_restore(cr);
}

static void draw_speaker_icon(cairo_t *cr, double x, double cy, bool muted) {
    cairo_save(cr);
    cairo_set_line_width(cr, 1.35);
    cairo_set_line_cap(cr, CAIRO_LINE_CAP_ROUND);
    cairo_set_line_join(cr, CAIRO_LINE_JOIN_ROUND);
    if (muted) cairo_set_source_rgba(cr, 0.984, 0.443, 0.522, 0.92);
    else cairo_set_source_rgba(cr, 0.776, 0.788, 0.816, 0.92);

    cairo_move_to(cr, x + 0.5, cy - 2.2);
    cairo_line_to(cr, x + 3.2, cy - 2.2);
    cairo_line_to(cr, x + 6.4, cy - 4.8);
    cairo_line_to(cr, x + 6.4, cy + 4.8);
    cairo_line_to(cr, x + 3.2, cy + 2.2);
    cairo_line_to(cr, x + 0.5, cy + 2.2);
    cairo_close_path(cr);
    cairo_stroke(cr);

    if (muted) {
        cairo_move_to(cr, x + 9.0, cy - 2.4);
        cairo_line_to(cr, x + 13.2, cy + 2.4);
        cairo_move_to(cr, x + 13.2, cy - 2.4);
        cairo_line_to(cr, x + 9.0, cy + 2.4);
        cairo_stroke(cr);
    } else {
        cairo_arc(cr, x + 7.2, cy, 3.0, -0.75, 0.75);
        cairo_stroke(cr);
        cairo_arc(cr, x + 7.2, cy, 5.4, -0.75, 0.75);
        cairo_stroke(cr);
    }
    cairo_restore(cr);
}

static void draw_sliders_icon(cairo_t *cr, double cx, double cy) {
    cairo_save(cr);
    cairo_set_line_width(cr, 1.35);
    cairo_set_line_cap(cr, CAIRO_LINE_CAP_ROUND);
    cairo_set_source_rgba(cr, 0.776, 0.788, 0.816, 0.92);
    // 3 crisp horizontal slider tracks with knobs
    double ys[3] = { cy - 4.0, cy, cy + 4.0 };
    double kx[3] = { cx - 2.2, cx + 2.4, cx - 0.8 };
    for (int i = 0; i < 3; i++) {
        cairo_move_to(cr, cx - 5.8, ys[i]);
        cairo_line_to(cr, kx[i] - 2.0, ys[i]);
        cairo_move_to(cr, kx[i] + 2.0, ys[i]);
        cairo_line_to(cr, cx + 5.8, ys[i]);
        cairo_stroke(cr);
        cairo_arc(cr, kx[i], ys[i], 1.7, 0, 2 * M_PI);
        cairo_stroke(cr);
    }
    cairo_restore(cr);
}

static double measure_text(PangoLayout *layout, PangoFontDescription *font, const char *s) {
    pango_layout_set_font_description(layout, font);
    pango_layout_set_width(layout, -1);
    pango_layout_set_ellipsize(layout, PANGO_ELLIPSIZE_NONE);
    pango_layout_set_text(layout, s, -1);
    int tw = 0, th = 0;
    pango_layout_get_pixel_size(layout, &tw, &th);
    return (double)tw;
}

static void draw_text_ellip(cairo_t *cr, PangoLayout *layout, PangoFontDescription *font,
                            const char *s, double x, double cy, double max_w,
                            double r, double g, double b, double a) {
    pango_layout_set_font_description(layout, font);
    if (max_w > 0) {
        pango_layout_set_width(layout, (int)(max_w * PANGO_SCALE));
        pango_layout_set_ellipsize(layout, PANGO_ELLIPSIZE_END);
    } else {
        pango_layout_set_width(layout, -1);
        pango_layout_set_ellipsize(layout, PANGO_ELLIPSIZE_NONE);
    }
    pango_layout_set_text(layout, s, -1);
    int tw = 0, th = 0;
    pango_layout_get_pixel_size(layout, &tw, &th);
    cairo_set_source_rgba(cr, r, g, b, a);
    cairo_move_to(cr, x, cy - th / 2.0);
    pango_cairo_show_layout(cr, layout);
}

static const char *window_display_name(const WindowItem *w) {
    if (w->title[0]) return w->title;
    if (w->app_id[0]) return w->app_id;
    return "Window";
}

// ---------------- Render ----------------

static void buffer_release(void *data, struct wl_buffer *buf) {
    (void)data;
    wl_buffer_destroy(buf);
}

static const struct wl_buffer_listener buffer_listener = {
    .release = buffer_release,
};

static void render(void) {
    if (!configured || logical_w == 0 || logical_h == 0 || !shm) return;
    needs_redraw = false;

    double scale = (double)scale120 / 120.0;
    uint32_t phys_w = (uint32_t)llround(logical_w * scale);
    uint32_t phys_h = (uint32_t)llround(logical_h * scale);
    if (phys_w == 0 || phys_h == 0) return;

    int stride = (int)phys_w * 4;
    size_t size = (size_t)stride * (size_t)phys_h;
    int fd = create_shm_file(size);
    if (fd < 0) return;

    void *data = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (data == MAP_FAILED) {
        close(fd);
        return;
    }

    struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, (int32_t)size);
    struct wl_buffer *buf = wl_shm_pool_create_buffer(
        pool, 0, (int32_t)phys_w, (int32_t)phys_h, stride, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    wl_buffer_add_listener(buf, &buffer_listener, NULL);

    cairo_surface_t *cs = cairo_image_surface_create_for_data(
        (unsigned char *)data, CAIRO_FORMAT_ARGB32, (int)phys_w, (int)phys_h, stride);
    cairo_t *cr = cairo_create(cs);

    cairo_set_operator(cr, CAIRO_OPERATOR_SOURCE);
    cairo_set_source_rgba(cr, 0.0, 0.0, 0.0, 0.0);
    cairo_paint(cr);
    cairo_set_operator(cr, CAIRO_OPERATOR_OVER);
    cairo_scale(cr, scale, scale);

    cairo_font_options_t *fopt = cairo_font_options_create();
    cairo_font_options_set_antialias(fopt, CAIRO_ANTIALIAS_GRAY);
    cairo_font_options_set_hint_style(fopt, CAIRO_HINT_STYLE_SLIGHT);
    cairo_font_options_set_hint_metrics(fopt, CAIRO_HINT_METRICS_ON);
    cairo_set_font_options(cr, fopt);

    PangoLayout *layout = pango_cairo_create_layout(cr);
    pango_cairo_context_set_font_options(pango_layout_get_context(layout), fopt);
    PangoFontDescription *f_win = pango_font_description_from_string("Inter Medium 9.5");
    PangoFontDescription *f_tray = pango_font_description_from_string("Inter Medium 9.5");
    PangoFontDescription *f_clock = pango_font_description_from_string("Inter SemiBold 9.5");

    double W = (double)logical_w;
    double H = (double)logical_h;
    double cy = H * 0.5;

    // Bar surface: #101218 (97% opaque) + crisp 1px top hairline
    cairo_set_source_rgba(cr, 0.063, 0.071, 0.094, 0.97);
    cairo_rectangle(cr, 0, 0, W, H);
    cairo_fill(cr);
    cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.065);
    cairo_rectangle(cr, 0, 0, W, 1.0);
    cairo_fill(cr);

    // ---- 1. Left: 04-Counter Launcher Button ----
    launcher_x = 10.0;
    launcher_y = 5.0;
    launcher_w = 32.0;
    launcher_h = H - 10.0;
    bool l_hov = hit_rect(ptr_x, ptr_y, launcher_x, launcher_y, launcher_w, launcher_h);
    if (l_hov) {
        squircle_path(cr, launcher_x, launcher_y, launcher_w, launcher_h, 8.0);
        cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.09);
        cairo_fill(cr);
    }
    draw_counter_logo(cr, launcher_x + launcher_w * 0.5, cy, 17.0);

    // Vertical divider after launcher
    double div_x = launcher_x + launcher_w + 8.0;
    cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.075);
    cairo_rectangle(cr, div_x, 9.0, 1.0, H - 18.0);
    cairo_fill(cr);

    // ---- 2. Right: System Tray (laid out right-to-left) ----
    n_tray = 0;
    double rx = W - 12.0;
    double py = 5.0;
    double ph = H - 10.0;

    // Clock
    time_t now = time(NULL);
    struct tm lt;
    localtime_r(&now, &lt);
    char clk[32];
    strftime(clk, sizeof(clk), "%a %b %-d  %H:%M", &lt);
    double clk_w = measure_text(layout, f_clock, clk) + 16.0;
    rx -= clk_w;
    tray[n_tray++] = (TrayItem){ TRAY_CLOCK, "", rx, py, clk_w, ph, true };
    snprintf(tray[n_tray - 1].text, sizeof(tray[n_tray - 1].text), "%s", clk);
    draw_text_ellip(cr, layout, f_clock, clk, rx + 8.0, cy, 0, 0.933, 0.941, 0.961, 0.95);
    rx -= 6.0;

    // Settings icon button
    double set_w = 30.0;
    rx -= set_w;
    bool s_hov = hit_rect(ptr_x, ptr_y, rx, py, set_w, ph);
    tray[n_tray++] = (TrayItem){ TRAY_SETTINGS, "", rx, py, set_w, ph, true };
    if (s_hov) {
        squircle_path(cr, rx, py, set_w, ph, 8.0);
        cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.09);
        cairo_fill(cr);
    }
    draw_sliders_icon(cr, rx + set_w * 0.5, cy);
    rx -= 6.0;

    // CPU Thermal pill (if sensor present)
    if (cached_temp_c >= 0) {
        char tb[24];
        snprintf(tb, sizeof(tb), "%d°C", cached_temp_c);
        double tw = measure_text(layout, f_tray, tb) + 22.0;
        rx -= tw;
        bool t_hov = hit_rect(ptr_x, ptr_y, rx, py, tw, ph);
        tray[n_tray++] = (TrayItem){ TRAY_THERMAL, "", rx, py, tw, ph, true };
        if (t_hov) {
            squircle_path(cr, rx, py, tw, ph, 8.0);
            cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.08);
            cairo_fill(cr);
        }
        // Colored thermal dot
        if (cached_temp_c >= 85) cairo_set_source_rgba(cr, 0.984, 0.443, 0.522, 0.95);
        else if (cached_temp_c >= 70) cairo_set_source_rgba(cr, 0.984, 0.749, 0.141, 0.95);
        else cairo_set_source_rgba(cr, 0.204, 0.827, 0.600, 0.90);
        cairo_arc(cr, rx + 9.0, cy, 2.8, 0, 2 * M_PI);
        cairo_fill(cr);
        draw_text_ellip(cr, layout, f_tray, tb, rx + 16.0, cy, 0, 0.776, 0.788, 0.816, 0.95);
        rx -= 4.0;
    }

    // Volume pill (live + scroll wheel)
    if (cached_vol_pct >= 0) {
        char vb[24];
        if (cached_vol_muted) snprintf(vb, sizeof(vb), "Muted");
        else snprintf(vb, sizeof(vb), "%d%%", cached_vol_pct);
        double vw = measure_text(layout, f_tray, vb) + 32.0;
        rx -= vw;
        bool v_hov = hit_rect(ptr_x, ptr_y, rx, py, vw, ph);
        tray[n_tray++] = (TrayItem){ TRAY_VOLUME, "", rx, py, vw, ph, true };
        if (v_hov) {
            squircle_path(cr, rx, py, vw, ph, 8.0);
            cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.08);
            cairo_fill(cr);
        }
        draw_speaker_icon(cr, rx + 8.0, cy, cached_vol_muted);
        draw_text_ellip(cr, layout, f_tray, vb, rx + 25.0, cy, 0, 0.776, 0.788, 0.816, 0.95);
        rx -= 4.0;
    }

    // Dictation (YapYap) status pill
    if (cached_yy_state > 0) {
        const char *dlbl = (cached_yy_state == 2) ? "REC" :
                           (cached_yy_state == 3) ? "…" : "Mic";
        double dw = measure_text(layout, f_tray, dlbl) + 24.0;
        rx -= dw;
        bool d_hov = hit_rect(ptr_x, ptr_y, rx, py, dw, ph);
        tray[n_tray++] = (TrayItem){ TRAY_DICTATION, "", rx, py, dw, ph, true };
        squircle_path(cr, rx, py, dw, ph, 8.0);
        if (cached_yy_state == 2) cairo_set_source_rgba(cr, 0.957, 0.247, 0.369, 0.22);
        else if (d_hov) cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.08);
        else cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.04);
        cairo_fill(cr);
        if (cached_yy_state == 2) cairo_set_source_rgba(cr, 0.984, 0.443, 0.522, 1.0);
        else if (cached_yy_state == 3) cairo_set_source_rgba(cr, 0.984, 0.749, 0.141, 1.0);
        else cairo_set_source_rgba(cr, 0.204, 0.827, 0.600, 0.95);
        cairo_arc(cr, rx + 9.5, cy, 3.0, 0, 2 * M_PI);
        cairo_fill(cr);
        draw_text_ellip(cr, layout, f_tray, dlbl, rx + 16.5, cy, 0, 0.933, 0.941, 0.961, 0.92);
        rx -= 6.0;
    }

    // Subtle divider before tray
    cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, 0.075);
    cairo_rectangle(cr, rx - 2.0, 9.0, 1.0, H - 18.0);
    cairo_fill(cr);
    double task_max_x = rx - 10.0;

    // ---- 3. Center-Left: Live Taskbar (Open & Minimized Windows) ----
    double tx = div_x + 10.0;
    double avail = task_max_x - tx;
    if (n_windows > 0 && avail > 40.0) {
        double gap = 6.0;
        double item_w = (avail - gap * (n_windows - 1)) / (double)n_windows;
        if (item_w > 190.0) item_w = 190.0;
        if (item_w < 64.0) item_w = 64.0;

        for (int i = 0; i < n_windows; i++) {
            WindowItem *win = &windows[i];
            if (tx + item_w > task_max_x + 1.0) {
                win->w = 0;
                continue;
            }
            win->x = tx;
            win->y = py;
            win->w = item_w;
            win->h = ph;
            bool hov = hit_rect(ptr_x, ptr_y, win->x, win->y, win->w, win->h);

            squircle_path(cr, win->x + 0.5, win->y + 0.5, win->w - 1.0, win->h - 1.0, 8.0);
            if (win->activated) {
                cairo_set_source_rgba(cr, 0.145, 0.161, 0.204, 1.0);
                cairo_fill_preserve(cr);
                cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, hov ? 0.20 : 0.13);
                cairo_set_line_width(cr, 1.0);
                cairo_stroke(cr);
            } else if (win->minimized) {
                cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, hov ? 0.06 : 0.02);
                cairo_fill_preserve(cr);
                cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, hov ? 0.12 : 0.055);
                cairo_set_line_width(cr, 1.0);
                cairo_stroke(cr);
            } else {
                cairo_set_source_rgba(cr, 0.102, 0.114, 0.145, hov ? 1.0 : 0.85);
                cairo_fill_preserve(cr);
                cairo_set_source_rgba(cr, 1.0, 1.0, 1.0, hov ? 0.14 : 0.07);
                cairo_set_line_width(cr, 1.0);
                cairo_stroke(cr);
            }

            // Active / minimized indicator dot on left inside pill
            if (win->activated) {
                cairo_set_source_rgba(cr, 0.933, 0.941, 0.961, 0.95);
                cairo_arc(cr, win->x + 11.0, cy, 2.5, 0, 2 * M_PI);
                cairo_fill(cr);
            } else if (win->minimized) {
                cairo_set_source_rgba(cr, 0.557, 0.573, 0.612, 0.70);
                cairo_set_line_width(cr, 1.2);
                cairo_arc(cr, win->x + 11.0, cy, 2.4, 0, 2 * M_PI);
                cairo_stroke(cr);
            } else {
                cairo_set_source_rgba(cr, 0.557, 0.573, 0.612, 0.65);
                cairo_arc(cr, win->x + 11.0, cy, 2.2, 0, 2 * M_PI);
                cairo_fill(cr);
            }

            double tr = win->activated ? 0.933 : (win->minimized ? 0.557 : 0.776);
            double tg = win->activated ? 0.941 : (win->minimized ? 0.573 : 0.788);
            double tb = win->activated ? 0.961 : (win->minimized ? 0.612 : 0.816);
            draw_text_ellip(cr, layout, f_win, window_display_name(win),
                            win->x + 20.0, cy, win->w - 28.0, tr, tg, tb, 1.0);

            tx += item_w + gap;
        }
    }

    pango_font_description_free(f_win);
    pango_font_description_free(f_tray);
    pango_font_description_free(f_clock);
    g_object_unref(layout);
    cairo_font_options_destroy(fopt);
    cairo_destroy(cr);
    cairo_surface_destroy(cs);
    munmap(data, size);

    if (viewport) {
        wp_viewport_set_source(viewport, wl_fixed_from_int(0), wl_fixed_from_int(0),
                               wl_fixed_from_int((int)phys_w), wl_fixed_from_int((int)phys_h));
        wp_viewport_set_destination(viewport, (int32_t)logical_w, (int32_t)logical_h);
    }
    wl_surface_attach(surface, buf, 0, 0);
    wl_surface_damage_buffer(surface, 0, 0, (int32_t)phys_w, (int32_t)phys_h);
    wl_surface_commit(surface);
}

// ---------------- Foreign Toplevel Management ----------------

static WindowItem *find_window(struct zwlr_foreign_toplevel_handle_v1 *h) {
    for (int i = 0; i < n_windows; i++) {
        if (windows[i].handle == h) return &windows[i];
    }
    return NULL;
}

static void tl_title(void *data, struct zwlr_foreign_toplevel_handle_v1 *h, const char *title) {
    (void)data;
    WindowItem *w = find_window(h);
    if (w && title) snprintf(w->title, sizeof(w->title), "%s", title);
}

static void tl_app_id(void *data, struct zwlr_foreign_toplevel_handle_v1 *h, const char *app_id) {
    (void)data;
    WindowItem *w = find_window(h);
    if (w && app_id) snprintf(w->app_id, sizeof(w->app_id), "%s", app_id);
}

static void tl_output_enter(void *d, struct zwlr_foreign_toplevel_handle_v1 *h, struct wl_output *o) {
    (void)d; (void)h; (void)o;
}

static void tl_output_leave(void *d, struct zwlr_foreign_toplevel_handle_v1 *h, struct wl_output *o) {
    (void)d; (void)h; (void)o;
}

static void tl_state(void *data, struct zwlr_foreign_toplevel_handle_v1 *h, struct wl_array *states) {
    (void)data;
    WindowItem *w = find_window(h);
    if (!w) return;
    w->pending_activated = false;
    w->pending_minimized = false;
    uint32_t *st;
    wl_array_for_each(st, states) {
        if (*st == ZWLR_FOREIGN_TOPLEVEL_HANDLE_V1_STATE_ACTIVATED) w->pending_activated = true;
        if (*st == ZWLR_FOREIGN_TOPLEVEL_HANDLE_V1_STATE_MINIMIZED) w->pending_minimized = true;
    }
}

static void tl_done(void *data, struct zwlr_foreign_toplevel_handle_v1 *h) {
    (void)data;
    WindowItem *w = find_window(h);
    if (w) {
        w->activated = w->pending_activated;
        w->minimized = w->pending_minimized;
        needs_redraw = true;
    }
}

static void tl_closed(void *data, struct zwlr_foreign_toplevel_handle_v1 *h) {
    (void)data;
    for (int i = 0; i < n_windows; i++) {
        if (windows[i].handle == h) {
            zwlr_foreign_toplevel_handle_v1_destroy(h);
            for (int j = i; j + 1 < n_windows; j++) windows[j] = windows[j + 1];
            n_windows--;
            needs_redraw = true;
            return;
        }
    }
    zwlr_foreign_toplevel_handle_v1_destroy(h);
}

static void tl_parent(void *d, struct zwlr_foreign_toplevel_handle_v1 *h,
                      struct zwlr_foreign_toplevel_handle_v1 *p) {
    (void)d; (void)h; (void)p;
}

static const struct zwlr_foreign_toplevel_handle_v1_listener tl_listener = {
    .title = tl_title,
    .app_id = tl_app_id,
    .output_enter = tl_output_enter,
    .output_leave = tl_output_leave,
    .state = tl_state,
    .done = tl_done,
    .closed = tl_closed,
    .parent = tl_parent,
};

static void mgr_toplevel(void *data, struct zwlr_foreign_toplevel_manager_v1 *mgr,
                         struct zwlr_foreign_toplevel_handle_v1 *h) {
    (void)data; (void)mgr;
    if (n_windows >= MAX_WINDOWS) {
        zwlr_foreign_toplevel_handle_v1_destroy(h);
        return;
    }
    WindowItem *w = &windows[n_windows++];
    memset(w, 0, sizeof(*w));
    w->handle = h;
    zwlr_foreign_toplevel_handle_v1_add_listener(h, &tl_listener, NULL);
}

static void mgr_finished(void *data, struct zwlr_foreign_toplevel_manager_v1 *mgr) {
    (void)data; (void)mgr;
}

static const struct zwlr_foreign_toplevel_manager_v1_listener mgr_listener = {
    .toplevel = mgr_toplevel,
    .finished = mgr_finished,
};

// ---------------- Wayland Pointer, Layer & Registry ----------------

static void ptr_enter(void *data, struct wl_pointer *p, uint32_t serial,
                      struct wl_surface *s, wl_fixed_t sx, wl_fixed_t sy) {
    (void)data; (void)p; (void)serial; (void)s;
    ptr_x = wl_fixed_to_double(sx);
    ptr_y = wl_fixed_to_double(sy);
    needs_redraw = true;
}

static void ptr_leave(void *data, struct wl_pointer *p, uint32_t serial, struct wl_surface *s) {
    (void)data; (void)p; (void)serial; (void)s;
    ptr_x = -1;
    ptr_y = -1;
    needs_redraw = true;
}

static void ptr_motion(void *data, struct wl_pointer *p, uint32_t time, wl_fixed_t sx, wl_fixed_t sy) {
    (void)data; (void)p; (void)time;
    ptr_x = wl_fixed_to_double(sx);
    ptr_y = wl_fixed_to_double(sy);
    needs_redraw = true;
}

static void ptr_button(void *data, struct wl_pointer *p, uint32_t serial,
                       uint32_t time, uint32_t button, uint32_t state) {
    (void)data; (void)p; (void)serial; (void)time;
    if (state != WL_POINTER_BUTTON_STATE_RELEASED) return;

    // 1. Launcher
    if (button == BTN_LEFT && hit_rect(ptr_x, ptr_y, launcher_x, launcher_y, launcher_w, launcher_h)) {
        spawn_cmd("fuzzel");
        return;
    }

    // 2. Taskbar windows: left click toggles minimize/activate; middle click closes
    for (int i = 0; i < n_windows; i++) {
        WindowItem *w = &windows[i];
        if (!hit_rect(ptr_x, ptr_y, w->x, w->y, w->w, w->h)) continue;
        if (button == BTN_LEFT) {
            if (w->activated && !w->minimized) {
                zwlr_foreign_toplevel_handle_v1_set_minimized(w->handle);
            } else {
                if (w->minimized) zwlr_foreign_toplevel_handle_v1_unset_minimized(w->handle);
                if (seat) zwlr_foreign_toplevel_handle_v1_activate(w->handle, seat);
            }
        } else if (button == BTN_MIDDLE) {
            zwlr_foreign_toplevel_handle_v1_close(w->handle);
        }
        return;
    }

    // 3. System Tray items
    if (button == BTN_LEFT) {
        for (int i = 0; i < n_tray; i++) {
            if (!hit_rect(ptr_x, ptr_y, tray[i].x, tray[i].y, tray[i].w, tray[i].h)) continue;
            switch (tray[i].kind) {
                case TRAY_DICTATION: spawn_cmd("ferrite-settings --page dictation"); break;
                case TRAY_VOLUME:    spawn_cmd("ferrite-settings --page sound"); break;
                case TRAY_THERMAL:   spawn_cmd("ferrite-settings --page sensors"); break;
                case TRAY_SETTINGS:  spawn_cmd("ferrite-settings"); break;
                case TRAY_CLOCK:     spawn_cmd("ferrite-settings --page about"); break;
            }
            return;
        }
    }
}

static void ptr_axis(void *data, struct wl_pointer *p, uint32_t time, uint32_t axis, wl_fixed_t val) {
    (void)data; (void)p; (void)time;
    if (axis != WL_POINTER_AXIS_VERTICAL_SCROLL) return;
    double dv = wl_fixed_to_double(val);
    for (int i = 0; i < n_tray; i++) {
        if (tray[i].kind == TRAY_VOLUME &&
            hit_rect(ptr_x, ptr_y, tray[i].x, tray[i].y, tray[i].w, tray[i].h)) {
            bump_volume(dv < 0 ? 5 : -5);
            return;
        }
    }
}

static void ptr_frame(void *d, struct wl_pointer *p) { (void)d; (void)p; }
static void ptr_axis_source(void *d, struct wl_pointer *p, uint32_t s) { (void)d; (void)p; (void)s; }
static void ptr_axis_stop(void *d, struct wl_pointer *p, uint32_t t, uint32_t a) { (void)d; (void)p; (void)t; (void)a; }
static void ptr_axis_discrete(void *d, struct wl_pointer *p, uint32_t a, int32_t s) { (void)d; (void)p; (void)a; (void)s; }

static const struct wl_pointer_listener pointer_listener = {
    .enter = ptr_enter,
    .leave = ptr_leave,
    .motion = ptr_motion,
    .button = ptr_button,
    .axis = ptr_axis,
    .frame = ptr_frame,
    .axis_source = ptr_axis_source,
    .axis_stop = ptr_axis_stop,
    .axis_discrete = ptr_axis_discrete,
};

static void seat_caps(void *data, struct wl_seat *s, uint32_t caps) {
    (void)data;
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && !pointer) {
        pointer = wl_seat_get_pointer(s);
        wl_pointer_add_listener(pointer, &pointer_listener, NULL);
    }
}
static void seat_name(void *d, struct wl_seat *s, const char *n) { (void)d; (void)s; (void)n; }
static const struct wl_seat_listener seat_listener = {
    .capabilities = seat_caps,
    .name = seat_name,
};

static void frac_preferred(void *data, struct wp_fractional_scale_v1 *fs, uint32_t scale) {
    (void)data; (void)fs;
    if (scale >= 60 && scale != scale120) {
        scale120 = scale;
        needs_redraw = true;
    }
}
static const struct wp_fractional_scale_v1_listener frac_listener = {
    .preferred_scale = frac_preferred,
};

static void layer_configure(void *data, struct zwlr_layer_surface_v1 *ls,
                            uint32_t serial, uint32_t w, uint32_t h) {
    (void)data;
    zwlr_layer_surface_v1_ack_configure(ls, serial);
    if (w > 0) logical_w = w;
    if (h > 0) logical_h = h;
    configured = true;
    needs_redraw = true;
}

static void layer_closed(void *data, struct zwlr_layer_surface_v1 *ls) {
    (void)data; (void)ls;
    running = false;
}

static const struct zwlr_layer_surface_v1_listener layer_listener = {
    .configure = layer_configure,
    .closed = layer_closed,
};

static void reg_global(void *data, struct wl_registry *reg, uint32_t name,
                       const char *iface, uint32_t ver) {
    (void)data;
    if (strcmp(iface, wl_compositor_interface.name) == 0) {
        compositor = wl_registry_bind(reg, name, &wl_compositor_interface, ver < 4 ? ver : 4);
    } else if (strcmp(iface, wl_shm_interface.name) == 0) {
        shm = wl_registry_bind(reg, name, &wl_shm_interface, 1);
    } else if (strcmp(iface, wl_seat_interface.name) == 0) {
        seat = wl_registry_bind(reg, name, &wl_seat_interface, ver < 5 ? ver : 5);
        wl_seat_add_listener(seat, &seat_listener, NULL);
    } else if (strcmp(iface, zwlr_layer_shell_v1_interface.name) == 0) {
        layer_shell = wl_registry_bind(reg, name, &zwlr_layer_shell_v1_interface, 1);
    } else if (strcmp(iface, zwlr_foreign_toplevel_manager_v1_interface.name) == 0) {
        uint32_t bv = ver < 3 ? ver : 3;
        toplevel_mgr = wl_registry_bind(reg, name, &zwlr_foreign_toplevel_manager_v1_interface, bv);
        zwlr_foreign_toplevel_manager_v1_add_listener(toplevel_mgr, &mgr_listener, NULL);
    } else if (strcmp(iface, wp_viewporter_interface.name) == 0) {
        viewporter = wl_registry_bind(reg, name, &wp_viewporter_interface, 1);
    } else if (strcmp(iface, wp_fractional_scale_manager_v1_interface.name) == 0) {
        frac_mgr = wl_registry_bind(reg, name, &wp_fractional_scale_manager_v1_interface, 1);
    }
}

static void reg_remove(void *d, struct wl_registry *r, uint32_t n) { (void)d; (void)r; (void)n; }
static const struct wl_registry_listener reg_listener = {
    .global = reg_global,
    .global_remove = reg_remove,
};

static void on_sig(int sig) { (void)sig; running = false; }

int main(void) {
    signal(SIGTERM, on_sig);
    signal(SIGINT, on_sig);
    signal(SIGCHLD, SIG_IGN);

    display = wl_display_connect(NULL);
    if (!display) {
        fprintf(stderr, "ferrite-bar: failed to connect to Wayland display\n");
        return 1;
    }

    struct wl_registry *reg = wl_display_get_registry(display);
    wl_registry_add_listener(reg, &reg_listener, NULL);
    wl_display_roundtrip(display);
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
    zwlr_layer_surface_v1_add_listener(layer_surface, &layer_listener, NULL);
    wl_surface_commit(surface);

    refresh_telemetry();
    int wl_fd = wl_display_get_fd(display);
    time_t last_poll = time(NULL);

    while (running) {
        while (wl_display_prepare_read(display) != 0) {
            if (wl_display_dispatch_pending(display) < 0) {
                running = false;
                break;
            }
        }
        if (!running) break;
        if (configured && needs_redraw) {
            wl_display_cancel_read(display);
            render();
            wl_display_flush(display);
            continue;
        }
        wl_display_flush(display);
        struct pollfd pfd = { .fd = wl_fd, .events = POLLIN };
        int ret = poll(&pfd, 1, 1000);
        if (ret > 0 && (pfd.revents & POLLIN)) {
            if (wl_display_read_events(display) < 0) {
                running = false;
                break;
            }
            wl_display_dispatch_pending(display);
        } else {
            wl_display_cancel_read(display);
        }
        time_t now = time(NULL);
        if (now != last_poll) {
            last_poll = now;
            refresh_telemetry();
            needs_redraw = true;
        }
        if (configured && needs_redraw) {
            render();
            wl_display_flush(display);
        }
    }

    wl_display_disconnect(display);
    return 0;
}
