// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Resource limits (getrlimit(2)): setting and inheriting them, and the two that matter most:
// how many descriptors a process may have, and how large a file it may make.

#define _GNU_SOURCE
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

static void setting(void) {
    struct rlimit limit, old;
    report("every limit", getrlimit(RLIMIT_NOFILE, &limit));
    check("soft is not above hard", limit.rlim_cur <= limit.rlim_max);
    for (int resource = 0; resource < 16; resource++) {
        if (getrlimit(resource, &limit) != 0 || limit.rlim_cur > limit.rlim_max) {
            report("a bad limit", resource);
        }
    }
    report("one too many", getrlimit(16, &limit));
    getrlimit(RLIMIT_CORE, &limit);
    limit.rlim_cur = 0;
    report("set the core size", setrlimit(RLIMIT_CORE, &limit));
    limit = (struct rlimit){2, 1};
    report("soft above hard", setrlimit(RLIMIT_CORE, &limit));
    limit = (struct rlimit){1 << 20, RLIM_INFINITY};
    report("too many descriptors", setrlimit(RLIMIT_NOFILE, &limit));

    limit = (struct rlimit){100, 200};
    report("prlimit sets and gets", prlimit(0, RLIMIT_MSGQUEUE, &limit, NULL));
    report("in one call", prlimit(getpid(), RLIMIT_MSGQUEUE, &limit, &old));
    report("the old soft one", old.rlim_cur);
    report("the old hard one", old.rlim_max);
    report("of nobody", prlimit(0x3fffffff, RLIMIT_MSGQUEUE, NULL, &old));
    report("a bad address", prlimit(0, RLIMIT_MSGQUEUE, NULL, (void *)8));

    pid_t child = fork();
    if (child == 0) {
        getrlimit(RLIMIT_MSGQUEUE, &limit);
        _exit(limit.rlim_cur == 100 && limit.rlim_max == 200 ? 0 : 1);
    }
    int status = -1;
    waitpid(child, &status, 0);
    check("a child has the same", status == 0);
}

static void descriptors(void) {
    struct rlimit limit, kept;
    getrlimit(RLIMIT_NOFILE, &kept);
    // Everything from 3 on is free here.
    int high = dup2(0, 20);
    limit = (struct rlimit){10, kept.rlim_max};
    report("ten descriptors", setrlimit(RLIMIT_NOFILE, &limit));
    int last = -1, fd;
    while ((fd = dup(0)) >= 0) {
        last = fd;
    }
    report("no more", -1);
    report("the last one", last);
    report("dup2 to the limit", dup2(0, 10));
    report("F_DUPFD from the limit", fcntl(0, F_DUPFD, 10));
    int ends[2];
    report("pipe", pipe(ends));
    close(last);
    report("pipe with room for one end", pipe(ends));
    report("the one is free again", dup(0) == last);
    report("one above the limit stays", fcntl(high, F_GETFD));
    struct pollfd entries[11] = {0};
    for (int i = 0; i < 11; i++) {
        entries[i].fd = -1;
    }
    report("poll of ten", poll(entries, 10, 0));
    report("poll of eleven", poll(entries, 11, 0));
    for (fd = 3; fd <= 20; fd++) {
        close(fd);
    }
    setrlimit(RLIMIT_NOFILE, &kept);
    limit = (struct rlimit){2000, kept.rlim_max};
    report("two thousand", setrlimit(RLIMIT_NOFILE, &limit));
    report("a high one", dup2(0, 1999));
    report("copied by fork", fcntl(1999, F_GETFD));
    close(1999);
    setrlimit(RLIMIT_NOFILE, &kept);
}

static volatile int signals;

static void on_signal(int number) {
    signals += number == SIGXFSZ;
}

static void file_size(void) {
    char name[] = "/tmp/limits-XXXXXX";
    int fd = mkstemp(name);
    static char bytes[200000];
    struct rlimit limit;
    getrlimit(RLIMIT_FSIZE, &limit);
    limit.rlim_cur = 70000;
    report("files of 70000 bytes", setrlimit(RLIMIT_FSIZE, &limit));
    signal(SIGXFSZ, on_signal);
    report("written up to there", write(fd, bytes, sizeof bytes));
    report("without a signal", signals);
    report("not a byte more", write(fd, bytes, 1));
    report("with one", signals);
    report("inside it", pwrite(fd, bytes, 10, 69995));
    report("far behind it", pwrite(fd, bytes, 10, 100000));
    report("ftruncate past it", ftruncate(fd, 70001));
    report("ftruncate to it", ftruncate(fd, 70000));
    report("signals", signals);
    report("a pipe has no such limit", write(1, "", 0));
    pid_t child = fork();
    if (child == 0) {
        signal(SIGXFSZ, SIG_DFL);
        lseek(fd, 0, SEEK_END);
        write(fd, "x", 1);
        _exit(0);
    }
    int status = 0;
    waitpid(child, &status, 0);
    report("without a handler", WIFSIGNALED(status) ? WTERMSIG(status) : 0);
    close(fd);
    unlink(name);
}

int main(void) {
    setting();
    descriptors();
    file_size();
    return 0;
}
