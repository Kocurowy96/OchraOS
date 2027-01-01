// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Numbers of processes that are used again: whoever remembers an old one must not meet the new
// process that has it. With /proc/sys/kernel/pid_max set to 301 or a little more, only 300 and
// the few after it are given out, so a number comes back at once.
//
// Run by /init, as root. Not one of /tests, which are compared with the host: before Linux 6.14
// pid_max counts for the whole machine, and with 301 nothing could be started there any more. It
// checks its results itself, prints a line for each check that fails, and ends with
// "numbers: all N checks passed". On a newer Linux it can be tried in a namespace of its own:
//
//     unshare --user --map-root-user --map-auto --pid --fork --mount-proc sh -c './numbers; :'
//
// Covered: pid_max (proc_sys_kernel(5)); EAGAIN from fork(2) and clone(2), and that they work
// again; groups, sessions and zombies that keep a number; threads and execve(2) that give one
// back; a terminal, wait4(2), /proc and pidfd_open(2) that remember an old one, also thousands of
// descriptors at once; fork and exit on all CPUs.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#define SETTING "/proc/sys/kernel/pid_max"
#define LIMIT 4194304
// After the first time around, lower numbers are not given out.
#define FIRST 300

// Shared with the children, whose checks count too.
static struct {
    atomic_int checks, failures;
    // The last check, for when the next one hangs.
    const char *_Atomic last;
    atomic_int used[1024];
    atomic_int wrong, rounds;
} *shared;

static void expect(const char *what, int ok) {
    int error = errno;
    shared->checks++;
    shared->last = what;
    if (!ok) {
        shared->failures++;
        printf("numbers: FAILED %s (errno %d)\n", what, error);
        fflush(stdout);
    }
}

static long long now_ms(void) {
    struct timespec time;
    clock_gettime(CLOCK_MONOTONIC, &time);
    return time.tv_sec * 1000LL + time.tv_nsec / 1000000;
}

// Writes `text` to pid_max; 0 or an errno value.
static int write_max(const char *text) {
    int fd = open(SETTING, O_WRONLY);
    if (fd < 0) {
        return errno;
    }
    int error = write(fd, text, strlen(text)) < 0 ? errno : 0;
    close(fd);
    return error;
}

static long read_max(void) {
    char text[32] = "";
    int fd = open(SETTING, O_RDONLY);
    read(fd, text, sizeof text - 1);
    close(fd);
    return atol(text);
}

// From now on `count` numbers are given out, from FIRST on.
static void allow(int count) {
    char text[16];
    snprintf(text, sizeof text, "%d\n", FIRST + count);
    expect("set pid_max", write_max(text) == 0);
}

// fork(2), until a number is free: one that somebody else waits for, or a thread that has ended,
// comes back a moment later. Without a number after two seconds, -1.
static pid_t fork_soon(void) {
    long long end = now_ms() + 2000;
    pid_t child;
    while ((child = fork()) < 0 && errno == EAGAIN && now_ms() < end) {
        sched_yield();
    }
    return child;
}

// A child that does nothing until it is killed.
static pid_t idle_child(void) {
    pid_t child = fork_soon();
    if (child == 0) {
        for (;;) {
            pause();
        }
    }
    return child;
}

static void end_child(pid_t child) {
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
}

static int no_number_left(void) {
    pid_t child = fork();
    if (child == 0) {
        _exit(0);
    }
    if (child > 0) {
        waitpid(child, NULL, 0);
        return 0;
    }
    return errno == EAGAIN;
}

// Runs `body` in a child and waits for it. Its session, its threads and the program that it
// becomes would be in the way of the next check.
static void in_child(const char *what, void (*body)(void)) {
    pid_t child = fork_soon();
    if (child == 0) {
        body();
        _exit(0);
    }
    int status = -1;
    waitpid(child, &status, 0);
    expect(what, child > 0 && status == 0);
}

static void tell(int fd) {
    write(fd, "x", 1);
}

static int hear(int fd) {
    char byte;
    return read(fd, &byte, 1) == 1;
}

static void too_long(int signal) {
    (void)signal;
    printf("numbers: FAILED it hangs after \"%s\"\n", shared->last);
    fflush(stdout);
    // The shell that started this needs numbers as well.
    write_max("4194304");
    _exit(1);
}

static void setting(void) {
    expect("pid_max at first", read_max() == LIMIT);
    expect("300 is too small", write_max("300") == EINVAL);
    expect("0 is too small", write_max("0") == EINVAL);
    expect("one above the limit", write_max("4194305") == EINVAL);
    expect("2^32 + 400", write_max("4294967696") == EINVAL);
    expect("not a number", write_max("many") == EINVAL);
    expect("still the same", read_max() == LIMIT);
    expect("the limit", write_max("4194304") == 0);
    pid_t child = fork_soon();
    if (child == 0) {
        expect("another user", setgid(1000) == 0 && setuid(1000) == 0);
        expect("may not write it", write_max("400") == EACCES);
        expect("may read it", read_max() == LIMIT);
        _exit(0);
    }
    waitpid(child, NULL, 0);
    expect("nor did it", read_max() == LIMIT);
}

static void in_a_circle(void) {
    allow(100);
    // At the start of a system the low numbers are not used up yet.
    pid_t last = 0;
    while (last < FIRST) {
        last = fork_soon();
        if (last == 0) {
            _exit(0);
        }
        waitpid(last, NULL, 0);
    }
    int in_order = 1, around = 0, low = 0;
    for (int i = 0; i < 250; i++) {
        pid_t child = fork_soon();
        if (child == 0) {
            _exit(0);
        }
        waitpid(child, NULL, 0);
        in_order &= child == last + 1 || child < last;
        around += child < last;
        low += child < FIRST || child >= FIRST + 100;
        last = child;
    }
    expect("the next number, not the lowest free one", in_order);
    expect("around twice or three times", around == 2 || around == 3);
    expect("from 300 up to pid_max", low == 0);
}

static void *nothing(void *argument) {
    return argument;
}

static void none_left(void) {
    allow(1);
    pid_t child = idle_child();
    expect("the only number", child == FIRST);
    expect("no number for a process", no_number_left());
    pthread_t thread;
    expect("nor for a thread", pthread_create(&thread, NULL, nothing, NULL) == EAGAIN);
    kill(child, SIGKILL);
    siginfo_t info;
    waitid(P_PID, child, &info, WEXITED | WNOWAIT);
    expect("a zombie has its number", no_number_left());
    waitpid(child, NULL, 0);
    expect("and then it is free", !no_number_left());
    for (int i = 0; i < 20; i++) {
        pid_t again = fork_soon();
        if (again == 0) {
            _exit(0);
        }
        if (again != FIRST || waitpid(again, NULL, 0) != FIRST) {
            expect("the same number each time", 0);
        }
    }
    int error;
    long long end = now_ms() + 2000;
    while ((error = pthread_create(&thread, NULL, nothing, NULL)) == EAGAIN && now_ms() < end) {
    }
    expect("a thread gets it", error == 0 && pthread_join(thread, NULL) == 0);
    expect("and gives it back", (child = idle_child()) == FIRST);
    end_child(child);
}

// A group, or a session, has the number of a process that is gone.
static void left_behind(int session) {
    allow(2);
    int pipes[2];
    pipe(pipes);
    pid_t leader = fork_soon();
    if (leader == 0) {
        session ? setsid() : setpgid(0, 0);
        pid_t member = fork_soon();
        if (member == 0) {
            if (session) {
                setpgid(0, 0);
            }
            pid_t own = getpid();
            write(pipes[1], &own, sizeof own);
            for (;;) {
                pause();
            }
        }
        _exit(0);
    }
    pid_t member = -1;
    read(pipes[0], &member, sizeof member);
    waitpid(leader, NULL, 0);
    expect("its leader is gone", kill(leader, 0) == -1 && errno == ESRCH);
    expect(session ? "the session is there" : "the group is there",
           (session ? getsid(member) : getpgid(member)) == leader);
    // Long enough for a number that is to come back.
    usleep(20000);
    expect(session ? "a session has its number" : "a group has its number", no_number_left());
    kill(member, SIGKILL);
    pid_t first = idle_child(), second = idle_child();
    expect("both are free after its last member", first > 0 && second > 0);
    end_child(first);
    end_child(second);
    close(pipes[0]);
    close(pipes[1]);
}

static atomic_int interrupted;

static void on_interrupt(int signal) {
    (void)signal;
    interrupted++;
}

// A session with a terminal, whose foreground group is gone. Another one gets its number.
static void terminal_session(void) {
    int master = open("/dev/ptmx", O_RDWR | O_NOCTTY), number = 0, unlock = 0;
    char name[32];
    ioctl(master, TIOCSPTLCK, &unlock);
    ioctl(master, TIOCGPTN, &number);
    snprintf(name, sizeof name, "/dev/pts/%d", number);
    setsid();
    int terminal = open(name, O_RDWR);
    expect("a terminal", terminal >= 0 && tcgetsid(terminal) == getpid());
    signal(SIGTTOU, SIG_IGN);

    pid_t old = idle_child();
    setpgid(old, old);
    expect("a group in the foreground", tcsetpgrp(terminal, old) == 0);
    end_child(old);

    int pipes[2], answers[2];
    pipe(pipes);
    pipe(answers);
    pid_t next = fork_soon();
    if (next == 0) {
        signal(SIGINT, on_interrupt);
        signal(SIGTTIN, SIG_IGN);
        setpgid(0, 0);
        tell(answers[1]);
        hear(pipes[0]);
        // Somebody else in the group with this number would be asked to stop.
        char byte;
        int background = read(terminal, &byte, 1) == -1 && errno == EIO;
        _exit(interrupted ? 1 : background ? 0 : 2);
    }
    expect("another one has its number", next == old);
    hear(answers[0]);
    expect("the old one is still in the foreground", tcgetpgrp(terminal) == old);
    write(master, "\003", 1);
    usleep(20000);
    tell(pipes[1]);
    int status = -1;
    waitpid(next, &status, 0);
    expect("Ctrl-C does not reach it", WIFEXITED(status) && WEXITSTATUS(status) != 1);
    expect("it is in the background", WIFEXITED(status) && WEXITSTATUS(status) != 2);

    next = idle_child();
    setpgid(next, next);
    expect("in the foreground by its own right", tcsetpgrp(terminal, next) == 0);
    write(master, "\003", 1);
    expect("Ctrl-C ends it", waitpid(next, &status, 0) == next && WIFSIGNALED(status) &&
                                 WTERMSIG(status) == SIGINT);
}

// One thread waits for a certain child. Another is faster, and the next child has its number.
static atomic_int asleep;
static pid_t awaited;
static int awaited_status;

static void *wait_for_one(void *argument) {
    (void)argument;
    asleep = 1;
    pid_t got = waitpid(awaited, &awaited_status, 0);
    return (void *)(long)(got < 0 ? -errno : got);
}

static void waiting_threads(void) {
    int wrong = 0, again = 0;
    long long end = now_ms() + 400;
    for (int round = 0; now_ms() < end; round++) {
        int pipes[2];
        pipe(pipes);
        pid_t first = fork_soon();
        if (first == 0) {
            hear(pipes[0]);
            _exit(7);
        }
        awaited = first;
        asleep = 0;
        pthread_t thread;
        while (pthread_create(&thread, NULL, wait_for_one, NULL) == EAGAIN) {
        }
        while (!asleep) {
        }
        usleep(round % 4 * 100);
        tell(pipes[1]);
        int faster;
        do {
            faster = waitpid(-1, NULL, WNOHANG) == first;
        } while (!faster && kill(first, 0) == 0);
        pid_t next = idle_child();
        again += faster && next == first;
        usleep(200);
        end_child(next);
        void *result;
        pthread_join(thread, &result);
        long got = (long)result;
        int first_ended = got == first && WIFEXITED(awaited_status) &&
                          WEXITSTATUS(awaited_status) == 7;
        wrong += faster ? got != -ECHILD : !first_ended;
        close(pipes[0]);
        close(pipes[1]);
    }
    expect("the other thread was faster, and the number came back", again > 0);
    expect("wait4 does not wait for the next child", wrong == 0);
}

static long read_text(int fd, char *text, long size) {
    long length = pread(fd, text, size - 1, 0);
    text[length < 0 ? 0 : length] = 0;
    return length;
}

static void in_proc(void) {
    allow(1);
    char path[64], text[512];
    pid_t old = idle_child();
    snprintf(path, sizeof path, "/proc/%d", old);
    int directory = open(path, O_RDONLY | O_DIRECTORY);
    int file = openat(directory, "stat", O_RDONLY);
    expect("its file in /proc", read_text(file, text, sizeof text) > 0);
    end_child(old);
    pid_t next = fork_soon();
    if (next == 0) {
        prctl(PR_SET_NAME, "the next one");
        for (;;) {
            pause();
        }
    }
    expect("the next one has the number", next == old);
    expect("the old file shows nothing of it",
           read_text(file, text, sizeof text) == -1 && errno == ESRCH);
    expect("nor does the old directory",
           openat(directory, "stat", O_RDONLY) == -1 && (errno == ENOENT || errno == ESRCH));
    snprintf(path, sizeof path, "/proc/%d/comm", next);
    long long end = now_ms() + 2000;
    do {
        int new = open(path, O_RDONLY);
        read_text(new, text, sizeof text);
        close(new);
    } while (strcmp(text, "the next one\n") != 0 && now_ms() < end);
    expect("a new look finds the next one", strcmp(text, "the next one\n") == 0);
    end_child(next);
    close(file);
    close(directory);
}

static int open_process(pid_t pid) {
    return syscall(SYS_pidfd_open, pid, 0);
}

static int send(int fd, int signal) {
    return syscall(SYS_pidfd_send_signal, fd, signal, NULL, 0);
}

static int send_to_group(int fd, int signal) {
    return syscall(SYS_pidfd_send_signal, fd, signal, NULL, 4);
}

static int is_hung_up(int fd) {
    struct pollfd entry = {.fd = fd, .events = POLLIN};
    return poll(&entry, 1, 0) == 1 && entry.revents == (POLLIN | POLLHUP);
}

// A descriptor of a process that is gone, and another process with its number.
static void descriptors(void) {
    allow(1);
    pid_t old = idle_child();
    int fd = open_process(old);
    setpgid(old, old);
    expect("a descriptor", fd >= 0 && send(fd, 0) == 0 && send_to_group(fd, 0) == 0);
    end_child(old);
    expect("it keeps no number", !no_number_left());
    pid_t next = idle_child();
    expect("the next child has the number", next == old);
    expect("no signal reaches it", send(fd, SIGKILL) == -1 && errno == ESRCH);
    expect("no check either", send(fd, 0) == -1 && errno == ESRCH);
    setpgid(next, next);
    expect("nor does one for its group", send_to_group(fd, SIGKILL) == -1 && errno == ESRCH);
    siginfo_t info;
    kill(next, SIGSTOP);
    waitid(P_PID, next, &info, WSTOPPED | WNOWAIT);
    expect("waitid does not take it for the old one",
           waitid(P_PIDFD, fd, &info, WEXITED | WSTOPPED | WNOHANG) == -1 && errno == ECHILD);
    expect("the old one is gone", is_hung_up(fd));
    int another = open_process(next);
    struct pollfd entry = {.fd = another, .events = POLLIN};
    expect("the next one is not", poll(&entry, 1, 0) == 0 && send(another, SIGKILL) == 0);
    expect("its own descriptor is for it",
           waitid(P_PIDFD, another, &info, WEXITED) == 0 && info.si_pid == next);
    close(fd);
    close(another);
}

// Thousands of descriptors of processes that are gone: ten for each of 300, with three free numbers.
// More processes would prove nothing more, and starting one is what takes the time here.
static void many_descriptors(void) {
    enum { CHILDREN = 300, EACH = 10, MANY = CHILDREN * EACH };
    struct rlimit limit = {MANY + 100, MANY + 100};
    expect("so many descriptors", setrlimit(RLIMIT_NOFILE, &limit) == 0);
    static int all[MANY];
    int opened = 0, gone = 0;
    for (int i = 0; i < CHILDREN; i++) {
        pid_t child = vfork();
        if (child == 0) {
            _exit(0);
        }
        for (int j = i * EACH; j < (i + 1) * EACH; j++) {
            all[j] = child > 0 ? open_process(child) : -1;
            opened += all[j] >= 0;
        }
        waitpid(child, NULL, 0);
    }
    for (int i = 0; i < MANY; i++) {
        gone += is_hung_up(all[i]) && send(all[i], 0) == -1 && errno == ESRCH;
    }
    expect("3000 descriptors", opened == MANY);
    expect("of processes that are gone", gone == MANY);
    pid_t child = idle_child();
    expect("and there is a number for the next one", child > 0);
    end_child(child);
}

// Each worker sends SIGKILL to its old children, whose numbers the others' children have by then.
static void killers(void) {
    allow(7);
    shared->wrong = shared->rounds = 0;
    long long end = now_ms() + 400;
    pid_t workers[3];
    for (int i = 0; i < 3; i++) {
        workers[i] = fork_soon();
        if (workers[i] == 0) {
            int old[16];
            for (int j = 0; j < 16; j++) {
                old[j] = -1;
            }
            for (int round = 0; now_ms() < end; round++) {
                pid_t child = idle_child();
                int *fd = &old[round % 16], status = 0;
                close(*fd);
                *fd = open_process(child);
                for (int j = 0; j < 16; j++) {
                    shared->wrong += old[j] != *fd && old[j] >= 0 && send(old[j], SIGKILL) == 0;
                }
                // It can only have ended by what its own parent sends it.
                send(*fd, SIGTERM);
                shared->wrong += waitpid(child, &status, 0) != child || !WIFSIGNALED(status) ||
                                 WTERMSIG(status) != SIGTERM;
                shared->rounds++;
            }
            _exit(0);
        }
    }
    for (int i = 0; i < 3; i++) {
        waitpid(workers[i], NULL, 0);
    }
    expect("many were killed", shared->rounds > 30);
    expect("and no one else", shared->wrong == 0);
}

static atomic_int go_on[8];

static void *until_told(void *argument) {
    while (!go_on[(long)argument]) {
        usleep(1000);
    }
    return argument;
}

static void start_waiting(pthread_t *thread, long index) {
    long long end = now_ms() + 2000;
    go_on[index] = 0;
    while (pthread_create(thread, NULL, until_told, (void *)index) == EAGAIN && now_ms() < end) {
    }
}

// How many threads /proc/self/task lists, read in pieces that hold one or two entries.
static int listed_threads(void) {
    int fd = open("/proc/self/task", O_RDONLY | O_DIRECTORY), count = 0;
    // An entry with a short name, as getdents64 writes it.
    struct {
        unsigned long long inode, next;
        unsigned short size;
        char type, name[5];
    } entries[2];
    long length;
    while (count < 100 && (length = syscall(SYS_getdents64, fd, entries, sizeof entries)) > 0) {
        for (long i = 0; i < length / (long)sizeof entries[0]; i++) {
            count += entries[i].name[0] != '.';
        }
    }
    close(fd);
    return count;
}

static void threads(void) {
    // This process has one of five numbers; its threads get the others, and then the first of
    // them again: the one that starts last has not the highest number.
    pthread_t all[5];
    for (long i = 0; i < 4; i++) {
        start_waiting(&all[i], i);
    }
    expect("five threads listed", listed_threads() == 5);
    for (long i = 0; i < 3; i++) {
        go_on[i] = 1;
        pthread_join(all[i], NULL);
        start_waiting(&all[i], i);
        expect("five again", listed_threads() == 5);
    }
    for (long i = 0; i < 4; i++) {
        go_on[i] = 1;
        pthread_join(all[i], NULL);
    }
}

static char *program;

static void *run_again(void *argument) {
    (void)argument;
    execl(program, program, "after-exec", NULL);
    return NULL;
}

// The thread that calls execve gets the number of the process, and gives its own back.
static void exec_from_thread(void) {
    pthread_t thread;
    while (pthread_create(&thread, NULL, run_again, NULL) == EAGAIN) {
    }
    pthread_join(thread, NULL);
    _exit(1);
}

static int after_exec(void) {
    pid_t child = fork_soon();
    if (child == 0) {
        _exit(0);
    }
    return child > 0 && waitpid(child, NULL, 0) == child && getpid() == syscall(SYS_gettid) ? 0 : 1;
}

static void orphan(void) {
    allow(2);
    int pipes[2], answers[2];
    pipe(pipes);
    pipe(answers);
    pid_t parent = fork_soon();
    if (parent == 0) {
        if (fork_soon() == 0) {
            tell(answers[1]);
            hear(pipes[0]);
            pid_t now = getppid();
            write(answers[1], &now, sizeof now);
            _exit(0);
        }
        _exit(0);
    }
    hear(answers[0]);
    waitpid(parent, NULL, 0);
    pid_t next = idle_child(), seen = parent;
    expect("the parent's number is used again", next == parent);
    tell(pipes[1]);
    read(answers[0], &seen, sizeof seen);
    expect("an orphan does not take it for its parent", seen != next);
    end_child(next);
    for (int i = 0; i < 2; i++) {
        close(pipes[i]);
        close(answers[i]);
    }
}

// Nobody else may have the number of a process or a thread while it lives.
static void *claim(void *argument) {
    int number = syscall(SYS_gettid);
    shared->wrong += atomic_exchange(&shared->used[number], 1) != 0;
    sched_yield();
    shared->used[number] = 0;
    shared->rounds++;
    return argument;
}

static void many_at_once(void) {
    // Fewer than are wanted: some calls find none.
    allow(12);
    shared->wrong = shared->rounds = 0;
    long long end = now_ms() + 400;
    pid_t workers[4];
    for (int i = 0; i < 4; i++) {
        workers[i] = fork_soon();
        if (workers[i] == 0) {
            claim(NULL);
            while (now_ms() < end) {
                pid_t children[3];
                for (int j = 0; j < 3; j++) {
                    children[j] = fork();
                    if (children[j] == 0) {
                        claim(NULL);
                        pthread_t thread;
                        if (pthread_create(&thread, NULL, claim, NULL) == 0) {
                            pthread_join(thread, NULL);
                        }
                        _exit(0);
                    }
                }
                for (int j = 0; j < 3; j++) {
                    if (children[j] > 0) {
                        waitpid(children[j], NULL, 0);
                    }
                }
            }
            _exit(0);
        }
    }
    int ended = 0;
    for (int i = 0; i < 4; i++) {
        int status = -1;
        ended += waitpid(workers[i], &status, 0) == workers[i] && status == 0;
    }
    expect("all workers are done", ended == 4);
    printf("numbers: %d processes and threads came and went\n", shared->rounds);
    expect("many numbers were used", shared->rounds > 30);
    expect("none by two at once", shared->wrong == 0);
}

int main(int count, char **arguments) {
    if (count == 2 && strcmp(arguments[1], "after-exec") == 0) {
        return after_exec();
    }
    program = arguments[0];
    shared = mmap(NULL, sizeof *shared, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    // All of it takes about two seconds.
    signal(SIGALRM, too_long);
    alarm(25);
    setting();
    in_a_circle();
    none_left();
    left_behind(0);
    left_behind(1);
    allow(2);
    in_child("a terminal and a group that is gone", terminal_session);
    allow(3);
    in_child("threads that wait", waiting_threads);
    in_proc();
    descriptors();
    allow(3);
    in_child("many descriptors", many_descriptors);
    killers();
    allow(5);
    in_child("threads in /proc", threads);
    allow(2);
    in_child("execve from a thread", exec_from_thread);
    orphan();
    many_at_once();
    expect("pid_max as before", write_max("4194304") == 0);
    fflush(stdout);
    if (shared->failures == 0) {
        printf("numbers: all %d checks passed\n", shared->checks);
    } else {
        printf("numbers: %d of %d checks FAILED\n", shared->failures, shared->checks);
    }
    return shared->failures != 0;
}
