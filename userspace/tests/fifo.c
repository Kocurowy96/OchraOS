// SPDX-License-Identifier: MIT OR Apache-2.0
//
// FIFOs (fifo(7)): who waits for whom when they are opened, what the other side sees. And the
// size of a pipe (F_SETPIPE_SZ), and how much is in it (FIONREAD).

#define _GNU_SOURCE
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

static short events_of(int fd) {
    struct pollfd entry = {.fd = fd, .events = POLLIN | POLLOUT};
    poll(&entry, 1, 0);
    return entry.revents;
}

static void nodes(void) {
    struct stat s;
    report("mkfifo", mkfifo("fifo", 0640));
    report("mkfifo again", mkfifo("fifo", 0640));
    stat("fifo", &s);
    check("a FIFO", S_ISFIFO(s.st_mode) && (s.st_mode & 0777) == 0640 && s.st_size == 0);
    report("a socket's name", mknod("socket", S_IFSOCK | 0600, 0));
    stat("socket", &s);
    check("a socket", S_ISSOCK(s.st_mode));
    report("open it", open("socket", O_RDWR));
    report("a directory", mknod("directory", S_IFDIR | 0700, 0));
    report("a link", mknod("link", S_IFLNK | 0700, 0));
}

static void without_waiting(void) {
    char byte;
    report("a writer without a reader", open("fifo", O_WRONLY | O_NONBLOCK));
    int reader = open("fifo", O_RDONLY | O_NONBLOCK);
    check("a reader without a writer", reader >= 0);
    report("reads the end", read(reader, &byte, 1));
    report("not hung up yet", events_of(reader));
    int writer = open("fifo", O_WRONLY | O_NONBLOCK);
    check("now a writer can come", writer >= 0);
    report("nothing yet", read(reader, &byte, 1));
    report("write", write(writer, "ab", 2));
    report("readable", events_of(reader));
    report("read", read(reader, &byte, 1));
    // What is left stays when the writer goes.
    close(writer);
    report("the rest", read(reader, &byte, 1));
    report("hung up", events_of(reader));
    report("the end", read(reader, &byte, 1));
    close(reader);

    // Both sides at once: never waits, never ends.
    int both = open("fifo", O_RDWR | O_NONBLOCK);
    report("write to itself", write(both, "xyz", 3));
    int waiting = 0;
    report("FIONREAD", ioctl(both, FIONREAD, &waiting));
    report("in the pipe", waiting);
    close(both);
    // With the last user the contents are gone.
    reader = open("fifo", O_RDONLY | O_NONBLOCK);
    report("nothing left", read(reader, &byte, 1));
    close(reader);
}

static void waiting(void) {
    // The reader waits until the child writes; and the child until somebody reads.
    for (int round = 0; round < 3; round++) {
        pid_t child = fork();
        if (child == 0) {
            usleep(round * 20000);
            int writer = open("fifo", O_WRONLY);
            write(writer, "from the child", 14);
            _exit(0);
        }
        usleep(20000);
        int reader = open("fifo", O_RDONLY);
        char text[32] = "";
        int length = 0;
        ssize_t count;
        while ((count = read(reader, text + length, sizeof text - length)) > 0) {
            length += count;
        }
        printf("round %d: %d \"%s\"\n", round, length, text);
        fflush(stdout);
        close(reader);
        waitpid(child, NULL, 0);
    }
}

static void on_signal(int number) {
    (void)number;
}

static void interrupted(void) {
    struct sigaction action = {.sa_handler = on_signal};
    sigaction(SIGUSR1, &action, NULL);
    pid_t child = fork();
    if (child == 0) {
        // The writer waits; the signal ends it.
        int writer = open("fifo", O_WRONLY);
        _exit(writer == -1 ? errno : 0);
    }
    usleep(50000);
    kill(child, SIGUSR1);
    int status;
    waitpid(child, &status, 0);
    report("a signal while opening", WEXITSTATUS(status));
    // The one who gave up counts no more.
    report("nobody writes", open("fifo", O_WRONLY | O_NONBLOCK));
}

static void sizes(void) {
    int ends[2];
    pipe2(ends, O_NONBLOCK);
    report("a pipe holds", fcntl(ends[0], F_GETPIPE_SZ));
    report("made smaller", fcntl(ends[1], F_SETPIPE_SZ, 5000));
    report("in whole pages", fcntl(ends[0], F_GETPIPE_SZ));
    static char bytes[100000];
    report("filled", write(ends[1], bytes, sizeof bytes));
    report("too full to shrink", fcntl(ends[1], F_SETPIPE_SZ, 4096));
    report("made larger", fcntl(ends[1], F_SETPIPE_SZ, 65536));
    report("room again", write(ends[1], bytes, sizeof bytes));
    int waiting = 0;
    ioctl(ends[0], FIONREAD, &waiting);
    report("FIONREAD", waiting);
    report("size of a file", fcntl(open("/dev/null", O_RDONLY), F_GETPIPE_SZ));
    close(ends[0]);
    close(ends[1]);
}

int main(void) {
    char name[] = "/tmp/fifo-XXXXXX";
    char *directory = mkdtemp(name);
    chdir(directory);
    nodes();
    without_waiting();
    waiting();
    interrupted();
    sizes();
    unlink("fifo");
    unlink("socket");
    chdir("/");
    report("rmdir", rmdir(directory));
    return 0;
}
