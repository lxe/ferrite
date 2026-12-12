/* Directories: mkdir/rmdir, getdents64 contents and d_type, readdir across
 * many entries, seekdir/rewinddir, chdir/fchdir/getcwd, unlink while open,
 * entries added during iteration, nested trees. */
#include "common.h"
#include <dirent.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <limits.h>
#include <sys/sysmacros.h>

struct linux_dirent64 { unsigned long long d_ino; long long d_off; unsigned short d_reclen; unsigned char d_type; char d_name[]; };

static int cmp(const void *a, const void *b) { return strcmp(*(char *const *)a, *(char *const *)b); }

static void list(const char *path) {
    DIR *d = opendir(path);
    if (!d) { printf("opendir %s: %s\n", path, errname(errno)); return; }
    char *names[512]; int n = 0;
    struct dirent *e;
    while ((e = readdir(d)) && n < 512) {
        char tmp[300];
        const char *t = e->d_type == DT_DIR ? "d" : e->d_type == DT_REG ? "f" : e->d_type == DT_LNK ? "l" : e->d_type == DT_FIFO ? "p" : e->d_type == DT_CHR ? "c" : e->d_type == DT_SOCK ? "s" : "?";
        snprintf(tmp, sizeof tmp, "%s:%s", e->d_name, t);
        names[n++] = strdup(tmp);
    }
    closedir(d);
    qsort(names, n, sizeof *names, cmp);
    printf("%s (%d):", path, n);
    for (int i = 0; i < n; i++) { printf(" %s", names[i]); free(names[i]); }
    printf("\n");
}

int main(void) {
    char cwd[PATH_MAX];
    mkdir("/tmp/dg", 0755);
    SYS("chdir", chdir("/tmp/dg"));
    printf("getcwd %s\n", getcwd(cwd, sizeof cwd));
    SYS("mkdir a", mkdir("a", 0755));
    SYS("mkdir a again", mkdir("a", 0755));
    SYS("mkdir nested missing parent", mkdir("x/y", 0755));
    SYS("mkdir a/b", mkdir("a/b", 0700));
    SYS("mkdir trailing slash", mkdir("c/", 0755));
    close(open("f", O_CREAT | O_WRONLY, 0644));
    SYS("mkdir under file", mkdir("f/z", 0755));
    symlink("f", "lnk");
    mkfifo("fifo", 0644);
    mknod("chr", S_IFCHR | 0644, makedev(1, 3));
    list("/tmp/dg");
    list("/tmp/dg/a/b");
    list("/tmp/dg/nope");

    /* raw getdents64 */
    int fd = open(".", O_RDONLY | O_DIRECTORY);
    char buf[4096];
    long n = syscall(SYS_getdents64, fd, buf, sizeof buf);
    int entries = 0, dot = 0, dotdot = 0, reclen_ok = 1;
    for (long off = 0; off < n;) {
        struct linux_dirent64 *e = (void *)(buf + off);
        entries++;
        if (!strcmp(e->d_name, ".")) dot = e->d_type == DT_DIR;
        if (!strcmp(e->d_name, "..")) dotdot = e->d_type == DT_DIR;
        if (e->d_reclen % 8 || e->d_reclen < 20) reclen_ok = 0;
        off += e->d_reclen;
    }
    printf("getdents64: entries %d dot %d dotdot %d reclen aligned %d\n", entries, dot, dotdot, reclen_ok);
    SYSV("getdents64 at end", syscall(SYS_getdents64, fd, buf, sizeof buf));
    lseek(fd, 0, SEEK_SET);
    SYS("getdents64 tiny buffer", syscall(SYS_getdents64, fd, buf, 10));
    SYS("getdents64 on file", syscall(SYS_getdents64, open("f", O_RDONLY), buf, sizeof buf));
    SYS("getdents64 bad fd", syscall(SYS_getdents64, 999, buf, sizeof buf));
    /* small buffer returns partial entries, iteration resumes */
    lseek(fd, 0, SEEK_SET);
    int total = 0;
    while ((n = syscall(SYS_getdents64, fd, buf, 40)) > 0)
        for (long off = 0; off < n;) { total++; off += ((struct linux_dirent64 *)(buf + off))->d_reclen; }
    printf("small-buffer iteration total %d\n", total);
    close(fd);

    /* many entries */
    mkdir("many", 0755);
    for (int i = 0; i < 300; i++) { char p[64]; snprintf(p, sizeof p, "many/file_%03d", i); close(open(p, O_CREAT | O_WRONLY, 0644)); }
    DIR *d = opendir("many");
    int cnt = 0, seen[300] = {0}, dups = 0;
    struct dirent *e;
    long pos50 = -1;
    char name50[64] = "";
    while ((e = readdir(d))) {
        if (e->d_name[0] == '.') continue;
        int k = atoi(e->d_name + 5);
        if (seen[k]++) dups++;
        cnt++;
        if (cnt == 50) { pos50 = telldir(d); }
        if (cnt == 51) snprintf(name50, sizeof name50, "%s", e->d_name);
    }
    printf("300 files: listed %d dups %d\n", cnt, dups);
    seekdir(d, pos50);
    e = readdir(d);
    printf("seekdir resumes at same entry %d\n", e && !strcmp(e->d_name, name50));
    rewinddir(d);
    cnt = 0;
    while ((e = readdir(d))) cnt++;
    printf("rewinddir count incl dots %d\n", cnt);
    closedir(d);
    /* delete while iterating: no entry returned twice, all remaining seen */
    d = opendir("many");
    cnt = 0;
    while ((e = readdir(d))) {
        if (e->d_name[0] == '.') continue;
        char p[300];
        snprintf(p, sizeof p, "many/%s", e->d_name);
        if (unlink(p) == 0) cnt++;
    }
    closedir(d);
    printf("unlinked during iteration %d\n", cnt);
    SYS("rmdir emptied", rmdir("many"));

    /* rmdir errors */
    SYS("rmdir nonempty", rmdir("a"));
    SYS("rmdir file", rmdir("f"));
    SYS("rmdir missing", rmdir("zz"));
    SYS("rmdir dot", rmdir("a/b/."));
    SYS("rmdir dotdot", rmdir("a/b/.."));
    SYS("unlink dir", unlink("a"));
    SYS("rmdir a/b", rmdir("a/b"));
    SYS("rmdir a", rmdir("a"));

    /* cwd removed */
    mkdir("gone", 0755);
    chdir("gone");
    rmdir("/tmp/dg/gone");
    errno = 0;
    char *g = getcwd(cwd, sizeof cwd);
    printf("getcwd in removed dir: %s %s\n", g ? "ok" : "fail", errname(errno));
    SYS("create in removed cwd", open("x", O_CREAT | O_WRONLY, 0644));
    int dd = open(".", O_RDONLY);
    n = syscall(SYS_getdents64, dd, buf, sizeof buf);
    printf("getdents on removed dir: %ld\n", n);
    close(dd);
    SYS("chdir ..", chdir(".."));
    printf("getcwd after .. %s\n", getcwd(cwd, sizeof cwd));

    /* fchdir, chdir errors, getcwd errors */
    int dfd = open("/tmp", O_RDONLY | O_DIRECTORY);
    SYS("fchdir", fchdir(dfd));
    printf("getcwd %s\n", getcwd(cwd, sizeof cwd));
    close(dfd);
    SYS("fchdir file", fchdir(open("/tmp/dg/f", O_RDONLY)));
    SYS("chdir file", chdir("/tmp/dg/f"));
    SYS("chdir missing", chdir("/tmp/nope"));
    errno = 0;
    g = getcwd(cwd, 3);
    printf("getcwd small buf: %s %s\n", g ? "ok" : "fail", errname(errno));
    SYSV("raw getcwd len", syscall(SYS_getcwd, cwd, sizeof cwd));
    chdir("/");
    printf("getcwd root %s\n", getcwd(cwd, sizeof cwd));
    chdir("/tmp/dg/../dg/./");
    printf("getcwd normalized %s\n", getcwd(cwd, sizeof cwd));
    chdir("/..");
    printf("root/.. %s\n", getcwd(cwd, sizeof cwd));

    /* deep tree */
    chdir("/tmp/dg");
    char path[PATH_MAX] = "deep";
    for (int i = 0; i < 30; i++) { mkdir(path, 0755); strcat(path, "/d"); }
    struct stat st;
    path[strlen(path) - 2] = 0;
    SYS("stat 30-deep", stat(path, &st));
    printf("deep is dir %d\n", S_ISDIR(st.st_mode));
    /* directory link counts */
    mkdir("nl", 0755);
    stat("nl", &st);
    printf("empty dir nlink %lu\n", (unsigned long)st.st_nlink);
    mkdir("nl/s1", 0755); mkdir("nl/s2", 0755);
    close(open("nl/file", O_CREAT | O_WRONLY, 0644));
    stat("nl", &st);
    printf("dir with 2 subdirs nlink %lu\n", (unsigned long)st.st_nlink);
    printf("dir size>=0 %d\n", st.st_size >= 0);
    /* mkdirat / unlinkat AT_REMOVEDIR */
    dfd = open("nl", O_RDONLY | O_DIRECTORY);
    SYS("mkdirat", mkdirat(dfd, "s3", 0755));
    SYS("unlinkat dir without flag", unlinkat(dfd, "s3", 0));
    SYS("unlinkat AT_REMOVEDIR", unlinkat(dfd, "s3", AT_REMOVEDIR));
    SYS("unlinkat AT_REMOVEDIR on file", unlinkat(dfd, "file", AT_REMOVEDIR));
    SYS("unlinkat bad flag", unlinkat(dfd, "file", 0x1));
    close(dfd);
    /* umask applies to mkdir */
    umask(027);
    mkdir("um", 0777);
    stat("um", &st);
    printf("mkdir with umask 027 mode %o\n", st.st_mode & 07777);
    printf("umask returns old %o\n", umask(022));
    return 0;
}
