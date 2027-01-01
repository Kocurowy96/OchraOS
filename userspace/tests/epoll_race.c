// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Lost wake-ups in epoll(7): an event that comes at the very moment when a descriptor is added,
// changed, removed or closed, or when someone looks for events. Two threads do one thing each at
// the same time, over and over, one of them a little later than the other, by a bit more or less
// in every round. After that the event must be there. Every wait has a limit: an event that got
// lost shows as a failure, not as a program that hangs.
//
// Every race has the same time, not a number of rounds, so that the program takes as long
// everywhere.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

// How long each race goes on, and how long an event may take. (A computer that is very busy may
// leave a thread waiting for its turn for long.)
#define RACE_MS 60
#define PATIENCE_MS 3000

static long long now_ms(void) {
    struct timespec time;
    clock_gettime(CLOCK_MONOTONIC, &time);
    return time.tv_sec * 1000LL + time.tv_nsec / 1000000;
}

static void later(int steps) {
    for (volatile int i = 0; i < steps * 20; i++) {
    }
}

// The other thread: runs `theirs` once in every round.
static void (*_Atomic theirs)(void);
static atomic_int round_now, round_done, their_delay;

static void wait_for(atomic_int *value, int wanted) {
    for (int i = 0; atomic_load(value) != wanted; i++) {
        // On one CPU the other thread needs this one's.
        if (i > 1000) {
            sched_yield();
        }
    }
}

static void *other_thread(void *argument) {
    (void)argument;
    for (int round = 1;; round++) {
        wait_for(&round_now, round);
        void (*action)(void) = atomic_load(&theirs);
        if (action == NULL) {
            return NULL;
        }
        later(atomic_load(&their_delay));
        action();
        atomic_store(&round_done, round);
    }
}

// Runs `mine` here and `other` there at the same time, or nearly.
static void together(void (*mine)(void), void (*other)(void), int number) {
    static int round;
    int offset = number % 81 - 40;
    atomic_store(&theirs, other);
    atomic_store(&their_delay, offset < 0 ? -offset : 0);
    atomic_store(&round_now, ++round);
    later(offset > 0 ? offset : 0);
    mine();
    wait_for(&round_done, round);
}

static int epoll, ends[2], found;

static int control(int operation, int fd, uint32_t events) {
    struct epoll_event event = {.events = events, .data.fd = fd};
    return epoll_ctl(epoll, operation, fd, &event);
}

static int wait_ms(int timeout) {
    struct epoll_event event;
    return epoll_wait(epoll, &event, 1, timeout);
}

static void put(void) {
    write(ends[1], "x", 1);
}

static void take(void) {
    char byte;
    read(ends[0], &byte, 1);
}

// Runs one round after the other until the time is up. `round` returns whether all was right.
static void race(const char *what, int (*round)(int)) {
    long long end = now_ms() + RACE_MS;
    int number = 0, wrong = -1;
    do {
        if (!round(number)) {
            wrong = number;
        }
        number++;
    } while (now_ms() < end && wrong < 0);
    if (wrong >= 0) {
        printf("%s: wrong in round %d\n", what, wrong);
    } else {
        printf("%s: right every time\n", what);
    }
    fflush(stdout);
}

static uint32_t trigger;

static void add_it(void) {
    control(EPOLL_CTL_ADD, ends[0], EPOLLIN | trigger);
}

// The event comes while the descriptor is added.
static int added(int number) {
    trigger = number % 2 ? EPOLLET : 0;
    together(add_it, put, number);
    int right = wait_ms(PATIENCE_MS) == 1;
    take();
    control(EPOLL_CTL_DEL, ends[0], 0);
    return right;
}

static void arm_it(void) {
    control(EPOLL_CTL_MOD, ends[0], EPOLLIN | EPOLLONESHOT);
}

// The event comes while a one-shot descriptor is armed again.
static int armed(int number) {
    together(arm_it, put, number);
    int right = wait_ms(PATIENCE_MS) == 1 && wait_ms(0) == 0;
    take();
    return right;
}

static void ask_for_it(void) {
    control(EPOLL_CTL_MOD, ends[0], EPOLLIN | EPOLLET);
}

// The event comes while the program begins to ask for it.
static int asked_for(int number) {
    control(EPOLL_CTL_MOD, ends[0], EPOLLPRI | EPOLLET);
    together(ask_for_it, put, number);
    int right = wait_ms(PATIENCE_MS) == 1;
    take();
    // The same event may have been told twice.
    wait_ms(0);
    return right;
}

static void look(void) {
    found = wait_ms(0);
}

// The event comes while someone looks at a descriptor that had one before, and has none now.
static int looked_at(int number) {
    put();
    take();
    together(look, put, number);
    int right = found == 1 || wait_ms(PATIENCE_MS) == 1;
    take();
    wait_ms(0);
    return right;
}

static void wait_long(void) {
    found = wait_ms(PATIENCE_MS);
}

// The event comes while someone goes to sleep.
static int waited_for(int number) {
    together(wait_long, put, number);
    take();
    int right = found == 1;
    wait_ms(0);
    return right;
}

static void remove_it(void) {
    control(EPOLL_CTL_DEL, ends[0], 0);
}

// The event comes while the descriptor is removed: then it is not told any more.
static int removed(int number) {
    control(EPOLL_CTL_ADD, ends[0], EPOLLIN);
    together(remove_it, put, number);
    int right = wait_ms(0) == 0 && control(EPOLL_CTL_ADD, ends[0], EPOLLIN) == 0 &&
                wait_ms(0) == 1;
    take();
    control(EPOLL_CTL_DEL, ends[0], 0);
    return right;
}

static void close_it(void) {
    close(ends[0]);
}

// The event comes while the last descriptor is closed.
static int closed(int number) {
    pipe(ends);
    control(EPOLL_CTL_ADD, ends[0], EPOLLIN);
    if (number % 2) {
        together(close_it, put, number);
    } else {
        put();
        together(close_it, look, number);
    }
    int right = wait_ms(0) == 0;
    close(ends[1]);
    return right;
}

static void close_epoll(void) {
    close(epoll);
}

// The event comes while the epoll is closed; another one hears of it.
static int epoll_closed(int number) {
    int outer = epoll_create1(0);
    epoll = epoll_create1(0);
    pipe(ends);
    control(EPOLL_CTL_ADD, ends[0], EPOLLIN);
    struct epoll_event event = {.events = EPOLLIN};
    epoll_ctl(outer, EPOLL_CTL_ADD, ends[0], &event);
    if (number % 2) {
        epoll_ctl(outer, EPOLL_CTL_ADD, epoll, &event);
    }
    together(close_epoll, put, number);
    int right = epoll_wait(outer, &event, 1, PATIENCE_MS) == 1;
    close(ends[0]);
    right = right && epoll_wait(outer, &event, 1, 0) == 0;
    close(ends[1]);
    close(outer);
    return right;
}

static int bottom, middle, top;

static void link_it(void) {
    struct epoll_event event = {.events = EPOLLIN | EPOLLET};
    epoll_ctl(middle, EPOLL_CTL_ADD, bottom, &event);
}

// The event comes from the bottom of a chain of epolls while the chain is joined.
static int chained(int number) {
    struct epoll_event event = {.events = EPOLLIN | EPOLLET};
    bottom = epoll_create1(0);
    middle = epoll_create1(0);
    top = epoll_create1(0);
    epoll_ctl(bottom, EPOLL_CTL_ADD, ends[0], &event);
    epoll_ctl(top, EPOLL_CTL_ADD, middle, &event);
    together(link_it, put, number);
    int right = epoll_wait(top, &event, 1, PATIENCE_MS) == 1 &&
                epoll_wait(middle, &event, 1, 0) == 1 && epoll_wait(bottom, &event, 1, 0) == 1;
    take();
    close(bottom);
    close(middle);
    close(top);
    return right;
}

#define WORKERS 3
static int left, right;
static int left_error, right_error;

static int watch(int outer, int inner) {
    struct epoll_event event = {.events = EPOLLIN, .data.fd = inner};
    return epoll_ctl(outer, EPOLL_CTL_ADD, inner, &event) == 0 ? 0 : errno;
}

static void left_on_right(void) {
    left_error = watch(left, right);
}

static void right_on_left(void) {
    right_error = watch(right, left);
}

// Two epolls are to watch each other. Neither thread may miss what the other one does: an event
// would go round in that circle for ever.
static int circled(int number) {
    left = epoll_create1(0);
    right = epoll_create1(0);
    watch(left, ends[0]);
    watch(right, ends[0]);
    together(left_on_right, right_on_left, number);
    int one = (left_error == 0 && right_error == ELOOP) ||
              (left_error == ELOOP && right_error == 0);
    if (one) {
        struct epoll_event event;
        put();
        one = epoll_wait(left_error == 0 ? left : right, &event, 1, PATIENCE_MS) == 1;
        take();
    }
    close(left);
    close(right);
    return one;
}

static int counter;
static atomic_llong taken;
static atomic_int finished;

// Takes all there is whenever it hears of something.
static void *work(void *argument) {
    (void)argument;
    struct epoll_event event;
    while (!atomic_load(&finished)) {
        if (epoll_wait(epoll, &event, 1, PATIENCE_MS) != 1) {
            continue;
        }
        uint64_t value;
        while (read(counter, &value, 8) == 8) {
            atomic_fetch_add(&taken, (long long)value);
        }
    }
    return NULL;
}

// Several threads share the work of one epoll, with edges: nothing may be left lying.
static void shared_work(void) {
    epoll = epoll_create1(0);
    counter = eventfd(0, EFD_NONBLOCK);
    control(EPOLL_CTL_ADD, counter, EPOLLIN | EPOLLET);
    pthread_t workers[WORKERS];
    for (int i = 0; i < WORKERS; i++) {
        pthread_create(&workers[i], NULL, work, NULL);
    }
    long long given = 0, end = now_ms() + RACE_MS;
    int left = 0;
    do {
        uint64_t one = 1;
        write(counter, &one, 8);
        given++;
        later((int)(given % 50));
        // Now and then all of it must have been taken, with nothing more to come.
        if (given % 16 == 0) {
            long long limit = now_ms() + PATIENCE_MS;
            while (atomic_load(&taken) != given && now_ms() < limit) {
                sched_yield();
            }
            left = atomic_load(&taken) != given;
        }
        // Not before it has looked once, however slow the machine is.
    } while ((now_ms() < end || given < 16) && !left);
    printf("shared work: %s\n", left ? "some was left" : "all done every time");
    fflush(stdout);
    atomic_store(&finished, 1);
    // A level now, for all of them.
    control(EPOLL_CTL_MOD, counter, EPOLLOUT);
    for (int i = 0; i < WORKERS; i++) {
        pthread_join(workers[i], NULL);
    }
    close(counter);
    close(epoll);
}

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    pthread_t other;
    pthread_create(&other, NULL, other_thread, NULL);
    pipe(ends);
    fcntl(ends[0], F_SETFL, O_NONBLOCK);
    epoll = epoll_create1(0);

    race("added", added);
    control(EPOLL_CTL_ADD, ends[0], EPOLLIN | EPOLLET);
    race("asked for", asked_for);
    race("looked at", looked_at);
    race("waited for", waited_for);
    control(EPOLL_CTL_MOD, ends[0], EPOLLONESHOT);
    race("armed", armed);
    control(EPOLL_CTL_DEL, ends[0], 0);
    race("removed", removed);
    race("in a chain", chained);
    race("in a circle", circled);
    race("closed", closed);
    close(epoll);
    race("the epoll closed", epoll_closed);

    atomic_store(&theirs, NULL);
    atomic_fetch_add(&round_now, 1);
    pthread_join(other, NULL);
    shared_work();
    return 0;
}
