#!/usr/bin/env bash
# 8-CPU SMP chaos stress test under `--features lockdep`:
# Exercises concurrent VM/TLB shootdowns, futex wait/wake/requeue on freshly
# faulted pages, loopback TCP+UDP sockets, Unix sockets/pipes/epoll,
# fork+SIGSTOP+SIGCONT+waitpid, and shared-fd VFS read/write/getdents under
# runtime lockdep + might_sleep + might_fault verification.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

W=build/smp-stress
rm -rf "$W"
mkdir -p "$W/root/bin" "$W/root/tmp" "$W/root/dev" "$W/root/proc"

# Build kernel with --features lockdep (zero overhead in release; full runtime
# lock-order DAG + atomic sleep/fault validation here).
cargo build -q -p ferrite --features lockdep
KBIN=target/x86_64-unknown-none/debug/ferrite

cat > "$W/smp_stress.c" << 'EOF'
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <netinet/in.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static atomic_int g_stop = 0;
static atomic_long g_ops = 0;
static atomic_int g_err = 0;

static long futex_op(uint32_t *uaddr, int op, uint32_t val, const struct timespec *ts, uint32_t *uaddr2, uint32_t val3) {
    return syscall(SYS_futex, uaddr, op, val, ts, uaddr2, val3);
}

static void *vm_worker(void *arg) {
    int id = (int)(intptr_t)arg;
    size_t sz = 64 * 4096;
    while (!atomic_load(&g_stop)) {
        char *p = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) { atomic_fetch_add(&g_err, 1); break; }
        for (size_t off = 0; off < sz; off += 4096) p[off] = (char)(id + (off >> 12));
        madvise(p, sz, MADV_DONTNEED);
        mprotect(p, sz / 2, PROT_READ);
        volatile char c = p[0];
        (void)c;
        mprotect(p, sz / 2, PROT_READ | PROT_WRITE);
        p[0] = 42;
        munmap(p, sz);
        atomic_fetch_add(&g_ops, 1);
    }
    return NULL;
}

static uint32_t *g_futex_page = NULL;

static void *futex_worker(void *arg) {
    int id = (int)(intptr_t)arg;
    struct timespec ts = { 0, 500000 }; // 0.5ms
    while (!atomic_load(&g_stop)) {
        uint32_t *a = &g_futex_page[(id & 3) * 16];
        uint32_t *b = &g_futex_page[((id + 1) & 3) * 16];
        if (id & 1) {
            __atomic_store_n(a, 1, __ATOMIC_SEQ_CST);
            futex_op(a, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 1, &ts, NULL, 0);
        } else {
            __atomic_store_n(a, 0, __ATOMIC_SEQ_CST);
            futex_op(a, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 4, NULL, NULL, 0);
            futex_op(a, FUTEX_REQUEUE | FUTEX_PRIVATE_FLAG, 1, (const struct timespec *)1, b, 0);
            sched_yield();
        }
        atomic_fetch_add(&g_ops, 1);
    }
    return NULL;
}

static void *net_worker(void *arg) {
    int id = (int)(intptr_t)arg;
    while (!atomic_load(&g_stop)) {
        int srv = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
        if (srv < 0) { atomic_fetch_add(&g_err, 1); break; }
        int one = 1;
        setsockopt(srv, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
        struct sockaddr_in addr;
        memset(&addr, 0, sizeof(addr));
        addr.sin_family = AF_INET;
        addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        addr.sin_port = htons(24000 + id);
        if (bind(srv, (struct sockaddr *)&addr, sizeof(addr)) == 0 && listen(srv, 4) == 0) {
            int cli = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
            if (cli >= 0) {
                int cr = connect(cli, (struct sockaddr *)&addr, sizeof(addr));
                if (cr == 0 || errno == EINPROGRESS) {
                    int acc = -1;
                    for (int tries = 0; tries < 50 && acc < 0; tries++) {
                        acc = accept(srv, NULL, NULL);
                        if (acc < 0) sched_yield();
                    }
                    if (acc >= 0) {
                        fcntl(acc, F_SETFL, O_NONBLOCK);
                        char msg[32] = "hello-ferrite-smp";
                        char rbuf[32] = {0};
                        (void)send(cli, msg, sizeof(msg), MSG_DONTWAIT);
                        (void)recv(acc, rbuf, sizeof(rbuf), MSG_DONTWAIT);
                        close(acc);
                    }
                }
                close(cli);
            }
        }
        close(srv);

        // Also hammer UDP loopback + getsockopt/setsockopt
        int u1 = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
        if (u1 >= 0) {
            int buf_sz = 32768;
            socklen_t blen = sizeof(buf_sz);
            setsockopt(u1, SOL_SOCKET, SO_RCVBUF, &buf_sz, blen);
            getsockopt(u1, SOL_SOCKET, SO_RCVBUF, &buf_sz, &blen);
            close(u1);
        }
        atomic_fetch_add(&g_ops, 1);
    }
    return NULL;
}

static void *ipc_worker(void *arg) {
    (void)arg;
    while (!atomic_load(&g_stop)) {
        int sv[2];
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, sv) == 0) {
            int one = 1;
            setsockopt(sv[0], SOL_SOCKET, SO_PASSCRED, &one, sizeof(one));
            int ep = epoll_create1(0);
            if (ep >= 0) {
                struct epoll_event ev = { .events = EPOLLIN, .data.fd = sv[0] };
                epoll_ctl(ep, EPOLL_CTL_ADD, sv[0], &ev);
                (void)write(sv[1], "ping", 4);
                struct epoll_event out;
                (void)epoll_wait(ep, &out, 1, 5);
                char b[8];
                (void)read(sv[0], b, sizeof(b));
                close(ep);
            }
            close(sv[0]);
            close(sv[1]);
        }
        int pfd[2];
        if (pipe2(pfd, O_NONBLOCK) == 0) {
            (void)write(pfd[1], "abc", 3);
            char b[4];
            (void)read(pfd[0], b, 3);
            close(pfd[0]);
            close(pfd[1]);
        }
        atomic_fetch_add(&g_ops, 1);
    }
    return NULL;
}

static void *proc_sig_worker(void *arg) {
    (void)arg;
    while (!atomic_load(&g_stop)) {
        pid_t pid = fork();
        if (pid == 0) {
            // Child uses raw _exit only (async-signal-safe after multi-threaded fork)
            _exit(0);
        } else if (pid > 0) {
            kill(pid, SIGSTOP);
            int st = 0;
            if (waitpid(pid, &st, WUNTRACED) > 0 && WIFSTOPPED(st)) {
                kill(pid, SIGCONT);
                waitpid(pid, &st, 0);
            }
        }
        atomic_fetch_add(&g_ops, 1);
    }
    return NULL;
}

static int g_shared_fd = -1;

static void *vfs_worker(void *arg) {
    int id = (int)(intptr_t)arg;
    char path[64];
    snprintf(path, sizeof(path), "/tmp/smp_%d", id);
    char buf[512];
    memset(buf, 'A' + id, sizeof(buf));
    while (!atomic_load(&g_stop)) {
        // Hammer shared fd File::pos SleepMutex concurrently
        if (g_shared_fd >= 0) {
            (void)lseek(g_shared_fd, 0, SEEK_SET);
            (void)write(g_shared_fd, buf, 128);
            (void)lseek(g_shared_fd, 0, SEEK_SET);
            char r[128];
            (void)read(g_shared_fd, r, sizeof(r));
        }
        int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
        if (fd >= 0) {
            (void)write(fd, buf, sizeof(buf));
            close(fd);
        }
        int dfd = open("/tmp", O_RDONLY | O_DIRECTORY);
        if (dfd >= 0) {
            char dbuf[1024];
            while (syscall(SYS_getdents64, dfd, dbuf, sizeof(dbuf)) > 0) {}
            close(dfd);
        }
        unlink(path);
        atomic_fetch_add(&g_ops, 1);
    }
    return NULL;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    g_futex_page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (g_futex_page == MAP_FAILED) { perror("mmap"); return 1; }
    g_shared_fd = open("/tmp/shared_pos", O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (g_shared_fd < 0) { perror("open"); return 1; }

    pthread_t th[12];
    pthread_create(&th[0], NULL, vm_worker, (void *)0);
    pthread_create(&th[1], NULL, vm_worker, (void *)1);
    pthread_create(&th[2], NULL, vm_worker, (void *)2);
    pthread_create(&th[3], NULL, futex_worker, (void *)0);
    pthread_create(&th[4], NULL, futex_worker, (void *)1);
    pthread_create(&th[5], NULL, net_worker, (void *)0);
    pthread_create(&th[6], NULL, net_worker, (void *)1);
    pthread_create(&th[7], NULL, ipc_worker, (void *)0);
    pthread_create(&th[8], NULL, ipc_worker, (void *)1);
    pthread_create(&th[9], NULL, proc_sig_worker, (void *)0);
    pthread_create(&th[10], NULL, vfs_worker, (void *)0);
    pthread_create(&th[11], NULL, vfs_worker, (void *)1);

    sleep(4);
    atomic_store(&g_stop, 1);
    for (int i = 0; i < 12; i++) pthread_join(th[i], NULL);

    close(g_shared_fd);
    munmap(g_futex_page, 4096);
    long ops = atomic_load(&g_ops);
    int errs = atomic_load(&g_err);
    printf("SMP_STRESS_OK ops=%ld errs=%d\n", ops, errs);
    return (ops > 100 && errs == 0) ? 0 : 1;
}
EOF

gcc -O2 -static -pthread -Wall -Wextra -o "$W/root/bin/smp_stress" "$W/smp_stress.c"
cp /usr/bin/busybox "$W/root/bin/busybox"
for a in sh poweroff echo; do ln -sf /bin/busybox "$W/root/bin/$a"; done

cat > "$W/root/init" << 'EOF'
#!/bin/sh
/bin/smp_stress
rc=$?
echo "SMP_STRESS_RC=$rc"
/bin/poweroff -f
EOF
chmod +x "$W/root/init"
(cd "$W/root" && find . | sort | cpio -o -H newc -R 0:0 --quiet) > "$W/initrd.cpio"

SMP="${SMP:-8}" TIMEOUT="${TIMEOUT:-60}" FERRITE="$KBIN" ./scripts/run.sh ferrite "$W/initrd.cpio" </dev/null > "$W/run.log" 2>&1 || true
tr -d '\r' < "$W/run.log" > "$W/run.clean"

if grep -q "KERNEL PANIC" "$W/run.clean"; then
  echo "[smp-stress] FAIL: kernel panic detected!"
  tail -40 "$W/run.clean"
  exit 1
fi
if grep -q "SMP_STRESS_OK" "$W/run.clean" && grep -q "SMP_STRESS_RC=0" "$W/run.clean"; then
  grep "SMP_STRESS_OK" "$W/run.clean"
  echo "[smp-stress] PASS (8-CPU SMP + --features lockdep)"
  exit 0
fi
echo "[smp-stress] FAIL: did not reach clean completion"
tail -40 "$W/run.clean"
exit 1
