// Huge-page-sized anonymous memory: fork COW, partial munmap/mprotect, madvise.
#include <stdio.h>
#include <string.h>
#include <signal.h>
#include <setjmp.h>
#include <unistd.h>
#include <sys/mman.h>
#include <sys/wait.h>
#define MB (1UL << 20)
static sigjmp_buf jb;
static void segv(int s) { (void)s; siglongjmp(jb, 1); }
static long sum(unsigned char *p, size_t n) { long s = 0; for (size_t i = 0; i < n; i += 4096) s += p[i]; return s; }
int main(void) {
    size_t n = 16 * MB;
    unsigned char *raw = mmap(0, n + 2 * MB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char *p = (unsigned char *)(((unsigned long)raw + 2 * MB - 1) & ~(2 * MB - 1));
    for (size_t i = 0; i < n; i += 4096) p[i] = (unsigned char)(i >> 12);
    printf("filled sum=%ld\n", sum(p, n));
    pid_t c = fork();
    if (c == 0) {
        for (size_t i = 0; i < n; i += 4096) p[i] = 7;
        printf("child sum=%ld\n", sum(p, n));
        fflush(stdout);
        _exit(0);
    }
    waitpid(c, 0, 0);
    printf("parent after child sum=%ld\n", sum(p, n));
    for (size_t i = 0; i < n; i += 4096) p[i] = 1;
    printf("parent rewrite sum=%ld\n", sum(p, n));
    // punch a 4K hole and a 1 MiB hole inside huge blocks
    munmap(p + 4096, 4096);
    munmap(p + 3 * MB, MB);
    signal(SIGSEGV, segv);
    int faulted = 0;
    if (sigsetjmp(jb, 1) == 0) { volatile unsigned char x = p[4096]; (void)x; } else faulted++;
    if (sigsetjmp(jb, 1) == 0) { volatile unsigned char x = p[3 * MB + 100]; (void)x; } else faulted++;
    printf("holes fault=%d neighbours=%d %d %d\n", faulted, p[0], p[8192], p[4 * MB]);
    // read-only a middle chunk
    mprotect(p + 6 * MB, 64 * 1024, PROT_READ);
    if (sigsetjmp(jb, 1) == 0) { p[6 * MB + 4096] = 3; printf("mprotect: wrote?!\n"); } else printf("mprotect: write blocked, value=%d\n", p[6 * MB + 4096]);
    p[6 * MB + 64 * 1024] = 9;
    printf("after ro chunk writable=%d\n", p[6 * MB + 64 * 1024]);
    madvise(p + 8 * MB, 2 * MB, MADV_DONTNEED);
    printf("dontneed sum=%ld\n", sum(p + 8 * MB, 2 * MB));
    printf("tail sum=%ld\n", sum(p + 10 * MB, 6 * MB));
    munmap(raw, n + 2 * MB);
    return 0;
}
