/* Shared helpers for conformance tests. Every check prints one line so a diff
 * against mainline Linux pinpoints the failing check. Never print PIDs,
 * addresses, inode numbers, times or kernel version strings. */
#ifndef FERRITE_TEST_COMMON_H
#define FERRITE_TEST_COMMON_H
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

__attribute__((constructor)) static void common_init(void) {
    /* Same buffering whether stdout is a tty or not, and no duplicated
     * buffers across fork. */
    setvbuf(stdout, NULL, _IOLBF, 0);
}

static const char *errname(int e) {
    switch (e) {
    case 0: return "OK";
    case EPERM: return "EPERM"; case ENOENT: return "ENOENT"; case ESRCH: return "ESRCH";
    case EINTR: return "EINTR"; case EIO: return "EIO"; case ENXIO: return "ENXIO";
    case E2BIG: return "E2BIG"; case ENOEXEC: return "ENOEXEC"; case EBADF: return "EBADF";
    case ECHILD: return "ECHILD"; case EAGAIN: return "EAGAIN"; case ENOMEM: return "ENOMEM";
    case EACCES: return "EACCES"; case EFAULT: return "EFAULT"; case EBUSY: return "EBUSY";
    case EEXIST: return "EEXIST"; case EXDEV: return "EXDEV"; case ENODEV: return "ENODEV";
    case ENOTDIR: return "ENOTDIR"; case EISDIR: return "EISDIR"; case EINVAL: return "EINVAL";
    case ENFILE: return "ENFILE"; case EMFILE: return "EMFILE"; case ENOTTY: return "ENOTTY";
    case ETXTBSY: return "ETXTBSY"; case EFBIG: return "EFBIG"; case ENOSPC: return "ENOSPC";
    case ESPIPE: return "ESPIPE"; case EROFS: return "EROFS"; case EMLINK: return "EMLINK";
    case EPIPE: return "EPIPE"; case EDOM: return "EDOM"; case ERANGE: return "ERANGE";
    case EDEADLK: return "EDEADLK"; case ENAMETOOLONG: return "ENAMETOOLONG";
    case ENOLCK: return "ENOLCK"; case ENOSYS: return "ENOSYS"; case ENOTEMPTY: return "ENOTEMPTY";
    case ELOOP: return "ELOOP"; case ENOMSG: return "ENOMSG"; case EOVERFLOW: return "EOVERFLOW";
    case ENOTSOCK: return "ENOTSOCK"; case EDESTADDRREQ: return "EDESTADDRREQ";
    case EMSGSIZE: return "EMSGSIZE"; case EPROTOTYPE: return "EPROTOTYPE";
    case ENOPROTOOPT: return "ENOPROTOOPT"; case EPROTONOSUPPORT: return "EPROTONOSUPPORT";
    case EOPNOTSUPP: return "EOPNOTSUPP"; case EAFNOSUPPORT: return "EAFNOSUPPORT";
    case EADDRINUSE: return "EADDRINUSE"; case EADDRNOTAVAIL: return "EADDRNOTAVAIL";
    case ECONNRESET: return "ECONNRESET"; case EISCONN: return "EISCONN";
    case ENOTCONN: return "ENOTCONN"; case ETIMEDOUT: return "ETIMEDOUT";
    case ECONNREFUSED: return "ECONNREFUSED"; case EALREADY: return "EALREADY";
    case EINPROGRESS: return "EINPROGRESS"; case ECANCELED: return "ECANCELED";
    case EOWNERDEAD: return "EOWNERDEAD"; case ENOTRECOVERABLE: return "ENOTRECOVERABLE";
    case EBADMSG: return "EBADMSG"; case ENODATA: return "ENODATA";
    }
    static char buf[32];
    snprintf(buf, sizeof buf, "errno%d", e);
    return buf;
}

/* CHECK("name", cond): prints "name 1" or "name 0". */
#define CHECK(name, cond) printf("%s %d\n", (name), (cond) ? 1 : 0)
/* SYS("name", call): prints "name: OK" on success (>=0), else the errno name. */
#define SYS(name, call) do { errno = 0; long r_ = (long)(call); \
    printf("%s: %s\n", (name), r_ < 0 ? errname(errno) : "OK"); } while (0)
/* SYSV("name", call): prints the return value on success, else the errno name. */
#define SYSV(name, call) do { errno = 0; long r_ = (long)(call); \
    if (r_ < 0) printf("%s: %s\n", (name), errname(errno)); \
    else printf("%s: %ld\n", (name), r_); } while (0)

/* A pointer that is never mapped in user space. */
#define BADPTR ((void *)0x10)

static inline long ms_between(const struct timespec *a, const struct timespec *b) {
    return (b->tv_sec - a->tv_sec) * 1000L + (b->tv_nsec - a->tv_nsec) / 1000000L;
}
#endif
