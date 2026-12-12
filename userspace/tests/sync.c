// SPDX-License-Identifier: MIT OR Apache-2.0
//
// fsync(2), fdatasync(2), syncfs(2) and sync(2) on the files every system has: a regular file
// and a directory in /tmp (fine, whatever filesystem /tmp is), and files that have no fsync
// operation at all, which Linux refuses with EINVAL: a pipe, /dev/null, /dev/urandom, a file
// and the directory of /proc. Block devices are tested by /checks/blockdev, on the test
// disks.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <unistd.h>

#include "common.h"

int main(void) {
    char directory[] = "/tmp/ochra-sync-XXXXXX";
    check("mkdtemp", mkdtemp(directory) != NULL);
    report("chdir into it", chdir(directory));

    int fd = open("a", O_RDWR | O_CREAT | O_EXCL, 0600);
    check("create a", fd >= 0);
    report("write a", write(fd, "ochra", 5));
    report("fsync a", fsync(fd));
    report("fdatasync a", fdatasync(fd));
    report("syncfs a", syncfs(fd));
    report("close a", close(fd));

    // Read-only is enough: fsync is about the file, not this descriptor's access.
    fd = open("a", O_RDONLY);
    report("fsync a opened read-only", fsync(fd));
    report("close a", close(fd));

    fd = open(".", O_RDONLY | O_DIRECTORY);
    report("fsync the directory", fsync(fd));
    report("close the directory", close(fd));

    int ends[2];
    report("pipe", pipe(ends));
    report("fsync a pipe", fsync(ends[0]));
    report("fdatasync a pipe", fdatasync(ends[1]));
    // syncfs syncs the filesystem the file is on; the pipe's has nothing to do.
    report("syncfs a pipe", syncfs(ends[0]));
    report("close the read end", close(ends[0]));
    report("close the write end", close(ends[1]));

    const char *devices[] = {"/dev/null", "/dev/urandom", "/proc/self/stat", "/proc"};
    for (unsigned i = 0; i < sizeof devices / sizeof *devices; i++) {
        fd = open(devices[i], O_RDONLY);
        printf("%s: ", devices[i]);
        report("fsync", fsync(fd));
        report("close", close(fd));
    }

    report("fsync of a closed descriptor", fsync(fd));
    report("fdatasync of -1", fdatasync(-1));
    report("syncfs of a closed descriptor", syncfs(fd));
    sync();
    printf("sync: returned\n");

    report("unlink a", unlink("a"));
    report("chdir /", chdir("/"));
    report("rmdir the directory", rmdir(directory));
    return 0;
}
