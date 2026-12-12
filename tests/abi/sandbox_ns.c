#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <net/if.h>
#include <netinet/in.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>
#include "common.h"

static int write_str(const char *path, const char *s) {
    int fd = open(path, O_WRONLY);
    if (fd < 0) return -1;
    ssize_t n = write(fd, s, strlen(s));
    int e = errno;
    close(fd);
    errno = e;
    return n == (ssize_t)strlen(s) ? 0 : -1;
}

static volatile int trap_seen = 0;
static volatile int trap_errno = 0;
static volatile int trap_syscall = 0;
static volatile unsigned int trap_arch = 0;
static volatile int trap_ip_match = 0;
static volatile int trap_rax_match = 0;

static void sigsys_handler(int sig, siginfo_t *info, void *uctx) {
    ucontext_t *uc = (ucontext_t *)uctx;
    trap_seen = (sig == SIGSYS && info->si_code == SYS_SECCOMP);
    trap_errno = info->si_errno;
    trap_syscall = info->si_syscall;
    trap_arch = info->si_arch;
    trap_ip_match = (info->si_call_addr == (void *)uc->uc_mcontext.gregs[REG_RIP]);
    trap_rax_match = (info->si_syscall == (int)uc->uc_mcontext.gregs[REG_RAX]);
    // Spoof return value = 4242 via ucontext REG_RAX (Chromium broker pattern)
    uc->uc_mcontext.gregs[REG_RAX] = 4242;
}

static void test_seccomp(void) {
    printf("=== seccomp ===\n");
    // Probes Chromium runs before installing filters
    errno = 0;
    long r = prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, 0, 0, 0);
    printf("prctl NULL probe: r=%ld err=%s\n", r, errname(errno));
    errno = 0;
    r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC, NULL);
    printf("seccomp TSYNC NULL probe: r=%ld err=%s\n", r, errname(errno));

    uint32_t act = SECCOMP_RET_TRAP;
    printf("action avail TRAP: %ld\n", syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &act));

    pid_t pid = fork();
    if (pid == 0) {
        // Drop to unprivileged uid 1000 so EACCES without no_new_privs is tested
        if (setresgid(1000, 1000, 1000) != 0 || setresuid(1000, 1000, 1000) != 0) _exit(99);
        struct sock_filter allow_all[] = {
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        struct sock_fprog prog = { .len = 1, .filter = allow_all };
        errno = 0;
        long r1 = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
        printf("without nnp: r=%ld err=%s\n", r1, errname(errno));

        printf("get_nnp before: %d\n", prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0));
        printf("set_nnp: %d\n", prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0));
        printf("get_nnp after: %d\n", prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0));

        // Invalid BPF (no trailing RET) rejected with EINVAL
        struct sock_filter bad[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        };
        struct sock_fprog badp = { .len = 1, .filter = bad };
        errno = 0;
        long rb = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &badp);
        printf("bad bpf: r=%ld err=%s\n", rb, errname(errno));

        // Install filter:
        // - SYS_fchmod -> SECCOMP_RET_ERRNO | EPERM
        // - SYS_umask  -> SECCOMP_RET_TRAP | 7
        // - otherwise  -> SECCOMP_RET_ALLOW
        struct sock_filter flt[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, arch)),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_fchmod, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_umask, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP | 7),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        struct sock_fprog fp = { .len = sizeof(flt) / sizeof(flt[0]), .filter = flt };
        printf("install filter: %ld\n", syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &fp));
        printf("get_seccomp: %d\n", prctl(PR_GET_SECCOMP, 0, 0, 0, 0));

        // Chromium sanity check: fchmod(-1, 07777) -> EPERM (not EBADF)
        errno = 0;
        int fc = fchmod(-1, 07777);
        printf("fchmod(-1): r=%d err=%s\n", fc, errname(errno));

        // SIGSYS trap + ucontext REG_RAX return value spoofing
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_sigaction = sigsys_handler;
        sa.sa_flags = SA_SIGINFO | SA_NODEFER;
        sigaction(SIGSYS, &sa, NULL);
        long ur = syscall(SYS_umask, 022);
        printf("trap umask: r=%ld seen=%d data=%d nr_ok=%d arch_ok=%d ip_ok=%d rax_ok=%d\n",
               ur, trap_seen, trap_errno, trap_syscall == SYS_umask,
               trap_arch == AUDIT_ARCH_X86_64, trap_ip_match, trap_rax_match);

        // Stacked filter precedence: second filter allows fchmod, first denies -> EPERM still wins
        struct sock_filter flt2[] = {
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        struct sock_fprog fp2 = { .len = 1, .filter = flt2 };
        printf("stack allow filter: %ld\n", syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &fp2));
        errno = 0;
        fc = fchmod(-1, 07777);
        printf("stacked fchmod(-1): r=%d err=%s\n", fc, errname(errno));

        _exit(0);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    printf("seccomp child exit=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
}

static void *tsync_worker(void *arg) {
    int *pipes = (int *)arg;
    char c = 'R';
    if (write(pipes[1], &c, 1) != 1) return NULL;
    if (read(pipes[2], &c, 1) != 1) return NULL;
    errno = 0;
    int fc = fchmod(-1, 07777);
    printf("tsync thread fchmod(-1): r=%d err=%s\n", fc, errname(errno));
    return NULL;
}

#ifndef SECCOMP_FILTER_FLAG_TSYNC_ESRCH
#define SECCOMP_FILTER_FLAG_TSYNC_ESRCH (1UL << 4)
#endif

static void *tsync_diverge_worker(void *arg) {
    int *pipes = (int *)arg;
    prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    struct sock_filter flt[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_fchmod, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog fp = { .len = 4, .filter = flt };
    long r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &fp);
    char c = (r == 0) ? 'R' : 'E';
    if (write(pipes[1], &c, 1) != 1) return NULL;
    if (read(pipes[2], &c, 1) != 1) return NULL;
    errno = 0;
    int fc = fchmod(-1, 07777);
    printf("diverge worker fchmod(-1): r=%d err=%s\n", fc, errname(errno));
    return NULL;
}

static volatile int tsync_race_go = 0;
static volatile int tsync_race_stop = 0;

static void *tsync_race_caller(void *arg) {
    (void)arg;
    while (!__atomic_load_n(&tsync_race_go, __ATOMIC_ACQUIRE)) {}
    while (!__atomic_load_n(&tsync_race_stop, __ATOMIC_ACQUIRE)) {
        (void)fchmod(-1, 07777);
        (void)getpid();
    }
    return NULL;
}

static void *tsync_race_attacher(void *arg) {
    (void)arg;
    prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    struct sock_filter flt[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_fchmod, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog fp = { .len = 4, .filter = flt };
    while (!__atomic_load_n(&tsync_race_go, __ATOMIC_ACQUIRE)) {}
    for (int i = 0; i < 8; i++) {
        (void)syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &fp);
        (void)fchmod(-1, 07777);
    }
    // Own filter must still be active regardless of concurrent TSYNC outcomes.
    errno = 0;
    if (fchmod(-1, 07777) != -1 || errno != EPERM) _exit(71);
    return NULL;
}

static void test_seccomp_tsync(void) {
    pid_t pid = fork();
    if (pid == 0) {
        int p1[2], p2[2];
        pipe(p1); pipe(p2);
        int args[4] = { p1[0], p1[1], p2[0], p2[1] };
        pthread_t th;
        pthread_create(&th, NULL, tsync_worker, args);
        char c;
        read(p1[0], &c, 1);
        prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
        struct sock_filter flt[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_fchmod, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        struct sock_fprog fp = { .len = 4, .filter = flt };
        printf("tsync install: %ld\n", syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC, &fp));
        write(p2[1], "G", 1);
        pthread_join(th, NULL);
        _exit(0);
    }
    int st = 0;
    waitpid(pid, &st, 0);

    // Divergent sibling filter must cause TSYNC|TSYNC_ESRCH to fail with ESRCH
    // without overwriting the sibling's filter chain.
    pid = fork();
    if (pid == 0) {
        int p1[2], p2[2];
        pipe(p1); pipe(p2);
        int args[4] = { p1[0], p1[1], p2[0], p2[1] };
        pthread_t th;
        pthread_create(&th, NULL, tsync_diverge_worker, args);
        char c;
        read(p1[0], &c, 1);
        prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
        struct sock_filter flt[] = {
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        struct sock_fprog fp = { .len = 1, .filter = flt };
        errno = 0;
        long r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER,
                         SECCOMP_FILTER_FLAG_TSYNC | SECCOMP_FILTER_FLAG_TSYNC_ESRCH, &fp);
        printf("tsync divergent: r=%ld err=%s\n", r, errname(errno));
        write(p2[1], "G", 1);
        pthread_join(th, NULL);
        _exit(0);
    }
    waitpid(pid, &st, 0);

    // Concurrent TSYNC vs sibling attach_filter + slow-path syscall storm.
    pid = fork();
    if (pid == 0) {
        prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
        pthread_t c1, c2, att;
        __atomic_store_n(&tsync_race_go, 0, __ATOMIC_RELAXED);
        __atomic_store_n(&tsync_race_stop, 0, __ATOMIC_RELAXED);
        pthread_create(&c1, NULL, tsync_race_caller, NULL);
        pthread_create(&c2, NULL, tsync_race_caller, NULL);
        pthread_create(&att, NULL, tsync_race_attacher, NULL);
        struct sock_filter flt[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_fchmod, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        struct sock_fprog fp = { .len = 4, .filter = flt };
        __atomic_store_n(&tsync_race_go, 1, __ATOMIC_RELEASE);
        for (int i = 0; i < 8; i++) {
            long r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER,
                             SECCOMP_FILTER_FLAG_TSYNC | SECCOMP_FILTER_FLAG_TSYNC_ESRCH, &fp);
            if (r != 0 && errno != ESRCH) _exit(72);
        }
        pthread_join(att, NULL);
        __atomic_store_n(&tsync_race_stop, 1, __ATOMIC_RELEASE);
        pthread_join(c1, NULL);
        pthread_join(c2, NULL);
        _exit(0);
    }
    st = 0;
    waitpid(pid, &st, 0);
    printf("tsync concurrent stress: exit=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
}

static int chroot_helper(void *arg) {
    (void)arg;
    if (chroot("/proc/self/fdinfo") != 0) _exit(10);
    if (chdir("/") != 0) _exit(11);
    _exit(0);
}

static void test_user_pid_chroot_ipc(void) {
    printf("=== user_pid_chroot_ipc ===\n");
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_SEQPACKET, 0, sv) != 0) _exit(2);
    int one = 1;
    setsockopt(sv[0], SOL_SOCKET, SO_PASSCRED, &one, sizeof(one));

    // Fork an unprivileged parent (uid 1000) to run the full Chromium probe + sandbox sequence
    pid_t outer = fork();
    if (outer == 0) {
        if (setresgid(1000, 1000, 1000) != 0 || setresuid(1000, 1000, 1000) != 0) _exit(90);
        prctl(PR_SET_DUMPABLE, 1, 0, 0, 0);

        // 1. Check /proc/self/ns/{user,pid,net} stat succeeds
        struct stat st;
        printf("ns files exist: %d %d %d\n",
               stat("/proc/self/ns/user", &st) == 0,
               stat("/proc/self/ns/pid", &st) == 0,
               stat("/proc/self/ns/net", &st) == 0);

        // 2. Chromium CanCreateProcessInNewUserNS + NamespaceSandbox::LaunchProcess
        long child = syscall(SYS_clone, CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET | SIGCHLD, 0, 0, 0, 0);
        if (child < 0) {
            printf("clone user+pid+net FAIL %s\n", errname(errno));
            _exit(91);
        }
        if (child == 0) {
            close(sv[0]);
            // Verify PID 1 + PPID 0 inside new PidNs
            printf("in pidns: pid=%d ppid=%d\n", getpid(), getppid());

            // Verify unprivileged gid_map fails BEFORE setgroups="deny"
            errno = 0;
            int g_before = write_str("/proc/self/gid_map", "1000 1000 1\n");
            printf("gid_map before deny: r=%d err=%s\n", g_before, errname(errno));

            printf("setgroups deny: %d\n", write_str("/proc/self/setgroups", "deny"));
            printf("gid_map after deny: %d\n", write_str("/proc/self/gid_map", "1000 1000 1\n"));
            printf("uid_map: %d\n", write_str("/proc/self/uid_map", "1000 1000 1\n"));
            // Write-once check
            errno = 0;
            printf("uid_map second write: r=%d err=%s\n", write_str("/proc/self/uid_map", "1000 1000 1\n"), errname(errno));

            uid_t ru, eu, su;
            getresuid(&ru, &eu, &su);
            printf("mapped resuid: %u %u %u\n", ru, eu, su);

            // Verify NetNs isolation: lo starts DOWN -> ENETUNREACH
            int sk = socket(AF_INET, SOCK_DGRAM, 0);
            struct sockaddr_in dst = { .sin_family = AF_INET, .sin_port = htons(12345) };
            dst.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
            errno = 0;
            int cr = connect(sk, (struct sockaddr *)&dst, sizeof(dst));
            printf("netns lo down connect: r=%d err=%s\n", cr, errname(errno));
            struct ifreq ifr;
            memset(&ifr, 0, sizeof(ifr));
            strcpy(ifr.ifr_name, "lo");
            ifr.ifr_flags = IFF_UP | IFF_LOOPBACK | IFF_RUNNING;
            printf("netns lo up ioctl: %d\n", ioctl(sk, SIOCSIFFLAGS, &ifr));
            printf("netns lo up connect: %d\n", connect(sk, (struct sockaddr *)&dst, sizeof(dst)));
            close(sk);

            // Keep /proc fd open, then run Chromium's CLONE_FS chroot("/proc/self/fdinfo")
            int proc_fd = open("/proc", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
            struct stat pst;
            int t_ok = (fstatat(proc_fd, "self/task", &pst, 0) == 0 && pst.st_nlink == 3);
            printf("proc self/task single-threaded nlink==3: %d\n", t_ok);

            static char hstack[65536];
            pid_t hp = clone(chroot_helper, hstack + sizeof(hstack), CLONE_FS | CLONE_VM | CLONE_VFORK | SIGCHLD, NULL);
            int hst = 0;
            waitpid(hp, &hst, 0);
            printf("chroot helper exit: %d\n", WIFEXITED(hst) ? WEXITSTATUS(hst) : -1);
            errno = 0;
            printf("stat /proc in chroot: r=%d err=%s\n", stat("/proc", &st), errname(errno));
            close(proc_fd);

            // Drop all caps and verify capget == 0
            uint32_t hdr[2] = { 0x20080522, 0 };
            uint32_t dat[6] = { 0 };
            printf("capset drop all: %ld\n", syscall(SYS_capset, hdr, dat));
            syscall(SYS_capget, hdr, dat);
            printf("capget zero: %d\n", (dat[0] | dat[1] | dat[2] | dat[3] | dat[4] | dat[5]) == 0);

            // Send ping over SOCK_SEQPACKET so parent verifies SCM_CREDENTIALS PID translation
            const char msg[] = "PING";
            send(sv[1], msg, sizeof(msg), 0);
            close(sv[1]);
            _exit(0);
        }
        close(sv[1]);
        char buf[32];
        char cbuf[CMSG_SPACE(sizeof(struct ucred))];
        struct iovec iov = { .iov_base = buf, .iov_len = sizeof(buf) };
        struct msghdr mh;
        memset(&mh, 0, sizeof(mh));
        mh.msg_iov = &iov;
        mh.msg_iovlen = 1;
        mh.msg_control = cbuf;
        mh.msg_controllen = sizeof(cbuf);
        ssize_t n = recvmsg(sv[0], &mh, 0);
        pid_t cred_pid = -1;
        uid_t cred_uid = 99999;
        for (struct cmsghdr *cm = CMSG_FIRSTHDR(&mh); cm; cm = CMSG_NXTHDR(&mh, cm)) {
            if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_CREDENTIALS) {
                struct ucred *u = (struct ucred *)CMSG_DATA(cm);
                cred_pid = u->pid;
                cred_uid = u->uid;
            }
        }
        printf("scm_cred translated: n=%zd match_child=%d gt1=%d uid=%u\n",
               n, cred_pid == (pid_t)child, cred_pid > 1, cred_uid);
        close(sv[0]);
        int cst = 0;
        waitpid((pid_t)child, &cst, 0);
        printf("sandbox child exit=%d\n", WIFEXITED(cst) ? WEXITSTATUS(cst) : -1);
        _exit(0);
    }
    close(sv[0]);
    close(sv[1]);
    int ost = 0;
    waitpid(outer, &ost, 0);
}

static void test_unshare_pid_and_mnt(void) {
    printf("=== unshare_pid_mnt ===\n");
    pid_t p = fork();
    if (p == 0) {
        // unshare(CLONE_NEWPID): caller keeps own PID, first child becomes PID 1
        pid_t before = getpid();
        printf("unshare NEWPID: %d\n", unshare(CLONE_NEWPID));
        printf("caller pid unchanged: %d\n", getpid() == before);
        pid_t c = fork();
        if (c == 0) {
            printf("unshare child pid=%d ppid=%d\n", getpid(), getppid());
            // Spawn grandchild that sleeps; when PID 1 exits, kernel zaps it
            pid_t gc = fork();
            if (gc == 0) {
                for (;;) pause();
            }
            _exit(0);
        }
        int st = 0;
        waitpid(c, &st, 0);
        printf("pid1 child exit=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
        // After PID 1 exited, further fork into dead PidNs returns ENOMEM
        errno = 0;
        pid_t c2 = fork();
        if (c2 == 0) _exit(0);
        printf("fork dead pidns: r=%d err=%s\n", c2, errname(errno));
        _exit(0);
    }
    int st = 0;
    waitpid(p, &st, 0);

    // MountNs isolation: private tmpfs mount in child not visible in parent
    mkdir("/tmp/mnt_iso", 0755);
    pid_t m = fork();
    if (m == 0) {
        printf("unshare NEWNS: %d\n", unshare(CLONE_NEWNS));
        printf("mount private tmpfs: %d\n", mount("tmpfs", "/tmp/mnt_iso", "tmpfs", 0, NULL));
        int fd = open("/tmp/mnt_iso/secret", O_CREAT | O_WRONLY, 0644);
        if (fd >= 0) close(fd);
        struct stat st2;
        printf("child sees secret: %d\n", stat("/tmp/mnt_iso/secret", &st2) == 0);
        _exit(0);
    }
    waitpid(m, &st, 0);
    struct stat st3;
    errno = 0;
    printf("parent sees secret: r=%d err=%s\n", stat("/tmp/mnt_iso/secret", &st3), errname(errno));
    rmdir("/tmp/mnt_iso");
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    test_seccomp();
    test_seccomp_tsync();
    test_user_pid_chroot_ipc();
    test_unshare_pid_and_mnt();
    return 0;
}
