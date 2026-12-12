/* /dev/nvidia* through nv-rs-core on ferrite (scripts/nvdriver-smoke.sh):
 * version check, card info, an RM client allocated, controlled and freed,
 * a GPU class refused without a GPU backend, and UVM_INITIALIZE.
 * One PASS/FAIL line per check; exit status = number of failures. */
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define NV_IOWR(nr, size) (0xc0000000u | ((unsigned)(size) << 16) | ('F' << 8) | (nr))
#define NV_OK 0
#define NV_ERR_NOT_SUPPORTED 0x56

static int fails;
static void check(int ok, const char *what) { printf("%s %s\n", ok ? "PASS" : "FAIL", what); fails += !ok; }

struct rm_alloc { uint32_t root, parent, new_, cls; uint64_t params, rights; uint32_t params_size, flags, status, pad; };
struct rm_free { uint32_t root, parent, old, status; };
struct rm_control { uint32_t client, object, cmd, flags; uint64_t params; uint32_t params_size, status; };
struct api_version { uint32_t cmd, reply; char version[64]; };
struct card_info {
    uint8_t valid, pad[3];
    struct { uint32_t domain; uint8_t bus, slot, function, pad; uint16_t vendor, device; } pci;
    uint32_t gpu_id; uint16_t irq, pad2; uint64_t reg_address, reg_size, fb_address, fb_size;
    uint32_t minor; uint8_t dev_name[10], pad3[2];
};

static void show(const char *path) {
    char buf[1024];
    int fd = open(path, O_RDONLY);
    ssize_t n = fd < 0 ? -1 : read(fd, buf, sizeof buf - 1);
    check(n > 0, path);
    if (n > 0) { buf[n] = 0; fputs(buf, stdout); }
    if (fd >= 0) close(fd);
}

int main(void) {
    int ctl = open("/dev/nvidiactl", O_RDWR);
    check(ctl >= 0, "open /dev/nvidiactl");
    if (ctl < 0) return 1;

    struct api_version v = { .cmd = '2' }; /* query */
    int rc = ioctl(ctl, NV_IOWR(0xd2, sizeof v), &v);
    printf("    RM API version '%s' reply %u\n", v.version, v.reply);
    check(rc == 0 && v.reply == 1 && v.version[0], "NV_ESC_CHECK_VERSION_STR (query)");

    struct card_info ci[32];
    memset(ci, 0, sizeof ci);
    rc = ioctl(ctl, NV_IOWR(0xc8, sizeof ci), ci);
    printf("    card 0: valid %u %02x:%02x.%u %04x:%04x minor %u BAR0 %#llx\n", ci[0].valid, ci[0].pci.bus, ci[0].pci.slot,
           ci[0].pci.function, ci[0].pci.vendor, ci[0].pci.device, ci[0].minor, (unsigned long long)ci[0].reg_address);
    check(rc == 0 && ci[0].valid == 1 && ci[0].pci.vendor == 0x10de && ci[0].pci.device == 0x2b85, "NV_ESC_CARD_INFO lists the GB202");

    struct rm_alloc a = { .cls = 0x41 }; /* NV01_ROOT_CLIENT, handle chosen by RM */
    rc = ioctl(ctl, NV_IOWR(0x2b, sizeof a), &a);
    printf("    client handle %#x status %#x\n", a.new_, a.status);
    check(rc == 0 && a.status == NV_OK && a.new_ != 0, "NV_ESC_RM_ALLOC NV01_ROOT_CLIENT");
    uint32_t client = a.new_;

    struct rm_control c = { .client = client, .object = client, .cmd = 0 }; /* NULL command */
    rc = ioctl(ctl, NV_IOWR(0x2a, sizeof c), &c);
    check(rc == 0 && c.status == NV_OK, "NV_ESC_RM_CONTROL null command");

    uint8_t dev_params[0x38] = {0}; /* NV0080_ALLOC_PARAMETERS */
    struct rm_alloc d = { .root = client, .parent = client, .new_ = 0xcafe0001, .cls = 0x80, .params = (uintptr_t)dev_params };
    rc = ioctl(ctl, NV_IOWR(0x2b, sizeof d), &d);
    printf("    NV01_DEVICE_0 status %#x\n", d.status);
    check(rc == 0 && d.status != NV_OK, "NV01_DEVICE_0 refused (no GPU resource backend)");

    struct rm_free f = { .root = client, .parent = 0, .old = client };
    rc = ioctl(ctl, NV_IOWR(0x29, sizeof f), &f);
    check(rc == 0 && f.status == NV_OK, "NV_ESC_RM_FREE client");

    int gpu = open("/dev/nvidia0", O_RDWR);
    check(gpu >= 0, "open /dev/nvidia0");
    if (gpu >= 0) close(gpu);
    close(ctl);

    int uvm = open("/dev/nvidia-uvm", O_RDWR);
    check(uvm >= 0, "open /dev/nvidia-uvm");
    struct { uint64_t flags; uint32_t status, pad; } init = { 0 };
    rc = ioctl(uvm, 0x30000001, &init); /* UVM_INITIALIZE */
    check(rc == 0 && init.status == NV_OK, "UVM_INITIALIZE");
    rc = ioctl(uvm, 0x30000002, 0); /* UVM_DEINITIALIZE */
    check(rc == 0, "UVM_DEINITIALIZE");
    close(uvm);

    show("/proc/driver/nvidia/version");
    show("/proc/driver/nvidia/gpus/0000:01:00.0/information");
    show("/proc/driver/nvidia/libos");
    show("/sys/module/nvidia/initstate");
    show("/sys/module/nvidia_uvm/initstate");
    printf("nvrs_smoke: %d failure(s)\n", fails);
    return fails;
}
