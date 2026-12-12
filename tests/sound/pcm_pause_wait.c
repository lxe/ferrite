/* A write blocked while another thread pauses the stream must keep
 * waiting for as long as the pause lasts (Linux: no timeout while PAUSED)
 * and finish after the release. The ring is 100 ms, so a timeout counted
 * across the 600 ms pause would end the write with EIO. */
#include "common.h"
#include "raw.h"
#define NAME "pcm_pause_wait"

static int fd;
static int16_t big[48000 * 2];
static int64_t a_result;
static int a_err;
static double a_end;

static void *writer(void *x) {
    (void)x;
    a_err = write_frames(fd, big, 48000, &a_result);
    a_end = now_s();
    return 0;
}

int main(int argc, char **argv) {
    const char *dev = argc > 1 ? argv[1] : "hw:0,0";
    snd_pcm_t *pcm;
    CHECK(snd_pcm_open(&pcm, dev, SND_PCM_STREAM_PLAYBACK, 0));
    setup(pcm, SND_PCM_ACCESS_RW_INTERLEAVED, 4800, 1200, NAME);
    struct pollfd pfd;
    CHECK(snd_pcm_poll_descriptors(pcm, &pfd, 1));
    fd = pfd.fd;
    tone(big, 48000);
    double t0 = now_s();
    pthread_t t;
    pthread_create(&t, 0, writer, 0);
    usleep(200000);
    int p1 = xv(fd, PAUSE, 1);
    int st_paused = pcm_state(fd);
    usleep(600000);
    int still = a_end == 0;
    int p0 = xv(fd, PAUSE, 0);
    pthread_join(t, 0);
    double t_write = a_end - t0;
    snd_pcm_close(pcm);
    int ok = p1 == 0 && p0 == 0 && st_paused == ST_PAUSED && still && a_err == 0 && a_result == 48000 && t_write > 1.4 && t_write < 1.9;
    printf("%s: %s PAUSE %d (state %s), writer still blocked after 600 ms paused: %s, PAUSE release %d; "
           "write returned %lld frames (err %d) after %.2f s\n", NAME, ok ? "PASS" : "FAIL", p1, st_paused >= 0 ? st_name[st_paused] : "?",
           still ? "yes" : "no", p0, (long long)a_result, a_err, t_write);
    return !ok;
}
