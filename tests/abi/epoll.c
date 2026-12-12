/* epoll: create/ctl/wait, level vs edge triggered, EPOLLONESHOT, EPOLLHUP,
 * errors, nested epoll, timeouts, epoll_pwait sigmask, fork sharing. */
#include "common.h"
#include <fcntl.h>
#include <signal.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <sys/wait.h>

static volatile int hits;
static void h(int s) { (void)s; hits++; }

int main(void) {
    int ep = epoll_create1(0);
    CHECK("epoll_create1 ok", ep >= 0);
    SYS("epoll_create 0", epoll_create(0));
    SYS("epoll_create1 bad flags", epoll_create1(1));
    int ep2 = epoll_create1(EPOLL_CLOEXEC);
    printf("EPOLL_CLOEXEC %d\n", fcntl(ep2, F_GETFD) & FD_CLOEXEC);
    close(ep2);

    int p[2];
    pipe(p);
    struct epoll_event ev = {.events = EPOLLIN, .data.u64 = 0x1111};
    struct epoll_event out[8];
    SYS("ctl add", epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev));
    SYS("ctl add again", epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev));
    SYS("ctl mod missing", epoll_ctl(ep, EPOLL_CTL_MOD, p[1], &ev));
    SYS("ctl del missing", epoll_ctl(ep, EPOLL_CTL_DEL, p[1], &ev));
    SYS("ctl bad op", epoll_ctl(ep, 99, p[0], &ev));
    SYS("ctl bad fd", epoll_ctl(ep, EPOLL_CTL_ADD, 999, &ev));
    SYS("ctl on self", epoll_ctl(ep, EPOLL_CTL_ADD, ep, &ev));
    SYS("ctl epfd not epoll", epoll_ctl(p[0], EPOLL_CTL_ADD, p[1], &ev));
    int rf = open("/tests/epoll", O_RDONLY);
    SYS("ctl regular file", epoll_ctl(ep, EPOLL_CTL_ADD, rf, &ev));
    close(rf);
    SYS("wait maxevents 0", epoll_wait(ep, out, 0, 0));
    SYS("wait not epoll", epoll_wait(p[0], out, 1, 0));
    SYS("wait EFAULT", epoll_wait(ep, BADPTR, 1, 0) );

    printf("wait empty: %d\n", epoll_wait(ep, out, 8, 0));
    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    int n = epoll_wait(ep, out, 8, 40);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    printf("wait timeout: %d elapsed>=35ms %d\n", n, ms_between(&t0, &t1) >= 35);

    /* level triggered: reported until drained */
    write(p[1], "ab", 2);
    n = epoll_wait(ep, out, 8, 0);
    printf("LT: %d events %x data %llx\n", n, out[0].events, (unsigned long long)out[0].data.u64);
    n = epoll_wait(ep, out, 8, 0);
    printf("LT again: %d\n", n);
    char b[8];
    read(p[0], b, 2);
    printf("LT drained: %d\n", epoll_wait(ep, out, 8, 0));

    /* edge triggered */
    ev.events = EPOLLIN | EPOLLET;
    ev.data.u32 = 7;
    SYS("ctl mod ET", epoll_ctl(ep, EPOLL_CTL_MOD, p[0], &ev));
    write(p[1], "cd", 2);
    printf("ET first: %d\n", epoll_wait(ep, out, 8, 0));
    printf("ET second (no new data): %d\n", epoll_wait(ep, out, 8, 0));
    write(p[1], "e", 1);
    printf("ET new data: %d\n", epoll_wait(ep, out, 8, 0));
    read(p[0], b, 8);

    /* oneshot */
    ev.events = EPOLLIN | EPOLLONESHOT;
    epoll_ctl(ep, EPOLL_CTL_MOD, p[0], &ev);
    write(p[1], "f", 1);
    printf("ONESHOT first: %d\n", epoll_wait(ep, out, 8, 0));
    printf("ONESHOT disarmed: %d\n", epoll_wait(ep, out, 8, 0));
    epoll_ctl(ep, EPOLL_CTL_MOD, p[0], &ev);
    printf("ONESHOT rearmed: %d\n", epoll_wait(ep, out, 8, 0));
    read(p[0], b, 8);

    /* writable side, multiple fds, maxevents limiting */
    ev.events = EPOLLOUT;
    ev.data.u32 = 9;
    epoll_ctl(ep, EPOLL_CTL_ADD, p[1], &ev);
    ev.events = EPOLLIN;
    ev.data.u32 = 8;
    epoll_ctl(ep, EPOLL_CTL_MOD, p[0], &ev);
    write(p[1], "g", 1);
    n = epoll_wait(ep, out, 8, 0);
    int seen8 = 0, seen9 = 0;
    for (int i = 0; i < n; i++) { if (out[i].data.u32 == 8) seen8 = out[i].events; if (out[i].data.u32 == 9) seen9 = out[i].events; }
    printf("two fds: %d in-events %x out-events %x\n", n, seen8, seen9);
    printf("maxevents 1: %d\n", epoll_wait(ep, out, 1, 0));
    read(p[0], b, 8);

    /* HUP when writer closes */
    SYS("ctl del", epoll_ctl(ep, EPOLL_CTL_DEL, p[1], NULL));
    close(p[1]);
    n = epoll_wait(ep, out, 8, 0);
    printf("writer closed: %d events %x\n", n, n > 0 ? out[0].events : 0);
    /* closing the fd removes it from the set */
    close(p[0]);
    printf("after close: %d\n", epoll_wait(ep, out, 8, 0));

    /* reader closed: write end gets EPOLLERR */
    pipe(p);
    ev.events = EPOLLOUT;
    epoll_ctl(ep, EPOLL_CTL_ADD, p[1], &ev);
    close(p[0]);
    n = epoll_wait(ep, out, 8, 0);
    printf("reader closed: %d events %x\n", n, n > 0 ? out[0].events : 0);
    close(p[1]);

    /* eventfd + socketpair in epoll */
    int efd = eventfd(0, EFD_NONBLOCK);
    ev.events = EPOLLIN; ev.data.u32 = 1;
    epoll_ctl(ep, EPOLL_CTL_ADD, efd, &ev);
    int sv[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    ev.events = EPOLLIN | EPOLLRDHUP; ev.data.u32 = 2;
    epoll_ctl(ep, EPOLL_CTL_ADD, sv[0], &ev);
    printf("eventfd+socket idle: %d\n", epoll_wait(ep, out, 8, 0));
    eventfd_write(efd, 3);
    write(sv[1], "s", 1);
    n = epoll_wait(ep, out, 8, 0);
    int mask = 0;
    for (int i = 0; i < n; i++) mask |= 1 << out[i].data.u32;
    printf("eventfd+socket ready: %d mask %d\n", n, mask);
    eventfd_t v; eventfd_read(efd, &v);
    read(sv[0], b, 1);
    shutdown(sv[1], SHUT_WR);
    n = epoll_wait(ep, out, 8, 0);
    printf("peer shutdown: %d events %x\n", n, n > 0 ? out[0].events : 0);
    epoll_ctl(ep, EPOLL_CTL_DEL, sv[0], NULL);
    epoll_ctl(ep, EPOLL_CTL_DEL, efd, NULL);

    /* blocking wait woken by a child */
    pipe(p);
    ev.events = EPOLLIN; ev.data.u32 = 5;
    epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev);
    pid_t c = fork();
    if (c == 0) { usleep(20000); write(p[1], "w", 1); _exit(0); }
    n = epoll_wait(ep, out, 8, 2000);
    printf("woken by child: %d data %u\n", n, out[0].data.u32);
    waitpid(c, NULL, 0);
    read(p[0], b, 1);

    /* signal interrupts epoll_wait with EINTR even with SA_RESTART */
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);
    c = fork();
    if (c == 0) { usleep(20000); kill(getppid(), SIGUSR1); _exit(0); }
    errno = 0;
    n = epoll_wait(ep, out, 8, 2000);
    printf("signal during wait: %d %s hits %d\n", n, errname(errno), hits);
    waitpid(c, NULL, 0);
    /* epoll_pwait with sigmask */
    sigset_t blk, empty;
    sigemptyset(&blk); sigaddset(&blk, SIGUSR1); sigemptyset(&empty);
    sigprocmask(SIG_BLOCK, &blk, NULL);
    raise(SIGUSR1);
    hits = 0;
    errno = 0;
    n = epoll_pwait(ep, out, 8, 10, &blk);
    printf("pwait keeps blocked: %d %s hits %d\n", n, errname(errno), hits);
    errno = 0;
    n = epoll_pwait(ep, out, 8, 10, &empty);
    printf("pwait unblocks: %d %s hits %d\n", n, errname(errno), hits);
    sigprocmask(SIG_UNBLOCK, &blk, NULL);

    /* dup'd fd: registration is per open file + fd */
    int d = dup(p[0]);
    ev.data.u32 = 66;
    SYS("add dup", epoll_ctl(ep, EPOLL_CTL_ADD, d, &ev));
    write(p[1], "d", 1);
    n = epoll_wait(ep, out, 8, 0);
    printf("dup registered: %d\n", n);
    close(p[0]);
    n = epoll_wait(ep, out, 8, 0);
    printf("orig closed, dup still open: %d data %u\n", n, out[0].data.u32);
    close(d);
    printf("all closed: %d\n", epoll_wait(ep, out, 8, 0));
    close(p[1]);

    /* many fds */
    int fds[100][2], ready = 0;
    for (int i = 0; i < 100; i++) {
        pipe(fds[i]);
        ev.events = EPOLLIN; ev.data.u32 = i;
        epoll_ctl(ep, EPOLL_CTL_ADD, fds[i][0], &ev);
        if (i % 4 == 0) write(fds[i][1], "x", 1);
    }
    struct epoll_event bigout[128];
    n = epoll_wait(ep, bigout, 128, 0);
    for (int i = 0; i < n; i++) if (bigout[i].data.u32 % 4 == 0) ready++;
    printf("100 pipes: %d ready %d\n", n, ready);
    close(ep);

    /* nested epoll; last, since a kernel without loop detection may hang */
    int inner = epoll_create1(0), np[2];
    pipe(np);
    ev.events = EPOLLIN; ev.data.u32 = 5;
    epoll_ctl(inner, EPOLL_CTL_ADD, np[0], &ev);
    int outer = epoll_create1(0);
    ev.events = EPOLLIN; ev.data.u32 = 77;
    SYS("nest add", epoll_ctl(outer, EPOLL_CTL_ADD, inner, &ev));
    printf("outer idle: %d\n", epoll_wait(outer, out, 8, 0));
    write(np[1], "n", 1);
    n = epoll_wait(outer, out, 8, 0);
    printf("outer ready: %d data %u\n", n, out[0].data.u32);
    SYS("loop add", epoll_ctl(inner, EPOLL_CTL_ADD, outer, &ev));
    read(np[0], b, 1);
    printf("after loop attempt, outer idle: %d\n", epoll_wait(outer, out, 8, 0));
    close(outer); close(inner);
    return 0;
}
