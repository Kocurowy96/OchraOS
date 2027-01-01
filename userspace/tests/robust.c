// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Robust locks (set_robust_list(2)): when a thread ends with one in its hands, the kernel marks
// the lock and wakes the next one who waits, who then learns that what the lock protects may be
// half changed.

#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

static const char *name(int error) {
    switch (error) {
    case 0:
        return "taken";
    case EOWNERDEAD:
        return "taken, but its owner has died";
    case ENOTRECOVERABLE:
        return "lost";
    case EBUSY:
        return "busy";
    default:
        return strerror(error);
    }
}

static void tell(const char *what, int error) {
    printf("%s: %s\n", what, name(error));
    fflush(stdout);
}

static void make(pthread_mutex_t *lock, int shared) {
    pthread_mutexattr_t attributes;
    pthread_mutexattr_init(&attributes);
    pthread_mutexattr_setrobust(&attributes, PTHREAD_MUTEX_ROBUST);
    if (shared) {
        pthread_mutexattr_setpshared(&attributes, PTHREAD_PROCESS_SHARED);
    }
    pthread_mutex_init(lock, &attributes);
}

static void *take_and_end(void *argument) {
    pthread_mutex_lock(argument);
    return NULL;
}

static void *take_three(void *argument) {
    pthread_mutex_t *locks = argument;
    for (int i = 0; i < 3; i++) {
        pthread_mutex_lock(&locks[i]);
    }
    pthread_mutex_unlock(&locks[1]);
    return NULL;
}

static void *wait_for_it(void *argument) {
    int error = pthread_mutex_lock(argument);
    if (error == EOWNERDEAD) {
        pthread_mutex_consistent(argument);
    }
    pthread_mutex_unlock(argument);
    return (void *)(intptr_t)error;
}

static void between_threads(void) {
    pthread_mutex_t lock, locks[3];
    pthread_t thread;
    make(&lock, 0);
    pthread_create(&thread, NULL, take_and_end, &lock);
    pthread_join(thread, NULL);
    tell("a lock of a thread that has ended", pthread_mutex_trylock(&lock));
    report("pthread_mutex_consistent", pthread_mutex_consistent(&lock));
    report("unlock", pthread_mutex_unlock(&lock));
    tell("again", pthread_mutex_lock(&lock));
    pthread_mutex_unlock(&lock);

    pthread_create(&thread, NULL, take_and_end, &lock);
    pthread_join(thread, NULL);
    tell("and once more", pthread_mutex_lock(&lock));
    pthread_mutex_unlock(&lock);
    tell("not made consistent", pthread_mutex_lock(&lock));

    for (int i = 0; i < 3; i++) {
        make(&locks[i], 0);
    }
    pthread_create(&thread, NULL, take_three, locks);
    pthread_join(thread, NULL);
    for (int i = 0; i < 3; i++) {
        tell("one of three", pthread_mutex_trylock(&locks[i]));
    }
}

// The one who dies is another process, in each of the ways to die.
struct shared {
    pthread_mutex_t lock;
    int ready;
};

static void hold(struct shared *shared, int way) {
    pthread_mutex_lock(&shared->lock);
    __atomic_store_n(&shared->ready, 1, __ATOMIC_SEQ_CST);
    usleep(20000);
    switch (way) {
    case 0:
        _exit(0);
    case 1:
        kill(getpid(), SIGKILL);
        break;
    case 2:
        execl("/proc/self/exe", "robust", "again", NULL);
        break;
    default:
        // It ends without letting go, but waits a while: whoever waits must be woken.
        syscall(SYS_exit, 0);
    }
    _exit(1);
}

static void between_processes(void) {
    static const char *const ways[] = {"_exit", "SIGKILL", "execve", "exit"};
    struct shared *shared =
        mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    for (int way = 0; way < 4; way++) {
        make(&shared->lock, 1);
        shared->ready = 0;
        pid_t child = fork();
        if (child == 0) {
            hold(shared, way);
        }
        while (!__atomic_load_n(&shared->ready, __ATOMIC_SEQ_CST)) {
            usleep(500);
        }
        printf("%s: ", ways[way]);
        tell("the lock is", pthread_mutex_trylock(&shared->lock));
        // Two wait: the first one repairs it, and the other gets it as if nothing had happened.
        pthread_t threads[2];
        void *results[2];
        for (int i = 0; i < 2; i++) {
            pthread_create(&threads[i], NULL, wait_for_it, &shared->lock);
        }
        for (int i = 0; i < 2; i++) {
            pthread_join(threads[i], &results[i]);
        }
        int first = (intptr_t)results[0], second = (intptr_t)results[1];
        check("one was told, one was not", (first == EOWNERDEAD && second == 0) ||
                                                (first == 0 && second == EOWNERDEAD));
        waitpid(child, NULL, 0);
    }
    munmap(shared, 4096);
}

static void *hold_and_start_again(void *lock) {
    pthread_mutex_lock(lock);
    execl("/proc/self/exe", "robust", "again", NULL);
    return NULL;
}

// A thread that is not the main one gets the number of the process with execve, before the kernel
// looks at its locks. They have its old number, so they stay locked, for ever.
static void execve_from_a_thread(void) {
    pthread_mutex_t *lock =
        mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    make(lock, 1);
    pid_t child = fork();
    if (child == 0) {
        pthread_t thread;
        pthread_create(&thread, NULL, hold_and_start_again, lock);
        pthread_join(thread, NULL);
        _exit(1);
    }
    waitpid(child, NULL, 0);
    tell("execve from a thread: the lock is", pthread_mutex_trylock(lock));
    munmap(lock, 4096);
}

// The list itself, without the library. An entry is in front of its lock, 8 bytes here.
struct entry {
    struct entry *next;
    uint32_t lock, unused;
};

struct head {
    struct entry *first;
    long offset;
    struct entry *pending;
};

#define WAITERS 0x80000000
#define OWNER_DIED 0x40000000

static struct entry entries[4];
static struct head own_head;
static uint32_t own_id;

// Ends with the list as `kind` says; the thread is one of the library's, which knows nothing of
// this list and so loses its own.
static void *with_a_list(void *argument) {
    long kind = (long)argument;
    own_id = (uint32_t)syscall(SYS_gettid);
    own_head = (struct head){.offset = offsetof(struct entry, lock)};
    own_head.first = (struct entry *)&own_head;
    memset(entries, 0, sizeof entries);
    entries[0].lock = own_id;
    entries[1].lock = own_id | WAITERS;
    entries[2].lock = 1; // somebody else's
    entries[3].lock = own_id;
    switch (kind) {
    case 0:
        own_head.first = &entries[0];
        entries[0].next = &entries[1];
        entries[1].next = &entries[2];
        entries[2].next = (struct entry *)&own_head;
        own_head.pending = &entries[3];
        break;
    case 1:
        // A circle: it must not go on for ever.
        own_head.first = &entries[0];
        entries[0].next = &entries[1];
        entries[1].next = &entries[0];
        break;
    case 2:
        own_head.first = (struct entry *)8;
        break;
    default:
        // The first one is good, what follows is not.
        own_head.first = &entries[0];
        entries[0].next = (struct entry *)0xffff800000000000;
        break;
    }
    if (syscall(SYS_set_robust_list, &own_head, sizeof own_head) != 0) {
        printf("set_robust_list failed\n");
    }
    void *list = NULL;
    size_t size = 0;
    if (syscall(SYS_get_robust_list, 0, &list, &size) != 0 || list != &own_head || size != 24) {
        printf("get_robust_list failed\n");
    }
    return NULL;
}

static const char *state(uint32_t lock) {
    if (lock == own_id) {
        return "untouched";
    } else if (lock == (own_id | WAITERS)) {
        return "untouched, with waiters";
    } else if (lock == OWNER_DIED) {
        return "owner died";
    } else if (lock == (OWNER_DIED | WAITERS)) {
        return "owner died, with waiters";
    }
    return lock == 1 ? "somebody else's" : "something else";
}

static void by_hand(void) {
    static const char *const kinds[] = {"a list", "a circle", "a bad start", "a bad end"};
    for (long kind = 0; kind < 4; kind++) {
        pthread_t thread;
        pthread_create(&thread, NULL, with_a_list, (void *)kind);
        pthread_join(thread, NULL);
        printf("%s: ", kinds[kind]);
        for (int i = 0; i < 4; i++) {
            printf("%s%s", state(entries[i].lock), i < 3 ? "; " : "\n");
        }
    }
    void *list;
    size_t size;
    report("get_robust_list of nobody", syscall(SYS_get_robust_list, 0x3fffffff, &list, &size));
    report("get_robust_list to a bad address", syscall(SYS_get_robust_list, 0, 8, &size));
}

int main(int argc, char **argv) {
    (void)argv;
    if (argc > 1) {
        // The program that came with execve: still the same process, without the lock.
        usleep(30000);
        return 0;
    }
    between_threads();
    between_processes();
    execve_from_a_thread();
    by_hand();
    return 0;
}
