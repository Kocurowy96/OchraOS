// SPDX-License-Identifier: MIT OR Apache-2.0
//
// epoll(7), one step at a time: level and edge triggering, EPOLLONESHOT, changing and removing
// what is watched, descriptors that are closed (while a copy lives, and for good), epolls that
// watch epolls, how the ready ones take turns, signals and timeouts, and the errors. The races
// are in epoll_race.c, and what too many epolls do in epoll_nest.c.

#define _GNU_SOURCE
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

static int control(int epoll, int operation, int fd, uint32_t events) {
    struct epoll_event event = {.events = events, .data.u64 = 0x1000000000000 + fd};
    return epoll_ctl(epoll, operation, fd, &event);
}

static int add(int epoll, int fd, uint32_t events) {
    return control(epoll, EPOLL_CTL_ADD, fd, events);
}

static int change(int epoll, int fd, uint32_t events) {
    return control(epoll, EPOLL_CTL_MOD, fd, events);
}

// Waits up to `timeout` ms and prints the events of the first descriptor that is ready.
static void show(const char *what, int epoll, int timeout) {
    struct epoll_event event = {0};
    int count = epoll_wait(epoll, &event, 1, timeout);
    if (count == 1) {
        printf("%s: %#x\n", what, (unsigned)event.events);
        fflush(stdout);
    } else {
        report(what, count);
    }
}

static void put(int fd) {
    write(fd, "x", 1);
}

static void take(int fd) {
    char byte;
    read(fd, &byte, 1);
}

static void level(void) {
    int epoll = epoll_create1(0), ends[2];
    pipe(ends);
    report("add", add(epoll, ends[0], EPOLLIN));
    show("nothing yet", epoll, 0);
    show("nothing in 20 ms", epoll, 20);
    put(ends[1]);
    show("data", epoll, 0);
    show("still data", epoll, 0);
    take(ends[0]);
    show("read", epoll, 0);
    struct epoll_event event;
    put(ends[1]);
    epoll_wait(epoll, &event, 1, 0);
    check("the program's own data", event.data.u64 == 0x1000000000000 + (uint64_t)ends[0]);
    close(ends[1]);
    show("data, and no writer", epoll, 0);
    take(ends[0]);
    show("no writer", epoll, 0);
    change(epoll, ends[0], 0);
    show("a hangup without asking", epoll, 0);
    close(ends[0]);
    close(epoll);

    epoll = epoll_create1(0);
    pipe(ends);
    add(epoll, ends[1], EPOLLOUT);
    show("room", epoll, 0);
    fcntl(ends[1], F_SETFL, O_NONBLOCK);
    char page[4096] = {0};
    while (write(ends[1], page, sizeof page) > 0) {
    }
    show("full", epoll, 0);
    read(ends[0], page, sizeof page);
    show("room again", epoll, 0);
    close(ends[0]);
    show("no reader", epoll, 0);
    close(ends[1]);
    close(epoll);
}

static void edge(void) {
    int epoll = epoll_create1(0), ends[2];
    pipe(ends);
    add(epoll, ends[0], EPOLLIN | EPOLLET);
    put(ends[1]);
    show("an edge", epoll, 0);
    show("no other", epoll, 0);
    put(ends[1]);
    show("another write", epoll, 0);
    take(ends[0]);
    show("a read is none", epoll, 0);
    change(epoll, ends[0], EPOLLIN | EPOLLET);
    show("a change asks again", epoll, 0);
    show("once", epoll, 0);
    take(ends[0]);
    put(ends[1]);
    take(ends[0]);
    show("gone before anyone looked", epoll, 0);
    close(ends[1]);
    show("the hangup", epoll, 0);
    show("once", epoll, 0);
    close(ends[0]);

    // One that is ready when it is added.
    pipe(ends);
    put(ends[1]);
    add(epoll, ends[0], EPOLLIN | EPOLLET);
    show("ready before", epoll, 0);
    show("once", epoll, 0);
    close(ends[0]);
    close(ends[1]);

    // Room to write comes only after there was none.
    pipe(ends);
    add(epoll, ends[1], EPOLLOUT | EPOLLET);
    show("room", epoll, 0);
    char page[4096] = {0};
    write(ends[1], page, 100);
    read(ends[0], page, 50);
    show("a read of a pipe that was not full", epoll, 0);
    fcntl(ends[1], F_SETFL, O_NONBLOCK);
    while (write(ends[1], page, sizeof page) > 0) {
    }
    show("full", epoll, 0);
    char all[65536];
    read(ends[0], all, sizeof all);
    show("room again", epoll, 0);
    close(ends[0]);
    close(ends[1]);

    // Only what was asked for counts.
    int counter = eventfd(0, EFD_NONBLOCK);
    uint64_t value = 1;
    add(epoll, counter, EPOLLOUT | EPOLLET);
    show("an eventfd has room", epoll, 0);
    write(counter, &value, 8);
    show("a write is no news for a writer", epoll, 0);
    read(counter, &value, 8);
    show("a read is", epoll, 0);
    change(epoll, counter, EPOLLIN | EPOLLOUT | EPOLLET);
    show("both", epoll, 0);
    value = 1;
    write(counter, &value, 8);
    show("a write", epoll, 0);
    write(counter, &value, 8);
    show("a write again", epoll, 0);
    show("no more", epoll, 0);
    close(counter);
    close(epoll);
}

static void one_shot(void) {
    int epoll = epoll_create1(0), ends[2];
    pipe(ends);
    add(epoll, ends[0], EPOLLIN | EPOLLONESHOT);
    put(ends[1]);
    show("one shot", epoll, 0);
    show("spent", epoll, 0);
    put(ends[1]);
    show("not even for more", epoll, 0);
    report("add again", add(epoll, ends[0], EPOLLIN));
    change(epoll, ends[0], EPOLLIN | EPOLLONESHOT);
    show("armed again", epoll, 0);
    close(ends[1]);
    show("spent, for a hangup too", epoll, 0);
    change(epoll, ends[0], EPOLLONESHOT);
    show("armed again, for nothing", epoll, 0);
    show("spent", epoll, 0);
    close(ends[0]);
    close(epoll);
}

static void changes(void) {
    int epoll = epoll_create1(0), ends[2];
    pipe(ends);
    add(epoll, ends[0], EPOLLOUT);
    put(ends[1]);
    show("not what was asked for", epoll, 0);
    change(epoll, ends[0], EPOLLIN);
    show("now it is", epoll, 0);
    change(epoll, ends[0], EPOLLPRI);
    show("and now not", epoll, 0);
    change(epoll, ends[0], EPOLLIN);
    report("remove", epoll_ctl(epoll, EPOLL_CTL_DEL, ends[0], NULL));
    show("removed", epoll, 0);
    report("remove again", epoll_ctl(epoll, EPOLL_CTL_DEL, ends[0], NULL));
    report("change what is not there", change(epoll, ends[0], EPOLLIN));
    report("add it again", add(epoll, ends[0], EPOLLIN));
    show("there again", epoll, 0);
    close(ends[0]);
    close(ends[1]);
    close(epoll);
}

static void closed(void) {
    int epoll = epoll_create1(0), ends[2];
    pipe(ends);
    add(epoll, ends[0], EPOLLIN);
    put(ends[1]);
    int copy = dup(ends[0]);
    close(ends[0]);
    show("closed, but a copy is open", epoll, 0);
    report("the number is of no use", epoll_ctl(epoll, EPOLL_CTL_DEL, ends[0], NULL));
    report("nor is the copy's", epoll_ctl(epoll, EPOLL_CTL_DEL, copy, NULL));
    int other = eventfd(0, 0);
    check("another file with the number", other == ends[0]);
    report("add that", add(epoll, other, EPOLLOUT));
    struct epoll_event both[3];
    printf("both are watched: %d\n", epoll_wait(epoll, both, 3, 0));
    close(copy);
    printf("the copy is closed: %d\n", epoll_wait(epoll, both, 3, 0));
    close(other);
    printf("all are closed: %d\n", epoll_wait(epoll, both, 3, 0));
    fflush(stdout);

    // The same with a copy in a child.
    pipe(ends);
    add(epoll, ends[0], EPOLLIN);
    int go[2];
    pipe(go);
    pid_t child = fork();
    if (child == 0) {
        close(go[1]);
        take(go[0]);
        _exit(0);
    }
    close(go[0]);
    close(ends[0]);
    put(ends[1]);
    show("the child's copy is open", epoll, 0);
    close(go[1]);
    waitpid(child, NULL, 0);
    show("the child is gone", epoll, 0);

    // One file under two numbers, for different things.
    pipe(ends);
    copy = dup(ends[1]);
    report("a file", add(epoll, ends[1], EPOLLOUT));
    report("and its copy", add(epoll, copy, EPOLLOUT | EPOLLET));
    printf("ready: %d, ", epoll_wait(epoll, both, 3, 0));
    printf("then %d, ", epoll_wait(epoll, both, 3, 0));
    epoll_ctl(epoll, EPOLL_CTL_DEL, ends[1], NULL);
    change(epoll, copy, EPOLLOUT);
    printf("and one alone %d\n", epoll_wait(epoll, both, 3, 0));
    fflush(stdout);

    // The epoll goes first.
    close(epoll);
    report("the pipe still works", write(ends[1], "x", 1));
    report("a closed epoll", add(epoll, ends[1], EPOLLOUT));
}

static void nested(void) {
    int inner = epoll_create1(0), outer = epoll_create1(0), ends[2];
    pipe(ends);
    report("an epoll in an epoll", add(outer, inner, EPOLLIN));
    add(inner, ends[0], EPOLLIN);
    show("nothing", outer, 0);
    put(ends[1]);
    show("the outer", outer, 0);
    show("and again", outer, 0);
    show("the inner", inner, 0);
    show("which is still ready", outer, 0);
    struct pollfd entry = {.fd = outer, .events = POLLIN | POLLOUT};
    printf("poll says %d, ", poll(&entry, 1, 0));
    printf("%#x\n", (unsigned)entry.revents);
    fflush(stdout);
    take(ends[0]);
    show("read: the outer", outer, 0);
    show("the inner", inner, 0);
    printf("poll says %d\n", poll(&entry, 1, 0));
    fflush(stdout);
    report("a circle", add(inner, outer, EPOLLIN));
    report("itself", add(outer, outer, EPOLLIN));

    // Edges come through.
    change(outer, inner, EPOLLIN | EPOLLET);
    put(ends[1]);
    show("an edge", outer, 0);
    show("no other", outer, 0);
    take(ends[0]);
    epoll_wait(inner, (struct epoll_event[1]){0}, 1, 0);
    put(ends[1]);
    show("another", outer, 0);
    // An edge below is one above, even if nobody has looked at the last one below.
    change(inner, ends[0], EPOLLIN | EPOLLET);
    epoll_wait(outer, (struct epoll_event[1]){0}, 1, 0);
    put(ends[1]);
    show("an edge below", outer, 0);
    put(ends[1]);
    show("and the next", outer, 0);
    int more[2];
    pipe(more);
    put(more[1]);
    int empty = epoll_create1(0);
    add(outer, empty, EPOLLIN | EPOLLET);
    show("an empty one", outer, 0);
    add(empty, more[0], EPOLLIN);
    show("no longer empty", outer, 0);
    close(more[0]);
    show("empty again", empty, 0);
    close(inner);
    close(empty);
    show("all closed", outer, 0);
    close(outer);
    close(ends[0]);
    close(ends[1]);
    close(more[1]);
}

static void turns(void) {
    int epoll = epoll_create1(0), ends[5][2];
    for (int i = 0; i < 5; i++) {
        pipe(ends[i]);
        add(epoll, ends[i][0], EPOLLIN);
        put(ends[i][1]);
    }
    printf("in turns:");
    for (int i = 0; i < 7; i++) {
        struct epoll_event event;
        epoll_wait(epoll, &event, 1, 0);
        for (int j = 0; j < 5; j++) {
            if (event.data.u64 == 0x1000000000000 + (uint64_t)ends[j][0]) {
                printf(" %d", j);
            }
        }
    }
    struct epoll_event all[8];
    printf(", at once: %d", epoll_wait(epoll, all, 8, 0));
    printf(", at most 3: %d\n", epoll_wait(epoll, all, 3, 0));
    fflush(stdout);
    close(epoll);

    // An event that cannot be written to the program is not lost.
    epoll = epoll_create1(0);
    add(epoll, ends[0][0], EPOLLIN | EPOLLET);
    add(epoll, ends[1][0], EPOLLIN | EPOLLET);
    char *pages = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    munmap(pages + 4096, 4096);
    struct epoll_event *last = (struct epoll_event *)(pages + 4096 - sizeof *last);
    report("room for one of two", epoll_wait(epoll, last, 2, 0));
    report("for none", epoll_wait(epoll, last + 1, 2, 0));
    show("the other", epoll, 0);
    show("no more", epoll, 0);
    close(epoll);
    for (int i = 0; i < 5; i++) {
        close(ends[i][0]);
        close(ends[i][1]);
    }
}

static volatile int handled;

static void on_signal(int signal) {
    (void)signal;
    handled++;
}

static void alarm_ms(int first, int interval) {
    struct itimerval timer = {{0, interval * 1000}, {0, first * 1000}};
    setitimer(ITIMER_REAL, &timer, NULL);
}

static void signals(void) {
    // Never started again after a handler, whatever the flags say.
    struct sigaction action = {.sa_handler = on_signal, .sa_flags = SA_RESTART};
    sigaction(SIGALRM, &action, NULL);
    int epoll = epoll_create1(0), ends[2];
    pipe(ends);
    add(epoll, ends[0], EPOLLIN);
    alarm_ms(20, 20);
    show("a signal", epoll, -1);
    alarm_ms(0, 0);

    // Unblocked only for the wait.
    sigset_t blocked, none;
    sigemptyset(&none);
    sigemptyset(&blocked);
    sigaddset(&blocked, SIGALRM);
    sigprocmask(SIG_BLOCK, &blocked, NULL);
    handled = 0;
    raise(SIGALRM);
    show("blocked", epoll, 10);
    printf("handled %d\n", handled);
    struct epoll_event event;
    report("unblocked for the wait", epoll_pwait(epoll, &event, 1, -1, &none));
    printf("handled %d\n", handled);
    sigset_t now;
    sigprocmask(SIG_SETMASK, NULL, &now);
    check("blocked again", sigismember(&now, SIGALRM));
    // Events come before signals.
    raise(SIGALRM);
    put(ends[1]);
    report("an event and a signal", epoll_pwait(epoll, &event, 1, -1, &none));
    printf("handled %d\n", handled);
    report("a wrong size of the mask", syscall(SYS_epoll_pwait, epoll, &event, 1, 0, &none, 4));
    report("no mask, any size", syscall(SYS_epoll_pwait, epoll, &event, 1, 0, NULL, 4));
    take(ends[0]);
    struct timespec time = {0, 20000000};
    report("pwait2, 20 ms", syscall(SYS_epoll_pwait2, epoll, &event, 1, &time, NULL, 8));
    check("the time is left alone", time.tv_nsec == 20000000);
    time.tv_nsec = 1000000000;
    report("pwait2, too many ns", syscall(SYS_epoll_pwait2, epoll, &event, 1, &time, NULL, 8));
    put(ends[1]);
    report("pwait2, for ever", syscall(SYS_epoll_pwait2, epoll, &event, 1, NULL, NULL, 8));
    close(epoll);
    close(ends[0]);
    close(ends[1]);
}

static int shared;

static void *wait_for_one(void *argument) {
    (void)argument;
    struct epoll_event event;
    return (void *)(long)epoll_wait(shared, &event, 1, 10000);
}

// Threads that wait in one epoll: an edge is for one of them, a level for all.
static void threads(void) {
    int ends[2];
    pipe(ends);
    shared = epoll_create1(0);
    add(shared, ends[0], EPOLLIN);
    pthread_t waiting[3];
    long woken = 0;
    for (int i = 0; i < 3; i++) {
        pthread_create(&waiting[i], NULL, wait_for_one, NULL);
    }
    put(ends[1]);
    for (int i = 0; i < 3; i++) {
        void *result;
        pthread_join(waiting[i], &result);
        woken += (long)result;
    }
    printf("a level wakes %ld of 3\n", woken);
    change(shared, ends[0], EPOLLIN | EPOLLET);
    show("an edge", shared, 0);
    pthread_create(&waiting[0], NULL, wait_for_one, NULL);
    pthread_create(&waiting[1], NULL, wait_for_one, NULL);
    void *results[2];
    put(ends[1]);
    // One of them has it; the other needs another.
    while (pthread_tryjoin_np(waiting[0], &results[0]) != 0 &&
           pthread_tryjoin_np(waiting[1], &results[1]) != 0) {
        sched_yield();
    }
    put(ends[1]);
    printf("edges wake them all\n");
    fflush(stdout);
    close(ends[1]);
}

static void errors(void) {
    struct epoll_event event = {.events = EPOLLIN};
    int epoll = epoll_create1(EPOLL_CLOEXEC), other = epoll_create1(0), ends[2];
    pipe(ends);
    struct stat status;
    fstat(epoll, &status);
    printf("mode %o, flags %#o, close on exec %d\n", (unsigned)status.st_mode,
           (unsigned)fcntl(epoll, F_GETFL), fcntl(epoll, F_GETFD));
    char path[32], name[64] = {0};
    snprintf(path, sizeof path, "/proc/self/fd/%d", epoll);
    readlink(path, name, sizeof name - 1);
    printf("it is %s\n", name);
    report("read", read(epoll, name, 8));
    report("write", write(epoll, name, 8));
    report("lseek", lseek(epoll, 1, SEEK_SET));
    report("create with unknown flags", epoll_create1(1));
    report("create for none", syscall(SYS_epoll_create, 0));
    report("an epoll that is not open", epoll_ctl(999, EPOLL_CTL_ADD, ends[0], &event));
    report("a file that is not open", epoll_ctl(epoll, EPOLL_CTL_ADD, 999, &event));
    report("no event", epoll_ctl(epoll, EPOLL_CTL_ADD, ends[0], NULL));
    report("not an epoll", epoll_ctl(ends[0], EPOLL_CTL_ADD, ends[1], &event));
    report("no such operation", epoll_ctl(epoll, 7, ends[0], &event));
    report("add", epoll_ctl(epoll, EPOLL_CTL_ADD, ends[0], &event));
    report("add again", epoll_ctl(epoll, EPOLL_CTL_ADD, ends[0], &event));
    const char *files[] = {"/dev/null", "/dev/zero", "/dev/urandom", "/dev/random", "/", "/proc/self/maps"};
    for (int i = 0; i < 6; i++) {
        int fd = open(files[i], O_RDONLY);
        report(files[i], epoll_ctl(epoll, EPOLL_CTL_ADD, fd, &event));
        close(fd);
    }
    report("room for no event", epoll_wait(epoll, &event, 0, 0));
    report("for less than none", epoll_wait(epoll, &event, -1, 0));
    report("for too many", epoll_wait(epoll, &event, 0x7fffffff, 0));
    report("a kernel address", epoll_wait(epoll, (void *)-4096L, 1, 0));
    report("wait for a pipe", epoll_wait(ends[0], &event, 1, 0));
    report("wait for nothing open", epoll_wait(999, &event, 1, 0));
    report("exclusive", add(other, ends[0], EPOLLIN | EPOLLEXCLUSIVE));
    report("then changed", change(other, ends[0], EPOLLIN));
    report("changed to exclusive", change(epoll, ends[0], EPOLLIN | EPOLLEXCLUSIVE));
    report("exclusive, one shot", add(other, ends[1], EPOLLOUT | EPOLLEXCLUSIVE | EPOLLONESHOT));
    report("exclusive, an epoll", add(other, epoll, EPOLLIN | EPOLLEXCLUSIVE));
    put(ends[1]);
    show("the exclusive one is woken", other, 0);
}

int main(void) {
    level();
    edge();
    one_shot();
    changes();
    closed();
    nested();
    turns();
    signals();
    threads();
    errors();
    return 0;
}
