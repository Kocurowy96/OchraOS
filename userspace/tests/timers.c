// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Timers that send signals: alarm(2), setitimer(2) and POSIX timers (timer_create(2)). Times
// are compared generously: only a timer that is too early, or never comes, is a mistake.

#define _GNU_SOURCE
#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>

#include "common.h"

#define MS 1000000L

static volatile int count;
static volatile siginfo_t last;
static volatile int only_once;

static void on_signal(int number, siginfo_t *info, void *context) {
    count++;
    last = *info;
    if (only_once) {
        // What was blocked before comes back from here when the handler returns.
        sigaddset(&((ucontext_t *)context)->uc_sigmask, number);
    }
}

static void handle(int number) {
    struct sigaction action = {.sa_sigaction = on_signal, .sa_flags = SA_SIGINFO | SA_RESTART};
    sigaction(number, &action, NULL);
}

static long now(clockid_t clock) {
    struct timespec t;
    clock_gettime(clock, &t);
    return t.tv_sec * 1000 + t.tv_nsec / MS;
}

// Sleeps until `wanted` signals have come, at most two seconds.
static void wait_for(int wanted) {
    long end = now(CLOCK_MONOTONIC) + 2000;
    while (count < wanted && now(CLOCK_MONOTONIC) < end) {
        usleep(2000);
    }
}

static void alarms(void) {
    handle(SIGALRM);
    report("alarm", alarm(100));
    report("what was left", alarm(0));
    report("none left", alarm(0));
    struct itimerval timer = {{0, 0}, {0, 400000}}, old;
    setitimer(ITIMER_REAL, &timer, NULL);
    report("less than a second counts as one", alarm(0));

    count = 0;
    long start = now(CLOCK_MONOTONIC);
    timer.it_value.tv_usec = 50000;
    report("setitimer", setitimer(ITIMER_REAL, &timer, NULL));
    wait_for(1);
    report("signals", count);
    check("not too early", now(CLOCK_MONOTONIC) - start >= 50);
    report("from the kernel", last.si_code);
    report("getitimer", getitimer(ITIMER_REAL, &old));
    check("off now", old.it_value.tv_sec == 0 && old.it_value.tv_usec == 0);

    count = 0;
    start = now(CLOCK_MONOTONIC);
    timer.it_interval.tv_usec = 20000;
    setitimer(ITIMER_REAL, &timer, NULL);
    wait_for(4);
    check("again and again", count >= 4);
    check("in steps", now(CLOCK_MONOTONIC) - start >= 50 + 3 * 20);
    timer = (struct itimerval){{0, 0}, {0, 0}};
    setitimer(ITIMER_REAL, &timer, &old);
    report("the interval", old.it_interval.tv_usec);
    check("the time left", old.it_value.tv_usec > 0 && old.it_value.tv_usec <= 20000);

    timer.it_value.tv_usec = 1000000;
    report("a million microseconds", setitimer(ITIMER_REAL, &timer, NULL));
    timer.it_value = (struct timeval){-1, 0};
    report("a negative time", setitimer(ITIMER_REAL, &timer, NULL));
    report("no such timer", getitimer(3, &old));

    // A sleep ends early; a child has no alarm; the next program keeps it.
    timer.it_value = (struct timeval){0, 50000};
    setitimer(ITIMER_REAL, &timer, NULL);
    struct timespec sleep = {5, 0}, left;
    report("nanosleep", nanosleep(&sleep, &left));
    check("cut short", left.tv_sec == 4);
    alarm(100);
    int status = 0;
    pid_t child = fork();
    if (child == 0) {
        _exit(alarm(0));
    }
    waitpid(child, &status, 0);
    report("left in a child", WEXITSTATUS(status));
    alarm(0);
    child = fork();
    if (child == 0) {
        signal(SIGALRM, SIG_DFL);
        timer.it_value = (struct timeval){0, 50000};
        setitimer(ITIMER_REAL, &timer, NULL);
        execl("/proc/self/exe", "timers", "wait", NULL);
        _exit(1);
    }
    waitpid(child, &status, 0);
    report("after exec", WIFSIGNALED(status) ? WTERMSIG(status) : 0);
}

static void burn(clockid_t clock, long milliseconds) {
    long end = now(clock) + milliseconds;
    while (now(clock) < end) {
        for (volatile int i = 0; i < 1000000; i++) {
        }
    }
}

static void cpu_time(void) {
    handle(SIGPROF);
    handle(SIGVTALRM);
    struct itimerval timer = {{0, 0}, {0, 50000}};
    count = 0;
    setitimer(ITIMER_PROF, &timer, NULL);
    usleep(100000);
    report("asleep, no CPU time passes", count);
    burn(CLOCK_PROCESS_CPUTIME_ID, 100);
    report("ITIMER_PROF", count);
    report("signal", last.si_signo);
    setitimer(ITIMER_VIRTUAL, &timer, NULL);
    burn(CLOCK_PROCESS_CPUTIME_ID, 200);
    report("ITIMER_VIRTUAL", count);
    report("signal", last.si_signo);
}

struct event {
    int64_t value;
    int signal;
    int notify;
    int thread;
    char rest[44];
};

static long create(clockid_t clock, struct event *event, int *id) {
    return syscall(SYS_timer_create, clock, event, id);
}

static void posix(void) {
    handle(SIGUSR1);
    int id, second;
    struct event event = {.value = 0x1234567890, .signal = SIGUSR1};
    report("timer_create", create(CLOCK_MONOTONIC, &event, &id));
    report("another", create(CLOCK_REALTIME, NULL, &second));
    report("the next ID", second - id);

    struct itimerspec timer = {{0, 0}, {0, 50 * MS}}, old;
    count = 0;
    long start = now(CLOCK_MONOTONIC);
    report("timer_settime", syscall(SYS_timer_settime, id, 0, &timer, &old));
    check("was off", old.it_value.tv_sec == 0 && old.it_value.tv_nsec == 0);
    syscall(SYS_timer_gettime, id, &old);
    check("the time left", old.it_value.tv_nsec > 0 && old.it_value.tv_nsec <= 50 * MS);
    wait_for(1);
    report("signals", count);
    check("not too early", now(CLOCK_MONOTONIC) - start >= 50);
    report("si_code", last.si_code);
    check("the timer's ID", last.si_timerid == id);
    check("the value", last.si_value.sival_ptr == (void *)0x1234567890);
    report("overrun", last.si_overrun);
    syscall(SYS_timer_gettime, id, &old);
    check("off now", old.it_value.tv_sec == 0 && old.it_value.tv_nsec == 0);

    // While the signal is blocked, the timer goes on: the one signal says how often.
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    sigprocmask(SIG_BLOCK, &set, NULL);
    count = 0;
    timer = (struct itimerspec){{0, 20 * MS}, {0, 20 * MS}};
    syscall(SYS_timer_settime, id, 0, &timer, NULL);
    usleep(150000);
    // On a busy machine the next one may be due before this program goes on.
    only_once = 1;
    sigprocmask(SIG_UNBLOCK, &set, NULL);
    only_once = 0;
    int first = count, overrun = last.si_overrun;
    long reported = syscall(SYS_timer_getoverrun, id);
    report("one signal", first);
    check("for several times", overrun >= 4 && overrun < 100);
    check("timer_getoverrun", reported == overrun);
    timer = (struct itimerspec){{0, 0}, {0, 0}};
    syscall(SYS_timer_settime, id, 0, &timer, NULL);
    sigprocmask(SIG_UNBLOCK, &set, NULL);

    // At a time of the clock, here in the past and soon.
    count = 0;
    timer.it_value.tv_sec = 1;
    syscall(SYS_timer_settime, second, TIMER_ABSTIME, &timer, NULL);
    wait_for(1);
    report("long ago", count);
    report("SIGALRM", last.si_signo);
    check("its ID is the value", last.si_value.sival_int == second);
    clock_gettime(CLOCK_REALTIME, &timer.it_value);
    timer.it_value.tv_nsec += 50 * MS;
    if (timer.it_value.tv_nsec >= 1000 * MS) {
        timer.it_value.tv_nsec -= 1000 * MS;
        timer.it_value.tv_sec++;
    }
    start = now(CLOCK_MONOTONIC);
    syscall(SYS_timer_settime, second, TIMER_ABSTIME, &timer, NULL);
    wait_for(2);
    report("soon", count);
    check("not too early", now(CLOCK_MONOTONIC) - start >= 49);

    // Only to look at.
    int quiet;
    event.notify = SIGEV_NONE;
    create(CLOCK_MONOTONIC, &event, &quiet);
    timer = (struct itimerspec){{0, 0}, {0, 30 * MS}};
    count = 0;
    syscall(SYS_timer_settime, quiet, 0, &timer, NULL);
    usleep(60000);
    report("SIGEV_NONE", count);
    syscall(SYS_timer_gettime, quiet, &old);
    check("is over", old.it_value.tv_nsec == 0);

    int cpu;
    event.notify = SIGEV_SIGNAL;
    report("on CPU time", create(CLOCK_PROCESS_CPUTIME_ID, &event, &cpu));
    syscall(SYS_timer_settime, cpu, 0, &timer, NULL);
    usleep(60000);
    report("asleep", count);
    burn(CLOCK_PROCESS_CPUTIME_ID, 80);
    report("busy", count);

    pid_t child = fork();
    if (child == 0) {
        report("not in a child", syscall(SYS_timer_gettime, id, &old));
        _exit(0);
    }
    waitpid(child, NULL, 0);

    event.signal = 65;
    report("signal 65", create(CLOCK_MONOTONIC, &event, &cpu));
    event.signal = SIGUSR1;
    event.notify = 77;
    report("a bad way to tell", create(CLOCK_MONOTONIC, &event, &cpu));
    event.notify = 0;
    report("no such clock", create(77, &event, &cpu));
    report("a clock only to read", create(CLOCK_MONOTONIC_COARSE, &event, &cpu));
    report("a bad address", create(CLOCK_MONOTONIC, &event, (void *)8));
    timer.it_value.tv_nsec = 1000 * MS;
    report("too many nanoseconds", syscall(SYS_timer_settime, id, 0, &timer, NULL));
    report("timer_delete", syscall(SYS_timer_delete, id));
    report("twice", syscall(SYS_timer_delete, id));
    report("set it", syscall(SYS_timer_settime, id, 0, &old, NULL));
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "wait") == 0) {
        sleep(5);
        return 0;
    }
    alarms();
    cpu_time();
    posix();
    return 0;
}
