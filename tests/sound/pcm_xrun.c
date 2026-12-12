/* Underrun: play 0.2 s through a 100 ms ring, then stop feeding for 0.5 s
 * so the ring runs dry. The next write must fail with -EPIPE with the PCM
 * in XRUN; snd_pcm_prepare must bring it back to PREPARED so the following
 * writes play again. */
#include "common.h"
#include <errno.h>
#include <unistd.h>
#define NAME "pcm_xrun"

static void play(snd_pcm_t *pcm, snd_pcm_uframes_t frames) {
    int16_t buf[1200 * 2];
    while (frames > 0) {
        snd_pcm_uframes_t n = frames < 1200 ? frames : 1200;
        tone(buf, n);
        snd_pcm_sframes_t r = snd_pcm_writei(pcm, buf, n);
        if (r < 0) { printf("%s: FAIL writei: %s\n", NAME, snd_strerror(r)); exit(1); }
        frames -= r;
    }
}

int main(int argc, char **argv) {
    const char *dev = argc > 1 ? argv[1] : "hw:0,0";
    snd_pcm_t *pcm;
    CHECK(snd_pcm_open(&pcm, dev, SND_PCM_STREAM_PLAYBACK, 0));
    setup(pcm, SND_PCM_ACCESS_RW_INTERLEAVED, 4800, 1200, NAME);
    play(pcm, 9600);
    snd_pcm_state_t before = snd_pcm_state(pcm);
    usleep(500000);
    int16_t buf[1200 * 2];
    tone(buf, 1200);
    snd_pcm_sframes_t r = snd_pcm_writei(pcm, buf, 1200);
    snd_pcm_state_t st = snd_pcm_state(pcm);
    if (r != -EPIPE || st != SND_PCM_STATE_XRUN) {
        printf("%s: FAIL write after the stall returned %ld (%s) in state %s; want -EPIPE in XRUN\n", NAME, (long)r,
               r < 0 ? snd_strerror(r) : "ok", snd_pcm_state_name(st));
        return 1;
    }
    snd_pcm_status_t *s;
    snd_pcm_status_alloca(&s);
    CHECK(snd_pcm_status(pcm, s));
    snd_pcm_uframes_t avail_at_xrun = snd_pcm_status_get_avail(s);
    CHECK(snd_pcm_prepare(pcm));
    snd_pcm_state_t after_prepare = snd_pcm_state(pcm);
    play(pcm, 9600);
    CHECK(snd_pcm_drain(pcm));
    snd_pcm_close(pcm);
    int ok = before == SND_PCM_STATE_RUNNING && after_prepare == SND_PCM_STATE_PREPARED;
    printf("%s: %s state %s before the stall, write after it -EPIPE in state XRUN (status avail %lu of 4800), "
           "%s after snd_pcm_prepare, 0.2 s more played and drained\n", NAME, ok ? "PASS" : "FAIL",
           snd_pcm_state_name(before), (unsigned long)avail_at_xrun, snd_pcm_state_name(after_prepare));
    return !ok;
}
