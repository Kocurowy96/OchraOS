// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Settings of a process: prctl(2), nice values, what the scheduler tells; and how a
// filesystem without extended attributes answers (/proc is one everywhere).

#define _GNU_SOURCE
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <unistd.h>

#include "common.h"

static void name(void) {
    char text[17] = "";
    report("PR_SET_NAME", prctl(PR_SET_NAME, "a rather long name"));
    prctl(PR_GET_NAME, text);
    printf("cut: \"%s\"\n", text);
    char comm[32] = "";
    int fd = open("/proc/self/comm", O_RDWR);
    read(fd, comm, sizeof comm - 1);
    printf("comm: \"%s\"\n", comm);
    report("written", write(fd, "other", 5));
    close(fd);
    prctl(PR_GET_NAME, text);
    printf("changed: \"%s\"\n", text);
    fflush(stdout);
    report("a bad address", prctl(PR_SET_NAME, 8));
}

// A name with the end of a line in it must not add lines to the files that hold it.
static void name_of_two_lines(void) {
    prctl(PR_SET_NAME, "a\nUid:\t0\\\x1b[2K");
    char text[256] = "";
    int fd = open("/proc/self/status", O_RDONLY);
    read(fd, text, sizeof text - 1);
    close(fd);
    *strstr(text, "Umask:") = 0;
    printf("status: ");
    // The shell that shows this would obey ESC.
    for (char *c = text; *c; c++) {
        printf(*c < ' ' ? "<%d>" : "%c", *c);
    }
    printf("\n");
}

static int ends[2];

static void parent_death(void) {
    int signal_number = -1;
    // Whoever started this program may have set one.
    prctl(PR_SET_PDEATHSIG, 0);
    prctl(PR_GET_PDEATHSIG, &signal_number);
    report("PR_GET_PDEATHSIG", signal_number);
    report("signal 65", prctl(PR_SET_PDEATHSIG, 65));
    pipe(ends);
    pid_t child = fork();
    if (child == 0) {
        sigset_t set;
        sigemptyset(&set);
        sigaddset(&set, SIGUSR1);
        sigprocmask(SIG_BLOCK, &set, NULL);
        if (fork() == 0) {
            // The grandchild hears of the end of the child.
            prctl(PR_SET_PDEATHSIG, SIGUSR1);
            prctl(PR_GET_PDEATHSIG, &signal_number);
            write(ends[1], &signal_number, sizeof signal_number);
            int pending = 0;
            for (int i = 0; i < 200 && !pending; i++) {
                usleep(10000);
                sigpending(&set);
                pending = sigismember(&set, SIGUSR1);
            }
            write(ends[1], &pending, sizeof pending);
            _exit(0);
        }
        int ready;
        read(ends[0], &ready, sizeof ready);
        _exit(ready);
    }
    int status = 0, heard = -1;
    waitpid(child, &status, 0);
    report("set", WEXITSTATUS(status));
    read(ends[0], &heard, sizeof heard);
    report("heard of it", heard);
}

static void rights(void) {
    report("dumpable", prctl(PR_GET_DUMPABLE));
    report("not any more", prctl(PR_SET_DUMPABLE, 0));
    report("dumpable", prctl(PR_GET_DUMPABLE));
    report("2 is not for programs", prctl(PR_SET_DUMPABLE, 2));
    prctl(PR_SET_DUMPABLE, 1);
    report("0 is no choice", prctl(PR_SET_NO_NEW_PRIVS, 0, 0, 0, 0));
    pid_t child = fork();
    if (child == 0) {
        report("set", prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0));
        if (fork() == 0) {
            report("inherited", prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0));
            _exit(0);
        }
        wait(NULL);
        _exit(0);
    }
    waitpid(child, NULL, 0);
    report("no such option", prctl(0x7ffffff0, 0, 0, 0, 0));
}

static void niceness(void) {
    errno = 0;
    int base = getpriority(PRIO_PROCESS, 0);
    report("getpriority", errno);
    report("nicer", setpriority(PRIO_PROCESS, 0, base + 3));
    report("by", getpriority(PRIO_PROCESS, 0) - base);
    pid_t child = fork();
    if (child == 0) {
        report("inherited", getpriority(PRIO_PROCESS, 0) - base);
        setpriority(PRIO_PROCESS, 0, 100);
        report("at most", getpriority(PRIO_PROCESS, 0));
        _exit(0);
    }
    waitpid(child, NULL, 0);
    report("of nobody", getpriority(PRIO_PROCESS, 0x3fffffff));
    report("of what", getpriority(3, 0));
}

static void scheduler(void) {
    cpu_set_t set;
    CPU_ZERO(&set);
    long size = syscall(SYS_sched_getaffinity, 0, sizeof set, &set);
    check("sched_getaffinity", size > 0 && size % 8 == 0);
    check("some CPUs", CPU_COUNT(&set) >= 1);
    report("too small", syscall(SYS_sched_getaffinity, 0, 0, &set));
    report("not whole words", syscall(SYS_sched_getaffinity, 0, 1023, &set));
    report("of nobody", syscall(SYS_sched_getaffinity, 0x3fffffff, sizeof set, &set));
    // The C library here refuses these two itself, for what POSIX says about threads.
    struct sched_param param = {.sched_priority = 5};
    report("sched_getscheduler", syscall(SYS_sched_getscheduler, 0));
    report("sched_getparam", syscall(SYS_sched_getparam, 0, &param));
    report("priority", param.sched_priority);
    report("highest", sched_get_priority_max(SCHED_FIFO));
    report("lowest", sched_get_priority_min(SCHED_RR));
    report("of the normal policy", sched_get_priority_max(SCHED_OTHER));
    report("of no policy", sched_get_priority_max(99));
}

static void attributes(void) {
    char value[16];
    int fd = open("/proc/version", O_RDONLY);
    report("getxattr", getxattr("/proc/version", "user.name", value, sizeof value));
    report("fgetxattr", fgetxattr(fd, "user.name", value, sizeof value));
    report("no such file", getxattr("/proc/missing", "user.name", value, sizeof value));
    report("no name", getxattr("/proc/version", "", value, sizeof value));
    report("a bad descriptor", flistxattr(-1, value, sizeof value));
    report("list of nothing", listxattr("/proc/missing", value, sizeof value));
    close(fd);
}

int main(void) {
    name();
    name_of_two_lines();
    parent_death();
    rights();
    niceness();
    scheduler();
    attributes();
    return 0;
}
