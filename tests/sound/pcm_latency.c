/* Latency numbers for one PCM (S16_LE stereo 48 kHz, 10 ms periods, 4
 * periods per ring), measured with raw ioctls so nothing in alsa-lib sits
 * in between:
 *  - start: a prefilled ring is started by hand 20 times; the time from
 *    the START ioctl to the first STATUS that shows hw_ptr moved;
 *  - wakeups: 3 s of blocking playback, one period per poll() wakeup; the
 *    spacing of the wakeups (ideal: 10 ms) as mean, standard deviation and
 *    largest deviation, after the first 10 to let the stream settle.
 * Each start run follows a DROP of the previous one, so PREPARE right
 * after a drop must work every time (on virtio it failed every other run
 * until sync_stop re-sent RELEASE). PASS also needs sane numbers (the
 * first move within 100 ms, mean spacing within 5 % of a period); the
 * numbers themselves are the point. */
#include "raw.h"
#include <math.h>
#include <poll.h>
#define NAME "pcm_latency"
#define PERIOD 480
#define PERIODS 4
#define RUNS 20
#define WAKEUPS 300

static int cmp(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }

static uint64_t hw_ptr(int fd) {
    uint8_t b[152];
    if (ioctl(fd, STATUS, b) < 0) return ~0ull;
    return *(uint64_t *)(b + 48); /* snd_pcm_status64.hw_ptr */
}

int main(void) {
    int fd = open(PCM_DEV, O_RDWR);
    if (fd < 0) { printf("%s: FAIL open: %s\n", NAME, strerror(errno)); return 1; }
    static int16_t buf[PERIOD * PERIODS * 2];
    for (int i = 0; i < PERIOD * PERIODS; i++) buf[2 * i] = buf[2 * i + 1] = (int16_t)(8000 * sin(2 * M_PI * 440 * i / 48000.0));
    int r = set_hw(fd, ACC_RW, FMT_S16, 2, 48000, PERIOD, PERIOD * PERIODS);
    if (r) { printf("%s: FAIL HW_PARAMS %d\n", NAME, r); return 1; }

    // START to the first position change
    double start[RUNS];
    int failed = 0;
    int64_t w;
    set_sw(fd, PERIOD, ~0ull, ~0ull);
    for (int i = 0; i < RUNS; i++) {
        int pr = xv(fd, PREPARE, 0);
        write_frames(fd, buf, PERIOD * PERIODS, &w);
        double t0 = mono();
        int sr = xv(fd, START, 0);
        if (pr || sr) failed++;
        double t = 0;
        while ((t = mono() - t0) < 1.0 && hw_ptr(fd) == 0) {}
        start[i] = t * 1000;
        xv(fd, DROP, 0);
    }
    qsort(start, RUNS, sizeof start[0], cmp);

    // period wakeups
    set_sw(fd, PERIOD, PERIOD * PERIODS, PERIOD * PERIODS);
    xv(fd, PREPARE, 0);
    struct pollfd p = { .fd = fd, .events = POLLOUT };
    double t[WAKEUPS];
    int n = 0, err = 0;
    write_frames(fd, buf, PERIOD * PERIODS, &w);
    while (n < WAKEUPS) {
        if (poll(&p, 1, 1000) != 1) { err = 1; break; }
        t[n++] = mono();
        if (write_frames(fd, buf, PERIOD, &w) || w != PERIOD) { err = 2; break; }
    }
    xv(fd, DROP, 0);
    close(fd);
    double sum = 0, sq = 0, maxdev = 0;
    int m = 0;
    for (int i = 11; i < n; i++, m++) {
        double d = (t[i] - t[i - 1]) * 1000;
        sum += d; sq += d * d;
        if (fabs(d - 10.0) > maxdev) maxdev = fabs(d - 10.0);
    }
    double mean = m ? sum / m : 0, sd = m ? sqrt(sq / m - mean * mean) : 0;
    int ok = !err && !failed && start[RUNS / 2] < 100 && fabs(mean - 10.0) < 0.5;
    printf("%s: %s START to first position change: median %.2f ms, min %.2f, max %.2f (%d runs, %d with PREPARE or START failing); "
           "period wakeups (10 ms periods): %d intervals, mean %.3f ms, sd %.3f ms, largest deviation %.3f ms%s\n",
           NAME, ok ? "PASS" : "FAIL", start[RUNS / 2], start[0], start[RUNS - 1], RUNS, failed, m, mean, sd, maxdev,
           err ? " (stopped early)" : "");
    return !ok;
}
