/* Shared helpers for the ALSA user-space tests: a phase-continuous 440 Hz
 * S16_LE stereo tone, a monotonic clock in seconds, hw params setup. */
#include <alsa/asoundlib.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define RATE 48000
#define CHANNELS 2

static inline double now_s(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec + ts.tv_nsec / 1e9;
}

static unsigned long tone_pos;
/* Fill `frames` interleaved stereo frames of the tone, continuing where the last call stopped. */
static inline void tone(int16_t *buf, snd_pcm_uframes_t frames) {
    for (snd_pcm_uframes_t i = 0; i < frames; i++, tone_pos++) {
        int16_t s = (int16_t)(0.5 * 32767 * sin(2 * M_PI * 440.0 * tone_pos / RATE));
        buf[2 * i] = buf[2 * i + 1] = s;
    }
}

#define CHECK(x) do { int _e = (x); if (_e < 0) { \
    printf("%s: FAIL %s: %s\n", NAME, #x, snd_strerror(_e)); exit(1); } } while (0)

/* S16_LE stereo 48 kHz with the given access, buffer and period (frames). */
static inline void setup(snd_pcm_t *pcm, snd_pcm_access_t access, snd_pcm_uframes_t buffer, snd_pcm_uframes_t period, const char *NAME) {
    snd_pcm_hw_params_t *hw;
    snd_pcm_hw_params_alloca(&hw);
    CHECK(snd_pcm_hw_params_any(pcm, hw));
    CHECK(snd_pcm_hw_params_set_access(pcm, hw, access));
    CHECK(snd_pcm_hw_params_set_format(pcm, hw, SND_PCM_FORMAT_S16_LE));
    CHECK(snd_pcm_hw_params_set_channels(pcm, hw, CHANNELS));
    CHECK(snd_pcm_hw_params_set_rate(pcm, hw, RATE, 0));
    CHECK(snd_pcm_hw_params_set_period_size_near(pcm, hw, &period, 0));
    CHECK(snd_pcm_hw_params_set_buffer_size_near(pcm, hw, &buffer));
    CHECK(snd_pcm_hw_params(pcm, hw));
}
