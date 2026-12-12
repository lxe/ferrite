// libferrite-exact-scale.so: Preloaded into labwc only so Wayland's
// zwlr_output_configuration_head_v1 (which quantizes scale via 1/256 wl_fixed_t,
// turning 4/3 = 1.3333334 into 341/256 = 1.33203125) snaps to the exact 1/120
// fractional scale (160/120 = 4/3 = 1.33333337f).
//
// On 7680x2160 this produces exact 5760x1620 logical pixels (1620 * 4/3 = 2160.0
// physical pixels, leaving zero uncovered bottom scanline) and matches
// wp_fractional_scale_v1 (160/120) 1:1 with zero bilinear text blur.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>

static float exact_scale = 0.0f;

__attribute__((constructor))
static void ferrite_exact_scale_init(void) {
    const char *env = getenv("FERRITE_EXACT_SCALE");
    if (env && *env) {
        char *end = NULL;
        double v = strtod(env, &end);
        if (end != env && v > 0.25 && v <= 8.0) {
            double q120 = round(v * 120.0) / 120.0;
            exact_scale = (fabs(v - q120) < 0.002) ? (float)q120 : (float)v;
        }
    }
    // Never propagate LD_PRELOAD to child applications spawned by labwc.
    const char *preload = getenv("LD_PRELOAD");
    if (preload && strstr(preload, "libferrite-exact-scale.so")) {
        unsetenv("LD_PRELOAD");
    }
}

void wlr_output_state_set_scale(void *state, float scale) {
    static void (*real_fn)(void *, float) = NULL;
    if (!real_fn) {
        real_fn = (void (*)(void *, float))dlsym(RTLD_NEXT, "wlr_output_state_set_scale");
    }
    if (!real_fn) return;
    if (exact_scale > 0.0f && fabsf(scale - exact_scale) < 0.005f) {
        scale = exact_scale;
    }
    real_fn(state, scale);
}
