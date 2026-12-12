// Minimal self-hosted kernel reload utility for Ferrite.
// Usage: ferrite-kexec <kernel-elf> [--initrd <cpio>] [--cmdline <str>] [--append <extra>]
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef __NR_kexec_file_load
#define __NR_kexec_file_load 320
#endif

#define KEXEC_FILE_NO_INITRAMFS 0x4
#define LINUX_REBOOT_MAGIC1     0xfee1dead
#define LINUX_REBOOT_MAGIC2     672274793
#define LINUX_REBOOT_CMD_KEXEC  0x45584543

static void usage(const char *argv0) {
    fprintf(stderr,
            "Usage: %s <kernel-elf> [--initrd <cpio>] [--cmdline <str>] [--append <extra>]\n",
            argv0);
    exit(2);
}

int main(int argc, char **argv) {
    if (argc < 2) usage(argv[0]);

    const char *kernel_path = argv[1];
    const char *initrd_path = NULL;
    const char *cmdline = NULL;
    const char *append = NULL;

    for (int i = 2; i < argc; i++) {
        if (strcmp(argv[i], "--initrd") == 0 && i + 1 < argc) {
            initrd_path = argv[++i];
        } else if (strcmp(argv[i], "--cmdline") == 0 && i + 1 < argc) {
            cmdline = argv[++i];
        } else if (strcmp(argv[i], "--append") == 0 && i + 1 < argc) {
            append = argv[++i];
        } else {
            usage(argv[0]);
        }
    }

    int kfd = open(kernel_path, O_RDONLY);
    if (kfd < 0) {
        fprintf(stderr, "ferrite-kexec: open %s: %s\n", kernel_path, strerror(errno));
        return 1;
    }

    int ifd = -1;
    unsigned long flags = KEXEC_FILE_NO_INITRAMFS;
    if (initrd_path) {
        ifd = open(initrd_path, O_RDONLY);
        if (ifd < 0) {
            fprintf(stderr, "ferrite-kexec: open %s: %s\n", initrd_path, strerror(errno));
            return 1;
        }
        flags = 0;
    }

    char cmd_buf[4096];
    const char *final_cmd = NULL;
    size_t final_len = 0;

    if (cmdline) {
        final_cmd = cmdline;
        final_len = strlen(cmdline) + 1;
    } else if (append) {
        int cfd = open("/proc/cmdline", O_RDONLY);
        ssize_t n = 0;
        if (cfd >= 0) {
            n = read(cfd, cmd_buf, sizeof(cmd_buf) - 1);
            close(cfd);
            if (n < 0) n = 0;
        }
        while (n > 0 && (cmd_buf[n - 1] == '\n' || cmd_buf[n - 1] == '\r' || cmd_buf[n - 1] == ' '))
            n--;
        cmd_buf[n] = '\0';
        int written = snprintf(cmd_buf + n, sizeof(cmd_buf) - (size_t)n,
                               "%s%s", n > 0 ? " " : "", append);
        if (written < 0 || (size_t)n + (size_t)written >= sizeof(cmd_buf)) {
            fprintf(stderr, "ferrite-kexec: cmdline too long\n");
            return 1;
        }
        final_cmd = cmd_buf;
        final_len = (size_t)n + (size_t)written + 1;
    }

    long r = syscall(__NR_kexec_file_load, kfd, ifd, final_len, final_cmd, flags);
    if (r < 0) {
        fprintf(stderr, "ferrite-kexec: kexec_file_load failed: %s\n", strerror(errno));
        return 1;
    }

    sync();
    r = syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, LINUX_REBOOT_CMD_KEXEC, 0);
    fprintf(stderr, "ferrite-kexec: reboot(KEXEC) failed: %s\n", strerror(errno));
    return 1;
}
