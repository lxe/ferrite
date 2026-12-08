/* Kernel regression tests (Linux-differential):
 * 1. epoll EPOLL_CTL_DEL + fd reuse (no stale event / duplicate event UAF)
 * 2. madvise(MADV_DONTNEED) on PROT_NONE pages (SW_PROTNONE must drop & zero-fill)
 * 3. AF_NETLINK NETLINK_ROUTE (RTM_GETLINK, RTM_GETADDR, RTM_GETROUTE dump framing)
 */
#define _GNU_SOURCE
#include "common.h"
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <linux/stat.h>

#ifndef P_PIDFD
#define P_PIDFD 3
#endif

static void test_epoll_del_reuse(void) {
    int ep = epoll_create1(EPOLL_CLOEXEC);
    CHECK("ep create", ep >= 0);

    int e1 = eventfd(1, EFD_NONBLOCK | EFD_CLOEXEC);
    CHECK("e1 create", e1 >= 0);

    struct epoll_event ev = { .events = EPOLLIN, .data.u64 = 0x1111 };
    SYS("ep add e1", epoll_ctl(ep, EPOLL_CTL_ADD, e1, &ev));

    /* Trigger another wakeup so e1 is queued in the ready list, then DEL before wait */
    uint64_t one = 1;
    (void)write(e1, &one, 8);
    SYS("ep del e1", epoll_ctl(ep, EPOLL_CTL_DEL, e1, NULL));

    /* Reuse the exact same numeric fd with a brand-new eventfd & data cookie */
    int old_fd = e1;
    close(e1);
    int e2 = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    CHECK("fd reused", e2 == old_fd);

    /* Must see 0 events (no stale 0x1111 from deleted e1) */
    struct epoll_event out[4];
    int n = epoll_wait(ep, out, 4, 0);
    printf("after del+reuse empty wait: %d\n", n);

    /* Add e2 with cookie 0x2222, wake twice, verify single coalesced 0x2222 event */
    ev.events = EPOLLIN;
    ev.data.u64 = 0x2222;
    SYS("ep add e2", epoll_ctl(ep, EPOLL_CTL_ADD, e2, &ev));
    (void)write(e2, &one, 8);
    (void)write(e2, &one, 8);
    n = epoll_wait(ep, out, 4, 0);
    printf("e2 wait count=%d cookie=%#llx\n", n, n > 0 ? (unsigned long long)out[0].data.u64 : 0ULL);

    close(e2);
    close(ep);
}

static void test_madvise_protnone(void) {
    size_t sz = 8192;
    unsigned char *p = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK("mmap ok", p != MAP_FAILED);
    memset(p, 0xA5, sz);
    CHECK("dirty check", p[0] == 0xA5 && p[4096] == 0xA5);

    SYS("mprotect NONE", mprotect(p, sz, PROT_NONE));
    SYS("madvise DONTNEED on NONE", madvise(p, sz, MADV_DONTNEED));
    SYS("mprotect RW", mprotect(p, sz, PROT_READ | PROT_WRITE));

    int all_zero = 1;
    for (size_t i = 0; i < sz; i++) {
        if (p[i] != 0) { all_zero = 0; break; }
    }
    CHECK("pages zeroed after DONTNEED on PROT_NONE", all_zero);
    SYS("munmap", munmap(p, sz));
}

static void nl_dump(int fd, uint16_t type, const char *label, int check_entries) {
    struct {
        struct nlmsghdr hdr;
        struct rtgenmsg gen;
    } req;
    memset(&req, 0, sizeof req);
    req.hdr.nlmsg_len = sizeof req;
    req.hdr.nlmsg_type = type;
    req.hdr.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    req.hdr.nlmsg_seq = type;
    req.gen.rtgen_family = AF_UNSPEC;

    struct sockaddr_nl dst = { .nl_family = AF_NETLINK };
    ssize_t sent = sendto(fd, &req, sizeof req, 0, (struct sockaddr *)&dst, sizeof dst);
    CHECK(label, sent == (ssize_t)sizeof req);

    unsigned char buf[16384];
    int got_done = 0;
    int entries = 0;
    for (int iter = 0; iter < 8 && !got_done; iter++) {
        ssize_t n = recv(fd, buf, sizeof buf, 0);
        if (n <= 0) break;
        for (struct nlmsghdr *h = (struct nlmsghdr *)buf; NLMSG_OK(h, (size_t)n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type == NLMSG_DONE) { got_done = 1; break; }
            if (h->nlmsg_type == NLMSG_ERROR) { break; }
            entries++;
        }
    }
    if (check_entries)
        printf("%s done=%d has_entries=%d\n", label, got_done, entries > 0);
    else
        printf("%s done=%d\n", label, got_done);
}

static void test_netlink_route(void) {
    int fd = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    CHECK("netlink socket", fd >= 0);
    struct sockaddr_nl sa = { .nl_family = AF_NETLINK };
    SYS("netlink bind", bind(fd, (struct sockaddr *)&sa, sizeof sa));
    nl_dump(fd, RTM_GETLINK, "RTM_GETLINK", 1);
    nl_dump(fd, RTM_GETADDR, "RTM_GETADDR", 0);
    nl_dump(fd, RTM_GETROUTE, "RTM_GETROUTE", 0);
    close(fd);
}

static void test_pidfd_and_sysfs_uevent(void) {
    /* 1. pidfd_open + pidfd_send_signal + poll + waitid(P_PIDFD) */
    int pfd_pipe[2];
    pipe(pfd_pipe);
    pid_t child = fork();
    if (child == 0) {
        close(pfd_pipe[1]);
        char c;
        (void)read(pfd_pipe[0], &c, 1);
        _exit(0);
    }
    close(pfd_pipe[0]);
    int pidfd = (int)syscall(SYS_pidfd_open, child, 0);
    CHECK("pidfd_open >= 0", pidfd >= 0);
    struct pollfd p = { .fd = pidfd, .events = POLLIN };
    CHECK("pidfd poll alive == 0", poll(&p, 1, 0) == 0);
    CHECK("pidfd_send_signal SIGTERM", syscall(SYS_pidfd_send_signal, pidfd, SIGTERM, NULL, 0) == 0);
    CHECK("pidfd poll dead == 1", poll(&p, 1, 2000) == 1 && (p.revents & POLLIN));
    siginfo_t si;
    memset(&si, 0, sizeof si);
    CHECK("waitid P_PIDFD", waitid(P_PIDFD, pidfd, &si, WEXITED) == 0 && si.si_pid == child);
    close(pidfd);
    close(pfd_pipe[1]);

    /* 2. sysfs magic + statx STATX_MNT_ID */
    struct statfs sf;
    CHECK("statfs /sys SYSFS_MAGIC", statfs("/sys", &sf) == 0 && (unsigned long)sf.f_type == 0x62656572UL);
    struct statx stx;
    memset(&stx, 0, sizeof stx);
    CHECK("statx STATX_MNT_ID", syscall(SYS_statx, AT_FDCWD, "/sys", 0, STATX_BASIC_STATS | STATX_MNT_ID, &stx) == 0 &&
          (stx.stx_mask & STATX_MNT_ID) && stx.stx_mnt_id > 0);

    /* 3. NETLINK_KOBJECT_UEVENT multicast group 2 + SO_PASSCRED */
    int rx = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT);
    int tx = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT);
    CHECK("uevent sockets", rx >= 0 && tx >= 0);
    int one = 1;
    CHECK("uevent SO_PASSCRED", setsockopt(rx, SOL_SOCKET, SO_PASSCRED, &one, sizeof one) == 0);
    struct sockaddr_nl sa_rx = { .nl_family = AF_NETLINK, .nl_groups = 2 };
    CHECK("uevent bind group 2", bind(rx, (struct sockaddr *)&sa_rx, sizeof sa_rx) == 0);

    const char msg[] = "libudev\0test-uevent";
    struct sockaddr_nl dst = { .nl_family = AF_NETLINK, .nl_groups = 2 };
    CHECK("uevent sendto group 2", sendto(tx, msg, sizeof msg, 0, (struct sockaddr *)&dst, sizeof dst) == (ssize_t)sizeof msg);

    char rbuf[64] = {0};
    char cbuf[64] = {0};
    struct sockaddr_nl src = {0};
    struct iovec iov = { rbuf, sizeof rbuf };
    struct msghdr mh = {
        .msg_name = &src, .msg_namelen = sizeof src,
        .msg_iov = &iov, .msg_iovlen = 1,
        .msg_control = cbuf, .msg_controllen = sizeof cbuf,
    };
    ssize_t rn = recvmsg(rx, &mh, MSG_DONTWAIT);
    int got_cred = 0;
    for (struct cmsghdr *cm = CMSG_FIRSTHDR(&mh); cm; cm = CMSG_NXTHDR(&mh, cm)) {
        if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_CREDENTIALS) {
            struct ucred *uc = (struct ucred *)CMSG_DATA(cm);
            if (uc->pid == getpid() && uc->uid == 0) got_cred = 1;
        }
    }
    CHECK("uevent recvmsg + SCM_CREDENTIALS", rn == (ssize_t)sizeof msg && memcmp(rbuf, msg, sizeof msg) == 0 && got_cred);
    close(rx);
    close(tx);
}

int main(void) {
    test_epoll_del_reuse();
    test_madvise_protnone();
    test_netlink_route();
    test_pidfd_and_sysfs_uevent();
    return 0;
}
