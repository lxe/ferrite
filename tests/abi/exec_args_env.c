/* execve: argv/envp passing, empty argv/env, large args, #! scripts with and
 * without arguments, nested interpreters, ENOEXEC/EACCES/ENOENT/E2BIG,
 * O_CLOEXEC across exec, signal dispositions and pending signals across exec,
 * auxv, execveat, fexecve, exec from a thread, cwd/umask inheritance. */
#include "common.h"
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <sys/auxv.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>

extern char **environ;
#define SELF "/tests/exec_args_env"

static int run(char *const argv[], char *const envp[]) {
    pid_t c = fork();
    if (c == 0) {
        execve(argv[0], argv, envp);
        printf("  execve %s: %s\n", argv[0], errname(errno));
        _exit(126);
    }
    int st;
    waitpid(c, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st);
}
static void wfile(const char *p, const char *s, int mode) {
    int fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, mode);
    write(fd, s, strlen(s));
    close(fd);
    chmod(p, mode);
}

static int child_mode(int argc, char **argv) {
    const char *m = argv[1];
    if (!strcmp(m, "args")) {
        printf("  child argc %d\n", argc);
        for (int i = 0; i < argc; i++) printf("  argv[%d]=%s\n", i, argv[i]);
        int n = 0;
        for (char **e = environ; *e; e++) printf("  env[%d]=%s\n", n++, *e);
        printf("  argv[argc]==NULL %d\n", argv[argc] == NULL);
        return 0;
    }
    if (!strcmp(m, "fds")) {
        for (int fd = 3; fd < 12; fd++) {
            struct stat st;
            if (fstat(fd, &st) == 0) printf("  fd %d open\n", fd);
        }
        return 0;
    }
    if (!strcmp(m, "sigs")) {
        struct sigaction sa;
        sigaction(SIGUSR1, NULL, &sa);
        printf("  USR1 handler reset to DFL %d\n", sa.sa_handler == SIG_DFL);
        sigaction(SIGUSR2, NULL, &sa);
        printf("  USR2 ignored kept %d\n", sa.sa_handler == SIG_IGN);
        sigset_t s;
        sigprocmask(SIG_SETMASK, NULL, &s);
        printf("  mask keeps TERM %d\n", sigismember(&s, SIGTERM));
        sigpending(&s);
        printf("  pending TERM survives exec %d\n", sigismember(&s, SIGTERM));
        stack_t ss;
        sigaltstack(NULL, &ss);
        printf("  altstack disabled %d\n", (ss.ss_flags & SS_DISABLE) != 0);
        return 0;
    }
    if (!strcmp(m, "auxv")) {
        printf("  AT_PAGESZ %lu\n", getauxval(AT_PAGESZ));
        printf("  AT_ENTRY!=0 %d AT_PHDR!=0 %d AT_PHNUM>0 %d\n", getauxval(AT_ENTRY) != 0, getauxval(AT_PHDR) != 0, getauxval(AT_PHNUM) > 0);
        printf("  AT_UID %lu AT_EUID %lu AT_GID %lu AT_SECURE %lu\n", getauxval(AT_UID), getauxval(AT_EUID), getauxval(AT_GID), getauxval(AT_SECURE));
        const char *fn = (const char *)getauxval(AT_EXECFN);
        printf("  AT_EXECFN %s\n", fn ? fn : "(null)");
        printf("  AT_RANDOM!=0 %d AT_HWCAP!=0 %d AT_CLKTCK %lu\n", getauxval(AT_RANDOM) != 0, getauxval(AT_HWCAP) != 0, getauxval(AT_CLKTCK));
        printf("  AT_SYSINFO_EHDR!=0 %d\n", getauxval(AT_SYSINFO_EHDR) != 0);
        char cwd[256];
        printf("  cwd %s umask %03o\n", getcwd(cwd, sizeof cwd), umask(0));
        char exe[256] = {0};
        readlink("/proc/self/exe", exe, sizeof exe - 1);
        printf("  /proc/self/exe %s\n", exe);
        return 0;
    }
    if (!strcmp(m, "big")) {
        size_t tot = 0;
        for (int i = 0; i < argc; i++) tot += strlen(argv[i]);
        printf("  big argc %d total %zu\n", argc, tot);
        return 0;
    }
    if (!strcmp(m, "exit")) return atoi(argv[2]);
    if (!strcmp(m, "block")) { char b; read(0, &b, 1); return 0; }
    /* unknown mode (e.g. a #! script path landed in argv[1]): show argv */
    printf("  child argc %d\n", argc);
    for (int i = 0; i < argc; i++) printf("  argv[%d]=[%s]\n", i, argv[i]);
    return 99;
}

static void *thread_exec(void *a) {
    (void)a;
    char *av[] = {SELF, "exit", "21", NULL};
    execve(SELF, av, environ);
    return NULL;
}

int main(int argc, char **argv) {
    if (argc > 1) return child_mode(argc, argv);
    mkdir("/tmp/ex", 0755);
    chdir("/tmp/ex");

    printf("basic args:\n");
    char *a1[] = {SELF, "args", "one", "two words", "", "last", NULL};
    char *e1[] = {"A=1", "B=two=2", "EMPTY=", "NOEQ", NULL};
    printf("  exit %d\n", run(a1, e1));
    printf("empty env:\n");
    char *e0[] = {NULL};
    char *a2[] = {SELF, "args", NULL};
    printf("  exit %d\n", run(a2, e0));
    printf("NULL envp:\n");
    pid_t c = fork();
    if (c == 0) { execve(SELF, a2, NULL); _exit(126); }
    int st;
    waitpid(c, &st, 0);
    printf("  exit %d\n", WEXITSTATUS(st));
    printf("argv[0] differs from path:\n");
    c = fork();
    if (c == 0) { char *av[] = {"renamed", "args", NULL}; execve(SELF, av, e0); _exit(126); }
    waitpid(c, &st, 0);
    printf("exit codes through exec: %d\n", run((char *[]){SELF, "exit", "77", NULL}, e0));

    /* large argv: 2000 args of 50 chars = 100KB */
    char **big = malloc(sizeof(char *) * 2010);
    big[0] = SELF; big[1] = "big";
    for (int i = 2; i < 2002; i++) { big[i] = malloc(51); memset(big[i], 'a' + i % 26, 50); big[i][50] = 0; }
    big[2002] = NULL;
    printf("large argv:\n");
    printf("  exit %d\n", run(big, e0));
    /* E2BIG: single 200KB arg exceeds MAX_ARG_STRLEN (128KB) */
    char *huge = malloc(200000);
    memset(huge, 'h', 199999); huge[199999] = 0;
    char *a3[] = {SELF, "big", huge, NULL};
    c = fork();
    if (c == 0) { execve(SELF, a3, e0); printf("  single 200KB arg: %s\n", errname(errno)); _exit(0); }
    waitpid(c, NULL, 0);

    /* #! scripts */
    wfile("s1", "#!/tests/exec_args_env args\n", 0755);
    printf("shebang with one arg:\n");
    printf("  exit %d\n", run((char *[]){"/tmp/ex/s1", "x", "y", NULL}, e0));
    wfile("s2", "#!/tests/exec_args_env\n", 0755);
    printf("shebang no arg (script path becomes argv[1]):\n");
    printf("  exit %d\n", run((char *[]){"/tmp/ex/s2", "args", NULL}, e0));
    wfile("s3", "#!   /tests/exec_args_env   args  with spaces  \n", 0755);
    printf("shebang whitespace, arg keeps inner spaces:\n");
    printf("  exit %d\n", run((char *[]){"/tmp/ex/s3", NULL}, e0));
    wfile("s4", "#!/bin/sh\necho \"  sh script: $0 $# $1 $2\"\nexit 5\n", 0755);
    printf("sh script exit %d\n", run((char *[]){"/tmp/ex/s4", "p1", "p2", NULL}, e0));
    wfile("s5", "#!/tmp/ex/s1\n", 0755);
    printf("nested shebang (script as interpreter):\n");
    printf("  exit %d\n", run((char *[]){"/tmp/ex/s5", "z", NULL}, e0));
    wfile("s6", "#!/nonexistent/interp\n", 0755);
    printf("missing interpreter:\n");
    run((char *[]){"/tmp/ex/s6", NULL}, e0);
    wfile("s7", "#!/tests/exec_args_env args\n", 0644);
    printf("script without x bit:\n");
    run((char *[]){"/tmp/ex/s7", NULL}, e0);
    wfile("s8", "#!", 0755);
    printf("empty shebang:\n");
    run((char *[]){"/tmp/ex/s8", NULL}, e0);
    wfile("s9", "#!/bin/sh\r\necho crlf\n", 0755);
    printf("CRLF shebang:\n");
    run((char *[]){"/tmp/ex/s9", NULL}, e0);
    /* relative script path in argv */
    printf("relative path exec:\n");
    printf("  exit %d\n", run((char *[]){"./s4", NULL}, e0));

    /* exec errors */
    printf("errors:\n");
    run((char *[]){"/tmp/ex/missing", NULL}, e0);
    wfile("garbage", "this is not an executable\n", 0755);
    run((char *[]){"/tmp/ex/garbage", NULL}, e0);
    wfile("emptyfile", "", 0755);
    run((char *[]){"/tmp/ex/emptyfile", NULL}, e0);
    run((char *[]){"/tmp", NULL}, e0);
    run((char *[]){"/tmp/ex/garbage/x", NULL}, e0);
    wfile("noexec", "\x7f" "ELF", 0644);
    run((char *[]){"/tmp/ex/noexec", NULL}, e0);
    wfile("trunc_elf", "\x7f" "ELF\x02\x01\x01", 0755);
    run((char *[]){"/tmp/ex/trunc_elf", NULL}, e0);
    c = fork();
    if (c == 0) { execve(SELF, (char **)BADPTR, e0); printf("  bad argv ptr: %s\n", errname(errno)); _exit(0); }
    waitpid(c, NULL, 0);
    c = fork();
    if (c == 0) { execve(BADPTR, a2, e0); printf("  bad path ptr: %s\n", errname(errno)); _exit(0); }
    waitpid(c, NULL, 0);
    /* ETXTBSY: exec a file open for writing */
    int wfd = open("busy", O_CREAT | O_WRONLY | O_TRUNC, 0755);
    int sfd = open(SELF, O_RDONLY);
    char cb[65536]; ssize_t n;
    while ((n = read(sfd, cb, sizeof cb)) > 0) write(wfd, cb, n);
    close(sfd);
    printf("exec file open for write:\n");
    run((char *[]){"/tmp/ex/busy", "exit", "3", NULL}, e0);
    close(wfd);
    printf("  after close exit %d\n", run((char *[]){"/tmp/ex/busy", "exit", "3", NULL}, e0));
    /* open a running binary for writing */
    int bp[2];
    pipe(bp);
    c = fork();
    if (c == 0) { dup2(bp[0], 0); close(bp[0]); close(bp[1]); execve("/tmp/ex/busy", (char *[]){"busy", "block", NULL}, e0); _exit(126); }
    close(bp[0]);
    usleep(30000);
    errno = 0;
    wfd = open("/tmp/ex/busy", O_WRONLY);
    printf("open running binary for write: %s\n", wfd >= 0 ? "OK" : errname(errno));
    if (wfd >= 0) close(wfd);
    close(bp[1]);
    waitpid(c, NULL, 0);

    /* O_CLOEXEC across exec */
    printf("cloexec:\n");
    int keep = open("/tmp/ex/s1", O_RDONLY);
    int drop = open("/tmp/ex/s1", O_RDONLY | O_CLOEXEC);
    int p[2];
    pipe2(p, O_CLOEXEC);
    int dropdup = fcntl(keep, F_DUPFD_CLOEXEC, 9);
    printf("  fds keep %d drop %d pipe %d %d dupcloexec %d\n", keep, drop, p[0], p[1], dropdup);
    run((char *[]){SELF, "fds", NULL}, e0);
    close(drop); close(p[0]); close(p[1]); close(dropdup);
    /* failed exec keeps cloexec fds */
    c = fork();
    if (c == 0) {
        int d2 = open("/tmp/ex/s1", O_RDONLY | O_CLOEXEC);
        execve("/tmp/ex/missing", a2, e0);
        printf("  failed exec keeps cloexec fd: %d\n", fcntl(d2, F_GETFD) >= 0);
        _exit(0);
    }
    waitpid(c, NULL, 0);
    close(keep);

    /* signals across exec */
    printf("signals:\n");
    c = fork();
    if (c == 0) {
        struct sigaction sa = {0};
        sa.sa_handler = (void (*)(int))exit;
        sigaction(SIGUSR1, &sa, NULL);
        signal(SIGUSR2, SIG_IGN);
        sigset_t s; sigemptyset(&s); sigaddset(&s, SIGTERM);
        sigprocmask(SIG_BLOCK, &s, NULL);
        raise(SIGTERM);
        stack_t ss = {.ss_sp = malloc(65536), .ss_size = 65536, .ss_flags = 0};
        sigaltstack(&ss, NULL);
        execve(SELF, (char *[]){SELF, "sigs", NULL}, e0);
        _exit(126);
    }
    waitpid(c, &st, 0);

    /* auxv, cwd, umask inheritance */
    printf("auxv:\n");
    umask(027);
    run((char *[]){SELF, "auxv", NULL}, e0);
    umask(022);

    /* execveat / fexecve */
    printf("execveat:\n");
    int dfd = open("/tests", O_RDONLY | O_DIRECTORY);
    c = fork();
    if (c == 0) { syscall(SYS_execveat, dfd, "exec_args_env", (char *[]){"viaat", "exit", "8", NULL}, e0, 0); printf("  execveat: %s\n", errname(errno)); _exit(126); }
    waitpid(c, &st, 0);
    printf("  exit %d\n", WEXITSTATUS(st));
    int efd = open(SELF, O_RDONLY);
    c = fork();
    if (c == 0) { syscall(SYS_execveat, efd, "", (char *[]){"viaempty", "exit", "9", NULL}, e0, AT_EMPTY_PATH); printf("  execveat empty: %s\n", errname(errno)); _exit(126); }
    waitpid(c, &st, 0);
    printf("  AT_EMPTY_PATH exit %d\n", WEXITSTATUS(st));
    c = fork();
    if (c == 0) { fexecve(efd, (char *[]){"fx", "exit", "10", NULL}, e0); printf("  fexecve: %s\n", errname(errno)); _exit(126); }
    waitpid(c, &st, 0);
    printf("  fexecve exit %d\n", WEXITSTATUS(st));
    close(efd); close(dfd);

    /* exec from a non-main thread replaces the whole process */
    printf("exec from thread:\n");
    c = fork();
    if (c == 0) {
        pthread_t t;
        pthread_create(&t, NULL, thread_exec, NULL);
        for (;;) pause();
    }
    waitpid(c, &st, 0);
    printf("  exited %d code %d\n", WIFEXITED(st), WEXITSTATUS(st));

    /* vfork + exec */
    printf("vfork+exec:\n");
    c = vfork();
    if (c == 0) { execve(SELF, (char *[]){SELF, "exit", "4", NULL}, e0); _exit(126); }
    waitpid(c, &st, 0);
    printf("  exit %d\n", WEXITSTATUS(st));

    /* PATH search via execvp */
    printf("execvp:\n");
    c = fork();
    if (c == 0) { setenv("PATH", "/nonexist:/tests", 1); execvp("exec_args_env", (char *[]){"exec_args_env", "exit", "6", NULL}); _exit(126); }
    waitpid(c, &st, 0);
    printf("  exit %d\n", WEXITSTATUS(st));
    /* execvp falls back to sh for ENOEXEC scripts without #! */
    wfile("noshebang", "echo '  no-shebang script ran via sh'\nexit 2\n", 0755);
    c = fork();
    if (c == 0) { setenv("PATH", "/tmp/ex", 1); execvp("noshebang", (char *[]){"noshebang", NULL}); printf("  execvp noshebang: %s\n", errname(errno)); _exit(126); }
    waitpid(c, &st, 0);
    printf("  exit %d\n", WEXITSTATUS(st));
    return 0;
}
