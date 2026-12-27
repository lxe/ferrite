/* Ranges past the end of user space are refused, and mprotect cannot add write
 * access to a shared mapping of a file that was opened read-only. */
#include "common.h"
#include <fcntl.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/syscall.h>

#define LAST_PAGES ((void *)(uintptr_t)0xfffffffffffff000)
#define HIGH ((void *)(uintptr_t)0x7ff000000000) /* 64 GiB below the end */
#define ANON (MAP_PRIVATE | MAP_ANONYMOUS)

static void map(const char *name, void *addr, size_t len, int prot, int flags, int fd, off_t off) {
    void *p = MAP_FAILED;
    SYS(name, (p = mmap(addr, len, prot, flags, fd, off)) == MAP_FAILED ? -1 : 0);
    if (p != MAP_FAILED) munmap(p, len);
}

int main(void) {
    unsigned char resident;
    const char *path = "/tmp/mmap_limits";
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0644);
    write(fd, "data", 4);
    close(fd);
    fd = open(path, O_RDONLY);
    char *p = mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0);
    CHECK("mapped", p != MAP_FAILED);
    SYS("shared read-only, add write", mprotect(p, 4096, PROT_READ | PROT_WRITE));
    char *q = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
    SYS("private read-only, add write", mprotect(q, 4096, PROT_READ | PROT_WRITE));

    map("fixed mapping past the end", LAST_PAGES, 8192, PROT_READ, ANON | MAP_FIXED, -1, 0);
    map("hint past the end", LAST_PAGES, 8192, PROT_READ, ANON, -1, 0);
    map("file offset past the end", NULL, 8192, PROT_READ, MAP_PRIVATE, fd, (off_t)-4096);
    map("file range past the end once rounded", NULL, 4097, PROT_READ, MAP_PRIVATE, fd, (off_t)0x7ffffffffffff000);

    char *s = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, (off_t)-4096);
    CHECK("shared anonymous, offset ignored", s != MAP_FAILED);
    if (s != MAP_FAILED) s[0] = s[4096] = 1;

    /* musl refuses a huge mremap by itself, so ask the kernel directly. The error depends on
     * the Linux version. */
    CHECK("huge mremap refused", syscall(SYS_mremap, p, 4096, (size_t)-8192, 0) == -1);
    char *t = mmap(HIGH, 4096, PROT_NONE, ANON | MAP_FIXED_NOREPLACE, -1, 0);
    CHECK("high page", t == HIGH);
    t = mremap(t, 4096, (size_t)1 << 37, MREMAP_MAYMOVE);
    CHECK("grown past the end by moving", t != MAP_FAILED && t != HIGH);

    SYS("huge mincore", mincore(p, (size_t)1 << 46, &resident));
    SYS("mincore, bad result address", mincore(p, 4096, LAST_PAGES));
    SYS("mincore, no pages, bad result address", mincore(p, 0, LAST_PAGES));
    SYS("huge madvise", madvise(p, (size_t)-1, MADV_DONTNEED));
    SYS("madvise past the end", madvise((void *)((uintptr_t)1 << 47), 4096, MADV_DONTNEED));
    unlink(path);
    return 0;
}
