// SPDX-License-Identifier: MIT OR Apache-2.0
//
// futex(2) between processes (threads.c has them between threads): the errors, time limits, waking some of
// those who wait, bit sets, moving waiters to another futex, signals, and which addresses mean
// the same futex: memory shared through fork(2) or a file, but never the private futexes of two
// processes.

#define _GNU_SOURCE
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

#define PAGE 4096

// musl has no header for these (linux/futex.h).
#define FUTEX_WAIT 0
#define FUTEX_WAKE 1
#define FUTEX_REQUEUE 3
#define FUTEX_CMP_REQUEUE 4
#define FUTEX_WAKE_OP 5
#define FUTEX_WAIT_BITSET 9
#define FUTEX_WAKE_BITSET 10
#define FUTEX_WAIT_PRIVATE 128
#define FUTEX_WAKE_PRIVATE 129
#define FUTEX_CLOCK_REALTIME 256
#define FUTEX_BITSET_MATCH_ANY 0xffffffff

static long futex(uint32_t *address, int operation, uint32_t value, const void *timeout,
                  uint32_t *second, uint32_t value3) {
    return syscall(SYS_futex, address, operation, value, timeout, second, value3);
}

static long wake(uint32_t *address, int count) {
    return futex(address, FUTEX_WAKE, (uint32_t)count, NULL, NULL, 0);
}

// Tries until somebody was there to be woken.
static void wake_one(uint32_t *address, int operation, uint32_t bits) {
    while (futex(address, operation, 1, NULL, NULL, bits) == 0) {
        usleep(1000);
    }
}

static void *shared_memory(int fd) {
    void *memory = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                        MAP_SHARED | (fd < 0 ? MAP_ANONYMOUS : 0), fd, 0);
    if (memory == MAP_FAILED) {
        perror("mmap");
        exit(1);
    }
    return memory;
}

// The exit status of `child`.
static int status_of(pid_t child) {
    int status = 0;
    waitpid(child, &status, 0);
    return WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status);
}

// A child that waits at `address` and exits with 0 if it was woken, else with errno.
static pid_t waiting_child(uint32_t *address, int operation, uint32_t bits) {
    pid_t child = fork();
    if (child == 0) {
        long result = futex(address, operation, *address, NULL, NULL, bits);
        _exit(result == 0 ? 0 : errno);
    }
    return child;
}

static void errors(uint32_t *number) {
    char *bytes = (char *)number;
    struct timespec bad = {.tv_sec = 0, .tv_nsec = 1000000000};
    struct timespec negative = {.tv_sec = -1};
    *number = 5;
    report("wait for another number", futex(number, FUTEX_WAIT, 4, NULL, NULL, 0));
    report("wait at an odd address", futex((uint32_t *)(bytes + 2), FUTEX_WAIT, 5, NULL, NULL, 0));
    report("wait at NULL", futex(NULL, FUTEX_WAIT, 5, NULL, NULL, 0));
    report("private wait at NULL", futex(NULL, FUTEX_WAIT_PRIVATE, 5, NULL, NULL, 0));
    report("wait in the kernel",
           futex((uint32_t *)0xffff800000000000, FUTEX_WAIT_PRIVATE, 5, NULL, NULL, 0));
    report("wait for no bits", futex(number, FUTEX_WAIT_BITSET, 5, NULL, NULL, 0));
    report("wait with too many nanoseconds", futex(number, FUTEX_WAIT, 5, &bad, NULL, 0));
    report("wait with a negative time", futex(number, FUTEX_WAIT, 5, &negative, NULL, 0));
    report("wait with a time at a bad address",
           futex(number, FUTEX_WAIT, 5, (void *)8, NULL, 0));
    report("the time counts before the number", futex(number, FUTEX_WAIT, 4, &bad, NULL, 0));
    report("wait on the wall clock", futex(number, FUTEX_WAIT | FUTEX_CLOCK_REALTIME, 4, NULL, NULL, 0));
    report("wake nobody", wake(number, 1));
    report("wake at NULL", wake(NULL, 1));
    report("private wake at NULL", futex(NULL, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0));
    report("wake at an odd address", wake((uint32_t *)(bytes + 1), 1));
    report("wake no bits", futex(number, FUTEX_WAKE_BITSET, 1, NULL, NULL, 0));
    report("move nobody", futex(number, FUTEX_CMP_REQUEUE, 1, (void *)1, number + 1, 5));
    report("move for another number", futex(number, FUTEX_CMP_REQUEUE, 1, (void *)1, number + 1, 4));
    report("move a negative number", futex(number, FUTEX_CMP_REQUEUE, 1, (void *)-1, number + 1, 5));
    report("an unknown operation", futex(number, 100, 0, NULL, NULL, 0));
}

static long milliseconds_since(clockid_t clock, const struct timespec *start) {
    struct timespec now;
    clock_gettime(clock, &now);
    return (now.tv_sec - start->tv_sec) * 1000 + (now.tv_nsec - start->tv_nsec) / 1000000;
}

static void time_limits(uint32_t *number) {
    struct timespec start, limit = {.tv_nsec = 50 * 1000000};
    *number = 1;
    clock_gettime(CLOCK_MONOTONIC, &start);
    report("50 ms", futex(number, FUTEX_WAIT, 1, &limit, NULL, 0));
    check("not too early", milliseconds_since(CLOCK_MONOTONIC, &start) >= 50);

    limit = (struct timespec){0};
    report("no time at all", futex(number, FUTEX_WAIT, 1, &limit, NULL, 0));
    report("a time long ago",
           futex(number, FUTEX_WAIT_BITSET, 1, &limit, NULL, FUTEX_BITSET_MATCH_ANY));
    for (int realtime = 0; realtime < 2; realtime++) {
        clockid_t clock = realtime ? CLOCK_REALTIME : CLOCK_MONOTONIC;
        clock_gettime(clock, &start);
        limit = start;
        limit.tv_nsec += 50 * 1000000;
        if (limit.tv_nsec >= 1000000000) {
            limit.tv_nsec -= 1000000000;
            limit.tv_sec++;
        }
        int operation = FUTEX_WAIT_BITSET | (realtime ? FUTEX_CLOCK_REALTIME : 0);
        report(realtime ? "until a time on the wall clock" : "until a time",
               futex(number, operation, 1, &limit, NULL, FUTEX_BITSET_MATCH_ANY));
        check("not too early", milliseconds_since(clock, &start) >= 50);
    }
}

static void waking(uint32_t *number) {
    *number = 7;
    pid_t child = waiting_child(number, FUTEX_WAIT, 0);
    wake_one(number, FUTEX_WAKE, 0);
    report("a child woken through shared memory", status_of(child));

    // Linux wakes one even when asked for none.
    child = waiting_child(number, FUTEX_WAIT, 0);
    while (wake(number, 0) == 0) {
        usleep(1000);
    }
    report("a child woken by a wake-up for nobody", status_of(child));

    // Only the waiter with a bit in common. Both must be there, or this proves nothing: the
    // wake-ups that find somebody say so.
    pid_t one = waiting_child(number, FUTEX_WAIT_BITSET, 1);
    pid_t two = waiting_child(number, FUTEX_WAIT_BITSET, 2);
    wake_one(number, FUTEX_WAKE_BITSET, 2);
    report("the child that waits for bit 2", status_of(two));
    report("nobody else has that bit", futex(number, FUTEX_WAKE_BITSET, 10, NULL, NULL, 2));
    wake_one(number, FUTEX_WAKE_BITSET, 5);
    report("the child that waits for bit 1", status_of(one));

    // The private futexes of two processes are never the same one, wherever they are.
    child = waiting_child(number, FUTEX_WAIT_PRIVATE, 0);
    usleep(50000);
    report("a private waiter is not found", wake(number, 1));
    report("nor by a private wake-up", futex(number, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0));
    kill(child, SIGKILL);
    report("it slept on", status_of(child));
}

// Waits until `count` wait at `address`: moving them from there to there only counts them.
static void until_there(uint32_t *address, int count) {
    while (futex(address, FUTEX_REQUEUE, 0, (void *)100, address, 0) < count) {
        usleep(1000);
    }
}

static void moving(uint32_t *number) {
    uint32_t *from = number, *to = number + 1;
    *from = 3;
    *to = 0;
    pid_t children[4];
    for (int i = 0; i < 4; i++) {
        children[i] = waiting_child(from, FUTEX_WAIT, 0);
    }
    until_there(from, 4);
    report("wake one, move two", futex(from, FUTEX_CMP_REQUEUE, 1, (void *)2, to, 3));
    report("left behind", wake(from, 100));
    report("moved", wake(to, 100));
    int woken = 0;
    for (int i = 0; i < 4; i++) {
        woken += status_of(children[i]) == 0;
    }
    report("woken in the end", woken);
}

// Whoever came first is woken first.
static void in_order(uint32_t *number) {
    volatile uint32_t *woken = &number[4];
    pid_t children[3];
    *number = 11;
    for (int i = 0; i < 3; i++) {
        children[i] = fork();
        if (children[i] == 0) {
            futex(number, FUTEX_WAIT, 11, NULL, NULL, 0);
            *woken = (uint32_t)i + 1;
            _exit(0);
        }
        until_there(number, i + 1);
    }
    for (int i = 0; i < 3; i++) {
        *woken = 0;
        wake(number, 1);
        while (*woken == 0) {
            usleep(1000);
        }
        report("woken now", *woken);
    }
    for (int i = 0; i < 3; i++) {
        status_of(children[i]);
    }
}

// One that was moved gives up in time, and is not left on the list of the other futex.
static void moved_out_of_time(uint32_t *number) {
    uint32_t *to = number + 1;
    *number = 12;
    pid_t child = fork();
    if (child == 0) {
        struct timespec limit = {.tv_nsec = 200 * 1000000};
        long result = futex(number, FUTEX_WAIT, 12, &limit, NULL, 0);
        _exit(result == 0 ? 0 : errno);
    }
    until_there(number, 1);
    report("move it", futex(number, FUTEX_REQUEUE, 0, (void *)1, to, 0));
    report("the one that was moved", status_of(child));
    report("still there", wake(to, 100));
}

static void spin(int turns) {
    for (int i = 0; i < turns; i++) {
        __builtin_ia32_pause();
    }
}

// Waits until `number` is no longer `old`; 1 if nobody woke it although that had happened.
static int until_changed(uint32_t *number, uint32_t old) {
    struct timespec limit = {.tv_sec = 1};
    while (__atomic_load_n(number, __ATOMIC_ACQUIRE) == old) {
        if (futex(number, FUTEX_WAIT, old, &limit, NULL, 0) != 0 && errno == ETIMEDOUT &&
            __atomic_load_n(number, __ATOMIC_ACQUIRE) != old) {
            return 1;
        }
    }
    return 0;
}

static void change(uint32_t *number, uint32_t value) {
    __atomic_store_n(number, value, __ATOMIC_RELEASE);
    wake(number, 1);
}

// Two processes take turns. Each often changes the number at the very moment when the other
// has looked at it and is about to sleep: that wake-up must not be lost.
static void taking_turns(uint32_t *number) {
    enum { ROUNDS = 20000 };
    *number = 0;
    pid_t child = fork();
    int lost = 0;
    for (uint32_t round = 0; round < ROUNDS && !lost; round++) {
        if (child == 0) {
            lost = until_changed(number, 2 * round);
            spin((int)(round % 97));
            change(number, 2 * round + 2);
        } else {
            spin((int)(round % 89));
            change(number, 2 * round + 1);
            lost = until_changed(number, 2 * round + 1);
        }
    }
    if (child == 0) {
        _exit(lost);
    }
    report("wake-ups lost by the child", status_of(child));
    report("wake-ups lost by the parent", lost);
}

// The same file, mapped twice at different addresses.
static void through_a_file(void) {
    char name[] = "/tmp/futex-XXXXXX";
    int fd = mkstemp(name);
    unlink(name);
    if (ftruncate(fd, PAGE) != 0) {
        perror("ftruncate");
    }
    uint32_t *first = shared_memory(fd), *second = shared_memory(fd);
    close(fd);
    first[10] = 1;
    pid_t child = waiting_child(&first[10], FUTEX_WAIT, 0);
    report("another place in the file", wake(&second[11], 1));
    wake_one(&second[10], FUTEX_WAKE, 0);
    report("a child woken through a file", status_of(child));
    munmap(first, PAGE);
    munmap(second, PAGE);
}

// How many signals were handled; in shared memory, so that who sends them sees it.
static volatile uint32_t *handled;

static void count_signal(int number) {
    (void)number;
    ++*handled;
}

// A child that sends `count` signals, each when the last one was handled, then wakes `number`.
// Waking right after the signal could be faster than the signal, and nothing is interrupted.
static pid_t signalling_child(uint32_t *number, int count) {
    pid_t child = fork();
    if (child == 0) {
        for (int i = 0; i < count; i++) {
            // Time for the parent to fall asleep.
            usleep(30000);
            uint32_t before = *handled;
            kill(getppid(), SIGUSR1);
            while (*handled == before) {
                usleep(1000);
            }
        }
        wake_one(number, FUTEX_WAKE, 0);
        _exit(0);
    }
    return child;
}

static void interrupted(uint32_t *number) {
    struct sigaction action = {.sa_handler = count_signal};
    struct timespec long_time = {.tv_sec = 20};
    *number = 9;
    handled = &number[3];

    sigaction(SIGUSR1, &action, NULL);
    pid_t child = signalling_child(number, 1);
    report("a signal with a handler", futex(number, FUTEX_WAIT, 9, NULL, NULL, 0));
    report("waited again", futex(number, FUTEX_WAIT, 9, NULL, NULL, 0));
    status_of(child);

    action.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &action, NULL);
    child = signalling_child(number, 2);
    report("two signals with SA_RESTART", futex(number, FUTEX_WAIT, 9, NULL, NULL, 0));
    status_of(child);
    // With a time limit, SA_RESTART does not help.
    child = signalling_child(number, 1);
    report("a time limit and SA_RESTART", futex(number, FUTEX_WAIT, 9, &long_time, NULL, 0));
    report("waited again", futex(number, FUTEX_WAIT, 9, &long_time, NULL, 0));
    status_of(child);
    report("signals", *handled);
    signal(SIGUSR1, SIG_DFL);

    // Stopped and continued: no handler, so the wait goes on until the same moment.
    child = fork();
    if (child == 0) {
        struct timespec limit = {.tv_nsec = 200 * 1000000};
        long result = futex(number, FUTEX_WAIT, 9, &limit, NULL, 0);
        _exit(result == -1 ? errno : 0);
    }
    usleep(50000);
    kill(child, SIGSTOP);
    int status = 0;
    waitpid(child, &status, WUNTRACED);
    check("stopped", WIFSTOPPED(status));
    kill(child, SIGCONT);
    report("continued, then out of time", status_of(child));
}

// A signal and a wake-up at the same moment: if the wake-up is counted for this waiter, its
// call must say that it was woken, not that it was interrupted.
static void counted_once(uint32_t *number) {
    enum { ROUNDS = 5000 };
    struct sigaction action = {.sa_handler = count_signal};
    volatile uint32_t *round_of_child = &number[4], *woken = &number[5];
    sigaction(SIGUSR1, &action, NULL);
    *number = 13;
    *round_of_child = 0;
    *woken = 0;
    pid_t child = fork();
    if (child == 0) {
        for (int round = 0; round < ROUNDS; round++) {
            *woken += futex(number, FUTEX_WAIT, 13, NULL, NULL, 0) == 0;
            ++*round_of_child;
        }
        _exit(0);
    }
    long counted = 0;
    for (uint32_t round = 0; round < ROUNDS; round++) {
        // About as long as the child needs to fall asleep.
        spin(200);
        kill(child, SIGUSR1);
        spin((int)(round % 211));
        // If the signal came too early, it sleeps now.
        while (*round_of_child == round) {
            counted += wake(number, 1);
        }
    }
    status_of(child);
    signal(SIGUSR1, SIG_DFL);
    check("every wake-up reached somebody", counted == *woken);
}

// Two processes add to a number under a lock made of a futex (0 free, 1 taken, 2 taken and
// somebody waits: "Futexes are tricky", U. Drepper). A lost wake-up would hang the test, and a
// broken lock would lose counts.
static void lock(uint32_t *futex_word) {
    uint32_t seen = 0;
    if (__atomic_compare_exchange_n(futex_word, &seen, 1, 0, __ATOMIC_ACQUIRE, __ATOMIC_RELAXED)) {
        return;
    }
    while (__atomic_exchange_n(futex_word, 2, __ATOMIC_ACQUIRE) != 0) {
        futex(futex_word, FUTEX_WAIT, 2, NULL, NULL, 0);
    }
}

static void unlock(uint32_t *futex_word) {
    if (__atomic_exchange_n(futex_word, 0, __ATOMIC_RELEASE) == 2) {
        wake(futex_word, 1);
    }
}

static void counting(uint32_t *number) {
    enum { PROCESSES = 4, ROUNDS = 20000 };
    volatile uint32_t *count = &number[2];
    number[0] = 0;
    *count = 0;
    pid_t children[PROCESSES];
    for (int i = 0; i < PROCESSES; i++) {
        children[i] = fork();
        if (children[i] == 0) {
            for (int round = 0; round < ROUNDS; round++) {
                lock(number);
                *count = *count + 1;
                unlock(number);
            }
            _exit(0);
        }
    }
    for (int i = 0; i < PROCESSES; i++) {
        status_of(children[i]);
    }
    report("counted under the lock", *count);
}

// FUTEX_WAKE_OP changes the second number, wakes those who wait at the first, and if the old
// second number passes a comparison also those who wait there.
static long wake_op(uint32_t *number, uint32_t change, int argument, uint32_t comparison,
                    int compared_with) {
    uint32_t packed = change << 28 | comparison << 24 | ((uint32_t)argument & 0xfff) << 12 |
                      ((uint32_t)compared_with & 0xfff);
    return futex(number, FUTEX_WAKE_OP, 1, (void *)1, number + 1, packed);
}

static void waking_two(uint32_t *number) {
    static const char *const changes[] = {"set", "add", "or", "and not", "xor"};
    number[0] = 0;
    for (uint32_t i = 0; i < 5; i++) {
        number[1] = 12;
        long result = wake_op(number, i, 6, 0, 0);
        printf("%s 6: %ld, 12 became %u\n", changes[i], result, number[1]);
    }
    number[1] = 12;
    wake_op(number, 1, -5, 0, 0);
    report("add a negative number", number[1]);
    number[1] = 0;
    wake_op(number, 8, 20, 0, 0);
    report("set bit 20", number[1]);
    number[1] = 0;
    wake_op(number, 8, 33, 0, 0);
    report("set bit 33, which is bit 1", number[1]);
    report("an unknown change", wake_op(number, 5, 0, 0, 0));
    number[1] = 0;
    report("an unknown comparison", wake_op(number, 0, 1, 6, 0));
    report("an odd address",
           futex(number, FUTEX_WAKE_OP, 1, (void *)1, (uint32_t *)((char *)number + 5), 0));
    report("the second at NULL", futex(number, FUTEX_WAKE_OP, 1, (void *)1, NULL, 0));

    // One waits at each. The old number is -3; which comparisons wake the second one?
    static const char *const comparisons[] = {"==", "!=", "<", "<=", ">", ">="};
    for (uint32_t i = 0; i < 6; i++) {
        for (int with = -4; with <= -2; with++) {
            number[1] = (uint32_t)-3;
            pid_t first = waiting_child(number, FUTEX_WAIT, 0);
            pid_t second = waiting_child(number + 1, FUTEX_WAIT, 0);
            until_there(number, 1);
            until_there(number + 1, 1);
            // The old number is compared, not the new one.
            long woken = wake_op(number, 1, 5, i, with);
            printf("-3 %s %d: woke %ld\n", comparisons[i], with, woken);
            fflush(stdout);
            wake(number, 1);
            wake(number + 1, 1);
            int ended = status_of(first) == 0 && status_of(second) == 0;
            if (!ended) {
                printf("somebody was not woken\n");
            }
        }
    }
}

int main(void) {
    uint32_t *number = shared_memory(-1);
    errors(number);
    time_limits(number);
    waking(number);
    moving(number);
    waking_two(number);
    in_order(number);
    moved_out_of_time(number);
    taking_turns(number);
    through_a_file();
    interrupted(number);
    counted_once(number);
    counting(number);
    report("nobody waits any more", wake(number, 100));
    return 0;
}
