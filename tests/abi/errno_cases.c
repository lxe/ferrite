/* Error paths across many syscalls: ENOENT, EEXIST, ENOTDIR, EISDIR, EBADF,
 * EFAULT (bad user pointers, including kernel addresses), EINVAL, ENAMETOOLONG,
 * ESPIPE, ENOTEMPTY, EXDEV-free, ENOSYS for unknown syscalls, ESRCH, ECHILD,
 * EPERM, plus partial-fault behaviour for read/write. */
#include "common.h"
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/utsname.h>
#include <sys/wait.h>

#define KPTR ((void *)0xffff888000000000UL)
#define NC ((void *)0x7fff00000000UL) /* user range, unmapped (canonical) */

int main(int argc, char **argv) {
    if (argc < 1 || !argv[0]) return 3; /* guard against a bogus exec re-running us */
    char buf[64];
    struct stat st;
    mkdir("/tmp/ec", 0755);
    chdir("/tmp/ec");
    close(open("file", O_CREAT | O_WRONLY, 0644));
    mkdir("dir", 0755);
    close(open("dir/inner", O_CREAT | O_WRONLY, 0644));

    printf("-- ENOENT\n");
    SYS("open missing", open("missing", O_RDONLY));
    SYS("open missing dir component", open("nodir/x", O_CREAT | O_WRONLY, 0644));
    SYS("stat empty path", stat("", &st));
    SYS("chdir missing", chdir("missing"));
    SYS("unlink missing", unlink("missing"));
    SYS("rename missing", rename("missing", "x"));
    SYS("readlink missing", readlink("missing", buf, sizeof buf));
    SYS("execve missing", execve("/missing", (char *[]){"x", NULL}, NULL));
    SYS("truncate missing", truncate("missing", 0));
    SYS("chmod missing", chmod("missing", 0));
    SYS("mkdir missing parent", mkdir("a/b/c", 0755));
    SYS("link missing src", link("missing", "y"));
    SYS("symlink into missing dir", symlink("file", "nodir/l"));
    SYS("access missing", access("missing", F_OK));
    SYS("opendir-style open missing", open("missing", O_RDONLY | O_DIRECTORY));

    printf("-- EEXIST\n");
    SYS("mkdir existing", mkdir("dir", 0755));
    SYS("mkdir over file", mkdir("file", 0755));
    SYS("O_CREAT|O_EXCL", open("file", O_CREAT | O_EXCL | O_WRONLY, 0644));
    SYS("O_CREAT|O_EXCL dir", open("dir", O_CREAT | O_EXCL | O_RDONLY, 0644));
    SYS("symlink existing", symlink("x", "file"));
    SYS("link existing", link("file", "dir"));
    SYS("mkfifo existing", mkfifo("file", 0644));
    SYS("mknod existing", mknod("file", S_IFREG | 0644, 0));

    printf("-- ENOTDIR\n");
    SYS("open file/x", open("file/x", O_RDONLY));
    SYS("stat file/x", stat("file/x", &st));
    SYS("stat file/", stat("file/", &st));
    SYS("chdir file", chdir("file"));
    SYS("rmdir file", rmdir("file"));
    SYS("mkdir file/x", mkdir("file/x", 0755));
    SYS("O_DIRECTORY file", open("file", O_RDONLY | O_DIRECTORY));
    SYS("rename dir over file", rename("dir", "file"));
    SYS("openat file dirfd", openat(open("file", O_RDONLY), "x", O_RDONLY));

    printf("-- EISDIR\n");
    SYS("open dir O_WRONLY", open("dir", O_WRONLY));
    SYS("open dir O_RDWR", open("dir", O_RDWR));
    SYS("open dir O_CREAT", open("dir", O_CREAT | O_WRONLY, 0644));
    SYS("unlink dir", unlink("dir"));
    SYS("rename file over dir", rename("file", "dir"));
    int dfd = open("dir", O_RDONLY);
    SYS("read dir fd", read(dfd, buf, sizeof buf));
    SYS("write dir fd", write(dfd, buf, 1));
    SYS("ftruncate dir", ftruncate(dfd, 0));
    SYS("truncate dir", truncate("dir", 0));

    printf("-- ENOTEMPTY / EBUSY / EINVAL on dirs\n");
    SYS("rmdir nonempty", rmdir("dir"));
    SYS("rmdir .", rmdir("."));
    SYS("rmdir /", rmdir("/"));
    SYS("rename dir into own subdir", rename("dir", "dir/sub"));

    printf("-- EBADF\n");
    SYS("read -1", read(-1, buf, 1));
    SYS("write 999", write(999, buf, 1));
    SYS("close 999", close(999));
    SYS("fstat 999", fstat(999, &st));
    SYS("lseek 999", lseek(999, 0, SEEK_SET));
    SYS("dup 999", dup(999));
    SYS("fchdir 999", fchdir(999));
    SYS("fchmod 999", fchmod(999, 0644));
    SYS("ftruncate 999", ftruncate(999, 0));
    SYS("fsync 999", fsync(999));
    SYS("getdents 999", syscall(SYS_getdents64, 999, buf, sizeof buf));
    SYS("ioctl 999", ioctl(999, 0x5401, buf));
    SYS("mmap 999", mmap(NULL, 4096, PROT_READ, MAP_SHARED, 999, 0) == MAP_FAILED ? -1 : 0);
    SYS("epoll_ctl 999", epoll_ctl(999, EPOLL_CTL_ADD, 0, &(struct epoll_event){0}));
    SYS("fcntl 999", fcntl(999, F_GETFL));
    SYS("openat 999 relative", openat(999, "file", O_RDONLY));
    SYS("fstatat 999 relative", fstatat(999, "file", &st, 0));
    int ro = open("file", O_RDONLY);
    SYS("write on O_RDONLY", write(ro, "x", 1));
    SYS("ftruncate on O_RDONLY", ftruncate(ro, 0));
    int wo = open("file", O_WRONLY);
    SYS("read on O_WRONLY", read(wo, buf, 1));
    int pfd = open("file", O_PATH);
    SYS("read on O_PATH", read(pfd, buf, 1));
    SYS("fchmod on O_PATH", fchmod(pfd, 0644));
    SYS("fstat on O_PATH", fstat(pfd, &st));
    SYS("dup on O_PATH", dup(pfd));
    SYS("socket op on file (ENOTSOCK)", send(ro, "x", 1, 0));

    printf("-- EFAULT\n");
    SYS("read into NULL", read(open("/dev/zero", O_RDONLY), NULL, 10));
    SYS("read into kernel ptr", read(open("/dev/zero", O_RDONLY), KPTR, 10));
    SYS("read into unmapped", read(open("/dev/zero", O_RDONLY), NC, 10));
    SYS("write from NULL", write(wo, NULL, 10));
    SYS("write from kernel ptr", write(wo, KPTR, 10));
    SYS("write from unmapped", write(wo, NC, 10));
    SYS("open NULL path", open(NULL, O_RDONLY));
    SYS("open kernel path", open(KPTR, O_RDONLY));
    SYS("stat into kernel", syscall(SYS_stat, "file", KPTR));
    SYS("fstat into NULL", syscall(SYS_fstat, ro, NULL));
    SYS("uname NULL", uname(NULL));
    SYS("pipe kernel", pipe(KPTR));
    SYS("clock_gettime kernel", syscall(SYS_clock_gettime, CLOCK_REALTIME, KPTR));
    SYS("gettimeofday kernel", syscall(SYS_gettimeofday, KPTR, NULL));
    SYS("getcwd kernel", syscall(SYS_getcwd, KPTR, 100));
    SYS("readlink into kernel", readlink("/proc/self/exe", KPTR, 100));
    SYS("sigaction kernel", syscall(SYS_rt_sigaction, SIGUSR1, KPTR, NULL, 8));
    SYS("sigprocmask kernel", syscall(SYS_rt_sigprocmask, SIG_BLOCK, KPTR, NULL, 8));
    SYS("wait4 status kernel", ({ pid_t c = fork(); if (c == 0) _exit(0); long r = wait4(c, KPTR, 0, NULL); int e_ = errno; waitpid(c, NULL, 0); errno = e_; r; }));
    SYS("writev bad iov", writev(wo, KPTR, 1));
    SYS("writev iov base bad", writev(wo, (struct iovec[]){{KPTR, 4}}, 1));
    SYS("prlimit64 old into kernel", syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, NULL, KPTR));
    SYS("poll kernel", poll(KPTR, 1, 0));
    SYS("execve argv kernel", ({ pid_t c = fork(); if (c == 0) { execve("/tests/errno_cases", KPTR, NULL); _exit(errno == EFAULT ? 0 : 1); } int s_; waitpid(c, &s_, 0); errno = WEXITSTATUS(s_) == 0 ? EFAULT : EINVAL; -1; }));
    SYS("nanosleep kernel", syscall(SYS_nanosleep, KPTR, NULL));
    SYS("futex kernel", syscall(SYS_futex, KPTR, 0, 0, NULL, NULL, 0));
    SYS("getrandom NULL", syscall(SYS_getrandom, NULL, 8, 0));
    SYS("socketpair kernel", socketpair(AF_UNIX, SOCK_STREAM, 0, KPTR));
    /* partial: write from a buffer whose tail is unmapped */
    char *two = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memset(two, 'p', 4096);
    munmap(two + 4096, 4096);
    int tf = open("partial", O_CREAT | O_RDWR | O_TRUNC, 0644);
    errno = 0;
    long w = write(tf, two + 4000, 200);
    printf("write straddling unmapped page: %ld %s\n", w, errname(errno));
    lseek(tf, 0, SEEK_SET);
    write(tf, two, 4096);
    lseek(tf, 0, SEEK_SET);
    errno = 0;
    long r = read(tf, two + 4000, 200);
    printf("read straddling unmapped page: %ld %s\n", r, errname(errno));
    int pp[2]; pipe(pp);
    write(pp[1], two, 200);
    errno = 0;
    r = read(pp[0], two + 4000, 200);
    printf("pipe read straddling unmapped page: %ld %s\n", r, errname(errno));
    /* read-only memory as read() destination */
    char *rom = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    lseek(tf, 0, SEEK_SET);
    SYS("read into PROT_READ page", read(tf, rom, 10));

    printf("-- EINVAL\n");
    SYS("lseek bad whence", lseek(ro, 0, 7));
    SYS("lseek negative", lseek(ro, -1, SEEK_SET));
    SYS("open bad accmode 3 on file", open("file", 3));
    SYS("openat O_TMPFILE without dir write", open("/tmp/ec", O_TMPFILE | O_RDONLY, 0600));
    SYS("mmap len 0", mmap(NULL, 0, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == MAP_FAILED ? -1 : 0);
    SYS("munmap unaligned", munmap((void *)0x1001, 4096));
    SYS("kill bad signal", kill(getpid(), 65));
    SYS("sigaction SIGKILL", sigaction(SIGKILL, &(struct sigaction){.sa_handler = SIG_IGN}, NULL));
    SYS("dup3 same", dup3(ro, ro, 0));
    SYS("pipe2 bad flags", pipe2(pp, 0x12345));
    SYS("socket bad domain", socket(12345, SOCK_STREAM, 0));
    SYS("socket bad type", socket(AF_UNIX, 12345, 0));
    SYS("fcntl bad cmd", fcntl(ro, 12345));
    SYS("setrlimit cur>max", setrlimit(RLIMIT_NOFILE, &(struct rlimit){100, 50}));
    SYS("waitid bad idtype", waitid(99, 0, &(siginfo_t){0}, WEXITED));
    SYS("epoll_create1 bad flags", epoll_create1(0x12));
    SYS("clock_nanosleep bad ts", syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC, 0, &(struct timespec){0, -1}, NULL));
    SYS("readlink on non-link", readlink("file", buf, sizeof buf));
    SYS("readlink bufsiz 0", readlink("/proc/self/exe", buf, 0));
    SYS("ftruncate negative", ftruncate(wo, -5));
    SYS("ioctl FIONBIO bad ptr", ioctl(ro, 0x5421, NULL));
    SYS("getdents count 0", syscall(SYS_getdents64, dfd, buf, 0));
    SYS("prctl bad option", prctl(0x7ffffff, 0, 0, 0, 0));

    printf("-- ENAMETOOLONG\n");
    char longc[400];
    memset(longc, 'L', 300); longc[300] = 0;
    SYS("open 300-char component", open(longc, O_RDONLY));
    SYS("mkdir 300-char component", mkdir(longc, 0755));
    SYS("stat 300-char component", stat(longc, &st));
    char *lp = malloc(8000);
    for (int i = 0; i < 7999; i++) lp[i] = (i % 2) ? '/' : 'a';
    lp[7999] = 0;
    SYS("stat 8000-char path", stat(lp, &st));
    SYS("chdir 8000-char path", chdir(lp));

    printf("-- ESPIPE / ENXIO / ETXTBSY-free\n");
    SYS("lseek pipe", lseek(pp[0], 0, SEEK_SET));
    SYS("pwrite pipe", pwrite(pp[1], "x", 1, 0));
    SYS("pread pipe", pread(pp[0], buf, 1, 0));
    int tty = open("/dev/console", O_RDWR | O_NOCTTY);
    errno = 0;
    off_t lo = lseek(tty, 0, SEEK_CUR);
    printf("lseek console: %s\n", lo < 0 ? errname(errno) : "OK");

    printf("-- ESRCH / ECHILD / EPERM\n");
    SYS("kill missing pid", kill(4000000, 0));
    SYS("kill missing pgrp", kill(-4000000, SIGTERM));
    SYS("waitpid nonchild", waitpid(1, NULL, 0));
    SYS("wait none", wait(NULL));
    SYS("setpgid missing", setpgid(4000000, 0));
    SYS("tgkill missing", syscall(SYS_tgkill, getpid(), 4000000, 0));
    SYS("tgkill wrong tgid", syscall(SYS_tgkill, 4000000, getpid(), 0));
    /* target a root-owned child, not init: a kernel without the permission
     * check would otherwise kill the test runner */
    pid_t victim = fork();
    if (victim == 0) { for (;;) pause(); }
    pid_t c = fork();
    if (c == 0) {
        setuid(1000);
        printf("  nonroot kill root process: %s\n", kill(victim, SIGTERM) ? errname(errno) : "OK");
        printf("  nonroot open root-only file for write: %s\n", open("/tmp/ec/file", O_WRONLY) < 0 ? errname(errno) : "OK");
        printf("  nonroot chmod root file: %s\n", chmod("/tmp/ec/file", 0777) ? errname(errno) : "OK");
        printf("  nonroot chown: %s\n", chown("/tmp/ec/file", 1000, 1000) ? errname(errno) : "OK");
        printf("  nonroot create in root dir 0755: %s\n", open("/tmp/ec/new", O_CREAT | O_WRONLY, 0644) < 0 ? errname(errno) : "OK");
        printf("  nonroot unlink in root dir: %s\n", unlink("/tmp/ec/file") ? errname(errno) : "OK");
        printf("  nonroot mknod chr: %s\n", mknod("/tmp/x", S_IFCHR | 0600, 0x103) ? errname(errno) : "OK");
        printf("  nonroot setrlimit raise max: %s\n", setrlimit(RLIMIT_NOFILE, &(struct rlimit){1 << 20, 1 << 20}) ? errname(errno) : "OK");
        printf("  nonroot settime: %s\n", clock_settime(CLOCK_REALTIME, &(struct timespec){1, 0}) ? errname(errno) : "OK");
        printf("  nonroot access W_OK on 0644 root file: %s\n", access("/tmp/ec/file", W_OK) ? errname(errno) : "OK");
        printf("  nonroot exec mode-0644 file: ");
        execve("/tmp/ec/file", (char *[]){"x", NULL}, NULL);
        printf("%s\n", errname(errno));
        _exit(0);
    }
    waitpid(c, NULL, 0);
    kill(victim, SIGKILL);
    int vst;
    waitpid(victim, &vst, 0);
    printf("  root process survived nonroot kill: %d\n", WIFSIGNALED(vst) && WTERMSIG(vst) == SIGKILL);
    /* sticky /tmp: non-owner can't delete others' files */
    chmod("/tmp/ec", 01777);
    close(open("/tmp/ec/rootfile", O_CREAT | O_WRONLY, 0666));
    c = fork();
    if (c == 0) {
        setuid(1000);
        printf("  sticky dir: nonroot unlink root's file: %s\n", unlink("/tmp/ec/rootfile") ? errname(errno) : "OK");
        int f = open("/tmp/ec/userfile", O_CREAT | O_WRONLY, 0644);
        printf("  sticky dir: nonroot create own file: %s\n", f < 0 ? errname(errno) : "OK");
        printf("  sticky dir: nonroot unlink own file: %s\n", unlink("/tmp/ec/userfile") ? errname(errno) : "OK");
        _exit(0);
    }
    waitpid(c, NULL, 0);

    printf("-- ENOSYS\n");
    SYS("syscall 500", syscall(500));
    SYS("syscall 1000", syscall(1000));
    SYS("syscall -1", syscall(-1));
    return 0;
}
