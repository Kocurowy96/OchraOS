// SPDX-License-Identifier: MIT OR Apache-2.0
//
// madvise(2), the parts that change something (lazy.c has MADV_DONTNEED of anonymous memory):
// MADV_DONTNEED of a mapped file, MADV_REMOVE, MADV_DONTFORK and MADV_WIPEONFORK with their
// opposites, MADV_POPULATE_READ and _WRITE, and MADV_GUARD_INSTALL and _REMOVE (the C library
// uses them for the guard pages of threads). The hints must at least be accepted.

#define _GNU_SOURCE
#include <fcntl.h>
#include <string.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

#include "faults.h"

#define ANONYMOUS (MAP_PRIVATE | MAP_ANONYMOUS)

// Not in every version of the headers.
enum { POPULATE_READ = 22, POPULATE_WRITE = 23, GUARD_INSTALL = 102, GUARD_REMOVE = 103 };

static unsigned char *make(long pages) {
    unsigned char *area = mmap(NULL, pages * PAGE, READ_WRITE, ANONYMOUS, -1, 0);
    for (long page = 0; page < pages; page++) {
        memset(area + page * PAGE, 'a' + page, PAGE);
    }
    return area;
}

static int make_file(long pages) {
    char path[] = "/tmp/ochra-madvise-XXXXXX";
    int fd = mkstemp(path);
    unlink(path);
    for (long page = 0; page < pages; page++) {
        char bytes[PAGE];
        memset(bytes, 'a' + page, PAGE);
        write(fd, bytes, PAGE);
    }
    return fd;
}

static int byte_at(int fd, long offset) {
    unsigned char byte;
    return pread(fd, &byte, 1, offset) == 1 ? byte : -1;
}

static void hints(void) {
    static const struct {
        const char *name;
        int advice;
    } hints[] = {
        {"MADV_NORMAL", MADV_NORMAL},         {"MADV_RANDOM", MADV_RANDOM},
        {"MADV_SEQUENTIAL", MADV_SEQUENTIAL}, {"MADV_WILLNEED", MADV_WILLNEED},
        {"MADV_DONTDUMP", MADV_DONTDUMP},     {"MADV_DODUMP", MADV_DODUMP},
        {"MADV_COLD", 20},                    {"MADV_PAGEOUT", 21},
    };
    int fd = make_file(2);
    unsigned char *file = mmap(NULL, 2 * PAGE, READ_WRITE, MAP_SHARED, fd, 0);
    unsigned char *area = make(2);
    for (size_t i = 0; i < sizeof hints / sizeof *hints; i++) {
        report(hints[i].name, madvise(file, 2 * PAGE, hints[i].advice));
        report("  of anonymous memory", madvise(area, 2 * PAGE, hints[i].advice));
    }
    check("nothing is lost", all(area, PAGE, 'a') && all(area + PAGE, PAGE, 'b') &&
                                 all(file, PAGE, 'a') && all(file + PAGE, PAGE, 'b'));
    munmap(area, 2 * PAGE);
    munmap(file, 2 * PAGE);
    close(fd);
}

static void of_files(void) {
    int fd = make_file(4);
    unsigned char *shared = mmap(NULL, 4 * PAGE, READ_WRITE, MAP_SHARED, fd, 0);
    unsigned char *private = mmap(NULL, 4 * PAGE, READ_WRITE, MAP_PRIVATE, fd, 0);
    unsigned char *reads = mmap(NULL, 4 * PAGE, PROT_READ, MAP_SHARED, fd, 0);
    shared[0] = 'S';
    private[0] = 'P';
    report("MADV_DONTNEED of a shared mapping", madvise(shared, 4 * PAGE, MADV_DONTNEED));
    report("what was stored is still in the file", shared[0]);
    report("of a private one", madvise(private, 4 * PAGE, MADV_DONTNEED));
    report("it shows the file again", private[0]);

    private[2 * PAGE] = 'P';
    report("MADV_REMOVE of pages 1 and 2", madvise(shared + PAGE, 2 * PAGE, MADV_REMOVE));
    check("they are zero", all(shared + PAGE, 2 * PAGE, 0));
    check("for read(2) and other mappings",
          byte_at(fd, PAGE) == 0 && byte_at(fd, 3 * PAGE - 1) == 0 && reads[PAGE] == 0);
    printf("the pages around them: %c%c\n", shared[1], shared[3 * PAGE]);
    report("the size of the file in pages", lseek(fd, 0, SEEK_END) / PAGE);
    report("a private copy", private[2 * PAGE]);
    shared[PAGE] = 'N';
    report("a new store", byte_at(fd, PAGE));
    report("MADV_REMOVE of a private mapping", madvise(private, PAGE, MADV_REMOVE));
    unsigned char *area = make(1);
    report("of anonymous memory", madvise(area, PAGE, MADV_REMOVE));
    munmap(area, PAGE);
    munmap(shared, 4 * PAGE);
    munmap(private, 4 * PAGE);
    munmap(reads, 4 * PAGE);
    close(fd);

    area = mmap(NULL, 2 * PAGE, READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    memset(area, 'x', 2 * PAGE);
    report("of shared anonymous memory", madvise(area, PAGE, MADV_REMOVE));
    check("page 0 is zero, page 1 is not", all(area, PAGE, 0) && all(area + PAGE, PAGE, 'x'));
    munmap(area, 2 * PAGE);
}

static void with_fork(void) {
    unsigned char *area = make(4);
    int fd = make_file(1);
    unsigned char *file = mmap(NULL, PAGE, READ_WRITE, MAP_PRIVATE, fd, 0);
    unsigned char *shared = mmap(NULL, PAGE, READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    report("MADV_DONTFORK", madvise(area + PAGE, PAGE, MADV_DONTFORK));
    report("MADV_WIPEONFORK", madvise(area + 2 * PAGE, PAGE, MADV_WIPEONFORK));
    report("MADV_WIPEONFORK of a file", madvise(file, PAGE, MADV_WIPEONFORK));
    report("of shared memory", madvise(shared, PAGE, MADV_WIPEONFORK));
    pid_t child = fork();
    if (child == 0) {
        touch("the child: page 0", area, 'r');
        touch("page 1", area + PAGE, 'r');
        check("page 2 is zero", all(area + 2 * PAGE, PAGE, 0));
        check("page 3 is not", all(area + 3 * PAGE, PAGE, 'd'));
        memset(area + 2 * PAGE, 'z', PAGE);
        // It stays that way for its own children.
        pid_t grandchild = fork();
        if (grandchild == 0) {
            check("the grandchild's page 2 is zero", all(area + 2 * PAGE, PAGE, 0));
            _exit(0);
        }
        waitpid(grandchild, NULL, 0);
        _exit(0);
    }
    waitpid(child, NULL, 0);
    check("the parent has everything", all(area, PAGE, 'a') && all(area + PAGE, PAGE, 'b') &&
                                           all(area + 2 * PAGE, PAGE, 'c'));

    report("MADV_DOFORK", madvise(area, 4 * PAGE, MADV_DOFORK));
    report("MADV_KEEPONFORK", madvise(area, 4 * PAGE, MADV_KEEPONFORK));
    child = fork();
    if (child == 0) {
        check("now the child has everything", all(area, PAGE, 'a') && all(area + PAGE, PAGE, 'b') &&
                                                  all(area + 2 * PAGE, PAGE, 'c'));
        _exit(0);
    }
    waitpid(child, NULL, 0);
    munmap(area, 4 * PAGE);
    munmap(file, PAGE);
    munmap(shared, PAGE);
    close(fd);
}

static void populate(void) {
    unsigned char *area = mmap(NULL, 4 * PAGE, READ_WRITE, ANONYMOUS, -1, 0);
    report("MADV_POPULATE_READ", madvise(area, 4 * PAGE, POPULATE_READ));
    report("MADV_POPULATE_WRITE", madvise(area, 4 * PAGE, POPULATE_WRITE));
    check("still zero", all(area, 4 * PAGE, 0));
    mprotect(area + PAGE, PAGE, PROT_READ);
    report("MADV_POPULATE_WRITE of a read-only page", madvise(area, 4 * PAGE, POPULATE_WRITE));
    report("MADV_POPULATE_READ of it", madvise(area, 4 * PAGE, POPULATE_READ));
    mprotect(area + PAGE, PAGE, PROT_NONE);
    report("of a PROT_NONE page", madvise(area, 4 * PAGE, POPULATE_READ));
    munmap(area + PAGE, PAGE);
    report("of a hole", madvise(area, 4 * PAGE, POPULATE_READ));
    munmap(area, 4 * PAGE);

    int fd = make_file(1);
    area = mmap(NULL, 2 * PAGE, READ_WRITE, MAP_SHARED, fd, 0);
    report("of a file", madvise(area, PAGE, POPULATE_WRITE));
    report("past its end", madvise(area, 2 * PAGE, POPULATE_READ));
    munmap(area, 2 * PAGE);
    close(fd);
}

static void guards(void) {
    unsigned char *area = make(4);
    report("MADV_GUARD_INSTALL", madvise(area + PAGE, 2 * PAGE, GUARD_INSTALL));
    touch("read a guard page", area + PAGE, 'r');
    touch("write to it", area + 2 * PAGE, 'w');
    touch("the page before", area + PAGE - 1, 'r');
    touch("the page behind", area + 3 * PAGE, 'w');
    report("read(2) into it", pread(open("/dev/zero", O_RDONLY), area + PAGE, 1, 0));
    report("installed twice", madvise(area + PAGE, PAGE, GUARD_INSTALL));
    report("mprotect over it", mprotect(area, 4 * PAGE, READ_WRITE));
    touch("it is still there", area + PAGE, 'r');
    report("MADV_DONTNEED over it", madvise(area, 4 * PAGE, MADV_DONTNEED));
    touch("still there", area + PAGE, 'r');
    report("MADV_POPULATE_READ over it", madvise(area, 4 * PAGE, POPULATE_READ));

    pid_t child = fork();
    if (child == 0) {
        touch("in a child", area + PAGE, 'r');
        _exit(0);
    }
    waitpid(child, NULL, 0);
    memset(area + 3 * PAGE, 'g', PAGE);
    unsigned char *moved = mremap(area, 4 * PAGE, 8 * PAGE, MREMAP_MAYMOVE);
    check("mremap", moved != MAP_FAILED);
    touch("it moved too", moved + PAGE, 'r');
    report("the page behind it", moved[3 * PAGE]);
    report("MADV_GUARD_REMOVE", madvise(moved, 8 * PAGE, GUARD_REMOVE));
    check("a page of zeros is there again", all(moved + PAGE, 2 * PAGE, 0));
    report("other pages stay", moved[3 * PAGE]);
    munmap(moved, 8 * PAGE);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    catch_faults();
    hints();
    of_files();
    with_fork();
    populate();
    guards();
    return 0;
}
