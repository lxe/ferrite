/* Clocks and sleeping: clock_gettime for every clock id, monotonicity,
 * clock_getres, gettimeofday/time consistency, nanosleep/clock_nanosleep
 * (relative/absolute/remaining), CPU-time clocks, times(), settime perms,
 * POSIX timers (timer_create/settime/getoverrun). */
#include "common.h"
#include <signal.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/times.h>
#include <sys/resource.h>

static volatile int fired;
static void h(int s, siginfo_t *si, void *u) { (void)s; (void)u; fired++; if (si->si_code != SI_TIMER) fired += 1000; }

int main(void) {
    struct timespec a, b, r;
    clockid_t ids[] = {CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_PROCESS_CPUTIME_ID, CLOCK_THREAD_CPUTIME_ID,
                       CLOCK_MONOTONIC_RAW, CLOCK_REALTIME_COARSE, CLOCK_MONOTONIC_COARSE, CLOCK_BOOTTIME, CLOCK_TAI};
    const char *names[] = {"REALTIME", "MONOTONIC", "PROCESS_CPUTIME", "THREAD_CPUTIME", "MONOTONIC_RAW",
                           "REALTIME_COARSE", "MONOTONIC_COARSE", "BOOTTIME", "TAI"};
    for (int i = 0; i < 9; i++) {
        errno = 0;
        int rc = clock_gettime(ids[i], &a);
        printf("clock_gettime %s: %s nsec valid %d\n", names[i], rc ? errname(errno) : "OK", a.tv_nsec >= 0 && a.tv_nsec < 1000000000);
        errno = 0;
        rc = clock_getres(ids[i], &r);
        printf("clock_getres %s: %s res<=10ms %d\n", names[i], rc ? errname(errno) : "OK", r.tv_sec == 0 && r.tv_nsec > 0 && r.tv_nsec <= 10000000);
    }
    clock_getres(CLOCK_MONOTONIC, &r);
    printf("MONOTONIC res is 1ns %d\n", r.tv_sec == 0 && r.tv_nsec == 1);
    SYS("clock_gettime bad id", clock_gettime(12345, &a));
    SYS("clock_getres bad id", clock_getres(12345, &r));
    SYS("clock_getres NULL ok", clock_getres(CLOCK_MONOTONIC, NULL));
    SYS("raw clock_gettime EFAULT", syscall(SYS_clock_gettime, CLOCK_MONOTONIC, BADPTR));

    /* monotonic never goes backwards across many reads and a syscall-y loop */
    int back = 0;
    clock_gettime(CLOCK_MONOTONIC, &a);
    for (int i = 0; i < 100000; i++) {
        clock_gettime(CLOCK_MONOTONIC, &b);
        if (b.tv_sec < a.tv_sec || (b.tv_sec == a.tv_sec && b.tv_nsec < a.tv_nsec)) back++;
        a = b;
    }
    printf("monotonic backwards steps %d\n", back);
    /* realtime is plausible (after 2020) and agrees with gettimeofday/time */
    struct timeval tv;
    clock_gettime(CLOCK_REALTIME, &a);
    gettimeofday(&tv, NULL);
    time_t t = time(NULL);
    printf("realtime after 2020 %d\n", a.tv_sec > 1577836800);
    printf("gettimeofday agrees %d usec valid %d\n", labs(tv.tv_sec - a.tv_sec) <= 1, tv.tv_usec >= 0 && tv.tv_usec < 1000000);
    printf("time() agrees %d\n", labs(t - a.tv_sec) <= 1);
    time_t t2;
    printf("time(&t) stores %d\n", time(&t2) == t2);
    struct timezone tz;
    SYS("gettimeofday tz", gettimeofday(&tv, &tz));
    SYS("raw time syscall", syscall(SYS_time, NULL));
    /* BOOTTIME >= MONOTONIC */
    clock_gettime(CLOCK_MONOTONIC, &a);
    clock_gettime(CLOCK_BOOTTIME, &b);
    printf("boottime>=monotonic %d\n", b.tv_sec > a.tv_sec || (b.tv_sec == a.tv_sec && b.tv_nsec >= a.tv_nsec));

    /* nanosleep */
    struct timespec req = {0, 20000000}, rem;
    clock_gettime(CLOCK_MONOTONIC, &a);
    SYS("nanosleep 20ms", nanosleep(&req, &rem));
    clock_gettime(CLOCK_MONOTONIC, &b);
    printf("slept>=20ms %d <500ms %d\n", ms_between(&a, &b) >= 20, ms_between(&a, &b) < 500);
    req.tv_nsec = 1000000000;
    SYS("nanosleep bad nsec", nanosleep(&req, NULL));
    req.tv_sec = -1; req.tv_nsec = 0;
    SYS("nanosleep negative", nanosleep(&req, NULL));
    req.tv_sec = 0; req.tv_nsec = 0;
    SYS("nanosleep zero", nanosleep(&req, NULL));
    SYS("nanosleep EFAULT", syscall(SYS_nanosleep, BADPTR, NULL));
    clock_gettime(CLOCK_MONOTONIC, &a);
    usleep(10000);
    clock_gettime(CLOCK_MONOTONIC, &b);
    printf("usleep 10ms ok %d\n", ms_between(&a, &b) >= 10);

    /* clock_nanosleep relative/absolute */
    req.tv_sec = 0; req.tv_nsec = 15000000;
    clock_gettime(CLOCK_MONOTONIC, &a);
    printf("clock_nanosleep rel: %d\n", clock_nanosleep(CLOCK_MONOTONIC, 0, &req, NULL));
    clock_gettime(CLOCK_MONOTONIC, &b);
    printf("  slept>=15ms %d\n", ms_between(&a, &b) >= 15);
    clock_gettime(CLOCK_MONOTONIC, &a);
    struct timespec until = a;
    until.tv_nsec += 15000000;
    if (until.tv_nsec >= 1000000000) { until.tv_sec++; until.tv_nsec -= 1000000000; }
    printf("clock_nanosleep abs: %d\n", clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &until, NULL));
    clock_gettime(CLOCK_MONOTONIC, &b);
    printf("  woke at/after target %d\n", b.tv_sec > until.tv_sec || (b.tv_sec == until.tv_sec && b.tv_nsec >= until.tv_nsec));
    until.tv_sec = 0; until.tv_nsec = 1;
    printf("clock_nanosleep abs past: %d\n", clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &until, NULL));
    clock_gettime(CLOCK_REALTIME, &until);
    until.tv_nsec += 5000000;
    if (until.tv_nsec >= 1000000000) { until.tv_sec++; until.tv_nsec -= 1000000000; }
    printf("clock_nanosleep realtime abs: %d\n", clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &until, NULL));
    printf("clock_nanosleep bad clock: %s\n", errname(clock_nanosleep(12345, 0, &req, NULL)));
    printf("clock_nanosleep thread cputime: %s\n", errname(clock_nanosleep(CLOCK_THREAD_CPUTIME_ID, 0, &req, NULL)));
    printf("clock_nanosleep bad flags: %s\n", errname(clock_nanosleep(CLOCK_MONOTONIC, 0x100, &req, NULL)));

    /* CPU time advances with work but not with sleep */
    struct timespec c0, c1, c2;
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &c0);
    volatile unsigned long s = 0;
    for (unsigned long i = 0; i < 30000000UL; i++) s += i;
    (void)s;
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &c1);
    usleep(30000);
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &c2);
    long work = (c1.tv_sec - c0.tv_sec) * 1000000000L + (c1.tv_nsec - c0.tv_nsec);
    long slp = (c2.tv_sec - c1.tv_sec) * 1000000000L + (c2.tv_nsec - c1.tv_nsec);
    printf("cputime grows with work %d, barely with sleep %d\n", work > 1000000, slp < 10000000);
    clockid_t pc;
    printf("clock_getcpuclockid self: %d\n", clock_getcpuclockid(0, &pc));
    printf("cpuclock readable %d\n", clock_gettime(pc, &c0) == 0);
    struct tms tm;
    clock_t tk = times(&tm);
    printf("times() ok %d utime>=0 %d\n", tk != (clock_t)-1, tm.tms_utime >= 0);
    printf("sysconf CLK_TCK %ld\n", sysconf(_SC_CLK_TCK));
    struct rusage ru;
    getrusage(RUSAGE_SELF, &ru);
    printf("rusage utime>0 %d maxrss>0 %d\n", ru.ru_utime.tv_sec > 0 || ru.ru_utime.tv_usec > 0, ru.ru_maxrss > 0);

    /* settime as root works for REALTIME, fails for MONOTONIC */
    clock_gettime(CLOCK_REALTIME, &a);
    SYS("clock_settime MONOTONIC", clock_settime(CLOCK_MONOTONIC, &a));
    struct timespec badts = {0, 2000000000};
    SYS("clock_settime bad nsec", clock_settime(CLOCK_REALTIME, &badts));
    clock_gettime(CLOCK_REALTIME, &a);
    SYS("clock_settime REALTIME same time", clock_settime(CLOCK_REALTIME, &a));

    /* POSIX timers */
    struct sigaction sa = {0};
    sa.sa_sigaction = h;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGRTMIN, &sa, NULL);
    timer_t tid;
    struct sigevent sev = {0};
    sev.sigev_notify = SIGEV_SIGNAL;
    sev.sigev_signo = SIGRTMIN;
    SYS("timer_create", timer_create(CLOCK_MONOTONIC, &sev, &tid));
    struct itimerspec its = {{0, 0}, {0, 10000000}}, cur;
    SYS("timer_settime", timer_settime(tid, 0, &its, NULL));
    timer_gettime(tid, &cur);
    printf("timer armed %d\n", cur.it_value.tv_sec == 0 && cur.it_value.tv_nsec > 0);
    for (int i = 0; i < 200 && !fired; i++) usleep(2000); /* bounded: timer may not exist */
    printf("timer fired %d (code SI_TIMER)\n", fired);
    its.it_value.tv_nsec = 2000000; its.it_interval.tv_nsec = 2000000;
    fired = 0;
    timer_settime(tid, 0, &its, NULL);
    for (int i = 0; i < 200 && fired < 3; i++) usleep(2000);
    memset(&its, 0, sizeof its);
    timer_settime(tid, 0, &its, NULL);
    printf("periodic timer fired>=3 %d\n", fired >= 3);
    printf("overrun>=0 %d\n", timer_getoverrun(tid) >= 0);
    SYS("timer_delete", timer_delete(tid));
    SYS("raw timer_delete again", syscall(SYS_timer_delete, 0x7fff));
    SYS("timer_create bad clock", timer_create(12345, &sev, &tid));
    return 0;
}
