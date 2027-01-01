// SPDX-License-Identifier: MIT OR Apache-2.0
//
// How much one user may have in pipes (man 7 pipe, "/proc files"): above pipe-user-pages-soft new
// pipes are small, above pipe-user-pages-hard there are none. What a small one still does, whose
// pipes count, and that everything is given back whichever way a pipe goes.
//
// Must start as root (the "_root" in the name): on the host, `cargo xtask` compares with
// pipe_limit_root.expected, which CI checks against the host Linux run under sudo. The users
// (4001, 4002) are nobody. The two kernels do not count alike (Linux 16 pages for 64 KiB, OchraOS
// 17, as the bytes may begin in the middle of one), so the numbers are checked and not printed.
//
// The limits are settings of the whole machine, and in CI others live there as well: its agent, as
// an ordinary user, would get no pipes with a low limit. So both are higher than Linux's own soft
// limit (16384 pages), which takes the user of the test a thousand pipes, and nobody else notices.

#define _GNU_SOURCE
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

#define USER 4001
// Both kernels have a few pages left at the soft limit then, and none at the hard one.
#define SOFT 16520
#define HARD (SOFT + 200)
#define LARGE 65536
#define SMALL 8192
// More than all that fit, also when each is a small one above the soft limit.
#define MOST 1200

static const char *const settings[] = {"/proc/sys/fs/pipe-user-pages-soft",
                                       "/proc/sys/fs/pipe-user-pages-hard"};

static long get(const char *path) {
    char text[32] = "";
    int fd = open(path, O_RDONLY);
    read(fd, text, sizeof text - 1);
    close(fd);
    return atol(text);
}

static int set(const char *path, long value) {
    char text[32];
    int length = snprintf(text, sizeof text, "%ld\n", value), fd = open(path, O_WRONLY);
    int ok = write(fd, text, length) == length;
    close(fd);
    return ok;
}

// Runs `program` as `user` in a child, and returns what it exits with.
static int as(uid_t user, int (*program)(void)) {
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        _exit(setresuid(user, user, user) == 0 ? program() : 99);
    }
    int status = 0;
    waitpid(child, &status, 0);
    return WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status);
}

static int size_of(const int ends[2]) {
    return fcntl(ends[0], F_GETPIPE_SZ);
}

static int pipes[MOST][2];

// How many pages each pipe counts more than it holds: 0 on Linux, 1 on OchraOS.
static int extra;

// As many pipes as there may be, or only until the first small one. Returns how many.
static int take(int until_small) {
    int count = 0;
    while (count < MOST && pipe(pipes[count]) == 0) {
        count++;
        if (until_small && size_of(pipes[count - 1]) != LARGE) {
            break;
        }
    }
    return count;
}

static void give_back(int count) {
    for (int i = 0; i < count; i++) {
        close(pipes[i][0]);
        close(pipes[i][1]);
    }
}

// How many large pipes there is room for now: all of them when nothing counts for the user.
static int room(void) {
    int count = take(1), large = 0;
    for (int i = 0; i < count; i++) {
        large += size_of(pipes[i]) == LARGE;
    }
    give_back(count);
    return large;
}

// As many as there may be next to the one that the user has all the time (see `keep_one`).
static int is_all(int large) {
    return large + 1 == SOFT / (16 + extra);
}

// Which of the two counts there are, from how many fit: 1 or 2, or 0 for neither.
static int find_extra(void) {
    int large = room();
    for (extra = 0; extra < 2; extra++) {
        if (is_all(large)) {
            return extra + 1;
        }
    }
    return 0;
}

static int has_all_room(void) {
    return is_all(room());
}

// The same for a user who has nothing.
static int has_everything(void) {
    return is_all(room() - 1);
}

static int has_no_room(void) {
    return room() == 0;
}

static int counts(void) {
    int count = take(0), error = errno, large = 0, small = 0, in_order = 1;
    for (int i = 0; i < count; i++) {
        int size = size_of(pipes[i]);
        large += size == LARGE;
        small += size == SMALL;
        in_order &= size == SMALL || small == 0;
    }
    check("first large ones, up to the soft limit", in_order && is_all(large));
    int pages = (large + 1) * (16 + extra) + small * (2 + extra);
    check("then small ones, up to the hard limit",
          large + small == count && pages <= HARD && pages + 2 + extra > HARD);
    printf("then errno %d\n", error);
    int fifo = open("/tmp/pipe-limit-fifo", O_RDWR);
    report("a FIFO that nobody has open", fifo);
    give_back(count);
    check("closed: there is all the room again", has_all_room());
    return 0;
}

static int sizes(void) {
    int count = take(1), *small = pipes[count - 1], *large = pipes[0];
    report("a small one holds", size_of(small));
    report("make it larger", fcntl(small[0], F_SETPIPE_SZ, LARGE));
    report("the same size", fcntl(small[0], F_SETPIPE_SZ, SMALL));
    report("make a large one smaller", fcntl(large[0], F_SETPIPE_SZ, 4096));
    report("and large again, as there is room", fcntl(large[0], F_SETPIPE_SZ, LARGE));
    report("but no more than it was", fcntl(large[0], F_SETPIPE_SZ, 2 * LARGE));
    int another[2];
    pipe(another);
    report("another one holds", size_of(another));
    close(another[0]);
    close(another[1]);
    fcntl(large[0], F_SETPIPE_SZ, 4096);
    fcntl(pipes[1][0], F_SETPIPE_SZ, 4096);
    pipe(another);
    report("and when two are smaller", size_of(another));
    return 0;
}

static char page[PIPE_BUF];

static int writable(int fd) {
    struct pollfd what = {fd, POLLOUT, 0};
    poll(&what, 1, 0);
    return (what.revents & POLLOUT) != 0;
}

static int polls(void) {
    int count = take(1), *small = pipes[count - 1];
    fcntl(small[1], F_SETFL, O_NONBLOCK);
    fcntl(small[0], F_SETFL, O_NONBLOCK);
    report("write a page", write(small[1], page, sizeof page));
    report("and another", write(small[1], page, sizeof page));
    report("it is full", write(small[1], page, sizeof page));
    report("writable", writable(small[1]));

    struct epoll_event event = {.events = EPOLLOUT | EPOLLET}, got;
    int epoll = epoll_create1(0);
    epoll_ctl(epoll, EPOLL_CTL_ADD, small[1], &event);
    report("EPOLLET says", epoll_wait(epoll, &got, 1, 0));
    read(small[0], page, 1);
    report("after one byte", epoll_wait(epoll, &got, 1, 0));
    read(small[0], page, sizeof page - 1);
    report("after the page", epoll_wait(epoll, &got, 1, 0));
    report("once", epoll_wait(epoll, &got, 1, 0));
    report("a page fits", write(small[1], page, sizeof page));

    // What poll says is what a write of a page does then, whatever was read before.
    int fits = 0, full = 0, wrong = 0;
    unsigned random = 1;
    for (int i = 0; i < 20000; i++) {
        random = random * 1103515245 + 12345;
        read(small[0], page, 1 + (random >> 16) % sizeof page);
        for (int j = 0; j < 2; j++) {
            int said = writable(small[1]);
            int done = write(small[1], page, sizeof page) == sizeof page;
            wrong += said != done;
            fits += done;
            full += !done;
        }
    }
    check("poll and write agree", wrong == 0 && fits > 1000 && full > 1000);
    return 0;
}

// Four programs write whole pages into one small pipe, and it is read in odd pieces.
static int whole_pages(void) {
    enum { WRITERS = 4, PAGES = 400 };
    int count = take(1), *small = pipes[count - 1];
    for (int writer = 0; writer < WRITERS; writer++) {
        if (fork() == 0) {
            memset(page, 'a' + writer, sizeof page);
            for (int i = 0; i < PAGES; i++) {
                if (write(small[1], page, sizeof page) != sizeof page) {
                    _exit(1);
                }
            }
            _exit(0);
        }
    }
    close(small[1]);
    static char all[WRITERS * PAGES * sizeof page + 1];
    size_t length = 0;
    ssize_t more;
    for (int piece = 1; (more = read(small[0], all + length,
                                     (size_t)piece < sizeof all - length ? (size_t)piece
                                                                         : sizeof all - length)) > 0;
         piece = piece * 7 % 9973) {
        length += more;
    }
    int torn = 0, seen[WRITERS] = {0};
    for (size_t at = 0; at + sizeof page <= length; at += sizeof page) {
        for (size_t i = 1; i < sizeof page; i++) {
            torn += all[at + i] != all[at];
        }
        seen[(all[at] - 'a') & 3]++;
    }
    check("every page arrives", length == sizeof all - 1 && seen[0] == PAGES && seen[1] == PAGES &&
                                    seen[2] == PAGES && seen[3] == PAGES);
    check("and in one piece", torn == 0);
    while (wait(NULL) > 0) {
    }
    return 0;
}

// Somebody of the user has everything there is, full of data, and is to let go of it in the way
// `how` says. A program of the same user looks before and after.
enum { CLOSES, EXITS, IS_KILLED, STARTS_A_PROGRAM, GIVES_IT_TO_A_CHILD, WAYS };

static void hold(int how, int ready, int go) {
    setresuid(USER, USER, USER);
    int count = take(0);
    for (int i = 0; i < count; i++) {
        fcntl(pipes[i][1], F_SETFL, O_NONBLOCK);
        // Not all of them: 64 MiB are much for a small machine.
        while ((i < 20 || i >= count - 20) && write(pipes[i][1], page, sizeof page) > 0) {
        }
        if (how == STARTS_A_PROGRAM) {
            fcntl(pipes[i][0], F_SETFD, FD_CLOEXEC);
            fcntl(pipes[i][1], F_SETFD, FD_CLOEXEC);
        }
    }
    char byte;
    pid_t child = how == GIVES_IT_TO_A_CHILD ? fork() : -1;
    if (child == 0) {
        // The last one that has them; its parent is gone when it is asked.
        read(go, &byte, 1);
        _exit(0);
    }
    write(ready, "x", 1);
    if (child > 0) {
        _exit(0);
    }
    read(go, &byte, 1);
    switch (how) {
    case CLOSES:
        give_back(count);
        write(ready, "x", 1);
        pause();
        break;
    case IS_KILLED:
        pause();
        break;
    case STARTS_A_PROGRAM:
        // It tells by what it writes that it runs, and goes on until its input ends.
        dup2(go, 0);
        dup2(ready, 1);
        execl("/bin/cat", "cat", NULL);
        break;
    }
    _exit(0);
}

static void lets_go(const char *what, int how) {
    int ready[2], go[2];
    pipe(ready);
    pipe(go);
    fflush(stdout);
    pid_t holder = fork();
    if (holder == 0) {
        close(ready[0]);
        close(go[1]);
        hold(how, ready[1], go[0]);
    }
    close(ready[1]);
    close(go[0]);
    char byte;
    read(ready[0], &byte, 1);
    int status, gone = 0;
    if (how == GIVES_IT_TO_A_CHILD) {
        waitpid(holder, &status, 0);
        gone = 1;
    }
    int before = as(USER, has_no_room), other = as(USER + 1, has_everything);
    if (how == IS_KILLED) {
        kill(holder, SIGKILL);
    } else {
        // For `cat`, one byte to let it start, and one that it sends back.
        write(go[1], "xy", how == STARTS_A_PROGRAM ? 2 : 1);
    }
    if (how == CLOSES || how == STARTS_A_PROGRAM) {
        read(ready[0], &byte, 1);
    } else if (gone) {
        // Until the child is gone, too: then nobody has the other end.
        read(ready[0], &byte, 1);
    } else {
        waitpid(holder, &status, 0);
        gone = 1;
    }
    int after = as(USER, has_all_room);
    // Nobody waits for an orphan: when it has closed `ready`, others may still be open.
    for (int i = 0; i < 200 && how == GIVES_IT_TO_A_CHILD && !after; i++) {
        usleep(5000);
        after = as(USER, has_all_room);
    }
    printf("%s: no room before %s, room for another user %s, all room after %s\n", what,
           before ? "yes" : "no", other ? "yes" : "no", after ? "yes" : "no");
    if (!gone) {
        kill(holder, SIGKILL);
        waitpid(holder, &status, 0);
    }
    close(ready[0]);
    close(go[1]);
}

// Calls that fail half-way, each more often than there is room for.
static int failures(void) {
    // The compiler is not to see that it leads nowhere.
    int bad[2], tries = 0, wrong = 0, *volatile nowhere = (int *)8;
    for (; tries < 1000; tries++) {
        wrong += pipe2(nowhere, 0) != -1 || errno != EFAULT;
        wrong += pipe2(bad, 0x40000000) != -1 || errno != EINVAL;
        wrong += open("/tmp/pipe-limit-fifo", O_WRONLY | O_NONBLOCK) != -1 || errno != ENXIO;
    }
    check("bad pointers, bad flags, nobody reads", tries == 1000 && wrong == 0);
    struct rlimit before;
    getrlimit(RLIMIT_NOFILE, &before);
    struct rlimit few = before;
    int null = open("/dev/null", O_RDONLY);
    for (int room_for = 0; room_for < 2; room_for++) {
        few.rlim_cur = null + 1 + room_for;
        setrlimit(RLIMIT_NOFILE, &few);
        for (int i = 0; i < 1000; i++) {
            wrong += pipe(bad) != -1 || errno != EMFILE;
        }
    }
    setrlimit(RLIMIT_NOFILE, &before);
    check("no descriptor for either end, or for one", wrong == 0);
    return has_all_room();
}

// Several at once take what there is: never more than the limit.
static int at_once(void) {
    int *pages = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    int least = HARD, most = 0;
    for (int round = 0; round < 20; round++) {
        *pages = 0;
        int ready[2], go[2];
        // These two are the user's as well, and the one that is kept: 48 pages, or 51.
        pipe(ready);
        pipe(go);
        pid_t takers[4];
        for (int i = 0; i < 4; i++) {
            takers[i] = fork();
            if (takers[i] == 0) {
                char byte;
                close(go[1]);
                read(go[0], &byte, 1);
                int count = take(0), sum = 0;
                for (int j = 0; j < count; j++) {
                    sum += size_of(pipes[j]) / 4096;
                }
                __atomic_fetch_add(pages, sum, __ATOMIC_SEQ_CST);
                write(ready[1], "x", 1);
                // Until all have counted.
                pause();
            }
        }
        close(go[1]);
        char byte;
        for (int i = 0; i < 4; i++) {
            read(ready[0], &byte, 1);
        }
        for (int i = 0; i < 4; i++) {
            kill(takers[i], SIGKILL);
            waitpid(takers[i], NULL, 0);
        }
        close(go[0]);
        close(ready[0]);
        close(ready[1]);
        least = *pages + 48 < least ? *pages + 48 : least;
        most = *pages + 48 > most ? *pages + 48 : most;
    }
    check("never above the hard limit", most <= HARD);
    // (Of 17 pages, a pipe can use 16.)
    check("and all of it was taken", least > HARD * 9 / 10);
    return 0;
}

// Pipes of root, in the hands of a user.
static int of_root(void) {
    check("they stay large", size_of(pipes[0]) == LARGE && size_of(pipes[19]) == LARGE);
    report("but the user cannot make them larger", fcntl(pipes[0][0], F_SETPIPE_SZ, 2 * LARGE));
    report("smaller, yes", fcntl(pipes[0][0], F_SETPIPE_SZ, 4096));
    return has_all_room();
}

// There is room for one more, and several want it at once, again and again.
static int last_place(void) {
    enum { PROGRAMS = 4, TRIES = 30000 };
    struct {
        int inside, had, two;
    } *shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    int count = take(0);
    close(pipes[count - 1][0]);
    close(pipes[count - 1][1]);
    for (int i = 0; i < PROGRAMS; i++) {
        if (fork() == 0) {
            for (int j = 0; j < TRIES; j++) {
                int mine[2];
                if (pipe(mine) < 0) {
                    continue;
                }
                __atomic_fetch_add(&shared->had, 1, __ATOMIC_SEQ_CST);
                __atomic_fetch_add(&shared->inside, 1, __ATOMIC_SEQ_CST);
                // Stays for a moment: another one that got in as well needs time to show.
                for (int k = 0; k < 1000; k++) {
                    if (__atomic_load_n(&shared->inside, __ATOMIC_SEQ_CST) > 1) {
                        __atomic_fetch_add(&shared->two, 1, __ATOMIC_SEQ_CST);
                        break;
                    }
                }
                // Before it gives the place back.
                __atomic_fetch_sub(&shared->inside, 1, __ATOMIC_SEQ_CST);
                close(mine[0]);
                close(mine[1]);
            }
            _exit(0);
        }
    }
    while (wait(NULL) > 0) {
    }
    check("the last place has one at a time", shared->had > 1000 && shared->two == 0);
    return 0;
}

// A program of the user that has one pipe until the end. What the kernel counts for a user may
// be forgotten with the last pipe, and then nobody would notice what was not given back.
static pid_t keep_one(void) {
    int ready[2];
    pipe(ready);
    pid_t keeper = fork();
    if (keeper == 0) {
        int kept[2];
        setresuid(USER, USER, USER);
        _exit(pipe(kept) < 0 || write(ready[1], "x", 1) != 1 || pause());
    }
    char byte;
    close(ready[1]);
    read(ready[0], &byte, 1);
    close(ready[0]);
    return keeper;
}

// As a set-user-ID program of root that the user has started.
static int for_another(void) {
    int large = 0;
    for (int i = 0; i < MOST; i++) {
        large += pipe(pipes[i]) == 0 && size_of(pipes[i]) == LARGE;
    }
    report("a set-user-ID program of root has no limits either", large);
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        setresuid(USER, USER, USER);
        _exit(has_no_room());
    }
    int status;
    waitpid(child, &status, 0);
    return WEXITSTATUS(status);
}

static int set_user_id(void) {
    return setresuid(USER, 0, 0) == 0 && for_another();
}

static void all_tests(void) {
    alarm(15);
    check("root sets the limits", set(settings[0], SOFT) && set(settings[1], HARD));
    check("they are set", get(settings[0]) == SOFT && get(settings[1]) == HARD);
    pid_t keeper = keep_one();
    extra = as(USER, find_extra) - 1;
    check("large ones up to the soft limit, to the page", extra >= 0);
    as(USER, counts);
    as(USER, sizes);
    as(USER, polls);
    as(USER, whole_pages);

    lets_go("close", CLOSES);
    lets_go("exit", EXITS);
    lets_go("killed", IS_KILLED);
    lets_go("execve", STARTS_A_PROGRAM);
    lets_go("inherited", GIVES_IT_TO_A_CHILD);
    check("all room after what failed", as(USER, failures));
    as(USER, at_once);
    as(USER, last_place);
    check("all room after that", as(USER, has_all_room));

    // So many are more than the hard limit.
    int large = 0;
    for (int i = 0; i < MOST; i++) {
        large += pipe(pipes[i]) == 0 && size_of(pipes[i]) == LARGE;
    }
    report("root has no limits, large pipes", large);
    check("its pipes do not count for the user who has them", as(USER, of_root));
    give_back(MOST);
    check("but it counts for the user who started it", as(0, set_user_id));
    set(settings[0], 0);
    set(settings[1], 0);
    check("0 is no limit", as(USER, room) == (MOST & 255));
    kill(keeper, SIGKILL);
}

// The program that changes the settings, for the one that puts them back.
static volatile pid_t worker;

static void stop_worker(int signal) {
    (void)signal;
    if (worker > 0) {
        kill(-worker, SIGKILL);
    }
}

// Runs `work`, which may change the settings, and puts them back whichever way it ends. They are
// those of the whole machine, maybe somebody's own, so that must not depend on this program being
// alive: a second one waits for the end, in a session of its own, where a Ctrl+C does not reach
// it, and the kernel tells it when the first one is gone, by SIGKILL as well. (Who kills the second
// one in that way has to put them back by hand.) Returns its ID; it ends with 0 if all went well.
static pid_t start_guarded(void (*work)(void)) {
    fflush(stdout);
    pid_t starter = getpid(), guard = fork();
    if (guard != 0) {
        return guard;
    }
    setsid();
    signal(SIGINT, SIG_IGN);
    signal(SIGHUP, SIG_IGN);
    signal(SIGQUIT, SIG_IGN);
    sigset_t term, before;
    sigemptyset(&term);
    sigaddset(&term, SIGTERM);
    sigprocmask(SIG_BLOCK, &term, &before);
    signal(SIGTERM, stop_worker);
    prctl(PR_SET_PDEATHSIG, SIGTERM);
    if (getppid() != starter) {
        // Gone already, and nothing is changed yet.
        _exit(1);
    }
    long soft = get(settings[0]), hard = get(settings[1]);
    worker = fork();
    if (worker == 0) {
        // A group for it and all that it starts.
        setpgid(0, 0);
        signal(SIGINT, SIG_DFL);
        signal(SIGHUP, SIG_DFL);
        signal(SIGQUIT, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        sigprocmask(SIG_SETMASK, &before, NULL);
        work();
        fflush(stdout);
        _exit(0);
    }
    setpgid(worker, worker);
    sigprocmask(SIG_SETMASK, &before, NULL);
    // Not collected at once: until then the number of the group is nobody else's.
    siginfo_t end;
    while (waitid(P_PID, worker, &end, WEXITED | WNOWAIT) < 0 && errno == EINTR) {
    }
    stop_worker(0);
    pid_t ended = worker;
    worker = 0;
    int status = 1;
    waitpid(ended, &status, 0);
    int back = set(settings[0], soft) && set(settings[1], hard) && get(settings[0]) == soft &&
               get(settings[1]) == hard;
    _exit(!back || status != 0);
}

static int told[2];

static void change_and_wait(void) {
    set(settings[0], SOFT);
    set(settings[1], HARD);
    write(told[1], "x", 1);
    pause();
}

static void change_and_crash(void) {
    set(settings[0], SOFT);
    set(settings[1], HARD);
    write(told[1], "x", 1);
    kill(getpid(), SIGKILL);
}

// Ends a program like this one in the middle, by `signal` or because its work crashes.
static void interrupted(const char *how, int signal) {
    long soft = get(settings[0]), hard = get(settings[1]);
    pipe(told);
    fflush(stdout);
    pid_t program = fork();
    if (program == 0) {
        waitpid(start_guarded(signal ? change_and_wait : change_and_crash), NULL, 0);
        _exit(0);
    }
    close(told[1]);
    char byte;
    int changed = read(told[0], &byte, 1) == 1 &&
                  (!signal || (get(settings[0]) == SOFT && get(settings[1]) == HARD));
    if (signal) {
        kill(program, signal);
    }
    int status;
    waitpid(program, &status, 0);
    int ended = signal ? WIFSIGNALED(status) && WTERMSIG(status) == signal : status == 0;
    // Everybody has the other end, and the one who puts the settings back is the last to go.
    int all_gone = read(told[0], &byte, 1) == 0;
    close(told[0]);
    printf("%s: changed %s, ended %s, put back %s\n", how, changed ? "yes" : "no",
           ended && all_gone ? "yes" : "no",
           get(settings[0]) == soft && get(settings[1]) == hard ? "yes" : "no");
}

int main(void) {
    alarm(20);
    long soft = get(settings[0]), hard = get(settings[1]);
    interrupted("SIGINT", SIGINT);
    interrupted("SIGTERM", SIGTERM);
    interrupted("SIGKILL", SIGKILL);
    interrupted("a crash", 0);
    unlink("/tmp/pipe-limit-fifo");
    mkfifo("/tmp/pipe-limit-fifo", 0666);
    chmod("/tmp/pipe-limit-fifo", 0666);
    struct rlimit descriptors;
    getrlimit(RLIMIT_NOFILE, &descriptors);
    // For the pipes of root and those of the user, in one program.
    descriptors.rlim_cur = 4 * MOST + 100;
    if (descriptors.rlim_max < descriptors.rlim_cur) {
        descriptors.rlim_max = descriptors.rlim_cur;
    }
    setrlimit(RLIMIT_NOFILE, &descriptors);
    int status = 1;
    waitpid(start_guarded(all_tests), &status, 0);
    check("put back", get(settings[0]) == soft && get(settings[1]) == hard);
    unlink("/tmp/pipe-limit-fifo");
    return status != 0;
}
