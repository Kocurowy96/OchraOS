// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Uses up all memory in every way a program can, and checks that only the program pays for
// it: a page that cannot be had kills it (SIGKILL), a syscall that would make the kernel
// keep more memory fails (ENOMEM, or EAGAIN for too many processes), and the rest of the
// system goes on. `cargo xtask test lowmemory` runs it from the shell, in the background, and
// types commands meanwhile: at three points this program waits until the shell has sent it
// SIGUSR1 (see `shell_must_answer`). Only for OchraOS: nobody wants this on the host.
//
// Prints a line for each check that fails, and "lowmemory: all N checks passed" at the end.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define PAGE 4096L
#define MIB (1024L * 1024)
// A byte that no new page may show: the programs here fill memory with it.
#define PATTERN 0xa5

static int checks, failures;

static void expect(const char *what, int ok) {
    int error = errno;
    checks++;
    if (!ok) {
        failures++;
        printf("lowmemory: FAILED %s (errno %d)\n", what, error);
    }
}

static void pause_ms(long ms) {
    struct timespec time = {ms / 1000, ms % 1000 * 1000000};
    nanosleep(&time, NULL);
}

// The value of `name` in /proc/meminfo, in bytes. (No stdio: it allocates.)
static long meminfo(const char *name) {
    char text[2048];
    int fd = open("/proc/meminfo", O_RDONLY);
    long length = fd < 0 ? -1 : read(fd, text, sizeof text - 1);
    close(fd);
    if (length < 0) {
        return -1;
    }
    text[length] = 0;
    char *line = strstr(text, name);
    return line ? atol(line + strlen(name)) * 1024 : -1;
}

static volatile sig_atomic_t answered;

static void on_answer(int signal) {
    (void)signal;
    answered = 1;
}

// Waits until the shell that started this program has sent it SIGUSR1: xtask types that when
// it sees the line.
static void shell_must_answer(const char *when) {
    answered = 0;
    printf("lowmemory: %s, shell?\n", when);
    for (int i = 0; i < 2000 && !answered; i++) {
        pause_ms(10);
    }
    expect("the shell answers", answered);
}

static unsigned char *map(long size, int flags) {
    return mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | flags, -1, 0);
}

// For programs that cannot go on without it. (`mmap` may fail: it is a syscall that makes the
// kernel keep more memory.)
static unsigned char *must_map(long size, int flags) {
    unsigned char *area = map(size, flags);
    if (area == MAP_FAILED) {
        _exit(2);
    }
    return area;
}

// Runs `program` in a child (the leader of a process group of its own) and returns its wait
// status. Whatever is left of its group is killed afterwards.
static int run(void (*program)(void)) {
    pid_t child = fork();
    if (child == 0) {
        setpgid(0, 0);
        program();
        _exit(0);
    }
    if (child < 0) {
        return -1;
    }
    int status = -1;
    while (waitpid(child, &status, 0) < 0 && errno == EINTR) {
    }
    kill(-child, SIGKILL);
    return status;
}

static int killed(int status) {
    return WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL;
}

static int succeeded(int status) {
    return WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

// Programs that are killed.

// Writes to page after page.
static void touch_everything(void) {
    long size = 1L << 40;
    unsigned char *area = must_map(size, MAP_NORESERVE);
    for (long offset = 0; offset < size; offset += PAGE) {
        memset(area + offset, PATTERN, PAGE);
    }
}

// One page here and there: most of the memory goes to page tables.
static void touch_sparsely(void) {
    long size = 1L << 46;
    unsigned char *area = must_map(size, MAP_NORESERVE);
    for (long offset = 0; offset < size; offset += 1L << 30) {
        area[offset] = PATTERN;
    }
    for (long offset = 0; offset < size; offset += 2 * MIB) {
        area[offset] = PATTERN;
    }
}

// The kernel touches the pages, copying to them.
static void read_everything(void) {
    long size = 1L << 40;
    unsigned char *area = must_map(size, MAP_NORESERVE);
    int zero = open("/dev/zero", O_RDONLY);
    for (long offset = 0; offset < size; offset += MIB) {
        if (read(zero, area + offset, MIB) < 0) {
            _exit(1);
        }
    }
}

// Copies of shared pages are what runs out: the parent keeps the originals. The child is
// larger only by what it copied, and it is the one that asks for more.
static void copy_everything(void) {
    long size = meminfo("MemAvailable:") * 2 / 3 / PAGE * PAGE;
    unsigned char *area = must_map(size, MAP_NORESERVE);
    memset(area, PATTERN, size);
    pid_t child = fork();
    if (child == 0) {
        memset(area, 1, size);
        _exit(0);
    }
    int status = 0;
    waitpid(child, &status, 0);
    // The parent is alive, and its pages are what they were.
    int same = 1;
    for (long offset = 0; offset < size; offset += PAGE) {
        same = same && area[offset] == PATTERN && area[offset + PAGE - 1] == PATTERN;
    }
    _exit(child > 0 && killed(status) && same ? 0 : 1);
}

// Two at once: one after the other is killed, until there is enough for both.
static void two_at_once(void) {
    pid_t children[2];
    for (int i = 0; i < 2; i++) {
        children[i] = fork();
        if (children[i] == 0) {
            touch_everything();
            _exit(0);
        }
    }
    int ok = 1;
    for (int i = 0; i < 2; i++) {
        int status = 0;
        ok = waitpid(children[i], &status, 0) == children[i] && killed(status) && ok;
    }
    _exit(ok ? 0 : 1);
}

// New memory of a new process: the frames were just full of PATTERN.
static void look_for_old_data(void) {
    static unsigned char in_bss[4 * MIB];
    unsigned char on_stack[MIB];
    long size = meminfo("MemAvailable:") / 2;
    unsigned char *area = must_map(size, 0);
    unsigned char sum = 0;
    for (long i = 0; i < size; i++) {
        sum |= area[i];
    }
    for (size_t i = 0; i < sizeof in_bss; i++) {
        sum |= in_bss[i];
    }
    // Uninitialised on purpose. Read through a volatile pointer, or the compiler may assume
    // anything about it. Only the far end: the near one has been used by calls.
    volatile unsigned char *stack = on_stack;
    for (long i = 0; i < MIB / 2; i++) {
        sum |= stack[i];
    }
    _exit(sum == 0 ? 0 : 1);
}

// Programs that get an error.

// Children that do nothing. The number of processes ends first.
static void fork_many(void) {
    int count = 0;
    pid_t child;
    while ((child = fork()) > 0) {
        count++;
    }
    if (child == 0) {
        pause();
        _exit(0);
    }
    int error = errno;
    printf("lowmemory: fork made %d idle processes, then errno %d\n", count, error);
    _exit(error == EAGAIN && count > 100 ? 0 : 1);
}

// Children that use memory, each of them ready before the next one starts. In the end a
// syscall fails: `fork` or `pipe` in the parent, or `mmap` in the last child. Nobody is killed.
static void fork_large(void) {
    const long size = 256 * 1024;
    int count = 0;
    int error = 0;
    while (!error) {
        // A pipe for each child, so that the parent sees its end if the child dies.
        int ready[2];
        if (pipe(ready) < 0) {
            error = errno;
            break;
        }
        pid_t child = fork();
        if (child < 0) {
            error = errno;
            break;
        }
        if (child == 0) {
            unsigned char *area = map(size, 0);
            unsigned char answer = 0;
            if (area == MAP_FAILED) {
                answer = errno;
            } else {
                memset(area, PATTERN, size);
            }
            write(ready[1], &answer, 1);
            pause();
            _exit(0);
        }
        close(ready[1]);
        unsigned char answer;
        if (read(ready[0], &answer, 1) != 1) {
            printf("lowmemory: a child of 256 KiB died\n");
            _exit(1);
        }
        close(ready[0]);
        error = answer;
        count++;
    }
    printf("lowmemory: fork made %d processes of 256 KiB, then errno %d\n", count, error);
    _exit(error == ENOMEM && count > 100 ? 0 : 1);
}

// Leaves about 3 MiB for the caller to use up through the kernel.
static void leave_little(void) {
    const long piece = MIB / 4;
    // Not all at once: page tables take some too.
    while (meminfo("MemAvailable:") > 3 * MIB) {
        memset(must_map(piece, 0), PATTERN, piece);
    }
}

// Descriptors are limited per process, so children go on where the parent has to stop. Ends
// with 0 when `use_one` fails with ENOMEM. `use_one` returns -1 on an error.
static void until_no_memory(const char *what, int (*use_one)(void)) {
    leave_little();
    int total = 0;
    for (int processes = 1; processes < 500; processes++) {
        errno = 0;
        while (use_one() >= 0) {
            total++;
        }
        if (errno == ENOMEM) {
            printf("lowmemory: ENOMEM after %d %s in %d processes\n", total, what, processes);
            _exit(0);
        }
        if (errno != EMFILE) {
            break;
        }
        pid_t child = fork();
        if (child < 0) {
            printf("lowmemory: fork: errno %d after %d %s\n", errno, total, what);
            _exit(errno == ENOMEM ? 0 : 1);
        }
        if (child > 0) {
            // Holds its descriptors until the end, which it passes on.
            int status = 0;
            waitpid(child, &status, 0);
            _exit(succeeded(status) ? 0 : 1);
        }
        // A new set of descriptors for the child (its parent keeps the files open).
        for (int fd = 3; fd < 1024; fd++) {
            close(fd);
        }
    }
    printf("lowmemory: %s: errno %d after %d\n", what, errno, total);
    _exit(1);
}

static int open_one(void) {
    return open("/proc/self/stat", O_RDONLY);
}

static int create_one(void) {
    static int number;
    char path[64];
    snprintf(path, sizeof path, "/tmp/lowmemory/%d-%d", getpid(), number++);
    int fd = open(path, O_CREAT | O_WRONLY, 0600);
    if (fd >= 0) {
        close(fd);
    }
    return fd;
}

static int pipe_one(void) {
    int fds[2];
    return pipe(fds);
}

// A pipe with 64 KiB in it.
static int fill_one(void) {
    static char data[65536];
    int fds[2];
    if (pipe(fds) < 0) {
        return -1;
    }
    return write(fds[1], data, sizeof data) == sizeof data ? 0 : -1;
}

// Every second page with other rights, so that no two areas can be merged.
static int map_one(void) {
    static int number;
    int protection = number++ % 2 ? PROT_READ : PROT_NONE;
    return mmap(NULL, PAGE, protection, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == MAP_FAILED ? -1 : 0;
}

static void open_many(void) {
    until_no_memory("open files", open_one);
}

static void create_many(void) {
    until_no_memory("files in /tmp", create_one);
}

static void pipe_many(void) {
    until_no_memory("pipes", pipe_one);
}

static void fill_pipes(void) {
    until_no_memory("full pipes", fill_one);
}

static void map_many(void) {
    until_no_memory("areas", map_one);
}

static void too_large(void) {
    // More than there is at all (swap does not exist here).
    int ok = map(meminfo("MemTotal:") + MIB, 0) == MAP_FAILED && errno == ENOMEM;
    ok = ok && map(1L << 40, 0) == MAP_FAILED && errno == ENOMEM;
    _exit(ok && map(1L << 40, MAP_NORESERVE) != MAP_FAILED ? 0 : 1);
}

static void clean_up(void) {
    execl("/bin/rm", "rm", "-r", "/tmp/lowmemory", NULL);
    _exit(1);
}

// The classic one: every process makes more of them, and tries again when it cannot.
static pid_t start_fork_bomb(void) {
    pid_t bomb = fork();
    if (bomb == 0) {
        setpgid(0, 0);
        for (;;) {
            if (fork() < 0) {
                pause_ms(20);
            }
        }
    }
    setpgid(bomb, bomb);
    return bomb;
}

// SIGKILL for all of them, again and again: a process may just be making another one.
static void stop_fork_bomb(pid_t bomb) {
    int gone = 0;
    for (int i = 0; i < 1000 && !gone; i++) {
        kill(-bomb, SIGKILL);
        waitpid(bomb, NULL, WNOHANG);
        pause_ms(10);
        gone = kill(-bomb, 0) < 0 && errno == ESRCH;
    }
    expect("the fork bomb can be stopped", gone);
}

// As process 1 (`rdinit=/checks/lowmemory`): a child holds some memory, and init asks for more
// than what is left. It must get as far as its part of the reserve, wait there, and go on when
// the child ends.
static void as_init(void) {
    const long held = 16 * MIB;
    int ready[2];
    pipe(ready);
    if (fork() == 0) {
        memset(map(held, 0), PATTERN, held);
        write(ready[1], "", 1);
        pause_ms(3000);
        printf("lowmemory: a child gives memory back\n");
        _exit(0);
    }
    char byte;
    read(ready[0], &byte, 1);
    // The reserve is not part of what is available, and is smaller than this.
    long size = meminfo("MemAvailable:") + held / 2;
    unsigned char *area = map(size, MAP_NORESERVE);
    printf("lowmemory: init asks for more than there is\n");
    memset(area, PATTERN, size);
    printf("lowmemory: init has its memory\n");
    munmap(area, size);
    for (;;) {
        pause();
    }
}

int main(void) {
    // One write for each line: the shell prints meanwhile.
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (getpid() == 1) {
        as_init();
    }
    signal(SIGUSR1, on_answer);
    mkdir("/tmp/lowmemory", 0700);
    long before = meminfo("MemAvailable:");

    expect("a program that touches everything is killed", killed(run(touch_everything)));
    expect("a new process sees none of its data", succeeded(run(look_for_old_data)));
    expect("one that touches pages here and there is killed", killed(run(touch_sparsely)));
    expect("one that reads into everything is killed", killed(run(read_everything)));
    expect("one that copies everything after fork is killed", succeeded(run(copy_everything)));
    expect("two at once are killed", succeeded(run(two_at_once)));
    expect("a new process sees none of their data", succeeded(run(look_for_old_data)));
    expect("too large mappings are refused", succeeded(run(too_large)));

    expect("too many processes: EAGAIN", succeeded(run(fork_many)));
    pause_ms(200);
    expect("too many large processes: ENOMEM", succeeded(run(fork_large)));
    pause_ms(200);
    expect("too many open files: ENOMEM", succeeded(run(open_many)));
    expect("too many pipes: ENOMEM", succeeded(run(pipe_many)));
    expect("too many full pipes: ENOMEM", succeeded(run(fill_pipes)));
    expect("too many areas: ENOMEM", succeeded(run(map_many)));
    expect("too many files: ENOMEM", succeeded(run(create_many)));
    expect("a program starts again", succeeded(run(clean_up)));

    pid_t bomb = start_fork_bomb();
    pause_ms(1000);
    shell_must_answer("a fork bomb is running");
    stop_fork_bomb(bomb);

    // Nearly nothing left, and somebody asks for more all the time.
    pid_t holder = fork();
    if (holder == 0) {
        leave_little();
        for (;;) {
            if (fork() == 0) {
                touch_everything();
            }
            wait(NULL);
        }
    }
    pause_ms(1000);
    shell_must_answer("memory is short");
    kill(holder, SIGKILL);
    waitpid(holder, NULL, 0);

    // Everything comes back. (Not to the byte: the kernel's heap and caches have grown.)
    long after = 0;
    for (int i = 0; i < 100 && after < before - 4 * MIB; i++) {
        pause_ms(20);
        after = meminfo("MemAvailable:");
    }
    printf("lowmemory: %ld KiB available before, %ld KiB after\n", before / 1024, after / 1024);
    expect("the memory is free again", after >= before - 4 * MIB);
    shell_must_answer("it is over");

    if (failures == 0) {
        printf("lowmemory: all %d checks passed\n", checks);
    } else {
        printf("lowmemory: %d of %d checks failed\n", failures, checks);
    }
    printf("lowmemory: finished\n");
    return failures != 0;
}
