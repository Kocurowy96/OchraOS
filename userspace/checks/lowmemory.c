// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Uses up all memory in every way a program can, and checks that only the program pays for
// it: a page that cannot be had kills it (SIGKILL), a syscall that would make the kernel
// keep more memory fails (ENOMEM, or EAGAIN for too many processes), and the rest of the
// system goes on. `cargo xtask test lowmemory` runs it from the shell, in the background, and
// types commands meanwhile: at four points this program waits until the shell has sent it
// SIGUSR1 (see `shell_must_answer`). Only for OchraOS: nobody wants this on the host.
//
// Files on disks are the other way round: their cached pages go when memory is short, and come
// back when they are needed (`cached_files`). With `ochra.checks=write` on the kernel command
// line this is checked with a file that has changed, too, on the disk made for writing.
//
// Prints a line for each check that fails, and "lowmemory: all N checks passed" at the end.

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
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

// Makes every page this program can write to its own. After `fork` they are shared with the
// child until someone writes, and the write needs memory for the copy. Whoever asks for memory
// when there is none is killed, so a program that is to go on then has to do this before.
static void own_pages(void) {
    char text[4096];
    int fd = open("/proc/self/maps", O_RDONLY);
    long length = read(fd, text, sizeof text - 1);
    close(fd);
    text[length > 0 ? length : 0] = 0;
    int areas = 0;
    for (char *line = text; line && *line; line = strchr(line, '\n'), line += line != NULL) {
        unsigned long start, end;
        char access[5];
        if (sscanf(line, "%lx-%lx %4s", &start, &end, access) == 3 && strcmp(access, "rw-p") == 0) {
            for (volatile char *page = (char *)start; page < (char *)end; page += PAGE) {
                *page = *page;
            }
            areas++;
        }
    }
    // At least the data and the stack.
    expect("the program has its own pages", areas >= 2);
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
// status. Whatever is left of its group is killed afterwards, and init has to reap it: until then
// it still counts, and the next program would find less than there is.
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
    for (int i = 0; i < 2000 && kill(-child, SIGKILL) == 0; i++) {
        pause_ms(5);
    }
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

// Several threads that all run out of memory at about the same time. They end together.
static void *touch_more(void *area) {
    for (long offset = 0; offset < 1L << 38; offset += PAGE) {
        memset((char *)area + offset, PATTERN, PAGE);
    }
    return NULL;
}

static void touch_in_threads(void) {
    unsigned char *area = must_map(1L << 40, MAP_NORESERVE);
    pthread_t thread;
    for (long i = 0; i < 3; i++) {
        pthread_create(&thread, NULL, touch_more, area + (i << 38));
    }
    touch_more(area + (3L << 38));
}

// Threads that do nothing, with small stacks: they count like processes.
static void *do_nothing(void *argument) {
    for (;;) {
        pause();
    }
    return argument;
}

static void start_many_threads(void) {
    pthread_attr_t attributes;
    pthread_attr_init(&attributes);
    pthread_attr_setstacksize(&attributes, 8192);
    int count = 0, error;
    pthread_t thread;
    while ((error = pthread_create(&thread, &attributes, do_nothing, NULL)) == 0) {
        count++;
    }
    printf("lowmemory: %d idle threads, then errno %d\n", count, error);
    _exit(error == EAGAIN && count > 100 ? 0 : 1);
}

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

// What `leave_little` leaves for the caller to use up through the kernel.
static long little = 3 * MIB;

static void leave_little(void) {
    const long piece = MIB / 4;
    // Not all at once: page tables take some too.
    while (meminfo("MemAvailable:") > little) {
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
            // None at all would mean that there was no room to try anything.
            _exit(total > 0 ? 0 : 1);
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

static int socket_one(void) {
    int fds[2];
    return socketpair(AF_UNIX, SOCK_STREAM, 0, fds);
}

// A pair of sockets with as much in it as fits, both ways: bytes, long messages, or a great many
// that are empty.
static int fill_sockets_one(void) {
    static char data[50000];
    static int number;
    int fds[2], kind = number++ % 3;
    if (socketpair(AF_UNIX, kind == 0 ? SOCK_STREAM : SOCK_SEQPACKET, 0, fds) < 0) {
        return -1;
    }
    for (int end = 0; end < 2; end++) {
        while (send(fds[end], data, kind == 2 ? 0 : sizeof data, MSG_DONTWAIT) >= 0) {
        }
        if (errno != EAGAIN) {
            return -1;
        }
    }
    return 0;
}

// An epoll that watches an eventfd and a timer that is on.
static int watch_one(void) {
    int epoll = epoll_create1(0), counter = eventfd(0, 0), timer = timerfd_create(CLOCK_MONOTONIC, 0);
    if (epoll < 0 || counter < 0 || timer < 0) {
        return -1;
    }
    struct itimerspec soon = {{0, 1000000}, {0, 1000000}};
    struct epoll_event event = {.events = EPOLLIN};
    return timerfd_settime(timer, 0, &soon, NULL) < 0 ||
                   epoll_ctl(epoll, EPOLL_CTL_ADD, counter, &event) < 0 ||
                   epoll_ctl(epoll, EPOLL_CTL_ADD, timer, &event) < 0
               ? -1
               : 0;
}

// A child with a descriptor, which stays when the child is gone.
static int child_one(void) {
    int fd = -1;
    pid_t child = syscall(SYS_clone, CLONE_PIDFD | SIGCHLD, NULL, &fd, NULL, 0);
    if (child == 0) {
        _exit(0);
    }
    return child < 0 || waitpid(child, NULL, 0) != child ? -1 : fd;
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

static void socket_many(void) {
    until_no_memory("pairs of sockets", socket_one);
}

static void fill_sockets(void) {
    until_no_memory("full pairs of sockets", fill_sockets_one);
}

// What a socket says it has taken must arrive, also when memory runs out in the middle of it.
static void send_all_there_is_room_for(void) {
    enum { PAIRS = 60, PIECE = 3000 };
    static char data[PIECE], got[65536];
    int ends[PAIRS][2];
    // Before memory is short: making one fails earlier than sending.
    for (int i = 0; i < PAIRS; i++) {
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, ends[i]) < 0) {
            _exit(1);
        }
    }
    memset(data, PATTERN, sizeof data);
    memset(got, 0, sizeof got);
    leave_little();
    long sent = 0, arrived = 0, more;
    int used = 0;
    for (errno = 0; used < PAIRS && errno != ENOMEM; used++) {
        // No socket has room for this much; one that goes on taking keeps nothing of it.
        for (long here = 0; here < MIB && (more = send(ends[used][0], data, PIECE, 0)) > 0;) {
            here += more;
            sent += more;
        }
    }
    int out_of_memory = errno == ENOMEM;
    for (int i = 0; i < used; i++) {
        while ((more = recv(ends[i][1], got, sizeof got, 0)) > 0) {
            arrived += more;
        }
    }
    printf("lowmemory: sockets took %ld bytes until ENOMEM, %ld arrived\n", sent, arrived);
    _exit(out_of_memory && sent > 0 && sent == arrived ? 0 : 1);
}

static void map_many(void) {
    until_no_memory("areas", map_one);
}

static void watch_many(void) {
    until_no_memory("epolls with a counter and a timer", watch_one);
}

static void leave_children(void) {
    // Each of them takes only some hundred bytes, and much more time than an open file.
    little = 2 * MIB;
    until_no_memory("children that left a descriptor", child_one);
}

static void too_large(void) {
    // More than there is at all (swap does not exist here).
    int ok = map(meminfo("MemTotal:") + MIB, 0) == MAP_FAILED && errno == ENOMEM;
    ok = ok && map(1L << 40, 0) == MAP_FAILED && errno == ENOMEM;
    _exit(ok && map(1L << 40, MAP_NORESERVE) != MAP_FAILED ? 0 : 1);
}

// Files on disks.

#define DISK "/tmp/lowmemory-disk"

// The pages of files that can go: those on a disk, not those that are in memory only.
static long cached_from_disks(void) {
    return meminfo("Cached:") - meminfo("Shmem:");
}

// The whole file at `path`, mapped; its size in `size`.
static unsigned char *map_file(const char *path, int flags, long *size) {
    struct stat status;
    int fd = open(path, flags);
    if (fd < 0 || fstat(fd, &status) < 0) {
        return MAP_FAILED;
    }
    *size = status.st_size;
    int writes = flags == O_RDWR;
    unsigned char *area = mmap(NULL, *size, PROT_READ | (writes ? PROT_WRITE : 0),
                               writes ? MAP_SHARED : MAP_PRIVATE, fd, 0);
    close(fd);
    return area;
}

// A program from the disk runs and gives the right answer (`sha256sum` of itself).
static int runs_from_disk(void) {
    char lines[2][65] = {{0}};
    const char *programs[] = {DISK "/bin/busybox", "/bin/busybox"};
    for (int i = 0; i < 2; i++) {
        int fds[2];
        if (pipe(fds) < 0) {
            return 0;
        }
        pid_t child = fork();
        if (child == 0) {
            dup2(fds[1], 1);
            execl(programs[i], "sha256sum", DISK "/bin/busybox", NULL);
            _exit(127);
        }
        close(fds[1]);
        for (long got = 0, count = 1; got < 64 && count > 0; got += count) {
            count = read(fds[0], lines[i] + got, 64 - got);
        }
        close(fds[0]);
        int status = -1;
        if (waitpid(child, &status, 0) != child || !succeeded(status)) {
            return 0;
        }
    }
    return strlen(lines[0]) == 64 && strcmp(lines[0], lines[1]) == 0;
}

// Starts a child that leaves about 3 MiB and stays like that.
static pid_t hold_memory(void) {
    int ready[2];
    pipe(ready);
    pid_t holder = fork();
    if (holder == 0) {
        leave_little();
        write(ready[1], "", 1);
        pause();
        _exit(0);
    }
    close(ready[1]);
    char byte;
    expect("little is left", read(ready[0], &byte, 1) == 1);
    close(ready[0]);
    return holder;
}

// The files on the disk that are read, and the same ones in the initramfs. They stay open: the
// kernel forgets the pages of a file that nobody has open, and `open` may fail for want of
// memory.
static struct {
    char name[64];
    int on_disk, in_memory;
} files[100];
static int file_count;

static void open_files(const char *directory) {
    char path[256];
    snprintf(path, sizeof path, DISK "%s", directory);
    DIR *entries = opendir(path);
    struct dirent *entry;
    while (entries && (entry = readdir(entries)) && file_count < 100) {
        snprintf(path, sizeof path, DISK "%s/%.40s", directory, entry->d_name);
        // Opened first and then looked at: a name could mean another file a moment later.
        int file = open(path, O_RDONLY | O_NOFOLLOW);
        struct stat status;
        if (file >= 0 && fstat(file, &status) == 0 && S_ISREG(status.st_mode)) {
            strcpy(files[file_count].name, path + strlen(DISK));
            files[file_count].in_memory = open(files[file_count].name, O_RDONLY);
            files[file_count++].on_disk = file;
        } else if (file >= 0) {
            close(file);
        }
    }
    if (entries) {
        closedir(entries);
    }
}

// Reads all of them, and compares them with the same files in the initramfs. Returns how many
// bytes there were, or -1 if something differs.
static long compare_files(void) {
    static char from_disk[65536], expected[65536];
    long total = 0;
    for (int i = 0; i < file_count; i++) {
        ssize_t count;
        for (long offset = 0;
             (count = pread(files[i].on_disk, from_disk, sizeof from_disk, offset)) > 0;
             offset += count) {
            if (pread(files[i].in_memory, expected, count, offset) != count ||
                memcmp(from_disk, expected, count) != 0) {
                count = -1;
                break;
            }
            total += count;
        }
        if (count < 0) {
            printf("lowmemory: %s differs, errno %d\n", files[i].name, errno);
            return -1;
        }
    }
    return total;
}

static void cached_files(void) {
    mkdir(DISK, 0700);
    expect("mount a disk", mount("/dev/sdb3", DISK, "ext4", MS_RDONLY, NULL) == 0);
    long size = 0, expected_size = 0;
    unsigned char *file = map_file(DISK "/bin/busybox", O_RDONLY, &size);
    unsigned char *expected = map_file("/bin/busybox", O_RDONLY, &expected_size);
    expect("map a file on it", file != MAP_FAILED && expected != MAP_FAILED &&
                                   size == expected_size);
    expect("it holds what it should", memcmp(file, expected, size) == 0);
    open_files("/bin");
    open_files("/tests");
    open_files("/checks");
    long total = compare_files();
    long cached = cached_from_disks();
    expect("files on it are the same", total > 2 * MIB);
    expect("their pages are cached", cached >= total);
    expect("another program is killed", killed(run(touch_everything)));
    long left = cached_from_disks();
    printf("lowmemory: %ld KiB of files cached, %ld KiB when memory was short\n", cached / 1024,
           left / 1024);
    expect("cached pages went first", left < cached / 4);
    expect("they come back with the same data", compare_files() == total);

    // With so little left that the files do not fit in memory all at once, programs run from
    // the disk.
    pid_t holder = hold_memory();
    int same = 1, runs = 0;
    for (int round = 0; round < 5; round++) {
        same = same && compare_files() == total && memcmp(file, expected, size) == 0;
        runs += runs_from_disk();
    }
    kill(holder, SIGKILL);
    waitpid(holder, NULL, 0);
    expect("the files stay the same when memory is short", same);
    expect("and programs from the disk run", runs == 5);

    // Somebody wants more all the time. (Programs may be the ones that are killed then.)
    pid_t eater = fork();
    if (eater == 0) {
        setpgid(0, 0);
        for (;;) {
            if (fork() == 0) {
                touch_everything();
            }
            wait(NULL);
        }
    }
    setpgid(eater, eater);
    same = 1;
    for (int round = 0; round < 10; round++) {
        same = same && compare_files() == total;
    }
    kill(-eater, SIGKILL);
    waitpid(eater, NULL, 0);
    expect("the files stay the same when it runs out all the time", same);
    munmap(file, size);
    munmap(expected, expected_size);
    while (file_count > 0) {
        close(files[--file_count].on_disk);
        close(files[file_count].in_memory);
    }
    expect("umount", umount(DISK) == 0);
}

static unsigned char changed_byte(long offset) {
    return offset * 7 + (offset >> 12);
}

// A file that changed cannot just go: it has to get to the disk first.
static void changed_files(void) {
    char text[512] = "";
    int fd = open("/proc/cmdline", O_RDONLY);
    read(fd, text, sizeof text - 1);
    close(fd);
    if (strstr(text, "ochra.checks=write") == NULL) {
        return;
    }
    // More than the kernel keeps of mapped files at any rate (1/32 of the memory).
    const long size = 10 * MIB;
    expect("mount the disk for writing", mount("/dev/nvme2n1", DISK, "ext4", 0, NULL) == 0);
    fd = open(DISK "/pressure", O_CREAT | O_RDWR, 0600);
    ftruncate(fd, size);
    close(fd);
    long found = 0;
    unsigned char *file = map_file(DISK "/pressure", O_RDWR, &found);
    expect("map a new file", file != MAP_FAILED && found == size);
    int dirty = 0;
    for (int round = 0; round < 3; round++) {
        for (long offset = 0; offset < size; offset++) {
            file[offset] = changed_byte(offset + round);
        }
        dirty += meminfo("Dirty:") >= size;
        expect("another program is killed", killed(run(touch_everything)));
        expect("the file was written back", meminfo("Dirty:") < size / 2);
        expect("and some of it went", cached_from_disks() < size - MIB);
        int same = 1;
        for (long offset = 0; offset < size; offset++) {
            same = same && file[offset] == changed_byte(offset + round);
        }
        expect("it holds what was stored", same);
    }
    // Not in every round: the kernel writes everything back every 5 seconds.
    expect("it was dirty before", dirty > 0);
    munmap(file, size);

    // The same through write(2), with less memory than the file is long.
    pid_t holder = hold_memory();
    fd = open(DISK "/pressure", O_RDWR | O_TRUNC);
    static unsigned char piece[65536];
    int same = 1;
    for (long offset = 0; offset < size && same; offset += sizeof piece) {
        for (size_t at = 0; at < sizeof piece; at++) {
            piece[at] = changed_byte(offset + at);
        }
        for (long done = 0, count = 1; done < (long)sizeof piece && same; done += count) {
            count = write(fd, piece + done, sizeof piece - done);
            same = count > 0;
        }
    }
    expect("write more than fits in memory", same);
    for (long offset = 0; offset < size && same; offset += sizeof piece) {
        same = pread(fd, piece, sizeof piece, offset) == sizeof piece;
        for (size_t at = 0; at < sizeof piece; at++) {
            same = same && piece[at] == changed_byte(offset + at);
        }
    }
    expect("and read it back", same);
    close(fd);
    kill(holder, SIGKILL);
    waitpid(holder, NULL, 0);
    expect("remove it", unlink(DISK "/pressure") == 0);
    expect("umount", umount(DISK) == 0);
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

#define WATCH_LIMIT "/proc/sys/fs/epoll/max_user_watches"

static long watch_limit(void) {
    char text[32] = {0};
    int fd = open(WATCH_LIMIT, O_RDONLY);
    read(fd, text, sizeof text - 1);
    close(fd);
    return atol(text);
}

static int set_watch_limit(const char *text) {
    int fd = open(WATCH_LIMIT, O_WRONLY);
    if (fd < 0) {
        return -1;
    }
    long written = write(fd, text, strlen(text));
    close(fd);
    return written < 0 ? -1 : 0;
}

// As user `user`, lets epolls watch `file` under many numbers until the kernel says that it is
// enough, at most `most` times; returns how often that worked. errno tells how it ended.
static long watch_as(uid_t user, int file, long most) {
    if (setuid(user) != 0) {
        return -1;
    }
    int numbers[500];
    for (int i = 0; i < 500; i++) {
        numbers[i] = dup(file);
    }
    long count = 0;
    while (count < most) {
        int epoll = epoll_create1(0);
        for (int i = 0; i < 500 && count < most; i++, count++) {
            struct epoll_event event = {.events = EPOLLIN};
            if (epoll_ctl(epoll, EPOLL_CTL_ADD, numbers[i], &event) != 0) {
                return count;
            }
        }
    }
    errno = 0;
    return count;
}

// Runs `watch_as` in a child, which then holds the watches until it is killed.
static pid_t start_watching(uid_t user, int file, long most, long *count, int *error) {
    int ready[2];
    pipe(ready);
    pid_t child = fork();
    if (child == 0) {
        long result[2];
        result[0] = watch_as(user, file, most);
        result[1] = errno;
        write(ready[1], result, sizeof result);
        for (;;) {
            pause();
        }
    }
    long result[2] = {-1, 0};
    read(ready[0], result, sizeof result);
    close(ready[0]);
    close(ready[1]);
    *count = result[0];
    *error = (int)result[1];
    return child;
}

static void stop(pid_t child) {
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
}

// How long a key takes from the keyboard's side of a terminal to a program, at the most.
static long key_us(int master, int slave) {
    long slowest = 0;
    for (int i = 0; i < 20; i++) {
        struct timespec start, end;
        char key = '\n';
        clock_gettime(CLOCK_MONOTONIC, &start);
        write(master, &key, 1);
        read(slave, &key, 1);
        clock_gettime(CLOCK_MONOTONIC, &end);
        long took = (end.tv_sec - start.tv_sec) * 1000000 + (end.tv_nsec - start.tv_nsec) / 1000;
        slowest = took > slowest ? took : slowest;
        // What the terminal prints.
        char echo[8];
        read(master, echo, sizeof echo);
    }
    return slowest;
}

// Every event of a file goes to every epoll that watches it, so a user may have only so many
// watches. With all of them on one terminal, that still answers.
static void watch_the_terminal(void) {
    long limit = watch_limit(), count, others;
    int error, other_error;
    int master = posix_openpt(O_RDWR | O_NOCTTY);
    unlockpt(master);
    int slave = open(ptsname(master), O_RDWR | O_NOCTTY);
    long before = key_us(master, slave);
    pid_t child = start_watching(1000, slave, limit + 1, &count, &error);
    expect("as many watches as a user may have", count == limit && error == ENOSPC);
    long after = key_us(master, slave);
    printf("lowmemory: a key takes up to %ld us, and %ld us with %ld watches\n", before, after,
           count);
    expect("a terminal answers at once", after < 100000);
    pid_t other = start_watching(1001, slave, 10, &others, &other_error);
    expect("another user has their own", others == 10 && other_error == 0);
    stop(other);
    stop(child);
    close(master);
    close(slave);

    // The same on the terminal that the shell reads.
    int console = open("/dev/console", O_RDWR | O_NOCTTY);
    child = start_watching(1000, console, limit + 1, &count, &error);
    expect("the same on the console", count == limit && error == ENOSPC);
    shell_must_answer("everybody watches the terminal");
    stop(child);
    close(console);

    // Root can change the limit.
    char text[32];
    expect("a new limit", set_watch_limit("600\n") == 0 && watch_limit() == 600);
    int ends[2];
    pipe(ends);
    child = start_watching(1000, ends[0], 1000, &count, &error);
    expect("it counts at once", count == 600 && error == ENOSPC);
    stop(child);
    child = start_watching(1000, ends[0], 600, &count, &error);
    expect("those that are gone do not", count == 600 && error == 0);
    stop(child);
    expect("not a number", set_watch_limit("many") == -1 && errno == EINVAL);
    expect("less than none", set_watch_limit("-1") == -1 && errno == EINVAL);
    child = fork();
    if (child == 0) {
        setuid(1000);
        _exit(set_watch_limit("700") == -1 && errno == EACCES ? 0 : 1);
    }
    int status = 1;
    waitpid(child, &status, 0);
    expect("nobody else can", succeeded(status) && watch_limit() == 600);
    snprintf(text, sizeof text, "%ld", limit);
    expect("the old limit", set_watch_limit(text) == 0 && watch_limit() == limit);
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

// One user keeps as much as they can in the kernel, and another one only wants some memory.
enum { HOARDER = 4001, NEIGHBOUR = 4002, GREEDY = 4003, MOST_HOARDERS = 40 };

static void become(uid_t user) {
    if (setresuid(user, user, user) != 0) {
        _exit(3);
    }
}

// As many pipes as there may be, each as large as it may be, and full. Without the end for
// writing what is in it stays, and each takes one descriptor only.
static void hoard_pipes(void) {
    static const char data[65536];
    int ends[2];
    while (pipe2(ends, O_NONBLOCK) == 0) {
        fcntl(ends[0], F_SETPIPE_SZ, MIB);
        while (write(ends[1], data, sizeof data) > 0) {
        }
        close(ends[1]);
    }
}

// Only until new ones are small.
static void hoard_large_pipes(void) {
    static const char data[65536];
    int ends[2];
    while (pipe(ends) == 0 && fcntl(ends[0], F_GETPIPE_SZ) == 65536) {
        // An empty one counts as much, but takes nothing.
        write(ends[1], data, sizeof data);
    }
}

// The same in pairs of sockets, both ways, with messages as long as they may be.
static void hoard_sockets(void) {
    static const char data[212992 - 32];
    int ends[2];
    while (socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK, 0, ends) == 0) {
        for (int end = 0; end < 2; end++) {
            while (send(ends[end], data, sizeof data, 0) > 0) {
            }
        }
    }
}

static void hoard_both(void) {
    hoard_large_pipes();
    hoard_sockets();
    hoard_pipes();
}

// Starts programs of one user that `hoard` and then keep what they have. Returns the leader of
// their group, once all are done.
static pid_t start_hoarders(int count, void (*hoard)(void)) {
    int done[2];
    pipe(done);
    pid_t leader = fork();
    if (leader == 0) {
        setpgid(0, 0);
        become(HOARDER);
        for (int i = 1; i < count && fork() != 0; i++) {
        }
        hoard();
        write(done[1], "", 1);
        for (;;) {
            pause();
        }
    }
    close(done[1]);
    int finished = 0;
    struct pollfd wait_for = {done[0], POLLIN, 0};
    char byte;
    while (finished < count && poll(&wait_for, 1, 10000) > 0 && read(done[0], &byte, 1) == 1) {
        finished++;
    }
    close(done[0]);
    if (finished < count) {
        printf("lowmemory: only %d of %d programs had what they wanted\n", finished, count);
    }
    return leader;
}

static void stop_hoarders(pid_t leader) {
    for (int i = 0; i < 2000 && kill(-leader, SIGKILL) == 0; i++) {
        waitpid(leader, NULL, WNOHANG);
        pause_ms(5);
    }
}

static void want_some_memory(void) {
    become(NEIGHBOUR);
    const long size = 16 * MIB;
    unsigned char *area = must_map(size, 0);
    for (long at = 0; at < size; at += PAGE) {
        area[at] = PATTERN;
    }
    _exit(0);
}

static void neighbour_gets_memory(const char *what, int count, void (*hoard)(void)) {
    long before = meminfo("MemAvailable:");
    pid_t leader = start_hoarders(count, hoard);
    long after = meminfo("MemAvailable:");
    int status = run(want_some_memory);
    stop_hoarders(leader);
    printf("lowmemory: %s, %d programs of one user: %ld of %ld KiB gone; the neighbour %s\n", what,
           count, (before - after) / 1024, before / 1024,
           succeeded(status) ? "gets 16 MiB" : killed(status) ? "is killed" : "gets ENOMEM");
    // Or there was nothing to protect anybody from.
    expect("they have taken a lot", before - after > 16 * MIB);
    expect("the neighbour gets its memory", succeeded(status));
}

// Runs `command` in a shell of the same user, and says whether it printed `expected`.
static int shell_prints(const char *command, const char *expected) {
    int output[2];
    pipe(output);
    pid_t shell = fork();
    if (shell == 0) {
        dup2(output[1], 1);
        close(output[0]);
        close(output[1]);
        become(HOARDER);
        // Nobody would wait for a pipeline that hangs.
        alarm(20);
        execl("/bin/sh", "sh", "-c", command, NULL);
        _exit(4);
    }
    close(output[1]);
    char text[256];
    long length = 0, more;
    while ((more = read(output[0], text + length, sizeof text - 1 - length)) > 0) {
        length += more;
    }
    text[length] = 0;
    close(output[0]);
    waitpid(shell, NULL, 0);
    return strcmp(text, expected) == 0;
}

static long now_ms(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

static void shell_with_little_room(void) {
    static const char command[] = "yes ochra | head -n 500000 | wc -c; "
                                  "seq 1 200000 | cat | tr 0-9 a-j | cat | wc -l";
    long start = now_ms();
    expect("pipelines of a shell", shell_prints(command, "3000000\n200000\n"));
    long with_room = now_ms() - start;
    pid_t leader = start_hoarders(1, hoard_large_pipes);
    start = now_ms();
    expect("the same above the soft limit", shell_prints(command, "3000000\n200000\n"));
    printf("lowmemory: pipelines took %ld ms, and %ld ms with small pipes\n", with_room,
           now_ms() - start);
    stop_hoarders(leader);
    // An error, and no shell that waits for ever.
    leader = start_hoarders(4, hoard_pipes);
    expect("an error above the hard limit",
           shell_prints("(echo ochra | cat) 2>/dev/null || echo none", "none\n"));
    stop_hoarders(leader);
}

// Two programs of one user have pipes until the hard limit: 5 and all others. `cargo xtask test`
// looks for the line in the log, which is to name the second one, once, and with the right numbers.
// Its name holds the end of a line: that must not look like another one.
// (Not in /tmp/lowmemory, where only root may look.)
#define MODEST "/tmp/modest"
#define TAKES_THE_REST "/tmp/gree\ndy"

static long setting(const char *path, long value) {
    char text[32] = "";
    int fd = open(path, O_RDWR);
    read(fd, text, sizeof text - 1);
    dprintf(fd, "%ld\n", value);
    close(fd);
    return atol(text);
}

// What the two do. Tells on descriptor 1 how often it got a pipe, and how often `ENFILE`.
static int keep_pipes(int wanted) {
    int ends[2], counts[2] = {0, 0};
    for (int i = 0; i < wanted; i++) {
        int ok = pipe(ends) == 0;
        counts[0] += ok;
        counts[1] += !ok && errno == ENFILE;
    }
    // A copy is no other pipe.
    dup(ends[0]);
    write(1, counts, sizeof counts);
    pause();
    return 0;
}

static void log_names_who_has_the_most(void) {
    static const char *const names[] = {MODEST, TAKES_THE_REST};
    static const char *const wanted[] = {"5", "1000"};
    long soft = setting("/proc/sys/fs/pipe-user-pages-soft", 0);
    long hard = setting("/proc/sys/fs/pipe-user-pages-hard", 400);
    pid_t children[2];
    int counts[2][2] = {{0}};
    for (int i = 0; i < 2; i++) {
        int output[2];
        pipe(output);
        symlink("/checks/lowmemory", names[i]);
        children[i] = fork();
        if (children[i] == 0) {
            dup2(output[1], 1);
            close(output[0]);
            close(output[1]);
            become(GREEDY);
            execl(names[i], names[i], wanted[i], NULL);
            _exit(4);
        }
        close(output[1]);
        read(output[0], counts[i], sizeof counts[i]);
        close(output[0]);
    }
    // 17 pages each, and then 3 for small ones: 5 * 17 + 18 * 17 + 3 * 3 = 400.
    expect("one has five pipes", counts[0][0] == 5 && counts[0][1] == 0);
    expect("the other one gets ENFILE many times", counts[1][0] == 21 && counts[1][1] == 979);
    for (int i = 0; i < 2; i++) {
        kill(children[i], SIGKILL);
        waitpid(children[i], NULL, 0);
        unlink(names[i]);
    }
    // 0 is no limit, as on Linux.
    setting("/proc/sys/fs/pipe-user-pages-hard", 0);
    int output[2];
    pipe(output);
    pid_t child = fork();
    if (child == 0) {
        dup2(output[1], 1);
        become(GREEDY);
        keep_pipes(100);
    }
    read(output[0], counts[0], sizeof counts[0]);
    expect("with 0 there is no limit", counts[0][0] == 100 && counts[0][1] == 0);
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
    close(output[0]);
    close(output[1]);
    setting("/proc/sys/fs/pipe-user-pages-soft", soft);
    setting("/proc/sys/fs/pipe-user-pages-hard", hard);
}

int main(int count, char **arguments) {
    if (count > 1) {
        return keep_pipes(atoi(arguments[1]));
    }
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
    expect("four threads at once are killed", killed(run(touch_in_threads)));
    expect("too large mappings are refused", succeeded(run(too_large)));

    expect("too many processes: EAGAIN", succeeded(run(fork_many)));
    expect("too many threads: EAGAIN", succeeded(run(start_many_threads)));
    expect("too many large processes: ENOMEM", succeeded(run(fork_large)));
    expect("too many open files: ENOMEM", succeeded(run(open_many)));
    expect("too many pipes: ENOMEM", succeeded(run(pipe_many)));
    expect("too many full pipes: ENOMEM", succeeded(run(fill_pipes)));
    expect("too many pairs of sockets: ENOMEM", succeeded(run(socket_many)));
    expect("too many full pairs of sockets: ENOMEM", succeeded(run(fill_sockets)));
    expect("sockets lose nothing then", succeeded(run(send_all_there_is_room_for)));
    expect("too many areas: ENOMEM", succeeded(run(map_many)));
    expect("too many epolls: ENOMEM", succeeded(run(watch_many)));
    expect("too many children: ENOMEM", succeeded(run(leave_children)));
    expect("too many files: ENOMEM", succeeded(run(create_many)));
    expect("a program starts again", succeeded(run(clean_up)));

    log_names_who_has_the_most();
    neighbour_gets_memory("pipes", 1, hoard_pipes);
    neighbour_gets_memory("pipes", MOST_HOARDERS, hoard_pipes);
    neighbour_gets_memory("sockets", 1, hoard_sockets);
    neighbour_gets_memory("sockets", MOST_HOARDERS, hoard_sockets);
    neighbour_gets_memory("pipes and sockets", MOST_HOARDERS, hoard_both);
    shell_with_little_room();

    cached_files();
    changed_files();
    rmdir(DISK);

    pid_t bomb = start_fork_bomb();
    pause_ms(1000);
    shell_must_answer("a fork bomb is running");
    stop_fork_bomb(bomb);
    watch_the_terminal();

    // Nearly nothing left, and somebody asks for more all the time.
    int ready[2];
    pipe(ready);
    pid_t holder = fork();
    if (holder == 0) {
        char byte;
        read(ready[0], &byte, 1);
        leave_little();
        for (;;) {
            if (fork() == 0) {
                touch_everything();
            }
            wait(NULL);
        }
    }
    own_pages();
    write(ready[1], "", 1);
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
