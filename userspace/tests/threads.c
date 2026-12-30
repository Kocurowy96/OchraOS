// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Threads of the C library (clone(2) with CLONE_THREAD, futex(2)): IDs, what they share and what
// each has for itself, joining and detaching, locks, condition variables, barriers, cancelling,
// and what /proc tells about them.

#define _GNU_SOURCE
#include <dirent.h>
#include <fcntl.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

static long tid(void) { return syscall(SYS_gettid); }

static pthread_t start(void *(*run)(void *), void *argument) {
    pthread_t thread;
    int error = pthread_create(&thread, NULL, run, argument);
    if (error != 0) {
        printf("pthread_create: error %d\n", error);
        exit(1);
    }
    return thread;
}

static void *join(pthread_t thread) {
    void *result = NULL;
    pthread_join(thread, &result);
    return result;
}

// How many directories there are in /proc/<process>/task.
static int count_threads(const char *path) {
    DIR *entries = opendir(path);
    struct dirent *entry;
    int count = 0;
    while (entries && (entry = readdir(entries))) {
        count += entry->d_name[0] != '.';
    }
    if (entries) {
        closedir(entries);
    }
    return count;
}

// A line of a file in /proc that starts with `name`, without the name.
static long number_in(const char *path, const char *name) {
    char line[256];
    long number = -2;
    FILE *file = fopen(path, "r");
    while (file && fgets(line, sizeof line, file)) {
        if (strncmp(line, name, strlen(name)) == 0) {
            number = strtol(line + strlen(name), NULL, 10);
        }
    }
    if (file) {
        fclose(file);
    }
    return number;
}

static __thread int own = 1;
static long ids[2];

static void *look_around(void *argument) {
    ids[0] = getpid();
    ids[1] = tid();
    own += 10;
    return (char *)argument + own;
}

static void identity(void) {
    char base[1];
    check("the main thread has the process's ID", tid() == getpid());
    char *result = join(start(look_around, base));
    check("another thread is in the same process", ids[0] == getpid());
    check("and has an ID of its own", ids[1] != getpid() && ids[1] > 0);
    report("its thread-local variable, and its result", result - base);
    report("the main thread's variable", own);
    check("set_tid_address gives the ID", syscall(SYS_set_tid_address, NULL) == tid());
}

// Files, the current directory, the umask and memory belong to all of them.
static int shared_fd = -1;
static char *shared_page;

static void *change_things(void *argument) {
    (void)argument;
    shared_fd = open("/dev/null", O_RDONLY | O_CLOEXEC);
    if (chdir("/proc") < 0) {
        printf("chdir failed\n");
    }
    umask(0123);
    shared_page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    strcpy(shared_page, "from the other thread");
    return NULL;
}

static void shared(void) {
    char directory[64], byte;
    join(start(change_things, NULL));
    report("read from its file", read(shared_fd, &byte, 1));
    check("its directory", getcwd(directory, sizeof directory) && !strcmp(directory, "/proc"));
    check("its umask", umask(022) == 0123);
    printf("its memory: %s\n", shared_page);
    munmap(shared_page, 4096);
    close(shared_fd);
}

// The mask, the name and the nice value are copied from the one that starts it, and then its own.
static pthread_barrier_t both;

static void *change_own(void *argument) {
    (void)argument;
    char name[16] = "";
    sigset_t set;
    pthread_sigmask(SIG_BLOCK, NULL, &set);
    check("the mask is inherited", sigismember(&set, SIGUSR2) && !sigismember(&set, SIGUSR1));
    sigfillset(&set);
    pthread_sigmask(SIG_SETMASK, &set, NULL);
    prctl(PR_GET_NAME, name);
    printf("the name is inherited: %s\n", name);
    prctl(PR_SET_NAME, "another");
    report("the nice value is inherited", getpriority(PRIO_PROCESS, 0));
    report("setpriority", setpriority(PRIO_PROCESS, 0, 7));
    stack_t stack;
    report("sigaltstack", sigaltstack(NULL, &stack));
    check("the alternate stack is not", stack.ss_flags == SS_DISABLE);

    char path[64];
    snprintf(path, sizeof path, "/proc/self/task/%ld/status", tid());
    check("/proc: its ID", number_in(path, "Pid:") == tid());
    check("/proc: the process's ID", number_in(path, "Tgid:") == getpid());
    report("/proc: how many threads", number_in(path, "Threads:"));
    check("/proc/thread-self", number_in("/proc/thread-self/status", "Pid:") == tid());
    check("/proc/self is the process", number_in("/proc/self/status", "Pid:") == getpid());
    pthread_barrier_wait(&both);
    pthread_barrier_wait(&both);
    return NULL;
}

static void separate(void) {
    static char alternate[32768];
    stack_t stack = {.ss_sp = alternate, .ss_size = sizeof alternate};
    char name[16] = "", path[64], line[32] = "";
    sigset_t set;
    sigaltstack(&stack, NULL);
    sigemptyset(&set);
    sigaddset(&set, SIGUSR2);
    pthread_sigmask(SIG_SETMASK, &set, NULL);
    prctl(PR_SET_NAME, "the first");
    setpriority(PRIO_PROCESS, 0, 3);
    pthread_barrier_init(&both, NULL, 2);
    pthread_t thread = start(change_own, NULL);
    pthread_barrier_wait(&both);

    pthread_sigmask(SIG_BLOCK, NULL, &set);
    check("the main thread's mask", !sigismember(&set, SIGUSR1) && sigismember(&set, SIGUSR2));
    prctl(PR_GET_NAME, name);
    printf("the main thread's name: %s\n", name);
    report("the main thread's nice value", getpriority(PRIO_PROCESS, 0));
    report("directories in /proc/self/task", count_threads("/proc/self/task"));
    // Any thread may change the name of another one of its process.
    int other = 0;
    DIR *entries = opendir("/proc/self/task");
    for (struct dirent *entry; (entry = readdir(entries));) {
        if (atoi(entry->d_name) > getpid()) {
            other = atoi(entry->d_name);
        }
    }
    closedir(entries);
    snprintf(path, sizeof path, "/proc/self/task/%d/comm", other);
    int fd = open(path, O_RDWR);
    report("read its name", read(fd, line, sizeof line - 1));
    printf("it is %s", line);
    report("write its name", write(fd, "renamed", 7));
    report("its nice value, by its ID", getpriority(PRIO_PROCESS, other));
    pthread_barrier_wait(&both);
    join(thread);
    // The directory is gone as soon as the thread is, which is a moment after the join.
    for (int i = 0; i < 1000 && access(path, F_OK) == 0; i++) {
        usleep(1000);
    }
    report("its file after its end", access(path, F_OK));
    report("reading the one that is open", pread(fd, line, 1, 0));
    close(fd);
    report("its nice value after its end", getpriority(PRIO_PROCESS, other));
    sigemptyset(&set);
    pthread_sigmask(SIG_SETMASK, &set, NULL);
}

// Locks: without them, some of the additions would be lost.
enum { THREADS = 8, ROUNDS = 20000 };
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_rwlock_t rwlock = PTHREAD_RWLOCK_INITIALIZER;
static pthread_barrier_t barrier;
static long counter, guarded, serial;

static void *count(void *argument) {
    (void)argument;
    for (int i = 0; i < ROUNDS; i++) {
        pthread_mutex_lock(&lock);
        counter++;
        pthread_mutex_unlock(&lock);
    }
    for (int i = 0; i < ROUNDS / 10; i++) {
        pthread_rwlock_wrlock(&rwlock);
        guarded++;
        pthread_rwlock_unlock(&rwlock);
        pthread_rwlock_rdlock(&rwlock);
        pthread_rwlock_unlock(&rwlock);
    }
    for (int i = 0; i < 100; i++) {
        if (pthread_barrier_wait(&barrier) == PTHREAD_BARRIER_SERIAL_THREAD) {
            __atomic_add_fetch(&serial, 1, __ATOMIC_RELAXED);
        }
    }
    return NULL;
}

static void locks(void) {
    pthread_t threads[THREADS];
    pthread_barrier_init(&barrier, NULL, THREADS);
    for (int i = 0; i < THREADS; i++) {
        threads[i] = start(count, NULL);
    }
    for (int i = 0; i < THREADS; i++) {
        join(threads[i]);
    }
    report("counted with a mutex", counter);
    report("counted with a read-write lock", guarded);
    report("barriers passed", serial);
}

// A queue between three producers and three consumers: condition variables.
static pthread_cond_t not_empty = PTHREAD_COND_INITIALIZER, not_full = PTHREAD_COND_INITIALIZER;
static long queue[4], queued, sum;

static void *produce(void *argument) {
    for (long i = 1; i <= 2000; i++) {
        pthread_mutex_lock(&lock);
        while (queued == 4) {
            pthread_cond_wait(&not_full, &lock);
        }
        queue[queued++] = i;
        pthread_cond_signal(&not_empty);
        pthread_mutex_unlock(&lock);
    }
    return argument;
}

static void *consume(void *argument) {
    for (;;) {
        pthread_mutex_lock(&lock);
        while (queued == 0) {
            pthread_cond_wait(&not_empty, &lock);
        }
        long value = queue[--queued];
        sum += value;
        pthread_cond_broadcast(&not_full);
        pthread_mutex_unlock(&lock);
        if (value == 0) {
            return argument;
        }
    }
}

static void conditions(void) {
    pthread_t producers[3], consumers[3];
    for (int i = 0; i < 3; i++) {
        consumers[i] = start(consume, NULL);
        producers[i] = start(produce, NULL);
    }
    for (int i = 0; i < 3; i++) {
        join(producers[i]);
    }
    for (int i = 0; i < 3; i++) {
        pthread_mutex_lock(&lock);
        while (queued == 4) {
            pthread_cond_wait(&not_full, &lock);
        }
        // Below the others: it is taken last.
        memmove(queue + 1, queue, queued * sizeof *queue);
        queue[0] = 0;
        queued++;
        pthread_cond_signal(&not_empty);
        pthread_mutex_unlock(&lock);
    }
    for (int i = 0; i < 3; i++) {
        join(consumers[i]);
    }
    report("sum of what went through the queue", sum);

    struct timespec until;
    clock_gettime(CLOCK_REALTIME, &until);
    until.tv_nsec += 20000000;
    if (until.tv_nsec >= 1000000000) {
        until.tv_nsec -= 1000000000;
        until.tv_sec++;
    }
    pthread_mutex_lock(&lock);
    int error;
    while ((error = pthread_cond_timedwait(&not_empty, &lock, &until)) == 0) {
    }
    pthread_mutex_unlock(&lock);
    check("pthread_cond_timedwait times out", error == ETIMEDOUT);
}

// Threads that nobody joins, and those that are cancelled while they wait.
static sem_t done;

static void *finish(void *argument) {
    sem_post(&done);
    return argument;
}

static atomic_int cleaned;

static void clean_up(void *argument) {
    (void)argument;
    cleaned++;
}

static void *wait_for_ever(void *argument) {
    pthread_cleanup_push(clean_up, NULL);
    sem_post(&done);
    for (;;) {
        pause();
    }
    pthread_cleanup_pop(0);
    return argument;
}

static void ends(void) {
    sem_init(&done, 0, 0);
    pthread_attr_t detached;
    pthread_attr_init(&detached);
    pthread_attr_setdetachstate(&detached, PTHREAD_CREATE_DETACHED);
    for (int i = 0; i < 200; i++) {
        pthread_t thread;
        if (pthread_create(&thread, &detached, finish, NULL) != 0) {
            printf("detached thread %d failed\n", i);
        }
        sem_wait(&done);
    }
    printf("200 detached threads ended\n");
    pthread_t thread = start(wait_for_ever, NULL);
    sem_wait(&done);
    report("pthread_cancel", pthread_cancel(thread));
    check("a cancelled thread's result", join(thread) == PTHREAD_CANCELED);
    report("its clean-up ran", cleaned);
    for (int i = 0; i < 1000 && count_threads("/proc/self/task") != 1; i++) {
        usleep(1000);
    }
    report("threads left", count_threads("/proc/self/task"));
}

// Many at the same time, each with its own stack in use.
static void *use_stack(void *argument) {
    volatile char room[20000];
    memset((char *)room, (long)argument, sizeof room);
    pthread_barrier_wait(&barrier);
    long total = 0;
    for (unsigned i = 0; i < sizeof room; i += 1000) {
        total += room[i];
    }
    return (void *)total;
}

static void many(void) {
    enum { MANY = 60 };
    pthread_t threads[MANY];
    pthread_barrier_destroy(&barrier);
    pthread_barrier_init(&barrier, NULL, MANY);
    long total = 0;
    for (long i = 0; i < MANY; i++) {
        threads[i] = start(use_stack, (void *)i);
    }
    for (int i = 0; i < MANY; i++) {
        total += (long)join(threads[i]);
    }
    report("sum over 60 stacks", total);
}

// The time of one thread, and of all.
static double seconds(clockid_t clock) {
    struct timespec time = {0};
    clock_gettime(clock, &time);
    return time.tv_sec + time.tv_nsec / 1e9;
}

static double used_by_thread;

static void *work(void *argument) {
    while (seconds(CLOCK_THREAD_CPUTIME_ID) < 0.15) {
    }
    used_by_thread = seconds(CLOCK_THREAD_CPUTIME_ID);
    struct rusage usage;
    getrusage(RUSAGE_THREAD, &usage);
    double total = usage.ru_utime.tv_sec + usage.ru_stime.tv_sec +
                   (usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) / 1e6;
    check("RUSAGE_THREAD agrees", total >= used_by_thread - 0.02);
    return argument;
}

static void times(void) {
    double process = seconds(CLOCK_PROCESS_CPUTIME_ID), main = seconds(CLOCK_THREAD_CPUTIME_ID);
    pthread_t thread = start(work, NULL);
    clockid_t clock;
    report("pthread_getcpuclockid", pthread_getcpuclockid(thread, &clock));
    check("its clock can be read", seconds(clock) >= 0);
    join(thread);
    check("the thread's time", used_by_thread >= 0.15);
    check("counts for the process, also later", seconds(CLOCK_PROCESS_CPUTIME_ID) - process >= 0.15);
    check("not for the main thread", seconds(CLOCK_THREAD_CPUTIME_ID) - main < 0.1);
}

int main(void) {
    identity();
    shared();
    separate();
    locks();
    conditions();
    ends();
    many();
    times();
    return 0;
}
