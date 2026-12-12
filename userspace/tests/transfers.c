// SPDX-License-Identifier: MIT OR Apache-2.0
//
// read(2), write(2), pread(2) and pwrite(2) larger than the kernel copies at once (64 KiB on
// OchraOS): a file and /dev/zero give every byte asked for in one call, as on Linux; a pipe
// gives what it holds, without waiting for more.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "common.h"

#define SIZE 200000

static unsigned char data[SIZE], back[SIZE + 100000];

// The byte at `offset` of the file; never the same for long, so a misplaced piece shows.
static unsigned char at(long offset) {
    return (unsigned char)(offset * 7 + offset / 251);
}

static int file_holds(const unsigned char *bytes, long length, long offset) {
    for (long i = 0; i < length; i++) {
        if (bytes[i] != at(offset + i)) {
            return 0;
        }
    }
    return 1;
}

int main(void) {
    char directory[] = "/tmp/ochra-transfers-XXXXXX";
    check("mkdtemp", mkdtemp(directory) != NULL);
    report("chdir into it", chdir(directory));

    for (long i = 0; i < SIZE; i++) {
        data[i] = at(i);
    }
    int fd = open("a", O_RDWR | O_CREAT | O_EXCL, 0600);
    check("create a", fd >= 0);
    report("write 200000", write(fd, data, SIZE));
    report("lseek to 0", lseek(fd, 0, SEEK_SET));
    report("read 300000", read(fd, back, sizeof back));
    check("the bytes read", file_holds(back, SIZE, 0));
    report("pread 150000 at 7", pread(fd, back, 150000, 7));
    check("the bytes pread", file_holds(back, 150000, 7));
    // A pwrite past the end: the file grows, and the gap reads as zeros.
    report("pwrite 100000 at 250000", pwrite(fd, data + 1000, 100000, 250000));
    report("pread 120000 at 240000", pread(fd, back, 120000, 240000));
    int zeros = 1;
    for (long i = 0; i < 10000; i++) {
        zeros &= back[i] == 0;
    }
    check("the gap is zeros", zeros);
    check("the bytes pwritten", file_holds(back + 10000, 100000, 1000));
    report("close a", close(fd));
    report("unlink a", unlink("a"));

    fd = open("/dev/zero", O_RDONLY);
    memset(back, 1, sizeof back);
    report("read 300000 from /dev/zero", read(fd, back, sizeof back));
    int all_zero = 1;
    for (size_t i = 0; i < sizeof back; i++) {
        all_zero &= back[i] == 0;
    }
    check("all zeros", all_zero);
    report("close /dev/zero", close(fd));

    // A full pipe (64 KiB on Linux by default): a larger read takes all of it and returns.
    int ends[2];
    report("pipe", pipe(ends));
    report("fill it", write(ends[1], data, 65536));
    report("read 200000 from it", read(ends[0], back, 200000));
    check("the bytes from the pipe", file_holds(back, 65536, 0));
    report("close the write end", close(ends[1]));
    report("read at its end", read(ends[0], back, 200000));
    report("close the read end", close(ends[0]));

    report("chdir /", chdir("/"));
    report("rmdir the directory", rmdir(directory));
    return 0;
}
