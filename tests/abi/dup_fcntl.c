/* dup/dup2/dup3, fcntl F_DUPFD(_CLOEXEC), F_GETFD/SETFD, F_GETFL/SETFL,
 * shared offsets, record locks (F_SETLK/F_GETLK/OFD), flock, close_range,
 * RLIMIT_NOFILE. */
#include "common.h"
#include <fcntl.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>

int main(void) {
    int fd = open("/tmp/dupf", O_CREAT | O_RDWR | O_TRUNC, 0644);
    write(fd, "0123456789", 10);

    /* dup shares offset and status flags but not FD_CLOEXEC */
    int d = dup(fd);
    CHECK("dup new fd", d > fd);
    lseek(fd, 3, SEEK_SET);
    SYSV("dup shares offset", lseek(d, 0, SEEK_CUR));
    fcntl(fd, F_SETFD, FD_CLOEXEC);
    printf("dup cloexec independent: orig %d dup %d\n", fcntl(fd, F_GETFD), fcntl(d, F_GETFD));
    fcntl(d, F_SETFL, O_APPEND);
    printf("status flags shared: %d\n", (fcntl(fd, F_GETFL) & O_APPEND) != 0);
    fcntl(d, F_SETFL, 0);
    /* a separate open() does not share offset */
    int o = open("/tmp/dupf", O_RDONLY);
    SYSV("separate open offset", lseek(o, 0, SEEK_CUR));
    close(o);

    /* dup2 */
    SYSV("dup2 to 50", dup2(fd, 50));
    printf("dup2 clears cloexec %d\n", fcntl(50, F_GETFD));
    SYSV("dup2 same fd", dup2(fd, fd));
    SYS("dup2 bad old", dup2(999, 51));
    SYS("dup2 bad new", dup2(fd, -1));
    SYS("dup2 huge new", dup2(fd, 1 << 20));
    int p[2];
    pipe(p);
    dup2(p[0], 50); /* closes the old 50 silently */
    struct stat st;
    fstat(50, &st);
    printf("dup2 replaced target: is fifo %d\n", S_ISFIFO(st.st_mode));
    close(50);
    /* dup3 */
    SYSV("dup3 cloexec", dup3(fd, 52, O_CLOEXEC));
    printf("dup3 cloexec flag %d\n", fcntl(52, F_GETFD));
    SYS("dup3 same fd", dup3(fd, fd, 0));
    SYS("dup3 bad flags", dup3(fd, 53, 0x1));
    close(52);
    SYS("dup bad", dup(-1));

    /* F_DUPFD */
    SYSV("F_DUPFD >=100", fcntl(fd, F_DUPFD, 100));
    SYSV("F_DUPFD >=100 again", fcntl(fd, F_DUPFD, 100));
    int c2 = fcntl(fd, F_DUPFD_CLOEXEC, 200);
    printf("F_DUPFD_CLOEXEC %d flag %d\n", c2, fcntl(c2, F_GETFD));
    SYS("F_DUPFD negative", fcntl(fd, F_DUPFD, -1));
    SYS("F_DUPFD too big", fcntl(fd, F_DUPFD, 1 << 20));
    close(100); close(101); close(200);

    /* F_GETFL access modes */
    int r = open("/tmp/dupf", O_RDONLY), w = open("/tmp/dupf", O_WRONLY), rw = open("/tmp/dupf", O_RDWR | O_APPEND | O_NONBLOCK);
    printf("accmode r %d w %d rw %d\n", fcntl(r, F_GETFL) & O_ACCMODE, fcntl(w, F_GETFL) & O_ACCMODE, fcntl(rw, F_GETFL) & O_ACCMODE);
    printf("rw flags append %d nonblock %d\n", (fcntl(rw, F_GETFL) & O_APPEND) != 0, (fcntl(rw, F_GETFL) & O_NONBLOCK) != 0);
    /* F_SETFL can't change access mode */
    fcntl(r, F_SETFL, O_RDWR);
    printf("SETFL can't change accmode: %d\n", fcntl(r, F_GETFL) & O_ACCMODE);
    printf("O_LARGEFILE reported %d\n", (fcntl(r, F_GETFL) & 0100000) != 0);
    SYS("fcntl bad cmd", fcntl(r, 9999));
    SYS("fcntl bad fd", fcntl(999, F_GETFD));
    close(r); close(w); close(rw);

    /* POSIX record locks: conflict seen from another process */
    struct flock fl = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 5};
    SYS("F_SETLK write lock", fcntl(fd, F_SETLK, &fl));
    pid_t c = fork();
    if (c == 0) {
        int f2 = open("/tmp/dupf", O_RDWR);
        struct flock q = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 2, .l_len = 1};
        errno = 0;
        int rr = fcntl(f2, F_SETLK, &q);
        printf("child: conflicting F_SETLK %d %s\n", rr, errname(errno));
        q.l_type = F_WRLCK; q.l_start = 0; q.l_len = 10;
        fcntl(f2, F_GETLK, &q);
        printf("child: F_GETLK type==WRLCK %d start %ld len %ld pid==parent %d\n", q.l_type == F_WRLCK, (long)q.l_start, (long)q.l_len, q.l_pid == getppid());
        q.l_type = F_WRLCK; q.l_start = 6; q.l_len = 2;
        printf("child: non-overlapping F_SETLK %d\n", fcntl(f2, F_SETLK, &q));
        q.l_type = F_RDLCK; q.l_start = 5; q.l_len = 1;
        fcntl(f2, F_GETLK, &q);
        printf("child: F_GETLK free range type==UNLCK %d\n", q.l_type == F_UNLCK);
        _exit(0);
    }
    waitpid(c, NULL, 0);
    fl.l_type = F_UNLCK;
    SYS("F_SETLK unlock", fcntl(fd, F_SETLK, &fl));
    fl.l_type = 99;
    SYS("F_SETLK bad type", fcntl(fd, F_SETLK, &fl));
    /* closing any fd to the file drops POSIX locks */
    fl.l_type = F_WRLCK; fl.l_len = 0;
    fcntl(fd, F_SETLK, &fl);
    int tmp = open("/tmp/dupf", O_RDONLY);
    close(tmp);
    c = fork();
    if (c == 0) {
        int f2 = open("/tmp/dupf", O_RDWR);
        struct flock q = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 0};
        printf("child: lock after parent closed another fd: %d\n", fcntl(f2, F_SETLK, &q));
        _exit(0);
    }
    waitpid(c, NULL, 0);
    /* blocking F_SETLKW waits for release */
    fl.l_type = F_WRLCK;
    fcntl(fd, F_SETLK, &fl);
    int pp[2];
    pipe(pp);
    c = fork();
    if (c == 0) {
        int f2 = open("/tmp/dupf", O_RDWR);
        struct flock q = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 0};
        write(pp[1], "s", 1);
        int rr = fcntl(f2, F_SETLKW, &q);
        printf("child: F_SETLKW acquired after release %d\n", rr);
        _exit(0);
    }
    char ch;
    read(pp[0], &ch, 1);
    usleep(20000);
    fl.l_type = F_UNLCK;
    fcntl(fd, F_SETLK, &fl);
    waitpid(c, NULL, 0);

    /* OFD locks conflict even within one process */
    int a = open("/tmp/dupf", O_RDWR), b = open("/tmp/dupf", O_RDWR);
    struct flock ofl = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 1, .l_pid = 0};
    SYS("OFD lock a", fcntl(a, F_OFD_SETLK, &ofl));
    SYS("OFD lock b conflicts", fcntl(b, F_OFD_SETLK, &ofl));
    close(a); close(b);

    /* flock */
    a = open("/tmp/dupf", O_RDONLY); b = open("/tmp/dupf", O_RDONLY);
    SYS("flock EX a", flock(a, LOCK_EX));
    SYS("flock EX|NB b", flock(b, LOCK_EX | LOCK_NB));
    SYS("flock SH|NB b", flock(b, LOCK_SH | LOCK_NB));
    SYS("flock UN a", flock(a, LOCK_UN));
    SYS("flock SH a", flock(a, LOCK_SH));
    SYS("flock SH|NB b now", flock(b, LOCK_SH | LOCK_NB));
    SYS("flock upgrade EX|NB b blocked by a", flock(b, LOCK_EX | LOCK_NB));
    SYS("flock bad op", flock(a, 0));
    int ad = dup(a);
    close(a);
    SYS("flock held via dup after close", flock(b, LOCK_EX | LOCK_NB));
    close(ad);
    SYS("flock released when all dups closed", flock(b, LOCK_EX | LOCK_NB));
    close(b);

    /* close_range */
    for (int i = 60; i < 70; i++) dup2(fd, i);
    SYS("close_range 60-64", syscall(SYS_close_range, 60, 64, 0));
    int open_cnt = 0;
    for (int i = 60; i < 70; i++) if (fcntl(i, F_GETFD) >= 0) open_cnt++;
    printf("after close_range open %d\n", open_cnt);
    SYS("close_range CLOEXEC 65-69", syscall(SYS_close_range, 65, 69, 4 /* CLOSE_RANGE_CLOEXEC */));
    printf("cloexec set on 67: %d\n", fcntl(67, F_GETFD));
    SYS("close_range bad order", syscall(SYS_close_range, 10, 5, 0));
    SYS("close_range bad flags", syscall(SYS_close_range, 65, 69, 0x100));
    syscall(SYS_close_range, 65, ~0U, 0);
    SYS("closed by unbounded range", fcntl(67, F_GETFD));

    /* RLIMIT_NOFILE */
    struct rlimit rl, orl;
    getrlimit(RLIMIT_NOFILE, &orl);
    rl.rlim_cur = 20; rl.rlim_max = orl.rlim_max;
    SYS("setrlimit NOFILE 20", setrlimit(RLIMIT_NOFILE, &rl));
    int last = -1;
    for (;;) { int x = dup(0); if (x < 0) break; last = x; }
    printf("dup until EMFILE: last fd %d errno %s\n", last, errname(errno));
    SYS("dup2 beyond limit", dup2(0, 25));
    SYS("F_DUPFD beyond limit", fcntl(0, F_DUPFD, 25));
    for (int i = 3; i <= last; i++) if (i != fd) close(i);
    rl.rlim_cur = orl.rlim_cur;
    setrlimit(RLIMIT_NOFILE, &rl);
    rl.rlim_cur = rl.rlim_max + 1;
    SYS("setrlimit cur>max", setrlimit(RLIMIT_NOFILE, &rl));
    printf("default NOFILE cur %ld\n", (long)orl.rlim_cur);

    /* cloexec fd is closed across exec, inheritable fd survives */
    int ce = open("/tmp/dupf", O_RDONLY | O_CLOEXEC);
    int inh = open("/tmp/dupf", O_RDONLY);
    dup2(ce, 40); fcntl(40, F_SETFD, FD_CLOEXEC);
    dup2(inh, 41);
    c = fork();
    if (c == 0) {
        execl("/bin/sh", "sh", "-c", "for f in 40 41; do if [ -e /proc/self/fd/$f ]; then echo fd$f open; else echo fd$f closed; fi; done", (char *)0);
        _exit(127);
    }
    waitpid(c, NULL, 0);
    return 0;
}
