// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Epolls that watch epolls, as many as the kernel lets a program have. One event at the bottom
// goes up every way there is, so Linux limits the ways by their length: 500 of two epolls, 100 of
// three, 50 of four, 10 of five (EINVAL), and no longer ones (ELOOP). Without that a program could
// make one key press cost seconds. The file at the bottom is a terminal here, and somebody types
// on it all the time: it must answer.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

// Generous: the computer may be busy with other things.
#define PATIENCE_MS 1000

static int master, slave;
static atomic_int stop;
static atomic_llong slowest;

static long long now_us(void) {
    struct timespec time;
    clock_gettime(CLOCK_MONOTONIC, &time);
    return time.tv_sec * 1000000LL + time.tv_nsec / 1000;
}

// Types a key and waits until the program behind the terminal has it; again and again.
static void *type(void *argument) {
    long *keys = argument;
    while (!atomic_load(&stop)) {
        long long start = now_us();
        char key = 'k';
        write(master, &key, 1);
        read(slave, &key, 1);
        long long took = now_us() - start;
        if (took > atomic_load(&slowest)) {
            atomic_store(&slowest, took);
        }
        ++*keys;
        // The other thread is to get on, on one CPU too. No pause: the shortest one is a timer
        // tick, and so few keys would go by unnoticed.
        sched_yield();
    }
    return NULL;
}

static int watch(int epoll, int fd) {
    struct epoll_event event = {.events = EPOLLIN};
    return epoll_ctl(epoll, EPOLL_CTL_ADD, fd, &event);
}

static void close_from(int first) {
    syscall(SYS_close_range, first, ~0U, 0);
}

// A chain of `length` - 1 epolls on the terminal, and on its top as many as there can be.
static void widest(int length) {
    int first = dup(0), top = slave, count = 0;
    for (int i = 1; i < length; i++) {
        int epoll = epoll_create1(0);
        if (watch(epoll, top) != 0) {
            printf("a chain of %d: errno %d\n", i, errno);
            fflush(stdout);
            close_from(first);
            return;
        }
        top = epoll;
    }
    for (;;) {
        int epoll = epoll_create1(0);
        if (epoll < 0 || watch(epoll, top) != 0) {
            break;
        }
        count++;
    }
    printf("ways of %d: %d, then errno %d\n", length, count, errno);
    fflush(stdout);
    close_from(first);
}

// The epolls are there first, and the file at the bottom comes last.
static void file_last(int others) {
    int first = dup(0), bottom = epoll_create1(0);
    for (int i = 0; i < others; i++) {
        watch(epoll_create1(0), bottom);
    }
    printf("under %d: ", others);
    report("the terminal", watch(bottom, slave));
    close_from(first);
}

// Ways that split and join: 9 epolls, each watched by 9, each watched by 9.
static void many_ways(void) {
    int first = dup(0), row[9], next[9], refused = 0;
    for (int i = 0; i < 9; i++) {
        row[i] = epoll_create1(0);
        refused += watch(row[i], slave) != 0;
    }
    for (int length = 2; length <= 4; length++) {
        for (int i = 0; i < 9; i++) {
            next[i] = epoll_create1(0);
            for (int j = 0; j < 9; j++) {
                refused += watch(next[i], row[j]) != 0;
            }
        }
        for (int i = 0; i < 9; i++) {
            row[i] = next[i];
        }
        printf("rows of 9, %d high: %d refused\n", length, refused);
        fflush(stdout);
    }
    close_from(first);
}

int main(void) {
    master = posix_openpt(O_RDWR | O_NOCTTY);
    unlockpt(master);
    slave = open(ptsname(master), O_RDWR | O_NOCTTY);
    struct termios settings;
    tcgetattr(slave, &settings);
    cfmakeraw(&settings);
    tcsetattr(slave, TCSANOW, &settings);
    long keys = 0;
    pthread_t typing;
    pthread_create(&typing, NULL, type, &keys);
    for (int length = 2; length <= 6; length++) {
        widest(length);
    }
    file_last(500);
    file_last(501);
    many_ways();
    atomic_store(&stop, 1);
    pthread_join(typing, NULL);
    check("keys were typed all the time", keys > 10);
    check("the terminal answered", atomic_load(&slowest) < PATIENCE_MS * 1000);
    if (getenv("SHOW") != NULL) {
        printf("%ld keys, the slowest took %lld us\n", keys, atomic_load(&slowest));
    }
    return 0;
}
