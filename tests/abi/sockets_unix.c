/* AF_UNIX sockets: socketpair stream/dgram/seqpacket, bind/listen/connect/
 * accept on filesystem and abstract addresses, getsockname/getpeername,
 * shutdown, SCM_RIGHTS fd passing, SO_PEERCRED, nonblocking, MSG_PEEK,
 * message boundaries, errors. */
#include "common.h"
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>

static socklen_t mkaddr(struct sockaddr_un *a, const char *path, int abstract) {
    memset(a, 0, sizeof *a);
    a->sun_family = AF_UNIX;
    if (abstract) { strcpy(a->sun_path + 1, path); return offsetof(struct sockaddr_un, sun_path) + 1 + strlen(path); }
    strcpy(a->sun_path, path);
    return sizeof *a;
}

int main(void) {
    char buf[256];
    int sv[2];
    signal(SIGPIPE, SIG_IGN);

    /* stream socketpair */
    SYS("socketpair stream", socketpair(AF_UNIX, SOCK_STREAM, 0, sv));
    SYSV("write", write(sv[0], "hello", 5));
    SYSV("send", send(sv[0], "world", 5, 0));
    memset(buf, 0, sizeof buf);
    SYSV("peek", recv(sv[1], buf, 3, MSG_PEEK));
    printf("peeked %s\n", buf);
    memset(buf, 0, sizeof buf);
    SYSV("read coalesced stream", read(sv[1], buf, sizeof buf));
    printf("data %s\n", buf);
    SYS("recv DONTWAIT empty", recv(sv[1], buf, 1, MSG_DONTWAIT));
    int type = 0; socklen_t tl = sizeof type;
    getsockopt(sv[0], SOL_SOCKET, SO_TYPE, &type, &tl);
    printf("SO_TYPE %d\n", type);
    struct ucred cr; socklen_t cl = sizeof cr;
    SYS("SO_PEERCRED", getsockopt(sv[0], SOL_SOCKET, SO_PEERCRED, &cr, &cl));
    printf("peercred pid ok %d uid %d gid %d\n", cr.pid == getpid(), cr.uid, cr.gid);
    int sz = 0; socklen_t szl = sizeof sz;
    SYS("SO_SNDBUF get", getsockopt(sv[0], SOL_SOCKET, SO_SNDBUF, &sz, &szl));
    printf("SO_SNDBUF>0 %d\n", sz > 0);
    SYS("getsockopt bad level", getsockopt(sv[0], 12345, SO_TYPE, &type, &tl));
    SYS("shutdown WR", shutdown(sv[0], SHUT_WR));
    SYSV("read after peer SHUT_WR", read(sv[1], buf, sizeof buf));
    SYSV("other direction still works", write(sv[1], "back", 4));
    SYSV("read back", read(sv[0], buf, sizeof buf));
    SYS("write after own SHUT_WR", write(sv[0], "x", 1));
    SYS("shutdown bad how", shutdown(sv[0], 9));
    close(sv[1]);
    SYS("write to closed peer", write(sv[0], "x", 1));
    close(sv[0]);

    /* datagram socketpair keeps boundaries */
    socketpair(AF_UNIX, SOCK_DGRAM, 0, sv);
    send(sv[0], "one", 3, 0);
    send(sv[0], "two!", 4, 0);
    send(sv[0], "", 0, 0);
    SYSV("dgram 1", recv(sv[1], buf, sizeof buf, 0));
    SYSV("dgram truncated", recv(sv[1], buf, 2, 0));
    SYSV("dgram empty", recv(sv[1], buf, sizeof buf, 0));
    send(sv[0], "trunc-me", 8, 0);
    struct iovec iov = {buf, 4};
    struct msghdr mh = {.msg_iov = &iov, .msg_iovlen = 1};
    SYSV("recvmsg truncated", recvmsg(sv[1], &mh, 0));
    printf("MSG_TRUNC flag %d\n", (mh.msg_flags & MSG_TRUNC) != 0);
    close(sv[0]); close(sv[1]);

    /* seqpacket */
    socketpair(AF_UNIX, SOCK_SEQPACKET, 0, sv);
    send(sv[0], "abc", 3, 0); send(sv[0], "defg", 4, 0);
    SYSV("seqpacket 1", recv(sv[1], buf, sizeof buf, 0));
    SYSV("seqpacket 2", recv(sv[1], buf, sizeof buf, 0));
    close(sv[0]);
    SYSV("seqpacket EOF", recv(sv[1], buf, sizeof buf, 0));
    close(sv[1]);

    /* nonblocking fill */
    socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, sv);
    printf("SOCK_NONBLOCK %d SOCK_CLOEXEC %d\n", (fcntl(sv[0], F_GETFL) & O_NONBLOCK) != 0, fcntl(sv[0], F_GETFD) & FD_CLOEXEC);
    long total = 0, n;
    static char chunk[4096];
    while ((n = write(sv[0], chunk, sizeof chunk)) > 0) total += n;
    printf("filled >0 %d errno %s\n", total > 0, errname(errno));
    struct pollfd pf = {sv[0], POLLOUT, 0};
    printf("poll full POLLOUT %d\n", poll(&pf, 1, 0));
    close(sv[0]); close(sv[1]);

    /* filesystem listener */
    unlink("/tmp/sock1");
    int ls = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un a, got;
    socklen_t al = mkaddr(&a, "/tmp/sock1", 0), gl;
    SYS("bind", bind(ls, (struct sockaddr *)&a, al));
    struct stat st;
    stat("/tmp/sock1", &st);
    printf("socket file is S_IFSOCK %d\n", S_ISSOCK(st.st_mode));
    SYS("bind again same addr", bind(socket(AF_UNIX, SOCK_STREAM, 0), (struct sockaddr *)&a, al));
    SYS("listen", listen(ls, 5));
    gl = sizeof got;
    getsockname(ls, (struct sockaddr *)&got, &gl);
    printf("getsockname %s\n", got.sun_path);
    int cs = socket(AF_UNIX, SOCK_STREAM, 0);
    SYS("connect", connect(cs, (struct sockaddr *)&a, al));
    SYS("connect again", connect(cs, (struct sockaddr *)&a, al));
    int as = accept(ls, NULL, NULL);
    CHECK("accept", as >= 0);
    write(cs, "ping", 4);
    memset(buf, 0, sizeof buf);
    read(as, buf, sizeof buf);
    printf("server got %s\n", buf);
    gl = sizeof got;
    SYS("getpeername client", getpeername(cs, (struct sockaddr *)&got, &gl));
    printf("client peer %s\n", got.sun_path);
    gl = sizeof got;
    getpeername(as, (struct sockaddr *)&got, &gl);
    printf("server peer unnamed len %d\n", (int)gl);
    SYS("getpeername listener", getpeername(ls, (struct sockaddr *)&got, &gl));
    SYS("accept on non-listening", accept(cs, NULL, NULL));
    SYS("connect missing path", connect(socket(AF_UNIX, SOCK_STREAM, 0), (struct sockaddr *)&(struct sockaddr_un){AF_UNIX, "/tmp/nosock"}, sizeof(struct sockaddr_un)));
    close(open("/tmp/notsock", O_CREAT | O_WRONLY, 0644));
    SYS("connect to regular file", connect(socket(AF_UNIX, SOCK_STREAM, 0), (struct sockaddr *)&(struct sockaddr_un){AF_UNIX, "/tmp/notsock"}, sizeof(struct sockaddr_un)));
    int ds = socket(AF_UNIX, SOCK_DGRAM, 0);
    SYS("connect dgram to stream listener", connect(ds, (struct sockaddr *)&a, al));
    /* accept4 flags, nonblocking accept */
    fcntl(ls, F_SETFL, O_NONBLOCK);
    SYS("accept nothing pending", accept(ls, NULL, NULL));
    int c2 = socket(AF_UNIX, SOCK_STREAM, 0);
    connect(c2, (struct sockaddr *)&a, al);
    pf.fd = ls; pf.events = POLLIN; pf.revents = 0;
    printf("poll listener readable %d\n", poll(&pf, 1, 0));
    int a2 = accept4(ls, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
    printf("accept4 flags cloexec %d nonblock %d\n", fcntl(a2, F_GETFD) & FD_CLOEXEC, (fcntl(a2, F_GETFL) & O_NONBLOCK) != 0);
    close(a2); close(c2); close(as); close(cs);
    /* fork server */
    pid_t c = fork();
    if (c == 0) {
        fcntl(ls, F_SETFL, 0);
        for (int i = 0; i < 3; i++) {
            int s = accept(ls, NULL, NULL);
            char b[32] = {0};
            int k = read(s, b, sizeof b - 1);
            for (int j = 0; j < k; j++) b[j] = b[j] >= 'a' && b[j] <= 'z' ? b[j] - 32 : b[j];
            write(s, b, k);
            close(s);
        }
        _exit(0);
    }
    for (int i = 0; i < 3; i++) {
        int s = socket(AF_UNIX, SOCK_STREAM, 0);
        connect(s, (struct sockaddr *)&a, al);
        char msg[16]; snprintf(msg, sizeof msg, "client%d", i);
        write(s, msg, strlen(msg));
        memset(buf, 0, sizeof buf);
        read(s, buf, sizeof buf);
        printf("echo %s\n", buf);
        close(s);
    }
    waitpid(c, NULL, 0);
    close(ls);
    unlink("/tmp/sock1");

    /* abstract namespace dgram */
    int srv = socket(AF_UNIX, SOCK_DGRAM, 0), cli = socket(AF_UNIX, SOCK_DGRAM, 0);
    al = mkaddr(&a, "ferrite-abstract", 1);
    SYS("bind abstract", bind(srv, (struct sockaddr *)&a, al));
    struct sockaddr_un ca;
    socklen_t cal = mkaddr(&ca, "ferrite-client", 1);
    bind(cli, (struct sockaddr *)&ca, cal);
    SYSV("sendto abstract", sendto(cli, "dg", 2, 0, (struct sockaddr *)&a, al));
    struct sockaddr_un from; socklen_t fl = sizeof from;
    memset(&from, 0, sizeof from);
    SYSV("recvfrom", recvfrom(srv, buf, sizeof buf, 0, (struct sockaddr *)&from, &fl));
    printf("from abstract %s len ok %d\n", from.sun_path + 1, fl == cal);
    SYS("sendto unbound abstract", sendto(cli, "x", 1, 0, (struct sockaddr *)&(struct sockaddr_un){AF_UNIX, "\0nobody"}, offsetof(struct sockaddr_un, sun_path) + 7));
    close(srv); close(cli);

    /* SCM_RIGHTS */
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    int f = open("/tmp/passed", O_CREAT | O_RDWR | O_TRUNC, 0644);
    write(f, "passed-fd-content", 17);
    lseek(f, 7, SEEK_SET);
    char cbuf[CMSG_SPACE(sizeof(int) * 2)];
    memset(cbuf, 0, sizeof cbuf);
    iov.iov_base = "F"; iov.iov_len = 1;
    struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = cbuf, .msg_controllen = CMSG_SPACE(sizeof(int) * 2)};
    struct cmsghdr *cm = CMSG_FIRSTHDR(&m);
    cm->cmsg_level = SOL_SOCKET; cm->cmsg_type = SCM_RIGHTS; cm->cmsg_len = CMSG_LEN(sizeof(int) * 2);
    int pair[2] = {f, f};
    memcpy(CMSG_DATA(cm), pair, sizeof pair);
    SYSV("sendmsg SCM_RIGHTS", sendmsg(sv[0], &m, 0));
    close(f);
    c = fork();
    if (c == 0) {
        char rb[1], rc[CMSG_SPACE(sizeof(int) * 2)];
        struct iovec ri = {rb, 1};
        struct msghdr rm = {.msg_iov = &ri, .msg_iovlen = 1, .msg_control = rc, .msg_controllen = sizeof rc};
        long k = recvmsg(sv[1], &rm, MSG_CMSG_CLOEXEC);
        struct cmsghdr *h = CMSG_FIRSTHDR(&rm);
        printf("child recvmsg %ld cmsg %d type rights %d nfds %d\n", k, h != NULL, h && h->cmsg_type == SCM_RIGHTS,
               h ? (int)((h->cmsg_len - CMSG_LEN(0)) / sizeof(int)) : 0);
        if (h) {
            int fds[2]; memcpy(fds, CMSG_DATA(h), sizeof fds);
            char rd[32] = {0};
            read(fds[0], rd, sizeof rd - 1);
            printf("child read via passed fd (shared offset): %s\n", rd);
            printf("two distinct fds %d cloexec %d\n", fds[0] != fds[1], fcntl(fds[0], F_GETFD) & FD_CLOEXEC);
        }
        _exit(0);
    }
    waitpid(c, NULL, 0);
    close(sv[0]); close(sv[1]);

    /* errors */
    SYS("socket AF_INET6 raw", socket(AF_INET6, SOCK_RAW, 0) >= 0 ? 0 : -1);
    SYS("bind too-long path", bind(socket(AF_UNIX, SOCK_STREAM, 0), (struct sockaddr *)&a, sizeof a + 10));
    SYS("bind wrong family", bind(socket(AF_UNIX, SOCK_STREAM, 0), (struct sockaddr *)&(struct sockaddr_un){AF_INET, "x"}, sizeof(struct sockaddr_un)));
    SYS("listen on dgram", listen(socket(AF_UNIX, SOCK_DGRAM, 0), 1));
    SYS("send unconnected stream", send(socket(AF_UNIX, SOCK_STREAM, 0), "x", 1, 0));
    SYS("recv unconnected stream", recv(socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0), buf, 1, 0));
    SYS("socketpair AF_INET", socketpair(AF_INET, SOCK_STREAM, 0, sv));
    return 0;
}
