/* poll, ppoll, select, pselect: readiness, timeouts, POLLNVAL, signals. */
#include "common.h"
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>

static volatile int hits;
static void h(int s) { (void)s; hits++; }

int main(void) {
    int p[2];
    pipe(p);
    struct timespec t0, t1;

    /* poll basics */
    struct pollfd pf[3] = {{p[0], POLLIN, 0}, {p[1], POLLOUT, 0}, {-1, POLLIN, 0}};
    int r = poll(pf, 3, 0);
    printf("poll: %d revents %d %d %d\n", r, pf[0].revents, pf[1].revents, pf[2].revents);
    clock_gettime(CLOCK_MONOTONIC, &t0);
    r = poll(pf, 1, 50);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    printf("poll timeout: %d elapsed>=45ms %d <1s %d\n", r, ms_between(&t0, &t1) >= 45, ms_between(&t0, &t1) < 1000);
    write(p[1], "a", 1);
    r = poll(pf, 2, 1000);
    printf("poll ready: %d %d %d\n", r, pf[0].revents, pf[1].revents);
    /* closed fd => POLLNVAL */
    int dead = dup(p[0]);
    close(dead);
    struct pollfd nv = {dead, POLLIN, 0};
    r = poll(&nv, 1, 0);
    printf("poll closed fd: %d revents==POLLNVAL %d\n", r, nv.revents == POLLNVAL);
    /* events=0 still reports HUP/ERR */
    int q[2]; pipe(q);
    close(q[1]);
    struct pollfd z = {q[0], 0, 0};
    r = poll(&z, 1, 0);
    printf("poll events=0 on hung-up pipe: %d revents %d\n", r, z.revents);
    close(q[0]);
    SYS("poll EFAULT", poll(BADPTR, 1, 0));
    SYS("poll nfds huge", poll(pf, 1 << 30, 0));
    r = poll(NULL, 0, 10);
    printf("poll(NULL,0,10) %d\n", r);

    /* poll woken by a writer in another process */
    read(p[0], (char[1]){0}, 1);
    pid_t c = fork();
    if (c == 0) { usleep(20000); write(p[1], "b", 1); _exit(0); }
    clock_gettime(CLOCK_MONOTONIC, &t0);
    r = poll(pf, 1, 2000);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    printf("poll woken: %d revents %d early %d\n", r, pf[0].revents, ms_between(&t0, &t1) < 1500);
    waitpid(c, NULL, 0);
    read(p[0], (char[1]){0}, 1);

    /* poll interrupted by a signal */
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);
    c = fork();
    if (c == 0) { usleep(20000); kill(getppid(), SIGUSR1); _exit(0); }
    errno = 0;
    r = poll(pf, 1, 2000);
    printf("poll + signal (SA_RESTART): %d %s hits %d\n", r, errname(errno), hits);
    waitpid(c, NULL, 0);

    /* ppoll with sigmask: blocked signal does not interrupt; unblocked does */
    sigset_t block, empty;
    sigemptyset(&block); sigaddset(&block, SIGUSR1);
    sigemptyset(&empty);
    sigprocmask(SIG_BLOCK, &block, NULL);
    raise(SIGUSR1);
    hits = 0;
    struct timespec to = {0, 10000000};
    errno = 0;
    r = ppoll(pf, 1, &to, &block);
    printf("ppoll with USR1 still blocked: %d %s hits %d\n", r, errname(errno), hits);
    errno = 0;
    r = ppoll(pf, 1, &to, &empty);
    printf("ppoll unblocking pending USR1: %d %s hits %d\n", r, errname(errno), hits);
    sigprocmask(SIG_UNBLOCK, &block, NULL);
    to.tv_nsec = -1;
    SYS("ppoll bad timeout", ppoll(pf, 1, &to, NULL));

    /* select */
    fd_set rf, wf, ef;
    FD_ZERO(&rf); FD_ZERO(&wf); FD_ZERO(&ef);
    FD_SET(p[0], &rf); FD_SET(p[1], &wf);
    struct timeval tv = {0, 0};
    r = select(p[1] + 1, &rf, &wf, &ef, &tv);
    printf("select: %d r %d w %d\n", r, FD_ISSET(p[0], &rf), FD_ISSET(p[1], &wf));
    write(p[1], "c", 1);
    FD_ZERO(&rf); FD_SET(p[0], &rf);
    tv.tv_sec = 1;
    r = select(p[0] + 1, &rf, NULL, NULL, &tv);
    printf("select readable: %d r %d timeval updated %d\n", r, FD_ISSET(p[0], &rf), tv.tv_sec == 0 || tv.tv_usec > 0);
    read(p[0], (char[1]){0}, 1);
    FD_ZERO(&rf); FD_SET(p[0], &rf);
    tv.tv_sec = 0; tv.tv_usec = 30000;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    r = select(p[0] + 1, &rf, NULL, NULL, &tv);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    printf("select timeout: %d elapsed>=25ms %d tv zeroed %d set cleared %d\n", r, ms_between(&t0, &t1) >= 25, tv.tv_sec == 0 && tv.tv_usec == 0, !FD_ISSET(p[0], &rf));
    FD_ZERO(&rf); FD_SET(dead, &rf);
    tv.tv_sec = 0; tv.tv_usec = 0;
    SYS("select closed fd", select(dead + 1, &rf, NULL, NULL, &tv));
    SYS("select negative nfds", select(-1, NULL, NULL, NULL, &tv));
    /* raw: musl's select() normalizes the timeval itself */
    SYS("raw select negative usec", syscall(SYS_select, 0, NULL, NULL, NULL, (long[]){0, -1}));
    tv.tv_sec = 0; tv.tv_usec = 10000;
    r = select(0, NULL, NULL, NULL, &tv);
    printf("select as sleep: %d\n", r);

    /* pselect with sigmask */
    sigprocmask(SIG_BLOCK, &block, NULL);
    raise(SIGUSR1);
    hits = 0;
    FD_ZERO(&rf); FD_SET(p[0], &rf);
    struct timespec pts = {0, 10000000};
    errno = 0;
    r = pselect(p[0] + 1, &rf, NULL, NULL, &pts, &empty);
    printf("pselect unblocking pending: %d %s hits %d\n", r, errname(errno), hits);
    sigprocmask(SIG_UNBLOCK, &block, NULL);

    /* select on a socketpair and on regular files (always ready) */
    int sv[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    FD_ZERO(&rf); FD_ZERO(&wf);
    FD_SET(sv[0], &rf); FD_SET(sv[0], &wf);
    tv.tv_sec = 0; tv.tv_usec = 0;
    r = select(sv[0] + 1, &rf, &wf, NULL, &tv);
    printf("select socket: %d r %d w %d\n", r, FD_ISSET(sv[0], &rf), FD_ISSET(sv[0], &wf));
    close(sv[1]);
    FD_ZERO(&rf); FD_SET(sv[0], &rf);
    r = select(sv[0] + 1, &rf, NULL, NULL, &tv);
    printf("select socket peer closed: %d r %d\n", r, FD_ISSET(sv[0], &rf));
    close(sv[0]);
    int fd = open("/tests/poll_select", O_RDONLY);
    struct pollfd fp = {fd, POLLIN | POLLOUT, 0};
    r = poll(&fp, 1, 0);
    printf("poll regular file: %d revents %d\n", r, fp.revents);
    close(fd);
    fd = open("/dev/null", O_RDWR);
    fp.fd = fd;
    r = poll(&fp, 1, 0);
    printf("poll /dev/null: %d revents %d\n", r, fp.revents);
    close(fd);

    /* many fds */
    int fds[64][2], ready = 0;
    struct pollfd many[64];
    for (int i = 0; i < 64; i++) {
        pipe(fds[i]);
        many[i].fd = fds[i][0]; many[i].events = POLLIN;
        if (i % 3 == 0) write(fds[i][1], "m", 1);
    }
    r = poll(many, 64, 0);
    for (int i = 0; i < 64; i++) if (many[i].revents & POLLIN) ready++;
    printf("poll 64 pipes: %d ready %d\n", r, ready);
    FD_ZERO(&rf);
    int maxfd = 0;
    for (int i = 0; i < 64; i++) { FD_SET(fds[i][0], &rf); if (fds[i][0] > maxfd) maxfd = fds[i][0]; }
    tv.tv_sec = 0; tv.tv_usec = 0;
    r = select(maxfd + 1, &rf, NULL, NULL, &tv);
    printf("select 64 pipes: %d\n", r);
    return 0;
}
