// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Threads on several CPUs that use, unmap and protect the same pages at the same time. Each CPU
// remembers translations of its own (the TLB), so a change that does not reach all of them shows
// here: as a write to a page that is read-only by now, or as old contents.

#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

enum { PAGE = 4096, THREADS = 4 };

static pthread_barrier_t barrier;

static void run(void *(*body)(void *), int count) {
    pthread_t threads[THREADS];
    for (long i = 0; i < count; i++) {
        if (pthread_create(&threads[i], NULL, body, (void *)i) != 0) {
            printf("pthread_create failed\n");
            exit(1);
        }
    }
    for (int i = 0; i < count; i++) {
        pthread_join(threads[i], NULL);
    }
}

static char *map(size_t pages, int protection, int flags, int fd) {
    char *memory = mmap(NULL, pages * PAGE, protection, flags, fd, 0);
    if (memory == MAP_FAILED) {
        perror("mmap");
        exit(1);
    }
    return memory;
}

// All threads touch the same page for the first time at once: they must end up with one page,
// not each with its own, or some of the bytes would be lost.
enum { PAGES = 64, TIMES = 30 };
static char *fresh;
static atomic_int wrong;

static void *touch_together(void *argument) {
    long me = (long)argument;
    for (int time = 0; time < TIMES; time++) {
        if (pthread_barrier_wait(&barrier) == PTHREAD_BARRIER_SERIAL_THREAD) {
            // The next kind of memory: empty, a private file, shared. Also the zero page first.
            int kind = time % 3, fd = kind == 1 ? open("/proc/self/exe", O_RDONLY) : -1;
            fresh = map(PAGES, PROT_READ | PROT_WRITE,
                        kind == 1 ? MAP_PRIVATE : (kind == 2 ? MAP_SHARED : MAP_PRIVATE) |
                                                      MAP_ANONYMOUS, fd);
            if (fd >= 0) {
                close(fd);
            }
        }
        pthread_barrier_wait(&barrier);
        for (int page = 0; page < 4; page++) {
            volatile char *place = fresh + page * PAGE;
            if (time % 2) {
                (void)place[100];
            }
            place[me] = (char)(me + 1);
        }
        pthread_barrier_wait(&barrier);
        for (int page = 0; page < 4; page++) {
            for (int i = 0; i < THREADS; i++) {
                wrong += fresh[page * PAGE + i] != i + 1;
            }
        }
        if (pthread_barrier_wait(&barrier) == PTHREAD_BARRIER_SERIAL_THREAD) {
            munmap(fresh, PAGES * PAGE);
        }
        pthread_barrier_wait(&barrier);
    }
    return NULL;
}

// The same with pages that a child has too, since a fork: each write needs a copy, but one for
// all threads, and the child must not see any of it.
static char *common;

static void *write_common(void *argument) {
    long me = (long)argument;
    pthread_barrier_wait(&barrier);
    for (int page = 0; page < PAGES; page++) {
        common[page * PAGE + me] = (char)(me + 1);
    }
    return NULL;
}

static void copies(void) {
    int bad = 0;
    for (int time = 0; time < 8; time++) {
        common = map(PAGES, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1);
        memset(common, 9, PAGES * PAGE);
        int go[2];
        if (pipe(go) < 0) {
            return;
        }
        pid_t child = fork();
        if (child == 0) {
            char byte;
            close(go[1]);
            read(go[0], &byte, 1);
            for (int i = 0; i < PAGES * PAGE; i++) {
                if (common[i] != 9) {
                    _exit(1);
                }
            }
            _exit(0);
        }
        run(write_common, THREADS);
        close(go[0]);
        close(go[1]);
        int status = 0;
        waitpid(child, &status, 0);
        bad += status != 0;
        for (int page = 0; page < PAGES; page++) {
            for (int i = 0; i < THREADS; i++) {
                bad += common[page * PAGE + i] != i + 1;
            }
            bad += common[page * PAGE + THREADS] != 9;
        }
        munmap(common, PAGES * PAGE);
    }
    report("wrong bytes after copying", bad);
}

// mprotect: as soon as it returns, no CPU may write there any more.
static volatile _Atomic long *guarded;
static atomic_int stop;
static __thread sigjmp_buf back;
static atomic_long faults;

static void on_fault(int number) {
    faults++;
    siglongjmp(back, number);
}

static void *keep_writing(void *argument) {
    long me = (long)argument;
    while (!stop) {
        if (sigsetjmp(back, 1) == 0) {
            while (!stop) {
                guarded[me * 8]++;
            }
        }
    }
    return NULL;
}

static void protecting(void) {
    pthread_t threads[3];
    guarded = (void *)map(1, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1);
    signal(SIGSEGV, on_fault);
    for (long i = 0; i < 3; i++) {
        pthread_create(&threads[i], NULL, keep_writing, (void *)i);
    }
    int changed = 0, stuck = 0;
    for (int time = 0; time < 100; time++) {
        long before[3];
        mprotect((void *)guarded, PAGE, PROT_READ);
        for (int i = 0; i < 3; i++) {
            before[i] = guarded[i * 8];
        }
        for (volatile int wait = 0; wait < 20000; wait++) {
        }
        // Now and then until one of them has run into it, however few CPUs there are.
        long earlier = faults;
        for (int left = 5000; time % 50 == 0 && faults == earlier && left > 0; left--) {
            usleep(1000);
        }
        for (int i = 0; i < 3; i++) {
            changed += guarded[i * 8] != before[i];
        }
        mprotect((void *)guarded, PAGE, PROT_READ | PROT_WRITE);
        // And afterwards they can again.
        for (int i = 0; i < 3 && time % 10 == 0; i++) {
            int left = 5000;
            while (guarded[i * 8] == before[i] && --left > 0) {
                usleep(1000);
            }
            stuck += left == 0;
        }
    }
    stop = 1;
    for (int i = 0; i < 3; i++) {
        pthread_join(threads[i], NULL);
    }
    signal(SIGSEGV, SIG_DFL);
    report("writes to a page that was read-only", changed);
    report("threads that could not write again", stuck);
    check("some of them ran into it", faults > 0);
    munmap((void *)guarded, PAGE);
}

// munmap, and something else at the same address: everyone must see the new page.
static int *_Atomic place;
static atomic_long version;
static atomic_int seen;

static void *keep_reading(void *argument) {
    long last = 0;
    while (!stop) {
        long now = version;
        if (now != last) {
            last = now;
            wrong += *place != now;
            seen++;
        }
    }
    return argument;
}

static void replacing(void) {
    pthread_t threads[3];
    stop = 0;
    wrong = 0;
    place = (int *)map(1, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1);
    for (int i = 0; i < 3; i++) {
        pthread_create(&threads[i], NULL, keep_reading, NULL);
    }
    char *elsewhere = map(1, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1);
    for (long now = 1; now <= 500; now++) {
        switch (now % 5) {
        case 0: // another page over the old one
            mmap(place, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
            break;
        case 1: // first nothing, then another page
            munmap(place, PAGE);
            mmap(place, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
            break;
        case 2: // the contents thrown away
            madvise(place, PAGE, MADV_DONTNEED);
            break;
        case 3: // the page moved away, where it keeps its contents, and another one here
            mremap(place, PAGE, PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, elsewhere);
            mmap(place, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
            break;
        default: { // a page that is moved here from elsewhere
            int *from = (int *)map(1, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1);
            *from = 5;
            mremap(from, PAGE, PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, place);
            break;
        }
        }
        *place = (int)now;
        seen = 0;
        version = now;
        while (seen < 3) {
        }
    }
    stop = 1;
    for (int i = 0; i < 3; i++) {
        pthread_join(threads[i], NULL);
    }
    report("old contents seen", wrong);
}

// Everyone maps, fills, checks and unmaps memory of its own, all in the same address space.
static void *busy_with_own(void *argument) {
    unsigned random = (unsigned)(long)argument + 1;
    char *mine[8] = {0};
    size_t sizes[8] = {0};
    for (int i = 0; i < 500; i++) {
        random = random * 1103515245 + 12345;
        int slot = random >> 16 & 7;
        if (mine[slot]) {
            for (size_t at = 0; at < sizes[slot]; at += PAGE) {
                wrong += mine[slot][at] != (char)(slot + 16 * (long)argument);
            }
            munmap(mine[slot], sizes[slot]);
        }
        size_t pages = 1 + (random >> 20 & 15);
        sizes[slot] = pages * PAGE;
        mine[slot] = map(pages, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1);
        wrong += mine[slot][0] != 0 || mine[slot][sizes[slot] - 1] != 0;
        for (size_t at = 0; at < sizes[slot]; at += PAGE) {
            mine[slot][at] = (char)(slot + 16 * (long)argument);
        }
    }
    for (int slot = 0; slot < 8; slot++) {
        if (mine[slot]) {
            munmap(mine[slot], sizes[slot]);
        }
    }
    return NULL;
}

// A process that forks while its other threads work: the child has a sound copy.
static void *keep_changing(void *argument) {
    long me = (long)argument;
    while (!stop) {
        for (int page = 0; page < 16; page++) {
            common[(me * 16 + page) * PAGE]++;
        }
    }
    return NULL;
}

static void forking(void) {
    pthread_t threads[2];
    stop = 0;
    common = map(PAGES, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1);
    memset(common + 48 * PAGE, 3, 16 * PAGE);
    for (long i = 0; i < 2; i++) {
        pthread_create(&threads[i], NULL, keep_changing, (void *)i);
    }
    int good = 0;
    for (int time = 0; time < 15; time++) {
        pid_t child = fork();
        if (child == 0) {
            // Nobody else runs here: nothing changes any more.
            char first[32];
            int same = 1;
            for (int page = 0; page < 32; page++) {
                first[page] = common[page * PAGE];
            }
            usleep(1000);
            for (int page = 0; page < 32; page++) {
                same &= first[page] == common[page * PAGE];
            }
            for (int page = 48; page < 64; page++) {
                same &= common[page * PAGE + 7] == 3;
            }
            _exit(same ? 0 : 1);
        }
        int status = 1;
        waitpid(child, &status, 0);
        good += status == 0;
    }
    stop = 1;
    for (int i = 0; i < 2; i++) {
        pthread_join(threads[i], NULL);
    }
    report("sound children", good);
}

int main(void) {
    pthread_barrier_init(&barrier, NULL, THREADS);
    run(touch_together, THREADS);
    report("bytes lost in fresh pages", wrong);
    copies();
    protecting();
    replacing();
    wrong = 0;
    run(busy_with_own, THREADS);
    report("wrong bytes in own memory", wrong);
    forking();
    return 0;
}
