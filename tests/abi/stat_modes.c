/* stat/fstat/lstat/fstatat/statx fields, file types, chmod/fchmod/fchmodat,
 * chown, umask, access/faccessat, utimensat/utimes timestamps, special
 * files (/dev/null, /dev/zero, /dev/urandom), mknod, statfs. */
#include "common.h"
#include <fcntl.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/sysmacros.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <utime.h>

static void show(const char *label, const struct stat *st) {
    const char *t = S_ISREG(st->st_mode) ? "reg" : S_ISDIR(st->st_mode) ? "dir" : S_ISLNK(st->st_mode) ? "lnk" :
                    S_ISCHR(st->st_mode) ? "chr" : S_ISBLK(st->st_mode) ? "blk" : S_ISFIFO(st->st_mode) ? "fifo" : S_ISSOCK(st->st_mode) ? "sock" : "?";
    printf("%s: type %s mode %04o nlink %lu uid %u gid %u size %ld blksize>0 %d\n", label, t, st->st_mode & 07777,
           (unsigned long)st->st_nlink, st->st_uid, st->st_gid, (long)st->st_size, st->st_blksize > 0);
}

int main(void) {
    struct stat st, st2;
    umask(022);
    mkdir("/tmp/sm", 0755);
    chdir("/tmp/sm");
    int fd = open("f", O_CREAT | O_RDWR | O_TRUNC, 0666);
    write(fd, "12345", 5);
    fstat(fd, &st);
    show("new file (0666 & ~022)", &st);
    stat("f", &st2);
    printf("stat==fstat ino %d dev %d\n", st.st_ino == st2.st_ino, st.st_dev == st2.st_dev);
    printf("blocks sane %d\n", st.st_blocks >= 0 && st.st_blocks <= 16);
    SYS("fchmod 4755", fchmod(fd, 04755));
    fstat(fd, &st);
    show("after fchmod", &st);
    SYS("chmod 0", chmod("f", 0));
    stat("f", &st);
    show("after chmod 0", &st);
    printf("root can still open mode-0 file %d\n", open("f", O_RDWR) >= 0);
    SYS("chmod with type bits ignored", chmod("f", S_IFDIR | 0640));
    stat("f", &st);
    show("after chmod S_IFDIR|0640", &st);
    SYS("chmod missing", chmod("nope", 0644));
    SYS("fchmodat", fchmodat(AT_FDCWD, "f", 0600, 0));
    SYS("fchmodat bad flags", fchmodat(AT_FDCWD, "f", 0600, 0x1));
    SYS("chown root", chown("f", 0, 0));
    SYS("chown 1000:1000", chown("f", 1000, 1000));
    stat("f", &st);
    printf("after chown uid %u gid %u\n", st.st_uid, st.st_gid);
    SYS("fchown -1 -1 keeps", fchown(fd, -1, -1));
    fstat(fd, &st);
    printf("after fchown(-1,-1) uid %u gid %u\n", st.st_uid, st.st_gid);
    symlink("f", "l");
    SYS("lchown", lchown("l", 7, 7));
    lstat("l", &st);
    stat("f", &st2);
    printf("lchown changed link %u, target %u\n", st.st_uid, st2.st_uid);
    show("lstat link", &st);
    SYS("fstatat nofollow", fstatat(AT_FDCWD, "l", &st, AT_SYMLINK_NOFOLLOW));
    printf("fstatat nofollow is link %d\n", S_ISLNK(st.st_mode));
    SYS("fstatat AT_EMPTY_PATH", fstatat(fd, "", &st, AT_EMPTY_PATH));
    printf("AT_EMPTY_PATH is file size %ld\n", (long)st.st_size);
    SYS("fstatat empty without flag", fstatat(fd, "", &st, 0));
    SYS("fstatat bad flags", fstatat(AT_FDCWD, "f", &st, 0x1));
    SYS("stat EFAULT", syscall(SYS_stat, "f", BADPTR));
    SYS("stat path EFAULT", syscall(SYS_stat, BADPTR, &st));

    /* chmod on fd after setuid bits: write by non-owner would clear; skip. umask */
    printf("umask old %03o\n", umask(0));
    close(open("g", O_CREAT | O_WRONLY, 0777));
    stat("g", &st);
    printf("umask 0 create 0777 -> %04o\n", st.st_mode & 07777);
    umask(077);
    close(open("h", O_CREAT | O_WRONLY, 0777));
    stat("h", &st);
    printf("umask 077 create 0777 -> %04o\n", st.st_mode & 07777);
    umask(022);

    /* access */
    chmod("g", 0);
    SYS("access F_OK", access("g", F_OK));
    SYS("access R_OK root mode0", access("g", R_OK));
    SYS("access X_OK root mode0", access("g", X_OK));
    chmod("g", 0100);
    SYS("access X_OK root mode0100", access("g", X_OK));
    SYS("access missing", access("nope", F_OK));
    SYS("access bad mode", access("g", 0x10));
    SYS("faccessat AT_EACCESS", faccessat(AT_FDCWD, "g", R_OK, AT_EACCESS));
    SYS("faccessat bad flags", faccessat(AT_FDCWD, "g", R_OK, 0x1));

    /* timestamps */
    struct timespec ts[2] = {{1000000000, 123456789}, {1200000000, 987654321}};
    SYS("utimensat", utimensat(AT_FDCWD, "g", ts, 0));
    stat("g", &st);
    printf("atime %ld.%09ld mtime %ld.%09ld\n", (long)st.st_atim.tv_sec, st.st_atim.tv_nsec, (long)st.st_mtim.tv_sec, st.st_mtim.tv_nsec);
    struct timespec now;
    clock_gettime(CLOCK_REALTIME, &now);
    printf("ctime updated to ~now %d\n", st.st_ctim.tv_sec >= now.tv_sec - 5 && st.st_ctim.tv_sec <= now.tv_sec + 1);
    struct timespec omit[2] = {{0, UTIME_OMIT}, {5, 0}};
    utimensat(AT_FDCWD, "g", omit, 0);
    stat("g", &st);
    printf("UTIME_OMIT atime kept %ld mtime %ld\n", (long)st.st_atim.tv_sec, (long)st.st_mtim.tv_sec);
    struct timespec nowt[2] = {{0, UTIME_NOW}, {0, UTIME_NOW}};
    utimensat(AT_FDCWD, "g", nowt, 0);
    stat("g", &st);
    printf("UTIME_NOW recent %d\n", st.st_mtim.tv_sec >= now.tv_sec - 5);
    SYS("utimensat NULL", utimensat(AT_FDCWD, "g", NULL, 0));
    struct timespec bad[2] = {{0, 1000000000}, {0, 0}};
    SYS("utimensat bad nsec", utimensat(AT_FDCWD, "g", bad, 0));
    struct timeval tv[2] = {{1300000000, 5}, {1400000000, 6}};
    SYS("utimes", utimes("g", tv));
    stat("g", &st);
    printf("utimes mtime %ld.%09ld\n", (long)st.st_mtim.tv_sec, st.st_mtim.tv_nsec);
    struct utimbuf ub = {1500000000, 1600000000};
    SYS("utime", utime("g", &ub));
    stat("g", &st);
    printf("utime atime %ld mtime %ld\n", (long)st.st_atime, (long)st.st_mtime);
    SYS("utimensat nofollow link", utimensat(AT_FDCWD, "l", ts, AT_SYMLINK_NOFOLLOW));
    lstat("l", &st);
    printf("link mtime %ld\n", (long)st.st_mtime);
    SYS("futimens", futimens(fd, ts));
    fstat(fd, &st);
    printf("futimens mtime %ld\n", (long)st.st_mtime);
    /* writes update mtime */
    utimensat(AT_FDCWD, "f", ts, 0);
    write(fd, "x", 1);
    fstat(fd, &st);
    printf("write bumps mtime %d\n", st.st_mtime > 1200000000);
    /* directory mtime changes on create */
    mkdir("dm", 0755);
    utimensat(AT_FDCWD, "dm", ts, 0);
    close(open("dm/new", O_CREAT | O_WRONLY, 0644));
    stat("dm", &st);
    printf("dir mtime bumped by create %d\n", st.st_mtime > 1200000000);
    close(fd);

    /* special files */
    stat("/dev/null", &st);
    show("/dev/null", &st);
    printf("/dev/null rdev %u:%u\n", major(st.st_rdev), minor(st.st_rdev));
    stat("/dev/zero", &st);
    printf("/dev/zero rdev %u:%u\n", major(st.st_rdev), minor(st.st_rdev));
    fd = open("/dev/null", O_RDWR);
    char b[16];
    SYSV("read /dev/null", read(fd, b, 16));
    SYSV("write /dev/null", write(fd, b, 16));
    SYSV("lseek /dev/null", lseek(fd, 100, SEEK_SET));
    close(fd);
    fd = open("/dev/zero", O_RDONLY);
    memset(b, 1, 16);
    SYSV("read /dev/zero", read(fd, b, 16));
    printf("zeros %d\n", b[0] == 0 && b[15] == 0);
    close(fd);
    fd = open("/dev/urandom", O_RDONLY);
    SYSV("read /dev/urandom", read(fd, b, 16));
    close(fd);
    fd = open("/dev/full", O_WRONLY);
    SYS("write /dev/full", write(fd, "x", 1));
    close(fd);
    SYS("mknod chr", mknod("mychr", S_IFCHR | 0600, makedev(1, 3)));
    stat("mychr", &st);
    show("mknod chr", &st);
    printf("rdev %u:%u\n", major(st.st_rdev), minor(st.st_rdev));
    fd = open("mychr", O_WRONLY);
    SYSV("write via mknod'd null", write(fd, "abc", 3));
    close(fd);
    SYS("mknod fifo", mknod("myfifo", S_IFIFO | 0644, 0));
    stat("myfifo", &st);
    show("mknod fifo", &st);
    SYS("mknod reg", mknod("myreg", S_IFREG | 0644, 0));
    stat("myreg", &st);
    show("mknod reg", &st);
    SYS("mknod bad type", mknod("bad", 0170000 | 0644, 0));
    SYS("mknod exists", mknod("myreg", S_IFREG | 0644, 0));

    /* directories and root */
    stat("/", &st);
    printf("/: dir %d mode %04o uid %u gid %u\n", S_ISDIR(st.st_mode), st.st_mode & 07777, st.st_uid, st.st_gid);
    stat("/tmp", &st);
    printf("/tmp is dir %d\n", S_ISDIR(st.st_mode));
    lstat("/bin/sh", &st);
    printf("/bin/sh is symlink %d\n", S_ISLNK(st.st_mode));
    stat("/proc/self", &st);
    printf("/proc/self is dir %d\n", S_ISDIR(st.st_mode));

    /* statx */
    struct statx sx;
    memset(&sx, 0, sizeof sx);
    SYS("statx", statx(AT_FDCWD, "myreg", 0, STATX_BASIC_STATS, &sx));
    printf("statx mask has basic %d mode %o size %llu\n", (sx.stx_mask & STATX_BASIC_STATS) == STATX_BASIC_STATS, sx.stx_mode & 07777, (unsigned long long)sx.stx_size);
    SYS("statx bad flags", statx(AT_FDCWD, "myreg", 0x80000000, STATX_BASIC_STATS, &sx));
    SYS("statx missing", statx(AT_FDCWD, "missing", 0, STATX_BASIC_STATS, &sx));

    /* statfs on tmpfs */
    struct statfs sf;
    SYS("statfs /tmp", statfs("/tmp", &sf));
    printf("tmpfs magic %d bsize>0 %d\n", sf.f_type == 0x01021994, sf.f_bsize > 0);
    SYS("statfs /proc", statfs("/proc", &sf));
    printf("proc magic %d\n", sf.f_type == 0x9fa0);
    SYS("statfs missing", statfs("/nope", &sf));
    return 0;
}
