// SPDX-License-Identifier: MIT OR Apache-2.0
//
// clone(2) and clone3(2) without a C library around them: which flags go together, where the ID
// is written, a stack and a thread pointer for the new thread; vfork(2) and posix_spawn(3),
// where the child runs in the parent's memory.

#define _GNU_SOURCE
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <spawn.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

// From the kernel's headers, which are not there with musl.
#define FUTEX_WAIT 0

extern char **environ;

struct arguments {
    uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls;
    uint64_t set_tid, set_tid_size, cgroup;
};

enum {
    AS_THREAD = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM,
    STACK = 65536,
};

// The child must not get here: only calls that fail.
static void refused(const char *what, struct arguments arguments, long size) {
    long result = syscall(SYS_clone3, &arguments, size);
    if (result == 0) {
        _exit(1);
    }
    report(what, result);
}

static void bad_arguments(void) {
    char stack[1];
    struct arguments thread = {.flags = AS_THREAD}, process = {.exit_signal = SIGCHLD}, use;
    refused("clone3: too small", process, 63);
    refused("clone3: a thread that does not share handlers",
            (struct arguments){.flags = CLONE_THREAD | CLONE_VM}, sizeof use);
    refused("clone3: shared handlers without shared memory",
            (struct arguments){.flags = CLONE_SIGHAND, .exit_signal = SIGCHLD}, sizeof use);
    use = thread;
    use.stack = (uintptr_t)stack;
    refused("clone3: a stack without a size", use, sizeof use);
    use = thread;
    use.stack_size = 4096;
    refused("clone3: a size without a stack", use, sizeof use);
    use = process;
    use.exit_signal = 0x111;
    refused("clone3: no such signal", use, sizeof use);
    use = process;
    use.flags = 17;
    refused("clone3: a signal among the flags", use, sizeof use);
    use = process;
    use.flags = 0x400000;
    refused("clone3: CLONE_DETACHED", use, sizeof use);
    use = thread;
    use.flags |= CLONE_SETTLS;
    use.tls = first_address_too_high();
    refused("clone3: a thread pointer in the kernel", use, sizeof use);

    // A program that is newer than the kernel: fine as long as it asks for nothing new.
    union {
        struct arguments known;
        char bytes[256];
    } newer = {.known = {.exit_signal = SIGCHLD}};
    newer.bytes[200] = 1;
    report("clone3: something unknown", syscall(SYS_clone3, &newer, sizeof newer));
    newer.bytes[200] = 0;
    long child = syscall(SYS_clone3, &newer, sizeof newer);
    if (child == 0) {
        _exit(12);
    }
    int status = 0;
    check("clone3: zeros at the end", waitpid(child, &status, 0) == child);
    report("its status", WEXITSTATUS(status));
    report("clone3: larger than a page", syscall(SYS_clone3, &newer, 4097));
    report("clone3: a bad address", syscall(SYS_clone3, 8, 88));
    report("clone: a thread that does not share handlers",
           syscall(SYS_clone, CLONE_THREAD | CLONE_VM, 0, 0, 0, 0));
    report("set_robust_list with a bad size", syscall(SYS_set_robust_list, NULL, 23));
}

// A thread made by hand, as the C library's clone(3) refuses to: a thread that the library does
// not know of cannot use it. So nothing in the thread may call the library, not even for errno.
static _Atomic int go, said, ended_word;
static _Atomic long own_pointer;
static int parent_word;

static __attribute__((used)) int in_thread(void) {
    long pointer;
    __asm__ volatile("mov %%fs:0, %0" : "=r"(pointer));
    own_pointer = pointer;
    said = 42;
    while (!go) {
    }
    return 0;
}

// clone(2) with the arguments in the same order as the syscall has them. The child starts on an
// empty stack, so it cannot return from here: it calls `in_thread` and ends.
long thread_by_hand(long flags, void *stack, int *parent_id, _Atomic int *child_id, void *pointer);
__asm__(".globl thread_by_hand\n"
        "thread_by_hand:\n"
        "    mov $56, %eax\n" // clone
        "    mov %rcx, %r10\n"
        "    syscall\n"
        "    test %rax, %rax\n"
        "    jz 1f\n"
        "    ret\n"
        "1:  call in_thread\n"
        "    mov %eax, %edi\n"
        "    mov $60, %eax\n" // exit
        "    syscall\n");

static void threads_by_hand(void) {
    static long block[16] __attribute__((aligned(64)));
    char *stack = mmap(NULL, STACK, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    block[0] = 4711;
    long id = thread_by_hand(AS_THREAD | CLONE_SETTLS | CLONE_PARENT_SETTID | CLONE_CHILD_SETTID |
                                 CLONE_CHILD_CLEARTID,
                             stack + STACK, &parent_word, &ended_word, block);
    check("clone: a thread", id > 0 && id != getpid());
    if (id < 0) {
        return;
    }
    check("its ID was written", parent_word == id);
    while (!said) {
    }
    report("it ran", said);
    report("with the thread pointer it was given", own_pointer);
    check("its ID is there while it runs", ended_word == id);
    go = 1;
    for (int now; (now = ended_word) != 0;) {
        syscall(SYS_futex, &ended_word, FUTEX_WAIT, now, NULL, NULL, 0);
    }
    printf("it was cleared, and the waiter woken\n");
    munmap(stack, STACK);

    // The IDs of a process.
    int in_parent = 0, in_child = 0;
    long child = syscall(SYS_clone, CLONE_PARENT_SETTID | CLONE_CHILD_SETTID | SIGCHLD, 0,
                         &in_parent, &in_child, 0);
    if (child == 0) {
        _exit(in_child == getpid() && in_parent == 0 ? 5 : 6);
    }
    int status = 0;
    waitpid(child, &status, 0);
    check("clone: the ID in the parent", in_parent == child && in_child == 0);
    report("and in the child", WEXITSTATUS(status));
}

// vfork: the parent sleeps, and sees what the child does with its memory.
static volatile int written;

static int write_there(void *argument) {
    written = *(int *)argument + 1;
    return 3;
}

static void handler(int signal) {
    (void)signal;
}

static void in_parents_memory(void) {
    pid_t parent = getpid();
    int status = 0;
    pid_t child = vfork();
    if (child == 0) {
        usleep(20000);
        written = getppid() == parent ? 1 : 2;
        _exit(8);
    }
    report("vfork: what the child wrote is there at once", written);
    waitpid(child, &status, 0);
    report("its status", WEXITSTATUS(status));

    // The parent goes on when the child has started another program.
    child = vfork();
    if (child == 0) {
        written = 3;
        execl("/proc/self/exe", "clone", "sleep", NULL);
        _exit(9);
    }
    report("vfork and execve", written);
    check("the program still runs", waitpid(child, &status, WNOHANG) == 0);
    waitpid(child, &status, 0);
    report("its status", WEXITSTATUS(status));

    // The memory of the parent is still there after many of them.
    char *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    strcpy(page, "still here");
    // Static, as the compiler may keep others in registers that the child changes.
    static int good, i;
    for (i = 0; i < 50; i++) {
        child = vfork();
        if (child == 0) {
            if (i % 2) {
                execl("/proc/self/exe", "clone", "quick", NULL);
            }
            _exit(4);
        }
        waitpid(child, &status, 0);
        good += WEXITSTATUS(status) == 4;
    }
    report("vfork 50 times", good);
    printf("the parent's memory: %s\n", page);

    // A child killed while the parent sleeps lets it go on.
    child = vfork();
    if (child == 0) {
        kill(getpid(), SIGKILL);
        _exit(0);
    }
    waitpid(child, &status, 0);
    check("vfork: a killed child", WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);

    // And a parent that is killed while it waits for one.
    int fds[2];
    if (pipe(fds) < 0) {
        return;
    }
    child = fork();
    if (child == 0) {
        if (vfork() == 0) {
            close(fds[0]);
            write(fds[1], "", 1);
            usleep(50000);
            _exit(0);
        }
        _exit(0);
    }
    char byte;
    close(fds[1]);
    read(fds[0], &byte, 1);
    kill(child, SIGKILL);
    waitpid(child, &status, 0);
    check("vfork: a killed parent", WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
    // Its child lives on, in what was the memory of both.
    report("the pipe ends when the child does", read(fds[0], &byte, 1));
    close(fds[0]);

    // CLONE_VM without waiting: two processes in one memory.
    static char other_stack[STACK] __attribute__((aligned(16)));
    written = 0;
    child = clone(write_there, other_stack + STACK, CLONE_VM | SIGCHLD, &(int){6});
    check("CLONE_VM: another process", child != getpid() && child > 0);
    waitpid(child, &status, 0);
    report("its status", WEXITSTATUS(status));
    report("it wrote", written);

    // With handlers reset.
    signal(SIGUSR1, handler);
    signal(SIGUSR2, SIG_IGN);
    struct arguments clear = {.flags = 0x100000000, .exit_signal = SIGCHLD};
    child = syscall(SYS_clone3, &clear, sizeof clear);
    if (child == 0) {
        struct sigaction first, second;
        sigaction(SIGUSR1, NULL, &first);
        sigaction(SIGUSR2, NULL, &second);
        _exit((first.sa_handler == SIG_DFL) + 2 * (second.sa_handler == SIG_IGN));
    }
    waitpid(child, &status, 0);
    report("CLONE_CLEAR_SIGHAND", WEXITSTATUS(status));
}

static void spawn(void) {
    char *arguments[] = {"clone", "echo", NULL};
    posix_spawn_file_actions_t actions;
    posix_spawn_file_actions_init(&actions);
    int fds[2];
    if (pipe(fds) < 0) {
        return;
    }
    posix_spawn_file_actions_adddup2(&actions, fds[1], 1);
    posix_spawn_file_actions_addclose(&actions, fds[0]);
    pid_t child;
    int error = posix_spawn(&child, "/proc/self/exe", &actions, NULL, arguments, environ);
    report("posix_spawn", error);
    close(fds[1]);
    char text[32] = "";
    read(fds[0], text, sizeof text - 1);
    printf("it says: %s\n", text);
    int status = 0;
    waitpid(child, &status, 0);
    report("its status", WEXITSTATUS(status));
    report("posix_spawn of a missing file",
           posix_spawn(&child, "/missing", NULL, NULL, arguments, environ));
    report("nobody is left", waitpid(-1, NULL, 0));
}

int main(int argc, char **argv) {
    if (argc > 1) {
        if (!strcmp(argv[1], "sleep")) {
            usleep(30000);
        } else if (!strcmp(argv[1], "echo")) {
            write(1, "hello", 5);
        }
        return 4;
    }
    bad_arguments();
    threads_by_hand();
    in_parents_memory();
    spawn();
    return 0;
}
