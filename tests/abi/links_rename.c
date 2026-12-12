/* Hard links, symlinks, readlink, rename/renameat2 semantics, unlink of open
 * files, symlink loops, path resolution through links. */
#include "common.h"
#include <fcntl.h>
#include <limits.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <linux/fs.h>

static void wr(const char *p, const char *s) { int fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0644); write(fd, s, strlen(s)); close(fd); }
static const char *rd(const char *p) {
    static char b[64]; memset(b, 0, sizeof b);
    int fd = open(p, O_RDONLY);
    if (fd < 0) return errname(errno);
    read(fd, b, 63); close(fd); return b;
}

int main(void) {
    struct stat st, st2;
    char buf[PATH_MAX];
    mkdir("/tmp/lr", 0755);
    chdir("/tmp/lr");

    /* hard links */
    wr("a", "AAA");
    SYS("link", link("a", "b"));
    stat("a", &st); stat("b", &st2);
    printf("same inode %d nlink %lu\n", st.st_ino == st2.st_ino, (unsigned long)st.st_nlink);
    wr("b", "BBB");
    printf("write via link visible: %s\n", rd("a"));
    SYS("link exists", link("a", "b"));
    SYS("link missing", link("zz", "c"));
    mkdir("d", 0755);
    SYS("link dir", link("d", "dl"));
    SYS("unlink a", unlink("a"));
    stat("b", &st);
    printf("after unlink nlink %lu content %s\n", (unsigned long)st.st_nlink, rd("b"));
    SYS("linkat", linkat(AT_FDCWD, "b", AT_FDCWD, "c", 0));
    SYS("linkat bad flags", linkat(AT_FDCWD, "b", AT_FDCWD, "c2", 0x1));

    /* unlink open file: data stays until close */
    int fd = open("b", O_RDWR);
    unlink("b"); unlink("c");
    SYS("stat unlinked", stat("b", &st));
    fstat(fd, &st);
    printf("fstat unlinked nlink %lu size %ld\n", (unsigned long)st.st_nlink, (long)st.st_size);
    write(fd, "+", 1);
    char tb[8] = {0};
    pread(fd, tb, 7, 0);
    printf("still readable %s\n", tb);
    close(fd);

    /* symlinks */
    wr("target", "TGT");
    SYS("symlink", symlink("target", "sl"));
    SYS("symlink exists", symlink("target", "sl"));
    printf("read through symlink %s\n", rd("sl"));
    lstat("sl", &st);
    stat("sl", &st2);
    printf("lstat is link %d size %ld; stat is reg %d\n", S_ISLNK(st.st_mode), (long)st.st_size, S_ISREG(st2.st_mode));
    printf("symlink perms %o\n", st.st_mode & 0777);
    memset(buf, 0, sizeof buf);
    SYSV("readlink", readlink("sl", buf, sizeof buf));
    printf("readlink value %s\n", buf);
    memset(buf, 0, sizeof buf);
    SYSV("readlink truncated", readlink("sl", buf, 3));
    printf("truncated value %s\n", buf);
    SYS("readlink not link", readlink("target", buf, sizeof buf));
    SYS("readlink missing", readlink("nolink", buf, sizeof buf));
    SYS("readlink zero size", readlink("sl", buf, 0));
    symlink("nowhere", "dangling");
    SYS("open dangling", open("dangling", O_RDONLY));
    fd = open("dangling", O_CREAT | O_WRONLY, 0644);
    printf("O_CREAT through dangling link creates target: %d\n", fd >= 0 && access("nowhere", F_OK) == 0);
    close(fd);
    SYS("O_CREAT|O_EXCL on symlink", open("sl", O_CREAT | O_EXCL | O_WRONLY, 0644));
    SYS("lstat dangling", lstat("dangling", &st));
    SYS("symlink empty target", symlink("", "empty"));
    /* loops */
    symlink("loop2", "loop1");
    symlink("loop1", "loop2");
    SYS("open loop", open("loop1", O_RDONLY));
    SYS("stat loop", stat("loop1", &st));
    /* chain of 30 links: under the 40 limit */
    char prev[32] = "target", cur[32];
    for (int i = 0; i < 30; i++) { snprintf(cur, sizeof cur, "ch%d", i); symlink(prev, cur); strcpy(prev, cur); }
    printf("30-link chain: %s\n", rd(prev));
    for (int i = 30; i < 45; i++) { snprintf(cur, sizeof cur, "ch%d", i); symlink(prev, cur); strcpy(prev, cur); }
    printf("45-link chain: %s\n", rd(prev));
    /* directory symlinks and .. */
    mkdir("d/sub", 0755);
    wr("d/sub/f", "SUBF");
    symlink("d/sub", "dsl");
    printf("through dir link: %s\n", rd("dsl/f"));
    symlink("/tmp/lr/d", "abs");
    printf("absolute link: %s\n", rd("abs/sub/f"));
    symlink("../sub/f", "d/sub/rel");
    printf("relative link resolved from link dir: %s\n", rd("d/sub/rel"));
    SYS("trailing slash on file link", stat("sl/", &st));
    SYS("trailing slash on dir link", lstat("dsl/", &st));
    printf("lstat dsl/ follows: is dir %d\n", S_ISDIR(st.st_mode));
    SYS("ENOTDIR through file", stat("target/x", &st));
    SYS("unlink symlink to dir", unlink("dsl"));
    SYS("rmdir via symlink", rmdir("abs"));
    /* readlinkat/symlinkat */
    int dfd = open("d", O_RDONLY | O_DIRECTORY);
    SYS("symlinkat", symlinkat("sub/f", dfd, "atl"));
    memset(buf, 0, sizeof buf);
    readlinkat(dfd, "atl", buf, sizeof buf);
    printf("readlinkat %s\n", buf);
    printf("via dirfd: %s\n", rd("d/atl"));
    close(dfd);

    /* rename */
    wr("r1", "R1"); wr("r2", "R2");
    SYS("rename over file", rename("r1", "r2"));
    printf("r2 now %s; r1 %s\n", rd("r2"), access("r1", F_OK) ? "gone" : "exists");
    SYS("rename missing", rename("r1", "r3"));
    SYS("rename to self", rename("r2", "r2"));
    mkdir("rd1", 0755); mkdir("rd2", 0755); mkdir("rd3", 0755);
    wr("rd3/x", "x");
    SYS("rename dir over empty dir", rename("rd1", "rd2"));
    SYS("rename dir over nonempty dir", rename("rd2", "rd3"));
    SYS("rename file over dir", rename("r2", "rd3"));
    SYS("rename dir over file", rename("rd2", "r2"));
    SYS("rename dir into itself", rename("rd2", "rd2/inner"));
    SYS("rename .", rename(".", "dot"));
    SYS("rename into missing dir", rename("r2", "nodir/r2"));
    SYS("rename dir with contents", rename("rd3", "rd4"));
    printf("moved contents: %s\n", rd("rd4/x"));
    SYS("rename across dirs", rename("r2", "rd4/r2"));
    printf("moved file: %s\n", rd("rd4/r2"));
    /* hard links to the same file: rename is a no-op */
    wr("h1", "H"); link("h1", "h2");
    SYS("rename between hard links", rename("h1", "h2"));
    printf("both remain: %d %d\n", access("h1", F_OK) == 0, access("h2", F_OK) == 0);
    /* rename a symlink renames the link */
    SYS("rename symlink", rename("sl", "sl2"));
    lstat("sl2", &st);
    printf("renamed link still link %d target intact %s\n", S_ISLNK(st.st_mode), rd("target"));
    /* open fd survives rename */
    fd = open("rd4/r2", O_RDONLY);
    rename("rd4/r2", "moved");
    memset(tb, 0, sizeof tb);
    read(fd, tb, 7);
    printf("fd after rename reads %s\n", tb);
    close(fd);

    /* renameat2 flags */
    wr("n1", "N1"); wr("n2", "N2");
    SYS("RENAME_NOREPLACE existing", syscall(SYS_renameat2, AT_FDCWD, "n1", AT_FDCWD, "n2", RENAME_NOREPLACE));
    SYS("RENAME_NOREPLACE new", syscall(SYS_renameat2, AT_FDCWD, "n1", AT_FDCWD, "n3", RENAME_NOREPLACE));
    SYS("RENAME_EXCHANGE", syscall(SYS_renameat2, AT_FDCWD, "n2", AT_FDCWD, "n3", RENAME_EXCHANGE));
    printf("exchanged: n2=%s", rd("n2")); printf(" n3=%s\n", rd("n3"));
    SYS("RENAME_EXCHANGE missing", syscall(SYS_renameat2, AT_FDCWD, "n2", AT_FDCWD, "n9", RENAME_EXCHANGE));
    SYS("renameat2 both flags", syscall(SYS_renameat2, AT_FDCWD, "n2", AT_FDCWD, "n3", RENAME_EXCHANGE | RENAME_NOREPLACE));
    SYS("renameat2 bad flag", syscall(SYS_renameat2, AT_FDCWD, "n2", AT_FDCWD, "n3", 0x100));

    /* unlink errors */
    SYS("unlink missing", unlink("nothere"));
    SYS("unlink through file", unlink("target/x"));
    SYS("unlink empty path", unlink(""));
    SYS("unlink dotdot", unlink(".."));

    /* name length */
    char longname[300];
    memset(longname, 'n', 255); longname[255] = 0;
    fd = open(longname, O_CREAT | O_WRONLY, 0644);
    printf("255-char name ok %d\n", fd >= 0);
    close(fd);
    memset(longname, 'n', 256); longname[256] = 0;
    SYS("256-char name", open(longname, O_CREAT | O_WRONLY, 0644));
    char *huge = malloc(5000);
    memset(huge, 'a', 4999); huge[4999] = 0;
    for (int i = 100; i < 4999; i += 100) huge[i] = '/';
    SYS("path > PATH_MAX", open(huge, O_RDONLY));
    return 0;
}
