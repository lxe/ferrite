/* Non-blocking playback: 1 s of tone through snd_pcm_writei on a PCM
 * opened with SND_PCM_NONBLOCK. A full ring must give -EAGAIN; the test
 * then waits alternately with poll() on the PCM's descriptors and with
 * snd_pcm_wait until there is room. A non-blocking drain must give -EAGAIN. */
#include "common.h"
#include <errno.h>
#include <poll.h>
#define NAME "pcm_nonblock"

int main(int argc, char **argv) {
    const char *dev = argc > 1 ? argv[1] : "hw:0,0";
    snd_pcm_t *pcm;
    CHECK(snd_pcm_open(&pcm, dev, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK));
    setup(pcm, SND_PCM_ACCESS_RW_INTERLEAVED, 9600, 2400, NAME);
    int nfds = snd_pcm_poll_descriptors_count(pcm);
    struct pollfd fds[8];
    if (nfds < 1 || nfds > 8) { printf("%s: FAIL %d poll descriptors\n", NAME, nfds); return 1; }
    CHECK(snd_pcm_poll_descriptors(pcm, fds, nfds));
    enum { CHUNK = 2400 };
    int16_t buf[CHUNK * 2];
    snd_pcm_uframes_t left = RATE, off = 0; /* off: frames of buf already written */
    int eagain = 0, polls = 0, waits = 0;
    double t0 = now_s();
    tone(buf, CHUNK);
    while (left > 0) {
        snd_pcm_uframes_t n = CHUNK - off < left ? CHUNK - off : left;
        snd_pcm_sframes_t r = snd_pcm_writei(pcm, buf + 2 * off, n);
        if (r == -EAGAIN) {
            if (eagain++ % 2 == 0) {
                /* raw poll: the PCM must report POLLOUT once avail >= avail_min */
                int p = poll(fds, nfds, 2000);
                unsigned short rev = 0;
                CHECK(snd_pcm_poll_descriptors_revents(pcm, fds, nfds, &rev));
                if (p <= 0 || !(rev & POLLOUT)) { printf("%s: FAIL poll returned %d, revents %#x\n", NAME, p, rev); return 1; }
                polls++;
            } else {
                int w = snd_pcm_wait(pcm, 2000);
                if (w != 1) { printf("%s: FAIL snd_pcm_wait returned %d\n", NAME, w); return 1; }
                waits++;
            }
            continue;
        }
        if (r < 0) { printf("%s: FAIL writei: %s\n", NAME, snd_strerror(r)); return 1; }
        off += r;
        left -= r;
        if (off == CHUNK) { off = 0; tone(buf, CHUNK); }
    }
    double t_write = now_s() - t0;
    int d = snd_pcm_drain(pcm);
    if (d != -EAGAIN) { printf("%s: FAIL non-blocking drain returned %d, want -EAGAIN\n", NAME, d); return 1; }
    CHECK(snd_pcm_nonblock(pcm, 0));
    CHECK(snd_pcm_drain(pcm));
    double t_all = now_s() - t0;
    snd_pcm_close(pcm);
    int ok = eagain > 0 && polls > 0 && waits > 0 && t_all > 0.95 && t_all < 1.5;
    printf("%s: %s 48000 frames, %d EAGAIN, %d poll wakeups, %d snd_pcm_wait wakeups, "
           "non-blocking drain -EAGAIN, writes done after %.3f s, drained after %.3f s\n",
           NAME, ok ? "PASS" : "FAIL", eagain, polls, waits, t_write, t_all);
    return !ok;
}
