/* Data mmap accounting, as in Linux's snd_pcm_mmap_data and mmap_count:
 * mapping a ring set up for read/write access fails (EINVAL), so does a
 * mapping larger than the ring or past its end. While a mapping exists,
 * HW_FREE and HW_PARAMS fail with EBADFD; closing the file does not free
 * the substream until the mapping goes, so a non-blocking open meanwhile
 * gets EBUSY; after munmap the device opens again and works. */
#include "raw.h"
#include <sys/mman.h>
#define NAME "pcm_mmap_life"

static int mm(int fd, size_t len, off_t off, void **p) {
    *p = mmap(0, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, off);
    return *p == MAP_FAILED ? -errno : 0;
}

int main(void) {
    void *p;
    int fd = open(PCM_DEV, O_RDWR);
    if (fd < 0) { printf("%s: FAIL open: %s\n", NAME, strerror(errno)); return 1; }
    set_hw(fd, ACC_RW, FMT_S16, 2, 48000, 1200, 4800);
    int m_rw = mm(fd, 4096, 0, &p);
    int h0 = set_hw(fd, ACC_MMAP, FMT_S16, 2, 48000, 1200, 4800); /* 19200 bytes: 5 pages */
    int m_big = mm(fd, 8 * 4096, 0, &p);
    int m_past = mm(fd, 4096, 5 * 4096, &p);
    int m_ok = mm(fd, 19200, 0, &p);
    if (m_ok == 0) memset(p, 0x11, 19200);
    int hf = xv(fd, HW_FREE, 0);
    int hp = set_hw(fd, ACC_MMAP, FMT_S16, 2, 48000, 2400, 9600);
    close(fd);
    int fd2 = open(PCM_DEV, O_RDWR | O_NONBLOCK);
    int busy = fd2 < 0 ? -errno : 0;
    if (fd2 >= 0) close(fd2);
    int unmapped = m_ok == 0 ? munmap(p, 19200) : -1;
    int fd3 = open(PCM_DEV, O_RDWR | O_NONBLOCK);
    int reopen = fd3 < 0 ? -errno : 0;
    int h3 = fd3 >= 0 ? set_hw(fd3, ACC_MMAP, FMT_S16, 2, 48000, 1200, 4800) : -1;
    void *q;
    int m3 = fd3 >= 0 ? mm(fd3, 19200, 0, &q) : -1;
    if (m3 == 0) munmap(q, 19200);
    int hf3 = fd3 >= 0 ? xv(fd3, HW_FREE, 0) : -1;
    if (fd3 >= 0) close(fd3);
    int ok = m_rw == -EINVAL && h0 == 0 && m_big == -EINVAL && m_past == -EINVAL && m_ok == 0 && hf == -EBADFD &&
             hp == -EBADFD && busy == -EBUSY && unmapped == 0 && reopen == 0 && h3 == 0 && m3 == 0 && hf3 == 0;
    printf("%s: %s mmap with RW access %d, too long %d, past the end %d, whole ring %d; while mapped HW_FREE %d, HW_PARAMS %d; "
           "open after close while mapped %d; after munmap open %d, HW_PARAMS %d, mmap %d, HW_FREE %d\n", NAME, ok ? "PASS" : "FAIL",
           m_rw, m_big, m_past, m_ok, hf, hp, busy, reopen, h3, m3, hf3);
    return !ok;
}
