/* Memory: anonymous/file mmap, MAP_SHARED vs MAP_PRIVATE across fork and to
 * the file, mprotect faults, munmap, mremap, MAP_FIXED, brk, madvise, mincore,
 * msync, large mappings, COW, memfd. */
#include "common.h"
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <stdint.h>

static sigjmp_buf jb;
static volatile int fault_sig, fault_code;
static volatile void *fault_addr;
static void onfault(int s, siginfo_t *si, void *uc) {
    (void)uc; fault_sig = s; fault_code = si->si_code; fault_addr = si->si_addr;
    siglongjmp(jb, 1);
}
/* returns 0 if access ok, else signal number */
static int try_write(volatile char *p) {
    fault_sig = 0;
    if (sigsetjmp(jb, 1) == 0) { *p = 1; return 0; }
    return fault_sig;
}
static int try_read(volatile char *p) {
    fault_sig = 0;
    if (sigsetjmp(jb, 1) == 0) { (void)*p; return 0; }
    return fault_sig;
}

int main(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = onfault;
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigaction(SIGSEGV, &sa, NULL);
    sigaction(SIGBUS, &sa, NULL);
    long pg = sysconf(_SC_PAGESIZE);
    printf("pagesize %ld\n", pg);

    /* anonymous */
    char *p = mmap(NULL, 3 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK("anon mmap ok", p != MAP_FAILED);
    CHECK("page aligned", ((uintptr_t)p & (pg - 1)) == 0);
    CHECK("zero filled", p[0] == 0 && p[pg] == 0 && p[3 * pg - 1] == 0);
    memset(p, 'a', 3 * pg);
    SYS("munmap middle", munmap(p + pg, pg));
    { int v_ = try_write(p + pg); printf("write unmapped middle: sig %d code==SEGV_MAPERR %d addr ok %d\n", v_, fault_code == SEGV_MAPERR, fault_addr == p + pg); }
    printf("access remaining: %d %d\n", try_read(p), try_read(p + 2 * pg));
    SYS("mprotect RO", mprotect(p, pg, PROT_READ));
    { int v_ = try_write(p); printf("write RO: sig %d code==SEGV_ACCERR %d\n", v_, fault_code == SEGV_ACCERR); }
    printf("read RO: %d val %c\n", try_read(p), p[5]);
    SYS("mprotect NONE", mprotect(p, pg, PROT_NONE));
    printf("read NONE: sig %d\n", try_read(p));
    SYS("mprotect RW", mprotect(p, pg, PROT_READ | PROT_WRITE));
    printf("write RW: %d\n", try_write(p));
    SYS("mprotect unaligned", mprotect(p + 1, pg, PROT_READ));
    SYS("mprotect unmapped", mprotect(p + pg, pg, PROT_READ));
    SYS("mprotect bad prot", mprotect(p, pg, 0x100));
    SYS("munmap unaligned", munmap(p + 1, pg));
    SYS("munmap len 0", munmap(p, 0));
    SYS("munmap already unmapped ok", munmap(p + pg, pg));
    munmap(p, 3 * pg);

    /* mmap errors */
    SYS("mmap len 0", mmap(NULL, 0, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == MAP_FAILED ? -1 : 0);
    SYS("mmap no share type", mmap(NULL, pg, PROT_READ, MAP_ANONYMOUS, -1, 0) == MAP_FAILED ? -1 : 0);
    SYS("mmap bad fd", mmap(NULL, pg, PROT_READ, MAP_PRIVATE, 999, 0) == MAP_FAILED ? -1 : 0);
    SYS("mmap unaligned off", mmap(NULL, pg, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 1) == MAP_FAILED ? -1 : 0);
    SYS("mmap fixed unaligned", mmap((void *)0x10001, pg, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == MAP_FAILED ? -1 : 0);
    SYS("mmap huge", mmap(NULL, (size_t)1 << 50, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == MAP_FAILED ? -1 : 0);

    /* hint address and MAP_FIXED / MAP_FIXED_NOREPLACE */
    char *hint = (char *)0x200000000000;
    char *q = mmap(hint, pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    printf("hint honored %d\n", q == hint);
    q[0] = 'X';
    char *f = mmap(hint, pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    printf("MAP_FIXED replaced %d zero %d\n", f == hint, f[0] == 0);
    char *nr = mmap(hint, pg, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    printf("MAP_FIXED_NOREPLACE on used: failed %d errno %s\n", nr == MAP_FAILED, errname(errno));
    munmap(hint, pg);

    /* file mappings */
    int fd = open("/tmp/mmap_file", O_CREAT | O_RDWR | O_TRUNC, 0644);
    ftruncate(fd, 2 * pg);
    pwrite(fd, "filedata", 8, 0);
    char *fs = mmap(NULL, 2 * pg, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    char *fp = mmap(NULL, 2 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    printf("shared sees file: %.8s\n", fs);
    printf("private sees file: %.8s\n", fp);
    memcpy(fs, "SHARED", 6);
    char buf[16] = {0};
    pread(fd, buf, 8, 0);
    printf("file after shared write: %.8s\n", buf);
    printf("private before own write sees: %.8s\n", fp);
    memcpy(fp, "PRIV", 4);
    pread(fd, buf, 8, 0);
    printf("file after private write: %.8s\n", buf);
    pwrite(fd, "W", 1, 7);
    printf("shared sees pwrite: %c private copy keeps own page: %.8s\n", fs[7], fp);
    SYS("msync", msync(fs, pg, MS_SYNC));
    SYS("msync bad flags", msync(fs, pg, MS_SYNC | MS_ASYNC));
    /* mapping with offset */
    pwrite(fd, "second", 6, pg);
    char *fo = mmap(NULL, pg, PROT_READ, MAP_SHARED, fd, pg);
    printf("offset map: %.6s\n", fo);
    /* access beyond EOF -> SIGBUS */
    char *beyond = mmap(NULL, 4 * pg, PROT_READ, MAP_SHARED, fd, 0);
    printf("read beyond EOF: sig==SIGBUS %d\n", try_read(beyond + 3 * pg) == SIGBUS);
    printf("read last page in file ok %d\n", try_read(beyond + pg) == 0);
    /* RW shared on O_RDONLY fd */
    int rfd = open("/tmp/mmap_file", O_RDONLY);
    void *bad = mmap(NULL, pg, PROT_READ | PROT_WRITE, MAP_SHARED, rfd, 0);
    printf("shared RW on rdonly fd: failed %d errno %s\n", bad == MAP_FAILED, errname(errno));
    bad = mmap(NULL, pg, PROT_READ | PROT_WRITE, MAP_PRIVATE, rfd, 0);
    printf("private RW on rdonly fd ok %d\n", bad != MAP_FAILED);
    close(rfd);
    /* mapping survives close */
    close(fd);
    printf("mapping after close: %.6s\n", fs);
    /* mmap a directory */
    int dfd = open("/tmp", O_RDONLY);
    bad = mmap(NULL, pg, PROT_READ, MAP_PRIVATE, dfd, 0);
    printf("mmap dir: failed %d errno %s\n", bad == MAP_FAILED, errname(errno));
    close(dfd);

    /* shared anonymous across fork vs private */
    int *sh = mmap(NULL, pg, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    int *pr = mmap(NULL, pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    *sh = 1; *pr = 1;
    pid_t c = fork();
    if (c == 0) { *sh = 42; *pr = 42; _exit(0); }
    waitpid(c, NULL, 0);
    printf("after fork child write: shared %d private %d\n", *sh, *pr);
    /* COW: parent write after fork doesn't affect child */
    int *cow = malloc(sizeof(int) * 1024);
    cow[0] = 5;
    int pp[2]; pipe(pp);
    c = fork();
    if (c == 0) { char x; read(pp[0], &x, 1); _exit(cow[0]); }
    cow[0] = 6;
    write(pp[1], "g", 1);
    int st;
    waitpid(c, &st, 0);
    printf("COW child saw %d parent has %d\n", WEXITSTATUS(st), cow[0]);

    /* mremap */
    char *m = mmap(NULL, pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    strcpy(m, "remap");
    char *m2 = mremap(m, pg, 4 * pg, MREMAP_MAYMOVE);
    printf("mremap grow ok %d data %s\n", m2 != MAP_FAILED, m2);
    m2[4 * pg - 1] = 'z';
    char *m3 = mremap(m2, 4 * pg, pg, 0);
    printf("mremap shrink in place %d\n", m3 == m2);
    errno = 0;
    { errno = 0; int v_ = mremap(m3, pg, 2 * pg, 0x80) == MAP_FAILED; printf("mremap bad flags: %d %s\n", v_, errname(errno)); }
    munmap(m3, pg);

    /* brk */
    void *b0 = (void *)syscall(SYS_brk, 0);
    void *b1 = (void *)syscall(SYS_brk, (char *)b0 + 3 * pg);
    printf("brk grow %d\n", b1 == (char *)b0 + 3 * pg);
    printf("brk area writable %d\n", try_write((char *)b0 + 2 * pg) == 0);
    void *b2 = (void *)syscall(SYS_brk, b0);
    printf("brk shrink %d\n", b2 == b0);
    printf("shrunk area faults %d\n", try_write((char *)b0 + 2 * pg) == SIGSEGV);
    void *b3 = (void *)syscall(SYS_brk, (char *)b0 - (1L << 40));
    printf("brk below start returns current %d\n", b3 == b0);

    /* madvise / mincore */
    char *a = mmap(NULL, 4 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    a[0] = 'q';
    a[2 * pg] = 'r';
    unsigned char vec[4];
    SYS("mincore", mincore(a, 4 * pg, vec));
    printf("mincore resident: %d %d %d %d\n", vec[0] & 1, vec[1] & 1, vec[2] & 1, vec[3] & 1);
    SYS("mincore unaligned", mincore(a + 1, pg, vec));
    SYS("madvise DONTNEED", madvise(a, 4 * pg, MADV_DONTNEED));
    printf("after DONTNEED anon reads zero %d\n", a[0] == 0 && a[2 * pg] == 0);
    SYS("madvise bad advice", madvise(a, pg, 12345));
    SYS("madvise WILLNEED", madvise(a, pg, MADV_WILLNEED));
    munmap(a, 4 * pg);

    /* large mapping touched sparsely */
    size_t big = 256UL << 20;
    char *g = mmap(NULL, big, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    long sum = 0;
    for (size_t i = 0; i < big; i += 1 << 20) { g[i] = 1; sum += g[i]; }
    printf("256MB sparse touch sum %ld\n", sum);
    munmap(g, big);
    /* dense 16 MB */
    big = 16UL << 20;
    g = mmap(NULL, big, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_POPULATE, -1, 0);
    memset(g, 3, big);
    sum = 0;
    for (size_t i = 0; i < big; i += 4096) sum += g[i];
    printf("16MB dense sum %ld\n", sum);
    munmap(g, big);

    /* PROT_EXEC on anon: run a tiny function (mov eax,7; ret) */
    unsigned char code[] = {0xb8, 7, 0, 0, 0, 0xc3};
    unsigned char *x = mmap(NULL, pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memcpy(x, code, sizeof code);
    mprotect(x, pg, PROT_READ | PROT_EXEC);
    printf("exec anon page returns %d\n", ((int (*)(void))x)());

    /* MAP_GROWSDOWN-free stack check and MAP_STACK */
    void *stk = mmap(NULL, 4 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK, -1, 0);
    printf("MAP_STACK ok %d\n", stk != MAP_FAILED);

    /* memfd */
    int mfd = memfd_create("t", MFD_CLOEXEC);
    CHECK("memfd ok", mfd >= 0);
    ftruncate(mfd, pg);
    char *mm = mmap(NULL, pg, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    strcpy(mm, "memfd!");
    memset(buf, 0, sizeof buf);
    pread(mfd, buf, 6, 0);
    printf("memfd read via fd: %s\n", buf);
    struct stat mst;
    fstat(mfd, &mst);
    printf("memfd size %ld regular %d\n", (long)mst.st_size, S_ISREG(mst.st_mode));
    SYS("memfd bad flags", memfd_create("t", 0x1000));
    return 0;
}
