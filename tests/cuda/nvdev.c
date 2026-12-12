// Device-layer checks for /dev/nvidiactl and /dev/nvidia-uvm with no GPU,
// against what kernel-open/nvidia/nv.c does on Linux. Prints one line per
// check: "ok <what>" or "FAIL <what>: <detail>".
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#define NV_IOCTL(nr, size) _IOC(_IOC_READ | _IOC_WRITE, 'F', (nr), (size))
static int fails;
static void check(int ok, const char *what, const char *fmt, long a, long b) {
    if (ok) { printf("ok %s\n", what); return; }
    fails++; printf("FAIL %s: ", what); printf(fmt, a, b); printf("\n");
}

int main(void) {
    int fd = open("/dev/nvidiactl", O_RDWR);
    check(fd >= 0, "open /dev/nvidiactl", "errno %ld%ld", errno, 0);

    struct stat st; fstat(fd, &st);
    check(major(st.st_rdev) == 195 && minor(st.st_rdev) == 255, "fstat rdev 195:255", "%ld:%ld", major(st.st_rdev), minor(st.st_rdev));

    uint8_t ci[32 * 72]; memset(ci, 0xff, sizeof ci);
    int r = ioctl(fd, NV_IOCTL(200, sizeof ci), ci);
    int any = 0; for (int i = 0; i < 32; i++) any |= ci[i * 72];
    check(r == 0 && !any, "CARD_INFO: 32 entries, none valid", "r=%ld valid=%ld", r, any);

    r = ioctl(fd, NV_IOCTL(200, 71), ci);
    check(r == -1 && errno == EINVAL, "CARD_INFO with a bad size is EINVAL", "r=%ld errno=%ld", r, errno);

    r = ioctl(fd, NV_IOCTL(0x7f, 8), ci);
    check(r == -1 && errno == EINVAL, "unknown escape code is EINVAL", "r=%ld errno=%ld", r, errno);

    uint64_t mb = 128 << 20;
    r = ioctl(fd, NV_IOCTL(214, 8), &mb);
    int r2 = ioctl(fd, NV_IOCTL(214, 8), &mb);
    uint64_t mb2 = 256 << 20;
    int r3 = ioctl(fd, NV_IOCTL(214, 8), &mb2);
    check(r == 0 && r2 == 0 && r3 == -1 && errno == EBUSY, "SYS_PARAMS: set once, same again ok, different EBUSY", "r=%ld r3=%ld", r, r3);

    struct { uint32_t cmd, reply; char v[64]; } ver = { 0, 0, "620.73.04" };
    r = ioctl(fd, NV_IOCTL(210, sizeof ver), &ver);
    struct { uint32_t cmd, reply; char v[64]; } bad = { 0, 0, "1.2.3" };
    r2 = ioctl(fd, NV_IOCTL(210, sizeof bad), &bad);
    check(r == 0 && r2 == -1 && errno == EINVAL, "CHECK_VERSION_STR: 620.73.04 ok, 1.2.3 EINVAL", "r=%ld r2=%ld", r, r2);

    struct { int rc; uint32_t st; } woc = { -1, 1 };
    r = ioctl(fd, NV_IOCTL(218, sizeof woc), &woc);
    check(r == 0 && woc.rc == 0 && woc.st == 0, "WAIT_OPEN_COMPLETE: rc 0", "r=%ld rc=%ld", r, woc.rc);

    struct { uint32_t cmd, size; uint64_t ptr; } x = { 214, 8, (uintptr_t)&mb };
    r = ioctl(fd, NV_IOCTL(211, sizeof x), &x);
    check(r == 0, "IOCTL_XFER_CMD wrapping SYS_PARAMS", "r=%ld errno=%ld", r, errno);

    uint32_t ids[2] = { 0x100, 0 };
    r = ioctl(fd, NV_IOCTL(212, sizeof ids), ids);
    check(r == -1 && errno == EINVAL, "ATTACH_GPUS_TO_FD with an unknown GPU id is EINVAL", "r=%ld errno=%ld", r, errno);

    void *m = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check(m == MAP_FAILED && errno == EINVAL, "mmap without an mmap context is EINVAL", "m=%#lx errno=%ld", (long)m, errno);
    close(fd);

    mknod("/tmp/nvidia0", S_IFCHR | 0666, makedev(195, 0));
    fd = open("/tmp/nvidia0", O_RDWR);
    check(fd == -1 && errno == ENODEV, "open 195:0 with no GPU is ENODEV", "fd=%ld errno=%ld", fd, errno);

    fd = open("/dev/nvidia-uvm", O_RDWR);
    struct { uint64_t flags; uint32_t status; } ui = { 0, 0 };
    r = ioctl(fd, 0x30000001, &ui);
    check(fd >= 0 && r == 0 && ui.status == 0x56, "UVM_INITIALIZE answers NV_ERR_NOT_SUPPORTED", "r=%ld status=%#lx", r, ui.status);
    m = mmap(0, 4096, PROT_READ, MAP_SHARED, fd, 0);
    check(m == MAP_FAILED, "mmap of nvidia-uvm refused", "m=%#lx%ld", (long)m, 0);
    close(fd);

    printf("nvdev: %d failed\n", fails);
    return fails != 0;
}
