#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <linux/futex.h>

static inline uint64_t ns_now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static int ncpus = 1;
static pthread_barrier_t bar;

/* 1. Parallel CPU-bound compute (verifies linear Nx core scaling) */
static void *w_compute(void *arg) {
    (void)arg;
    pthread_barrier_wait(&bar);
    uint64_t x = 0x123456789abcdef0ULL;
    for (uint64_t i = 0; i < 40000000ULL; i++) {
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
    }
    return (void *)(uintptr_t)(x & 1);
}

/* 2. Parallel pread 4K tmpfs (each thread reads its own 4K tmpfs file) */
static int pread_fds[32];
static void *w_pread(void *arg) {
    int id = (int)(intptr_t)arg;
    char buf[4096];
    pthread_barrier_wait(&bar);
    for (int i = 0; i < 100000; i++) {
        if (pread(pread_fds[id], buf, 4096, 0) != 4096) _exit(1);
    }
    return NULL;
}

/* 3. Parallel stat /tmp/bench_fN */
static char stat_paths[32][64];
static void *w_stat(void *arg) {
    int id = (int)(intptr_t)arg;
    struct stat st;
    pthread_barrier_wait(&bar);
    for (int i = 0; i < 100000; i++) {
        if (stat(stat_paths[id], &st) != 0) _exit(2);
    }
    return NULL;
}

/* 4. Parallel page faults (each thread faults 32 MiB anon private) */
static void *w_fault(void *arg) {
    (void)arg;
    size_t sz = 32ULL << 20;
    char *p = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) _exit(3);
    pthread_barrier_wait(&bar);
    for (size_t off = 0; off < sz; off += 4096) p[off] = 1;
    munmap(p, sz);
    return NULL;
}

/* 5. Parallel pipe ping-pong pairs (N/2 pairs = hackbench style) */
struct pair_arg { int rfd; int wfd; int is_ping; int iters; };
static void *w_pipe_pair(void *arg) {
    struct pair_arg *a = arg;
    char c = 1;
    pthread_barrier_wait(&bar);
    if (a->is_ping) {
        for (int i = 0; i < a->iters; i++) {
            if (write(a->wfd, &c, 1) != 1) _exit(4);
            if (read(a->rfd, &c, 1) != 1) _exit(5);
        }
    } else {
        for (int i = 0; i < a->iters; i++) {
            if (read(a->rfd, &c, 1) != 1) _exit(6);
            if (write(a->wfd, &c, 1) != 1) _exit(7);
        }
    }
    return NULL;
}

/* 6. Parallel futex ping-pong pairs */
struct fut_pair { _Alignas(64) atomic_uint turn; };
struct fut_arg { struct fut_pair *fp; int side; int iters; };
static void *w_futex_pair(void *arg) {
    struct fut_arg *a = arg;
    pthread_barrier_wait(&bar);
    for (int i = 0; i < a->iters; i++) {
        unsigned want = (unsigned)a->side;
        unsigned next = want ^ 1;
        while (atomic_load_explicit(&a->fp->turn, memory_order_acquire) != want) {
            syscall(SYS_futex, &a->fp->turn, FUTEX_WAIT_PRIVATE, next, NULL, NULL, 0);
        }
        atomic_store_explicit(&a->fp->turn, next, memory_order_release);
        syscall(SYS_futex, &a->fp->turn, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
    }
    return NULL;
}

/* 7. Parallel fork+exit+wait (N worker processes each doing 400 forks) */
static void bench_fork_parallel(int n) {
    uint64_t t0 = ns_now();
    pid_t pids[32];
    int per = 400;
    for (int i = 0; i < n; i++) {
        pid_t p = fork();
        if (p == 0) {
            for (int j = 0; j < per; j++) {
                pid_t c = fork();
                if (c == 0) _exit(0);
                int st;
                waitpid(c, &st, 0);
            }
            _exit(0);
        }
        pids[i] = p;
    }
    for (int i = 0; i < n; i++) {
        int st;
        waitpid(pids[i], &st, 0);
    }
    uint64_t dt = ns_now() - t0;
    double kops = ((double)(n * per) * 1e6) / (double)dt;
    printf("%-28s %8.1f kops/s  (%6.1f ms)\n", "parallel fork+exit+wait", kops, dt / 1e6);
}

static void run_threads(const char *name, int n, void *(*fn)(void *), double total_ops) {
    pthread_t th[32];
    pthread_barrier_init(&bar, NULL, (unsigned)(n + 1));
    for (int i = 0; i < n; i++) pthread_create(&th[i], NULL, fn, (void *)(intptr_t)i);
    pthread_barrier_wait(&bar);
    uint64_t t0 = ns_now();
    for (int i = 0; i < n; i++) pthread_join(th[i], NULL);
    uint64_t dt = ns_now() - t0;
    pthread_barrier_destroy(&bar);
    double mops = (total_ops * 1e3) / (double)dt; /* ops / us = Mops/s */
    printf("%-28s %8.2f Mops/s  (%6.1f ms)\n", name, mops, dt / 1e6);
}

int main(void) {
    cpu_set_t cs;
    CPU_ZERO(&cs);
    sched_getaffinity(0, sizeof(cs), &cs);
    ncpus = CPU_COUNT(&cs);
    if (ncpus < 1) ncpus = 1;
    if (ncpus > 16) ncpus = 16;

    char z[4096];
    memset(z, 0x42, sizeof(z));
    for (int i = 0; i < ncpus; i++) {
        snprintf(stat_paths[i], sizeof(stat_paths[i]), "/tmp/bench_f%d", i);
        pread_fds[i] = open(stat_paths[i], O_CREAT | O_RDWR | O_TRUNC, 0644);
        write(pread_fds[i], z, sizeof(z));
    }

    printf("NCPUS=%d\n", ncpus);
    run_threads("parallel compute", ncpus, w_compute, (double)ncpus * 40000000.0);
    run_threads("parallel pread 4K tmpfs", ncpus, w_pread, (double)ncpus * 100000.0);
    run_threads("parallel stat tmpfs", ncpus, w_stat, (double)ncpus * 100000.0);
    run_threads("parallel page fault (anon)", ncpus, w_fault, (double)ncpus * (32.0 * 1024.0 / 4.0));

    /* Pipe ping-pong pairs */
    {
        int pairs = ncpus >= 2 ? ncpus / 2 : 1;
        int iters = 15000;
        pthread_t th[32];
        struct pair_arg args[32];
        int p1[16][2], p2[16][2];
        pthread_barrier_init(&bar, NULL, (unsigned)(pairs * 2 + 1));
        for (int i = 0; i < pairs; i++) {
            if (pipe(p1[i]) < 0 || pipe(p2[i]) < 0) _exit(8);
            args[2 * i] = (struct pair_arg){ p2[i][0], p1[i][1], 1, iters };
            args[2 * i + 1] = (struct pair_arg){ p1[i][0], p2[i][1], 0, iters };
            pthread_create(&th[2 * i], NULL, w_pipe_pair, &args[2 * i]);
            pthread_create(&th[2 * i + 1], NULL, w_pipe_pair, &args[2 * i + 1]);
        }
        pthread_barrier_wait(&bar);
        uint64_t t0 = ns_now();
        for (int i = 0; i < pairs * 2; i++) pthread_join(th[i], NULL);
        uint64_t dt = ns_now() - t0;
        pthread_barrier_destroy(&bar);
        for (int i = 0; i < pairs; i++) { close(p1[i][0]); close(p1[i][1]); close(p2[i][0]); close(p2[i][1]); }
        double kops = ((double)(pairs * iters) * 1e6) / (double)dt;
        printf("%-28s %8.1f kops/s  (%6.1f ms)\n", "parallel pipe roundtrip", kops, dt / 1e6);
    }

    /* Futex ping-pong pairs */
    {
        int pairs = ncpus >= 2 ? ncpus / 2 : 1;
        int iters = 15000;
        pthread_t th[32];
        struct fut_pair fps[16];
        struct fut_arg args[32];
        pthread_barrier_init(&bar, NULL, (unsigned)(pairs * 2 + 1));
        for (int i = 0; i < pairs; i++) {
            atomic_init(&fps[i].turn, 0);
            args[2 * i] = (struct fut_arg){ &fps[i], 0, iters };
            args[2 * i + 1] = (struct fut_arg){ &fps[i], 1, iters };
            pthread_create(&th[2 * i], NULL, w_futex_pair, &args[2 * i]);
            pthread_create(&th[2 * i + 1], NULL, w_futex_pair, &args[2 * i + 1]);
        }
        pthread_barrier_wait(&bar);
        uint64_t t0 = ns_now();
        for (int i = 0; i < pairs * 2; i++) pthread_join(th[i], NULL);
        uint64_t dt = ns_now() - t0;
        pthread_barrier_destroy(&bar);
        double kops = ((double)(pairs * iters) * 1e6) / (double)dt;
        printf("%-28s %8.1f kops/s  (%6.1f ms)\n", "parallel futex roundtrip", kops, dt / 1e6);
    }

    bench_fork_parallel(ncpus);
    return 0;
}
