// SPDX-License-Identifier: MIT OR Apache-2.0
//
// No number that a program can see is an address in the kernel's memory: one of every kind of
// descriptor, in all of stat(2) and statx(2) and in the names of /proc/self/fd, and everything
// that can be read in /proc.
//
// An address tells an attacker where the kernel keeps its things. It also is a bad name for
// something: it comes back once the memory is used again.

#define _GNU_SOURCE
#include <dirent.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <unistd.h>

#include "common.h"

// The upper half of the addresses is the kernel's. The very last page is none, as no pointer
// leads there: these are small negative numbers, such as "no limit" (-1).
static int is_kernel_address(uint64_t number) {
    return number >= 0xffff800000000000 && number < -4096ULL;
}

static int words, numbers, files;

// Everything in a structure, whatever the fields are called.
static int words_are_clean(const void *data, size_t size) {
    uint64_t word;
    for (size_t at = 0; at + sizeof word <= size; at += sizeof word) {
        memcpy(&word, (const char *)data + at, sizeof word);
        words++;
        if (is_kernel_address(word)) {
            printf("  %#lx at byte %zu\n", word, at);
            return 0;
        }
    }
    return 1;
}

static int is_digit(char c) {
    return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
}

// Every number in a text, read as a decimal and as a hexadecimal one.
static int text_is_clean(const char *text, const char *where) {
    for (const char *at = text; *at != '\0';) {
        size_t length = 0;
        while (is_digit(at[length])) {
            length++;
        }
        if (length == 0) {
            at++;
            continue;
        }
        numbers++;
        char digits[24] = "";
        memcpy(digits, at, length < sizeof digits ? length : 0);
        char *end;
        uint64_t decimal = strtoull(digits, &end, 10);
        int is_decimal = *end == '\0';
        // Shorter ones cannot be that large, and longer ones are something else.
        if ((length == 20 && is_decimal && is_kernel_address(decimal)) ||
            (length == 16 && is_kernel_address(strtoull(digits, NULL, 16)))) {
            printf("  %s in %s\n", digits, where);
            return 0;
        }
        at += length;
    }
    return 1;
}

static int is_clean(int fd) {
    struct stat status;
    struct statx more;
    char path[64], name[256] = "";
    memset(&status, 0, sizeof status);
    memset(&more, 0, sizeof more);
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    if (fd < 0 || fstat(fd, &status) < 0 ||
        syscall(SYS_statx, fd, "", AT_EMPTY_PATH, STATX_BASIC_STATS | STATX_BTIME, &more) < 0 ||
        readlink(path, name, sizeof name - 1) <= 0) {
        printf("  errno %d\n", errno);
        return 0;
    }
    int clean = words_are_clean(&status, sizeof status) & words_are_clean(&more, sizeof more) &
                text_is_clean(name, path);
    // The link is a file as well.
    return lstat(path, &status) == 0 && words_are_clean(&status, sizeof status) && clean;
}

static void look_at(const char *kind, int fd) {
    check(kind, is_clean(fd));
}

// These are lists of addresses on Linux, and the machine's settings decide who may see them.
static int is_left_out(const char *name) {
    return strcmp(name, "kallsyms") == 0 || strcmp(name, "modules") == 0 ||
           strcmp(name, "kmsg") == 0;
}

// Linux's page for old programs, at the same place on every machine.
static void forget_vsyscall(char *text) {
    char *name = strstr(text, "[vsyscall]");
    while (name != NULL && name >= text && *name != '\n') {
        *name-- = ' ';
    }
}

static int directory_is_clean(const char *directory) {
    static char text[1 << 18];
    DIR *list = opendir(directory);
    if (list == NULL) {
        return 0;
    }
    int clean = 1;
    struct dirent *entry;
    while ((entry = readdir(list)) != NULL) {
        char path[512];
        struct stat status;
        snprintf(path, sizeof path, "%s/%s", directory, entry->d_name);
        clean &= !is_kernel_address(entry->d_ino);
        // Other processes come and go meanwhile.
        if (lstat(path, &status) < 0) {
            continue;
        }
        clean &= words_are_clean(&status, sizeof status);
        int fd = S_ISREG(status.st_mode) && !is_left_out(entry->d_name)
                     ? open(path, O_RDONLY | O_NONBLOCK)
                     : -1;
        if (fd < 0) {
            continue;
        }
        size_t length = 0;
        ssize_t more;
        while (length < sizeof text - 1 &&
               (more = read(fd, text + length, sizeof text - 1 - length)) > 0) {
            length += more;
        }
        close(fd);
        files += length > 0;
        // Some are no text: then the words count (`auxv`), and the zeros end no string.
        clean &= memchr(text, '\0', length) == NULL || words_are_clean(text, length);
        for (size_t at = 0; at < length; at++) {
            text[at] = text[at] == '\0' ? ' ' : text[at];
        }
        text[length] = '\0';
        forget_vsyscall(text);
        clean &= text_is_clean(text, path);
    }
    closedir(list);
    return clean;
}

int main(void) {
    int pipes[2];
    if (pipe(pipes) < 0) {
        return 1;
    }
    look_at("a pipe, to read", pipes[0]);
    look_at("a pipe, to write", pipes[1]);
    int sockets[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sockets) < 0) {
        return 1;
    }
    look_at("a socket", sockets[0]);
    look_at("the other end", sockets[1]);
    look_at("an eventfd", eventfd(0, 0));
    look_at("a timerfd", timerfd_create(CLOCK_MONOTONIC, 0));
    look_at("an epoll", epoll_create1(0));
    look_at("a pidfd", syscall(SYS_pidfd_open, getpid(), 0));
    int terminal = posix_openpt(O_RDWR | O_NOCTTY);
    look_at("a terminal, its master", terminal);
    grantpt(terminal);
    unlockpt(terminal);
    look_at("a terminal", open(ptsname(terminal), O_RDWR | O_NOCTTY));

    char path[] = "/tmp/addresses-XXXXXX", fifo[sizeof path + 5];
    int file = mkstemp(path);
    look_at("a file", file);
    snprintf(fifo, sizeof fifo, "%s-fifo", path);
    mkfifo(fifo, 0600);
    look_at("a FIFO", open(fifo, O_RDWR));
    look_at("a place and no more", open(path, O_PATH));
    unlink(path);
    unlink(fifo);
    look_at("a removed file", file);
    look_at("a directory", open("/", O_RDONLY | O_DIRECTORY));
    look_at("/dev/null", open("/dev/null", O_RDONLY));
    look_at("a file of /proc", open("/proc/self/stat", O_RDONLY));
    check("these were numbers to look at", words > 500 && numbers > 10);

    char task[64];
    snprintf(task, sizeof task, "/proc/self/task/%d", getpid());
    numbers = 0;
    check("the files of /proc", directory_is_clean("/proc"));
    check("those of this process", directory_is_clean("/proc/self"));
    check("of its thread", directory_is_clean(task));
    check("its descriptors", directory_is_clean("/proc/self/fd"));
    check("these were files to look at", files > 20 && numbers > 200);
    return 0;
}
