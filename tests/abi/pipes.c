/* Pipes and FIFOs: EOF, EPIPE/SIGPIPE, capacity, nonblocking, atomic writes,
 * pipe2 flags, FIONREAD, F_GETPIPE_SZ, many writers, FIFO open semantics. */
#include "common.h"
#include <fcntl.h>
#include <signal.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <poll.h>

int main(void) {
    int p[2];
    char buf[70000];
    SYS("pipe", pipe(p));
    CHECK("read end < write end", p[0] < p[1]);
    struct stat st;
    fstat(p[0], &st);
    printf("fstat is fifo %d size %ld\n", S_ISFIFO(st.st_mode), (long)st.st_size);
    write(p[1], "hello", 5);
    int avail = -1;
    ioctl(p[0], FIONREAD, &avail);
    printf("FIONREAD %d\n", avail);
    SYSV("read partial", read(p[0], buf, 3));
    SYSV("read rest", read(p[0], buf, 100));
    SYS("lseek on pipe", lseek(p[0], 0, SEEK_SET));
    SYS("pread on pipe", pread(p[0], buf, 1, 0));
    SYS("write to read end", write(p[0], "x", 1));
    SYS("read from write end", read(p[1], buf, 1));
    close(p[1]);
    SYSV("read EOF", read(p[0], buf, 10));
    close(p[0]);

    /* EPIPE with SIGPIPE ignored */
    signal(SIGPIPE, SIG_IGN);
    pipe(p);
    close(p[0]);
    SYS("write no reader", write(p[1], "x", 1));
    close(p[1]);
    signal(SIGPIPE, SIG_DFL);

    /* capacity: nonblocking fill */
    pipe2(p, O_NONBLOCK);
    printf("pipe2 O_NONBLOCK flags %d\n", (fcntl(p[0], F_GETFL) & O_NONBLOCK) != 0);
    SYS("read empty nonblock", read(p[0], buf, 1));
    long total = 0, n;
    memset(buf, 'p', sizeof buf);
    while ((n = write(p[1], buf, 4096)) > 0) total += n;
    printf("capacity %ld last errno %s\n", total, errname(errno));
    printf("F_GETPIPE_SZ %d\n", fcntl(p[1], F_GETPIPE_SZ));
    /* partial write when nonblocking and space < len (> PIPE_BUF) */
    read(p[0], buf, 1000);
    n = write(p[1], buf, 8192);
    printf("nonblock write 8192 with 1000 free: %ld\n", n);
    /* atomic small write when not enough room */
    read(p[0], buf, 100);
    errno = 0;
    n = write(p[1], buf, 200);
    printf("nonblock atomic write 200 with 100 free: %ld %s\n", n, errname(errno));
    close(p[0]); close(p[1]);

    /* F_SETPIPE_SZ */
    pipe(p);
    printf("F_SETPIPE_SZ 8192 -> %d\n", fcntl(p[1], F_SETPIPE_SZ, 8192));
    printf("F_GETPIPE_SZ after %d\n", fcntl(p[1], F_GETPIPE_SZ));
    fcntl(p[1], F_SETFL, O_NONBLOCK);
    total = 0;
    while ((n = write(p[1], buf, 1024)) > 0) total += n;
    printf("capacity after resize %ld\n", total);
    close(p[0]); close(p[1]);

    /* pipe2 O_CLOEXEC, bad flags */
    pipe2(p, O_CLOEXEC);
    printf("pipe2 O_CLOEXEC fd flag %d\n", fcntl(p[0], F_GETFD) & FD_CLOEXEC);
    close(p[0]); close(p[1]);
    SYS("pipe2 bad flags", pipe2(p, 0x4));
    SYS("pipe EFAULT", pipe((int *)BADPTR));

    /* blocking writer larger than the pipe, reader drains */
    pipe(p);
    pid_t c = fork();
    if (c == 0) {
        close(p[0]);
        static char big[300000];
        for (int i = 0; i < (int)sizeof big; i++) big[i] = (char)i;
        n = write(p[1], big, sizeof big);
        _exit(n == (long)sizeof big ? 0 : 1);
    }
    close(p[1]);
    total = 0;
    unsigned sum = 0;
    while ((n = read(p[0], buf, sizeof buf)) > 0) {
        for (long i = 0; i < n; i++) sum += (unsigned char)buf[i] ^ (unsigned)(total + i) % 256;
        total += n;
    }
    int ws;
    waitpid(c, &ws, 0);
    printf("big transfer %ld xor-mismatch %u writer ok %d\n", total, sum - 0, WEXITSTATUS(ws) == 0);
    close(p[0]);

    /* multiple writers: atomic PIPE_BUF records stay intact */
    pipe(p);
    for (int w = 0; w < 4; w++) {
        if (fork() == 0) {
            close(p[0]);
            char rec[512];
            memset(rec, 'A' + w, sizeof rec);
            for (int i = 0; i < 50; i++) write(p[1], rec, sizeof rec);
            _exit(0);
        }
    }
    close(p[1]);
    int counts[4] = {0}, torn = 0;
    char rec[512];
    for (;;) {
        long got = 0;
        while (got < 512 && (n = read(p[0], rec + got, 512 - got)) > 0) got += n;
        if (got == 0) break;
        for (int i = 1; i < 512; i++) if (rec[i] != rec[0]) { torn++; break; }
        if (rec[0] >= 'A' && rec[0] <= 'D') counts[rec[0] - 'A']++;
    }
    while (wait(NULL) > 0) {}
    printf("4 writers: %d %d %d %d torn %d\n", counts[0], counts[1], counts[2], counts[3], torn);
    close(p[0]);

    /* reader blocks until writer writes; EOF only after all writers close */
    pipe(p);
    int dupw = dup(p[1]);
    close(p[1]);
    c = fork();
    if (c == 0) { usleep(20000); write(dupw, "late", 4); _exit(0); }
    close(dupw);
    memset(buf, 0, 8);
    n = read(p[0], buf, 8);
    printf("blocking read got %ld %s\n", n, buf);
    printf("then EOF %ld\n", (long)read(p[0], buf, 8));
    waitpid(c, NULL, 0);
    close(p[0]);

    /* poll semantics on pipes */
    pipe(p);
    struct pollfd pf[2] = {{p[0], POLLIN, 0}, {p[1], POLLOUT, 0}};
    { int v_ = poll(pf, 2, 0); printf("poll empty: %d in %d out %d\n", v_, pf[0].revents, pf[1].revents); }
    write(p[1], "z", 1);
    { int v_ = poll(pf, 1, 0); printf("poll data: %d in %d\n", v_, pf[0].revents); }
    close(p[1]);
    { int v_ = poll(pf, 1, 0); printf("poll writer closed: %d revents %d\n", v_, pf[0].revents); }
    read(p[0], buf, 1);
    { int v_ = poll(pf, 1, 0); printf("poll drained+closed: %d revents %d\n", v_, pf[0].revents); }
    close(p[0]);
    pipe(p);
    close(p[0]);
    pf[1].fd = p[1];
    { int v_ = poll(&pf[1], 1, 0); printf("poll reader closed: %d revents %d\n", v_, pf[1].revents); }
    close(p[1]);

    /* FIFOs */
    unlink("/tmp/fifo1");
    SYS("mkfifo", mkfifo("/tmp/fifo1", 0644));
    SYS("mkfifo exists", mkfifo("/tmp/fifo1", 0644));
    stat("/tmp/fifo1", &st);
    printf("fifo mode %o isfifo %d\n", st.st_mode & 0777, S_ISFIFO(st.st_mode));
    SYS("open fifo wronly nonblock no reader", open("/tmp/fifo1", O_WRONLY | O_NONBLOCK));
    int rfd = open("/tmp/fifo1", O_RDONLY | O_NONBLOCK);
    CHECK("open fifo rdonly nonblock ok", rfd >= 0);
    SYSV("read fifo no writer", read(rfd, buf, 1));
    int wfd = open("/tmp/fifo1", O_WRONLY | O_NONBLOCK);
    CHECK("open fifo wronly with reader ok", wfd >= 0);
    write(wfd, "fifo!", 5);
    memset(buf, 0, 8);
    SYSV("read fifo", read(rfd, buf, 8));
    printf("fifo data %s\n", buf);
    SYS("read fifo empty with writer", read(rfd, buf, 1));
    close(wfd); close(rfd);
    /* blocking open rendezvous */
    c = fork();
    if (c == 0) {
        int w = open("/tmp/fifo1", O_WRONLY);
        write(w, "rv", 2);
        _exit(0);
    }
    rfd = open("/tmp/fifo1", O_RDONLY);
    memset(buf, 0, 8);
    n = read(rfd, buf, 8);
    printf("rendezvous read %ld %s\n", n, buf);
    waitpid(c, NULL, 0);
    close(rfd);
    rfd = open("/tmp/fifo1", O_RDWR);
    CHECK("fifo O_RDWR ok", rfd >= 0);
    close(rfd);
    unlink("/tmp/fifo1");
    return 0;
}
