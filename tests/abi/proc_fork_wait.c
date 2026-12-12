/* Processes: fork, vfork, clone, wait/waitpid/waitid/wait4, exit codes,
 * signal deaths, orphans, process groups, sessions, getppid, rusage. */
#include "common.h"
#include <sched.h>
#include <signal.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <sys/syscall.h>

static int child_stack[16384];
static int clone_fn(void *arg) { _exit(*(int *)arg); }

int main(void) {
    int st;
    pid_t me = getpid();
    CHECK("getpid>0", me > 0);
    CHECK("gettid==getpid", syscall(SYS_gettid) == me);
    CHECK("getppid>0", getppid() > 0);

    /* exit codes */
    int codes[] = {0, 1, 7, 255, 256 + 3};
    for (int i = 0; i < 5; i++) {
        pid_t c = fork();
        if (c == 0) _exit(codes[i]);
        pid_t w = waitpid(c, &st, 0);
        printf("exit(%d): waited==child %d exited %d code %d\n", codes[i], w == c, WIFEXITED(st), WEXITSTATUS(st));
    }
    /* exit via return from main of a child through exit() runs atexit */
    pid_t c = fork();
    if (c == 0) { printf("child: ppid==parent %d\n", getppid() == me); exit(3); }
    waitpid(c, &st, 0);
    printf("exit(): code %d\n", WEXITSTATUS(st));

    /* killed by signals */
    int sigs[] = {SIGTERM, SIGKILL, SIGSEGV, SIGABRT, SIGUSR1};
    for (int i = 0; i < 5; i++) {
        c = fork();
        if (c == 0) {
            if (sigs[i] == SIGSEGV) *(volatile int *)0 = 1;
            if (sigs[i] == SIGABRT) abort();
            kill(getpid(), sigs[i]);
            for (;;) pause();
        }
        waitpid(c, &st, 0);
        printf("signal %d: signaled %d termsig %d exited %d\n", sigs[i], WIFSIGNALED(st), WTERMSIG(st), WIFEXITED(st));
    }

    /* fork memory isolation */
    int x = 10;
    c = fork();
    if (c == 0) { x = 99; _exit(x == 99 ? 0 : 1); }
    waitpid(c, &st, 0);
    printf("fork: child sees own copy %d, parent x=%d\n", WEXITSTATUS(st) == 0, x);

    /* vfork shares memory until exec/exit */
    volatile int shared = 1;
    c = vfork();
    if (c == 0) { shared = 2; _exit(5); }
    waitpid(c, &st, 0);
    printf("vfork: shared=%d code=%d\n", shared, WEXITSTATUS(st));

    /* clone with SIGCHLD */
    int arg = 42;
    c = clone(clone_fn, child_stack + 16384, SIGCHLD, &arg);
    CHECK("clone pid>0", c > 0);
    waitpid(c, &st, 0);
    printf("clone: code %d\n", WEXITSTATUS(st));
    /* clone without SIGCHLD needs __WCLONE */
    arg = 9;
    c = clone(clone_fn, child_stack + 16384, 0, &arg);
    errno = 0;
    pid_t w = waitpid(c, &st, WNOHANG);
    printf("clone no-sigchld: plain waitpid ret0or-1 %d\n", w <= 0);
    w = waitpid(c, &st, __WCLONE);
    printf("clone no-sigchld: __WCLONE ok %d code %d\n", w == c, WEXITSTATUS(st));

    /* waiting: ECHILD, WNOHANG */
    SYS("wait no children", wait(&st));
    SYS("waitpid not my child", waitpid(1, &st, 0));
    c = fork();
    if (c == 0) { usleep(30000); _exit(0); }
    printf("WNOHANG running: %d\n", (int)waitpid(c, &st, WNOHANG));
    printf("then blocking ok %d\n", waitpid(c, &st, 0) == c);
    SYS("waitpid bad options", waitpid(-1, &st, 0x100));

    /* wait(-1) collects several children; order independent */
    int sum = 0;
    for (int i = 1; i <= 5; i++) if (fork() == 0) _exit(i);
    for (int i = 0; i < 5; i++) { wait(&st); sum += WEXITSTATUS(st); }
    printf("wait any: sum of codes %d\n", sum);

    /* waitid */
    c = fork();
    if (c == 0) _exit(12);
    siginfo_t si;
    memset(&si, 0, sizeof si);
    SYS("waitid P_PID", waitid(P_PID, c, &si, WEXITED));
    printf("waitid: signo %d code==CLD_EXITED %d status %d pid match %d\n", si.si_signo, si.si_code == CLD_EXITED, si.si_status, si.si_pid == c);
    c = fork();
    if (c == 0) { kill(getpid(), SIGKILL); for (;;); }
    memset(&si, 0, sizeof si);
    waitid(P_ALL, 0, &si, WEXITED);
    printf("waitid killed: code==CLD_KILLED %d status %d\n", si.si_code == CLD_KILLED, si.si_status);
    /* WNOWAIT leaves the zombie */
    c = fork();
    if (c == 0) _exit(4);
    waitid(P_PID, c, &si, WEXITED | WNOWAIT);
    printf("WNOWAIT status %d\n", si.si_status);
    printf("still waitable %d\n", waitpid(c, &st, 0) == c && WEXITSTATUS(st) == 4);
    SYS("waitid no flags", waitid(P_ALL, 0, &si, 0));
    memset(&si, 0xff, sizeof si);
    c = fork();
    if (c == 0) { usleep(30000); _exit(0); }
    int r = waitid(P_PID, c, &si, WEXITED | WNOHANG);
    printf("waitid WNOHANG running: ret %d si_pid %d\n", r, si.si_pid);
    waitpid(c, &st, 0);

    /* wait4 with rusage */
    c = fork();
    if (c == 0) { volatile long s = 0; for (long i = 0; i < 1000000; i++) s += i; _exit(s == 0); }
    struct rusage ru;
    memset(&ru, 0xff, sizeof ru);
    printf("wait4 ok %d\n", wait4(c, &st, 0, &ru) == c);
    printf("wait4 rusage sane %d\n", ru.ru_utime.tv_sec >= 0 && ru.ru_utime.tv_usec >= 0 && ru.ru_utime.tv_usec < 1000000);
    struct rusage self;
    SYS("getrusage self", getrusage(RUSAGE_SELF, &self));
    SYS("getrusage children", getrusage(RUSAGE_CHILDREN, &self));
    SYS("getrusage bad", getrusage(42, &self));

    /* stopped/continued children */
    c = fork();
    if (c == 0) { for (;;) pause(); }
    kill(c, SIGSTOP);
    w = waitpid(c, &st, WUNTRACED);
    printf("WUNTRACED: stopped %d sig %d\n", WIFSTOPPED(st), WSTOPSIG(st));
    kill(c, SIGCONT);
    w = waitpid(c, &st, WCONTINUED);
    printf("WCONTINUED: continued %d\n", WIFCONTINUED(st));
    kill(c, SIGKILL);
    waitpid(c, &st, 0);
    printf("killed after cont: %d\n", WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL);

    /* orphan gets reparented (ppid changes away from the dead parent) */
    int p[2];
    pipe(p);
    c = fork();
    if (c == 0) {
        pid_t mid = getpid();
        if (fork() == 0) {
            close(p[0]);
            for (int i = 0; i < 200 && getppid() == mid; i++) usleep(2000);
            char ok = getppid() != mid ? 'y' : 'n';
            write(p[1], &ok, 1);
            _exit(0);
        }
        _exit(0);
    }
    close(p[1]);
    waitpid(c, &st, 0);
    char ok = '?';
    read(p[0], &ok, 1);
    close(p[0]);
    printf("orphan reparented: %c\n", ok);

    /* process groups and sessions */
    CHECK("getpgrp==getpgid(0)", getpgrp() == getpgid(0));
    CHECK("getsid(0)==getsid(me)", getsid(0) == getsid(me));
    c = fork();
    if (c == 0) {
        printf("child setpgid(0,0): %s\n", setpgid(0, 0) == 0 ? "OK" : errname(errno));
        printf("child pgid==pid %d\n", getpgrp() == getpid());
        pid_t s = setsid();
        printf("child setsid while group leader: %s\n", s < 0 ? errname(errno) : "OK");
        _exit(0);
    }
    waitpid(c, &st, 0);
    c = fork();
    if (c == 0) {
        pid_t s = setsid();
        printf("child setsid: ok %d sid==pid %d pgid==pid %d\n", s == getpid(), getsid(0) == getpid(), getpgrp() == getpid());
        printf("setsid again: %s\n", setsid() < 0 ? errname(errno) : "OK");
        printf("setpgid in new session leader: %s\n", setpgid(0, 0) < 0 ? errname(errno) : "OK");
        _exit(0);
    }
    waitpid(c, &st, 0);
    c = fork();
    if (c == 0) { for (;;) pause(); }
    SYS("parent setpgid(child,child)", setpgid(c, c));
    CHECK("getpgid(child)==child", getpgid(c) == c);
    SYS("kill(-pgrp)", kill(-c, SIGKILL));
    waitpid(c, &st, 0);
    printf("group kill: %d\n", WIFSIGNALED(st));
    SYS("setpgid bad pid", setpgid(999999, 0));
    SYS("setpgid negative pgid", setpgid(0, -1));
    SYS("getpgid bad", getpgid(999999));
    SYS("getsid bad", getsid(999999));
    SYS("kill bad pid", kill(999999, 0));
    SYS("kill bad sig", kill(me, 1000));
    SYS("kill self 0", kill(me, 0));

    /* many forks */
    int okc = 0;
    for (int i = 0; i < 50; i++) {
        c = fork();
        if (c == 0) _exit(i & 0x7f);
        if (waitpid(c, &st, 0) == c && WEXITSTATUS(st) == (i & 0x7f)) okc++;
    }
    printf("50 fork/wait: %d\n", okc);
    /* fork bomb-lite: 20 concurrent children */
    for (int i = 0; i < 20; i++) if (fork() == 0) { usleep(1000); _exit(1); }
    int n = 0;
    while (wait(&st) > 0) n += WEXITSTATUS(st);
    printf("20 concurrent: %d\n", n);

    /* priorities */
    errno = 0;
    int pr = getpriority(PRIO_PROCESS, 0);
    printf("getpriority: %d errno %s\n", pr, errname(errno));
    SYS("setpriority 5", setpriority(PRIO_PROCESS, 0, 5));
    printf("getpriority after: %d\n", getpriority(PRIO_PROCESS, 0));
    SYS("nice(1)", nice(1));
    return 0;
}
