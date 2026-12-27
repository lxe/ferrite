/* A return address no program can have (non-canonical), from a signal frame or as
 * the handler itself, gives the program SIGSEGV. It must not fault the kernel. */
#include "common.h"
#include <signal.h>
#include <stdint.h>
#include <sys/wait.h>
#include <ucontext.h>

#define NON_CANONICAL ((uintptr_t)1 << 63) /* with four or five levels of page tables */
#define KERNEL_HALF ((uintptr_t)0xffffffff80000000)
typedef void (*handler)(int, siginfo_t *, void *);

static void leave_badly(int sig, siginfo_t *info, void *context) {
    (void)sig; (void)info;
    ((ucontext_t *)context)->uc_mcontext.gregs[REG_RIP] = (greg_t)NON_CANONICAL;
}

static void to_kernel_half(int sig, siginfo_t *info, void *context) {
    (void)sig; (void)info;
    ((ucontext_t *)context)->uc_mcontext.gregs[REG_RIP] = (greg_t)KERNEL_HALF;
}

static void report(int sig, siginfo_t *info, void *context) {
    greg_t rip = ((ucontext_t *)context)->uc_mcontext.gregs[REG_RIP];
    printf("caught signal %d, code %d\n", sig, info->si_code);
    CHECK("no fault address", info->si_addr == NULL);
    CHECK("the frame holds the bad address", rip == (greg_t)NON_CANONICAL);
    _exit(0);
}

static void run(const char *name, handler h, handler on_segv) {
    int status = 0;
    pid_t pid = fork();
    if (pid == 0) {
        struct sigaction sa = { .sa_flags = SA_SIGINFO | SA_RESETHAND };
        sa.sa_sigaction = h;
        sigaction(SIGUSR1, &sa, NULL);
        sa.sa_sigaction = on_segv;
        if (on_segv) sigaction(SIGSEGV, &sa, NULL);
        raise(SIGUSR1);
        _exit(0);
    }
    waitpid(pid, &status, 0);
    printf("%s: signal %d\n", name, WIFSIGNALED(status) ? WTERMSIG(status) : 0);
}

int main(void) {
    run("bad address in the signal frame", leave_badly, NULL);
    run("bad handler address", (handler)NON_CANONICAL, NULL);
    run("kernel address in the signal frame", to_kernel_half, NULL);
    run("bad address, SIGSEGV caught", leave_badly, report);
    run("bad address, bad SIGSEGV handler", leave_badly, (handler)NON_CANONICAL);
    printf("still running\n");
    return 0;
}
