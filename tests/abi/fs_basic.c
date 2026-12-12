/* Basic file I/O: open flags, read/write, lseek, pread/pwrite, readv/writev,
 * truncate, O_APPEND, O_TRUNC, O_EXCL, holes, sendfile, copy_file_range. */
#include "common.h"
#include <fcntl.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/sendfile.h>

int main(void) {
    mkdir("/tmp/fs_basic", 0755);
    chdir("/tmp/fs_basic");
    char buf[256];

    int fd = open("a.txt", O_CREAT | O_RDWR | O_TRUNC, 0644);
    CHECK("open create fd>=3", fd >= 3);
    SYSV("write 11", write(fd, "hello world", 11));
    SYSV("lseek cur", lseek(fd, 0, SEEK_CUR));
    SYSV("lseek set 0", lseek(fd, 0, SEEK_SET));
    memset(buf, 0, sizeof buf);
    SYSV("read all", read(fd, buf, sizeof buf));
    printf("read content: %s\n", buf);
    SYSV("read at eof", read(fd, buf, sizeof buf));
    SYSV("lseek end -5", lseek(fd, -5, SEEK_END));
    memset(buf, 0, sizeof buf);
    SYSV("read tail", read(fd, buf, 3));
    printf("tail: %s\n", buf);
    SYS("lseek negative", lseek(fd, -100, SEEK_SET));
    SYS("lseek bad whence", lseek(fd, 0, 42));

    /* pread/pwrite don't move the offset */
    off_t before = lseek(fd, 2, SEEK_SET);
    memset(buf, 0, sizeof buf);
    SYSV("pread 5@6", pread(fd, buf, 5, 6));
    printf("pread: %s\n", buf);
    SYSV("offset unchanged", lseek(fd, 0, SEEK_CUR) == before);
    SYSV("pwrite 5@0", pwrite(fd, "HELLO", 5, 0));
    SYSV("pread past eof", pread(fd, buf, 10, 1000));
    SYS("pread negative off", pread(fd, buf, 1, -1));
    lseek(fd, 0, SEEK_SET);
    memset(buf, 0, sizeof buf);
    read(fd, buf, sizeof buf);
    printf("after pwrite: %s\n", buf);

    /* holes */
    SYSV("lseek hole", lseek(fd, 4096 * 3, SEEK_SET));
    SYSV("write past hole", write(fd, "Z", 1));
    struct stat st;
    fstat(fd, &st);
    printf("size with hole: %ld\n", (long)st.st_size);
    SYSV("pread hole", pread(fd, buf, 4, 4096));
    printf("hole zero %d\n", buf[0] == 0 && buf[1] == 0 && buf[2] == 0 && buf[3] == 0);

    /* ftruncate shrink/extend */
    SYS("ftruncate 4", ftruncate(fd, 4));
    fstat(fd, &st);
    printf("size after trunc: %ld\n", (long)st.st_size);
    SYS("ftruncate 100", ftruncate(fd, 100));
    fstat(fd, &st);
    printf("size after extend: %ld\n", (long)st.st_size);
    memset(buf, 'x', sizeof buf);
    SYSV("pread extended", pread(fd, buf, 10, 2));
    printf("extended bytes: %c%c %d%d\n", buf[0], buf[1], buf[2], buf[9]);
    SYS("ftruncate negative", ftruncate(fd, -1));
    SYS("truncate path 3", truncate("a.txt", 3));
    fstat(fd, &st);
    printf("size after truncate(): %ld\n", (long)st.st_size);
    close(fd);

    /* O_APPEND */
    fd = open("a.txt", O_WRONLY | O_APPEND);
    lseek(fd, 0, SEEK_SET);
    write(fd, "++", 2);
    SYSV("append offset", lseek(fd, 0, SEEK_CUR));
    SYSV("pwrite on append", pwrite(fd, "!", 1, 0));
    close(fd);
    fd = open("a.txt", O_RDONLY);
    memset(buf, 0, sizeof buf);
    SYSV("read appended", read(fd, buf, sizeof buf));
    printf("appended: %s\n", buf);
    SYS("write on rdonly", write(fd, "x", 1));
    close(fd);
    fd = open("a.txt", O_WRONLY);
    SYS("read on wronly", read(fd, buf, 1));
    close(fd);

    /* O_TRUNC, O_EXCL */
    fd = open("a.txt", O_WRONLY | O_TRUNC);
    fstat(fd, &st);
    printf("O_TRUNC size: %ld\n", (long)st.st_size);
    close(fd);
    SYS("O_EXCL existing", open("a.txt", O_CREAT | O_EXCL | O_WRONLY, 0644));
    fd = open("b.txt", O_CREAT | O_EXCL | O_WRONLY, 0600);
    CHECK("O_EXCL new ok", fd >= 0);
    close(fd);
    SYS("open missing", open("nope.txt", O_RDONLY));
    SYS("creat()", creat("c.txt", 0644));

    /* readv/writev */
    fd = open("v.txt", O_CREAT | O_RDWR | O_TRUNC, 0644);
    struct iovec iov[3] = {{"abc", 3}, {"", 0}, {"defgh", 5}};
    SYSV("writev", writev(fd, iov, 3));
    lseek(fd, 0, SEEK_SET);
    char b1[2], b2[4], b3[10] = {0};
    struct iovec riov[3] = {{b1, 2}, {b2, 4}, {b3, 10}};
    SYSV("readv", readv(fd, riov, 3));
    printf("readv: %.2s|%.4s|%s\n", b1, b2, b3);
    struct iovec piov[1] = {{"XY", 2}};
    SYSV("pwritev", pwritev(fd, piov, 1, 1));
    char pb[8] = {0};
    struct iovec priov[1] = {{pb, 7}};
    SYSV("preadv", preadv(fd, priov, 1, 0));
    printf("preadv: %s\n", pb);
    SYS("writev negative len", writev(fd, (struct iovec[]){{"a", (size_t)-1}}, 1));
    SYS("readv iovcnt -1", readv(fd, riov, -1));
    close(fd);

    /* large write/read spanning pages */
    fd = open("big", O_CREAT | O_RDWR | O_TRUNC, 0644);
    static char big[200000], big2[200000];
    for (int i = 0; i < (int)sizeof big; i++) big[i] = (char)(i * 7 + 3);
    SYSV("big write", write(fd, big, sizeof big));
    lseek(fd, 0, SEEK_SET);
    long tot = 0, n;
    while ((n = read(fd, big2 + tot, sizeof big2 - tot)) > 0) tot += n;
    printf("big read %ld same %d\n", tot, memcmp(big, big2, sizeof big) == 0);

    /* sendfile and copy_file_range */
    int out = open("copy", O_CREAT | O_RDWR | O_TRUNC, 0644);
    off_t off = 100;
    SYSV("sendfile", sendfile(out, fd, &off, 1000));
    SYSV("sendfile off", off);
    off_t in_off = 0;
    SYSV("copy_file_range", copy_file_range(fd, &in_off, out, NULL, 500, 0));
    fstat(out, &st);
    printf("copy size: %ld\n", (long)st.st_size);
    pread(out, big2, 1000, 0);
    printf("sendfile data ok %d\n", memcmp(big2, big + 100, 1000) == 0);
    pread(out, big2, 500, 1000);
    printf("cfr data ok %d\n", memcmp(big2, big, 500) == 0);
    close(out);
    close(fd);

    /* fsync/fdatasync/sync */
    fd = open("big", O_RDONLY);
    SYS("fsync", fsync(fd));
    SYS("fdatasync", fdatasync(fd));
    close(fd);
    sync();
    SYS("fsync bad fd", fsync(999));

    /* O_DIRECTORY / O_NOFOLLOW / O_PATH */
    SYS("O_DIRECTORY on file", open("big", O_RDONLY | O_DIRECTORY));
    fd = open(".", O_RDONLY | O_DIRECTORY);
    CHECK("O_DIRECTORY on dir", fd >= 0);
    SYS("read on dir", read(fd, buf, 10));
    SYS("write-open dir", open(".", O_WRONLY));
    close(fd);
    symlink("big", "lnk");
    SYS("O_NOFOLLOW symlink", open("lnk", O_RDONLY | O_NOFOLLOW));
    fd = open("lnk", O_PATH | O_NOFOLLOW);
    CHECK("O_PATH|O_NOFOLLOW ok", fd >= 0);
    SYS("read on O_PATH", read(fd, buf, 1));
    fstat(fd, &st);
    CHECK("O_PATH fstat is link", S_ISLNK(st.st_mode));
    close(fd);

    /* openat relative to dirfd */
    mkdir("sub", 0755);
    int dfd = open("sub", O_RDONLY | O_DIRECTORY);
    fd = openat(dfd, "in.txt", O_CREAT | O_WRONLY, 0644);
    write(fd, "q", 1);
    close(fd);
    SYS("stat sub/in.txt", stat("sub/in.txt", &st));
    SYS("openat bad dirfd", openat(999, "in.txt", O_RDONLY));
    SYS("openat absolute ignores dirfd", openat(999, "/tmp/fs_basic/big", O_RDONLY));
    int ffd = open("big", O_RDONLY);
    SYS("openat file as dirfd", openat(ffd, "x", O_RDONLY));
    close(ffd);
    close(dfd);

    /* fd numbers: lowest available */
    int a = open("big", O_RDONLY), b = open("big", O_RDONLY);
    close(a);
    int c = open("big", O_RDONLY);
    CHECK("lowest fd reused", c == a);
    close(b); close(c);
    SYS("close bad", close(-1));
    SYS("close twice", close(c));
    return 0;
}
