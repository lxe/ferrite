// Microbenchmarks, lmbench-style. Prints "name ns/op".
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <sys/syscall.h>
#include <signal.h>

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e9 + t.tv_nsec; }
#define BENCH(name, iters, body) do { \
    for (long _i = 0; _i < (iters) / 10; _i++) { body; } \
    double _best = 1e30; \
    for (int _r = 0; _r < 5; _r++) { double _t = now(); for (long _i = 0; _i < (iters); _i++) { body; } double _d = (now() - _t) / (iters); if (_d < _best) _best = _d; } \
    printf("%-22s %10.1f ns\n", name, _best); fflush(stdout); } while (0)

static void handler(int s) { (void)s; }

int main(void) {
    BENCH("null syscall", 1000000, syscall(SYS_getppid));
    BENCH("clock_gettime", 1000000, { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); });
    int fd = open("/dev/null", O_WRONLY); char c = 0;
    if (fd < 0) { perror("/dev/null"); return 1; }
    BENCH("write /dev/null", 1000000, write(fd, &c, 1));
    int zfd = open("/dev/zero", O_RDONLY);
    if (zfd < 0) { perror("/dev/zero"); return 1; }
    BENCH("read /dev/zero", 1000000, read(zfd, &c, 1));
    int tf = open("/tmp/bench.dat", O_CREAT | O_RDWR | O_TRUNC, 0644); char page[4096] = {1};
    for (int i = 0; i < 256; i++) write(tf, page, 4096);
    BENCH("pread 4K tmpfs", 200000, pread(tf, page, 4096, 4096 * 7));
    struct stat st;
    BENCH("stat", 200000, stat("/tmp/bench.dat", &st));
    BENCH("open+close", 200000, close(open("/tmp/bench.dat", O_RDONLY)));
    struct sigaction sa = {0}; sa.sa_handler = handler; sigaction(SIGUSR1, &sa, 0);
    BENCH("signal deliver", 100000, kill(getpid(), SIGUSR1));
    // pipe round trip between two processes (2 context switches)
    int a[2], b[2]; pipe(a); pipe(b);
    pid_t p = fork();
    if (p == 0) { char x; close(a[1]); close(b[0]); while (read(a[0], &x, 1) == 1) write(b[1], &x, 1); _exit(0); }
    BENCH("pipe roundtrip", 100000, { write(a[1], &c, 1); read(b[0], &c, 1); });
    close(a[1]); waitpid(p, 0, 0);
    // page faults: touch fresh anonymous pages
    {
        size_t n = 16384; double best = 1e30;
        for (int r = 0; r < 5; r++) {
            char *m = mmap(0, n * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            double t = now(); for (size_t i = 0; i < n; i++) m[i * 4096] = 1; double d = (now() - t) / n;
            if (d < best) best = d; munmap(m, n * 4096);
        }
        printf("%-22s %10.1f ns\n", "page fault (anon)", best);
    }
    BENCH("mmap+munmap 64K", 50000, { void *m = mmap(0, 65536, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0); munmap(m, 65536); });
    BENCH("fork+exit+wait", 2000, { pid_t q = fork(); if (q == 0) _exit(0); waitpid(q, 0, 0); });
    BENCH("fork+exec+wait", 1000, { pid_t q = fork(); if (q == 0) { execl("/tests/true", "true", (char*)0); _exit(1); } waitpid(q, 0, 0); });
    return 0;
}
