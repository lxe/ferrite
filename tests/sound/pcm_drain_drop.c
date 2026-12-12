/* A drain in one thread must not block other ioctls, and DROP from another
 * thread must end it at once: thread A drains a full 1 s ring; 200 ms in,
 * the main thread reads STATUS (must answer right away, state DRAINING)
 * and sends DROP, after which A's DRAIN returns 0. */
#include "common.h"
#include "raw.h"
#define NAME "pcm_drain_drop"

static int fd;
static int a_ret;
static double a_end;

static void *drainer(void *x) {
    (void)x;
    a_ret = xv(fd, DRAIN, 0);
    a_end = now_s();
    return 0;
}

int main(int argc, char **argv) {
    const char *dev = argc > 1 ? argv[1] : "hw:0,0";
    snd_pcm_t *pcm;
    CHECK(snd_pcm_open(&pcm, dev, SND_PCM_STREAM_PLAYBACK, 0));
    setup(pcm, SND_PCM_ACCESS_RW_INTERLEAVED, 48000, 12000, NAME);
    struct pollfd pfd;
    CHECK(snd_pcm_poll_descriptors(pcm, &pfd, 1));
    fd = pfd.fd;
    static int16_t buf[48000 * 2];
    tone(buf, 48000);
    int64_t w;
    int we = write_frames(fd, buf, 48000, &w);
    pthread_t t;
    double t0 = now_s();
    pthread_create(&t, 0, drainer, 0);
    usleep(200000);
    double s0 = now_s();
    int st = pcm_state(fd);
    double t_status = now_s() - s0;
    double d0 = now_s();
    int dr = xv(fd, DROP, 0);
    pthread_join(t, 0);
    double after_drop = a_end - d0, total = a_end - t0;
    int st_end = pcm_state(fd);
    snd_pcm_close(pcm);
    int ok = we == 0 && w == 48000 && st == ST_DRAINING && t_status < 0.05 && dr == 0 && a_ret == 0 && after_drop < 0.05 && st_end == ST_SETUP;
    printf("%s: %s STATUS during the drain answered in %s with state %s; DROP %d; DRAIN returned %d %s after it "
           "(%.2f s after it began); state %s\n", NAME, ok ? "PASS" : "FAIL", t_status < 0.05 ? "under 50 ms" : "50 ms or more",
           st >= 0 ? st_name[st] : "?", dr, a_ret, after_drop < 0.05 ? "under 50 ms" : "50 ms or more", total,
           st_end >= 0 ? st_name[st_end] : "?");
    return !ok;
}
