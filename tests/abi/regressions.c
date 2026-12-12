/* Kernel regression tests (Linux-differential):
 * 1. epoll EPOLL_CTL_DEL + fd reuse (no stale event / duplicate event UAF)
 * 2. madvise(MADV_DONTNEED) on PROT_NONE pages (SW_PROTNONE must drop & zero-fill)
 * 3. AF_NETLINK NETLINK_ROUTE (RTM_GETLINK, RTM_GETADDR, RTM_GETROUTE dump framing)
 */
#define _GNU_SOURCE
#include "common.h"
#include <fcntl.h>
#include <grp.h>
#include <net/if.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>

#ifndef STATX_BASIC_STATS
#define STATX_BASIC_STATS 0x07ffU
#endif
#ifndef STATX_MNT_ID
#define STATX_MNT_ID 0x1000U
#endif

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
    /* Older musl (Ubuntu's) has no stx_mnt_id member, so read it at its
     * kernel ABI offset (0x90) instead. */
    union { struct statx s; unsigned char raw[256]; } stx;
    memset(&stx, 0, sizeof stx);
    int stx_rc = (int)syscall(SYS_statx, AT_FDCWD, "/sys", 0, STATX_BASIC_STATS | STATX_MNT_ID, &stx);
    uint64_t stx_mnt_id;
    memcpy(&stx_mnt_id, stx.raw + 0x90, sizeof stx_mnt_id);
    CHECK("statx STATX_MNT_ID", stx_rc == 0 && (stx.s.stx_mask & STATX_MNT_ID) && stx_mnt_id > 0);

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

static void test_supplementary_groups(void) {
    const gid_t grp = 983;
    const char *f_path = "/tmp/supp_grp_file";
    const char *d_path = "/tmp/supp_grp_dir";
    const char *e_path = "/tmp/supp_grp_exec";

    unlink(f_path);
    unlink("/tmp/supp_grp_dir/x");
    rmdir(d_path);
    unlink(e_path);

    int fd = open(f_path, O_CREAT | O_RDWR | O_TRUNC, 0660);
    CHECK("supp file create", fd >= 0);
    CHECK("supp file fchown", fchown(fd, 0, grp) == 0);
    CHECK("supp file fchmod", fchmod(fd, 0660) == 0);
    close(fd);

    CHECK("supp dir mkdir", mkdir(d_path, 0770) == 0);
    CHECK("supp dir chown", chown(d_path, 0, grp) == 0);
    CHECK("supp dir chmod", chmod(d_path, 0770) == 0);

    int efd = open(e_path, O_CREAT | O_RDWR | O_TRUNC, 0750);
    CHECK("supp exec create", efd >= 0);
    const char shebang[] = "#!/nonexistent_interp_supp_test\n";
    CHECK("supp exec write", write(efd, shebang, sizeof(shebang) - 1) == (ssize_t)(sizeof(shebang) - 1));
    CHECK("supp exec fchown", fchown(efd, 0, grp) == 0);
    CHECK("supp exec fchmod", fchmod(efd, 0750) == 0);
    close(efd);

    /* Child WITH supplementary group 983 (e.g. video) */
    pid_t p1 = fork();
    CHECK("supp fork 1", p1 >= 0);
    if (p1 == 0) {
        gid_t gs[1] = { grp };
        if (setgroups(1, gs) != 0) _exit(10);
        if (setgid(1000) != 0) _exit(11);
        if (setuid(1000) != 0) _exit(12);
        int rfd = open(f_path, O_RDWR);
        if (rfd < 0) _exit(13);
        close(rfd);
        if (access(f_path, R_OK | W_OK) != 0) _exit(14);
        if (faccessat(AT_FDCWD, f_path, R_OK | W_OK, AT_EACCESS) != 0) _exit(15);
        int cfd = open("/tmp/supp_grp_dir/x", O_CREAT | O_RDWR, 0600);
        if (cfd < 0) _exit(16);
        close(cfd);
        if (unlink("/tmp/supp_grp_dir/x") != 0) _exit(17);
        char *argv[] = { (char *)e_path, NULL };
        char *envp[] = { NULL };
        execve(e_path, argv, envp);
        if (errno != ENOENT) _exit(18);
        _exit(0);
    }
    int st1 = 0;
    CHECK("supp wait 1", waitpid(p1, &st1, 0) == p1 && WIFEXITED(st1) && WEXITSTATUS(st1) == 0);

    /* Child WITHOUT supplementary group 983 */
    pid_t p2 = fork();
    CHECK("supp fork 2", p2 >= 0);
    if (p2 == 0) {
        if (setgroups(0, NULL) != 0) _exit(20);
        if (setgid(1000) != 0) _exit(21);
        if (setuid(1000) != 0) _exit(22);
        if (open(f_path, O_RDWR) != -1 || errno != EACCES) _exit(23);
        if (access(f_path, R_OK) != -1 || errno != EACCES) _exit(24);
        if (open("/tmp/supp_grp_dir/x", O_CREAT | O_RDWR, 0600) != -1 || errno != EACCES) _exit(25);
        char *argv[] = { (char *)e_path, NULL };
        char *envp[] = { NULL };
        execve(e_path, argv, envp);
        if (errno != EACCES) _exit(26);
        _exit(0);
    }
    int st2 = 0;
    CHECK("supp wait 2", waitpid(p2, &st2, 0) == p2 && WIFEXITED(st2) && WEXITSTATUS(st2) == 0);

    unlink(f_path);
    rmdir(d_path);
    unlink(e_path);
}

static void test_timerfd_time_max_and_rearm(void) {
    /* 1. systemd-udevd clock_change_fd pattern: CLOCK_REALTIME + TFD_TIMER_ABSTIME|CANCEL_ON_SET + TIME_T_MAX.
     *    Must NOT overflow ns_to_tsc() or trigger a LAPIC timer IRQ storm; normal timers must still fire. */
    int cfd = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK | TFD_CLOEXEC);
    CHECK("tfd max create", cfd >= 0);
    struct itimerspec far = { .it_interval = {0, 0}, .it_value = { INT64_MAX, 0 } };
    CHECK("tfd max arm", timerfd_settime(cfd, TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET, &far, NULL) == 0);

    /* 2. Periodic timerfd rapid rearm/disarm stress (stale-epoch TOCTOU guard). */
    int pfd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
    CHECK("tfd periodic create", pfd >= 0);
    for (int i = 0; i < 64; i++) {
        struct itimerspec per = { .it_interval = {0, 200000}, .it_value = {0, 200000} };
        CHECK("tfd periodic arm", timerfd_settime(pfd, 0, &per, NULL) == 0);
        struct itimerspec disarm = { .it_interval = {0, 200000}, .it_value = {0, 0} };
        CHECK("tfd periodic disarm", timerfd_settime(pfd, 0, &disarm, NULL) == 0);
    }

    /* 3. Verify a real short monotonic timer still fires cleanly while clock_change_fd is armed. */
    struct itimerspec one = { .it_interval = {0, 0}, .it_value = {0, 5000000} };
    CHECK("tfd short arm", timerfd_settime(pfd, 0, &one, NULL) == 0);
    struct pollfd p = { .fd = pfd, .events = POLLIN };
    CHECK("tfd short poll", poll(&p, 1, 1000) == 1 && (p.revents & POLLIN));
    uint64_t exp = 0;
    CHECK("tfd short read", read(pfd, &exp, sizeof(exp)) == 8 && exp == 1);

    close(pfd);
    close(cfd);
}

static void test_net_ioctls_and_proc_net_dev(void) {
    /* 1. /proc/net/dev header and lo row */
    int fd = open("/proc/net/dev", O_RDONLY);
    CHECK("proc net dev open", fd >= 0);
    char buf[4096];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    CHECK("proc net dev read", n > 0);
    if (n > 0) buf[n] = '\0';
    CHECK("proc net dev header", n > 0 && strncmp(buf, "Inter-|", 7) == 0);
    CHECK("proc net dev lo", n > 0 && strstr(buf, "lo:") != NULL);

    /* 2. SIOCGIFCONF, SIOCGIFTXQLEN, SIOCGIFADDR/NETMASK/MTU/HWADDR/INDEX/NAME */
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK("net ioctl sock", s >= 0);

    /* Ensure lo is UP (in bare initramfs Linux leaves lo down until IFF_UP is set,
     * which triggers kernel auto-assignment of 127.0.0.1/8). */
    struct ifreq up;
    memset(&up, 0, sizeof(up));
    strcpy(up.ifr_name, "lo");
    CHECK("SIOCGIFFLAGS lo", ioctl(s, SIOCGIFFLAGS, &up) == 0);
    up.ifr_flags |= IFF_UP;
    CHECK("SIOCSIFFLAGS lo up", ioctl(s, SIOCSIFFLAGS, &up) == 0);

    struct ifreq ifrs[32];
    struct ifconf ifc = { .ifc_len = sizeof(ifrs), .ifc_req = ifrs };
    CHECK("SIOCGIFCONF", ioctl(s, SIOCGIFCONF, &ifc) == 0 && ifc.ifc_len >= (int)sizeof(struct ifreq));
    int found_lo = 0;
    for (int i = 0; i < ifc.ifc_len / (int)sizeof(struct ifreq); i++) {
        if (strcmp(ifrs[i].ifr_name, "lo") == 0) {
            struct sockaddr_in *sin = (struct sockaddr_in *)&ifrs[i].ifr_addr;
            if (sin->sin_family == AF_INET && ntohl(sin->sin_addr.s_addr) == 0x7f000001U)
                found_lo = 1;
        }
    }
    CHECK("SIOCGIFCONF has lo 127.0.0.1", found_lo == 1);

    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    strcpy(ifr.ifr_name, "lo");
    CHECK("SIOCGIFTXQLEN lo", ioctl(s, SIOCGIFTXQLEN, &ifr) == 0 && ifr.ifr_qlen >= 0);

    memset(&ifr, 0, sizeof(ifr));
    strcpy(ifr.ifr_name, "lo");
    CHECK("SIOCGIFMTU lo", ioctl(s, SIOCGIFMTU, &ifr) == 0 && ifr.ifr_mtu == 65536);

    memset(&ifr, 0, sizeof(ifr));
    strcpy(ifr.ifr_name, "lo");
    CHECK("SIOCGIFADDR lo", ioctl(s, SIOCGIFADDR, &ifr) == 0 &&
          ntohl(((struct sockaddr_in *)&ifr.ifr_addr)->sin_addr.s_addr) == 0x7f000001U);

    memset(&ifr, 0, sizeof(ifr));
    strcpy(ifr.ifr_name, "lo");
    CHECK("SIOCGIFNETMASK lo", ioctl(s, SIOCGIFNETMASK, &ifr) == 0 &&
          ntohl(((struct sockaddr_in *)&ifr.ifr_netmask)->sin_addr.s_addr) == 0xff000000U);

    memset(&ifr, 0, sizeof(ifr));
    strcpy(ifr.ifr_name, "lo");
    CHECK("SIOCGIFHWADDR lo", ioctl(s, SIOCGIFHWADDR, &ifr) == 0 && ifr.ifr_hwaddr.sa_family == 772);

    memset(&ifr, 0, sizeof(ifr));
    strcpy(ifr.ifr_name, "lo");
    CHECK("SIOCGIFINDEX lo", ioctl(s, SIOCGIFINDEX, &ifr) == 0 && ifr.ifr_ifindex == 1);

    memset(&ifr, 0, sizeof(ifr));
    ifr.ifr_ifindex = 1;
    CHECK("SIOCGIFNAME 1", ioctl(s, SIOCGIFNAME, &ifr) == 0 && strcmp(ifr.ifr_name, "lo") == 0);

    memset(&ifr, 0, sizeof(ifr));
    strcpy(ifr.ifr_name, "nosuchif99");
    CHECK("SIOCGIFTXQLEN ENODEV", ioctl(s, SIOCGIFTXQLEN, &ifr) == -1 && errno == ENODEV);
    close(s);

    /* 3. /proc/timer_list header and nanosecond clock */
    int tfd = open("/proc/timer_list", O_RDONLY);
    CHECK("proc timer_list open", tfd >= 0);
    memset(buf, 0, sizeof(buf));
    ssize_t tn = read(tfd, buf, sizeof(buf) - 1);
    close(tfd);
    CHECK("proc timer_list read", tn > 0);
    CHECK("proc timer_list version", tn > 0 && strstr(buf, "Timer List Version:") != NULL);
    CHECK("proc timer_list now_at", tn > 0 && strstr(buf, "now at ") != NULL && strstr(buf, " nsecs") != NULL);

    /* 4. SOL_UDP / UDP_SEGMENT (UDP GSO) cmsg + setsockopt used by QUIC/HTTP3 */
    int rx = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK("udp gso sockets", rx >= 0 && tx >= 0);
    struct sockaddr_in lo_addr;
    memset(&lo_addr, 0, sizeof(lo_addr));
    lo_addr.sin_family = AF_INET;
    lo_addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    CHECK("udp gso bind", bind(rx, (struct sockaddr *)&lo_addr, sizeof(lo_addr)) == 0);
    socklen_t alen = sizeof(lo_addr);
    CHECK("udp gso getsockname", getsockname(rx, (struct sockaddr *)&lo_addr, &alen) == 0);

    unsigned char payload[2400];
    for (int i = 0; i < 1200; i++) payload[i] = 0x5a;
    for (int i = 1200; i < 2400; i++) payload[i] = 0xa5;
    struct iovec iov = { .iov_base = payload, .iov_len = sizeof(payload) };
    union {
        char buf[CMSG_SPACE(sizeof(uint16_t))];
        struct cmsghdr align;
    } cbuf;
    memset(&cbuf, 0, sizeof(cbuf));
    struct msghdr mh;
    memset(&mh, 0, sizeof(mh));
    mh.msg_name = &lo_addr;
    mh.msg_namelen = sizeof(lo_addr);
    mh.msg_iov = &iov;
    mh.msg_iovlen = 1;
    mh.msg_control = cbuf.buf;
    mh.msg_controllen = sizeof(cbuf.buf);
    struct cmsghdr *cm = CMSG_FIRSTHDR(&mh);
    cm->cmsg_level = IPPROTO_UDP;
    cm->cmsg_type = 103; /* UDP_SEGMENT */
    cm->cmsg_len = CMSG_LEN(sizeof(uint16_t));
    uint16_t seg = 1200;
    memcpy(CMSG_DATA(cm), &seg, sizeof(seg));
    CHECK("udp gso sendmsg", sendmsg(tx, &mh, 0) == 2400);

    unsigned char r1[1500], r2[1500];
    struct pollfd rp = { .fd = rx, .events = POLLIN };
    CHECK("udp gso poll 1", poll(&rp, 1, 1000) == 1);
    ssize_t n1 = recv(rx, r1, sizeof(r1), 0);
    CHECK("udp gso poll 2", poll(&rp, 1, 1000) == 1);
    ssize_t n2 = recv(rx, r2, sizeof(r2), 0);
    CHECK("udp gso recv 2x1200", n1 == 1200 && n2 == 1200 && r1[0] == 0x5a && r1[1199] == 0x5a && r2[0] == 0xa5 && r2[1199] == 0xa5);

    int gso_opt = 1200, gso_got = 0;
    socklen_t olen = sizeof(gso_got);
    CHECK("udp gso setsockopt", setsockopt(tx, IPPROTO_UDP, 103, &gso_opt, sizeof(gso_opt)) == 0);
    CHECK("udp gso getsockopt", getsockopt(tx, IPPROTO_UDP, 103, &gso_got, &olen) == 0 && gso_got == 1200);
    close(tx);
    close(rx);
}

int main(void) {
    test_epoll_del_reuse();
    test_madvise_protnone();
    test_netlink_route();
    test_pidfd_and_sysfs_uevent();
    test_supplementary_groups();
    test_timerfd_time_max_and_rearm();
    test_net_ioctls_and_proc_net_dev();
    return 0;
}
