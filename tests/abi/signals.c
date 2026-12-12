/* Signals: handlers, SA_SIGINFO, masks, pending, sigsuspend, sigtimedwait,
 * SA_RESTART vs EINTR, nested delivery, alarm, sigaltstack, SIGCHLD, queueing,
 * signalfd, default actions, inheritance across fork/exec. */
#include "common.h"
#include <signal.h>
#include <setjmp.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <fcntl.h>
#include <poll.h>

static volatile sig_atomic_t hits, last_sig, info_code, info_pid_ok, info_val, nested_depth, max_depth;
static void h(int s) { hits++; last_sig = s; }
static void hinfo(int s, siginfo_t *si, void *uc) {
    (void)uc; hits++; last_sig = s; info_code = si->si_code;
    info_pid_ok = si->si_pid == getpid(); info_val = si->si_value.sival_int;
}
static void hnest(int s) {
    nested_depth++;
    if (nested_depth > max_depth) max_depth = nested_depth;
    if (s == SIGUSR1) raise(SIGUSR2);
    nested_depth--;
}
static sigjmp_buf jb;
static void hsegv(int s) { (void)s; siglongjmp(jb, 1); }
static volatile char *alt_base; static volatile int on_alt;
static void halt(int s) {
    (void)s; char local; on_alt = (&local >= alt_base && &local < alt_base + SIGSTKSZ * 4);
    stack_t cur; sigaltstack(NULL, &cur); if (!(cur.ss_flags & SS_ONSTACK)) on_alt = -1;
}
static int order[8], norder;
static void hord(int s) { if (norder < 8) order[norder++] = s; }

int main(void) {
    struct sigaction sa, old;
    memset(&sa, 0, sizeof sa);

    /* basic handler */
    sa.sa_handler = h;
    SYS("sigaction USR1", sigaction(SIGUSR1, &sa, &old));
    printf("old handler was SIG_DFL %d\n", old.sa_handler == SIG_DFL);
    raise(SIGUSR1);
    printf("raise: hits %d sig %d\n", hits, last_sig);
    kill(getpid(), SIGUSR1);
    printf("kill self: hits %d\n", hits);
    syscall(SYS_tgkill, getpid(), syscall(SYS_gettid), SIGUSR1);
    printf("tgkill self: hits %d\n", hits);
    sigaction(SIGUSR1, NULL, &old);
    printf("query handler==h %d\n", old.sa_handler == h);

    /* invalid sigactions */
    SYS("sigaction KILL", sigaction(SIGKILL, &sa, NULL));
    SYS("sigaction STOP", sigaction(SIGSTOP, &sa, NULL));
    SYS("sigaction 0", sigaction(0, &sa, NULL));
    SYS("sigaction 65", syscall(SYS_rt_sigaction, 65, &sa, NULL, 8));
    SYS("rt_sigaction bad size", syscall(SYS_rt_sigaction, SIGUSR1, NULL, &old, 4));
    SYS("sigaction KILL query", sigaction(SIGKILL, NULL, &old));

    /* SA_SIGINFO */
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = hinfo;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR2, &sa, NULL);
    hits = 0;
    kill(getpid(), SIGUSR2);
    printf("siginfo kill: code==SI_USER %d pid ok %d\n", info_code == SI_USER, info_pid_ok);
    raise(SIGUSR2);
    printf("siginfo raise: code==SI_TKILL %d\n", info_code == SI_TKILL);
    sigqueue(getpid(), SIGUSR2, (union sigval){.sival_int = 1234});
    printf("sigqueue: code==SI_QUEUE %d val %d\n", info_code == SI_QUEUE, info_val);

    /* blocking and pending */
    sigset_t set, oset, pend;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    hits = 0;
    SYS("block USR1", sigprocmask(SIG_BLOCK, &set, &oset));
    raise(SIGUSR1);
    raise(SIGUSR1);
    printf("blocked: hits %d\n", hits);
    sigpending(&pend);
    printf("pending USR1 %d USR2 %d\n", sigismember(&pend, SIGUSR1), sigismember(&pend, SIGUSR2));
    sigprocmask(SIG_UNBLOCK, &set, NULL);
    printf("unblocked: standard signal coalesced, hits %d\n", hits);
    sigprocmask(SIG_SETMASK, NULL, &oset);
    printf("mask now has USR1 %d\n", sigismember(&oset, SIGUSR1));
    SYS("sigprocmask bad how", sigprocmask(99, &set, NULL));
    /* cannot block KILL/STOP */
    sigfillset(&set);
    sigprocmask(SIG_SETMASK, &set, NULL);
    sigprocmask(SIG_SETMASK, NULL, &oset);
    printf("fillset: KILL blocked %d STOP blocked %d TERM blocked %d\n", sigismember(&oset, SIGKILL), sigismember(&oset, SIGSTOP), sigismember(&oset, SIGTERM));
    sigemptyset(&set);
    sigprocmask(SIG_SETMASK, &set, NULL);

    /* realtime signals queue, delivered lowest first */
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = hord;
    sigaction(SIGRTMIN, &sa, NULL);
    sigaction(SIGRTMIN + 1, &sa, NULL);
    sigaction(SIGUSR1, &sa, NULL);
    sigfillset(&set);
    sigprocmask(SIG_BLOCK, &set, &oset);
    for (int i = 0; i < 3; i++) sigqueue(getpid(), SIGRTMIN + 1, (union sigval){0});
    sigqueue(getpid(), SIGRTMIN, (union sigval){0});
    raise(SIGUSR1);
    sigprocmask(SIG_SETMASK, &oset, NULL);
    printf("delivery order:");
    for (int i = 0; i < norder; i++) printf(" %d", order[i] >= SIGRTMIN ? 100 + order[i] - SIGRTMIN : order[i]);
    printf("\n");

    /* nested: USR2 raised inside USR1 handler; sa_mask and SA_NODEFER */
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = hnest;
    sigaction(SIGUSR1, &sa, NULL);
    sigaction(SIGUSR2, &sa, NULL);
    max_depth = 0;
    raise(SIGUSR1);
    printf("nested max depth %d\n", max_depth);
    sigaddset(&sa.sa_mask, SIGUSR2);
    sigaction(SIGUSR1, &sa, NULL);
    max_depth = 0;
    raise(SIGUSR1);
    printf("with sa_mask USR2 depth %d\n", max_depth);
    /* handler mask is restored after return */
    sigprocmask(SIG_SETMASK, NULL, &oset);
    printf("mask restored %d\n", !sigismember(&oset, SIGUSR1) && !sigismember(&oset, SIGUSR2));

    /* SA_RESETHAND */
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h;
    sa.sa_flags = SA_RESETHAND;
    sigaction(SIGUSR1, &sa, NULL);
    raise(SIGUSR1);
    sigaction(SIGUSR1, NULL, &old);
    printf("SA_RESETHAND: reset to DFL %d\n", old.sa_handler == SIG_DFL);

    /* SIG_IGN */
    signal(SIGUSR1, SIG_IGN);
    raise(SIGUSR1);
    printf("ignored: still alive\n");
    sigemptyset(&set); sigaddset(&set, SIGUSR1);
    sigprocmask(SIG_BLOCK, &set, NULL);
    raise(SIGUSR1);
    sigpending(&pend);
    printf("ignored+blocked pending %d\n", sigismember(&pend, SIGUSR1));
    sigprocmask(SIG_UNBLOCK, &set, NULL);

    /* SIGSEGV handler with siglongjmp */
    signal(SIGSEGV, hsegv);
    if (sigsetjmp(jb, 1) == 0) { *(volatile int *)8 = 1; printf("no fault?\n"); }
    else printf("SIGSEGV caught and longjmp'd\n");
    signal(SIGSEGV, SIG_DFL);

    /* sigsuspend */
    signal(SIGUSR1, h);
    sigprocmask(SIG_BLOCK, &set, NULL);
    hits = 0;
    pid_t c = fork();
    if (c == 0) { kill(getppid(), SIGUSR1); _exit(0); }
    sigset_t wait_mask; sigemptyset(&wait_mask);
    errno = 0;
    int r = sigsuspend(&wait_mask);
    printf("sigsuspend ret %d errno %s hits %d\n", r, errname(errno), hits);
    sigprocmask(SIG_SETMASK, NULL, &oset);
    printf("mask after sigsuspend has USR1 %d\n", sigismember(&oset, SIGUSR1));
    waitpid(c, NULL, 0);

    /* sigtimedwait / sigwaitinfo */
    raise(SIGUSR1);
    siginfo_t si;
    struct timespec ts = {0, 0};
    r = sigtimedwait(&set, &si, &ts);
    printf("sigtimedwait pending: sig %d code==SI_TKILL %d\n", r, si.si_code == SI_TKILL);
    ts.tv_nsec = 20000000;
    errno = 0;
    r = sigtimedwait(&set, &si, &ts);
    printf("sigtimedwait timeout: %d %s\n", r, errname(errno));
    raise(SIGUSR1);
    int sig = 0;
    sigwait(&set, &sig);
    printf("sigwait: %d\n", sig);
    sigprocmask(SIG_UNBLOCK, &set, NULL);

    /* EINTR vs SA_RESTART on a blocking pipe read */
    for (int restart = 0; restart < 2; restart++) {
        int p[2]; pipe(p);
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = h;
        sa.sa_flags = restart ? SA_RESTART : 0;
        sigaction(SIGALRM, &sa, NULL);
        c = fork();
        if (c == 0) { close(p[0]); usleep(80000); write(p[1], "x", 1); _exit(0); }
        close(p[1]);
        struct itimerval it = {{0, 0}, {0, 20000}};
        setitimer(ITIMER_REAL, &it, NULL);
        char ch;
        errno = 0;
        ssize_t n = read(p[0], &ch, 1);
        printf("read with %s: ret %ld errno %s\n", restart ? "SA_RESTART" : "no restart", (long)n, errname(errno));
        waitpid(c, NULL, 0);
        close(p[0]);
    }
    /* nanosleep is never restarted */
    sa.sa_flags = SA_RESTART;
    sigaction(SIGALRM, &sa, NULL);
    struct itimerval it = {{0, 0}, {0, 10000}};
    setitimer(ITIMER_REAL, &it, NULL);
    struct timespec req = {1, 0}, rem = {0, 0};
    errno = 0;
    r = nanosleep(&req, &rem);
    printf("nanosleep interrupted: %d %s rem>0 %d rem<1s %d\n", r, errname(errno), rem.tv_sec > 0 || rem.tv_nsec > 0, rem.tv_sec == 0);

    /* alarm */
    hits = 0;
    signal(SIGALRM, h);
    printf("alarm(5) prev %u\n", alarm(5));
    printf("alarm(0) prev>0 %d\n", alarm(0) > 0);
    printf("pause interrupted by itimer:");
    setitimer(ITIMER_REAL, &it, NULL);
    errno = 0;
    r = pause();
    printf(" %d %s hits %d\n", r, errname(errno), hits);
    struct itimerval cur;
    getitimer(ITIMER_REAL, &cur);
    printf("itimer disarmed %d\n", cur.it_value.tv_sec == 0 && cur.it_value.tv_usec == 0);
    /* periodic itimer */
    hits = 0;
    struct itimerval per = {{0, 5000}, {0, 5000}};
    setitimer(ITIMER_REAL, &per, NULL);
    while (hits < 3) pause();
    struct itimerval zero = {{0, 0}, {0, 0}};
    setitimer(ITIMER_REAL, &zero, NULL);
    printf("periodic itimer fired >=3: %d\n", hits >= 3);
    SYS("setitimer bad which", setitimer(5, &zero, NULL));

    /* sigaltstack */
    stack_t ss, oss;
    alt_base = malloc(SIGSTKSZ * 4);
    ss.ss_sp = (void *)alt_base; ss.ss_size = SIGSTKSZ * 4; ss.ss_flags = 0;
    SYS("sigaltstack", sigaltstack(&ss, &oss));
    printf("old altstack disabled %d\n", (oss.ss_flags & SS_DISABLE) != 0);
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = halt;
    sa.sa_flags = SA_ONSTACK;
    sigaction(SIGUSR1, &sa, NULL);
    raise(SIGUSR1);
    printf("handler ran on altstack %d\n", on_alt);
    ss.ss_size = 100;
    SYS("sigaltstack too small", sigaltstack(&ss, NULL));
    ss.ss_flags = 12345;
    ss.ss_size = SIGSTKSZ;
    SYS("sigaltstack bad flags", sigaltstack(&ss, NULL));
    ss.ss_flags = SS_DISABLE;
    SYS("sigaltstack disable", sigaltstack(&ss, NULL));

    /* SIGCHLD delivered on child exit; SA_NOCLDWAIT/SIG_IGN auto-reap */
    hits = 0;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = hinfo;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGCHLD, &sa, NULL);
    sigemptyset(&set); sigaddset(&set, SIGCHLD);
    sigprocmask(SIG_BLOCK, &set, NULL);
    c = fork();
    if (c == 0) _exit(3);
    sigemptyset(&wait_mask);
    while (hits == 0) sigsuspend(&wait_mask);
    printf("SIGCHLD: code==CLD_EXITED %d\n", info_code == CLD_EXITED);
    waitpid(c, NULL, 0);
    sigprocmask(SIG_UNBLOCK, &set, NULL);
    signal(SIGCHLD, SIG_IGN);
    c = fork();
    if (c == 0) _exit(0);
    errno = 0;
    r = waitpid(c, NULL, 0);
    printf("SIGCHLD ignored: waitpid %d %s\n", r, errname(errno));
    signal(SIGCHLD, SIG_DFL);

    /* inheritance: handlers kept across fork, reset across exec; mask kept */
    signal(SIGUSR1, h);
    signal(SIGUSR2, SIG_IGN);
    sigemptyset(&set); sigaddset(&set, SIGTERM);
    sigprocmask(SIG_BLOCK, &set, NULL);
    c = fork();
    if (c == 0) {
        struct sigaction q;
        sigaction(SIGUSR1, NULL, &q);
        printf("fork child: handler kept %d\n", q.sa_handler == h);
        execl("/bin/sh", "sh", "-c", "grep -E '^Sig(Blk|Ign)' /proc/self/status | cut -c1-6,15-", (char *)0);
        _exit(127);
    }
    waitpid(c, NULL, 0);
    sigprocmask(SIG_UNBLOCK, &set, NULL);
    signal(SIGUSR2, SIG_DFL);

    /* default actions: ignore for CHLD/URG/WINCH; stop/cont */
    raise(SIGCHLD); raise(SIGURG); raise(SIGWINCH);
    printf("default-ignored signals survived\n");
    c = fork();
    if (c == 0) { setpgid(0, 0); raise(SIGTSTP); _exit(9); }
    int st;
    waitpid(c, &st, WUNTRACED);
    printf("SIGTSTP stops: %d\n", WIFSTOPPED(st) && WSTOPSIG(st) == SIGTSTP);
    kill(c, SIGCONT);
    waitpid(c, &st, 0);
    printf("continued and exited %d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    /* SIGKILL to a stopped process */
    c = fork();
    if (c == 0) { for (;;) pause(); }
    kill(c, SIGSTOP);
    waitpid(c, &st, WUNTRACED);
    kill(c, SIGKILL);
    waitpid(c, &st, 0);
    printf("kill stopped: %d\n", WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL);

    /* signalfd */
    sigemptyset(&set); sigaddset(&set, SIGUSR1); sigaddset(&set, SIGUSR2);
    sigprocmask(SIG_BLOCK, &set, NULL);
    int sfd = signalfd(-1, &set, SFD_NONBLOCK | SFD_CLOEXEC);
    CHECK("signalfd ok", sfd >= 0);
    struct signalfd_siginfo fsi;
    errno = 0;
    { errno = 0; long v_ = read(sfd, &fsi, sizeof fsi); printf("signalfd empty: %ld %s\n", v_, errname(errno)); }
    sigqueue(getpid(), SIGUSR2, (union sigval){.sival_int = 77});
    raise(SIGUSR1);
    struct pollfd pfd = {sfd, POLLIN, 0};
    { int v_ = poll(&pfd, 1, 0); printf("signalfd poll: %d revents %d\n", v_, pfd.revents); }
    ssize_t n = read(sfd, &fsi, sizeof fsi);
    printf("signalfd read1: %ld signo %u\n", (long)n, fsi.ssi_signo);
    n = read(sfd, &fsi, sizeof fsi);
    printf("signalfd read2: %ld signo %u int %d code==SI_QUEUE %d\n", (long)n, fsi.ssi_signo, fsi.ssi_int, fsi.ssi_code == SI_QUEUE);
    errno = 0;
    { errno = 0; long v_ = read(sfd, &fsi, 10); printf("signalfd small buf: %ld %s\n", v_, errname(errno)); }
    printf("signalfd cloexec %d\n", (fcntl(sfd, F_GETFD) & FD_CLOEXEC) != 0);
    close(sfd);
    SYS("signalfd bad flags", signalfd(-1, &set, 0x1234));
    sigprocmask(SIG_UNBLOCK, &set, NULL);

    /* a handler that modifies errno must not leak it */
    signal(SIGUSR1, h);
    errno = 0;
    raise(SIGUSR1);
    printf("errno preserved %s\n", errname(errno));

    /* death by signal from handler-less default */
    c = fork();
    if (c == 0) { signal(SIGPIPE, SIG_DFL); int p[2]; pipe(p); close(p[0]); write(p[1], "x", 1); _exit(0); }
    waitpid(c, &st, 0);
    printf("SIGPIPE on write to closed pipe: %d\n", WIFSIGNALED(st) && WTERMSIG(st) == SIGPIPE);
    return 0;
}
