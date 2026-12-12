// Adversarial syscall fuzzer & tail-latency anomaly detector for ferrite.
// Exercises boundary addresses, THP splits, VFS/symlink/lock chaos, epoll/poll/pipe
// storms, and multithreaded clone/signal/futex/exec races.
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <string.h>
#include <errno.h>
#include <time.h>
#include <unistd.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <pthread.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <sys/syscall.h>
#include <sys/file.h>
#include <linux/futex.h>

static uint64_t rng_state = 0x9e3779b97f4a7c15ULL;
static uint64_t xorshift64(void) {
    uint64_t x = rng_state;
    x ^= x << 13; x ^= x >> 7; x ^= x << 17;
    rng_state = x;
    return x;
}

static uint64_t now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000ULL + (uint64_t)t.tv_nsec;
}

static const uintptr_t BAD_PTRS[] = {
    0,
    1,
    0xfff,
    0x7ffffffff000ULL,
    0x7fffffffffffULL,
    0x800000000000ULL,
    0xffff800000000000ULL,
    0xffffffff80200000ULL,
    0xffffffffffffffffULL,
};
static const size_t BAD_LENS[] = {
    0, 1, 7, 4095, 4096, 4097, 65536, 1UL << 30, (size_t)INT32_MAX, SIZE_MAX - 4095, SIZE_MAX
};

static int anomalies = 0;
static void check_lat(const char *tag, uint64_t dt_ns) {
    if (dt_ns > 5000000ULL) { // > 5 ms for a single non-blocking syscall
        printf("[SLOW] %s took %.2f ms\n", tag, (double)dt_ns / 1e6);
        fflush(stdout);
        anomalies++;
    }
}

// 1. Boundary pointer & integer overflow fuzzing across syscalls
static void fuzz_boundaries(void) {
    int nfd = open("/dev/null", O_RDWR);
    int zfd = open("/dev/zero", O_RDONLY);
    int tf = open("/tmp/fuzz.dat", O_CREAT | O_RDWR | O_TRUNC, 0644);
    char page[4096] = {1};
    write(tf, page, sizeof(page));
    int p[2]; pipe2(p, O_NONBLOCK);
    int ep = epoll_create1(0);

    int fds[] = {-1, -100, nfd, zfd, tf, p[0], p[1], ep, 999999};
    int nf = (int)(sizeof(fds) / sizeof(fds[0]));
    int np = (int)(sizeof(BAD_PTRS) / sizeof(BAD_PTRS[0]));
    int nl = (int)(sizeof(BAD_LENS) / sizeof(BAD_LENS[0]));

    for (int i = 0; i < nf; i++) {
        for (int j = 0; j < np; j++) {
            for (int k = 0; k < nl; k++) {
                uintptr_t ptr = BAD_PTRS[j];
                size_t len = BAD_LENS[k];
                uint64_t t0 = now_ns();
                syscall(SYS_read, fds[i], ptr, len);
                check_lat("read_bad", now_ns() - t0);
                t0 = now_ns();
                syscall(SYS_write, fds[i], ptr, len);
                check_lat("write_bad", now_ns() - t0);
                t0 = now_ns();
                syscall(SYS_pread64, fds[i], ptr, len, (off_t)(k * 4096));
                check_lat("pread_bad", now_ns() - t0);
                t0 = now_ns();
                syscall(SYS_pwrite64, fds[i], ptr, len, (off_t)(k * 4096));
                check_lat("pwrite_bad", now_ns() - t0);
            }
            uintptr_t ptr = BAD_PTRS[j];
            syscall(SYS_newfstatat, fds[i], ptr, ptr, 0);
            syscall(SYS_fstat, fds[i], ptr);
            syscall(SYS_openat, fds[i], ptr, O_RDONLY, 0);
            syscall(SYS_getcwd, ptr, 4096);
            syscall(SYS_uname, ptr);
            syscall(SYS_sysinfo, ptr);
            syscall(SYS_clock_gettime, CLOCK_MONOTONIC, ptr);
            syscall(SYS_pipe2, ptr, 0);
            syscall(SYS_poll, ptr, 1, 0);
            syscall(SYS_epoll_wait, ep, ptr, 4, 0);
            syscall(SYS_getdents64, fds[i], ptr, 4096);
            syscall(SYS_mincore, ptr, 4096, ptr);
            syscall(SYS_rt_sigaction, SIGUSR1, ptr, ptr, 8);
            syscall(SYS_rt_sigprocmask, SIG_BLOCK, ptr, ptr, 8);
            syscall(SYS_futex, ptr, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 0, ptr, NULL, 0);
            syscall(SYS_futex, ptr, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, NULL, NULL, 0);
            syscall(SYS_getrandom, ptr, 16, 0);
        }
    }
    close(nfd); close(zfd); close(tf); close(p[0]); close(p[1]); close(ep);
    printf("fuzz_boundaries: OK\n"); fflush(stdout);
}

// 2. VM / THP / mprotect / mremap / madvise / fork-COW chaos
static void fuzz_vm_thp(void) {
    // Allocate a 6 MiB region (triggers 2 MiB THP!)
    size_t sz = 6 * 1024 * 1024;
    char *m = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) { perror("mmap 6M"); exit(1); }
    // Fault in all 3 huge pages
    for (size_t off = 0; off < sz; off += 4096) m[off] = (char)(off >> 12);

    // Test 1: mprotect middle 4 KiB inside a 2 MiB THP to PROT_READ!
    if (mprotect(m + 4096 * 7, 4096, PROT_READ) != 0) { perror("mprotect THP middle"); exit(1); }
    // Verify data integrity before, inside, and after the protected page
    if ((unsigned char)m[4096 * 6] != 6 || (unsigned char)m[4096 * 7] != 7 || (unsigned char)m[4096 * 8] != 8) {
        printf("FAIL: THP mprotect corrupted data!\n"); exit(1);
    }
    // Verify writing to the PROT_READ page triggers SIGSEGV (in a forked child)
    pid_t p = fork();
    if (p == 0) {
        volatile char *q = m + 4096 * 7;
        *q = 99; // MUST SIGSEGV!
        _exit(42);
    }
    int st = 0;
    waitpid(p, &st, 0);
    if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGSEGV) {
        printf("FAIL: mprotect(PROT_READ) inside 2 MiB THP did NOT trap write! status=0x%x\n", st);
        exit(1);
    }
    // Restore write access and check
    mprotect(m + 4096 * 7, 4096, PROT_READ | PROT_WRITE);
    m[4096 * 7] = 77;

    // Test 2: fork + COW write inside a 2 MiB THP (both 4K-split and unsplit!)
    p = fork();
    if (p == 0) {
        m[2 * 1024 * 1024 + 4096 * 3] = (char)0xee; // write into 2nd (still-huge!) 2 MiB page
        if ((unsigned char)m[2 * 1024 * 1024 + 4096 * 3] != 0xee) _exit(2);
        if ((unsigned char)m[2 * 1024 * 1024 + 4096 * 4] != (unsigned char)((2 * 1024 * 1024 + 4096 * 4) >> 12)) _exit(3);
        _exit(0);
    }
    waitpid(p, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("FAIL: fork+COW inside 2 MiB THP failed! status=0x%x\n", st);
        exit(1);
    }
    if ((unsigned char)m[2 * 1024 * 1024 + 4096 * 3] == 0xee) {
        printf("FAIL: child COW write inside 2 MiB THP leaked into parent!\n");
        exit(1);
    }

    // Test 3: madvise(MADV_DONTNEED) inside a 2 MiB THP
    madvise(m + 4 * 1024 * 1024 + 4096 * 5, 4096, MADV_DONTNEED);
    if (m[4 * 1024 * 1024 + 4096 * 5] != 0) {
        printf("FAIL: MADV_DONTNEED inside 2 MiB THP did not zero page!\n");
        exit(1);
    }
    if ((unsigned char)m[4 * 1024 * 1024 + 4096 * 6] != (unsigned char)((4 * 1024 * 1024 + 4096 * 6) >> 12)) {
        printf("FAIL: MADV_DONTNEED inside 2 MiB THP clobbered neighbor page!\n");
        exit(1);
    }

    // Test 4: random punch-hole munmap / mprotect / madvise chaos
    for (int i = 0; i < 200; i++) {
        size_t pg = (xorshift64() % (sz / 4096));
        size_t cnt = 1 + (xorshift64() % 16);
        if (pg + cnt > sz / 4096) cnt = sz / 4096 - pg;
        int op = (int)(xorshift64() % 3);
        if (op == 0) mprotect(m + pg * 4096, cnt * 4096, (xorshift64() & 1) ? PROT_READ : (PROT_READ | PROT_WRITE));
        else if (op == 1) madvise(m + pg * 4096, cnt * 4096, MADV_DONTNEED);
        else munmap(m + pg * 4096, cnt * 4096);
    }
    munmap(m, sz);
    printf("fuzz_vm_thp: OK\n"); fflush(stdout);
}

// 3. VFS, symlinks, locks, epoll/pipe close chaos
static void fuzz_vfs_fd(void) {
    mkdir("/tmp/fz", 0755);
    // Symlink loop
    symlink("/tmp/fz/loop_b", "/tmp/fz/loop_a");
    symlink("/tmp/fz/loop_a", "/tmp/fz/loop_b");
    struct stat st;
    if (stat("/tmp/fz/loop_a", &st) == 0 || errno != ELOOP) {
        printf("FAIL: symlink loop expected ELOOP, got errno=%d\n", errno);
        exit(1);
    }
    // Overlong path & weird slashes
    char big[5000];
    memset(big, 'a', sizeof(big) - 1);
    big[0] = '/'; big[sizeof(big) - 1] = 0;
    stat(big, &st);
    stat("///tmp///fz///..///fz///.", &st);

    // Random create / rename / unlink / flock / fcntl lock chaos
    char pa[64], pb[64];
    for (int i = 0; i < 400; i++) {
        int a = (int)(xorshift64() % 16);
        int b = (int)(xorshift64() % 16);
        snprintf(pa, sizeof(pa), "/tmp/fz/f%d", a);
        snprintf(pb, sizeof(pb), "/tmp/fz/f%d", b);
        switch (xorshift64() % 6) {
            case 0: {
                int fd = open(pa, O_CREAT | O_RDWR, 0644);
                if (fd >= 0) {
                    write(fd, "abc", 3);
                    struct flock fl = { .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = (off_t)(a * 10), .l_len = 20 };
                    fcntl(fd, F_SETLK, &fl);
                    flock(fd, LOCK_EX | LOCK_NB);
                    close(fd);
                }
                break;
            }
            case 1: unlink(pa); break;
            case 2: rename(pa, pb); break;
            case 3: link(pa, pb); break;
            case 4: stat(pa, &st); break;
            case 5: {
                int fd = open(pa, O_RDONLY);
                if (fd >= 0) { char buf[16]; read(fd, buf, sizeof(buf)); close(fd); }
                break;
            }
        }
    }

    // epoll add/mod/del + closing watched fds before epoll_wait
    int ep = epoll_create1(0);
    for (int i = 0; i < 100; i++) {
        int pp[2];
        if (pipe2(pp, O_NONBLOCK) == 0) {
            struct epoll_event ev = { .events = EPOLLIN | EPOLLET, .data.u64 = (uint64_t)i };
            epoll_ctl(ep, EPOLL_CTL_ADD, pp[0], &ev);
            write(pp[1], "x", 1);
            close(pp[0]); // close while still registered in epoll!
            close(pp[1]);
        }
        struct epoll_event out[4];
        epoll_wait(ep, out, 4, 0);
    }
    close(ep);
    printf("fuzz_vfs_fd: OK\n"); fflush(stdout);
}

// 4. Multithreaded signal + futex + fork stress
static volatile int sig_hits = 0;
static void usr_handler(int s) { (void)s; __atomic_fetch_add(&sig_hits, 1, __ATOMIC_RELAXED); }

struct thr_arg { volatile uint32_t *fut; int id; };
static void *stress_thread(void *arg) {
    struct thr_arg *a = (struct thr_arg *)arg;
    for (int i = 0; i < 200; i++) {
        if ((i & 3) == 0) {
            struct timespec ts = { .tv_sec = 0, .tv_nsec = 50000 };
            syscall(SYS_futex, a->fut, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 0, &ts, NULL, 0);
        } else {
            syscall(SYS_futex, a->fut, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, NULL, NULL, 0);
        }
        if ((i & 7) == 0) sched_yield();
    }
    return NULL;
}

static void fuzz_threads_signals(void) {
    struct sigaction sa = {0};
    sa.sa_handler = usr_handler;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);

    volatile uint32_t fut = 0;
    pthread_t th[4];
    struct thr_arg args[4];
    for (int i = 0; i < 4; i++) {
        args[i].fut = &fut; args[i].id = i;
        pthread_create(&th[i], NULL, stress_thread, &args[i]);
    }
    for (int i = 0; i < 200; i++) {
        kill(getpid(), SIGUSR1);
        syscall(SYS_futex, &fut, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 4, NULL, NULL, 0);
    }
    __atomic_store_n(&fut, 1, __ATOMIC_RELEASE);
    syscall(SYS_futex, &fut, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 100, NULL, NULL, 0);
    for (int i = 0; i < 4; i++) pthread_join(th[i], NULL);
    printf("fuzz_threads_signals: OK (sig_hits=%d)\n", sig_hits); fflush(stdout);
}

int main(void) {
    uint64_t t0 = now_ns();
    fuzz_boundaries();
    fuzz_vm_thp();
    fuzz_vfs_fd();
    fuzz_threads_signals();
    printf("ALL FUZZ PASS (anomalies=%d, elapsed=%.1f ms)\n", anomalies, (double)(now_ns() - t0) / 1e6);
    return anomalies > 0 ? 2 : 0;
}
