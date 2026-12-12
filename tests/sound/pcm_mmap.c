/* MMAP_INTERLEAVED playback: 1 s of tone written straight into the
 * mmapped ring buffer with snd_pcm_mmap_begin/commit, started explicitly
 * once the ring is full, then woken by snd_pcm_wait whenever a period
 * frees up. */
#include "common.h"
#include <errno.h>
#define NAME "pcm_mmap"

int main(int argc, char **argv) {
    const char *dev = argc > 1 ? argv[1] : "hw:0,0";
    snd_pcm_t *pcm;
    CHECK(snd_pcm_open(&pcm, dev, SND_PCM_STREAM_PLAYBACK, 0));
    setup(pcm, SND_PCM_ACCESS_MMAP_INTERLEAVED, 9600, 2400, NAME);
    snd_pcm_uframes_t left = RATE;
    int started = 0, commits = 0, waits = 0;
    double t0 = now_s();
    while (left > 0) {
        snd_pcm_sframes_t avail = snd_pcm_avail_update(pcm);
        if (avail < 0) { printf("%s: FAIL avail_update: %s\n", NAME, snd_strerror(avail)); return 1; }
        if (avail < 2400 && (snd_pcm_uframes_t)avail < left) {
            if (!started) { CHECK(snd_pcm_start(pcm)); started = 1; continue; }
            int w = snd_pcm_wait(pcm, 2000);
            if (w != 1) { printf("%s: FAIL snd_pcm_wait returned %d\n", NAME, w); return 1; }
            waits++;
            continue;
        }
        snd_pcm_uframes_t frames = (snd_pcm_uframes_t)avail < left ? (snd_pcm_uframes_t)avail : left;
        const snd_pcm_channel_area_t *areas;
        snd_pcm_uframes_t offset;
        CHECK(snd_pcm_mmap_begin(pcm, &areas, &offset, &frames));
        if (areas[0].step != 32 || areas[0].first != 0 || areas[1].first != 16 || areas[0].addr != areas[1].addr) {
            printf("%s: FAIL unexpected channel areas\n", NAME);
            return 1;
        }
        tone((int16_t *)areas[0].addr + offset * 2, frames);
        snd_pcm_sframes_t c = snd_pcm_mmap_commit(pcm, offset, frames);
        if (c < 0 || (snd_pcm_uframes_t)c != frames) { printf("%s: FAIL mmap_commit returned %ld\n", NAME, (long)c); return 1; }
        commits++;
        left -= frames;
    }
    if (!started) CHECK(snd_pcm_start(pcm));
    snd_pcm_state_t st = snd_pcm_state(pcm);
    double t_fill = now_s() - t0;
    CHECK(snd_pcm_drain(pcm));
    double t = now_s() - t0;
    snd_pcm_close(pcm);
    int ok = st == SND_PCM_STATE_RUNNING && t > 0.95 && t < 1.5 && waits > 0;
    printf("%s: %s 48000 frames in %d mmap commits, %d snd_pcm_wait wakeups, state %s after the last commit at %.3f s, drained after %.3f s\n",
           NAME, ok ? "PASS" : "FAIL", commits, waits, snd_pcm_state_name(st), t_fill, t);
    return !ok;
}
