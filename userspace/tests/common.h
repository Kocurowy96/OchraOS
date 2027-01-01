// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Shared by the syscall test programs. Every test prints only what is the same on every
// correct Linux system (results and errno values, never addresses or random numbers), because
// `cargo xtask test` compares its output on OchraOS with its output on the host Linux.

#ifndef OCHRA_TESTS_COMMON_H
#define OCHRA_TESTS_COMMON_H

#include <errno.h>
#include <stdio.h>
#include <sys/mman.h>

// Prints "<what>: <result>", plus errno when the call failed (returned -1), and flushes, so
// the order of lines never depends on how stdout is buffered.
static inline void report(const char *what, long result) {
    if (result == -1) {
        printf("%s: -1 errno %d\n", what, errno);
    } else {
        printf("%s: %ld\n", what, result);
    }
    fflush(stdout);
}

static inline void check(const char *what, int ok) {
    printf("%s: %s\n", what, ok ? "yes" : "no");
    fflush(stdout);
}

// The first address that belongs to no program. That depends on the processor: with five levels of
// page tables (LA57) Linux gives a program addresses up to 2^56, but only if it asks for one above
// 2^47, where they end otherwise (on OchraOS always).
static inline unsigned long first_address_too_high(void) {
    unsigned long end = 1UL << 47;
    void *there = mmap((void *)end, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (there == MAP_FAILED) {
        return end;
    }
    munmap(there, 4096);
    return (unsigned long)there >= end ? 1UL << 56 : end;
}

#endif
