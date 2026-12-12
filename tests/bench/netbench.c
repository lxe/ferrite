// Self-contained TCP benchmark (netperf-style TCP_RR, TCP_STREAM, TCP_CRR).
// Default: loopback (127.0.0.1) with a forked server process.
// Usage: netbench [--server PORT] | [--client IP PORT] | (no args = loopback)
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static double now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1e9 + t.tv_nsec;
}

static int set_nodelay(int fd) {
    int one = 1;
    return setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
}

static ssize_t read_full(int fd, void *buf, size_t n) {
    size_t off = 0;
    while (off < n) {
        ssize_t r = read(fd, (char *)buf + off, n - off);
        if (r <= 0) return r;
        off += (size_t)r;
    }
    return (ssize_t)off;
}

static ssize_t write_full(int fd, const void *buf, size_t n) {
    size_t off = 0;
    while (off < n) {
        ssize_t w = write(fd, (const char *)buf + off, n - off);
        if (w <= 0) return w;
        off += (size_t)w;
    }
    return (ssize_t)off;
}

static int listen_on(uint16_t port) {
    int s = socket(AF_INET, SOCK_STREAM, 0);
    if (s < 0) return -1;
    int one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in sa = {0};
    sa.sin_family = AF_INET;
    sa.sin_port = htons(port);
    sa.sin_addr.s_addr = INADDR_ANY;
    if (bind(s, (struct sockaddr *)&sa, sizeof(sa)) < 0) { close(s); return -1; }
    if (listen(s, 128) < 0) { close(s); return -1; }
    return s;
}

static int connect_to(const char *ip, uint16_t port) {
    int s = socket(AF_INET, SOCK_STREAM, 0);
    if (s < 0) return -1;
    set_nodelay(s);
    struct sockaddr_in sa = {0};
    sa.sin_family = AF_INET;
    sa.sin_port = htons(port);
    inet_pton(AF_INET, ip, &sa.sin_addr);
    if (connect(s, (struct sockaddr *)&sa, sizeof(sa)) < 0) { close(s); return -1; }
    return s;
}

// Protocol: client sends 1-byte command:
//   'R' = echo 1-byte requests until EOF (TCP_RR / TCP_CRR)
//   'S' = drain bytes until EOF, reply 1 byte 'K' (TCP_STREAM)
//   'Q' = stop server
static void run_server(int ls) {
    static char buf[65536];
    for (;;) {
        int c = accept(ls, NULL, NULL);
        if (c < 0) break;
        set_nodelay(c);
        char cmd = 0;
        if (read_full(c, &cmd, 1) != 1) { close(c); continue; }
        if (cmd == 'Q') { close(c); break; }
        if (cmd == 'R') {
            char b;
            while (read(c, &b, 1) == 1) {
                if (write(c, &b, 1) != 1) break;
            }
        } else if (cmd == 'S') {
            while (read(c, buf, sizeof(buf)) > 0) {}
            char ok = 'K';
            (void)write(c, &ok, 1);
        }
        close(c);
    }
    close(ls);
}

static int run_client(const char *ip, uint16_t port, int stop_server) {
    // 1. TCP_RR: 1-byte request/response latency
    {
        int s = connect_to(ip, port);
        if (s < 0) { fprintf(stderr, "connect failed: %s\n", strerror(errno)); return 1; }
        char cmd = 'R', b = 'x';
        write_full(s, &cmd, 1);
        for (int i = 0; i < 500; i++) { write(s, &b, 1); read(s, &b, 1); }
        int iters = 5000;
        double best = 1e30;
        for (int r = 0; r < 3; r++) {
            double t0 = now_ns();
            for (int i = 0; i < iters; i++) {
                if (write(s, &b, 1) != 1 || read(s, &b, 1) != 1) break;
            }
            double d = (now_ns() - t0) / iters;
            if (d < best) best = d;
        }
        close(s);
        printf("%-22s %10.1f ns\n", "tcp_rr 1B", best);
    }

    // 2. TCP_STREAM: 64 KiB bulk throughput (64 MiB total)
    {
        static char chunk[65536];
        memset(chunk, 0x5a, sizeof(chunk));
        int chunks = 1024; // 64 MiB
        double best_mbps = 0;
        for (int r = 0; r < 3; r++) {
            int s = connect_to(ip, port);
            if (s < 0) break;
            char cmd = 'S', ok = 0;
            write_full(s, &cmd, 1);
            double t0 = now_ns();
            for (int i = 0; i < chunks; i++) {
                if (write_full(s, chunk, sizeof(chunk)) != (ssize_t)sizeof(chunk)) break;
            }
            shutdown(s, SHUT_WR);
            read_full(s, &ok, 1);
            double sec = (now_ns() - t0) * 1e-9;
            close(s);
            double mbps = ((double)chunks * sizeof(chunk) / (1024.0 * 1024.0)) / sec;
            if (mbps > best_mbps) best_mbps = mbps;
        }
        printf("%-22s %10.1f MB/s\n", "tcp_stream 64K", best_mbps);
    }

    // 3. TCP_CRR: connect + 1B RR + close latency
    {
        int iters = 500;
        double best = 1e30;
        for (int r = 0; r < 3; r++) {
            double t0 = now_ns();
            for (int i = 0; i < iters; i++) {
                int s = connect_to(ip, port);
                if (s < 0) break;
                char p[2] = {'R', 'z'}, b = 0;
                write_full(s, p, 2);
                read_full(s, &b, 1);
                close(s);
            }
            double d = (now_ns() - t0) / iters;
            if (d < best) best = d;
        }
        printf("%-22s %10.1f ns\n", "tcp_crr 1B", best);
    }

    if (stop_server) {
        int s = connect_to(ip, port);
        if (s >= 0) { char q = 'Q'; (void)write(s, &q, 1); close(s); }
    }
    return 0;
}

int main(int argc, char **argv) {
    signal(SIGPIPE, SIG_IGN);
    if (argc == 3 && strcmp(argv[1], "--server") == 0) {
        int ls = listen_on((uint16_t)atoi(argv[2]));
        if (ls < 0) return 1;
        run_server(ls);
        return 0;
    }
    if (argc == 4 && strcmp(argv[1], "--client") == 0) {
        return run_client(argv[2], (uint16_t)atoi(argv[3]), 0);
    }
    // Loopback mode
    int ls = listen_on(0);
    if (ls < 0) { fprintf(stderr, "listen failed: %s\n", strerror(errno)); return 1; }
    struct sockaddr_in sa;
    socklen_t sl = sizeof(sa);
    getsockname(ls, (struct sockaddr *)&sa, &sl);
    uint16_t port = ntohs(sa.sin_port);
    pid_t p = fork();
    if (p == 0) {
        run_server(ls);
        _exit(0);
    }
    close(ls);
    int rc = run_client("127.0.0.1", port, 1);
    waitpid(p, NULL, 0);
    return rc;
}
