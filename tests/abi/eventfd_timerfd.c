/* eventfd (counter, semaphore, overflow, nonblock) and timerfd (one-shot,
 * periodic, absolute, gettime, cancel, read sizes). */
#include "common.h"
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <sys/eventfd.h>
#include <sys/timerfd.h>
#include <sys/wait.h>

int main(void) {
    uint64_t v;
    int e = eventfd(5, 0);
    CHECK("eventfd ok", e >= 0);
    SYSV("read 8", read(e, &v, 8));
    printf("value %llu\n", (unsigned long long)v);
    v = 3; write(e, &v, 8);
    v = 4; write(e, &v, 8);
    read(e, &v, 8);
    printf("summed %llu\n", (unsigned long long)v);
    SYS("read 4 bytes", read(e, &v, 4));
    SYS("write 4 bytes", write(e, &v, 4));
    v = UINT64_MAX;
    SYS("write UINT64_MAX", write(e, &v, 8));
    close(e);

    e = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    printf("flags nonblock %d cloexec %d\n", (fcntl(e, F_GETFL) & O_NONBLOCK) != 0, fcntl(e, F_GETFD) & FD_CLOEXEC);
    SYS("read zero nonblock", read(e, &v, 8));
    v = UINT64_MAX - 1;
    SYS("write max-1", write(e, &v, 8));
    v = 1;
    SYS("write overflow nonblock", write(e, &v, 8));
    struct pollfd pf = {e, POLLIN | POLLOUT, 0};
    poll(&pf, 1, 0);
    printf("poll full: in %d out %d\n", (pf.revents & POLLIN) != 0, (pf.revents & POLLOUT) != 0);
    read(e, &v, 8);
    pf.revents = 0;
    poll(&pf, 1, 0);
    printf("poll empty: in %d out %d\n", (pf.revents & POLLIN) != 0, (pf.revents & POLLOUT) != 0);
    close(e);

    /* semaphore mode */
    e = eventfd(3, EFD_SEMAPHORE | EFD_NONBLOCK);
    int reads = 0;
    while (read(e, &v, 8) == 8) { reads++; if (v != 1) printf("sem read value %llu\n", (unsigned long long)v); }
    printf("semaphore reads %d then %s\n", reads, errname(errno));
    close(e);
    SYS("eventfd bad flags", eventfd(0, 0x10));

    /* blocking read woken by child */
    e = eventfd(0, 0);
    pid_t c = fork();
    if (c == 0) { usleep(20000); uint64_t one = 9; write(e, &one, 8); _exit(0); }
    read(e, &v, 8);
    printf("blocking read got %llu\n", (unsigned long long)v);
    waitpid(c, NULL, 0);
    close(e);

    /* timerfd */
    int t = timerfd_create(CLOCK_MONOTONIC, 0);
    CHECK("timerfd ok", t >= 0);
    struct itimerspec its = {{0, 0}, {0, 30000000}}, cur;
    SYS("settime 30ms", timerfd_settime(t, 0, &its, NULL));
    timerfd_gettime(t, &cur);
    printf("gettime remaining in (0,30ms] %d interval 0 %d\n", cur.it_value.tv_sec == 0 && cur.it_value.tv_nsec > 0 && cur.it_value.tv_nsec <= 30000000, cur.it_interval.tv_nsec == 0);
    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    SYSV("blocking read", read(t, &v, 8));
    clock_gettime(CLOCK_MONOTONIC, &t1);
    printf("expirations %llu elapsed>=25ms %d\n", (unsigned long long)v, ms_between(&t0, &t1) >= 25);
    timerfd_gettime(t, &cur);
    printf("disarmed after one-shot %d\n", cur.it_value.tv_sec == 0 && cur.it_value.tv_nsec == 0);
    SYS("read 4 bytes", read(t, &v, 4));
    close(t);

    /* periodic, counts expirations */
    t = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
    printf("tfd flags nonblock %d cloexec %d\n", (fcntl(t, F_GETFL) & O_NONBLOCK) != 0, fcntl(t, F_GETFD) & FD_CLOEXEC);
    SYS("read unarmed nonblock", read(t, &v, 8));
    its.it_value.tv_nsec = 5000000;
    its.it_interval.tv_nsec = 5000000;
    timerfd_settime(t, 0, &its, NULL);
    usleep(28000);
    read(t, &v, 8);
    printf("periodic expirations>=3 %d <=12 %d\n", v >= 3, v <= 12);
    pf.fd = t; pf.events = POLLIN; pf.revents = 0;
    printf("poll periodic eventually %d\n", poll(&pf, 1, 100));
    /* old value returned on settime */
    struct itimerspec old;
    its.it_value.tv_sec = 10; its.it_value.tv_nsec = 0;
    its.it_interval.tv_sec = 0; its.it_interval.tv_nsec = 0;
    timerfd_settime(t, 0, &its, &old);
    printf("old interval 5ms %d\n", old.it_interval.tv_sec == 0 && old.it_interval.tv_nsec == 5000000);
    /* disarm */
    memset(&its, 0, sizeof its);
    timerfd_settime(t, 0, &its, &old);
    printf("old value ~10s %d\n", old.it_value.tv_sec == 9 || old.it_value.tv_sec == 10);
    timerfd_gettime(t, &cur);
    printf("disarmed %d\n", cur.it_value.tv_sec == 0 && cur.it_value.tv_nsec == 0);
    read(t, &v, 8);
    SYS("read after disarm", read(t, &v, 8));

    /* absolute time in the past fires immediately */
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    its.it_value.tv_sec = 0; its.it_value.tv_nsec = 1; /* long past, whatever the uptime */
    timerfd_settime(t, TFD_TIMER_ABSTIME, &its, NULL);
    SYSV("abs past read", read(t, &v, 8));
    clock_gettime(CLOCK_MONOTONIC, &now);
    its.it_value = now;
    its.it_value.tv_nsec += 20000000;
    if (its.it_value.tv_nsec >= 1000000000) { its.it_value.tv_sec++; its.it_value.tv_nsec -= 1000000000; }
    timerfd_settime(t, TFD_TIMER_ABSTIME, &its, NULL);
    SYS("abs future not yet", read(t, &v, 8));
    printf("abs future fires: %d\n", poll(&pf, 1, 500));
    close(t);

    /* CLOCK_REALTIME timerfd: relative, absolute future, absolute past, periodic past */
    t = timerfd_create(CLOCK_REALTIME, 0);
    its.it_interval.tv_sec = 0; its.it_interval.tv_nsec = 0;
    its.it_value.tv_sec = 0; its.it_value.tv_nsec = 10000000;
    timerfd_settime(t, 0, &its, NULL);
    SYSV("realtime timer read", read(t, &v, 8));
    close(t);

    t = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK);
    struct timespec rt0, rt1;
    clock_gettime(CLOCK_REALTIME, &rt0);
    /* absolute CLOCK_REALTIME in the future (+30ms) must NOT fire early */
    its.it_interval.tv_sec = 0; its.it_interval.tv_nsec = 0;
    its.it_value = rt0;
    its.it_value.tv_nsec += 30000000;
    if (its.it_value.tv_nsec >= 1000000000) { its.it_value.tv_sec++; its.it_value.tv_nsec -= 1000000000; }
    SYS("rt abs future settime", timerfd_settime(t, TFD_TIMER_ABSTIME, &its, NULL));
    SYS("rt abs future not yet", read(t, &v, 8));
    pf.fd = t; pf.events = POLLIN; pf.revents = 0;
    printf("rt abs future poll %d\n", poll(&pf, 1, 500));
    clock_gettime(CLOCK_REALTIME, &rt1);
    SYSV("rt abs future read", read(t, &v, 8));
    printf("rt abs future exp %llu elapsed>=20ms %d\n", (unsigned long long)v, ms_between(&rt0, &rt1) >= 20);
    /* absolute CLOCK_REALTIME in the past (-50ms) expires immediately */
    clock_gettime(CLOCK_REALTIME, &rt0);
    its.it_value = rt0;
    if (its.it_value.tv_nsec >= 50000000) its.it_value.tv_nsec -= 50000000;
    else { its.it_value.tv_sec--; its.it_value.tv_nsec += 950000000; }
    SYS("rt abs past settime", timerfd_settime(t, TFD_TIMER_ABSTIME, &its, NULL));
    SYSV("rt abs past read", read(t, &v, 8));
    printf("rt abs past exp %llu\n", (unsigned long long)v);
    close(t);

    /* errors */
    SYS("timerfd bad clock", timerfd_create(12345, 0));
    SYS("timerfd bad flags", timerfd_create(CLOCK_MONOTONIC, 0x1));
    t = timerfd_create(CLOCK_MONOTONIC, 0);
    its.it_value.tv_nsec = 1000000000;
    SYS("settime bad nsec", timerfd_settime(t, 0, &its, NULL));
    its.it_value.tv_nsec = 0;
    SYS("settime bad flags", timerfd_settime(t, 0x100, &its, NULL));
    SYS("settime not timerfd", timerfd_settime(0, 0, &its, NULL));
    SYS("gettime bad fd", timerfd_gettime(999, &cur));
    /* last: negative values (ferrite once panicked on these) */
    its.it_value.tv_sec = -1; its.it_value.tv_nsec = 0;
    SYS("settime negative value", timerfd_settime(t, 0, &its, NULL));
    its.it_value.tv_sec = 1; its.it_interval.tv_sec = -1;
    SYS("settime negative interval", timerfd_settime(t, 0, &its, NULL));
    close(t);
    return 0;
}
