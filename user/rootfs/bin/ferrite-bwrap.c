/*
 * ferrite-bwrap: lightweight bubblewrap passthrough shim for Ferrite OS.
 *
 * Arch Linux's gdk-pixbuf2 delegates PNG/JPG/SVG decoding to libglycin, which
 * unconditionally invokes `bwrap --unshare-all ... <loader> --dbus-fd <N>`.
 * Ferrite OS does not implement Linux mount/user namespaces, so real bwrap
 * exits 1 and breaks every GTK3/GTK4/swaybg image load.
 *
 * This shim parses bwrap's option arities, preserves inherited FDs (including
 * --dbus-fd), applies safe --setenv values, and execs the target binary.
 */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int is_in(const char *s, const char *const *list) {
    for (int i = 0; list[i]; i++) {
        if (strcmp(s, list[i]) == 0) return 1;
    }
    return 0;
}

int main(int argc, char **argv) {
    static const char *const ZERO_ARGS[] = {
        "--unshare-all", "--unshare-user", "--unshare-user-try",
        "--unshare-ipc", "--unshare-pid", "--unshare-net", "--unshare-uts",
        "--unshare-cgroup", "--unshare-cgroup-try", "--share-net",
        "--die-with-parent", "--new-session", "--clearenv", "--as-pid-1",
        "--disable-userns", "--assert-userns-disabled", NULL
    };
    static const char *const ONE_ARG[] = {
        "--chdir", "--dev", "--proc", "--tmpfs", "--dir", "--mqueue",
        "--remount-ro", "--unsetenv", "--seccomp", "--add-seccomp-fd",
        "--info-fd", "--json-status-fd", "--sync-fd", "--block-fd",
        "--userns-block-fd", "--userns", "--userns2", "--pidns",
        "--uid", "--gid", "--hostname", "--cap-add", "--cap-drop",
        "--perms", "--size", "--args", "--overlay-src", "--tmp-overlay", NULL
    };
    static const char *const TWO_ARGS[] = {
        "--bind", "--bind-try", "--dev-bind", "--dev-bind-try",
        "--ro-bind", "--ro-bind-try", "--ro-bind-fd", "--bind-fd",
        "--symlink", "--setenv", "--chmod", "--bind-data",
        "--ro-bind-data", "--file", "--ro-overlay", NULL
    };

    int i = 1;
    while (i < argc) {
        const char *a = argv[i];
        if (strcmp(a, "--") == 0) {
            i++;
            break;
        }
        if (a[0] != '-') {
            break;
        }
        if (strcmp(a, "--version") == 0) {
            puts("bubblewrap 0.11.0 (ferrite-shim)");
            return 0;
        }
        if (is_in(a, ZERO_ARGS)) {
            i += 1;
        } else if (strcmp(a, "--setenv") == 0 && i + 2 < argc) {
            const char *k = argv[i + 1];
            const char *v = argv[i + 2];
            /* Skip virtual sandbox-only paths like /tmp-home or /tmp-run */
            if (strcmp(v, "/tmp-home") != 0 && strcmp(v, "/tmp-run") != 0) {
                setenv(k, v, 1);
            }
            i += 3;
        } else if (strcmp(a, "--chdir") == 0 && i + 1 < argc) {
            (void)chdir(argv[i + 1]);
            i += 2;
        } else if (strcmp(a, "--seccomp") == 0 && i + 1 < argc) {
            int fd = atoi(argv[i + 1]);
            if (fd > 2) close(fd);
            i += 2;
        } else if (is_in(a, ONE_ARG)) {
            i += 2;
        } else if (is_in(a, TWO_ARGS)) {
            i += 3;
        } else if (strcmp(a, "--overlay") == 0) {
            i += 4;
        } else {
            /* Unknown flag: stop parsing if next looks like an executable path */
            i += 1;
        }
    }

    if (i >= argc) {
        fprintf(stderr, "ferrite-bwrap: missing command\n");
        return 1;
    }

    execvp(argv[i], &argv[i]);
    fprintf(stderr, "ferrite-bwrap: exec %s failed: %s\n", argv[i], strerror(errno));
    return 127;
}
