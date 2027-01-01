// SPDX-License-Identifier: MIT OR Apache-2.0
//
// A process as a descriptor: pidfd_open(2), pidfd_send_signal(2), CLONE_PIDFD of clone(2), and
// waitid(2) with P_PIDFD. What it is ready for and when, in poll(2) and epoll(7); that it means
// the same process also when that one is gone; who may be told what in a siginfo_t; and that a
// call that fails leaves neither a child nor a descriptor behind.
//
// What needs root is in pidfd_root.c, and what happens when the number is used again in
// userspace/checks/numbers.c.

#define _GNU_SOURCE
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

#ifndef P_PIDFD
#define P_PIDFD 3
#endif
#ifndef CLONE_PIDFD
#define CLONE_PIDFD 0x1000
#endif

#define TO_THREAD 1
#define TO_PROCESS 2
#define TO_GROUP 4

static int open_process(pid_t pid, unsigned flags) {
    return syscall(SYS_pidfd_open, pid, flags);
}

static int send(int fd, int signal, siginfo_t *info, unsigned flags) {
    return syscall(SYS_pidfd_send_signal, fd, signal, info, flags);
}

static pid_t waits(void) {
    pid_t child = fork();
    if (child == 0) {
        for (;;) {
            pause();
        }
    }
    return child;
}

// Ends when its standard input does, which is the other end of `pipe`.
static pid_t ends_with(int *pipe) {
    pid_t child = fork();
    if (child == 0) {
        char byte;
        close(pipe[1]);
        read(pipe[0], &byte, 1);
        _exit(5);
    }
    return child;
}

static void end_child(pid_t child) {
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
}

static void ready(const char *what, int fd, int timeout) {
    struct pollfd entry = {.fd = fd, .events = POLLIN | POLLOUT};
    int count = poll(&entry, 1, timeout);
    printf("%s: %d, %#x\n", what, count, (unsigned)entry.revents);
    fflush(stdout);
}

static int lowest_free(void) {
    int fd = dup(0);
    close(fd);
    return fd;
}

static void *wait_here(void *argument) {
    pid_t *id = argument;
    __atomic_store_n(id, syscall(SYS_gettid), __ATOMIC_SEQ_CST);
    pause();
    return argument;
}

static void opening(void) {
    report("process 0", open_process(0, 0));
    report("process -1", open_process(-1, 0));
    report("unknown flags", open_process(getpid(), 1));
    pid_t child = fork();
    if (child == 0) {
        _exit(0);
    }
    waitpid(child, NULL, 0);
    report("a process that is gone", open_process(child, 0));

    pthread_t thread;
    pid_t id = 0;
    pthread_create(&thread, NULL, wait_here, &id);
    while (__atomic_load_n(&id, __ATOMIC_SEQ_CST) == 0) {
        usleep(1000);
    }
    // EINVAL, and ENOENT since Linux 6.15.
    int fd = open_process(id, 0);
    check("not for a thread", fd == -1 && (errno == EINVAL || errno == ENOENT));

    fd = open_process(getpid(), 0);
    check("for itself", fd >= 0);
    report("closed by execve", fcntl(fd, F_GETFD));
    printf("its flags: %#x\n", fcntl(fd, F_GETFL) & (O_ACCMODE | O_NONBLOCK));
    char path[64], name[64] = "";
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    readlink(path, name, sizeof name - 1);
    printf("its name: %s\n", name);
    report("read", read(fd, name, 8));
    report("write", write(fd, name, 8));
    report("lseek", lseek(fd, 0, SEEK_SET));
    check("nothing to map", mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0) == MAP_FAILED);
    ready("it runs", fd, 0);
    close(fd);
    fd = open_process(getpid(), O_NONBLOCK);
    printf("without waiting: %#x\n", fcntl(fd, F_GETFL) & (O_ACCMODE | O_NONBLOCK));
    close(fd);
}

static void ending(void) {
    int pipes[2];
    pipe(pipes);
    pid_t child = ends_with(pipes);
    int fd = open_process(child, 0), other = open_process(child, 0);
    int epoll = epoll_create1(0);
    struct epoll_event event = {.events = EPOLLIN | EPOLLET};
    report("epoll takes it", epoll_ctl(epoll, EPOLL_CTL_ADD, fd, &event));
    report("nothing yet", epoll_wait(epoll, &event, 1, 20));
    ready("still running", fd, 20);
    close(pipes[1]);
    // While poll waits.
    ready("it has ended", fd, 5000);
    ready("so says the other descriptor", other, 0);
    event.events = 0;
    report("epoll says so", epoll_wait(epoll, &event, 1, 5000));
    printf("epoll: %#x\n", (unsigned)event.events);
    report("only once", epoll_wait(epoll, &event, 1, 0));
    report("a signal for it goes nowhere", send(fd, SIGKILL, NULL, 0));
    int late = open_process(child, 0);
    ready("opened after its end", late, 0);

    siginfo_t info;
    memset(&info, 0, sizeof info);
    report("only look", waitid(P_PIDFD, fd, &info, WEXITED | WNOWAIT));
    printf("code %d status %d, %s\n", info.si_code, info.si_status,
           info.si_pid == child ? "the child" : "somebody else");
    ready("it is still there", fd, 0);
    report("take it", waitid(P_PIDFD, other, &info, WEXITED));
    report("only once", waitid(P_PIDFD, other, &info, WEXITED));
    ready("gone", fd, 0);
    event.events = 0;
    report("epoll says that it is gone", epoll_wait(epoll, &event, 1, 5000));
    printf("epoll: %#x\n", (unsigned)event.events);
    struct pollfd entry = {.fd = late};
    report("also without being asked", poll(&entry, 1, 0));
    printf("poll: %#x\n", (unsigned)entry.revents);
    report("a signal for nobody", send(fd, 0, NULL, 0));
    report("not even a wrong one", send(fd, 99, NULL, 0));
    close(fd);
    close(other);
    close(late);
    close(epoll);
    close(pipes[0]);
}

static void waiting(void) {
    pid_t child = waits();
    int fd = open_process(child, O_NONBLOCK);
    siginfo_t info;
    memset(&info, 0xff, sizeof info);
    report("no waiting, says the option", waitid(P_PIDFD, fd, &info, WEXITED | WNOHANG));
    report("its child", info.si_pid);
    report("no waiting, says the descriptor", waitid(P_PIDFD, fd, &info, WEXITED));
    fcntl(fd, F_SETFL, 0);
    kill(child, SIGSTOP);
    report("it waits", waitid(P_PIDFD, fd, &info, WSTOPPED));
    report("stopped by", info.si_status);
    ready("a stop is not the end", fd, 0);
    end_child(child);
    close(fd);

    // The child asks: this program's own parent may be the kernel.
    child = fork();
    if (child == 0) {
        int own = open_process(getpid(), 0), parent = open_process(getppid(), 0);
        report("not a child: itself", waitid(P_PIDFD, own, &info, WEXITED));
        report("not a child: the parent", waitid(P_PIDFD, parent, &info, WEXITED));
        report("but it can be told something", send(parent, 0, NULL, 0));
        _exit(0);
    }
    waitpid(child, NULL, 0);
    report("not a process", waitid(P_PIDFD, 0, &info, WEXITED | WNOHANG));
    report("not open", waitid(P_PIDFD, 999, &info, WEXITED | WNOHANG));
    report("-1", waitid(P_PIDFD, -1, &info, WEXITED | WNOHANG));

    // Two children, and the one that is not meant ends first.
    int first[2], second[2];
    pipe2(first, O_CLOEXEC);
    pid_t one = ends_with(first);
    pipe2(second, O_CLOEXEC);
    pid_t two = fork();
    if (two == 0) {
        char byte;
        close(first[1]);
        close(second[1]);
        read(second[0], &byte, 1);
        _exit(6);
    }
    fd = open_process(two, 0);
    close(first[1]);
    waitid(P_PID, one, &info, WEXITED | WNOWAIT);
    report("the other one does not count", waitid(P_PIDFD, fd, &info, WEXITED | WNOHANG));
    report("its child", info.si_pid);
    close(second[1]);
    report("this one does", waitid(P_PIDFD, fd, &info, WEXITED));
    report("status", info.si_status);
    waitpid(one, NULL, 0);
    close(fd);
    close(first[0]);
    close(second[0]);
}

// What the handler of the last signal saw.
static volatile sig_atomic_t came, came_code, came_from;
static void *volatile came_value;

static void on_signal(int signal, siginfo_t *info, void *context) {
    (void)context;
    came_code = info->si_code;
    came_from = info->si_pid;
    came_value = info->si_value.sival_ptr;
    came = signal;
}

static void last_signal(const char *what) {
    printf("%s: signal %d code %d\n", what, (int)came, (int)came_code);
    fflush(stdout);
    came = came_code = 0;
}

static void signals(void) {
    struct sigaction action = {.sa_sigaction = on_signal, .sa_flags = SA_SIGINFO};
    sigaction(SIGUSR1, &action, NULL);
    sigaction(SIGUSR2, &action, NULL);
    int fd = open_process(getpid(), 0);
    report("is it there?", send(fd, 0, NULL, 0));
    report("to itself", send(fd, SIGUSR1, NULL, 0));
    check("from itself", came_from == getpid());
    last_signal("it came");
    report("to the process", send(fd, SIGUSR1, NULL, TO_PROCESS));
    last_signal("it came");
    report("to the main thread", send(fd, SIGUSR2, NULL, TO_THREAD));
    last_signal("it came");
    report("no such signal", send(fd, 65, NULL, 0));
    report("unknown flags", send(fd, SIGUSR1, NULL, 8));
    report("two flags", send(fd, SIGUSR1, NULL, TO_PROCESS | TO_THREAD));
    report("not a process", send(0, SIGUSR1, NULL, 0));
    report("not open", send(999, SIGUSR1, NULL, 0));

    siginfo_t info;
    memset(&info, 0, sizeof info);
    info.si_signo = SIGUSR2;
    info.si_code = SI_QUEUE;
    info.si_pid = 12345;
    info.si_value.sival_ptr = (void *)0x123456789abc;
    report("another signal in the information", send(fd, SIGUSR1, &info, 0));
    report("no information there", send(fd, SIGUSR1, (siginfo_t *)8, 0));
    report("with a value", send(fd, SIGUSR2, &info, 0));
    check("the value", came_value == (void *)0x123456789abc && came_from == 12345);
    last_signal("it came");
    info.si_code = SI_USER;
    report("to itself it may say anything", send(fd, SIGUSR2, &info, 0));
    last_signal("it came");
    close(fd);

    pid_t child = waits();
    fd = open_process(child, 0);
    report("but not to others: kill", send(fd, SIGUSR2, &info, 0));
    info.si_code = SI_KERNEL;
    report("nor the kernel", send(fd, SIGUSR2, &info, 0));
    info.si_code = SI_TKILL;
    report("nor tkill", send(fd, SIGUSR2, &info, 0));
    info.si_code = SI_QUEUE;
    info.si_signo = SIGKILL;
    report("a value for the child", send(fd, SIGKILL, &info, 0));
    int status = 0;
    waitpid(child, &status, 0);
    printf("its status: %#x\n", status);
    report("nobody is there", send(fd, SIGKILL, &info, 0));
    close(fd);
}

static void groups(void) {
    // The leader of a group ends; the group goes by its number as long as it has a member.
    int pipes[2];
    pipe(pipes);
    pid_t leader = fork();
    if (leader == 0) {
        setpgid(0, 0);
        pid_t member = waits();
        write(pipes[1], &member, sizeof member);
        pause();
    }
    pid_t member = 0;
    read(pipes[0], &member, sizeof member);
    int fd = open_process(leader, 0), other = open_process(member, 0);
    report("the group", send(fd, 0, NULL, TO_GROUP));
    report("a member is no group", send(other, 0, NULL, TO_GROUP));
    end_child(leader);
    report("the leader is gone", send(fd, 0, NULL, 0));
    report("the group is there", send(fd, SIGTERM, NULL, TO_GROUP));
    // Whether somebody has waited for it already depends on who starts this program.
    struct pollfd entry = {.fd = other, .events = POLLIN};
    poll(&entry, 1, 5000);
    check("the member has ended", entry.revents & POLLIN);
    // Nobody here waits for it, so it may be a zombie for a moment more.
    int gone = 0;
    for (int i = 0; i < 2000 && !gone; i++) {
        gone = send(fd, 0, NULL, TO_GROUP) == -1 && errno == ESRCH;
        usleep(1000);
    }
    check("then the group is gone", gone);
    close(fd);
    close(other);
    close(pipes[0]);
    close(pipes[1]);
}

static void directories(void) {
    char path[64];
    pid_t child = waits();
    snprintf(path, sizeof path, "/proc/%d", child);
    int directory = open(path, O_RDONLY | O_DIRECTORY);
    int place = open(path, O_PATH);
    snprintf(path, sizeof path, "/proc/%d/task/%d", child, child);
    int thread = open(path, O_RDONLY | O_DIRECTORY);
    int proc = open("/proc", O_RDONLY | O_DIRECTORY);
    report("its directory in /proc", send(directory, 0, NULL, 0));
    report("only the place of that", send(place, 0, NULL, 0));
    report("the directory of a thread", send(thread, 0, NULL, 0));
    report("/proc", send(proc, 0, NULL, 0));
    siginfo_t info;
    report("waitid does not take it", waitid(P_PIDFD, directory, &info, WEXITED | WNOHANG));
    report("the signal", send(directory, SIGKILL, NULL, 0));
    waitpid(child, NULL, 0);
    report("gone", send(directory, 0, NULL, 0));
    close(directory);
    close(place);
    close(thread);
    close(proc);
}

// The first version of it, which is enough here.
struct arguments {
    uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls;
};

// Starts a child that ends with 9 if it has the descriptor too, else with 8.
static long start(struct arguments *arguments) {
    int free = lowest_free();
    long child = syscall(SYS_clone3, arguments, sizeof *arguments);
    if (child == 0) {
        _exit(fcntl(free, F_GETFD) == -1 ? 8 : 9);
    }
    return child;
}

static void failed(const char *what, struct arguments arguments) {
    int before = lowest_free();
    report(what, start(&arguments));
    check("no descriptor is left", lowest_free() == before);
    check("and no child", waitpid(-1, NULL, WNOHANG) == -1 && errno == ECHILD);
}

static void cloning(void) {
    int fd = -1, id = 0;
    struct arguments arguments = {
        .flags = CLONE_PIDFD, .pidfd = (uintptr_t)&fd, .exit_signal = SIGCHLD};
    int expected = lowest_free();
    long child = start(&arguments);
    check("a child with a descriptor", child > 0 && fd == expected);
    report("closed by execve", fcntl(fd, F_GETFD));
    siginfo_t info;
    memset(&info, 0, sizeof info);
    report("wait for it", waitid(P_PIDFD, fd, &info, WEXITED));
    check("it is the child", info.si_pid == child);
    report("only the parent has it", info.si_status);
    close(fd);

    arguments.flags |= CLONE_PARENT_SETTID;
    arguments.parent_tid = (uintptr_t)&id;
    child = start(&arguments);
    check("with its number elsewhere", child > 0 && id == child && fd == expected);
    waitpid(child, NULL, 0);
    close(fd);
    arguments.parent_tid = arguments.pidfd;
    failed("both in one place", arguments);

    arguments.flags = CLONE_PIDFD;
    arguments.pidfd = 8;
    failed("nowhere to write it", arguments);
    arguments.pidfd = (uintptr_t)&fd;
    struct rlimit limit, less;
    getrlimit(RLIMIT_NOFILE, &limit);
    less = limit;
    less.rlim_cur = lowest_free();
    setrlimit(RLIMIT_NOFILE, &less);
    report("no number is left", start(&arguments));
    setrlimit(RLIMIT_NOFILE, &limit);
    check("there is no child", waitpid(-1, NULL, WNOHANG) == -1 && errno == ECHILD);

    fd = -1;
    child = syscall(SYS_clone, CLONE_PIDFD | SIGCHLD, NULL, &fd, NULL, 0);
    if (child == 0) {
        _exit(4);
    }
    check("the older call", child > 0 && fd == expected);
    ready("its end", fd, 5000);
    report("its status", waitid(P_PIDFD, fd, &info, WEXITED) == 0 ? info.si_status : -1);
    close(fd);
    report("the older call with two answers",
           syscall(SYS_clone, CLONE_PIDFD | CLONE_PARENT_SETTID | SIGCHLD, NULL, &fd, NULL, 0));
}

static void *goes_on(void *argument) {
    int *pipe = argument;
    char byte;
    read(pipe[0], &byte, 1);
    exit(3);
    return argument;
}

static void threads(void) {
    // The main thread ends first. The process is over with the last one.
    int pipes[2];
    pipe(pipes);
    pid_t child = fork();
    if (child == 0) {
        close(pipes[1]);
        pthread_t thread;
        pthread_create(&thread, NULL, goes_on, pipes);
        pthread_exit(NULL);
    }
    int fd = open_process(child, 0);
    ready("its main thread ends", fd, 50);
    report("it is there", send(fd, 0, NULL, 0));
    close(pipes[1]);
    ready("the last one ends", fd, 5000);
    siginfo_t info;
    report("its status", waitid(P_PIDFD, fd, &info, WEXITED) == 0 ? info.si_status : -1);
    close(fd);
    close(pipes[0]);
}

// Another program in the same process.
static void another_program(void) {
    const char *self = "/proc/self/exe";
    int pipes[2];
    pipe(pipes);
    pid_t child = fork();
    if (child == 0) {
        dup2(pipes[0], 0);
        close(pipes[0]);
        close(pipes[1]);
        execl(self, self, "wait", NULL);
        _exit(1);
    }
    int fd = open_process(child, 0);
    ready("through execve", fd, 50);
    write(pipes[1], "x", 1);
    ready("its end", fd, 5000);
    siginfo_t info;
    report("its status", waitid(P_PIDFD, fd, &info, WEXITED) == 0 ? info.si_status : -1);
    close(fd);
    close(pipes[0]);
    close(pipes[1]);
}

static void unwanted(void) {
    // Nobody waits for children when SIGCHLD is ignored.
    signal(SIGCHLD, SIG_IGN);
    int pipes[2];
    pipe(pipes);
    pid_t child = ends_with(pipes);
    int fd = open_process(child, 0);
    close(pipes[1]);
    struct pollfd entry = {.fd = fd};
    report("a child that nobody waits for", poll(&entry, 1, 5000));
    printf("gone at once: %#x\n", (unsigned)entry.revents);
    siginfo_t info;
    report("nothing to wait for", waitid(P_PIDFD, fd, &info, WEXITED));
    report("nobody is there", send(fd, 0, NULL, 0));
    close(fd);
    close(pipes[0]);
    signal(SIGCHLD, SIG_DFL);
}

static long long now_ms(void) {
    struct timespec time;
    clock_gettime(CLOCK_MONOTONIC, &time);
    return time.tv_sec * 1000LL + time.tv_nsec / 1000000;
}

// Children that end at the very moment that somebody starts to wait.
static atomic_int late, wrong, rounds;

static void *wait_for_many(void *argument) {
    long long end = now_ms() + 400;
    int epoll = epoll_create1(EPOLL_CLOEXEC);
    for (int round = 0; now_ms() < end; round++) {
        int fd = -1;
        struct arguments arguments = {
            .flags = CLONE_PIDFD, .pidfd = (uintptr_t)&fd, .exit_signal = SIGCHLD};
        long child = syscall(SYS_clone3, &arguments, sizeof arguments);
        if (child == 0) {
            for (volatile int i = 0; i < round % 8 * 2000; i++) {
            }
            _exit(round % 100);
        }
        if (round % 2 == 0) {
            struct pollfd entry = {.fd = fd, .events = POLLIN};
            late += poll(&entry, 1, 3000) != 1;
        } else {
            struct epoll_event event = {.events = EPOLLIN | EPOLLET};
            epoll_ctl(epoll, EPOLL_CTL_ADD, fd, &event);
            late += epoll_wait(epoll, &event, 1, 3000) != 1;
            // Not by closing it: a child of another thread may have a copy, and as long as that
            // one lives, the epoll would tell of this child in the next round.
            epoll_ctl(epoll, EPOLL_CTL_DEL, fd, NULL);
        }
        siginfo_t info;
        memset(&info, 0, sizeof info);
        // As it is ready, this must not find "nothing yet".
        int result = waitid(P_PIDFD, fd, &info, WEXITED | WNOHANG);
        wrong += result != 0 || info.si_pid != child || info.si_status != round % 100;
        close(fd);
        rounds++;
    }
    close(epoll);
    return argument;
}

static void many(void) {
    pthread_t all[4];
    for (int i = 0; i < 4; i++) {
        pthread_create(&all[i], NULL, wait_for_many, NULL);
    }
    for (int i = 0; i < 4; i++) {
        pthread_join(all[i], NULL);
    }
    check("many children", rounds >= 20);
    report("whose end was not noticed", late);
    report("who were not ready after all", wrong);
}

int main(int count, char **arguments) {
    if (count == 2 && strcmp(arguments[1], "wait") == 0) {
        char byte;
        read(0, &byte, 1);
        return 11;
    }
    alarm(25);
    opening();
    ending();
    waiting();
    signals();
    groups();
    directories();
    cloning();
    threads();
    another_program();
    unwanted();
    many();
    return 0;
}
