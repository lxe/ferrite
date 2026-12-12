/* ptrace(2) + process_vm_readv/writev differential tests against Linux. */
#define _GNU_SOURCE
#include "common.h"
#include <elf.h>
#include <fcntl.h>
#include <linux/ptrace.h>
#include <signal.h>
#include <stdint.h>
#include <sys/ptrace.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/user.h>
#include <sys/wait.h>

static volatile uint64_t target_word = 0x1122334455667788ULL;
static char target_msg[32] = "hello-from-tracee";

__attribute__((noinline))
static int bp_target_fn(int x) {
    /* Pure register work so patching the first byte with 0xCC is clean. */
    asm volatile("" : "+r"(x));
    return x + 41;
}

static long raw_get_syscall_info(pid_t pid, size_t sz, struct ptrace_syscall_info *info) {
    return syscall(SYS_ptrace, PTRACE_GET_SYSCALL_INFO, pid, (void *)sz, info);
}

static void test_traceme_syscall_and_regs(void) {
    pid_t pid = fork();
    if (pid == 0) {
        if (ptrace(PTRACE_TRACEME, 0, NULL, NULL) != 0) _exit(99);
        raise(SIGSTOP);
        /* Syscall we will inspect and another we will skip/rewrite. */
        long g1 = syscall(SYS_getpid);
        long g2 = syscall(SYS_getuid);
        int ok = (g1 > 0 && g2 == 12345) ? 42 : 77;
        _exit(ok);
    }

    int st = 0;
    CHECK("wait initial SIGSTOP", waitpid(pid, &st, 0) == pid && WIFSTOPPED(st) && WSTOPSIG(st) == SIGSTOP);
    CHECK("SETOPTIONS TRACESYSGOOD", ptrace(PTRACE_SETOPTIONS, pid, 0, PTRACE_O_TRACESYSGOOD) == 0);

    /* Check TracerPid in /proc/<pid>/status */
    char spath[64], sbuf[1024];
    snprintf(spath, sizeof spath, "/proc/%d/status", pid);
    int sfd = open(spath, O_RDONLY);
    int tracer_ok = 0;
    if (sfd >= 0) {
        ssize_t n = read(sfd, sbuf, sizeof sbuf - 1);
        close(sfd);
        if (n > 0) {
            sbuf[n] = 0;
            char want[64];
            snprintf(want, sizeof want, "TracerPid:\t%d\n", getpid());
            tracer_ok = strstr(sbuf, want) != NULL;
        }
    }
    CHECK("proc TracerPid matches", tracer_ok);

    /* PEEKDATA / POKEDATA */
    errno = 0;
    long w = ptrace(PTRACE_PEEKDATA, pid, (void *)&target_word, NULL);
    CHECK("PEEKDATA initial", errno == 0 && (uint64_t)w == 0x1122334455667788ULL);
    CHECK("POKEDATA", ptrace(PTRACE_POKEDATA, pid, (void *)&target_word, (void *)0xaabbccddeeff0011ULL) == 0);
    errno = 0;
    w = ptrace(PTRACE_PEEKDATA, pid, (void *)&target_word, NULL);
    CHECK("PEEKDATA after poke", errno == 0 && (uint64_t)w == 0xaabbccddeeff0011ULL);

    /* process_vm_readv / process_vm_writev */
    char local_buf[32] = {0};
    struct iovec liov = { local_buf, 17 };
    struct iovec riov = { target_msg, 17 };
    ssize_t rn = syscall(SYS_process_vm_readv, pid, &liov, 1, &riov, 1, 0);
    CHECK("process_vm_readv", rn == 17 && memcmp(local_buf, "hello-from-tracee", 17) == 0);
    const char *patch = "patched-by-tracer";
    struct iovec wliov = { (void *)patch, 17 };
    ssize_t wn = syscall(SYS_process_vm_writev, pid, &wliov, 1, &riov, 1, 0);
    memset(local_buf, 0, sizeof local_buf);
    ssize_t rn2 = syscall(SYS_process_vm_readv, pid, &liov, 1, &riov, 1, 0);
    CHECK("process_vm_writev", wn == 17 && rn2 == 17 && memcmp(local_buf, "patched-by-tracer", 17) == 0);

    int saw_getpid_enter = 0, saw_getpid_exit = 0, rewrote_getuid = 0;
    int in_getpid = 0, in_getuid = 0;
    for (int step = 0; step < 200; step++) {
        CHECK("PTRACE_SYSCALL", ptrace(PTRACE_SYSCALL, pid, 0, 0) == 0);
        if (waitpid(pid, &st, 0) != pid) break;
        if (WIFEXITED(st)) break;
        if (!WIFSTOPPED(st)) break;
        if (WSTOPSIG(st) != (SIGTRAP | 0x80)) continue;

        struct ptrace_syscall_info si;
        memset(&si, 0, sizeof si);
        long rsz = raw_get_syscall_info(pid, sizeof si, &si);
        if (si.op == PTRACE_SYSCALL_INFO_ENTRY) {
            if (si.entry.nr == SYS_getpid) {
                saw_getpid_enter = (rsz >= 80);
                in_getpid = 1;
                /* Also check GETREGSET(NT_PRSTATUS) */
                struct user_regs_struct regs;
                struct iovec ri = { &regs, sizeof regs };
                if (ptrace(PTRACE_GETREGSET, pid, (void *)NT_PRSTATUS, &ri) == 0 &&
                    ri.iov_len == sizeof regs && regs.orig_rax == SYS_getpid) {
                    saw_getpid_enter += 1;
                }
            } else if (si.entry.nr == SYS_getuid) {
                /* Skip getuid by setting orig_rax = -1 and rax = 12345 */
                struct user_regs_struct regs;
                if (ptrace(PTRACE_GETREGS, pid, 0, &regs) == 0) {
                    regs.orig_rax = (unsigned long long)-1;
                    regs.rax = 12345;
                    if (ptrace(PTRACE_SETREGS, pid, 0, &regs) == 0) {
                        in_getuid = 1;
                    }
                }
            }
        } else if (si.op == PTRACE_SYSCALL_INFO_EXIT) {
            if (in_getpid) {
                saw_getpid_exit = (rsz >= 33 && si.exit.rval == pid && si.exit.is_error == 0);
                in_getpid = 0;
            } else if (in_getuid) {
                /* Rewritten syscall must return 12345 */
                struct user_regs_struct regs;
                if (ptrace(PTRACE_GETREGS, pid, 0, &regs) == 0) {
                    regs.rax = 12345;
                    ptrace(PTRACE_SETREGS, pid, 0, &regs);
                }
                rewrote_getuid = 1;
                in_getuid = 0;
            }
        }
    }
    CHECK("saw getpid entry + GETREGSET", saw_getpid_enter == 2);
    CHECK("saw getpid exit", saw_getpid_exit == 1);
    CHECK("rewrote getuid", rewrote_getuid == 1);
    CHECK("tracee exit code 42", WIFEXITED(st) && WEXITSTATUS(st) == 42);
}

static void test_breakpoint_and_singlestep(void) {
    pid_t pid = fork();
    if (pid == 0) {
        if (ptrace(PTRACE_TRACEME, 0, NULL, NULL) != 0) _exit(99);
        raise(SIGSTOP);
        int v = bp_target_fn(1);
        _exit(v);
    }

    int st = 0;
    CHECK("bp wait SIGSTOP", waitpid(pid, &st, 0) == pid && WIFSTOPPED(st) && WSTOPSIG(st) == SIGSTOP);
    uintptr_t fn_addr = (uintptr_t)bp_target_fn;
    errno = 0;
    long orig = ptrace(PTRACE_PEEKTEXT, pid, (void *)fn_addr, NULL);
    CHECK("bp PEEKTEXT", errno == 0);
    long patched = (orig & ~0xffL) | 0xccL;
    CHECK("bp POKETEXT 0xCC", ptrace(PTRACE_POKETEXT, pid, (void *)fn_addr, (void *)patched) == 0);
    CHECK("bp CONT", ptrace(PTRACE_CONT, pid, 0, 0) == 0);
    CHECK("bp hit SIGTRAP", waitpid(pid, &st, 0) == pid && WIFSTOPPED(st) && WSTOPSIG(st) == SIGTRAP);

    struct user_regs_struct regs;
    CHECK("bp GETREGS", ptrace(PTRACE_GETREGS, pid, 0, &regs) == 0);
    CHECK("bp RIP == fn+1", regs.rip == fn_addr + 1);

    /* Restore original instruction, rewind RIP, and single-step once! */
    CHECK("bp restore POKETEXT", ptrace(PTRACE_POKETEXT, pid, (void *)fn_addr, (void *)orig) == 0);
    regs.rip = fn_addr;
    CHECK("bp rewind SETREGS", ptrace(PTRACE_SETREGS, pid, 0, &regs) == 0);
    CHECK("bp SINGLESTEP", ptrace(PTRACE_SINGLESTEP, pid, 0, 0) == 0);
    CHECK("bp SINGLESTEP SIGTRAP", waitpid(pid, &st, 0) == pid && WIFSTOPPED(st) && WSTOPSIG(st) == SIGTRAP);
    struct user_regs_struct regs2;
    CHECK("bp GETREGS after step", ptrace(PTRACE_GETREGS, pid, 0, &regs2) == 0 && regs2.rip > fn_addr);

    CHECK("bp final CONT", ptrace(PTRACE_CONT, pid, 0, 0) == 0);
    CHECK("bp exit 42", waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 42);
}

static void test_seize_and_events(void) {
    /* Test PTRACE_SEIZE + PTRACE_INTERRUPT + PTRACE_O_TRACEFORK + PTRACE_O_TRACEEXIT + DETACH */
    int pfd[2];
    pipe(pfd);
    pid_t pid = fork();
    if (pid == 0) {
        close(pfd[1]);
        char c;
        read(pfd[0], &c, 1); /* wait until parent seizes us */
        pid_t g = fork();
        if (g == 0) _exit(13);
        int gst = 0;
        waitpid(g, &gst, 0);
        _exit(WIFEXITED(gst) ? WEXITSTATUS(gst) : 99);
    }
    close(pfd[0]);

    CHECK("SEIZE", ptrace(PTRACE_SEIZE, pid, 0, (void *)(long)(PTRACE_O_TRACEFORK | PTRACE_O_TRACEEXIT)) == 0);
    CHECK("INTERRUPT", ptrace(PTRACE_INTERRUPT, pid, 0, 0) == 0);
    int st = 0;
    CHECK("INTERRUPT stop", waitpid(pid, &st, 0) == pid && WIFSTOPPED(st) && (st >> 16) == PTRACE_EVENT_STOP);
    CHECK("CONT after INTERRUPT", ptrace(PTRACE_CONT, pid, 0, 0) == 0);
    write(pfd[1], "x", 1);
    close(pfd[1]);

    int saw_fork_ev = 0, saw_exit_ev = 0;
    pid_t grandchild = -1;
    int child_exit_status = -1;
    for (int i = 0; i < 40; i++) {
        pid_t w = waitpid(-1, &st, __WALL);
        if (w <= 0) break;
        if (w == pid && WIFEXITED(st)) {
            child_exit_status = WEXITSTATUS(st);
            break;
        }
        if (WIFSTOPPED(st)) {
            int ev = st >> 16;
            if (w == pid && ev == PTRACE_EVENT_FORK) {
                unsigned long msg = 0;
                if (ptrace(PTRACE_GETEVENTMSG, pid, 0, &msg) == 0 && msg > 0) {
                    grandchild = (pid_t)msg;
                    saw_fork_ev = 1;
                }
                ptrace(PTRACE_CONT, pid, 0, 0);
            } else if (w == pid && ev == PTRACE_EVENT_EXIT) {
                unsigned long msg = 0;
                if (ptrace(PTRACE_GETEVENTMSG, pid, 0, &msg) == 0 && (msg >> 8) == 13) {
                    saw_exit_ev = 1;
                }
                ptrace(PTRACE_CONT, pid, 0, 0);
            } else if (w == grandchild || w != pid) {
                /* Detach grandchild cleanly so child can reap it */
                ptrace(PTRACE_DETACH, w, 0, 0);
            } else {
                ptrace(PTRACE_CONT, w, 0, 0);
            }
        }
    }
    CHECK("TRACEFORK event", saw_fork_ev == 1);
    CHECK("TRACEEXIT event", saw_exit_ev == 1);
    CHECK("seized child exit 13", child_exit_status == 13);
}

int main(void) {
    (void)errname;
    test_traceme_syscall_and_regs();
    test_breakpoint_and_singlestep();
    test_seize_and_events();
    return 0;
}
