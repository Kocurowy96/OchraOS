// SPDX-License-Identifier: MIT OR Apache-2.0
//
// mmap(2) of files, and msync(2). Shared mappings are the file: what a program stores there
// others see at once, through read(2) and in their own mappings, and the other way round.
// Private ones start as the file and keep changes to themselves. Also: the end of the file
// (SIGBUS behind it, zeros up to the end of its last page), files that get shorter and longer
// while they are mapped, removed files, fork(2), /dev/zero and shared anonymous memory,
// /proc/self/maps, reading a file into its own mapping, and every error.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "faults.h"

static char path[] = "/tmp/ochra-mapfile-XXXXXX";

// A new file of `size` bytes; page number n is full of 'a' + n.
static int make_file(long size) {
    strcpy(path + sizeof path - 7, "XXXXXX");
    int fd = mkstemp(path);
    char *bytes = malloc(size);
    for (long i = 0; i < size; i++) {
        bytes[i] = 'a' + i / PAGE;
    }
    if (fd < 0 || write(fd, bytes, size) != size) {
        printf("cannot make a file\n");
        exit(1);
    }
    free(bytes);
    return fd;
}

static void *map(long size, int protection, int flags, int fd, long offset) {
    return mmap(NULL, size, protection, flags, fd, offset);
}

static int byte_at(int fd, long offset) {
    unsigned char byte;
    return pread(fd, &byte, 1, offset) == 1 ? byte : -1;
}

static void put(int fd, long offset, char byte) {
    if (pwrite(fd, &byte, 1, offset) != 1) {
        printf("pwrite failed\n");
    }
}

static void contents(void) {
    int fd = make_file(3 * PAGE + 100);
    unsigned char *shared = map(4 * PAGE, READ_WRITE, MAP_SHARED, fd, 0);
    unsigned char *private = map(4 * PAGE, READ_WRITE, MAP_PRIVATE, fd, 0);
    unsigned char *second = map(PAGE, PROT_READ, MAP_SHARED, fd, PAGE);
    close(fd);
    fd = open(path, O_RDWR);
    check("a shared mapping shows the file", all(shared, PAGE, 'a') && all(shared + 2 * PAGE, PAGE, 'c'));
    check("so does a private one", all(private, PAGE, 'a') && all(private + PAGE, PAGE, 'b'));
    check("one from page 1 on", all(second, PAGE, 'b'));
    check("the last page ends with zeros",
          all(shared + 3 * PAGE, 100, 'd') && all(shared + 3 * PAGE + 100, PAGE - 100, 0));

    shared[PAGE + 5] = 'S';
    report("a store in shared memory, for read(2)", byte_at(fd, PAGE + 5));
    report("in another mapping", second[5]);
    report("in a private one that did not touch the page's copy", private[PAGE + 5]);
    put(fd, PAGE + 6, 'W');
    report("write(2), in shared memory", shared[PAGE + 6]);
    report("in private memory", private[PAGE + 6]);

    private[PAGE + 7] = 'P';
    report("a store in private memory, for read(2)", byte_at(fd, PAGE + 7));
    report("in shared memory", shared[PAGE + 7]);
    put(fd, PAGE + 8, 'Q');
    report("write(2), after the page was copied", private[PAGE + 8]);
    report("what was there before the copy", private[PAGE + 6]);

    // The file goes on without a name and without a descriptor.
    unlink(path);
    close(fd);
    shared[0] = 'U';
    report("after unlink and close", shared[0]);
    report("in the private mapping", private[0]);
    report("munmap", munmap(shared, 4 * PAGE));
    report("the private mapping without the file", private[2 * PAGE]);
    munmap(private, 4 * PAGE);
    munmap(second, PAGE);
}

static void the_end(void) {
    int fd = make_file(PAGE + 10);
    unsigned char *shared = map(4 * PAGE, READ_WRITE, MAP_SHARED, fd, 0);
    unsigned char *private = map(4 * PAGE, READ_WRITE, MAP_PRIVATE, fd, 0);
    touch("read the last byte of the last page", shared + 2 * PAGE - 1, 'r');
    touch("read the page behind the end", shared + 2 * PAGE, 'r');
    touch("write to it", shared + 2 * PAGE + 3, 'w');
    touch("the same in private memory: read", private + 2 * PAGE, 'r');
    touch("write", private + 2 * PAGE, 'w');
    report("write(2) from behind the end", write(1, shared + 3 * PAGE, 1));
    report("read(2) to there", pread(fd, shared + 3 * PAGE, 1, 0));

    // Longer: the new part is there at once, and it is zero. (What a program stored behind the
    // old end may show up then or not: that differs between filesystems on Linux. Here it does
    // not, see checks/write.c.)
    private[PAGE + 10] = 'X';
    report("the size after a store behind the end", lseek(fd, 0, SEEK_END));
    ftruncate(fd, 3 * PAGE);
    touch("after ftruncate to 3 pages", shared + 2 * PAGE, 'r');
    check("the new part is zero",
          all(shared + PAGE + 10, PAGE - 10, 0) && all(shared + 2 * PAGE, PAGE, 0));
    touch("page 3", shared + 3 * PAGE, 'r');
    shared[2 * PAGE + 5] = 'Y';
    private[2 * PAGE + 6] = 'Z';
    private[0] = 'Z';

    // Shorter: pages behind the end go, private copies too.
    ftruncate(fd, 100);
    touch("after ftruncate to 100 bytes: page 2", shared + 2 * PAGE, 'r');
    touch("page 2 of the private mapping", private + 2 * PAGE, 'r');
    touch("page 0", shared, 'r');
    check("page 0 is zero behind the end", all(shared + 100, PAGE - 100, 0));
    report("the private copy of page 0", private[0]);
    check("which is a copy from before", all(private + 100, PAGE - 100, 'a'));
    ftruncate(fd, 4 * PAGE);
    check("longer again: zeros", all(shared + 100, 4 * PAGE - 100, 0));
    check("for read(2) too", byte_at(fd, PAGE) == 0 && byte_at(fd, 2 * PAGE + 5) == 0);

    // write(2) behind the end leaves a hole of zeros, too.
    ftruncate(fd, 50);
    put(fd, PAGE, 'I');
    check("a hole after write(2)", all(shared + 50, PAGE - 50, 0) && shared[PAGE] == 'I');
    munmap(shared, 4 * PAGE);
    munmap(private, 4 * PAGE);
    close(fd);
    unlink(path);
}

// Runs `program` in a child and returns its exit status.
static int in_child(void (*program)(unsigned char *, unsigned char *), unsigned char *shared,
                    unsigned char *private) {
    pid_t child = fork();
    if (child == 0) {
        program(shared, private);
        _exit(0);
    }
    int status = -1;
    waitpid(child, &status, 0);
    return status;
}

static void child_stores(unsigned char *shared, unsigned char *private) {
    shared[1] = 'c';
    private[1] = 'c';
    shared[PAGE + 1] = 'c';
    private[PAGE + 1] = 'c';
}

static void child_looks(unsigned char *shared, unsigned char *private) {
    printf("the child sees %c%c %c%c\n", shared[0], shared[PAGE], private[0], private[PAGE]);
    fflush(stdout);
}

static void with_fork(void) {
    int fd = make_file(2 * PAGE);
    unsigned char *shared = map(2 * PAGE, READ_WRITE, MAP_SHARED, fd, 0);
    unsigned char *private = map(2 * PAGE, READ_WRITE, MAP_PRIVATE, fd, 0);
    // Page 0 is touched before fork, page 1 is not.
    shared[0] = 'S';
    private[0] = 'P';
    in_child(child_looks, shared, private);
    report("a child that stores", in_child(child_stores, shared, private));
    printf("the parent sees %c%c %c%c\n", shared[1], shared[PAGE + 1], private[1], private[PAGE + 1]);
    printf("the file has %c%c\n", byte_at(fd, 1), byte_at(fd, PAGE + 1));
    munmap(shared, 2 * PAGE);
    munmap(private, 2 * PAGE);
    close(fd);
    unlink(path);
}

static void without_a_file(void) {
    unsigned char *shared = map(2 * PAGE, READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    unsigned char *private = map(2 * PAGE, READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check("shared anonymous memory is zero", all(shared, 2 * PAGE, 0));
    memset(shared, 'S', 2 * PAGE);
    memset(private, 'P', 2 * PAGE);
    in_child(child_stores, shared, private);
    printf("after a child stored: %c%c %c%c\n", shared[1], shared[PAGE + 1], private[1],
           private[PAGE + 1]);
    report("MADV_DONTNEED", madvise(shared, 2 * PAGE, MADV_DONTNEED));
    printf("shared memory stays: %c\n", shared[1]);
    munmap(shared, 2 * PAGE);
    munmap(private, 2 * PAGE);

    int zero = open("/dev/zero", O_RDWR);
    shared = map(2 * PAGE, READ_WRITE, MAP_SHARED, zero, 0);
    private = map(2 * PAGE, READ_WRITE, MAP_PRIVATE, zero, 5 * PAGE);
    check("/dev/zero is zero", all(shared, 2 * PAGE, 0) && all(private, 2 * PAGE, 0));
    memset(shared, 'S', 2 * PAGE);
    memset(private, 'P', 2 * PAGE);
    in_child(child_stores, shared, private);
    printf("after a child stored: %c%c %c%c\n", shared[1], shared[PAGE + 1], private[1],
           private[PAGE + 1]);
    unsigned char *other = map(PAGE, PROT_READ, MAP_SHARED, zero, 0);
    check("each shared mapping of it is new memory", all(other, PAGE, 0));
    munmap(other, PAGE);
    munmap(shared, 2 * PAGE);
    munmap(private, 2 * PAGE);
    close(zero);
}

// The kernel copies between a file and a mapping of the same file: it holds locks of the file
// while it needs its pages.
static void into_itself(void) {
    int fd = make_file(4 * PAGE);
    unsigned char *shared = map(4 * PAGE, READ_WRITE, MAP_SHARED, fd, 0);
    report("pread of page 0 into page 1", pread(fd, shared + PAGE, PAGE, 0));
    report("page 1 now has", shared[PAGE]);
    report("pwrite of page 2 to page 3", pwrite(fd, shared + 2 * PAGE, PAGE, 3 * PAGE));
    report("page 3 now has", shared[3 * PAGE]);
    report("pwrite at the end", pwrite(fd, shared, 4 * PAGE, 4 * PAGE));
    printf("the file: %c%c%c%c %c%c%c%c\n", byte_at(fd, 0), byte_at(fd, PAGE), byte_at(fd, 2 * PAGE),
           byte_at(fd, 3 * PAGE), byte_at(fd, 4 * PAGE), byte_at(fd, 5 * PAGE),
           byte_at(fd, 6 * PAGE), byte_at(fd, 7 * PAGE));
    munmap(shared, 4 * PAGE);
    close(fd);
    unlink(path);
}

static void access_rights(void) {
    int fd = make_file(PAGE);
    int reads = open(path, O_RDONLY);
    int writes = open(path, O_WRONLY);
    unsigned char *area = map(PAGE, READ_WRITE, MAP_PRIVATE, reads, 0);
    touch("O_RDONLY, private and writable", area, 'w');
    munmap(area, PAGE);
    area = map(PAGE, PROT_READ, MAP_SHARED, reads, 0);
    touch("O_RDONLY, shared: write", area, 'w');
    report("mprotect for writing", mprotect(area, PAGE, READ_WRITE));
    report("mprotect for execution", mprotect(area, PAGE, PROT_READ | PROT_EXEC));
    munmap(area, PAGE);
    area = map(PAGE, PROT_READ, MAP_SHARED, fd, 0);
    touch("O_RDWR, shared and read-only: write", area, 'w');
    report("mprotect for writing", mprotect(area, PAGE, READ_WRITE));
    touch("write", area, 'w');
    report("mprotect back", mprotect(area, PAGE, PROT_READ));
    touch("write", area, 'w');
    report("the file has", byte_at(fd, 0));
    munmap(area, PAGE);
    area = map(PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    touch("private and read-only: read", area, 'r');
    mprotect(area, PAGE, READ_WRITE);
    touch("after mprotect: write", area + 1, 'w');
    report("the file has", byte_at(fd, 1));
    mprotect(area, PAGE, PROT_NONE);
    touch("after mprotect to PROT_NONE", area, 'r');
    munmap(area, PAGE);

    report("O_WRONLY, shared", (long)map(PAGE, PROT_WRITE, MAP_SHARED, writes, 0));
    report("O_WRONLY, private", (long)map(PAGE, PROT_READ, MAP_PRIVATE, writes, 0));
    report("O_RDONLY, shared and writable", (long)map(PAGE, READ_WRITE, MAP_SHARED, reads, 0));

    // Code in a file: `mov eax, 42; ret`.
    static const unsigned char code[] = {0xb8, 42, 0, 0, 0, 0xc3};
    pwrite(fd, code, sizeof code, 100);
    int (*function)(void);
    area = map(PAGE, PROT_READ | PROT_EXEC, MAP_PRIVATE, reads, 0);
    void *entry = area + 100;
    memcpy(&function, &entry, sizeof function);
    report("a function in a mapped file returns", function());
    munmap(area, PAGE);
    close(fd);
    close(reads);
    close(writes);
    unlink(path);
}

static void errors(void) {
    int fd = make_file(PAGE);
    int fds[2];
    pipe(fds);
    int directory = open("/tmp", O_RDONLY | O_DIRECTORY);
    int null = open("/dev/null", O_RDWR);
    int maps = open("/proc/self/maps", O_RDONLY);
    report("a pipe", (long)map(PAGE, PROT_READ, MAP_PRIVATE, fds[0], 0));
    report("a directory", (long)map(PAGE, PROT_READ, MAP_PRIVATE, directory, 0));
    report("/dev/null", (long)map(PAGE, PROT_READ, MAP_PRIVATE, null, 0));
    report("a file of /proc", (long)map(PAGE, PROT_READ, MAP_PRIVATE, maps, 0));
    report("a closed descriptor", (long)map(PAGE, PROT_READ, MAP_PRIVATE, 99, 0));
    report("descriptor -1", (long)map(PAGE, PROT_READ, MAP_PRIVATE, -1, 0));
    // musl checks the offset itself; so does the kernel.
    report("an unaligned offset", syscall(SYS_mmap, NULL, PAGE, PROT_READ, MAP_PRIVATE, fd, 100L));
    report("with a closed descriptor", syscall(SYS_mmap, NULL, PAGE, PROT_READ, MAP_PRIVATE, 99, 100L));
    report("0 bytes", syscall(SYS_mmap, NULL, 0L, PROT_READ, MAP_PRIVATE, fd, 0L));
    report("too many bytes", syscall(SYS_mmap, NULL, -1L, PROT_READ, MAP_PRIVATE, fd, 0L));
    report("an offset past every file",
           syscall(SYS_mmap, NULL, 2 * PAGE, PROT_READ, MAP_PRIVATE, fd, INT64_MAX - PAGE + 1));
    report("neither shared nor private", syscall(SYS_mmap, NULL, PAGE, PROT_READ, 0, fd, 0L));
    report("MAP_SHARED_VALIDATE with an unknown flag",
           syscall(SYS_mmap, NULL, PAGE, PROT_READ, 0x03 | 0x200000, fd, 0L));
    report("MAP_SHARED with it", munmap(map(PAGE, PROT_READ, MAP_SHARED | 0x200000, fd, 0), PAGE));
    unsigned char *area = map(PAGE, READ_WRITE, 0x03, fd, 0);
    area[0] = 'V';
    report("MAP_SHARED_VALIDATE is shared", byte_at(fd, 0));
    munmap(area, PAGE);

    // MAP_FIXED puts the file in place of what is there.
    area = map(3 * PAGE, READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memset(area, 'o', 3 * PAGE);
    unsigned char *fixed = mmap(area + PAGE, PAGE, PROT_READ, MAP_PRIVATE | MAP_FIXED, fd, 0);
    check("MAP_FIXED at the address", fixed == area + PAGE);
    printf("around and in it: %c%c%c\n", area[PAGE - 1], area[PAGE + 1], area[2 * PAGE]);
    fixed = mmap(area, PAGE, PROT_READ, MAP_PRIVATE | MAP_FIXED, 99, 0);
    report("MAP_FIXED with a closed descriptor", (long)fixed);
    printf("changes nothing: %c\n", area[0]);
    munmap(area, 3 * PAGE);

    area = map(4 * PAGE, READ_WRITE, MAP_SHARED | MAP_POPULATE, fd, 0);
    check("MAP_POPULATE past the end of the file", area != MAP_FAILED);
    touch("read there", area + PAGE, 'r');
    munmap(area, 4 * PAGE);
    close(fd);
    close(fds[0]);
    close(fds[1]);
    close(directory);
    close(null);
    close(maps);
    unlink(path);
}

static void synchronise(void) {
    int fd = make_file(2 * PAGE);
    unsigned char *area = map(3 * PAGE, READ_WRITE, MAP_SHARED, fd, 0);
    munmap(area + 2 * PAGE, PAGE);
    area[0] = 'M';
    report("MS_SYNC", msync(area, 2 * PAGE, MS_SYNC));
    report("MS_ASYNC", msync(area, 2 * PAGE, MS_ASYNC));
    report("MS_INVALIDATE", msync(area, 2 * PAGE, MS_INVALIDATE));
    report("no flag", msync(area, 2 * PAGE, 0));
    report("1 byte", msync(area, 1, MS_SYNC));
    report("0 bytes", msync(area, 0, MS_SYNC));
    report("MS_SYNC and MS_ASYNC", msync(area, PAGE, MS_SYNC | MS_ASYNC));
    report("an unknown flag", msync(area, PAGE, 8));
    report("an unaligned address", msync(area + 1, PAGE, MS_SYNC));
    report("a hole", msync(area, 3 * PAGE, MS_SYNC));
    report("a hole with MS_ASYNC", msync(area, 3 * PAGE, MS_ASYNC));
    report("the end of all addresses", msync(area, -PAGE, MS_SYNC));
    area[1] = 'N';
    printf("still writable, still the file: %c%c\n", byte_at(fd, 0), byte_at(fd, 1));
    munmap(area, 2 * PAGE);
    area = map(PAGE, READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    report("memory without a file", msync(area, PAGE, MS_SYNC));
    munmap(area, PAGE);
    close(fd);
    unlink(path);
}

// Prints the lines of /proc/self/maps for `start..end`: without the addresses, the device and
// the inode, and with the random part of the name cut off.
static void show_maps(const char *what, unsigned char *start, unsigned char *end) {
    printf("%s:\n", what);
    FILE *maps = fopen("/proc/self/maps", "r");
    char line[512];
    while (fgets(line, sizeof line, maps)) {
        unsigned long from, to, offset, inode;
        char rights[5], device[16], name[256] = "";
        int read = sscanf(line, "%lx-%lx %4s %lx %15s %lu %255[^\n]", &from, &to, rights, &offset,
                          device, &inode, name);
        if (read < 6 || from < (unsigned long)start || to > (unsigned long)end) {
            continue;
        }
        char *random = strstr(name, "mapfile-");
        if (random) {
            memmove(random + 8, random + 14, strlen(random + 14) + 1);
        }
        printf("  page %ld, %ld pages: %s %08lx %s %s\n", (from - (unsigned long)start) / PAGE,
               (to - from) / PAGE, rights, offset, inode ? "inode" : "none", name);
    }
    fclose(maps);
    fflush(stdout);
}

static void in_proc(void) {
    int fd = make_file(4 * PAGE);
    unsigned char *area = map(10 * PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    mmap(area, 2 * PAGE, PROT_READ, MAP_SHARED | MAP_FIXED, fd, PAGE);
    mmap(area + 3 * PAGE, 4 * PAGE, READ_WRITE, MAP_PRIVATE | MAP_FIXED, fd, 0);
    show_maps("/proc/self/maps", area, area + 10 * PAGE);
    mprotect(area + 4 * PAGE, PAGE, PROT_READ);
    show_maps("after mprotect of page 4", area, area + 10 * PAGE);
    mprotect(area + 4 * PAGE, PAGE, READ_WRITE);
    // The rest of the file, right behind the first part of it: one mapping.
    mmap(area + 2 * PAGE, PAGE, PROT_READ, MAP_SHARED | MAP_FIXED, fd, 3 * PAGE);
    show_maps("back, and page 2 mapped", area, area + 10 * PAGE);
    unlink(path);
    show_maps("after unlink", area, area + 3 * PAGE);
    munmap(area, 10 * PAGE);
    close(fd);

    area = map(PAGE, READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    show_maps("shared anonymous memory", area, area + PAGE);
    munmap(area, PAGE);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    catch_faults();
    contents();
    the_end();
    with_fork();
    without_a_file();
    into_itself();
    access_rights();
    errors();
    synchronise();
    in_proc();
    return 0;
}
