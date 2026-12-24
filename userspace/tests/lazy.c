// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Memory that gets its pages when it is touched (demand paging): new pages are zero, also
// when the kernel touches them first; a huge mapping costs nothing until it is used;
// madvise(MADV_DONTNEED) gives pages back; the stack keeps growing whatever is unmapped below
// it; and the signal codes for touching what is not there (SEGV_MAPERR) or not allowed
// (SEGV_ACCERR).

#define _GNU_SOURCE
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

#define PAGE 4096
#define ANONYMOUS (MAP_PRIVATE | MAP_ANONYMOUS)
#define READ_WRITE (PROT_READ | PROT_WRITE)

static int all_zero(const unsigned char *area, long size) {
    unsigned char sum = 0;
    for (long i = 0; i < size; i++) {
        sum |= area[i];
    }
    return sum == 0;
}

static void new_pages(void) {
    // Written, given back and mapped again, some times over: what comes back is zero.
    int clean = 1;
    for (int round = 0; round < 10; round++) {
        unsigned char *area = mmap(NULL, 256 * PAGE, READ_WRITE, ANONYMOUS, -1, 0);
        clean = clean && all_zero(area, 256 * PAGE);
        memset(area, 0xa5, 256 * PAGE);
        munmap(area, 256 * PAGE);
    }
    check("mmap memory is always zero", clean);

    unsigned char *heap = (unsigned char *)syscall(SYS_brk, 0);
    clean = 1;
    for (int round = 0; round < 10; round++) {
        syscall(SYS_brk, heap + 16 * PAGE);
        clean = clean && all_zero(heap, 16 * PAGE);
        memset(heap, 0xa5, 16 * PAGE);
        syscall(SYS_brk, heap);
    }
    check("so is brk memory", clean);

    // The kernel is the first to touch it: reading it (write) and writing to it (read, stat).
    unsigned char *area = mmap(NULL, 16 * PAGE, READ_WRITE, ANONYMOUS, -1, 0);
    int fds[2];
    pipe(fds);
    report("write from untouched memory", write(fds[1], area, 2 * PAGE));
    report("read into untouched memory", read(fds[0], area + 5 * PAGE - 10, 2 * PAGE));
    check("it was all zero", all_zero(area, 16 * PAGE));
    report("stat into untouched memory", stat("/", (struct stat *)(area + 9 * PAGE - 8)));
    check("the kernel wrote it", !all_zero(area + 9 * PAGE - 8, sizeof(struct stat)));
    check("and nothing around it", all_zero(area, 9 * PAGE - 8) &&
                                       all_zero(area + 10 * PAGE, 6 * PAGE));
    close(fds[0]);
    close(fds[1]);
    munmap(area, 16 * PAGE);
}

static void huge_mapping(void) {
    const long size = 1L << 40;
    unsigned char *area = mmap(NULL, size, READ_WRITE, ANONYMOUS | MAP_NORESERVE, -1, 0);
    check("mmap of 1 TiB with MAP_NORESERVE", area != MAP_FAILED);
    long sum = 0;
    for (long offset = 0; offset < size; offset += size / 64) {
        area[offset] = 1;
        sum += area[offset] + area[offset + PAGE];
    }
    report("touched at 64 places", sum);
    report("munmap of it all", munmap(area, size));

    // What the C library and others do for guard pages and arenas.
    area = mmap(NULL, 1L << 30, PROT_NONE, ANONYMOUS | MAP_NORESERVE, -1, 0);
    report("mprotect a part of a PROT_NONE mapping", mprotect(area + PAGE, 2 * PAGE, READ_WRITE));
    area[PAGE] = 1;
    area[3 * PAGE - 1] = 1;
    report("munmap", munmap(area, 1L << 30));

    area = mmap(NULL, 4 * PAGE, READ_WRITE, ANONYMOUS | MAP_POPULATE, -1, 0);
    check("MAP_POPULATE: zero as well", all_zero(area, 4 * PAGE));
    munmap(area, 4 * PAGE);
}

static void giving_back(void) {
    unsigned char *area = mmap(NULL, 8 * PAGE, READ_WRITE, ANONYMOUS, -1, 0);
    memset(area, 1, 8 * PAGE);
    report("MADV_DONTNEED of 2 pages", madvise(area + PAGE, 2 * PAGE, MADV_DONTNEED));
    check("they are zero", all_zero(area + PAGE, 2 * PAGE));
    check("the others are not", area[PAGE - 1] == 1 && area[3 * PAGE] == 1);
    // The length is rounded up to whole pages.
    report("of 1 byte", madvise(area + 4 * PAGE, 1, MADV_DONTNEED));
    check("the whole page is zero", all_zero(area + 4 * PAGE, PAGE) && area[5 * PAGE] == 1);
    report("of 0 bytes", madvise(area, 0, MADV_DONTNEED));
    report("at an unaligned address", madvise(area + 1, PAGE, MADV_DONTNEED));
    report("an unknown advice", madvise(area, PAGE, 9999));
    report("of a range past the end of everything", madvise(area, -PAGE, MADV_DONTNEED));

    // A hole gives ENOMEM, but the pages on both sides of it are dealt with.
    munmap(area + 6 * PAGE, PAGE);
    report("of a range with a hole", madvise(area + 5 * PAGE, 3 * PAGE, MADV_DONTNEED));
    check("both sides are zero", all_zero(area + 5 * PAGE, PAGE) && all_zero(area + 7 * PAGE, PAGE));
    // Given back, but still mapped: the rights stay too.
    mprotect(area, PAGE, PROT_READ);
    report("of a read-only page", madvise(area, PAGE, MADV_DONTNEED));
    check("it reads as zero", all_zero(area, PAGE));
    munmap(area, 8 * PAGE);
}

static sigjmp_buf recover;
static volatile int code;
static void *volatile fault_address;

static void on_fault(int signal, siginfo_t *info, void *context) {
    (void)signal;
    (void)context;
    code = info->si_code;
    fault_address = info->si_addr;
    siglongjmp(recover, 1);
}

// Touches `address` and prints what happened. `how`: 'r'ead, 'w'rite or 'x'ecute.
static void touch(const char *what, void *address, char how) {
    code = 0;
    if (sigsetjmp(recover, 1) == 0) {
        if (how == 'r') {
            (void)*(volatile unsigned char *)address;
        } else if (how == 'w') {
            *(volatile unsigned char *)address = 1;
        } else {
            ((void (*volatile)(void))address)();
        }
    }
    const char *name = code == 0             ? "no fault"
                       : code == SEGV_MAPERR ? "SEGV_MAPERR"
                       : code == SEGV_ACCERR ? "SEGV_ACCERR"
                                             : "another code";
    printf("%s: %s%s\n", what, name, code && fault_address != address ? " at another address" : "");
    fflush(stdout);
}

static void faults(void) {
    struct sigaction action = {0};
    action.sa_sigaction = on_fault;
    action.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &action, NULL);

    unsigned char *area = mmap(NULL, 4 * PAGE, READ_WRITE, ANONYMOUS, -1, 0);
    mprotect(area, PAGE, PROT_READ);
    mprotect(area + PAGE, PAGE, PROT_NONE);
    munmap(area + 2 * PAGE, PAGE);
    // First pages that were never touched, then the same ones after a use.
    touch("read a read-only page", area, 'r');
    touch("write to it", area + 5, 'w');
    touch("execute it", area, 'x');
    touch("read a PROT_NONE page", area + PAGE, 'r');
    touch("write to it", area + PAGE, 'w');
    touch("read an unmapped page", area + 2 * PAGE + 7, 'r');
    touch("write to it", area + 2 * PAGE, 'w');
    touch("write to a page", area + 3 * PAGE, 'w');
    touch("execute it", area + 3 * PAGE, 'x');
    mprotect(area + 3 * PAGE, PAGE, PROT_NONE);
    touch("read it after mprotect to PROT_NONE", area + 3 * PAGE, 'r');
    touch("read kernel memory", (void *)0xffffffff81000000, 'r');
    touch("read address 0", NULL, 'r');

    // The kernel says EFAULT instead.
    int zero = open("/dev/zero", O_RDONLY);
    report("read(2) into a PROT_NONE page", read(zero, area + PAGE, 1));
    report("read(2) into an unmapped page", read(zero, area + 2 * PAGE, 1));
    close(zero);
    munmap(area, 4 * PAGE);
}

__attribute__((noinline)) static int deep(int depth) {
    volatile unsigned char frame[PAGE];
    frame[0] = (unsigned char)depth;
    return depth == 0 ? 0 : deep(depth - 1) + (frame[0] == (unsigned char)depth);
}

// The space below the stack is not mapped, so unmapping it changes nothing: the stack can
// still grow there. (In a child, whose stack has not grown yet.)
static void below_the_stack(void) {
    pid_t child = fork();
    if (child == 0) {
        uintptr_t here = (uintptr_t)__builtin_frame_address(0) & ~(uintptr_t)(PAGE - 1);
        int unmapped = munmap((void *)(here - 512 * PAGE), 256 * PAGE);
        _exit(unmapped == 0 && deep(900) == 900 ? 0 : 1);
    }
    int status = 0;
    waitpid(child, &status, 0);
    report("munmap below the stack, then growing it", status);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    new_pages();
    huge_mapping();
    giving_back();
    faults();
    below_the_stack();
    return 0;
}
