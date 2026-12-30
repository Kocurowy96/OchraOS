// SPDX-License-Identifier: MIT OR Apache-2.0
//
// How threads and processes with several threads end: exit(2) of one thread, exit_group(2),
// signals, execve(2) and fork(2) from a thread, and stopping and continuing all of them.

#define _GNU_SOURCE
#include <dirent.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

static long tid(void) { return syscall(SYS_gettid); }

static void start(void *(*run)(void *), void *argument) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, run, argument) != 0) {
        printf("pthread_create failed\n");
        exit(99);
    }
}

static int count_threads(void) {
    DIR *entries = opendir("/proc/self/task");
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

// What threads may be doing when the end comes.
static void *sleeping(void *argument) {
    for (;;) {
        sleep(100);
    }
    return argument;
}

static void *spinning(void *argument) {
    for (;;) {
        __asm__ volatile("pause");
    }
    return argument;
}

static pthread_mutex_t taken = PTHREAD_MUTEX_INITIALIZER;

static void *locking(void *argument) {
    pthread_mutex_lock(&taken);
    return argument;
}

static int empty_pipe[2];

static void *reading(void *argument) {
    char byte;
    if (read(empty_pipe[0], &byte, 1) < 0) {
        printf("read ended\n");
    }
    return argument;
}

static void *waiting(void *argument) {
    if (fork() == 0) {
        // Ends when the pipe does, with the last process that has the other end.
        close(empty_pipe[1]);
        char byte;
        _exit(read(empty_pipe[0], &byte, 1) == 0 ? 0 : 1);
    }
    wait(NULL);
    return argument;
}

static void busy_process(void) {
    if (pipe(empty_pipe) < 0) {
        exit(98);
    }
    pthread_mutex_lock(&taken);
    start(sleeping, NULL);
    start(spinning, NULL);
    start(locking, NULL);
    start(reading, NULL);
    start(waiting, NULL);
    usleep(20000);
}

// Runs `body` in a process of its own and tells how that ended.
static void in_child(const char *what, void (*body)(void)) {
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        body();
        _exit(97);
    }
    int status = 0;
    if (waitpid(child, &status, 0) != child) {
        printf("%s: waitpid failed\n", what);
    } else if (WIFSIGNALED(status)) {
        printf("%s: signal %d\n", what, WTERMSIG(status));
    } else {
        printf("%s: status %d\n", what, WEXITSTATUS(status));
    }
    fflush(stdout);
}

static void *exit_group_7(void *argument) {
    exit(7);
    return argument;
}

static void from_main(void) {
    busy_process();
    exit(3);
}

static void from_thread(void) {
    busy_process();
    start(exit_group_7, NULL);
    sleeping(NULL);
}

static void *exit_later(void *argument) {
    usleep(30000);
    printf("the main thread has ended, the process has not\n");
    // Its files still tell of it: a zombie.
    char line[256] = "";
    int fd = open("/proc/self/stat", O_RDONLY);
    if (read(fd, line, sizeof line - 1) > 0) {
        printf("its state: %c\n", strrchr(line, ')')[2]);
    }
    report("threads in /proc", count_threads());
    fflush(stdout);
    syscall(SYS_exit, (long)argument);
    return NULL;
}

static void main_first(void) {
    start(exit_later, (void *)9);
    // The same as the last thread's: which of the two the parent hears depends on the version of
    // Linux. (New ones take the last thread's, as OchraOS does.)
    syscall(SYS_exit, 9);
}

static void *exit_group_later(void *argument) {
    usleep(30000);
    exit((int)(long)argument);
}

static void main_first_then_group(void) {
    start(exit_group_later, (void *)11);
    syscall(SYS_exit, 5);
}

static void main_first_then_return(void) {
    // `pthread_exit` in the main thread: the last thread that ends calls exit(0).
    pthread_exit(NULL);
}

static void *raise_term(void *argument) {
    raise(SIGTERM);
    return argument;
}

static void signal_to_thread(void) {
    busy_process();
    start(raise_term, NULL);
    sleeping(NULL);
}

static void *bad_access(void *argument) {
    int *volatile bad = (int *)8;
    *bad = 1;
    return argument;
}

static void fault_in_thread(void) {
    busy_process();
    start(bad_access, NULL);
    sleeping(NULL);
}

static void many_exits(void) {
    // All of them at once: one of the numbers wins, and it is the only one.
    for (long i = 0; i < 10; i++) {
        start(exit_group_later, (void *)21);
    }
    sleeping(NULL);
}

// execve: the program of all threads is replaced, whoever calls it.
static const char *itself;

static void *exec_now(void *argument) {
    char *arguments[] = {"thread_end", "again", argument, NULL};
    execv("/missing", arguments);
    report("execve of a missing file", -1);
    report("threads are still there", count_threads());
    fflush(stdout);
    execv(itself, arguments);
    exit(96);
}

static void exec_from_thread(void) {
    char id[16];
    snprintf(id, sizeof id, "%d", getpid());
    pthread_mutex_lock(&taken);
    start(locking, NULL);
    start(spinning, NULL);
    start(exec_now, id);
    sleeping(NULL);
}

static void exec_from_main(void) {
    char id[16];
    snprintf(id, sizeof id, "%d", getpid());
    pthread_mutex_lock(&taken);
    start(locking, NULL);
    start(spinning, NULL);
    exec_now(id);
}

static void *exec_after_main(void *argument) {
    usleep(30000);
    return exec_now(argument);
}

static void exec_without_main(void) {
    static char id[16];
    snprintf(id, sizeof id, "%d", getpid());
    start(exec_after_main, id);
    start(spinning, NULL);
    syscall(SYS_exit, 5);
}

static atomic_int go;

static void *exec_together(void *argument) {
    char *arguments[] = {"thread_end", "again", argument, "quiet", NULL};
    while (!go) {
    }
    execv(itself, arguments);
    exit(96);
}

static void exec_race(void) {
    char id[16];
    snprintf(id, sizeof id, "%d", getpid());
    for (int i = 0; i < 6; i++) {
        start(exec_together, id);
    }
    go = 1;
    sleeping(NULL);
}

static int after_exec(char **arguments) {
    int same = atoi(arguments[2]) == getpid();
    if (arguments[3] == NULL) {
        check("after execve: the same process", same);
        check("the thread that called it is the main one", tid() == getpid());
        report("threads", count_threads());
    }
    return same && tid() == getpid() && count_threads() == 1 ? 42 : 43;
}

// fork: the child has only the thread that called it.
static void *give_id(void *argument) {
    return (char *)argument + getpid();
}

static void *fork_now(void *argument) {
    pid_t child = fork();
    if (child == 0) {
        check("in the child: this is the main thread", tid() == getpid());
        report("threads", count_threads());
        fflush(stdout);
        // It can have others.
        pthread_t thread;
        pthread_create(&thread, NULL, give_id, NULL);
        void *result;
        pthread_join(thread, &result);
        _exit((long)result == getpid() ? 33 : 34);
    }
    *(pid_t *)argument = child;
    return NULL;
}

static void fork_from_thread(void) {
    pid_t child = 0;
    pthread_t thread;
    start(sleeping, NULL);
    pthread_create(&thread, NULL, fork_now, &child);
    pthread_join(thread, NULL);
    int status = 0;
    // Children belong to the process, not to the thread that made them.
    check("another thread waits for it", waitpid(child, &status, 0) == child);
    report("its status", WEXITSTATUS(status));
    fflush(stdout);
    _exit(0);
}

// Stopping: none of the threads goes on until SIGCONT. (With SIGSTOP, as SIGTSTP does nothing
// where nobody outside the process group could continue it.)
static atomic_long *progress;

static void *advance(void *argument) {
    for (;;) {
        progress[(long)argument]++;
        if ((long)argument == 1) {
            usleep(100);
        }
    }
    return NULL;
}

static void stop_and_continue(void) {
    progress = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        start(advance, (void *)0);
        start(advance, (void *)1);
        start(sleeping, NULL);
        for (;;) {
            pause();
        }
    }
    while (progress[0] == 0 || progress[1] == 0) {
        usleep(1000);
    }
    int good = 0;
    for (int round = 0; round < 10; round++) {
        int status = 0;
        kill(child, SIGSTOP);
        pid_t told = waitpid(child, &status, WUNTRACED);
        long before[2] = {progress[0], progress[1]};
        usleep(12000);
        int still = before[0] == progress[0] && before[1] == progress[1];
        kill(child, SIGCONT);
        int continued = 0;
        waitpid(child, &continued, WCONTINUED);
        while (progress[0] == before[0] || progress[1] == before[1]) {
            usleep(500);
        }
        good += told == child && WIFSTOPPED(status) && still && WIFCONTINUED(continued);
    }
    report("stopped and continued", good);
    // Again before all threads have woken up: every stop is a new one.
    good = 0;
    for (int round = 0; round < 150; round++) {
        int status = 0;
        kill(child, SIGSTOP);
        good += waitpid(child, &status, WUNTRACED) == child && WIFSTOPPED(status);
        kill(child, SIGCONT);
    }
    report("stopped again at once", good);
    // Killed while it is stopped.
    kill(child, SIGSTOP);
    int status = 0;
    waitpid(child, &status, WUNTRACED);
    kill(child, SIGKILL);
    waitpid(child, &status, 0);
    check("killed while stopped", WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
    // Told to go on while a thread is just about to stop the others: it must not do so then, or
    // the process would stay stopped with nobody to continue it. That takes the right moment,
    // so the time between the two signals varies.
    child = fork();
    if (child == 0) {
        start(sleeping, NULL);
        sleeping(NULL);
    }
    int late = 0;
    for (int round = 0; round < 8000; round++) {
        kill(child, SIGSTOP);
        for (volatile int wait = 0; wait < round % 500 * 100; wait++) {
        }
        kill(child, SIGCONT);
        for (volatile int wait = 0; wait < 20000; wait++) {
        }
        status = 0;
        late += waitpid(child, &status, WUNTRACED | WCONTINUED | WNOHANG) > 0 && WIFSTOPPED(status);
    }
    report("stopped after it was continued", late);
    kill(child, SIGKILL);
    waitpid(child, &status, 0);
}

static void killed_from_outside(void) {
    fflush(stdout);
    int good = 0;
    for (int round = 0; round < 10; round++) {
        pid_t child = fork();
        if (child == 0) {
            busy_process();
            sleeping(NULL);
        }
        usleep(round * 4000);
        kill(child, SIGKILL);
        int status = 0;
        good += waitpid(child, &status, 0) == child && WIFSIGNALED(status) &&
                WTERMSIG(status) == SIGKILL;
    }
    report("processes with threads killed", good);
}

int main(int argc, char **argv) {
    if (argc > 1) {
        return after_exec(argv);
    }
    itself = (const char *)getauxval(AT_EXECFN);
    in_child("exit in the main thread", from_main);
    in_child("exit in another one", from_thread);
    in_child("only the main thread ends", main_first);
    in_child("then another one calls exit", main_first_then_group);
    in_child("pthread_exit in the main thread", main_first_then_return);
    in_child("SIGTERM in a thread", signal_to_thread);
    in_child("a bad access in a thread", fault_in_thread);
    in_child("ten at once", many_exits);
    in_child("execve in a thread", exec_from_thread);
    in_child("execve in the main thread", exec_from_main);
    in_child("execve when the main thread has ended", exec_without_main);
    in_child("execve in six threads at once", exec_race);
    in_child("fork in a thread", fork_from_thread);
    stop_and_continue();
    killed_from_outside();
    // Nobody is left behind.
    report("children left", waitpid(-1, NULL, WNOHANG));
    return 0;
}
