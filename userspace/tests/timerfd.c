// SPDX-License-Identifier: MIT OR Apache-2.0
//
// timerfd(2): a timer behind a descriptor. Once and again and again, at a time or after a while,
// how often it was due, what is left, changing it and turning it off, an epoll that hears of it
// only once until it is read, and the errors.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <sys/epoll.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

#define MS 1000000L

static void pause_ms(long ms) {
    struct timespec time = {ms / 1000, ms % 1000 * MS};
    nanosleep(&time, NULL);
}

// After `first` ms, then every `interval` ms.
static int set(int fd, long first, long interval) {
    struct itimerspec value = {{0, interval * MS}, {0, first * MS}};
    return timerfd_settime(fd, 0, &value, NULL);
}

// How often it was due; -1 for an error.
static long long due(int fd) {
    uint64_t count = 0;
    return read(fd, &count, sizeof count) == 8 ? (long long)count : -1;
}

static int readable(int fd, int timeout) {
    struct pollfd entry = {.fd = fd, .events = POLLIN | POLLOUT};
    poll(&entry, 1, timeout);
    return entry.revents;
}

static long long now(clockid_t clock) {
    struct timespec time;
    clock_gettime(clock, &time);
    return time.tv_sec * 1000LL + time.tv_nsec / MS;
}

static void once(void) {
    int fd = timerfd_create(CLOCK_MONOTONIC, 0);
    printf("off: %#x\n", (unsigned)readable(fd, 0));
    long long start = now(CLOCK_MONOTONIC);
    set(fd, 30, 0);
    printf("not yet: %#x\n", (unsigned)readable(fd, 0));
    printf("due: %lld\n", due(fd));
    check("not before its time", now(CLOCK_MONOTONIC) - start >= 29);
    struct itimerspec left = {{1, 1}, {1, 1}};
    timerfd_gettime(fd, &left);
    printf("off again: %ld %ld\n", (long)left.it_value.tv_nsec, (long)left.it_interval.tv_nsec);
    fcntl(fd, F_SETFL, O_NONBLOCK);
    report("read it again", due(fd));

    set(fd, 500, 0);
    timerfd_gettime(fd, &left);
    long ms = left.it_value.tv_nsec / MS;
    check("the time left", left.it_value.tv_sec == 0 && ms > 300 && ms <= 500);
    struct itimerspec new = {{0, 0}, {20, 0}}, old;
    timerfd_settime(fd, 0, &new, &old);
    ms = old.it_value.tv_nsec / MS;
    check("the old setting", old.it_value.tv_sec == 0 && ms > 300 && ms <= 500);
    set(fd, 0, 0);
    timerfd_gettime(fd, &left);
    printf("turned off: %ld %ld\n", (long)left.it_value.tv_sec, (long)left.it_value.tv_nsec);

    // What nobody read is forgotten with a new setting.
    set(fd, 1, 0);
    printf("due: %#x\n", (unsigned)readable(fd, 1000));
    set(fd, 0, 0);
    printf("turned off, unread: %#x\n", (unsigned)readable(fd, 0));
    report("read", due(fd));
    close(fd);
}

static void again_and_again(void) {
    int fd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    long long start = now(CLOCK_MONOTONIC);
    set(fd, 20, 20);
    pause_ms(90);
    long long count = due(fd);
    long long passed = now(CLOCK_MONOTONIC) - start;
    check("due as often as it should", count >= 4 && count <= passed / 20);
    check("due again", readable(fd, 1000) == POLLIN);
    struct itimerspec left;
    pause_ms(45);
    timerfd_gettime(fd, &left);
    check("the time to the next one", left.it_value.tv_nsec > 0 && left.it_value.tv_nsec <= 20 * MS &&
                                          left.it_interval.tv_nsec == 20 * MS);
    check("asking does not forget any", due(fd) >= 3);

    // Once for an epoll that wants changes only, until the program reads.
    int epoll = epoll_create1(0);
    struct epoll_event event = {.events = EPOLLIN | EPOLLET};
    epoll_ctl(epoll, EPOLL_CTL_ADD, fd, &event);
    printf("it is due: %d\n", epoll_wait(epoll, &event, 1, 1000));
    printf("and again, unread: %d\n", epoll_wait(epoll, &event, 1, 70));
    int heard = 0;
    for (int i = 0; i < 3; i++) {
        due(fd);
        heard += epoll_wait(epoll, &event, 1, 1000);
    }
    printf("after each read: %d\n", heard);
    close(epoll);
    close(fd);
}

static void at_a_time(void) {
    const clockid_t clocks[] = {CLOCK_MONOTONIC, CLOCK_REALTIME, CLOCK_BOOTTIME};
    for (int i = 0; i < 3; i++) {
        int fd = timerfd_create(clocks[i], 0);
        struct timespec time;
        clock_gettime(clocks[i], &time);
        time.tv_nsec += 30 * MS;
        time.tv_sec += time.tv_nsec / 1000000000;
        time.tv_nsec %= 1000000000;
        struct itimerspec value = {{0, 0}, time};
        timerfd_settime(fd, TFD_TIMER_ABSTIME, &value, NULL);
        due(fd);
        struct timespec after;
        clock_gettime(clocks[i], &after);
        printf("clock %d, at a time: %s\n", (int)clocks[i],
               after.tv_sec > time.tv_sec ||
                       (after.tv_sec == time.tv_sec && after.tv_nsec >= time.tv_nsec)
                   ? "not before it"
                   : "too early");
        fflush(stdout);
        // Long ago: at once, with every time since.
        struct itimerspec past = {{1, 0}, {1, 0}};
        timerfd_settime(fd, TFD_TIMER_ABSTIME, &past, NULL);
        long long count = due(fd);
        clock_gettime(clocks[i], &after);
        check("every second since the first", count >= after.tv_sec - 1 && count <= after.tv_sec);
        close(fd);
    }
}

static void errors(void) {
    int fd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC | TFD_NONBLOCK);
    struct stat status;
    fstat(fd, &status);
    printf("mode %o, flags %#o, close on exec %d\n", (unsigned)status.st_mode,
           (unsigned)fcntl(fd, F_GETFL), fcntl(fd, F_GETFD));
    char path[32], name[64] = {0};
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    readlink(path, name, sizeof name - 1);
    printf("it is %s\n", name);
    char bytes[8] = {0};
    report("write", write(fd, bytes, 8));
    report("read 4 bytes", read(fd, bytes, 4));
    report("lseek", lseek(fd, 1, SEEK_SET));
    struct itimerspec value = {{0, 0}, {0, 1000000000}};
    report("nanoseconds out of range", timerfd_settime(fd, 0, &value, NULL));
    value.it_value.tv_nsec = 0;
    value.it_value.tv_sec = -1;
    report("a negative time", timerfd_settime(fd, 0, &value, NULL));
    value.it_value.tv_sec = 0;
    report("unknown flags", timerfd_settime(fd, 4, &value, NULL));
    report("cancel when the clock is set", timerfd_settime(fd, 3, &value, NULL));
    report("no new value", syscall(SYS_timerfd_settime, fd, 0, NULL, NULL));
    report("no place for the old value", syscall(SYS_timerfd_settime, fd, 0, &value, (void *)8));
    report("no place for the time left", syscall(SYS_timerfd_gettime, fd, (void *)8));
    int ends[2];
    pipe(ends);
    report("set a pipe", timerfd_settime(ends[0], 0, &value, NULL));
    report("ask a pipe", timerfd_gettime(ends[0], &value));
    report("not open", timerfd_settime(999, 0, &value, NULL));
    report("unknown flags for a new one", timerfd_create(CLOCK_MONOTONIC, 1));
    report("a clock of the process", timerfd_create(CLOCK_PROCESS_CPUTIME_ID, 0));
    report("a coarse clock", timerfd_create(CLOCK_MONOTONIC_COARSE, 0));
    report("no clock", timerfd_create(77, 0));
}

int main(void) {
    once();
    again_and_again();
    at_a_time();
    errors();
    return 0;
}
