// SPDX-License-Identifier: MIT OR Apache-2.0
//
// sigaltstack(2): signal handlers on a stack of their own, which still work when the normal
// one is full.

#define _GNU_SOURCE
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

#ifndef SS_AUTODISARM
#define SS_AUTODISARM (1U << 31)
#endif

static char area[65536] __attribute__((aligned(16)));
static volatile int inside, flags_inside, change_inside, frames_inside;
static sigjmp_buf back;

static int on_area(void) {
    char here;
    return (uintptr_t)&here >= (uintptr_t)area && (uintptr_t)&here < (uintptr_t)area + sizeof area;
}

static void handler(int number, siginfo_t *info, void *context) {
    (void)info;
    ucontext_t *saved = context;
    stack_t stack;
    sigaltstack(NULL, &stack);
    inside = on_area();
    flags_inside = stack.ss_flags;
    change_inside = sigaltstack(&(stack_t){.ss_flags = SS_DISABLE}, NULL) == 0 ? 0 : errno;
    frames_inside = saved->uc_stack.ss_sp == area && saved->uc_stack.ss_size == sizeof area;
    if (number == SIGUSR1) {
        // A second one comes on top of the first.
        raise(SIGUSR2);
    }
}

static void nested(int number) {
    (void)number;
    inside += 10 * on_area();
}

static void overflowed(int number, siginfo_t *info, void *context) {
    (void)number;
    (void)context;
    inside = on_area();
    flags_inside = info->si_code;
    siglongjmp(back, 1);
}

static void handle(int number, void (*function)(int, siginfo_t *, void *), int flags) {
    struct sigaction action = {.sa_sigaction = function, .sa_flags = SA_SIGINFO | flags};
    sigaction(number, &action, NULL);
}

// Uses up the stack: it never sees a 0.
static int forever(volatile char *previous) {
    volatile char block[4096];
    block[0] = previous ? previous[0] : 1;
    return block[0] == 0 ? 0 : forever(block) + block[0];
}

static void show(const char *what) {
    stack_t stack;
    sigaltstack(NULL, &stack);
    printf("%s: %s, flags %#x, size %zu\n", what, stack.ss_sp == area ? "the area" : "nothing",
           (unsigned)stack.ss_flags, stack.ss_size);
    fflush(stdout);
}

int main(void) {
    show("at first");
    stack_t stack = {.ss_sp = area, .ss_size = sizeof area};
    report("sigaltstack", sigaltstack(&stack, NULL));
    show("set");
    stack.ss_size = 2047;
    report("too small", sigaltstack(&stack, NULL));
    stack.ss_size = sizeof area;
    stack.ss_flags = 4;
    report("a bad flag", sigaltstack(&stack, NULL));
    // The C library would look at it first.
    report("a bad address", syscall(SYS_sigaltstack, 8, NULL));
    show("still set");

    handle(SIGUSR1, handler, SA_ONSTACK);
    struct sigaction second = {.sa_handler = nested, .sa_flags = SA_ONSTACK};
    sigaction(SIGUSR2, &second, NULL);
    raise(SIGUSR1);
    report("on the area, both", inside);
    report("the flags there", flags_inside);
    report("changing it there", change_inside);
    check("the context knows it", frames_inside);
    show("afterwards");
    handle(SIGUSR1, handler, 0);
    raise(SIGUSR1);
    report("without SA_ONSTACK only the second", inside);
    report("the change", change_inside);
    // The handler turned it off, but its context had the old one, which comes back.
    show("restored");

    struct rlimit limit = {1 << 20, 1 << 20};
    setrlimit(RLIMIT_STACK, &limit);
    handle(SIGSEGV, overflowed, SA_ONSTACK);
    if (sigsetjmp(back, 1) == 0) {
        forever(NULL);
    }
    report("a full stack", inside);
    report("SEGV_MAPERR", flags_inside);
    pid_t child = fork();
    if (child == 0) {
        show("in a child");
        // Without the other stack nothing can handle it.
        stack = (stack_t){.ss_flags = SS_DISABLE};
        sigaltstack(&stack, NULL);
        forever(NULL);
        _exit(0);
    }
    int status = 0;
    waitpid(child, &status, 0);
    report("without it", WIFSIGNALED(status) ? WTERMSIG(status) : 0);

    stack = (stack_t){.ss_sp = area, .ss_size = sizeof area, .ss_flags = SS_AUTODISARM};
    report("SS_AUTODISARM", sigaltstack(&stack, NULL));
    handle(SIGUSR1, handler, SA_ONSTACK);
    signal(SIGUSR2, SIG_IGN);
    raise(SIGUSR1);
    report("on the area", inside);
    report("off there", flags_inside);
    report("so it can change", change_inside);
    show("and back");
    return 0;
}
