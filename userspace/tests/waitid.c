// SPDX-License-Identifier: MIT OR Apache-2.0
//
// waitid(2): which children, which changes, looking without taking (WNOWAIT), what the
// siginfo_t says, also when there is nothing to say, and how it gets along with wait4(2).
// A child named by a descriptor (P_PIDFD) is in pidfd.c.

#define _GNU_SOURCE
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

static pid_t known;

// Calls waitid with a siginfo_t full of ones, and prints the fields that it sets.
static void look(const char *what, int type, id_t id, int options) {
    siginfo_t info;
    memset(&info, 0xff, sizeof info);
    int result = waitid(type, id, &info, options);
    if (result == -1) {
        printf("%s: errno %d", what, errno);
    } else {
        printf("%s: %d", what, result);
    }
    printf(", signal %d errno %d code %d status %d, %s\n", info.si_signo, info.si_errno,
           info.si_code, info.si_status,
           info.si_pid == 0       ? "nobody"
           : info.si_pid != known ? "another one"
           : info.si_uid == getuid() ? "the child"
                                     : "the child, of somebody else");
    fflush(stdout);
}

static pid_t ends_with(int status) {
    known = fork();
    if (known == 0) {
        _exit(status);
    }
    return known;
}

static pid_t waits(void) {
    known = fork();
    if (known == 0) {
        for (;;) {
            pause();
        }
    }
    return known;
}

static void refused(void) {
    look("nobody to wait for", P_ALL, 0, WEXITED);
    pid_t child = waits();
    look("no kind of change", P_ALL, 0, WNOHANG);
    look("an unknown option", P_ALL, 0, WEXITED | 0x10);
    look("an unknown type", 9, 0, WEXITED);
    look("process 0", P_PID, 0, WEXITED);
    look("process -1", P_PID, -1, WEXITED);
    look("group -1", P_PGID, -1, WEXITED);
    look("a process that is no child", P_PID, getpid(), WEXITED);
    look("a group without children", P_PGID, child, WEXITED | WNOHANG);
    look("still running", P_PID, child, WEXITED | WNOHANG);
    report("without a place for the answer", waitid(P_PID, child, NULL, WEXITED | WNOHANG));
    kill(child, SIGKILL);
    look("killed", P_PID, child, WEXITED);
    look("only once", P_PID, child, WEXITED);
}

static void ended(void) {
    pid_t child = ends_with(7);
    look("only look", P_PID, child, WEXITED | WNOWAIT);
    look("look again", P_ALL, 0, WEXITED | WNOWAIT | WNOHANG);
    // It can neither stop nor continue any more.
    look("has it stopped?", P_PID, child, WSTOPPED);
    look("its group", P_PGID, getpgrp(), WEXITED | WNOWAIT);
    look("group 0", P_PGID, 0, WEXITED | WNOWAIT);
    int status = 0;
    check("wait4 still finds it", waitpid(child, &status, 0) == child);
    printf("its status: %#x\n", status);
    look("nobody is left", P_ALL, 0, WEXITED);

    child = ends_with(300);
    look("the lowest byte of the status", P_ALL, 0, WEXITED);
    child = ends_with(0);
    report("taken without a place for the answer", waitid(P_PID, child, NULL, WEXITED));
    look("it is gone", P_PID, child, WEXITED);
    child = ends_with(1);
    errno = 0;
    report("a bad address", syscall(SYS_waitid, P_PID, child, 8L, WEXITED, NULL));
    look("it is gone all the same", P_PID, child, WEXITED);
}

static void stopped(void) {
    pid_t child = waits();
    kill(child, SIGSTOP);
    look("stopped, only look", P_PID, child, WSTOPPED | WNOWAIT);
    look("stopped", P_PID, child, WSTOPPED | WEXITED);
    look("only once", P_PID, child, WSTOPPED | WEXITED | WNOHANG);
    kill(child, SIGCONT);
    look("continued, only look", P_PID, child, WCONTINUED | WNOWAIT);
    look("not asked for that", P_PID, child, WSTOPPED | WEXITED | WNOHANG);
    look("continued", P_PID, child, WCONTINUED);
    look("only once", P_PID, child, WCONTINUED | WNOHANG);
    // In a group of its own, which this process can continue: a group that nobody can does not
    // stop for SIGTSTP, and who started this program is not known.
    setpgid(child, child);
    kill(child, SIGTSTP);
    look("stopped by another signal", P_PID, child, WSTOPPED | WNOWAIT);
    int status = 0;
    check("wait4 finds the same", waitpid(child, &status, WUNTRACED) == child);
    printf("its status: %#x\n", status);
    kill(child, SIGKILL);
    look("killed while stopped", P_PID, child, WEXITED | WSTOPPED);
}

static void nothing(int signal) {
    (void)signal;
}

static long long now_ms(void) {
    struct timespec time;
    clock_gettime(CLOCK_MONOTONIC, &time);
    return time.tv_sec * 1000LL + time.tv_nsec / 1000000;
}

static void waiting(void) {
    known = fork();
    if (known == 0) {
        usleep(50000);
        _exit(3);
    }
    long long start = now_ms();
    look("it waits", P_PID, known, WEXITED);
    check("about as long as the child", now_ms() - start >= 40);

    struct sigaction action = {.sa_handler = nothing};
    sigaction(SIGALRM, &action, NULL);
    pid_t child = waits();
    ualarm(30000, 0);
    look("a signal in between", P_PID, child, WEXITED);
    action.sa_flags = SA_RESTART;
    sigaction(SIGALRM, &action, NULL);
    if (fork() == 0) {
        usleep(80000);
        kill(child, SIGTERM);
        _exit(0);
    }
    ualarm(30000, 0);
    known = child;
    look("a signal with SA_RESTART", P_PID, child, WEXITED);
    report("the other one", waitid(P_ALL, 0, NULL, WEXITED));
}

// All of the CPU time, in microseconds.
static long long total(const struct rusage *usage) {
    return (usage->ru_utime.tv_sec + usage->ru_stime.tv_sec) * 1000000LL +
           usage->ru_utime.tv_usec + usage->ru_stime.tv_usec;
}

static long long own_time(void) {
    struct rusage own;
    getrusage(RUSAGE_SELF, &own);
    return total(&own);
}

// Uses 30 ms and ends. Between the two looks at it nothing may change, but for one thing: on
// Linux the child is still on its way out, which counts as well. In 67650 tries, also with far
// more processes than CPUs, that was never less than nothing, and never more than 25
// microseconds. CI's machine is slower, so 100 are allowed.
static void usage(void) {
    const long long used = 30000, much = 1000000, on_its_way_out = 100;
    pid_t child = fork();
    if (child == 0) {
        long long end = now_ms() + 2000;
        while (own_time() < used && now_ms() < end) {
        }
        _exit(0);
    }
    struct rusage first, second, children;
    memset(&first, 0, sizeof first);
    memset(&second, 0, sizeof second);
    syscall(SYS_waitid, P_PID, child, NULL, WEXITED | WNOWAIT, &first);
    getrusage(RUSAGE_CHILDREN, &children);
    long long before = total(&children);
    syscall(SYS_waitid, P_PID, child, NULL, WEXITED, &second);
    getrusage(RUSAGE_CHILDREN, &children);
    long long counted = total(&children) - before, more = total(&second) - total(&first);
    check("what it used", total(&first) >= used && total(&first) < much);
    check("the same after taking it", more >= 0 && more <= on_its_way_out);
    check("counted for the parent only when taken", counted >= used && counted < much);
}

int main(void) {
    alarm(20);
    refused();
    ended();
    stopped();
    waiting();
    usage();
    return 0;
}
