/* System info: uname (no release/version printed), sethostname/
 * setdomainname, sysinfo, sysconf, getrlimit/prlimit defaults, credentials
 * (getuid family, setuid as root, groups), prctl basics, getcpu, sched
 * affinity, getrandom. */
#include "common.h"
#include <fcntl.h>
#include <sched.h>
#include <sys/prctl.h>
#include <sys/random.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <grp.h>

int main(void) {
    struct utsname u;
    SYS("uname", uname(&u));
    printf("sysname %s\n", u.sysname);
    printf("machine %s\n", u.machine);
    printf("release non-empty %d version non-empty %d\n", u.release[0] != 0, u.version[0] != 0);
    printf("release starts with digit %d\n", u.release[0] >= '0' && u.release[0] <= '9');
    printf("initial nodename non-empty %d domainname %s\n", u.nodename[0] != 0, u.domainname);
    SYS("uname EFAULT", uname(BADPTR));
    SYS("sethostname", sethostname("ferrite-test", 12));
    uname(&u);
    printf("nodename now %s\n", u.nodename);
    char hn[80];
    gethostname(hn, sizeof hn);
    printf("gethostname %s\n", hn);
    SYS("sethostname too long", sethostname("x", 100));
    SYS("setdomainname", setdomainname("example", 7));
    uname(&u);
    printf("domainname now %s\n", u.domainname);
    sethostname("(none)", 6);
    setdomainname("(none)", 6);

    struct sysinfo si;
    SYS("sysinfo", sysinfo(&si));
    printf("uptime>0 %d totalram>freeram %d mem_unit %u procs>0 %d\n", si.uptime > 0, si.totalram > si.freeram, si.mem_unit, si.procs > 0);
    printf("totalram between 512MB and 1GB %d\n", (unsigned long long)si.totalram * si.mem_unit > 512ULL << 20 && (unsigned long long)si.totalram * si.mem_unit <= 1ULL << 30);
    printf("totalswap %lu\n", si.totalswap);

    printf("nprocs conf %ld onln %ld\n", sysconf(_SC_NPROCESSORS_CONF), sysconf(_SC_NPROCESSORS_ONLN));
    printf("pagesize %ld\n", sysconf(_SC_PAGESIZE));
    printf("phys pages>0 %d\n", sysconf(_SC_PHYS_PAGES) > 0);
    printf("open max %ld\n", sysconf(_SC_OPEN_MAX));
    printf("arg max>=128K %d\n", sysconf(_SC_ARG_MAX) >= 131072);
    printf("child max>0 %d\n", sysconf(_SC_CHILD_MAX) > 0);

    /* default rlimits */
    struct { int r; const char *n; } rls[] = {{RLIMIT_CPU, "CPU"}, {RLIMIT_FSIZE, "FSIZE"}, {RLIMIT_DATA, "DATA"}, {RLIMIT_STACK, "STACK"},
        {RLIMIT_CORE, "CORE"}, {RLIMIT_NOFILE, "NOFILE"}, {RLIMIT_AS, "AS"}, {RLIMIT_MEMLOCK, "MEMLOCK"}, {RLIMIT_NICE, "NICE"}, {RLIMIT_RTPRIO, "RTPRIO"}};
    for (unsigned i = 0; i < sizeof rls / sizeof *rls; i++) {
        struct rlimit rl;
        getrlimit(rls[i].r, &rl);
        printf("rlimit %s cur %s max %s\n", rls[i].n,
               rl.rlim_cur == RLIM_INFINITY ? "inf" : (snprintf(hn, sizeof hn, "%llu", (unsigned long long)rl.rlim_cur), hn),
               rl.rlim_max == RLIM_INFINITY ? "inf" : (snprintf(hn + 40, 40, "%llu", (unsigned long long)rl.rlim_max), hn + 40));
    }
    struct rlimit rl;
    SYS("getrlimit bad", getrlimit(99, &rl));
    struct rlimit nw = {1 << 20, RLIM_INFINITY}, old;
    SYS("prlimit set STACK", prlimit(0, RLIMIT_STACK, &nw, &old));
    getrlimit(RLIMIT_STACK, &rl);
    printf("stack cur now %llu\n", (unsigned long long)rl.rlim_cur);
    setrlimit(RLIMIT_STACK, &old);
    SYS("prlimit other pid missing", prlimit(999999, RLIMIT_STACK, NULL, &old));
    /* RLIMIT_FSIZE -> SIGXFSZ / EFBIG */
    pid_t c = fork();
    if (c == 0) {
        signal(SIGXFSZ, SIG_IGN);
        struct rlimit fl = {10, 10};
        setrlimit(RLIMIT_FSIZE, &fl);
        int fd = creat("/tmp/fsize", 0644);
        long w = write(fd, "0123456789abcdef", 16);
        printf("FSIZE write partial %ld\n", w);
        errno = 0;
        w = write(fd, "x", 1);
        printf("FSIZE write at limit %ld %s\n", w, errname(errno));
        _exit(0);
    }
    waitpid(c, NULL, 0);

    /* credentials */
    printf("uid %d euid %d gid %d egid %d\n", getuid(), geteuid(), getgid(), getegid());
    uid_t ru, eu, su;
    getresuid(&ru, &eu, &su);
    printf("resuid %d %d %d\n", ru, eu, su);
    gid_t gl[32];
    int ng = getgroups(32, gl);
    printf("getgroups %d\n", ng);
    SYS("setgroups", setgroups(2, (gid_t[]){5, 6}));
    ng = getgroups(32, gl);
    printf("getgroups after %d: %d %d\n", ng, gl[0], gl[1]);
    SYS("getgroups too small", getgroups(1, gl));
    c = fork();
    if (c == 0) {
        printf("child setgid(100): %s\n", setgid(100) ? errname(errno) : "OK");
        printf("child setuid(1000): %s\n", setuid(1000) ? errname(errno) : "OK");
        printf("child after: uid %d euid %d gid %d\n", getuid(), geteuid(), getgid());
        getresuid(&ru, &eu, &su);
        printf("child resuid %d %d %d\n", ru, eu, su);
        printf("child setuid(0) back: %s\n", setuid(0) ? errname(errno) : "OK");
        printf("child kill(1,0) as non-root: %s\n", kill(1, 0) ? errname(errno) : "OK");
        printf("child sethostname as non-root: %s\n", sethostname("x", 1) ? errname(errno) : "OK");
        printf("child setgroups as non-root: %s\n", setgroups(0, NULL) ? errname(errno) : "OK");
        _exit(0);
    }
    waitpid(c, NULL, 0);
    c = fork();
    if (c == 0) {
        printf("child seteuid(1000): %s\n", seteuid(1000) ? errname(errno) : "OK");
        printf("child uid %d euid %d\n", getuid(), geteuid());
        printf("child seteuid(0) back: %s\n", seteuid(0) ? errname(errno) : "OK");
        printf("child setresuid(1,2,3): %s\n", setresuid(1, 2, 3) ? errname(errno) : "OK");
        getresuid(&ru, &eu, &su);
        printf("child resuid %d %d %d\n", ru, eu, su);
        printf("child setreuid(-1,3): %s\n", setreuid(-1, 3) ? errname(errno) : "OK");
        printf("child euid %d\n", geteuid());
        printf("child setreuid(-1,9): %s\n", setreuid(-1, 9) ? errname(errno) : "OK");
        _exit(0);
    }
    waitpid(c, NULL, 0);

    /* prctl */
    char name[17] = {0};
    prctl(PR_SET_NAME, "abcdefghijklmnopqrstuvwxyz");
    prctl(PR_GET_NAME, name);
    printf("PR_SET_NAME truncates to 15: %s\n", name);
    printf("PR_GET_DUMPABLE %d\n", prctl(PR_GET_DUMPABLE));
    SYS("PR_SET_PDEATHSIG", prctl(PR_SET_PDEATHSIG, SIGUSR1));
    int sig = 0;
    prctl(PR_GET_PDEATHSIG, &sig);
    printf("PR_GET_PDEATHSIG %d\n", sig);
    prctl(PR_SET_PDEATHSIG, 0);
    SYS("prctl bad option", prctl(0x7fffffff));
    printf("PR_GET_NO_NEW_PRIVS %d\n", prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0));
    /* pdeathsig fires when parent dies */
    int p[2];
    pipe(p);
    c = fork();
    if (c == 0) {
        if (fork() == 0) {
            prctl(PR_SET_PDEATHSIG, SIGKILL);
            write(p[1], "r", 1);
            for (;;) pause();
        }
        char x; read(p[0], &x, 1);
        _exit(0);
    }
    waitpid(c, NULL, 0);
    printf("pdeathsig child cleaned up (no hang)\n");
    SYS("PR_SET_CHILD_SUBREAPER", prctl(PR_SET_CHILD_SUBREAPER, 1));
    c = fork();
    if (c == 0) { if (fork() == 0) { usleep(10000); _exit(5); } _exit(0); }
    waitpid(c, NULL, 0);
    int st;
    pid_t g = wait(&st);
    printf("subreaper adopts grandchild %d code %d\n", g > 0, WEXITSTATUS(st));
    prctl(PR_SET_CHILD_SUBREAPER, 0);

    /* cpu / affinity / scheduler */
    unsigned cpu = 99, node = 99;
    SYS("getcpu", syscall(SYS_getcpu, &cpu, &node, NULL));
    printf("cpu %u node %u\n", cpu, node);
    printf("sched_getcpu %d\n", sched_getcpu());
    cpu_set_t cs;
    CPU_ZERO(&cs);
    SYS("sched_getaffinity", sched_getaffinity(0, sizeof cs, &cs));
    printf("affinity count %d cpu0 %d\n", CPU_COUNT(&cs), CPU_ISSET(0, &cs) != 0);
    SYS("sched_setaffinity cpu0", sched_setaffinity(0, sizeof cs, &cs));
    CPU_ZERO(&cs);
    CPU_SET(5, &cs);
    SYS("sched_setaffinity offline cpu", sched_setaffinity(0, sizeof cs, &cs));
    printf("sched_getscheduler %ld\n", syscall(SYS_sched_getscheduler, 0));
    struct sched_param sp = {0};
    SYS("sched_getparam", syscall(SYS_sched_getparam, 0, &sp));
    printf("priority %d\n", sp.sched_priority);
    printf("prio max FIFO %d min FIFO %d max OTHER %d\n", sched_get_priority_max(SCHED_FIFO), sched_get_priority_min(SCHED_FIFO), sched_get_priority_max(SCHED_OTHER));
    SYS("sched_yield", sched_yield());
    struct timespec rr;
    SYS("sched_rr_get_interval", sched_rr_get_interval(0, &rr));

    /* getrandom */
    unsigned char rb[64], rb2[64];
    SYSV("getrandom 64", getrandom(rb, 64, 0));
    getrandom(rb2, 64, 0);
    printf("two draws differ %d\n", memcmp(rb, rb2, 64) != 0);
    SYSV("getrandom NONBLOCK", getrandom(rb, 16, GRND_NONBLOCK));
    SYS("getrandom bad flags", getrandom(rb, 16, 0x100));
    SYS("getrandom EFAULT", syscall(SYS_getrandom, BADPTR, 16, 0));
    SYSV("getrandom 0 bytes", getrandom(rb, 0, 0));
    return 0;
}
