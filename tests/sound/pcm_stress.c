/* Churn the stream lifecycle while the device still holds transfers:
 * 40 rounds of open, configure (three different ring sizes), play a few
 * periods, then one of: drop and reconfigure at once, close while running,
 * or pause, drop and close. Each path stops a stream the device is still
 * working on and frees or replaces its ring, so the kernel must keep every
 * ring alive until the device has handed back its transfers. */
#include "common.h"
#define NAME "pcm_stress"

int main(int argc, char **argv) {
    const char *dev = argc > 1 ? argv[1] : "hw:0,0";
    static const snd_pcm_uframes_t cfg[3][2] = { { 4800, 1200 }, { 9600, 2400 }, { 19200, 4800 } };
    int16_t buf[4800 * 2];
    double t0 = now_s();
    int rounds = 0;
    for (int i = 0; i < 40; i++) {
        snd_pcm_t *pcm;
        CHECK(snd_pcm_open(&pcm, dev, SND_PCM_STREAM_PLAYBACK, 0));
        setup(pcm, SND_PCM_ACCESS_RW_INTERLEAVED, cfg[i % 3][0], cfg[i % 3][1], NAME);
        for (int k = 0; k < 3; k++) {
            tone(buf, cfg[i % 3][1]);
            snd_pcm_sframes_t r = snd_pcm_writei(pcm, buf, cfg[i % 3][1]);
            if (r < 0) { printf("%s: FAIL round %d writei: %s\n", NAME, i, snd_strerror(r)); return 1; }
        }
        switch (i % 3) {
        case 0: /* drop, then a new ring right away, and play on it */
            CHECK(snd_pcm_drop(pcm));
            setup(pcm, SND_PCM_ACCESS_RW_INTERLEAVED, cfg[(i + 1) % 3][0], cfg[(i + 1) % 3][1], NAME);
            tone(buf, 1200);
            if (snd_pcm_writei(pcm, buf, 1200) < 0) { printf("%s: FAIL round %d write after reconfigure\n", NAME, i); return 1; }
            break;
        case 1: /* close while running */
            break;
        case 2: /* pause, then drop */
            CHECK(snd_pcm_pause(pcm, 1));
            CHECK(snd_pcm_drop(pcm));
            break;
        }
        CHECK(snd_pcm_close(pcm));
        rounds++;
    }
    double t = now_s() - t0;
    printf("%s: %s %d rounds of open/play/stop/reconfigure/close in %.2f s\n", NAME, rounds == 40 ? "PASS" : "FAIL", rounds, t);
    return rounds != 40;
}
