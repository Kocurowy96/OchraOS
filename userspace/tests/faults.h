// SPDX-License-Identifier: MIT OR Apache-2.0
//
// For the tests of mapped memory: touches an address and says which signal that gave.

#ifndef OCHRA_TESTS_FAULTS_H
#define OCHRA_TESTS_FAULTS_H

#include <setjmp.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <sys/mman.h>

#include "common.h"

#define PAGE 4096L
#define READ_WRITE (PROT_READ | PROT_WRITE)

static sigjmp_buf recover;
static volatile int fault_signal, fault_code;
static void *volatile fault_address;

static void on_fault(int signal, siginfo_t *info, void *context) {
    (void)context;
    fault_signal = signal;
    fault_code = info->si_code;
    fault_address = info->si_addr;
    siglongjmp(recover, 1);
}

static inline void catch_faults(void) {
    struct sigaction action = {0};
    action.sa_sigaction = on_fault;
    action.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &action, NULL);
    sigaction(SIGBUS, &action, NULL);
}

// Touches `address` and prints what happened. `how`: 'r'ead or 'w'rite (a 1).
static inline void touch(const char *what, void *address, char how) {
    fault_signal = 0;
    if (sigsetjmp(recover, 1) == 0) {
        if (how == 'r') {
            (void)*(volatile unsigned char *)address;
        } else {
            *(volatile unsigned char *)address = 1;
        }
    }
    const char *name = "another signal or code";
    if (fault_signal == 0) {
        name = "no fault";
    } else if (fault_signal == SIGSEGV && fault_code == SEGV_MAPERR) {
        name = "SEGV_MAPERR";
    } else if (fault_signal == SIGSEGV && fault_code == SEGV_ACCERR) {
        name = "SEGV_ACCERR";
    } else if (fault_signal == SIGBUS && fault_code == BUS_ADRERR) {
        name = "BUS_ADRERR";
    }
    int elsewhere = fault_signal && fault_address != address;
    printf("%s: %s%s\n", what, name, elsewhere ? " at another address" : "");
    fflush(stdout);
}

// Whether all of `area` holds `value`.
static inline int all(const void *area, long size, unsigned char value) {
    const unsigned char *bytes = area;
    for (long i = 0; i < size; i++) {
        if (bytes[i] != value) {
            return 0;
        }
    }
    return 1;
}

#endif
