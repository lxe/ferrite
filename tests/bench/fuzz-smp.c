#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <linux/futex.h>

static int ncpus = 1;
static atomic_int g_stop = 0;

static inline uint64_t xorshift64(uint64_t *s) {
    uint64_t x = *s;
    x ^= x << 13; x ^= x >> 7; x ^= x << 17;
    return *s = x;
}

/* ---- 1. TLB Shootdown & Gather-then-Free Race ---- */
#define SLOTS 16
static void *volatile tlb_slots[SLOTS];
static _Thread_local sigjmp_buf segv_jmp;
static _Thread_local volatile int segv_armed = 0;

static void segv_handler(int sig) {
    (void)sig;
    if (segv_armed) {
        segv_armed = 0;
        siglongjmp(segv_jmp, 1);
    }
    _exit(99);
}

static void *tlb_mutator(void *arg) {
    int id = (int)(intptr_t)arg;
    uint64_t rng = 0x123456789abcdef0ULL ^ (uint64_t)(id + 1) * 0x9e3779b97f4a7c15ULL;
    for (int it = 0; it < 600; it++) {
        int s = (id + it) % SLOTS;
        size_t sz = ((xorshift64(&rng) % 8) + 1) * 4096;
        void *p = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) continue;
        memset(p, 0xA0 + (id & 0xf), sz);
        tlb_slots[s] = p;
        mprotect(p, sz, PROT_READ);
        sched_yield();
        mprotect(p, sz, PROT_NONE);
        mprotect(p, sz, PROT_READ | PROT_WRITE);
        *(volatile char *)p = (char)it;
        tlb_slots[s] = NULL;
        munmap(p, sz);
    }
    return NULL;
}

static void *tlb_prober(void *arg) {
    int id = (int)(intptr_t)arg;
    uint64_t rng = 0xfedcba9876543210ULL ^ (uint64_t)(id + 1) * 0x517cc1b727220a95ULL;
    volatile uint64_t sink = 0;
    while (!atomic_load_explicit(&g_stop, memory_order_relaxed)) {
        int s = xorshift64(&rng) % SLOTS;
        void *p = tlb_slots[s];
        if (!p) continue;
        if (sigsetjmp(segv_jmp, 1) == 0) {
            segv_armed = 1;
            sink += *(volatile unsigned char *)p;
            segv_armed = 0;
        }
    }
    (void)sink;
    return NULL;
}

static void test_tlb_shootdown(void) {
    printf("[1/6] TLB shootdown + gather-then-free race (8 threads)...\n");
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = segv_handler;
    sa.sa_flags = SA_NODEFER;
    sigaction(SIGSEGV, &sa, NULL);
    sigaction(SIGBUS, &sa, NULL);

    atomic_store(&g_stop, 0);
    pthread_t mut[4], prb[4];
    for (int i = 0; i < 4; i++) pthread_create(&prb[i], NULL, tlb_prober, (void *)(intptr_t)i);
    for (int i = 0; i < 4; i++) pthread_create(&mut[i], NULL, tlb_mutator, (void *)(intptr_t)i);
    for (int i = 0; i < 4; i++) pthread_join(mut[i], NULL);
    atomic_store(&g_stop, 1);
    for (int i = 0; i < 4; i++) pthread_join(prb[i], NULL);

    sa.sa_handler = SIG_DFL;
    sigaction(SIGSEGV, &sa, NULL);
    sigaction(SIGBUS, &sa, NULL);
    printf("  PASS\n");
}

/* ---- 2. Multi-threaded fork() + COW write race ---- */
static unsigned char *cow_buf;
#define COW_PAGES 128

static void *cow_writer(void *arg) {
    int id = (int)(intptr_t)arg;
    unsigned char v = (unsigned char)(1 + id);
    while (!atomic_load_explicit(&g_stop, memory_order_relaxed)) {
        for (int p = 0; p < COW_PAGES; p++) {
            cow_buf[p * 4096 + id] = v++;
        }
    }
    return NULL;
}

static void test_fork_cow_race(void) {
    printf("[2/6] Multi-threaded fork + COW write race...\n");
    cow_buf = mmap(NULL, COW_PAGES * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (cow_buf == MAP_FAILED) { perror("mmap"); _exit(1); }
    memset(cow_buf, 0x55, COW_PAGES * 4096);

    atomic_store(&g_stop, 0);
    pthread_t th[4];
    for (int i = 0; i < 4; i++) pthread_create(&th[i], NULL, cow_writer, (void *)(intptr_t)i);

    for (int i = 0; i < 40; i++) {
        pid_t pid = fork();
        if (pid < 0) { perror("fork"); _exit(2); }
        if (pid == 0) {
            /* Child: mutate every page to force COW faults across CPUs */
            for (int p = 0; p < COW_PAGES; p++) cow_buf[p * 4096 + 100] = (unsigned char)i;
            _exit(0);
        }
        int st = 0;
        if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            printf("FAIL: cow child status=%d\n", st);
            _exit(3);
        }
    }
    atomic_store(&g_stop, 1);
    for (int i = 0; i < 4; i++) pthread_join(th[i], NULL);
    munmap(cow_buf, COW_PAGES * 4096);
    printf("  PASS\n");
}

/* ---- 3. Cross-CPU Signal Kick (KICK_VEC) + de_thread execve ---- */
static atomic_int sig_hits = 0;
static atomic_int spinner_ready = 0;
static void usr1_handler(int s) { (void)s; atomic_fetch_add(&sig_hits, 1); }

static void *spinner_thread(void *arg) {
    int target_cpu = (int)(intptr_t)arg;
    cpu_set_t cs;
    CPU_ZERO(&cs);
    CPU_SET(target_cpu % ncpus, &cs);
    sched_setaffinity(0, sizeof(cs), &cs);
    atomic_fetch_add(&spinner_ready, 1);
    while (!atomic_load_explicit(&g_stop, memory_order_relaxed)) {
        /* pure user-mode spin: requires KICK_VEC IPI to deliver signal promptly */
        asm volatile("" ::: "memory");
    }
    return NULL;
}

static void test_signal_kick_and_dethread(void) {
    printf("[3/6] Cross-CPU signal KICK_VEC + multi-thread execve de_thread...\n");
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = usr1_handler;
    sigaction(SIGUSR1, &sa, NULL);

    /* Pin main to CPU 0, spinner to CPU (ncpus-1) */
    cpu_set_t cs;
    CPU_ZERO(&cs);
    CPU_SET(0, &cs);
    sched_setaffinity(0, sizeof(cs), &cs);

    atomic_store(&g_stop, 0);
    atomic_store(&sig_hits, 0);
    atomic_store(&spinner_ready, 0);
    pthread_t sp;
    pthread_create(&sp, NULL, spinner_thread, (void *)(intptr_t)(ncpus > 1 ? 1 : 0));
    while (atomic_load(&spinner_ready) == 0) sched_yield();

    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    for (int i = 0; i < 50; i++) {
        int before = atomic_load(&sig_hits);
        pthread_kill(sp, SIGUSR1);
        while (atomic_load(&sig_hits) == before) {
            clock_gettime(CLOCK_MONOTONIC, &t1);
            if ((t1.tv_sec - t0.tv_sec) > 3) {
                printf("FAIL: KICK_VEC timeout (hits=%d)\n", atomic_load(&sig_hits));
                _exit(4);
            }
        }
    }
    atomic_store(&g_stop, 1);
    pthread_join(sp, NULL);

    /* Restore full CPU affinity */
    CPU_ZERO(&cs);
    for (int c = 0; c < ncpus; c++) CPU_SET(c, &cs);
    sched_setaffinity(0, sizeof(cs), &cs);

    /* de_thread: spawn process with 6 spinning threads, one calls execve(/bin/true) */
    for (int round = 0; round < 15; round++) {
        pid_t pid = fork();
        if (pid == 0) {
            atomic_store(&g_stop, 0);
            pthread_t ts[6];
            for (int i = 0; i < 6; i++) pthread_create(&ts[i], NULL, spinner_thread, (void *)(intptr_t)i);
            usleep(1000);
            char *argv[] = { "/bin/true", NULL };
            char *envp[] = { NULL };
            execve("/bin/true", argv, envp);
            _exit(77);
        }
        int st = 0;
        if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            printf("FAIL: de_thread round=%d status=%d\n", round, st);
            _exit(5);
        }
    }
    printf("  PASS\n");
}

/* ---- 4. Futex + membarrier + Affinity Migration Torture ---- */
static atomic_uint fut_word = 0;
static atomic_int fut_done = 0;

static void *futex_worker(void *arg) {
    int id = (int)(intptr_t)arg;
    uint64_t rng = 0xdeadbeef00000000ULL + (uint64_t)id;
    for (int i = 0; i < 300; i++) {
        /* Migrate across CPUs */
        if ((i & 31) == 0 && ncpus > 1) {
            cpu_set_t cs;
            CPU_ZERO(&cs);
            CPU_SET((id + (i >> 5)) % ncpus, &cs);
            sched_setaffinity(0, sizeof(cs), &cs);
        }
        if ((id & 1) == 0) {
            unsigned v = atomic_load(&fut_word);
            if ((v & 1) == 0) {
                struct timespec ts = { 0, 200000 }; /* 200 us */
                syscall(SYS_futex, &fut_word, FUTEX_WAIT_PRIVATE, v, &ts, NULL, 0);
            }
            syscall(SYS_membarrier, 8 /* PRIVATE_EXPEDITED */, 0, 0);
        } else {
            atomic_fetch_add(&fut_word, 1);
            syscall(SYS_futex, &fut_word, FUTEX_WAKE_PRIVATE, (xorshift64(&rng) & 1) ? 1 : 4, NULL, NULL, 0);
        }
    }
    atomic_fetch_add(&fut_done, 1);
    return NULL;
}

static void test_futex_membarrier_affinity(void) {
    printf("[4/6] Futex + membarrier + CPU affinity migration (8 threads)...\n");
    long q = syscall(SYS_membarrier, 0, 0, 0);
    if (q <= 0) { printf("FAIL: membarrier QUERY=%ld\n", q); _exit(6); }
    syscall(SYS_membarrier, 16 /* REGISTER_PRIVATE_EXPEDITED */, 0, 0);

    atomic_store(&fut_word, 0);
    atomic_store(&fut_done, 0);
    pthread_t th[8];
    for (int i = 0; i < 8; i++) pthread_create(&th[i], NULL, futex_worker, (void *)(intptr_t)i);
    for (int i = 0; i < 8; i++) pthread_join(th[i], NULL);
    printf("  PASS (membarrier mask=0x%lx)\n", q);
}

/* ---- 5. Multi-threaded Epoll + Pipe + VFS Torture ---- */
static void *vfs_epoll_worker(void *arg) {
    int id = (int)(intptr_t)arg;
    char p1[64], p2[64], buf[128];
    int ep = epoll_create1(0);
    int pf[2];
    if (pipe(pf) < 0) _exit(7);
    struct epoll_event ev = { .events = EPOLLIN, .data.fd = pf[0] };
    epoll_ctl(ep, EPOLL_CTL_ADD, pf[0], &ev);

    for (int i = 0; i < 200; i++) {
        /* pipe + epoll */
        char msg[16];
        snprintf(msg, sizeof(msg), "t%d:%d\n", id, i);
        if (write(pf[1], msg, strlen(msg)) < 0) _exit(8);
        struct epoll_event out[2];
        int n = epoll_wait(ep, out, 2, 100);
        if (n != 1) { printf("FAIL: epoll_wait=%d\n", n); _exit(9); }
        if (read(pf[0], buf, sizeof(buf)) <= 0) _exit(10);

        /* VFS create/write/pread/stat/rename/unlink race in shared dir */
        snprintf(p1, sizeof(p1), "/tmp/smp_f_%d_%d", id, i & 7);
        snprintf(p2, sizeof(p2), "/tmp/smp_r_%d_%d", id, i & 7);
        int fd = open(p1, O_CREAT | O_RDWR | O_TRUNC, 0644);
        if (fd >= 0) {
            write(fd, msg, strlen(msg));
            pread(fd, buf, 16, 0);
            struct stat st;
            fstat(fd, &st);
            close(fd);
            rename(p1, p2);
            stat(p2, &st);
            unlink(p2);
        }
    }
    close(ep); close(pf[0]); close(pf[1]);
    return NULL;
}

static void test_vfs_epoll(void) {
    printf("[5/6] Multi-threaded epoll + pipe + tmpfs VFS race (8 threads)...\n");
    pthread_t th[8];
    for (int i = 0; i < 8; i++) pthread_create(&th[i], NULL, vfs_epoll_worker, (void *)(intptr_t)i);
    for (int i = 0; i < 8; i++) pthread_join(th[i], NULL);
    printf("  PASS\n");
}

/* ---- 6. Multi-threaded Adversarial Syscall Chaos ---- */
static void *chaos_worker(void *arg) {
    int id = (int)(intptr_t)arg;
    uint64_t rng = 0xabcdef0123456789ULL ^ ((uint64_t)(id + 1) * 0x9e3779b97f4a7c15ULL);
    int zfd = open("/dev/zero", O_RDONLY);
    int nfd = open("/dev/null", O_WRONLY);
    char small[64];
    for (int i = 0; i < 1500; i++) {
        uint64_t r = xorshift64(&rng);
        switch (r % 10) {
        case 0: syscall(SYS_pread64, zfd, (void *)0x800000000000ULL, 16, 0); break;
        case 1: syscall(SYS_pwrite64, nfd, (void *)0xdeadbeef0000ULL, 16, 0); break;
        case 2: syscall(SYS_read, zfd, small, r % 64); break;
        case 3: syscall(SYS_write, nfd, small, r % 64); break;
        case 4: {
            void *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if (p != MAP_FAILED) { *(volatile char *)p = 1; munmap(p, 4096); }
            break;
        }
        case 5: {
            struct stat st;
            stat("/proc/cpuinfo", &st);
            break;
        }
        case 6: {
            unsigned cpu = 0, node = 0;
            syscall(SYS_getcpu, &cpu, &node, NULL);
            if ((int)cpu >= ncpus) { printf("FAIL: bad getcpu=%u\n", cpu); _exit(11); }
            break;
        }
        case 7: syscall(SYS_sched_yield); break;
        case 8: {
            int fds[2];
            if (pipe2(fds, O_NONBLOCK) == 0) {
                write(fds[1], "x", 1);
                read(fds[0], small, 1);
                close(fds[0]); close(fds[1]);
            }
            break;
        }
        case 9: syscall(SYS_futex, (void *)0x1234, FUTEX_WAIT_PRIVATE, 0, NULL, NULL, 0); break;
        }
    }
    close(zfd); close(nfd);
    return NULL;
}

static void test_chaos(void) {
    printf("[6/6] Multi-threaded adversarial syscall chaos (8 threads x 1500 ops)...\n");
    pthread_t th[8];
    for (int i = 0; i < 8; i++) pthread_create(&th[i], NULL, chaos_worker, (void *)(intptr_t)i);
    for (int i = 0; i < 8; i++) pthread_join(th[i], NULL);
    printf("  PASS\n");
}

int main(void) {
    cpu_set_t cs;
    CPU_ZERO(&cs);
    sched_getaffinity(0, sizeof(cs), &cs);
    ncpus = CPU_COUNT(&cs);
    if (ncpus < 1) ncpus = 1;
    printf("=== ferrite SMP fuzzer: ncpus=%d ===\n", ncpus);

    test_tlb_shootdown();
    test_fork_cow_race();
    test_signal_kick_and_dethread();
    test_futex_membarrier_affinity();
    test_vfs_epoll();
    test_chaos();

    printf("=== ALL SMP FUZZ PASS (ncpus=%d) ===\n", ncpus);
    return 0;
}
