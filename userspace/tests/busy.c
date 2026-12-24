// SPDX-License-Identifier: MIT OR Apache-2.0
//
// ETXTBSY: a program that runs cannot be opened for writing, and a file that is open for
// writing cannot be run. (Its pages are mapped, so a change would reach the running program.)

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

static char path[] = "/tmp/ochra-busy-XXXXXX";

// Copies this program to `path`.
static void copy_self(void) {
    char bytes[65536];
    int from = open("/proc/self/exe", O_RDONLY);
    int to = mkstemp(path);
    long length;
    while ((length = read(from, bytes, sizeof bytes)) > 0) {
        if (write(to, bytes, length) != length) {
            exit(1);
        }
    }
    fchmod(to, 0755);
    close(from);
    close(to);
}

static int ready[2], leave[2];

// Starts the copy; returns when it runs. It ends when `leave` is closed.
static pid_t start(void) {
    pipe(ready);
    pipe(leave);
    pid_t child = fork();
    if (child == 0) {
        dup2(leave[0], 0);
        dup2(ready[1], 3);
        for (int fd = 4; fd < 20; fd++) {
            close(fd);
        }
        execl(path, path, "wait", NULL);
        _exit(errno);
    }
    close(ready[1]);
    close(leave[0]);
    char byte;
    report("it says it runs", read(ready[0], &byte, 1));
    return child;
}

static void stop(pid_t child) {
    close(leave[1]);
    close(ready[0]);
    int status = -1;
    waitpid(child, &status, 0);
    report("it ends with", status);
}

// Opens the file with `flags`, and says how that went.
static void try_open(const char *what, int flags) {
    int fd = open(path, flags);
    report(what, fd < 0 ? -1 : 0);
    if (fd >= 0) {
        close(fd);
    }
}

int main(int argc, char **argv) {
    char byte = 0;
    if (argc > 1 && strcmp(argv[1], "wait") == 0) {
        write(3, &byte, 1);
        read(0, &byte, 1);
        return 7;
    }
    copy_self();
    pid_t child = start();
    try_open("open it for reading", O_RDONLY);
    try_open("for writing", O_WRONLY);
    try_open("for both", O_RDWR);
    try_open("for appending", O_WRONLY | O_APPEND);
    try_open("with O_TRUNC", O_WRONLY | O_TRUNC);
    report("truncate it", truncate(path, 0));
    report("chmod it", chmod(path, 0700));
    struct stat info;
    stat(path, &info);
    check("it is as long as before", info.st_size > 1000);
    // A process that forks shares the program with its child.
    stop(child);
    try_open("open it for writing when the program has ended", O_WRONLY);

    int fd = open(path, O_RDWR);
    child = fork();
    if (child == 0) {
        close(fd);
        execl(path, path, "wait", NULL);
        _exit(errno);
    }
    int status = -1;
    waitpid(child, &status, 0);
    report("run it while it is open for writing: errno", WEXITSTATUS(status));
    close(fd);

    // A new file with the same name is another file.
    child = start();
    unlink(path);
    fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0755);
    check("a new file in its place can be written", write(fd, "x", 1) == 1);
    close(fd);
    stop(child);
    unlink(path);
    return 0;
}
