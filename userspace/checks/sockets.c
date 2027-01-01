// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Pairs of sockets of a user who has too much waiting in pipes and sockets (docs/sockets.md, "What
// a user may keep in them"): what one still takes, that poll(2) and epoll(7) say what a send will
// do, that room in one socket is heard of by those who wait at another, and that everything is
// given back whichever way a pair goes.
//
// Run by /init, as root. Not one of /tests, which are compared with the host: Linux has these
// limits only for pipes. What pipes do is in userspace/tests/pipe_limit_root.c. It checks its
// results itself, prints a line for each check that fails, and ends with
// "sockets: all N checks passed".

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

// Not one of `lowmemory`, which may run in the same minute: the kernel tells only once a minute that
// a user is at the limit, and `cargo xtask test` looks for the lines about both.
#define USER 4005
#define ANOTHER 4006
#define SOFT 200
#define HARD 400
#define LONGEST (212992 - 32)
#define MOST 300

static struct {
    atomic_int checks, failures;
} *shared;

static void expect(const char *what, int ok) {
    int error = errno;
    shared->checks++;
    if (!ok) {
        shared->failures++;
        printf("sockets: FAILED %s (errno %d)\n", what, error);
        fflush(stdout);
    }
}

static long setting(const char *path, long value) {
    char text[32] = "";
    int fd = open(path, O_RDWR);
    read(fd, text, sizeof text - 1);
    if (value >= 0) {
        dprintf(fd, "%ld\n", value);
    }
    close(fd);
    return atol(text);
}

static long soft(long value) {
    return setting("/proc/sys/fs/pipe-user-pages-soft", value);
}

static long hard(long value) {
    return setting("/proc/sys/fs/pipe-user-pages-hard", value);
}

// Runs `program` as `user` in a child, and returns what it exits with.
static int as(uid_t user, int (*program)(void)) {
    pid_t child = fork();
    if (child == 0) {
        alarm(20);
        _exit(setresuid(user, user, user) == 0 ? program() : 99);
    }
    int status = 0;
    waitpid(child, &status, 0);
    // One more check only if it fails: how often this runs is not always the same.
    if (!WIFEXITED(status) || WEXITSTATUS(status) == 99) {
        expect("a part runs to its end", 0);
    }
    return WIFEXITED(status) ? WEXITSTATUS(status) : 0;
}

static char data[LONGEST];
static const int kinds[] = {SOCK_STREAM, SOCK_DGRAM, SOCK_SEQPACKET};

static void pair(int kind, int ends[2]) {
    if (socketpair(AF_UNIX, kind, 0, ends) < 0) {
        ends[0] = ends[1] = -1;
    }
}

static long send_now(int fd, size_t length) {
    return send(fd, data, length, MSG_DONTWAIT | MSG_NOSIGNAL);
}

static long take_now(int fd) {
    return recv(fd, data, sizeof data, MSG_DONTWAIT);
}

static int writable(int fd) {
    struct pollfd what = {fd, POLLOUT, 0};
    poll(&what, 1, 0);
    return (what.revents & POLLOUT) != 0;
}

static int pipes[MOST][2];

// Pipes until the soft limit is passed, by small ones. Returns how many.
static int go_above_the_soft_limit(void) {
    int count = 0, small = 0;
    while (count < MOST && small < 6 && pipe(pipes[count]) == 0) {
        small += fcntl(pipes[count++][0], F_GETPIPE_SZ) != 65536;
    }
    return count;
}

static void close_pipes(int count) {
    for (int i = 0; i < count; i++) {
        close(pipes[i][0]);
        close(pipes[i][1]);
    }
}

// How many pages are free up to the hard limit, by pairs, which count one.
static int pages_left(void) {
    static int ends[HARD + 1][2];
    int count = 0;
    while (count <= HARD && socketpair(AF_UNIX, SOCK_STREAM, 0, ends[count]) == 0) {
        count++;
    }
    for (int i = 0; i < count; i++) {
        close(ends[i][0]);
        close(ends[i][1]);
    }
    return count;
}

// One pipe is the user's all the time (`main`): 17 pages.
#define ALL_LEFT (HARD - 17)

static int exit_all_left(void) {
    return pages_left() == ALL_LEFT;
}

static int what_it_counts(void) {
    int ends[2], left = pages_left();
    expect("a pair counts a page", left == ALL_LEFT);
    pair(SOCK_STREAM, ends);
    send_now(ends[0], 1);
    expect("one byte counts a page", pages_left() == ALL_LEFT - 2);
    send_now(ends[1], 4097);
    expect("both ways count", pages_left() == ALL_LEFT - 4);
    take_now(ends[0]);
    take_now(ends[1]);
    expect("what was read does not", pages_left() == ALL_LEFT - 1);
    send_now(ends[0], 10000);
    shutdown(ends[0], SHUT_RDWR);
    expect("after shutdown it does", pages_left() == ALL_LEFT - 4);
    close(ends[1]);
    expect("nobody can read it any more", pages_left() == ALL_LEFT - 1);
    close(ends[0]);

    pair(SOCK_DGRAM, ends);
    int messages = 0;
    while (send_now(ends[0], 0) == 0) {
        messages++;
    }
    expect("empty messages count a page for their list",
           messages > 50 && pages_left() == ALL_LEFT - 2);
    send_now(ends[1], 5000);
    expect("what goes the other way counts as well", pages_left() == ALL_LEFT - 5);
    close(ends[0]);
    expect("and goes with the end where it waited", pages_left() == ALL_LEFT - 2);
    send_now(ends[1], 1);
    expect("a datagram socket drops what its old partner sent", pages_left() == ALL_LEFT - 1);
    close(ends[1]);
    expect("all is given back", pages_left() == ALL_LEFT);
    return 0;
}

static int takes_a_little(void) {
    int ends[2];
    long with_room[3], above[3];
    for (int i = 0; i < 3; i++) {
        long more;
        pair(kinds[i], ends);
        for (with_room[i] = 0; (more = send_now(ends[0], 1000)) > 0; with_room[i] += more) {
        }
        close(ends[0]);
        close(ends[1]);
    }
    expect("much fits with room", with_room[0] > 200000 && with_room[1] > 100000 &&
                                      with_room[2] == with_room[1]);
    go_above_the_soft_limit();
    for (int i = 0; i < 3; i++) {
        long more;
        pair(kinds[i], ends);
        for (above[i] = 0; (more = send_now(ends[0], 1000)) > 0; above[i] += more) {
        }
        expect("then it is full", errno == EAGAIN && !writable(ends[0]));
        close(ends[0]);
        close(ends[1]);
    }
    expect("little fits above the limit", above[0] >= 8192 && above[0] < 9192 &&
                                              above[1] >= 4000 && above[1] < 8192 &&
                                              above[2] == above[1]);
    for (int i = 0; i < 3; i++) {
        struct epoll_event event = {.events = EPOLLOUT | EPOLLET}, got;
        int epoll = epoll_create1(0);
        pair(kinds[i], ends);
        expect("it can be written to", writable(ends[0]));
        // A program that waits for it must not wait for ever: so without MSG_DONTWAIT. (A stream
        // takes pieces of 32 KiB.)
        size_t long_one = kinds[i] == SOCK_STREAM ? 32768 : LONGEST;
        expect("an empty one takes the longest message",
               send(ends[0], data, long_one, 0) == (long)long_one);
        expect("and then nothing", send_now(ends[0], 1) == -1 && errno == EAGAIN);
        expect("poll says so", !writable(ends[0]));
        epoll_ctl(epoll, EPOLL_CTL_ADD, ends[0], &event);
        expect("and EPOLLET", epoll_wait(epoll, &got, 1, 0) == 0);
        expect("it arrives whole", take_now(ends[1]) == (long)long_one);
        expect("now there is room", epoll_wait(epoll, &got, 1, 0) == 1 && got.events == EPOLLOUT);
        expect("which is told once", epoll_wait(epoll, &got, 1, 0) == 0);
        expect("the next one", send_now(ends[0], long_one) == (long)long_one);
        close(epoll);
        close(ends[0]);
        close(ends[1]);
    }
    return 0;
}

// Whenever poll says that there is room, a send works; whenever one fails, poll says so.
static int polls_right(void) {
    go_above_the_soft_limit();
    for (int i = 0; i < 3; i++) {
        int ends[2], sent = 0, full = 0, wrong = 0;
        unsigned random = 1;
        pair(kinds[i], ends);
        for (int j = 0; j < 20000; j++) {
            random = random * 1103515245 + 12345;
            size_t length = 1 + (random >> 16) % 3000;
            int said = writable(ends[0]);
            int done = send_now(ends[0], length) == (long)length;
            wrong += (said && !done) || (!done && writable(ends[0]));
            sent += done;
            full += !done;
            if ((random >> 8) % 3 == 0) {
                recv(ends[1], data, 1 + (random >> 12) % 5000, MSG_DONTWAIT);
            }
        }
        expect("poll and send agree", wrong == 0 && sent > 1000 && full > 1000);
        close(ends[0]);
        close(ends[1]);
    }
    return 0;
}

// Nobody reads what waits in a socket, but its user has less somewhere else, in one of these
// ways. Who waits for room is to hear of it, however they wait.
enum { PIPES_ARE_CLOSED, PIPES_GET_SMALLER, SOCKETS_ARE_READ, LIMIT_GOES, WAYS_TO_GET_ROOM };
enum { SENDS, POLLS, WAITS_WITH_EPOLL, WAITERS };

static int hears_of_room_elsewhere(void) {
    // Root can take the limit away in the end, and all before is done as the user.
    setresuid(USER, USER, 0);
    for (int way = 0; way < WAYS_TO_GET_ROOM; way++) {
        int go[2], full[2], others[5][2], count = 0;
        if (way == SOCKETS_ARE_READ) {
            for (int i = 0; i < 5; i++) {
                pair(SOCK_SEQPACKET, others[i]);
                send_now(others[i][0], LONGEST);
            }
        } else {
            count = go_above_the_soft_limit();
        }
        pair(SOCK_STREAM, full);
        pipe(go);
        while (send_now(full[0], 1000) > 0) {
        }
        pid_t waiters[WAITERS];
        int epoll = epoll_create1(0);
        struct epoll_event event = {.events = EPOLLOUT | EPOLLET}, got;
        epoll_ctl(epoll, EPOLL_CTL_ADD, full[0], &event);
        expect("there is no room yet", epoll_wait(epoll, &got, 1, 0) == 0);
        for (int how = 0; how < WAITERS; how++) {
            waiters[how] = fork();
            if (waiters[how] == 0) {
                // They do not hold what is to be closed.
                close_pipes(count);
                alarm(5);
                struct pollfd what = {full[0], POLLOUT, 0};
                write(go[1], "x", 1);
                switch (how) {
                case SENDS:
                    _exit(send(full[0], data, 1, 0) != 1);
                case POLLS:
                    _exit(poll(&what, 1, -1) != 1 || what.revents != POLLOUT);
                default:
                    _exit(epoll_wait(epoll, &got, 1, -1) != 1 || got.events != EPOLLOUT);
                }
            }
        }
        char byte;
        for (int how = 0; how < WAITERS; how++) {
            read(go[0], &byte, 1);
        }
        // So that they wait. (If one is late, it has it easier, and the check proves less.)
        usleep(50000);
        int status;
        expect("all wait", waitpid(-1, &status, WNOHANG) == 0);
        switch (way) {
        case PIPES_ARE_CLOSED:
            close_pipes(count);
            break;
        case PIPES_GET_SMALLER:
            for (int i = 0; i < count; i++) {
                fcntl(pipes[i][0], F_SETPIPE_SZ, 4096);
            }
            break;
        case SOCKETS_ARE_READ:
            for (int i = 0; i < 5; i++) {
                take_now(others[i][1]);
            }
            break;
        default:
            seteuid(0);
            soft(0);
        }
        for (int how = 0; how < WAITERS; how++) {
            static const char *const ways[] = {"pipes are closed", "pipes get smaller",
                                               "sockets are read", "the limit goes"};
            static const char *const names[] = {"send", "poll", "epoll_wait"};
            char what[64];
            snprintf(what, sizeof what, "%s: %s", ways[way], names[how]);
            waitpid(waiters[how], &status, 0);
            expect(what, WIFEXITED(status) && WEXITSTATUS(status) == 0);
        }
        if (way == SOCKETS_ARE_READ) {
            for (int i = 0; i < 5; i++) {
                close(others[i][0]);
                close(others[i][1]);
            }
        } else if (way != PIPES_ARE_CLOSED) {
            close_pipes(count);
        }
        close(epoll);
        close(full[0]);
        close(full[1]);
        close(go[0]);
        close(go[1]);
    }
    return 0;
}

static int refuses(void) {
    int ends[HARD][2], count = 0, error = 0;
    while (count < HARD && error == 0) {
        pair(SOCK_SEQPACKET, ends[count]);
        if (ends[count][0] < 0) {
            break;
        }
        // Not MSG_DONTWAIT: it is an error, and no reason to wait.
        error = send(ends[count][0], data, LONGEST, MSG_NOSIGNAL) < 0 ? errno : 0;
        count++;
    }
    expect("a send fails above the hard limit", error == ENOBUFS && count > 3 && count < 9);
    expect("and nothing of it arrives", take_now(ends[count - 1][1]) == -1 && errno == EAGAIN);
    int last[HARD][2], pairs = 0;
    while (pairs < HARD && socketpair(AF_UNIX, SOCK_STREAM, 0, last[pairs]) == 0) {
        pairs++;
    }
    expect("then there are no new pairs", pairs < 60 && errno == ENFILE);
    int none[2];
    expect("nor pipes", pipe(none) == -1 && errno == ENFILE);
    expect("what is there can be read", take_now(ends[0][1]) == LONGEST);
    expect("and there is room again",
           send(ends[count - 1][0], data, LONGEST, MSG_NOSIGNAL) == LONGEST);
    return 0;
}

// 0 is no limit, as for pipes.
static int has_no_hard_limit(void) {
    int ends[10][2], taken = 0;
    for (int i = 0; i < 10; i++) {
        pair(SOCK_SEQPACKET, ends[i]);
        taken += send_now(ends[i][0], LONGEST) == LONGEST;
    }
    expect("with 0 there is no limit", taken == 10 && 10 * (LONGEST / 4096) > HARD);
    return 0;
}

// Everything there is, in every kind of socket, and then it goes in the way `how` says.
enum { EXITS, IS_KILLED, IS_LEFT_TO_A_CHILD, WAYS };

static void hold(int how, int ready, int go) {
    setresuid(USER, USER, USER);
    int ends[2], error = 0;
    for (int i = 0; error != ENOBUFS && i < HARD; i++) {
        pair(kinds[i % 3], ends);
        while (send_now(ends[0], 30000) > 0 || send_now(ends[1], 30000) > 0) {
        }
        error = ends[0] < 0 ? ENOBUFS : errno;
    }
    char byte;
    if (how == IS_LEFT_TO_A_CHILD && fork() != 0) {
        _exit(0);
    }
    write(ready, "x", 1);
    read(go, &byte, 1);
    if (how == IS_KILLED) {
        pause();
    }
    _exit(0);
}

static int exit_pages_left(void) {
    return pages_left() < 60;
}

static void comes_back(const char *what, int how) {
    int ready[2], go[2];
    pipe(ready);
    pipe(go);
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
    expect("somebody has nearly all of it", as(USER, exit_pages_left) == 1);
    if (how == IS_KILLED) {
        kill(holder, SIGKILL);
    }
    close(go[1]);
    waitpid(holder, NULL, 0);
    int back = as(USER, exit_all_left);
    for (int i = 0; i < 200 && !back && how == IS_LEFT_TO_A_CHILD; i++) {
        usleep(5000);
        back = as(USER, exit_all_left);
    }
    expect(what, back == 1);
    close(ready[0]);
}

static int fails_half_way(void) {
    int *volatile nowhere = (int *)8;
    int wrong = 0, ends[2];
    for (int i = 0; i < 1000; i++) {
        wrong += socketpair(AF_UNIX, SOCK_STREAM, 0, nowhere) != -1 || errno != EFAULT;
        wrong += socketpair(AF_UNIX, SOCK_STREAM, 77, ends) != -1;
    }
    expect("calls that fail", wrong == 0);
    pair(SOCK_SEQPACKET, ends);
    for (int i = 0; i < 1000; i++) {
        wrong += send(ends[0], nowhere, 100, MSG_DONTWAIT) != -1 || errno != EFAULT;
    }
    expect("sends that fail", wrong == 0);
    close(ends[0]);
    close(ends[1]);
    return exit_all_left();
}

static int roots_pair[2];

static long fill(int fd) {
    long sent = 0, more;
    while ((more = send_now(fd, 1000)) > 0) {
        sent += more;
    }
    return sent;
}

static int has_roots_pair(void) {
    go_above_the_soft_limit();
    expect("what root has made has no limits", fill(roots_pair[0]) > 200000);
    return 0;
}

// Root itself, with more than both limits.
static int root_has_more(void) {
    int ends[2], count = 0;
    while (count < 30 && pipe(pipes[count]) == 0) {
        count++;
    }
    pair(SOCK_STREAM, ends);
    expect("root has no limits", count == 30 && fill(ends[0]) > 200000);
    return 0;
}

int main(void) {
    shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    setvbuf(stdout, NULL, _IOLBF, 0);
    long soft_before = soft(SOFT), hard_before = hard(HARD);
    expect("the limits are set", soft(-1) == SOFT && hard(-1) == HARD);

    // The user has a pipe until the end: what is counted may be forgotten with the last one.
    int ready[2], kept[2];
    pipe(ready);
    pid_t keeper = fork();
    if (keeper == 0) {
        setresuid(USER, USER, USER);
        _exit(pipe(kept) < 0 || write(ready[1], "x", 1) != 1 || pause());
    }
    char byte;
    read(ready[0], &byte, 1);

    as(USER, what_it_counts);
    as(USER, takes_a_little);
    as(USER, polls_right);
    as(0, hears_of_room_elsewhere);
    soft(SOFT);
    as(USER, refuses);
    // Who was not at the limit before, so that the log tells of a send that fails.
    as(ANOTHER, refuses);
    hard(0);
    as(USER, has_no_hard_limit);
    hard(HARD);
    expect("all of that is given back", as(USER, exit_all_left) == 1);
    comes_back("a program ends", EXITS);
    comes_back("a program is killed", IS_KILLED);
    comes_back("a program has left it to a child", IS_LEFT_TO_A_CHILD);
    expect("calls that fail keep nothing", as(USER, fails_half_way) == 1);
    pair(SOCK_STREAM, roots_pair);
    as(USER, has_roots_pair);
    as(0, root_has_more);
    expect("and does not count for the user", as(USER, exit_all_left) == 1);

    kill(keeper, SIGKILL);
    waitpid(keeper, NULL, 0);
    soft(soft_before);
    hard(hard_before);
    expect("the limits are as before", soft(-1) == soft_before && hard(-1) == hard_before);
    if (shared->failures == 0) {
        printf("sockets: all %d checks passed\n", shared->checks);
    } else {
        printf("sockets: %d of %d checks failed\n", shared->failures, shared->checks);
    }
    return shared->failures != 0;
}
