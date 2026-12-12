/* Threads: pthread create/join/detach, mutex, condvar, rwlock, barrier,
 * TLS, many threads, thread exit codes, signals to threads, raw futex ops,
 * exit_group from a thread, gettid distinctness. */
#include "common.h"
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <linux/futex.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <sys/mman.h>

static __thread int tls_val = 5;
static __thread char tls_buf[64];
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static long counter;
static int ready;

static void *ret_arg(void *a) { return a; }
static void *tls_worker(void *a) {
    int id = (int)(intptr_t)a;
    int start = tls_val;
    tls_val = id;
    snprintf(tls_buf, sizeof tls_buf, "t%d", id);
    usleep(1000);
    return (void *)(intptr_t)(start == 5 && tls_val == id && tls_buf[0] == 't' && atoi(tls_buf + 1) == id);
}
static void *inc_worker(void *a) {
    (void)a;
    for (int i = 0; i < 10000; i++) { pthread_mutex_lock(&mu); counter++; pthread_mutex_unlock(&mu); }
    return NULL;
}
static void *cv_waiter(void *a) {
    (void)a;
    pthread_mutex_lock(&mu);
    while (!ready) pthread_cond_wait(&cv, &mu);
    counter++;
    pthread_mutex_unlock(&mu);
    return NULL;
}
static atomic_long acount;
static void *atomic_worker(void *a) { (void)a; for (int i = 0; i < 20000; i++) atomic_fetch_add(&acount, 1); return NULL; }
static void *tid_worker(void *a) { *(long *)a = syscall(SYS_gettid); return NULL; }
static void *exit_worker(void *a) { (void)a; pthread_exit((void *)77); return NULL; }
static pthread_barrier_t bar;
static atomic_int phase_ok;
static void *bar_worker(void *a) {
    (void)a;
    for (int i = 0; i < 5; i++) {
        int r = pthread_barrier_wait(&bar);
        if (r == 0 || r == PTHREAD_BARRIER_SERIAL_THREAD) atomic_fetch_add(&phase_ok, 1);
    }
    return NULL;
}
static pthread_rwlock_t rw = PTHREAD_RWLOCK_INITIALIZER;
static atomic_int readers_in, max_readers;
static void *rd_worker(void *a) {
    (void)a;
    pthread_rwlock_rdlock(&rw);
    int n = atomic_fetch_add(&readers_in, 1) + 1;
    int m = atomic_load(&max_readers);
    while (n > m && !atomic_compare_exchange_weak(&max_readers, &m, n)) {}
    usleep(20000);
    atomic_fetch_sub(&readers_in, 1);
    pthread_rwlock_unlock(&rw);
    return NULL;
}
static sem_t sem;
static void *sem_worker(void *a) { (void)a; sem_wait(&sem); atomic_fetch_add(&acount, 1); return NULL; }
static volatile int sig_tid_ok, sig_hits;
static long target_tid;
static void usr1(int s) { (void)s; sig_hits++; sig_tid_ok = syscall(SYS_gettid) == target_tid; }
static void *sig_worker(void *a) {
    (void)a;
    target_tid = syscall(SYS_gettid);
    while (!sig_hits) usleep(1000);
    return NULL;
}
static uint32_t fword;
static void *futex_waker(void *a) {
    (void)a;
    usleep(20000);
    __atomic_store_n(&fword, 1, __ATOMIC_SEQ_CST);
    long n = syscall(SYS_futex, &fword, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
    return (void *)n;
}
static void *exiter(void *a) { (void)a; usleep(10000); exit(33); }
/* Run a FUTEX op on a word holding 0 with expected value 0 in a child, so a
 * kernel that blocks instead of failing costs 200 ms, not the whole test. */
static void risky_futex(const char *label, void *addr, int op, struct timespec *to) {
    pid_t c = fork();
    if (c == 0) {
        ualarm(200000, 0);
        errno = 0;
        long r = syscall(SYS_futex, addr, op, 0, to, NULL, 0);
        printf("%s: %ld %s\n", label, r, errname(errno));
        _exit(0);
    }
    int st;
    waitpid(c, &st, 0);
    if (WIFSIGNALED(st)) printf("%s: BLOCKED (killed by signal %d)\n", label, WTERMSIG(st));
}
static void *sleeper(void *a) { (void)a; for (;;) pause(); return NULL; }

int main(void) {
    pthread_t t[64];
    void *rv;

    /* create/join with return value */
    SYS("create", -pthread_create(&t[0], NULL, ret_arg, (void *)42));
    SYS("join", -pthread_join(t[0], &rv));
    printf("joined value %ld\n", (long)rv);
    pthread_create(&t[0], NULL, exit_worker, NULL);
    pthread_join(t[0], &rv);
    printf("pthread_exit value %ld\n", (long)rv);

    /* TLS */
    int okc = 0;
    for (int i = 0; i < 8; i++) pthread_create(&t[i], NULL, tls_worker, (void *)(intptr_t)(i + 100));
    for (int i = 0; i < 8; i++) { pthread_join(t[i], &rv); okc += (int)(intptr_t)rv; }
    printf("TLS isolated in %d/8 threads, main tls_val %d\n", okc, tls_val);

    /* tids differ, pid same */
    long tids[4];
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, tid_worker, &tids[i]);
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    int distinct = 1;
    for (int i = 0; i < 4; i++) {
        if (tids[i] == getpid()) distinct = 0;
        for (int j = 0; j < i; j++) if (tids[i] == tids[j]) distinct = 0;
    }
    printf("thread tids distinct from each other and pid %d\n", distinct);

    /* mutex contention */
    counter = 0;
    for (int i = 0; i < 8; i++) pthread_create(&t[i], NULL, inc_worker, NULL);
    for (int i = 0; i < 8; i++) pthread_join(t[i], NULL);
    printf("mutex counter %ld\n", counter);
    atomic_store(&acount, 0);
    for (int i = 0; i < 8; i++) pthread_create(&t[i], NULL, atomic_worker, NULL);
    for (int i = 0; i < 8; i++) pthread_join(t[i], NULL);
    printf("atomic counter %ld\n", atomic_load(&acount));

    /* mutex types */
    pthread_mutexattr_t ma;
    pthread_mutexattr_init(&ma);
    pthread_mutexattr_settype(&ma, PTHREAD_MUTEX_ERRORCHECK);
    pthread_mutex_t em;
    pthread_mutex_init(&em, &ma);
    pthread_mutex_lock(&em);
    printf("errorcheck relock: %s\n", errname(pthread_mutex_lock(&em)));
    pthread_mutex_unlock(&em);
    printf("errorcheck unlock unlocked: %s\n", errname(pthread_mutex_unlock(&em)));
    pthread_mutexattr_settype(&ma, PTHREAD_MUTEX_RECURSIVE);
    pthread_mutex_t rm;
    pthread_mutex_init(&rm, &ma);
    int r1 = pthread_mutex_lock(&rm), r2 = pthread_mutex_lock(&rm);
    printf("recursive lock twice: %d %d\n", r1, r2);
    pthread_mutex_unlock(&rm); pthread_mutex_unlock(&rm);
    pthread_mutex_lock(&mu);
    printf("trylock held: %s\n", errname(pthread_mutex_trylock(&mu)));
    pthread_mutex_unlock(&mu);
    struct timespec abs;
    clock_gettime(CLOCK_REALTIME, &abs);
    abs.tv_nsec += 20000000;
    if (abs.tv_nsec >= 1000000000) { abs.tv_sec++; abs.tv_nsec -= 1000000000; }
    pthread_mutex_lock(&em);
    /* errorcheck timedlock by owner -> EDEADLK; plain mutex in another thread times out */
    printf("timedlock own errorcheck: %s\n", errname(pthread_mutex_timedlock(&em, &abs)));
    pthread_mutex_unlock(&em);

    /* condvar broadcast */
    counter = 0; ready = 0;
    for (int i = 0; i < 6; i++) pthread_create(&t[i], NULL, cv_waiter, NULL);
    usleep(10000);
    pthread_mutex_lock(&mu);
    ready = 1;
    pthread_cond_broadcast(&cv);
    pthread_mutex_unlock(&mu);
    for (int i = 0; i < 6; i++) pthread_join(t[i], NULL);
    printf("condvar broadcast woke %ld\n", counter);
    /* timed wait timeout */
    pthread_mutex_lock(&mu);
    clock_gettime(CLOCK_REALTIME, &abs);
    abs.tv_nsec += 20000000;
    if (abs.tv_nsec >= 1000000000) { abs.tv_sec++; abs.tv_nsec -= 1000000000; }
    int tr = pthread_cond_timedwait(&cv, &mu, &abs);
    pthread_mutex_unlock(&mu);
    printf("cond_timedwait: %s\n", errname(tr));
    /* monotonic condvar */
    pthread_condattr_t ca;
    pthread_condattr_init(&ca);
    pthread_condattr_setclock(&ca, CLOCK_MONOTONIC);
    pthread_cond_t mcv;
    pthread_cond_init(&mcv, &ca);
    pthread_mutex_lock(&mu);
    clock_gettime(CLOCK_MONOTONIC, &abs);
    abs.tv_nsec += 10000000;
    if (abs.tv_nsec >= 1000000000) { abs.tv_sec++; abs.tv_nsec -= 1000000000; }
    printf("monotonic cond_timedwait: %s\n", errname(pthread_cond_timedwait(&mcv, &mu, &abs)));
    pthread_mutex_unlock(&mu);

    /* barrier */
    pthread_barrier_init(&bar, NULL, 4);
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, bar_worker, NULL);
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    printf("barrier phases ok %d\n", atomic_load(&phase_ok));

    /* rwlock: readers share */
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, rd_worker, NULL);
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    printf("rwlock concurrent readers>1 %d\n", atomic_load(&max_readers) > 1);
    pthread_rwlock_wrlock(&rw);
    printf("tryrdlock while write-locked: %s\n", errname(pthread_rwlock_tryrdlock(&rw)));
    pthread_rwlock_unlock(&rw);

    /* semaphores */
    sem_init(&sem, 0, 0);
    atomic_store(&acount, 0);
    for (int i = 0; i < 5; i++) pthread_create(&t[i], NULL, sem_worker, NULL);
    usleep(5000);
    printf("sem before post %ld\n", atomic_load(&acount));
    for (int i = 0; i < 5; i++) sem_post(&sem);
    for (int i = 0; i < 5; i++) pthread_join(t[i], NULL);
    printf("sem after post %ld\n", atomic_load(&acount));
    errno = 0;
    { errno = 0; int v_ = sem_trywait(&sem); printf("sem_trywait empty: %d %s\n", v_, errname(errno)); }

    /* many threads */
    int created = 0;
    for (int i = 0; i < 64; i++) if (pthread_create(&t[i], NULL, ret_arg, (void *)(intptr_t)i) == 0) created++;
    long s = 0;
    for (int i = 0; i < created; i++) { pthread_join(t[i], &rv); s += (long)rv; }
    printf("64 threads created %d sum %ld\n", created, s);
    /* create/join churn */
    int churn = 0;
    for (int i = 0; i < 200; i++) {
        pthread_t x;
        if (pthread_create(&x, NULL, ret_arg, (void *)1) == 0 && pthread_join(x, &rv) == 0) churn += (int)(long)rv;
    }
    printf("200 create/join %d\n", churn);
    /* detached */
    pthread_attr_t at;
    pthread_attr_init(&at);
    pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
    pthread_t dt;
    printf("detached create: %d\n", pthread_create(&dt, &at, ret_arg, NULL));
    pthread_attr_setdetachstate(&at, PTHREAD_CREATE_JOINABLE);
    pthread_attr_setstacksize(&at, 1 << 20);
    printf("custom stack create: %d\n", pthread_create(&t[0], &at, ret_arg, NULL));
    pthread_join(t[0], NULL);


    /* signal targeted at a thread */
    signal(SIGUSR1, usr1);
    pthread_create(&t[0], NULL, sig_worker, NULL);
    while (!target_tid) usleep(1000);
    pthread_kill(t[0], SIGUSR1);
    pthread_join(t[0], NULL);
    printf("pthread_kill handled on target thread %d\n", sig_tid_ok);
    /* signal mask is per thread */
    sigset_t set, got;
    sigemptyset(&set); sigaddset(&set, SIGUSR2);
    pthread_sigmask(SIG_BLOCK, &set, NULL);
    pthread_create(&t[0], NULL, ret_arg, NULL);
    pthread_join(t[0], NULL);
    pthread_sigmask(SIG_SETMASK, NULL, &got);
    printf("main mask kept %d\n", sigismember(&got, SIGUSR2));
    pthread_sigmask(SIG_UNBLOCK, &set, NULL);

    /* raw futex */
    uint32_t w = 0;
    errno = 0;
    long r = syscall(SYS_futex, &w, FUTEX_WAIT_PRIVATE, 1, NULL, NULL, 0);
    printf("futex wait wrong value: %ld %s\n", r, errname(errno));
    struct timespec to = {0, 20000000};
    errno = 0;
    r = syscall(SYS_futex, &w, FUTEX_WAIT_PRIVATE, 0, &to, NULL, 0);
    printf("futex wait timeout: %ld %s\n", r, errname(errno));
    printf("futex wake none: %ld\n", syscall(SYS_futex, &w, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0));
    pthread_create(&t[0], NULL, futex_waker, NULL);
    while (__atomic_load_n(&fword, __ATOMIC_SEQ_CST) == 0) syscall(SYS_futex, &fword, FUTEX_WAIT_PRIVATE, 0, NULL, NULL, 0);
    pthread_join(t[0], &rv);
    printf("futex woken, waker woke %ld\n", (long)rv);
    errno = 0;
    r = syscall(SYS_futex, BADPTR, FUTEX_WAIT_PRIVATE, 0, NULL, NULL, 0);
    printf("futex EFAULT: %ld %s\n", r, errname(errno));
    /* these must fail at once; a kernel that waits instead is reported as BLOCKED */
    risky_futex("futex unaligned", (char *)&w + 1, FUTEX_WAIT_PRIVATE, NULL);
    risky_futex("futex bad op", &w, 99, NULL);
    to.tv_nsec = -5;
    risky_futex("futex bad timeout", &w, FUTEX_WAIT_PRIVATE, &to);
    /* FUTEX_WAIT_BITSET with absolute monotonic timeout */
    clock_gettime(CLOCK_MONOTONIC, &abs);
    abs.tv_nsec += 10000000;
    if (abs.tv_nsec >= 1000000000) { abs.tv_sec++; abs.tv_nsec -= 1000000000; }
    errno = 0;
    r = syscall(SYS_futex, &w, FUTEX_WAIT_BITSET_PRIVATE, 0, &abs, NULL, FUTEX_BITSET_MATCH_ANY);
    printf("futex wait_bitset abs timeout: %ld %s\n", r, errname(errno));
    /* shared (non-PRIVATE) futex on a MAP_SHARED word: waiter and waker are
     * different processes; the waiter has a 500 ms alarm in case no wake comes */
    uint32_t *sw = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    pid_t waiter = fork();
    if (waiter == 0) {
        ualarm(500000, 0);
        while (__atomic_load_n(sw, __ATOMIC_SEQ_CST) == 0) syscall(SYS_futex, sw, FUTEX_WAIT, 0, NULL, NULL, 0);
        _exit(0);
    }
    pid_t c = fork();
    if (c == 0) {
        usleep(30000);
        __atomic_store_n(sw, 1, __ATOMIC_SEQ_CST);
        syscall(SYS_futex, sw, FUTEX_WAKE, 1, NULL, NULL, 0);
        _exit(0);
    }
    int wst;
    waitpid(waiter, &wst, 0);
    waitpid(c, NULL, 0);
    printf("shared futex across fork: %s\n", WIFEXITED(wst) ? "woken" : "BLOCKED (never woken)");

    /* fork from a multithreaded process: child has one thread */
    pthread_create(&t[0], NULL, sleeper, NULL);
    c = fork();
    if (c == 0) {
        FILE *f = fopen("/proc/self/status", "r");
        char line[128]; int th = -1;
        while (f && fgets(line, sizeof line, f)) if (!strncmp(line, "Threads:", 8)) th = atoi(line + 8);
        printf("child of MT process threads %d\n", th);
        _exit(0);
    }
    waitpid(c, NULL, 0);
    FILE *f = fopen("/proc/self/status", "r");
    char line[128]; int th = -1;
    while (f && fgets(line, sizeof line, f)) if (!strncmp(line, "Threads:", 8)) th = atoi(line + 8);
    if (f) fclose(f);
    printf("parent threads %d\n", th);

    /* exit() from a non-main thread ends the process with that code */
    c = fork();
    if (c == 0) {
        pthread_t x;
        pthread_create(&x, NULL, exiter, NULL);
        for (;;) pause();
    }
    int st;
    waitpid(c, &st, 0);
    printf("exit from thread: exited %d code %d\n", WIFEXITED(st), WEXITSTATUS(st));
    /* main thread pthread_exit: process lives until other threads finish */
    c = fork();
    if (c == 0) {
        pthread_t x;
        pthread_create(&x, NULL, exiter, NULL);
        pthread_exit(NULL);
    }
    waitpid(c, &st, 0);
    printf("main pthread_exit then thread exit(33): code %d\n", WEXITSTATUS(st));
    /* kill a multithreaded process */
    c = fork();
    if (c == 0) {
        pthread_t x;
        for (int i = 0; i < 4; i++) pthread_create(&x, NULL, sleeper, NULL);
        for (;;) pause();
    }
    usleep(20000);
    kill(c, SIGTERM);
    waitpid(c, &st, 0);
    printf("SIGTERM to MT process: signaled %d sig %d\n", WIFSIGNALED(st), WTERMSIG(st));
    return 0;
}
