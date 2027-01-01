// SPDX-License-Identifier: MIT OR Apache-2.0
//
// mremap(2): longer and shorter, in place and somewhere else (MREMAP_MAYMOVE, MREMAP_FIXED,
// MREMAP_DONTUNMAP), of anonymous memory, files and shared memory; what is mapped where
// afterwards; copy-on-write across it; realloc(3) of large blocks; and the errors.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "faults.h"

#define ANONYMOUS (MAP_PRIVATE | MAP_ANONYMOUS)

#ifndef MREMAP_DONTUNMAP
#define MREMAP_DONTUNMAP 4
#endif

// The C library's `mremap` checks some arguments itself.
static void *remap(void *old, long old_size, long new_size, int flags, void *new) {
    return (void *)syscall(SYS_mremap, old, old_size, new_size, flags, new);
}

// `pages` pages in the middle of free space of `room` pages: page n is full of 'a' + n.
static unsigned char *make(long pages, long room) {
    unsigned char *area = mmap(NULL, (room + 2) * PAGE, READ_WRITE, ANONYMOUS, -1, 0);
    munmap(area, (room + 2) * PAGE);
    area = mmap(area + PAGE, pages * PAGE, READ_WRITE, ANONYMOUS | MAP_FIXED, -1, 0);
    for (long page = 0; page < pages; page++) {
        memset(area + page * PAGE, 'a' + page, PAGE);
    }
    return area;
}

static int holds(const unsigned char *area, long pages) {
    int ok = 1;
    for (long page = 0; page < pages; page++) {
        ok = ok && all(area + page * PAGE, PAGE, 'a' + page);
    }
    return ok;
}

static void in_place(void) {
    unsigned char *area = make(4, 12);
    check("shorter, in place", remap(area, 4 * PAGE, 2 * PAGE, 0, NULL) == area);
    touch("what was cut off", area + 2 * PAGE, 'r');
    check("longer, in place", remap(area, 2 * PAGE, 6 * PAGE, 0, NULL) == area);
    check("the rest is there, the new part is zero",
          holds(area, 2) && all(area + 2 * PAGE, 4 * PAGE, 0));
    check("as long as it is", remap(area, 6 * PAGE, 6 * PAGE, 0, NULL) == area);
    check("lengths are rounded up", remap(area, 5 * PAGE + 1, 6 * PAGE - 5, 0, NULL) == area);

    // Something is in the way.
    unsigned char *wall = mmap(area + 6 * PAGE, PAGE, PROT_READ, ANONYMOUS | MAP_FIXED, -1, 0);
    report("longer, with a wall behind it", (long)remap(area, 6 * PAGE, 7 * PAGE, 0, NULL));
    // Only a part of it: the rest of the mapping is in the way too.
    report("a part of it longer", (long)remap(area, PAGE, 2 * PAGE, 0, NULL));
    unsigned char *moved = remap(area, 6 * PAGE, 8 * PAGE, MREMAP_MAYMOVE, NULL);
    check("with MREMAP_MAYMOVE it moves", moved != MAP_FAILED && moved != area);
    check("with its pages", holds(moved, 2) && all(moved + 2 * PAGE, 6 * PAGE, 0));
    touch("the old place", area, 'r');
    touch("the wall", wall, 'r');
    munmap(moved, 8 * PAGE);
    munmap(wall, PAGE);
}

static void to_an_address(void) {
    unsigned char *area = make(4, 4);
    unsigned char *target = make(6, 14);
    unsigned char *moved = remap(area, 4 * PAGE, 4 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, target + PAGE);
    check("MREMAP_FIXED moves to the address", moved == target + PAGE);
    check("with its pages", holds(moved, 4));
    report("what is before it stays", target[0]);
    report("behind it, too", target[5 * PAGE]);
    touch("the old place", area, 'r');

    // The middle of a mapping, shorter and longer on the way.
    unsigned char *other = make(1, 4);
    moved = remap(target + 2 * PAGE, 2 * PAGE, PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, other);
    check("a part, shorter on the way", moved == other && all(other, PAGE, 'b'));
    touch("the page cut off", target + 3 * PAGE, 'r');
    touch("the page behind", target + 4 * PAGE, 'r');
    moved = remap(other, PAGE, 3 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, target + 10 * PAGE);
    check("longer on the way", moved == target + 10 * PAGE && all(moved, PAGE, 'b') &&
                                   all(moved + PAGE, 2 * PAGE, 0));
    munmap(moved, 3 * PAGE);
    munmap(target, 6 * PAGE);

    // The old place stays mapped, but its pages went.
    area = make(2, 2);
    moved = remap(area, 2 * PAGE, 2 * PAGE, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, NULL);
    check("MREMAP_DONTUNMAP", moved != MAP_FAILED && moved != area && holds(moved, 2));
    check("the old place is zero", all(area, 2 * PAGE, 0));
    area[0] = 'x';
    report("and is its own memory", moved[0]);
    munmap(area, 2 * PAGE);
    munmap(moved, 2 * PAGE);
}

static void rights(void) {
    unsigned char *area = make(2, 2);
    mprotect(area, 2 * PAGE, PROT_READ);
    unsigned char *moved = remap(area, 2 * PAGE, 2 * PAGE, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, NULL);
    touch("moved read-only memory: read", moved, 'r');
    touch("write", moved, 'w');
    mprotect(moved, 2 * PAGE, READ_WRITE);
    touch("after mprotect", moved, 'w');
    munmap(area, 2 * PAGE);
    munmap(moved, 2 * PAGE);

    // Pages shared with a child, moved by both to different places.
    area = make(3, 3);
    unsigned char *target = make(8, 8);
    pid_t child = fork();
    long offset = child == 0 ? 0 : 4;
    moved = remap(area, 3 * PAGE, 3 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, target + offset * PAGE);
    int ok = holds(moved, 3);
    memset(moved + PAGE, child == 0 ? 'C' : 'P', PAGE);
    ok = ok && all(moved, PAGE, 'a') && all(moved + PAGE, PAGE, child == 0 ? 'C' : 'P');
    if (child == 0) {
        _exit(ok ? 0 : 1);
    }
    int status = -1;
    waitpid(child, &status, 0);
    report("the child after fork and mremap", status);
    check("the parent", ok && all(moved + PAGE, PAGE, 'P') && all(moved + 2 * PAGE, PAGE, 'c'));
    munmap(target, 8 * PAGE);
}

static void of_files(void) {
    char path[] = "/tmp/ochra-mremap-XXXXXX";
    int fd = mkstemp(path);
    for (int page = 0; page < 6; page++) {
        char bytes[PAGE];
        memset(bytes, 'a' + page, PAGE);
        write(fd, bytes, PAGE);
    }
    unlink(path);
    unsigned char *area = mmap(NULL, 2 * PAGE, READ_WRITE, MAP_SHARED, fd, PAGE);
    report("page 1 of the file", area[0]);
    unsigned char *moved = remap(area, 2 * PAGE, 6 * PAGE, MREMAP_MAYMOVE, NULL);
    printf("longer: %c%c%c%c%c\n", moved[0], moved[PAGE], moved[2 * PAGE], moved[3 * PAGE],
           moved[4 * PAGE]);
    touch("the page behind the end of the file", moved + 5 * PAGE, 'r');
    moved[2 * PAGE] = 'X';
    char byte = 0;
    pread(fd, &byte, 1, 3 * PAGE);
    report("a store in the new part, in the file", byte);

    // Old length 0: the same shared memory a second time.
    unsigned char *twice = remap(moved, 0, 2 * PAGE, MREMAP_MAYMOVE, NULL);
    check("an old length of 0 maps it twice", twice != MAP_FAILED && twice != moved);
    twice[0] = 'Y';
    report("a store there, here", moved[0]);
    munmap(twice, 2 * PAGE);
    munmap(moved, 6 * PAGE);

    // A private mapping keeps its changes on the way.
    area = mmap(NULL, 2 * PAGE, READ_WRITE, MAP_PRIVATE, fd, 0);
    area[0] = 'Z';
    moved = remap(area, 2 * PAGE, 3 * PAGE, MREMAP_MAYMOVE, NULL);
    printf("private: %c%c%c%c\n", moved[0], moved[1], moved[PAGE], moved[2 * PAGE]);
    pread(fd, &byte, 1, 0);
    report("the file", byte);
    report("private, an old length of 0", (long)remap(moved, 0, PAGE, MREMAP_MAYMOVE, NULL));
    munmap(moved, 3 * PAGE);
    close(fd);

    area = mmap(NULL, 2 * PAGE, READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    area[0] = 's';
    twice = remap(area, 0, 2 * PAGE, MREMAP_MAYMOVE, NULL);
    twice[PAGE] = 't';
    printf("shared anonymous memory twice: %c%c\n", twice[0], area[PAGE]);
    munmap(area, 2 * PAGE);
    munmap(twice, 2 * PAGE);
}

static void errors(void) {
    unsigned char *area = make(4, 4);
    unsigned char *target = make(4, 4);
    int fixed = MREMAP_MAYMOVE | MREMAP_FIXED;
    report("an unknown flag", (long)remap(area, PAGE, PAGE, 8, NULL));
    report("MREMAP_FIXED alone", (long)remap(area, PAGE, PAGE, MREMAP_FIXED, target));
    report("MREMAP_DONTUNMAP alone", (long)remap(area, PAGE, PAGE, MREMAP_DONTUNMAP, NULL));
    report("MREMAP_DONTUNMAP with another length",
           (long)remap(area, PAGE, 2 * PAGE, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, NULL));
    report("a new length of 0", (long)remap(area, PAGE, 0, MREMAP_MAYMOVE, NULL));
    report("an unaligned address", (long)remap(area + 1, PAGE, PAGE, MREMAP_MAYMOVE, NULL));
    report("an unaligned new address", (long)remap(area, PAGE, PAGE, fixed, target + 1));
    report("onto itself", (long)remap(area, 2 * PAGE, 2 * PAGE, fixed, area + PAGE));
    report("a new address too high", (long)remap(area, PAGE, PAGE, fixed, (void *)first_address_too_high()));
    report("a huge new length", (long)remap(area, PAGE, 1L << 62, MREMAP_MAYMOVE, NULL));
    check("nothing changed", holds(area, 4) && holds(target, 4));
    munmap(target, 4 * PAGE);
    report("nothing is mapped there", (long)remap(target, PAGE, 2 * PAGE, MREMAP_MAYMOVE, NULL));
    munmap(area + 2 * PAGE, PAGE);
    report("a hole in it", (long)remap(area, 4 * PAGE, 5 * PAGE, MREMAP_MAYMOVE, NULL));
    munmap(area, 4 * PAGE);
}

static void with_realloc(void) {
    // Far above malloc's limit for blocks from mmap, so this is mremap.
    long size = 1L << 20;
    unsigned char *block = malloc(size);
    int ok = 1;
    for (int round = 0; round < 5; round++) {
        memset(block, 'r' + round, size);
        block = realloc(block, 2 * size);
        ok = ok && block && all(block, size, 'r' + round);
        size *= 2;
    }
    block = realloc(block, 1L << 20);
    check("realloc of large blocks", ok && all(block, 1L << 19, 'r' + 4));
    free(block);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    catch_faults();
    in_place();
    to_an_address();
    rights();
    of_files();
    errors();
    with_realloc();
    return 0;
}
