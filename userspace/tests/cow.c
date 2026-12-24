// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Memory after fork(2): parent and child share their pages until one of them writes
// (copy-on-write), which nobody may notice. Every way to write to such a page: the program
// itself, the kernel for it (read, pipe, getrandom into a buffer), after mprotect; on the
// heap, on the stack, in static data and in mmap memory; by parent, child and grandchild;
// and by several processes at the same time.

#define _GNU_SOURCE
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/random.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

#define PAGE 4096
#define PAGES 64
#define AREA (PAGES * PAGE)

static unsigned char in_data[PAGE] = {1};
static unsigned char in_bss[3 * PAGE];

static unsigned char *map(long size) {
    unsigned char *area =
        mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (area == MAP_FAILED) {
        perror("mmap");
        exit(1);
    }
    return area;
}

static int all(const unsigned char *area, long size, unsigned char value) {
    for (long i = 0; i < size; i++) {
        if (area[i] != value) {
            return 0;
        }
    }
    return 1;
}

// Waits for `child` and returns its exit status, or 1000 + the signal that ended it.
static int result(pid_t child) {
    int status = 0;
    waitpid(child, &status, 0);
    return WIFEXITED(status) ? WEXITSTATUS(status) : 1000 + WTERMSIG(status);
}

// Parent and child write to the same addresses, one after the other.
static void taking_turns(void) {
    unsigned char *area = map(AREA);
    memset(area, 1, AREA);
    int to_child[2], to_parent[2];
    pipe(to_child);
    pipe(to_parent);
    char byte = 0;
    pid_t child = fork();
    if (child == 0) {
        int ok = all(area, AREA, 1);
        memset(area, 2, AREA / 2);
        write(to_parent[1], "", 1);
        read(to_child[0], &byte, 1);
        // The parent has written everywhere by now.
        ok = ok && all(area, AREA / 2, 2) && all(area + AREA / 2, AREA / 2, 1);
        _exit(ok ? 0 : 1);
    }
    read(to_parent[0], &byte, 1);
    check("the child's writes stay in the child", all(area, AREA, 1));
    memset(area, 3, AREA);
    write(to_child[1], "", 1);
    report("the parent's writes stay in the parent", result(child));
    check("the parent keeps its own", all(area, AREA, 3));
    for (int i = 0; i < 2; i++) {
        close(to_child[i]);
        close(to_parent[i]);
    }
    munmap(area, AREA);
}

// The kernel writes for the program: it must make a copy first, as the program would.
static void written_by_the_kernel(void) {
    unsigned char *area = map(AREA);
    memset(area, 1, AREA);
    int fds[2];
    pipe(fds);
    pid_t child = fork();
    if (child == 0) {
        // /dev/zero fills whole pages, and the parts of pages at both ends.
        int zero = open("/dev/zero", O_RDONLY);
        int ok = read(zero, area + 100, 10 * PAGE) == 10 * PAGE;
        ok = ok && all(area, 100, 1) && all(area + 100, 10 * PAGE, 0);
        ok = ok && all(area + 100 + 10 * PAGE, PAGE, 1);
        ok = ok && getrandom(area + 20 * PAGE, 2 * PAGE, 0) == 2 * PAGE;
        ok = ok && !all(area + 20 * PAGE, 2 * PAGE, 1);
        // Across the border of two pages.
        write(fds[1], "hello", 5);
        ok = ok && read(fds[0], area + 31 * PAGE - 2, 5) == 5;
        ok = ok && memcmp(area + 31 * PAGE - 2, "hello", 5) == 0;
        ok = ok && syscall(SYS_getcwd, area + 40 * PAGE, PAGE) > 0;
        _exit(ok ? 0 : 1);
    }
    report("read, getrandom and getcwd into shared pages", result(child));
    check("nothing of it in the parent", all(area, AREA, 1));

    // The same in the parent, while a child still has the pages.
    int wait_here[2];
    pipe(wait_here);
    child = fork();
    if (child == 0) {
        char byte;
        close(wait_here[1]);
        read(wait_here[0], &byte, 1);
        _exit(all(area, AREA, 1) ? 0 : 1);
    }
    int zero = open("/dev/zero", O_RDONLY);
    report("read in the parent", read(zero, area, AREA));
    check("the parent sees it", all(area, AREA, 0));
    close(wait_here[1]);
    report("the child does not", result(child));
    close(wait_here[0]);
    close(zero);
    close(fds[0]);
    close(fds[1]);
    munmap(area, AREA);
}

// Each kind of memory: static data, the heap, the stack.
static void kinds_of_memory(void) {
    unsigned char on_stack[2 * PAGE];
    unsigned char *on_heap = (unsigned char *)syscall(SYS_brk, 0);
    syscall(SYS_brk, on_heap + 2 * PAGE);
    memset(on_stack, 1, sizeof on_stack);
    memset(on_heap, 1, 2 * PAGE);
    memset(in_data, 1, sizeof in_data);
    memset(in_bss, 1, PAGE);
    pid_t child = fork();
    if (child == 0) {
        memset(on_stack, 2, sizeof on_stack);
        memset(on_heap, 2, 2 * PAGE);
        memset(in_data, 2, sizeof in_data);
        memset(in_bss, 2, sizeof in_bss);
        int ok = all(on_stack, sizeof on_stack, 2) && all(on_heap, 2 * PAGE, 2);
        _exit(ok && all(in_data, sizeof in_data, 2) && all(in_bss, sizeof in_bss, 2) ? 0 : 1);
    }
    report("the child's stack, heap and static data", result(child));
    check("the parent's stack", all(on_stack, sizeof on_stack, 1));
    check("the parent's heap", all(on_heap, 2 * PAGE, 1));
    check("the parent's static data", all(in_data, sizeof in_data, 1) && all(in_bss, PAGE, 1));
    check("pages nobody had touched", all(in_bss + PAGE, 2 * PAGE, 0));
}

// A page shared by three generations; the copies must all be different ones.
static void generations(void) {
    unsigned char *area = map(PAGE);
    area[0] = 1;
    pid_t child = fork();
    if (child == 0) {
        pid_t grandchild = fork();
        if (grandchild == 0) {
            int ok = area[0] == 1;
            area[0] = 3;
            _exit(ok && area[0] == 3 ? 0 : 1);
        }
        int ok = result(grandchild) == 0 && area[0] == 1;
        area[0] = 2;
        // The grandchild is gone, the parent still has the page.
        grandchild = fork();
        if (grandchild == 0) {
            _exit(area[0] == 2 ? 0 : 1);
        }
        _exit(ok && result(grandchild) == 0 ? 0 : 1);
    }
    report("three generations", result(child));
    report("the first one's page", area[0]);
    munmap(area, PAGE);
}

// Taking the right to write away and giving it back must not make a shared page writable.
static void with_mprotect(void) {
    unsigned char *area = map(2 * PAGE);
    memset(area, 1, 2 * PAGE);
    pid_t child = fork();
    if (child == 0) {
        int ok = mprotect(area, 2 * PAGE, PROT_READ) == 0;
        ok = ok && mprotect(area, 2 * PAGE, PROT_READ | PROT_WRITE) == 0;
        memset(area, 2, 2 * PAGE);
        _exit(ok && all(area, 2 * PAGE, 2) ? 0 : 1);
    }
    report("mprotect to read-only and back, then a write", result(child));
    check("the parent's pages", all(area, 2 * PAGE, 1));

    // Read-only at the time of the fork, writable later.
    mprotect(area, PAGE, PROT_READ);
    child = fork();
    if (child == 0) {
        int ok = mprotect(area, PAGE, PROT_READ | PROT_WRITE) == 0;
        area[0] = 2;
        _exit(ok && area[0] == 2 ? 0 : 1);
    }
    report("read-only at the fork, then writable", result(child));
    report("the parent's byte", area[0]);

    // Read-only stays read-only: this is no page to copy.
    child = fork();
    if (child == 0) {
        *(volatile unsigned char *)area = 2;
        _exit(0);
    }
    report("a write to a read-only page (1000 + signal)", result(child));
    int zero = open("/dev/zero", O_RDONLY);
    report("read into a read-only page", read(zero, area, 1));
    close(zero);
    munmap(area, 2 * PAGE);
}

// The child drops its pages; the parent's stay.
static void dropping_pages(void) {
    unsigned char *area = map(AREA);
    memset(area, 1, AREA);
    pid_t child = fork();
    if (child == 0) {
        int ok = madvise(area, AREA / 2, MADV_DONTNEED) == 0;
        ok = ok && munmap(area + AREA / 2, AREA / 2) == 0;
        ok = ok && all(area, AREA / 2, 0);
        memset(area, 2, AREA / 2);
        _exit(ok ? 0 : 1);
    }
    report("madvise and munmap in the child", result(child));
    check("the parent has all its pages", all(area, AREA, 1));
    munmap(area, AREA);
}

// Several processes write to the same pages at once, on as many CPUs as there are, while the
// parent forks more of them and writes too. Everyone must see their own writes only.
static void at_the_same_time(void) {
    enum { CHILDREN = 8, ROUNDS = 20 };
    unsigned char *area = map(AREA);
    int wrong = 0;
    for (int round = 0; round < ROUNDS; round++) {
        memset(area, 100 + round, AREA);
        pid_t children[CHILDREN];
        for (int i = 0; i < CHILDREN; i++) {
            children[i] = fork();
            if (children[i] == 0) {
                int ok = 1;
                for (int again = 0; again < 3; again++) {
                    memset(area, 1 + i, AREA);
                    ok = ok && all(area, AREA, 1 + i);
                }
                _exit(ok ? 0 : 1);
            }
            // The next child gets this page changed; the ones before must not see it.
            area[i * PAGE] = 200;
        }
        for (int i = 0; i < CHILDREN; i++) {
            wrong += result(children[i]) != 0;
        }
        for (int page = 0; page < PAGES; page++) {
            wrong += area[page * PAGE] != (page < CHILDREN ? 200 : 100 + round);
            wrong += area[page * PAGE + 1] != 100 + round;
        }
    }
    report("processes that saw someone else's writes", wrong);
    munmap(area, AREA);
}

int main(void) {
    // Unbuffered: otherwise a child would inherit (and print again) the parent's buffer.
    setvbuf(stdout, NULL, _IONBF, 0);
    taking_turns();
    written_by_the_kernel();
    kinds_of_memory();
    generations();
    with_mprotect();
    dropping_pages();
    at_the_same_time();
    return 0;
}
