// SPDX-License-Identifier: MIT OR Apache-2.0
//
// eventfd(2): a counter behind a descriptor. What reads and writes give, the semaphore, the
// largest value, waiting (a reader for a writer and the other way round, between threads and
// between processes), a signal in between, and what kind of file it is.

#define _GNU_SOURCE
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

static long put(int fd, uint64_t value) {
    return write(fd, &value, sizeof value);
}

// Reads the counter and prints what came.
static void take(const char *what, int fd) {
    uint64_t value = 0;
    long result = read(fd, &value, sizeof value);
    if (result == 8) {
        printf("%s: %llu\n", what, (unsigned long long)value);
        fflush(stdout);
    } else {
        report(what, result);
    }
}

static void events(const char *what, int fd) {
    struct pollfd entry = {.fd = fd, .events = POLLIN | POLLOUT};
    poll(&entry, 1, 0);
    printf("%s: %#x\n", what, (unsigned)entry.revents);
    fflush(stdout);
}

static void values(void) {
    int fd = eventfd(3, EFD_NONBLOCK);
    events("not 0", fd);
    take("the first value", fd);
    events("0", fd);
    take("nothing", fd);
    report("write 5", put(fd, 5));
    report("write 0", put(fd, 0));
    report("write 7", put(fd, 7));
    take("the sum", fd);
    report("write the largest number", put(fd, UINT64_MAX));
    report("write the one before", put(fd, UINT64_MAX - 1));
    events("full", fd);
    report("one more", put(fd, 1));
    report("0 more", put(fd, 0));
    take("all of it", fd);
    char bytes[16] = {0};
    report("read 7 bytes", read(fd, bytes, 7));
    report("write 7 bytes", write(fd, bytes, 7));
    put(fd, 9);
    report("read 16 bytes", read(fd, bytes, 16));
    printf("of which the first is %d\n", bytes[0]);
    put(fd, 9);
    report("read to a bad address", syscall(SYS_read, fd, (void *)8, 8));
    report("write from a bad address", syscall(SYS_write, fd, (void *)8, 8));
    close(fd);

    fd = eventfd(3, EFD_SEMAPHORE | EFD_NONBLOCK);
    take("a semaphore", fd);
    take("again", fd);
    put(fd, 1);
    take("one more came", fd);
    take("the last one", fd);
    take("no more", fd);
    close(fd);
    report("unknown flags", eventfd(0, 0x10));
    fd = syscall(SYS_eventfd, 6);
    take("the old call", fd);
    close(fd);
}

static void kind_of_file(void) {
    int fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    struct stat status;
    fstat(fd, &status);
    printf("mode %o, size %lld\n", (unsigned)status.st_mode, (long long)status.st_size);
    printf("flags %#o, close on exec %d\n", (unsigned)fcntl(fd, F_GETFL), fcntl(fd, F_GETFD));
    char path[32], name[64] = {0};
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    readlink(path, name, sizeof name - 1);
    printf("it is %s\n", name);
    uint64_t value = 0;
    report("lseek", lseek(fd, 5, SEEK_SET));
    report("pread", pread(fd, &value, 8, 0));
    report("pwrite", pwrite(fd, &value, 8, 0));
    report("ftruncate", ftruncate(fd, 0));
    report("fsync", fsync(fd));
    check("mmap refused", mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0) == MAP_FAILED);
    int copy = dup(fd);
    put(copy, 4);
    take("a copy is the same counter", fd);
    close(copy);
    close(fd);
}

static void pause_ms(long ms) {
    struct timespec time = {0, ms * 1000000};
    nanosleep(&time, NULL);
}

static int there, back;

// Answers every number with one that is 1 larger.
static void *answer(void *argument) {
    (void)argument;
    uint64_t value;
    do {
        read(there, &value, 8);
        put(back, value + 1);
    } while (value != 300);
    return NULL;
}

static void waiting(void) {
    there = eventfd(0, 0);
    back = eventfd(0, 0);
    pthread_t thread;
    pthread_create(&thread, NULL, answer, NULL);
    int right = 0;
    for (uint64_t i = 1; i <= 300; i++) {
        uint64_t value;
        put(there, i);
        read(back, &value, 8);
        right += value == i + 1;
    }
    pthread_join(thread, NULL);
    printf("answers between threads: %d\n", right);
    fflush(stdout);

    // A writer waits until there is room.
    put(there, UINT64_MAX - 1);
    pid_t child = fork();
    if (child == 0) {
        _exit(put(there, 5) == 8 ? 0 : 1);
    }
    pause_ms(20);
    int status;
    printf("the writer waits: %d\n", waitpid(child, &status, WNOHANG));
    uint64_t value;
    read(there, &value, 8);
    waitpid(child, &status, 0);
    printf("then it goes on: %d\n", status);
    fflush(stdout);
    take("and wrote", there);
}

static void on_signal(int signal) {
    (void)signal;
}

static void signals(void) {
    struct sigaction action = {.sa_handler = on_signal};
    sigaction(SIGUSR1, &action, NULL);
    pid_t parent = getpid();
    pid_t child = fork();
    if (child == 0) {
        // Until it is seen: the first one may come before the wait.
        for (;;) {
            pause_ms(10);
            kill(parent, SIGUSR1);
        }
    }
    uint64_t value;
    report("a signal while waiting", read(back, &value, 8));
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
}

int main(void) {
    values();
    kind_of_file();
    waiting();
    signals();
    return 0;
}
