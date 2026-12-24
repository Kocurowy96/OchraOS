// SPDX-License-Identifier: MIT OR Apache-2.0
//
// How much CPU time a process has used, from every place that tells: getrusage(2), times(2),
// wait4(2), clock_gettime(2) and /proc/self/stat.

#define _GNU_SOURCE
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/sysinfo.h>
#include <sys/times.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

static long milliseconds(struct timeval t) {
    return t.tv_sec * 1000 + t.tv_usec / 1000;
}

static long total(const struct rusage *usage) {
    return milliseconds(usage->ru_utime) + milliseconds(usage->ru_stime);
}

static long clock_now(clockid_t clock) {
    struct timespec t;
    if (clock_gettime(clock, &t) != 0) {
        return -1;
    }
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static long own(void) {
    return clock_now(CLOCK_PROCESS_CPUTIME_ID);
}

// Counts for so long, almost all of it in user mode.
static void burn(long wanted) {
    long end = own() + wanted;
    while (own() < end) {
        for (volatile int i = 0; i < 1000000; i++) {
        }
    }
}

static int about(long value, long wanted) {
    return value >= wanted - 20 && value <= wanted + 60;
}

// The same with a tolerance for rounding: some of these numbers are in ticks of 10 ms.
static int between(long value, long least, long most) {
    return value >= least - 20 && value <= most + 20;
}

// Fields 14 to 17 of /proc/self/stat: utime, stime, cutime and cstime, in ticks of 10 ms.
static void from_proc(long times[4]) {
    char line[1024] = "";
    FILE *file = fopen("/proc/self/stat", "r");
    fread(line, 1, sizeof line - 1, file);
    fclose(file);
    char *rest = strrchr(line, ')') + 1;
    sscanf(rest, " %*c %*d %*d %*d %*d %*d %*u %*u %*u %*u %*u %ld %ld %ld %ld", &times[0],
           &times[1], &times[2], &times[3]);
}

int main(void) {
    struct rusage usage, before;
    long start = own();
    check("little at the start", start >= 0 && start < 50);
    usleep(100000);
    check("sleeping takes none", own() - start < 50);
    burn(200);
    report("getrusage", getrusage(RUSAGE_SELF, &usage));
    long used = own();
    check("the same as the clock", about(total(&usage), used));
    check("in user mode", milliseconds(usage.ru_utime) >= 100);
    check("the thread's clock", about(clock_now(CLOCK_THREAD_CPUTIME_ID), used));
    long proc[4];
    from_proc(proc);
    check("/proc/self/stat", about((proc[0] + proc[1]) * 10, used));

    struct tms ticks;
    clock_t first = times(&ticks);
    check("times", about((ticks.tms_utime + ticks.tms_stime) * 10, used));
    check("no children yet", ticks.tms_cutime == 0 && ticks.tms_cstime == 0);
    usleep(50000);
    check("times goes on", times(NULL) - first >= 4);

    getrusage(RUSAGE_SELF, &before);
    size_t size = 400 * 4096;
    char *memory = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    madvise(memory, size, MADV_NOHUGEPAGE);
    for (size_t at = 0; at < size; at += 4096) {
        memory[at] = 1;
    }
    getrusage(RUSAGE_SELF, &usage);
    check("page faults", usage.ru_minflt - before.ru_minflt >= 400 &&
                             usage.ru_minflt - before.ru_minflt < 500);
    // Linux counts it roughly, and with what this process was before it became this program.
    check("memory", usage.ru_maxrss >= 1200);
    munmap(memory, size);
    getrusage(RUSAGE_SELF, &usage);
    check("the most, not what is left", usage.ru_maxrss >= 1200);
    before = usage;
    for (int i = 0; i < 5; i++) {
        usleep(1000);
    }
    getrusage(RUSAGE_SELF, &usage);
    check("waits", usage.ru_nvcsw - before.ru_nvcsw >= 5 && usage.ru_nvcsw - before.ru_nvcsw < 50);

    // A child that has a child: it counts once it was waited for. They run one after the other,
    // so together they cannot have used more than the time that went by.
    long before_child = clock_now(CLOCK_MONOTONIC);
    pid_t child = fork();
    if (child == 0) {
        check("a child starts at 0", own() < 50);
        if (fork() == 0) {
            burn(100);
            _exit(0);
        }
        wait(NULL);
        burn(100);
        _exit(0);
    }
    clockid_t clock;
    check("a clock of the child", clock_getcpuclockid(child, &clock) == 0);
    usleep(50000);
    check("can be read", clock_now(clock) >= 0);
    getrusage(RUSAGE_CHILDREN, &usage);
    report("not waited for", total(&usage));
    int status;
    memset(&usage, 0xff, sizeof usage);
    check("wait4", wait4(child, &status, 0, &usage) == child);
    long passed = clock_now(CLOCK_MONOTONIC) - before_child;
    check("tells of both", between(total(&usage), 200, passed));
    report("the end was good", status);
    getrusage(RUSAGE_CHILDREN, &usage);
    check("RUSAGE_CHILDREN", between(total(&usage), 200, passed));
    times(&ticks);
    check("times too", between((ticks.tms_cutime + ticks.tms_cstime) * 10, 200, passed));
    from_proc(proc);
    check("and /proc", between((proc[2] + proc[3]) * 10, 200, passed));
    check("the clock is gone", clock_now(clock) == -1);
    report("nobody's clock", clock_getcpuclockid(0x0fffffff, &clock) != 0);
    report("getrusage of others", getrusage(5, &usage));

    struct sysinfo info;
    report("sysinfo", sysinfo(&info));
    check("uptime", (long)info.uptime >= clock_now(CLOCK_MONOTONIC) / 1000);
    check("memory", info.totalram > 0 && info.freeram > 0 && info.freeram < info.totalram);
    check("in units", info.mem_unit >= 1);
    check("processes", info.procs >= 1);
    double up = 0, idle = 0;
    FILE *file = fopen("/proc/uptime", "r");
    fscanf(file, "%lf %lf", &up, &idle);
    fclose(file);
    check("idle time", up > 0 && idle > 0 && idle <= (up + 1) * sysconf(_SC_NPROCESSORS_CONF));
    return 0;
}
