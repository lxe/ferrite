/* A signal that cannot be delivered or returned from, because the program's stack
 * pointer or alternate stack is no usable address, ends the program with SIGSEGV. */
#include "common.h"
#include <signal.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <ucontext.h>

static void nothing(int sig) { (void)sig; }

static void no_stack(int sig, siginfo_t *info, void *context) {
    (void)sig; (void)info;
    ((ucontext_t *)context)->uc_mcontext.gregs[REG_RSP] = 0;
    ((ucontext_t *)context)->uc_mcontext.gregs[REG_RIP] = 0;
}

/* The next signal, from the jump to address 0, finds no stack. */
static void deliver_without_stack(void) {
    struct sigaction sa = { .sa_flags = SA_SIGINFO };
    signal(SIGSEGV, nothing);
    sa.sa_sigaction = no_stack;
    sigaction(SIGUSR1, &sa, NULL);
    raise(SIGUSR1);
}

static void deliver_on_wrapping_altstack(void) {
    stack_t alt = { .ss_sp = (void *)(uintptr_t)-4096, .ss_size = 65536 };
    struct sigaction sa = { .sa_flags = SA_ONSTACK };
    SYS("sigaltstack", syscall(SYS_sigaltstack, &alt, NULL));
    sa.sa_handler = nothing;
    sigaction(SIGUSR1, &sa, NULL);
    raise(SIGUSR1);
}

static void return_without_stack(void) {
    __asm__ volatile("xor %%esp, %%esp; syscall" : : "a"(SYS_rt_sigreturn) : "rcx", "r11", "memory");
}

static void run(const char *name, void (*body)(void)) {
    int status = 0;
    pid_t pid = fork();
    if (pid == 0) { body(); _exit(0); }
    waitpid(pid, &status, 0);
    printf("%s: signal %d\n", name, WIFSIGNALED(status) ? WTERMSIG(status) : 0);
}

int main(void) {
    run("signal without a stack", deliver_without_stack);
    run("signal on a wrapping alternate stack", deliver_on_wrapping_altstack);
    run("sigreturn without a stack", return_without_stack);
    printf("still running\n");
    return 0;
}
