/* Raw ALSA PCM ioctls (x86_64 numbers and layouts from <sound/asound.h>),
 * for tests that need several threads on one PCM file descriptor or that
 * probe the kernel ABI directly, without alsa-lib in between. */
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

#define PCM_DEV "/dev/snd/pcmC0D0p"
#define CTL_DEV "/dev/snd/controlC0"

#define HW_PARAMS 0xc2604111u
#define HW_FREE 0x4112u
#define SW_PARAMS 0xc0884113u
#define STATUS 0x80984120u
#define STATUS_EXT 0xc0984124u
#define SYNC_PTR 0xc0884123u
#define PREPARE 0x4140u
#define START 0x4142u
#define DROP 0x4143u
#define DRAIN 0x4144u
#define PAUSE 0x40044145u
#define WRITEI 0x40184150u
#define CTL_SUBSCRIBE 0xc0045516u

enum { ACC_MMAP = 0, ACC_RW = 3 };
enum { FMT_U8 = 1, FMT_S16 = 2, FMT_S32 = 10 };
enum { ST_OPEN, ST_SETUP, ST_PREPARED, ST_RUNNING, ST_XRUN, ST_DRAINING, ST_PAUSED };
static const char *st_name[] __attribute__((unused)) = { "OPEN", "SETUP", "PREPARED", "RUNNING", "XRUN", "DRAINING", "PAUSED", "SUSPENDED", "DISCONNECTED" };

struct hwp {
    uint32_t flags;
    uint32_t masks[8][8];
    uint32_t iv[21][3];
    uint32_t rmask, cmask, info, msbits, rate_num, rate_den;
    uint64_t fifo;
    uint8_t sync[16];
    uint8_t reserved[48];
};
struct swp {
    int32_t tstamp_mode;
    uint32_t period_step, sleep_min, pad;
    uint64_t avail_min, xfer_align, start_threshold, stop_threshold, silence_threshold, silence_size, boundary;
    uint32_t proto, tstamp_type;
    uint8_t reserved[56];
};
struct xferi { int64_t result; void *buf; uint64_t frames; };
_Static_assert(sizeof(struct hwp) == 608, "hw_params");
_Static_assert(sizeof(struct swp) == 136, "sw_params");

/* ioctl returning 0 or -errno */
static inline int xi(int fd, unsigned long req, void *arg) { return ioctl(fd, req, arg) < 0 ? -errno : 0; }
static inline int xv(int fd, unsigned long req, unsigned long arg) { return ioctl(fd, req, arg) < 0 ? -errno : 0; }

static inline double mono(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec + ts.tv_nsec / 1e9;
}

/* HW_PARAMS with one value for access, format, channels, rate, period and buffer size */
static inline int set_hw(int fd, int access, int fmt, int ch, int rate, int period, int buffer) {
    struct hwp p;
    memset(&p, 0, sizeof p);
    for (int i = 0; i < 3; i++) memset(p.masks[i], 0xff, 32);
    for (int i = 0; i < 12; i++) { p.iv[i][0] = 0; p.iv[i][1] = ~0u; }
    memset(p.masks[0], 0, 32); p.masks[0][0] = 1u << access;
    memset(p.masks[1], 0, 32); p.masks[1][fmt / 32] = 1u << (fmt % 32);
    int vals[][2] = { { 10, ch }, { 11, rate }, { 13, period }, { 17, buffer } };
    for (int i = 0; i < 4; i++) { p.iv[vals[i][0] - 8][0] = p.iv[vals[i][0] - 8][1] = vals[i][1]; }
    p.rmask = ~0u;
    return xi(fd, HW_PARAMS, &p);
}

/* SW_PARAMS; a threshold of ~0 means "the boundary" (fetched first) */
static inline int set_sw(int fd, uint64_t avail_min, uint64_t start, uint64_t stop) {
    struct swp s;
    memset(&s, 0, sizeof s);
    s.period_step = 1; s.avail_min = 1; s.start_threshold = 1; s.stop_threshold = 1; s.proto = 0x20012;
    int r = xi(fd, SW_PARAMS, &s);
    if (r) return r;
    uint64_t b = s.boundary;
    memset(&s, 0, sizeof s);
    s.period_step = 1; s.proto = 0x20012;
    s.avail_min = avail_min;
    s.start_threshold = start == ~0ull ? b : start;
    s.stop_threshold = stop == ~0ull ? b : stop;
    return xi(fd, SW_PARAMS, &s);
}

static inline int pcm_state(int fd) {
    uint8_t b[152];
    if (ioctl(fd, STATUS, b) < 0) return -errno;
    return *(int *)b;
}

static inline int write_frames(int fd, void *buf, uint64_t frames, int64_t *result) {
    struct xferi x = { 0, buf, frames };
    int r = xi(fd, WRITEI, &x);
    *result = x.result;
    return r;
}
