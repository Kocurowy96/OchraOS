// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Signals and threads: which thread gets one, those that wait for one (rt_sigtimedwait(2)),
// timers for one thread or about one, and a stack for handlers for each.

#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

static long tid(void) { return syscall(SYS_gettid); }

static pthread_t start(void *(*run)(void *), void *argument) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, run, argument) != 0) {
        printf("pthread_create failed\n");
        exit(1);
    }
    return thread;
}

static sigset_t set_of(int first, int second) {
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, first);
    if (second) {
        sigaddset(&set, second);
    }
    return set;
}

static void on_signal(int number, void (*handler)(int), int flags) {
    struct sigaction action = {.sa_handler = handler, .sa_flags = flags};
    sigaction(number, &action, NULL);
}

// Who ran the handler, and how often it ran.
static atomic_long handled_by;
static atomic_int handled;

static void note(int number) {
    (void)number;
    handled_by = tid();
    handled++;
}

static void until_handled(int count) {
    for (int i = 0; i < 5000 && handled < count; i++) {
        usleep(1000);
    }
}

static sem_t ready, over;
static atomic_long other;

// Lets the main thread go on, and waits with USR1 open or not until `over`.
static void *stay(void *argument) {
    sigset_t set = set_of(SIGUSR1, 0);
    pthread_sigmask(argument ? SIG_UNBLOCK : SIG_BLOCK, &set, NULL);
    other = tid();
    sem_post(&ready);
    while (sem_wait(&over) != 0) {
    }
    return NULL;
}

// A thread of another process: a child that waits until it is killed.
static pid_t stranger;

static void who_gets_it(void) {
    sigset_t user = set_of(SIGUSR1, 0), pending;
    on_signal(SIGUSR1, note, SA_RESTART);
    pthread_t thread = start(stay, (void *)1);
    sem_wait(&ready);
    report("pthread_kill", pthread_kill(thread, SIGUSR1));
    until_handled(1);
    check("the other thread ran the handler", handled_by == other);
    kill(getpid(), SIGUSR1);
    check("the main thread is asked first", handled == 2 && handled_by == getpid());
    pthread_sigmask(SIG_BLOCK, &user, NULL);
    kill(getpid(), SIGUSR1);
    until_handled(3);
    check("but not if it blocks the signal", handled_by == other);
    raise(SIGUSR1);
    sigpending(&pending);
    check("raise is for the caller, who blocks it", sigismember(&pending, SIGUSR1));
    usleep(5000);
    report("so nobody has it", handled);
    pthread_sigmask(SIG_UNBLOCK, &user, NULL);
    check("until it unblocks it", handled == 4 && handled_by == getpid());
    report("tgkill in another process", syscall(SYS_tgkill, stranger, other, 0));
    report("tgkill with ID 0", syscall(SYS_tgkill, getpid(), 0, 0));
    report("tgkill", syscall(SYS_tgkill, getpid(), other, 0));
    report("tkill", syscall(SYS_tkill, other, 0));
    sem_post(&over);
    pthread_join(thread, NULL);
    for (int i = 0; i < 1000 && syscall(SYS_tkill, other, 0) == 0; i++) {
        usleep(1000);
    }
    report("tkill after its end", syscall(SYS_tkill, other, 0));

    // All block it, and then the other one does not any more.
    pthread_sigmask(SIG_BLOCK, &user, NULL);
    handled = 0;
    kill(getpid(), SIGUSR1);
    usleep(2000);
    report("all block it", handled);
    thread = start(stay, (void *)1);
    sem_wait(&ready);
    until_handled(1);
    check("a new thread takes it", handled == 1 && handled_by == other);
    sem_post(&over);
    pthread_join(thread, NULL);
}

// The one that is to get a signal blocks it at the last moment: then another one has to take it.
static atomic_int open_round, sent_round;

static void *change_its_mind(void *argument) {
    sigset_t set = set_of(SIGUSR1, 0);
    for (int round = 1; round <= *(int *)argument; round++) {
        pthread_sigmask(SIG_UNBLOCK, &set, NULL);
        open_round = round;
        // Without a syscall, or the signal would be there at once.
        while (sent_round < round) {
        }
        pthread_sigmask(SIG_BLOCK, &set, NULL);
        while (handled < round && sent_round == round) {
            usleep(100);
        }
    }
    return NULL;
}

static void changing_minds(void) {
    int rounds = 50;
    handled = 0;
    // The main thread blocks it. The older one of the others is asked first.
    pthread_t first = start(change_its_mind, &rounds), second = start(stay, (void *)1);
    sem_wait(&ready);
    for (int round = 1; round <= rounds; round++) {
        while (open_round < round) {
        }
        kill(getpid(), SIGUSR1);
        sent_round = round;
        until_handled(round);
        if (handled < round) {
            printf("nobody takes signal %d\n", round);
            exit(1);
        }
    }
    printf("somebody takes it each time\n");
    sem_post(&over);
    pthread_join(first, NULL);
    pthread_join(second, NULL);
}

// What was sent to one thread is only its own business.
static void *look_at_pending(void *argument) {
    sigset_t set;
    sigpending(&set);
    check("to the main thread: the other sees it", sigismember(&set, SIGUSR1));
    check("to the process: the other sees it", sigismember(&set, SIGUSR2));
    raise(SIGTERM);
    return argument;
}

static void pending_ones(void) {
    sigset_t set;
    sigfillset(&set);
    pthread_sigmask(SIG_BLOCK, &set, NULL);
    raise(SIGUSR1);
    kill(getpid(), SIGUSR2);
    pthread_join(start(look_at_pending, NULL), NULL);
    sigpending(&set);
    check("the main thread sees the first", sigismember(&set, SIGUSR1));
    check("and the second", sigismember(&set, SIGUSR2));
    check("what the other sent to itself is gone with it", !sigismember(&set, SIGTERM));
    struct timespec now = {0};
    set = set_of(SIGUSR1, SIGUSR2);
    report("take one", sigtimedwait(&set, NULL, &now));
    report("take the other", sigtimedwait(&set, NULL, &now));
    report("take no more", sigtimedwait(&set, NULL, &now));
}

// One thread that takes all signals, as many programs have it.
enum { ROUNDS = 500 };
static sem_t taken;
static atomic_int counts[65];

static void *take_all(void *argument) {
    sigset_t set = set_of(SIGUSR1, SIGUSR2);
    sigaddset(&set, SIGTERM);
    for (;;) {
        siginfo_t info;
        int number = sigwaitinfo(&set, &info);
        if (number < 0 || info.si_signo != number || info.si_pid != getpid()) {
            printf("sigwaitinfo: %d, signal %d\n", number, info.si_signo);
        }
        if (number == SIGTERM) {
            return argument;
        }
        counts[number]++;
        sem_post(&taken);
    }
}

static void waiting(void) {
    // Still blocked by all. One of them is even ignored, which must not matter.
    on_signal(SIGUSR2, SIG_IGN, 0);
    pthread_t thread = start(take_all, NULL);
    for (int i = 0; i < ROUNDS; i++) {
        int number = i % 3 ? SIGUSR1 : SIGUSR2;
        if (i % 2) {
            kill(getpid(), number);
        } else {
            pthread_kill(thread, number);
        }
        sem_wait(&taken);
    }
    kill(getpid(), SIGTERM);
    pthread_join(thread, NULL);
    printf("taken: %d and %d\n", counts[SIGUSR1], counts[SIGUSR2]);

    struct timespec time = {.tv_nsec = 20000000}, bad = {.tv_nsec = 1000000000}, before, after;
    sigset_t set = set_of(SIGUSR1, SIGKILL);
    clock_gettime(CLOCK_MONOTONIC, &before);
    report("sigtimedwait for 20 ms", sigtimedwait(&set, NULL, &time));
    clock_gettime(CLOCK_MONOTONIC, &after);
    long passed = (after.tv_sec - before.tv_sec) * 1000000000 + after.tv_nsec - before.tv_nsec;
    check("they have passed", passed >= 20000000);
    report("sigtimedwait with a bad time", sigtimedwait(&set, NULL, &bad));
    report("sigtimedwait with a bad address", sigtimedwait((void *)8, NULL, &time));
    report("rt_sigtimedwait with a bad size", syscall(SYS_rt_sigtimedwait, &set, NULL, &time, 4));

    // Another signal, with a handler, ends it.
    sigset_t alarm_only = set_of(SIGALRM, 0);
    on_signal(SIGALRM, note, SA_RESTART);
    pthread_sigmask(SIG_UNBLOCK, &alarm_only, NULL);
    handled = 0;
    struct itimerspec soon = {.it_value.tv_nsec = 10000000};
    timer_t timer;
    timer_create(CLOCK_MONOTONIC, NULL, &timer);
    timer_settime(timer, 0, &soon, NULL);
    report("interrupted", syscall(SYS_rt_sigtimedwait, &set, NULL, NULL, 8));
    report("by a handler", handled);
    timer_delete(timer);
    sigfillset(&set);
    pthread_sigmask(SIG_UNBLOCK, &set, NULL);
}

// Only the thread that has the signal gives up its read(2).
static int ends[2];

static void *read_byte(void *argument) {
    char byte = 0;
    long result = read(ends[0], &byte, 1);
    *(long *)argument = result < 0 ? -errno : byte;
    return NULL;
}

static void interrupting_one(void) {
    long results[2] = {0, 0};
    if (pipe(ends) < 0) {
        return;
    }
    on_signal(SIGUSR1, note, 0);
    handled = 0;
    pthread_t first = start(read_byte, &results[0]), second = start(read_byte, &results[1]);
    // It may not be in read(2) yet when the handler runs.
    while (__atomic_load_n(&results[0], __ATOMIC_SEQ_CST) == 0) {
        pthread_kill(first, SIGUSR1);
        usleep(2000);
    }
    pthread_join(first, NULL);
    report("the one with the signal", results[0]);
    write(ends[1], "!", 1);
    pthread_join(second, NULL);
    report("the other one", results[1]);
}

// Timers.
static atomic_int expired;

static void in_a_thread(union sigval value) {
    if (value.sival_int == 77) {
        expired++;
    }
}

static void *burn(void *argument) {
    while (!*(atomic_int *)argument) {
    }
    return NULL;
}

#ifndef sigev_notify_thread_id
#define sigev_notify_thread_id _sigev_un._tid
#endif

static void timers(void) {
    struct sigevent event = {.sigev_notify = SIGEV_THREAD, .sigev_value.sival_int = 77,
                             .sigev_notify_function = in_a_thread};
    struct itimerspec often = {.it_value.tv_nsec = 2000000, .it_interval.tv_nsec = 2000000};
    timer_t timer;
    report("timer_create with SIGEV_THREAD", timer_create(CLOCK_MONOTONIC, &event, &timer));
    timer_settime(timer, 0, &often, NULL);
    for (int i = 0; i < 5000 && expired < 5; i++) {
        usleep(1000);
    }
    check("its function ran", expired >= 5);
    timer_delete(timer);

    // For one thread: here not the main one, which would be asked first.
    on_signal(SIGUSR1, note, SA_RESTART);
    pthread_t thread = start(stay, (void *)1);
    sem_wait(&ready);
    struct sigevent to_thread = {.sigev_notify = SIGEV_THREAD_ID, .sigev_signo = SIGUSR1};
    struct itimerspec once = {.it_value.tv_nsec = 2000000};
    int id;
    to_thread.sigev_notify_thread_id = stranger;
    report("timer_create for a stranger",
           syscall(SYS_timer_create, CLOCK_MONOTONIC, &to_thread, &id));
    to_thread.sigev_notify_thread_id = (int)other;
    handled = 0;
    report("timer_create for a thread", syscall(SYS_timer_create, CLOCK_MONOTONIC, &to_thread, &id));
    syscall(SYS_timer_settime, id, 0, &once, NULL);
    until_handled(1);
    check("it has the signal", handled_by == other);
    sem_post(&over);
    pthread_join(thread, NULL);
    // Its thread is gone: nobody has it, and nothing else happens.
    usleep(5000);
    handled = 0;
    report("start it again", syscall(SYS_timer_settime, id, 0, &once, NULL));
    usleep(10000);
    report("signals after the thread's end", handled);
    syscall(SYS_timer_delete, id);

    // The CPU time of one thread: it stands still while only others run.
    static atomic_int enough;
    clockid_t clock;
    // Another one works as well: its time must not count.
    pthread_t burning = start(burn, &enough), another = start(burn, &enough);
    pthread_getcpuclockid(burning, &clock);
    struct itimerspec worked = {.it_value.tv_nsec = 50000000};
    struct sigevent plain = {.sigev_notify = SIGEV_SIGNAL, .sigev_signo = SIGUSR1};
    report("timer_create for a thread's time", timer_create(clock, &plain, &timer));
    timer_settime(timer, 0, &worked, NULL);
    until_handled(1);
    struct timespec used;
    clock_gettime(clock, &used);
    check("it worked that long", handled == 1 && used.tv_sec * 1000 + used.tv_nsec / 1000000 >= 50);
    enough = 1;
    pthread_join(burning, NULL);
    pthread_join(another, NULL);
    timer_delete(timer);
}

// Each thread can have a stack of its own for handlers, even for its stack overflow.
static __thread char *own_stack;
static __thread volatile int on_own_stack;
static atomic_int good;

static void on_fault(int number) {
    (void)number;
    char here;
    if (own_stack && &here >= own_stack && &here < own_stack + 16384) {
        good++;
    }
    pthread_exit(NULL);
}

static int go_deeper(int depth) {
    volatile char room[4096];
    room[0] = (char)depth;
    return depth > 1000000 ? 0 : go_deeper(depth + 1) + room[0];
}

static void *overflow(void *argument) {
    own_stack = argument;
    stack_t stack = {.ss_sp = own_stack, .ss_size = 16384};
    sigaltstack(&stack, NULL);
    go_deeper(0);
    return NULL;
}

static void stacks(void) {
    static char room[4][16384] __attribute__((aligned(16)));
    pthread_t threads[4];
    on_signal(SIGSEGV, on_fault, SA_ONSTACK);
    for (int i = 0; i < 4; i++) {
        threads[i] = start(overflow, room[i]);
    }
    for (int i = 0; i < 4; i++) {
        pthread_join(threads[i], NULL);
    }
    report("threads that ran out of stack and said so", good);
    on_signal(SIGSEGV, SIG_DFL, 0);
}

// The library changes the user of all threads by a signal to each of them.
static void changing_user(void) {
    pthread_t threads[5];
    for (int i = 0; i < 5; i++) {
        threads[i] = start(stay, (void *)1);
        sem_wait(&ready);
    }
    int good = 0;
    for (int i = 0; i < 20; i++) {
        good += setgid(getgid()) == 0 && setuid(getuid()) == 0;
    }
    report("setuid with six threads", good);
    for (int i = 0; i < 5; i++) {
        sem_post(&over);
    }
    for (int i = 0; i < 5; i++) {
        pthread_join(threads[i], NULL);
    }
}

// Two threads that send each other signals and wait with sigsuspend(2): none may get lost.
static pthread_t pair[2];
static __thread volatile sig_atomic_t got;

static void on_turn(int number) {
    (void)number;
    got = 1;
}

static void *play(void *argument) {
    long me = (long)argument;
    sigset_t set = set_of(SIGUSR2, 0), open;
    pthread_sigmask(SIG_BLOCK, &set, &open);
    sigdelset(&open, SIGUSR2);
    // Until both can be found in `pair`.
    sem_wait(&ready);
    for (int i = 0; i < 2000; i++) {
        if (me == 0) {
            pthread_kill(pair[1], SIGUSR2);
        }
        while (!got) {
            sigsuspend(&open);
        }
        got = 0;
        if (me == 1) {
            pthread_kill(pair[0], SIGUSR2);
        }
    }
    return NULL;
}

static void ping_pong(void) {
    sigset_t set = set_of(SIGUSR2, 0);
    on_signal(SIGUSR2, on_turn, 0);
    pthread_sigmask(SIG_BLOCK, &set, NULL);
    pair[1] = start(play, (void *)1);
    pair[0] = start(play, (void *)0);
    sem_post(&ready);
    sem_post(&ready);
    pthread_join(pair[0], NULL);
    pthread_join(pair[1], NULL);
    printf("2000 signals there and back\n");
}

int main(void) {
    sem_init(&ready, 0, 0);
    sem_init(&over, 0, 0);
    sem_init(&taken, 0, 0);
    stranger = fork();
    if (stranger == 0) {
        // Not for ever, whatever becomes of this test.
        prctl(PR_SET_PDEATHSIG, SIGKILL);
        for (;;) {
            pause();
        }
    }
    who_gets_it();
    changing_minds();
    pending_ones();
    waiting();
    interrupting_one();
    timers();
    stacks();
    changing_user();
    ping_pong();
    kill(stranger, SIGKILL);
    waitpid(stranger, NULL, 0);
    return 0;
}
