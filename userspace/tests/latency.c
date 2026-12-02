// SPDX-License-Identifier: MIT OR Apache-2.0
//
// How fast the CPU goes from one process to another: sched_yield(2) alone and between two
// processes, a byte sent back and forth through two pipes (read(2) blocks, write(2) wakes),
// the same with poll(2) before every read, and wait4(2) woken by a child's exit.
//
// Times differ from machine to machine, so stdout only says whether each one stayed within
// a limit; the measured times go to stderr. Every round is timed, and the median counts: a
// host that takes the CPU away from the virtual machine now and then makes a few rounds
// slow, a kernel that waits for something makes every round slow. The limit, 2 ms per round,
// is far above a real switch (microseconds with KVM, under a millisecond with plain
// emulation) and far below a wait for the next timer tick (10 ms): a kernel that left a
// ready or woken task waiting for a tick needed 7 to 15 ms per round.

#define _GNU_SOURCE
#include <poll.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

#define ROUNDS 1000
#define EXIT_ROUNDS 100
#define LIMIT_US 2000

static long long now_ns(void) {
    struct timespec time;
    clock_gettime(CLOCK_MONOTONIC, &time);
    return time.tv_sec * 1000000000LL + time.tv_nsec;
}

// The time of every round, in nanoseconds.
static long long rounds_ns[ROUNDS];

static int by_value(const void *a, const void *b) {
    long long x = *(const long long *)a;
    long long y = *(const long long *)b;
    return (x > y) - (x < y);
}

// Prints the median time of `rounds` rounds to stderr, and whether it stayed within the
// limit to stdout.
static void judge(const char *what, int rounds) {
    qsort(rounds_ns, rounds, sizeof rounds_ns[0], by_value);
    long long median_ns = rounds_ns[rounds / 2];
    fprintf(stderr, "latency: %s: %lld.%03lld us per round (median; slowest %lld us)\n",
            what, median_ns / 1000, median_ns % 1000, rounds_ns[rounds - 1] / 1000);
    char line[128];
    snprintf(line, sizeof line, "%s within %d us", what, LIMIT_US);
    check(line, median_ns <= LIMIT_US * 1000LL);
}

static void yield_alone(void) {
    for (int round = 0; round < ROUNDS; round++) {
        long long started = now_ns();
        sched_yield();
        rounds_ns[round] = now_ns() - started;
    }
    judge("sched_yield alone", ROUNDS);
}

// Two processes yield to each other: on one CPU every yield is a switch.
static void yield_pair(void) {
    pid_t child = fork();
    for (int round = 0; round < ROUNDS; round++) {
        long long started = now_ns();
        sched_yield();
        rounds_ns[round] = now_ns() - started;
    }
    if (child == 0) {
        _exit(0);
    }
    waitpid(child, NULL, 0);
    judge("sched_yield in two processes", ROUNDS);
}

// One round: the parent writes a byte into `there`, the child reads it and answers through
// `back`. With `use_poll`, both wait in poll(2) before every read.
static void ping_pong(const char *what, int use_poll) {
    int there[2];
    int back[2];
    pipe(there);
    pipe(back);
    char byte = 'x';
    pid_t child = fork();
    if (child == 0) {
        for (int round = 0; round < ROUNDS; round++) {
            if (use_poll) {
                struct pollfd ready = {.fd = there[0], .events = POLLIN};
                poll(&ready, 1, -1);
            }
            read(there[0], &byte, 1);
            write(back[1], &byte, 1);
        }
        _exit(0);
    }
    for (int round = 0; round < ROUNDS; round++) {
        long long started = now_ns();
        write(there[1], &byte, 1);
        if (use_poll) {
            struct pollfd ready = {.fd = back[0], .events = POLLIN};
            poll(&ready, 1, -1);
        }
        read(back[0], &byte, 1);
        rounds_ns[round] = now_ns() - started;
    }
    judge(what, ROUNDS);
    waitpid(child, NULL, 0);
    close(there[0]);
    close(there[1]);
    close(back[0]);
    close(back[1]);
}

// The child already runs and waits for a byte; the time is from the byte to wait4 returning
// with the child's exit, so it does not include fork.
static void exit_wakes_wait(void) {
    for (int round = 0; round < EXIT_ROUNDS; round++) {
        int go[2];
        pipe(go);
        pid_t child = fork();
        if (child == 0) {
            char byte;
            read(go[0], &byte, 1);
            _exit(0);
        }
        // Let the child reach its read first.
        usleep(1000);
        long long started = now_ns();
        write(go[1], "g", 1);
        waitpid(child, NULL, 0);
        rounds_ns[round] = now_ns() - started;
        close(go[0]);
        close(go[1]);
    }
    judge("exit wakes wait4", EXIT_ROUNDS);
}

int main(void) {
    yield_alone();
    yield_pair();
    ping_pong("pipe ping-pong", 0);
    ping_pong("poll ping-pong", 1);
    exit_wakes_wait();
    return 0;
}
