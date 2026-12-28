/* Who may read, write or trace another process: the same user while the process
 * is dumpable, and root. It covers process_vm_readv/writev, get_robust_list, ptrace
 * and the /proc entries with the same check, and set-ID programs under a tracer. */
#include "common.h"
#include <fcntl.h>
#include <grp.h>
#include <sched.h>
#include <sys/auxv.h>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <signal.h>

static char marker = 'a';

static void become(int uid) {
    if (uid && (setgroups(0, NULL) || setgid(uid) || setuid(uid))) { perror("become"); _exit(1); }
}

static void trace(const char *name, int request, pid_t pid, int wake) {
    int status = 0;
    long r;
    SYS(name, r = ptrace(request, pid, 0, 0));
    if (r < 0) return;
    if (request == PTRACE_SEIZE) {
        SYS("  interrupt", ptrace(PTRACE_INTERRUPT, pid, 0, 0));
        write(wake, "r", 1);
    }
    waitpid(pid, &status, 0);
    CHECK("  stopped", WIFSTOPPED(status));
    SYS("  detach", ptrace(PTRACE_DETACH, pid, 0, 0));
}

static void visit(pid_t pid, int wake) {
    static const char *const files[] = { "maps", "environ", "fdinfo/0" };
    static const char *const links[] = { "exe", "cwd", "root", "fd/0", "ns/user" };
    struct iovec local = { &(char){0}, 1 }, remote = { &marker, 1 };
    char path[64], buf[256];
    void *list;
    size_t len;

    SYS("process_vm_readv", process_vm_readv(pid, &local, 1, &remote, 1, 0));
    CHECK("  read the marker", *(char *)local.iov_base == 'a');
    *(char *)local.iov_base = 'b';
    SYS("process_vm_writev", process_vm_writev(pid, &local, 1, &remote, 1, 0));
    SYS("get_robust_list", syscall(SYS_get_robust_list, pid, &list, &len));
    for (size_t i = 0; i < sizeof files / sizeof *files; i++) {
        snprintf(path, sizeof path, "/proc/%d/%s", pid, files[i]);
        int fd = open(path, O_RDONLY);
        errno = fd < 0 ? errno : 0;
        printf("open %s: %s\n", files[i], errname(errno));
        if (fd >= 0) close(fd);
    }
    for (size_t i = 0; i < sizeof links / sizeof *links; i++) {
        snprintf(path, sizeof path, "/proc/%d/%s", pid, links[i]);
        SYS(links[i], readlink(path, buf, sizeof buf));
    }
    snprintf(path, sizeof path, "/proc/%d/ns/user", pid);
    struct stat st;
    SYS("lstat ns/user", lstat(path, &st));
    SYS("stat ns/user", stat(path, &st));
    trace("attach", PTRACE_ATTACH, pid, wake);
    trace("seize", PTRACE_SEIZE, pid, wake);
}

/* `dumpable` below 0 leaves what the change of user made of it. */
static void scenario(const char *name, int owner, int caller, int dumpable, int own_namespace) {
    int ready[2], done[2], status;
    char c;
    printf("-- %s\n", name);
    if (pipe(ready) || pipe(done)) return;
    pid_t target = fork();
    if (target == 0) {
        close(done[1]);
        become(owner);
        if (own_namespace) SYS("unshare", unshare(CLONE_NEWUSER));
        if (dumpable >= 0) prctl(PR_SET_DUMPABLE, dumpable);
        printf("dumpable %d\n", prctl(PR_GET_DUMPABLE));
        /* where Yama restricts tracing, let any process try */
        prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0L, 0L, 0L);
        write(ready[1], "r", 1);
        do c = 0; while ((read(done[0], &c, 1) < 0 && errno == EINTR) || c == 'r');
        printf("marker %c\n", *(volatile char *)&marker);
        _exit(0);
    }
    read(ready[0], &c, 1);
    pid_t visitor = fork();
    if (visitor == 0) { become(caller); visit(target, done[1]); _exit(0); }
    waitpid(visitor, &status, 0);
    write(done[1], "d", 1);
    waitpid(target, &status, 0);
    close(ready[0]); close(ready[1]); close(done[0]); close(done[1]);
}

static void await(int fd) { char c; while (read(fd, &c, 1) < 0 && errno == EINTR) ; }

/* A file opened with access can be read after the access is lost, but shows no later program. */
static void open_files(const char *self) {
    static const char *const names[] = { "maps", "environ" };
    int ready[2], go[2], fds[2], status;
    char path[64], buf[64], in[16], out[16];
    printf("-- files opened before the access was lost\n");
    if (pipe(ready) || pipe(go)) return;
    pid_t visitor = fork();
    if (visitor == 0) {
        become(1700);
        pid_t target = fork();
        if (target == 0) {
            prctl(PR_SET_DUMPABLE, 1);
            write(ready[1], "r", 1);
            await(go[0]);
            prctl(PR_SET_DUMPABLE, 0);
            write(ready[1], "r", 1);
            await(go[0]);
            snprintf(in, sizeof in, "%d", go[0]);
            snprintf(out, sizeof out, "%d", ready[1]);
            execle(self, self, in, out, NULL, (char *[]){ "MARK=1", NULL });
            _exit(1);
        }
        await(ready[0]);
        for (int i = 0; i < 2; i++) {
            snprintf(path, sizeof path, "/proc/%d/%s", target, names[i]);
            SYS(names[i], fds[i] = open(path, O_RDONLY));
        }
        write(go[1], "g", 1);
        await(ready[0]);
        for (int i = 0; i < 2; i++) {
            snprintf(path, sizeof path, "/proc/%d/%s", target, names[i]);
            SYS("  open again", open(path, O_RDONLY));
            CHECK("  read the open one", pread(fds[i], buf, sizeof buf, 0) > 0);
        }
        write(go[1], "g", 1);
        await(ready[0]);
        for (int i = 0; i < 2; i++) printf("  read after exec: %zd\n", pread(fds[i], buf, sizeof buf, 0));
        write(go[1], "g", 1);
        waitpid(target, &status, 0);
        _exit(0);
    }
    waitpid(visitor, &status, 0);
    close(ready[0]); close(ready[1]); close(go[0]); close(go[1]);
}

/* A user starts a set-ID copy of this program, which says what it became. */
static void set_id(const char *name, const char *path, int traced) {
    int status = 0;
    printf("-- %s\n", name);
    pid_t visitor = fork();
    if (visitor == 0) {
        become(1700);
        pid_t child = fork();
        if (child == 0) {
            if (traced) { ptrace(PTRACE_TRACEME, 0, 0, 0); raise(SIGSTOP); }
            execl(path, path, "exec", NULL);
            _exit(1);
        }
        while (waitpid(child, &status, 0) == child && WIFSTOPPED(status)) ptrace(PTRACE_CONT, child, 0, 0);
        _exit(0);
    }
    waitpid(visitor, &status, 0);
}

static void set_id_programs(const char *self) {
    const char *path = "/tmp/process_access_set_id";
    char buf[4096];
    ssize_t n;
    int in = open(self, O_RDONLY), out = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0755);
    while ((n = read(in, buf, sizeof buf)) > 0) write(out, buf, (size_t)n);
    close(in);
    close(out);
    SYS("make set-ID", chmod(path, 06755));
    set_id("set-ID program", path, 0);
    set_id("set-ID program under a tracer", path, 1);
    unlink(path);
}

int main(int argc, char **argv) {
    int status = 0;
    if (argc == 3) { write(atoi(argv[2]), "r", 1); await(atoi(argv[1])); return 0; }
    if (argc == 2) {
        uid_t r, e, s;
        gid_t rg, eg, sg;
        getresuid(&r, &e, &s);
        getresgid(&rg, &eg, &sg);
        printf("after exec: uid %d %d %d, gid %d %d %d, dumpable %d, secure %d\n", r, e, s, rg, eg, sg,
               prctl(PR_GET_DUMPABLE), (int)getauxval(AT_SECURE));
        return 0;
    }
    scenario("another user", 1700, 1701, 1, 0);
    scenario("a user against root", 0, 1701, 1, 0);
    scenario("another user, target in its own user namespace", 1700, 1701, 1, 1);
    scenario("same user, not dumpable", 1700, 1700, 0, 0);
    scenario("same user, dumpable not set again after setuid", 1700, 1700, -1, 0);
    scenario("same user", 1700, 1700, 1, 0);
    scenario("root against a user, not dumpable", 1700, 0, 0, 0);
    scenario("root against a user in its own user namespace", 1700, 0, 1, 1);
    open_files(argv[0]);

    set_id_programs(argv[0]);

    printf("-- own child, traced through exec\n");
    become(1700);
    pid_t child = fork();
    if (child == 0) {
        SYS("traceme", ptrace(PTRACE_TRACEME, 0, 0, 0));
        raise(SIGSTOP);
        prctl(PR_SET_DUMPABLE, 0);
        execl(argv[0], argv[0], "exec", NULL);
        _exit(1);
    }
    long continued = 0;
    for (int i = 0; i < 2; i++) {
        waitpid(child, &status, 0);
        CHECK("stopped", WIFSTOPPED(status));
        continued |= ptrace(PTRACE_CONT, child, 0, 0); /* reported below: the child prints too */
    }
    waitpid(child, &status, 0);
    CHECK("continued", continued == 0);
    CHECK("exited", WIFEXITED(status) && WEXITSTATUS(status) == 0);
    return 0;
}
