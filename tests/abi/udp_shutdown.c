/* shutdown() on UDP sockets (Linux-differential): the result on connected and
 * unconnected sockets, and what it does to send, recv, poll and a reader that
 * is already blocked. */
#include "common.h"
#include <arpa/inet.h>
#include <net/if.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/wait.h>

static struct sockaddr_in addr;

/* A UDP socket connected to itself on loopback. */
static int self_connected(void) {
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    socklen_t n = sizeof addr;
    memset(&addr, 0, sizeof addr);
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(s, (void *)&addr, sizeof addr) || getsockname(s, (void *)&addr, &n) ||
        connect(s, (void *)&addr, sizeof addr))
        printf("setup: %s\n", errname(errno));
    return s;
}

static void show_poll(const char *name, int s) {
    struct pollfd p = { s, POLLIN | POLLOUT | POLLRDHUP, 0 };
    poll(&p, 1, 0);
    printf("%s: in %d out %d rdhup %d hup %d err %d\n", name, !!(p.revents & POLLIN),
           !!(p.revents & POLLOUT), !!(p.revents & POLLRDHUP), !!(p.revents & POLLHUP),
           !!(p.revents & POLLERR));
}

/* Wait, for 2 s at most, until the process sleeps and has given up the CPU
 * since it had made `switches` voluntary switches. */
static int asleep(pid_t pid, long switches) {
    char path[32], b[256];
    snprintf(path, sizeof path, "/proc/%d/status", (int)pid);
    for (int i = 0; i < 200; i++) {
        FILE *f = fopen(path, "r");
        char state = 0;
        long n = -1;
        while (f && fgets(b, sizeof b, f)) {
            sscanf(b, "State: %c", &state);
            sscanf(b, "voluntary_ctxt_switches: %ld", &n);
        }
        if (f) fclose(f);
        if (state == 'S' && n > switches) return 1;
        usleep(10000);
    }
    return 0;
}

int main(void) {
    char b[16];
    int ready[2];
    struct rusage ru = { 0 };
    struct sockaddr_in from;
    socklen_t fromlen = sizeof from;
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifreq ifr = { 0 };
    strcpy(ifr.ifr_name, "lo");
    ioctl(s, SIOCGIFFLAGS, &ifr);
    ifr.ifr_flags |= IFF_UP;
    ioctl(s, SIOCSIFFLAGS, &ifr);

    /* unconnected: reported as such, but shut down all the same */
    SYS("unconnected, bad how", shutdown(s, 3));
    SYS("unconnected SHUT_RD", shutdown(s, SHUT_RD));
    show_poll("unconnected after SHUT_RD", s);
    SYS("unconnected SHUT_WR", shutdown(s, SHUT_WR));
    show_poll("unconnected after both", s);
    close(s);

    /* write side; a SIGPIPE would end the test here */
    s = self_connected();
    SYS("connected, bad how", shutdown(s, -1));
    SYSV("send before SHUT_WR", send(s, "abc", 3, 0));
    SYS("SHUT_WR", shutdown(s, SHUT_WR));
    show_poll("after SHUT_WR", s);
    SYSV("send after SHUT_WR", send(s, "abc", 3, 0));
    SYSV("sendto after SHUT_WR", sendto(s, "abc", 3, 0, (void *)&addr, sizeof addr));
    SYSV("empty send after SHUT_WR", send(s, "", 0, 0));
    SYSV("recv after SHUT_WR", recv(s, b, sizeof b, 0));
    SYS("SHUT_WR again", shutdown(s, SHUT_WR));
    close(s);

    /* read side: what is queued is still delivered, and more can arrive */
    s = self_connected();
    send(s, "one", 3, 0);
    SYS("SHUT_RD", shutdown(s, SHUT_RD));
    show_poll("after SHUT_RD", s);
    SYSV("recv queued", recv(s, b, sizeof b, 0));
    SYSV("recv empty", recv(s, b, sizeof b, 0));
    SYSV("recvfrom empty", recvfrom(s, b, sizeof b, 0, (void *)&from, &fromlen));
    printf("address length %d\n", (int)fromlen);
    fromlen = sizeof from; /* nothing is written, so a bad address does not matter */
    SYSV("recvfrom empty, bad address", recvfrom(s, b, sizeof b, 0, (void *)8, &fromlen));
    struct iovec iov = { b, sizeof b };
    struct msghdr mh = { .msg_name = (void *)8, .msg_namelen = sizeof from, .msg_iov = &iov, .msg_iovlen = 1 };
    SYSV("recvmsg empty, bad address", recvmsg(s, &mh, 0));
    printf("address lengths %d %d\n", (int)fromlen, (int)mh.msg_namelen);
    SYSV("recv empty, MSG_DONTWAIT", recv(s, b, sizeof b, MSG_DONTWAIT));
    SYSV("send after SHUT_RD", send(s, "four", 4, 0));
    SYSV("recv after that", recv(s, b, sizeof b, 0));
    close(s);

    s = self_connected();
    SYS("SHUT_RDWR", shutdown(s, SHUT_RDWR));
    show_poll("after SHUT_RDWR", s);
    close(s);

    /* a reader already blocked is woken */
    s = self_connected();
    SYS("pipe", pipe(ready));
    pid_t pid = fork();
    if (pid == 0) {
        alarm(5);
        getrusage(RUSAGE_SELF, &ru);
        write(ready[1], &ru, sizeof ru); /* only recv() sleeps after this */
        _exit(recv(s, b, sizeof b, 0) == 0 ? 0 : 1);
    }
    int status = -1;
    CHECK("reader started", read(ready[0], &ru, sizeof ru) == sizeof ru);
    CHECK("reader blocked", asleep(pid, ru.ru_nvcsw));
    SYS("SHUT_RD with a blocked reader", shutdown(s, SHUT_RD));
    CHECK("blocked recv returned 0", waitpid(pid, &status, 0) == pid && status == 0);
    close(s);
    return 0;
}
