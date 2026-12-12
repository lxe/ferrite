/* Small ABI checks against Linux's answers:
 *  - START on an empty playback ring: EPIPE, unless stop_threshold is the
 *    boundary (snd_pcm_playback_data), then it starts;
 *  - DRAIN on a non-blocking file: always EAGAIN, after the drain began;
 *  - ioctl arguments at the top of the address space: EFAULT, no crash;
 *  - the control device: read without SUBSCRIBE_EVENTS is EBADFD, a short
 *    buffer EINVAL, non-blocking EAGAIN, blocking sleeps until a signal. */
#include "raw.h"
#include <signal.h>
#define NAME "pcm_abi"

static void on_alarm(int s) { (void)s; }

int main(void) {
    int fd = open(PCM_DEV, O_RDWR);
    if (fd < 0) { printf("%s: FAIL open: %s\n", NAME, strerror(errno)); return 1; }
    set_hw(fd, ACC_RW, FMT_S16, 2, 48000, 1200, 4800);
    xv(fd, PREPARE, 0);
    int start_empty = xv(fd, START, 0);
    set_sw(fd, 1200, 1, ~0ull);
    xv(fd, PREPARE, 0);
    int start_boundary = xv(fd, START, 0);
    int st_run = pcm_state(fd);
    xv(fd, DROP, 0);
    /* bad pointers */
    int e_status = xv(fd, STATUS_EXT, (unsigned long)-8);
    int e_sync = xv(fd, SYNC_PTR, (unsigned long)-16);
    int e_write = xv(fd, WRITEI, (unsigned long)-8);
    close(fd);

    fd = open(PCM_DEV, O_RDWR | O_NONBLOCK);
    set_hw(fd, ACC_RW, FMT_S16, 2, 48000, 1200, 4800);
    xv(fd, PREPARE, 0);
    int drain_empty = xv(fd, DRAIN, 0);
    int st_empty = pcm_state(fd);
    static int16_t buf[4800 * 2];
    int64_t w;
    xv(fd, PREPARE, 0);
    write_frames(fd, buf, 4800, &w);
    int drain_full = xv(fd, DRAIN, 0);
    int st_full = pcm_state(fd);
    xv(fd, DROP, 0);
    close(fd);

    int c = open(CTL_DEV, O_RDWR);
    char ev[72];
    int r_unsub = read(c, ev, sizeof ev) < 0 ? -errno : 0;
    int one = 1;
    xi(c, CTL_SUBSCRIBE, &one);
    int r_short = read(c, ev, 8) < 0 ? -errno : 0;
    fcntl(c, F_SETFL, O_NONBLOCK);
    int r_nonblock = read(c, ev, sizeof ev) < 0 ? -errno : 0;
    fcntl(c, F_SETFL, 0);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm; /* no SA_RESTART: the read must come back with EINTR */
    sigaction(SIGALRM, &sa, 0);
    double t0 = mono();
    alarm(1);
    int r_block = read(c, ev, sizeof ev) < 0 ? -errno : 0;
    double slept = mono() - t0;
    close(c);

    int ok = start_empty == -EPIPE && start_boundary == 0 && st_run == ST_RUNNING && e_status == -EFAULT && e_sync == -EFAULT &&
             e_write == -EFAULT && drain_empty == -EAGAIN && st_empty == ST_SETUP && drain_full == -EAGAIN && st_full == ST_DRAINING &&
             r_unsub == -EBADFD && r_short == -EINVAL && r_nonblock == -EAGAIN && r_block == -EINTR && slept > 0.9;
    printf("%s: %s START empty %d, with stop_threshold=boundary %d (%s); bad pointers STATUS_EXT %d SYNC_PTR %d WRITEI %d; "
           "non-blocking DRAIN empty %d (%s), with data %d (%s); control read unsubscribed %d, short %d, non-blocking %d, "
           "blocking %d after %.1f s\n", NAME, ok ? "PASS" : "FAIL", start_empty, start_boundary, st_run >= 0 ? st_name[st_run] : "?",
           e_status, e_sync, e_write, drain_empty, st_empty >= 0 ? st_name[st_empty] : "?", drain_full,
           st_full >= 0 ? st_name[st_full] : "?", r_unsub, r_short, r_nonblock, r_block, slept);
    return !ok;
}
