#include <unistd.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <sys/mman.h>
int main(int argc, char **argv) {
    printf("hello argc=%d argv0=%s\n", argc, argv[0]);
    char *p = malloc(1 << 20);
    memset(p, 'x', 1 << 20);
    printf("malloc ok: %c\n", p[12345]);
    pid_t c = fork();
    if (c == 0) { printf("child ppid==parent %d\n", getppid() == getpid() ? 0 : 1); _exit(7); }
    int st; waitpid(c, &st, 0);
    printf("child exited %d\n", WEXITSTATUS(st));
    int fds[2]; pipe(fds);
    if (fork() == 0) { close(fds[0]); write(fds[1], "through pipe\n", 13); _exit(0); }
    close(fds[1]);
    char buf[64]; int n = read(fds[0], buf, sizeof buf);
    write(1, buf, n);
    wait(NULL);
    return 0;
}
