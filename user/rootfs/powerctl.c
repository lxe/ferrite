/* Native poweroff / reboot / halt / shutdown for Ferrite OS.
 *
 * Calls sync(2) and Linux reboot(2) directly — no systemd or BusyBox required.
 * Installed at /usr/local/sbin/poweroff with symlinks reboot, halt, shutdown.
 */
#define _DEFAULT_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/reboot.h>
#include <unistd.h>

static const char *base_name(const char *p) {
    const char *s = strrchr(p, '/');
    return s ? s + 1 : p;
}

int main(int argc, char **argv) {
    const char *prog = (argc > 0 && argv[0]) ? base_name(argv[0]) : "poweroff";
    int cmd = RB_POWER_OFF;
    int force = 0;

    if (strcmp(prog, "reboot") == 0) {
        cmd = RB_AUTOBOOT;
    } else if (strcmp(prog, "halt") == 0) {
        cmd = RB_HALT_SYSTEM;
    } else if (strcmp(prog, "shutdown") == 0) {
        cmd = RB_POWER_OFF;
    }

    for (int i = 1; i < argc; i++) {
        const char *a = argv[i];
        if (strcmp(a, "-f") == 0 || strcmp(a, "--force") == 0) {
            force = 1;
        } else if (strcmp(a, "-r") == 0 || strcmp(a, "--reboot") == 0) {
            cmd = RB_AUTOBOOT;
        } else if (strcmp(a, "-P") == 0 || strcmp(a, "--poweroff") == 0 || strcmp(a, "-p") == 0) {
            cmd = RB_POWER_OFF;
        } else if (strcmp(a, "-H") == 0 || strcmp(a, "--halt") == 0) {
            cmd = RB_HALT_SYSTEM;
        } else if (strcmp(a, "-h") == 0) {
            if (strcmp(prog, "shutdown") == 0) {
                cmd = RB_POWER_OFF;
            } else {
                fprintf(stderr, "usage: %s [-f] [-p|-r|-H]\n", prog);
                return 0;
            }
        } else if (strcmp(a, "--help") == 0) {
            fprintf(stderr, "usage: %s [-f] [-h|-P|-r|-H] [now]\n", prog);
            return 0;
        } else if (strcmp(a, "now") == 0 || strcmp(a, "+0") == 0) {
            /* immediate shutdown */
        }
    }

    if (geteuid() != 0) {
        fprintf(stderr, "%s: must be root (try: sudo %s)\n", prog, prog);
        return 1;
    }

    if (!force) {
        signal(SIGTERM, SIG_IGN);
        signal(SIGHUP, SIG_IGN);
        kill(-1, SIGTERM);
        sync();
        usleep(200000);
    }
    sync();
    sync();

    if (reboot(cmd) != 0) {
        fprintf(stderr, "%s: reboot(2) failed: %s\n", prog, strerror(errno));
        return 1;
    }
    return 0;
}
