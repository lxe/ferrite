// Extended kernel microbenchmark & scaling suite (Ferrite vs tuned Linux).
// Targets syscalls and O(N) scaling regimes not covered by bench.c.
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
#include <linux/futex.h>

static double now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)t.tv_sec * 1e9 + (double)t.tv_nsec;
}

#define BENCH(name, iters, body) do { \
    long _w = (iters) / 10; if (_w < 10) _w = 10; \
    for (long _i = 0; _i < _w; _i++) { body; } \
    double _best = 1e30; \
    for (int _r = 0; _r < 5; _r++) { \
        double _t = now_ns(); \
        for (long _i = 0; _i < (iters); _i++) { body; } \
        double _d = (now_ns() - _t) / (double)(iters); \
        if (_d < _best) _best = _d; \
    } \
    printf("%-24s %10.1f ns\n", name, _best); \
    fflush(stdout); \
} while (0)

// --- futex ping-pong worker ---
struct fpp {
    volatile uint32_t turn;
    long iters;
};
static void *fpp_worker(void *arg) {
    struct fpp *f = (struct fpp *)arg;
    for (long i = 0; i < f->iters; i++) {
        while (__atomic_load_n(&f->turn, __ATOMIC_ACQUIRE) == 0) {
            syscall(SYS_futex, &f->turn, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 0, NULL, NULL, 0);
        }
        __atomic_store_n(&f->turn, 0, __ATOMIC_RELEASE);
        syscall(SYS_futex, &f->turn, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, NULL, NULL, 0);
    }
    return NULL;
}

static void *noop_thread(void *arg) { (void)arg; return NULL; }

int main(void) {
    // Prepare tmpfs file (64 KiB)
    int tf = open("/tmp/ext.dat", O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (tf < 0) { perror("open ext.dat"); return 1; }
    static char buf64k[65536];
    memset(buf64k, 0x5a, sizeof(buf64k));
    if (write(tf, buf64k, sizeof(buf64k)) != sizeof(buf64k)) { perror("write ext.dat"); return 1; }

    struct stat st;
    BENCH("fstat", 500000, fstat(tf, &st));
    BENCH("lseek", 500000, lseek(tf, 0, SEEK_SET));
    BENCH("dup+close", 200000, { int d = dup(tf); close(d); });
    BENCH("fcntl F_GETFL", 500000, fcntl(tf, F_GETFL));

    sigset_t ss; sigemptyset(&ss);
    BENCH("sigprocmask", 500000, sigprocmask(SIG_BLOCK, &ss, NULL));

    BENCH("pwrite 4K tmpfs", 200000, pwrite(tf, buf64k, 4096, 4096));
    BENCH("pread 64K tmpfs", 50000, pread(tf, buf64k, 65536, 0));
    BENCH("pwrite 64K tmpfs", 50000, pwrite(tf, buf64k, 65536, 0));

    // Pipe 64K single-process copy throughput (latency per 64K xfer)
    {
        int p[2]; pipe(p);
        fcntl(p[1], F_SETPIPE_SZ, 65536);
        BENCH("pipe 64K xfer", 20000, {
            ssize_t w = write(p[1], buf64k, 65536);
            ssize_t r = read(p[0], buf64k, 65536);
            (void)w; (void)r;
        });
        close(p[0]); close(p[1]);
    }

    // eventfd write + read
    {
        int efd = eventfd(0, EFD_NONBLOCK);
        uint64_t v = 1;
        BENCH("eventfd wr+rd", 200000, {
            write(efd, &v, 8);
            read(efd, &v, 8);
        });
        close(efd);
    }

    // epoll_wait scaling: 1, 100, 500 watched fds (1 ready)
    {
        int nfds[3] = {1, 100, 500};
        const char *names[3] = {"epoll_wait (1 fd)", "epoll_wait (100 fds)", "epoll_wait (500 fds)"};
        int iters[3] = {200000, 20000, 5000};
        for (int c = 0; c < 3; c++) {
            int n = nfds[c];
            int ep = epoll_create1(0);
            int *pfds = calloc((size_t)n * 2, sizeof(int));
            for (int i = 0; i < n; i++) {
                if (pipe(&pfds[i * 2]) != 0) break;
                struct epoll_event ev = { .events = EPOLLIN, .data.fd = pfds[i * 2] };
                epoll_ctl(ep, EPOLL_CTL_ADD, pfds[i * 2], &ev);
            }
            char b = 1;
            write(pfds[1], &b, 1); // 1 ready fd
            struct epoll_event out[8];
            BENCH(names[c], iters[c], epoll_wait(ep, out, 8, 0));
            for (int i = 0; i < n; i++) {
                if (pfds[i * 2] > 0) close(pfds[i * 2]);
                if (pfds[i * 2 + 1] > 0) close(pfds[i * 2 + 1]);
            }
            free(pfds);
            close(ep);
        }
    }

    // poll scaling: 1 and 100 fds (1 ready)
    {
        int nfds[2] = {1, 100};
        const char *names[2] = {"poll (1 fd)", "poll (100 fds)"};
        int iters[2] = {200000, 20000};
        for (int c = 0; c < 2; c++) {
            int n = nfds[c];
            int *pfds = calloc((size_t)n * 2, sizeof(int));
            struct pollfd *fds = calloc((size_t)n, sizeof(struct pollfd));
            for (int i = 0; i < n; i++) {
                pipe(&pfds[i * 2]);
                fds[i].fd = pfds[i * 2];
                fds[i].events = POLLIN;
            }
            char b = 1;
            write(pfds[1], &b, 1);
            BENCH(names[c], iters[c], poll(fds, (nfds_t)n, 0));
            for (int i = 0; i < n; i++) { close(pfds[i * 2]); close(pfds[i * 2 + 1]); }
            free(fds); free(pfds);
        }
    }

    // futex wake (0 waiters)
    {
        uint32_t u = 0;
        BENCH("futex wake (0)", 500000,
              syscall(SYS_futex, &u, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, NULL, NULL, 0));
    }

    // futex ping-pong between 2 threads (2 sleeps + 2 wakes + 2 switches)
    {
        long N = 20000;
        double best = 1e30;
        for (int r = 0; r < 5; r++) {
            struct fpp f = { .turn = 0, .iters = N };
            pthread_t th;
            pthread_create(&th, NULL, fpp_worker, &f);
            double t0 = now_ns();
            for (long i = 0; i < N; i++) {
                __atomic_store_n(&f.turn, 1, __ATOMIC_RELEASE);
                syscall(SYS_futex, &f.turn, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, NULL, NULL, 0);
                while (__atomic_load_n(&f.turn, __ATOMIC_ACQUIRE) == 1) {
                    syscall(SYS_futex, &f.turn, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 1, NULL, NULL, 0);
                }
            }
            double d = (now_ns() - t0) / (double)N;
            pthread_join(th, NULL);
            if (d < best) best = d;
        }
        printf("%-24s %10.1f ns\n", "futex ping-pong", best);
        fflush(stdout);
    }

    // AF_UNIX socketpair roundtrip (1B and 4K)
    {
        int sv[2];
        socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
        pid_t p = fork();
        if (p == 0) {
            close(sv[0]);
            char b[4096];
            ssize_t n;
            while ((n = read(sv[1], b, sizeof(b))) > 0) write(sv[1], b, (size_t)n);
            _exit(0);
        }
        close(sv[1]);
        char c = 'x';
        BENCH("unix sock 1B rt", 50000, { write(sv[0], &c, 1); read(sv[0], &c, 1); });
        BENCH("unix sock 4K rt", 30000, { write(sv[0], buf64k, 4096); read(sv[0], buf64k, 4096); });
        close(sv[0]);
        waitpid(p, NULL, 0);
    }

    // mprotect 4K and 256K
    {
        char *p = mmap(NULL, 262144, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        memset(p, 1, 262144);
        BENCH("mprotect 4K", 100000, {
            mprotect(p, 4096, PROT_READ);
            mprotect(p, 4096, PROT_READ | PROT_WRITE);
        });
        BENCH("mprotect 256K", 20000, {
            mprotect(p, 262144, PROT_READ);
            mprotect(p, 262144, PROT_READ | PROT_WRITE);
        });
        munmap(p, 262144);
    }

    // brk grow + shrink
    {
        void *base = sbrk(0);
        BENCH("brk grow+shrink", 100000, {
            brk((char *)base + 65536);
            brk(base);
        });
    }

    // mmap+munmap with 500 existing VMAs
    {
        void *vmas[500];
        for (int i = 0; i < 500; i++) {
            vmas[i] = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            // punch 4K hole so adjacent VMAs don't merge on Linux
            munmap((char *)vmas[i] + 4096, 4096);
        }
        BENCH("mmap+munmap (500 VMAs)", 20000, {
            void *m = mmap(NULL, 65536, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            munmap(m, 65536);
        });
        for (int i = 0; i < 500; i++) munmap(vmas[i], 4096);
    }

    // open+close with 256 open fds (FdTable::alloc scaling)
    {
        int held[256];
        for (int i = 0; i < 256; i++) held[i] = dup(tf);
        BENCH("open+close (256 fds)", 50000, close(open("/tmp/ext.dat", O_RDONLY)));
        for (int i = 0; i < 256; i++) close(held[i]);
    }

    // COW page fault (4K) after fork
    {
        size_t np = 1024;
        char *m = mmap(NULL, np * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        // touch via mprotect/4K or just write 1 byte per page (4 MiB -> THP on both? Use 1 MiB = 256 pages < 2 MiB to test 4K COW!)
        munmap(m, np * 4096);
        np = 256;
        m = mmap(NULL, np * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        for (size_t i = 0; i < np; i++) m[i * 4096] = 1;
        double best = 1e30;
        for (int r = 0; r < 5; r++) {
            int syncp[2]; pipe(syncp);
            pid_t p = fork();
            if (p == 0) {
                close(syncp[0]);
                double t0 = now_ns();
                for (size_t i = 0; i < np; i++) m[i * 4096] = 2;
                double d = (now_ns() - t0) / (double)np;
                write(syncp[1], &d, sizeof(d));
                _exit(0);
            }
            close(syncp[1]);
            double d = 0;
            read(syncp[0], &d, sizeof(d));
            close(syncp[0]);
            waitpid(p, NULL, 0);
            if (d > 0 && d < best) best = d;
        }
        printf("%-24s %10.1f ns\n", "COW fault (4K)", best);
        fflush(stdout);
        munmap(m, np * 4096);
    }

    // getdents64 (100 entries)
    {
        mkdir("/tmp/d100", 0755);
        char path[64];
        for (int i = 0; i < 100; i++) {
            snprintf(path, sizeof(path), "/tmp/d100/f_%03d", i);
            int fd = open(path, O_CREAT | O_WRONLY, 0644);
            close(fd);
        }
        int dfd = open("/tmp/d100", O_RDONLY | O_DIRECTORY);
        static char dbuf[8192];
        BENCH("getdents64 (100 ents)", 2000, {
            lseek(dfd, 0, SEEK_SET);
            while (syscall(SYS_getdents64, dfd, dbuf, sizeof(dbuf)) > 0) {}
        });
        close(dfd);
    }

    // deep path stat (8 nested dirs)
    {
        mkdir("/tmp/a", 0755);
        mkdir("/tmp/a/b", 0755);
        mkdir("/tmp/a/b/c", 0755);
        mkdir("/tmp/a/b/c/d", 0755);
        mkdir("/tmp/a/b/c/d/e", 0755);
        mkdir("/tmp/a/b/c/d/e/f", 0755);
        mkdir("/tmp/a/b/c/d/e/f/g", 0755);
        mkdir("/tmp/a/b/c/d/e/f/g/h", 0755);
        int fd = open("/tmp/a/b/c/d/e/f/g/h/leaf", O_CREAT | O_WRONLY, 0644);
        close(fd);
        BENCH("deep stat (8 dirs)", 100000, stat("/tmp/a/b/c/d/e/f/g/h/leaf", &st));
    }

    // create + unlink in tmpfs
    BENCH("create+unlink tmpfs", 20000, {
        int fd = open("/tmp/cu_tmp", O_CREAT | O_WRONLY | O_TRUNC, 0644);
        close(fd);
        unlink("/tmp/cu_tmp");
    });

    // thread create + join
    BENCH("thread create+join", 1000, {
        pthread_t th;
        pthread_create(&th, NULL, noop_thread, NULL);
        pthread_join(th, NULL);
    });

    close(tf);
    return 0;
}
