/* epoll on a playing PCM while other threads hammer it, for SMP kernels:
 * the main thread plays 2 s of tone, waiting for room with epoll_wait;
 * one thread loops on SW_PARAMS and STATUS (on a running stream each
 * SW_PARAMS re-checks the state and wakes waiters), two loop on their own
 * epoll instances watching the same PCM (readiness scans that call the
 * PCM's poll under the epoll lock). A wakeup issued while the PCM's lock
 * is held would deadlock against such a scan; the test must finish in
 * real time. */
#include "common.h"
#include "raw.h"
#include <sys/epoll.h>
#define NAME "pcm_epoll"

static int fd;
static volatile int done;
static long statuses, scans;

static void *status_loop(void *x) {
    (void)x;
    uint8_t b[152];
    struct swp s;
    while (!done) {
        memset(&s, 0, sizeof s);
        s.period_step = 1; s.avail_min = 1; s.start_threshold = 1; s.stop_threshold = 9600; s.proto = 0x20012;
        ioctl(fd, SW_PARAMS, &s);
        ioctl(fd, STATUS, b);
        statuses++;
    }
    return 0;
}
static void *scan_loop(void *x) {
    (void)x;
    int ep = epoll_create1(0);
    struct epoll_event ev = { .events = EPOLLOUT, .data.fd = fd }, out;
    epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev);
    while (!done) { epoll_wait(ep, &out, 1, 0); scans++; }
    close(ep);
    return 0;
}

int main(int argc, char **argv) {
    const char *dev = argc > 1 ? argv[1] : "hw:0,0";
    snd_pcm_t *pcm;
    CHECK(snd_pcm_open(&pcm, dev, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK));
    setup(pcm, SND_PCM_ACCESS_RW_INTERLEAVED, 9600, 2400, NAME);
    struct pollfd pfd;
    CHECK(snd_pcm_poll_descriptors(pcm, &pfd, 1));
    fd = pfd.fd;
    int ep = epoll_create1(0);
    struct epoll_event ev = { .events = EPOLLOUT, .data.fd = fd }, out;
    if (epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) < 0) { printf("%s: FAIL epoll_ctl: %s\n", NAME, strerror(errno)); return 1; }
    pthread_t a, b, c;
    pthread_create(&a, 0, status_loop, 0);
    pthread_create(&b, 0, scan_loop, 0);
    pthread_create(&c, 0, scan_loop, 0);
    int16_t buf[2400 * 2];
    snd_pcm_uframes_t left = 2 * RATE;
    int waits = 0, timeouts = 0;
    double t0 = now_s();
    while (left > 0) {
        snd_pcm_uframes_t n = left < 2400 ? left : 2400;
        tone(buf, n);
        snd_pcm_sframes_t r;
        while ((r = snd_pcm_writei(pcm, buf, n)) == -EAGAIN) {
            int e = epoll_wait(ep, &out, 1, 2000);
            if (e == 0) { timeouts++; break; }
            waits++;
        }
        if (timeouts) break;
        if (r < 0) { printf("%s: FAIL writei: %s\n", NAME, snd_strerror(r)); return 1; }
        if ((snd_pcm_uframes_t)r < n) { tone_pos -= n - r; }
        left -= r;
    }
    CHECK(snd_pcm_nonblock(pcm, 0));
    snd_pcm_drain(pcm);
    double t = now_s() - t0;
    done = 1;
    pthread_join(a, 0);
    pthread_join(b, 0);
    pthread_join(c, 0);
    snd_pcm_close(pcm);
    int ok = !timeouts && waits > 0 && t > 1.9 && t < 2.6 && statuses > 0 && scans > 0;
    printf("%s: %s 96000 frames in %.3f s, %d epoll wakeups, %d epoll timeouts, other threads ran %s\n",
           NAME, ok ? "PASS" : "FAIL", t, waits, timeouts, statuses > 0 && scans > 0 ? "SW_PARAMS/STATUS and epoll loops" : "too little");
    return !ok;
}
