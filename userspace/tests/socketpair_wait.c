// SPDX-License-Identifier: MIT OR Apache-2.0
//
// socketpair(2) between processes and threads: waiting for data and for room, what ends a wait
// (the other end closes, shutdown(2), a signal), MSG_WAITALL, several at one end at once, epoll(7),
// and SO_PEERCRED after the process that it names is gone.

#define _GNU_SOURCE
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "common.h"

static const struct {
    int type;
    const char *name;
} kinds[] = {{SOCK_STREAM, "stream"}, {SOCK_DGRAM, "datagram"}, {SOCK_SEQPACKET, "seqpacket"}};

static int ends[2];
static char data[200000], got[200000];
static volatile sig_atomic_t broken_pipes, alarms;

static void count(int signal) {
    if (signal == SIGPIPE) {
        broken_pipes++;
    } else {
        alarms++;
    }
}

static void result(const char *what, long value) {
    int error = errno;
    printf("  %s: %ld", what, value);
    if (value == -1) {
        printf(" errno %d", error);
    }
    printf("%s\n", broken_pipes ? " and SIGPIPE" : "");
    broken_pipes = 0;
}

static void new_pair(int type) {
    if (socketpair(AF_UNIX, type, 0, ends) != 0) {
        report("socketpair", -1);
        exit(1);
    }
}

static void close_pair(void) {
    close(ends[0]);
    close(ends[1]);
}

static long long now_ms(void) {
    struct timespec time;
    clock_gettime(CLOCK_MONOTONIC, &time);
    return time.tv_sec * 1000LL + time.tv_nsec / 1000000;
}

static void *or_fail(int error) {
    if (error) {
        printf("no thread: %d\n", error);
        exit(1);
    }
    return NULL;
}

// What another thread does to end a wait, after a while.
static struct later {
    int fd;
    enum { SEND, CLOSE, SHUT } what;
    int how;
    const char *bytes;
} later;

static void *do_later(void *argument) {
    (void)argument;
    usleep(30000);
    switch (later.what) {
    case SEND:
        send(later.fd, later.bytes, strlen(later.bytes), 0);
        break;
    case CLOSE:
        close(later.fd);
        break;
    case SHUT:
        shutdown(later.fd, later.how);
        break;
    }
    return NULL;
}

static pthread_t in_a_while(struct later what) {
    pthread_t thread;
    later = what;
    or_fail(pthread_create(&thread, NULL, do_later, NULL));
    return thread;
}

static void waiting_for_data(int type) {
    new_pair(type);
    long long start = now_ms();
    pthread_t thread = in_a_while((struct later){ends[1], SEND, 0, "hello"});
    result("wait for data", recv(ends[0], got, 9, 0));
    check("  as long as it took", now_ms() - start >= 20);
    pthread_join(thread, NULL);
    thread = in_a_while((struct later){ends[0], SHUT, SHUT_RD, NULL});
    result("until this end is shut down", recv(ends[0], got, 9, 0));
    pthread_join(thread, NULL);
    close_pair();
    if (type != SOCK_DGRAM) {
        new_pair(type);
        thread = in_a_while((struct later){ends[1], SHUT, SHUT_WR, NULL});
        result("until the other end is shut down", recv(ends[0], got, 9, 0));
        pthread_join(thread, NULL);
        close_pair();
        new_pair(type);
        thread = in_a_while((struct later){ends[1], CLOSE, 0, NULL});
        result("until it is closed", recv(ends[0], got, 9, 0));
        pthread_join(thread, NULL);
        close(ends[0]);
    }
}

// Sends until nothing more fits.
static void fill(void) {
    int sent = 0;
    while (send(ends[0], data, 1000, MSG_DONTWAIT) > 0) {
        sent++;
    }
    while (send(ends[0], data, 1, MSG_DONTWAIT) > 0) {
    }
    check("  something fits", sent > 50);
}

static void *drain(void *argument) {
    (void)argument;
    usleep(30000);
    while (recv(ends[1], got, 1000, MSG_DONTWAIT) > 0) {
    }
    return NULL;
}

static void waiting_for_room(int type) {
    new_pair(type);
    fill();
    pthread_t thread;
    or_fail(pthread_create(&thread, NULL, drain, NULL));
    long long start = now_ms();
    result("wait for room", send(ends[0], "a", 1, 0));
    check("  as long as it took", now_ms() - start >= 20);
    pthread_join(thread, NULL);
    while (recv(ends[1], got, 1000, MSG_DONTWAIT) > 0) {
    }
    fill();
    or_fail(pthread_create(&thread, NULL, drain, NULL));
    struct pollfd poll_fd = {ends[0], POLLOUT, 0};
    result("the same with poll", poll(&poll_fd, 1, 5000));
    printf("  poll %#x\n", (unsigned)poll_fd.revents);
    pthread_join(thread, NULL);
    while (recv(ends[1], got, 1000, MSG_DONTWAIT) > 0) {
    }
    fill();
    thread = in_a_while((struct later){ends[0], SHUT, SHUT_WR, NULL});
    result("until this end is shut down", send(ends[0], "a", 1, 0));
    pthread_join(thread, NULL);
    close_pair();

    new_pair(type);
    fill();
    thread = in_a_while((struct later){ends[1], SHUT, SHUT_RD, NULL});
    // A datagram socket that was full waits on: the other end being shut is none of its business
    // before there is room.
    if (type != SOCK_DGRAM) {
        result("until the other end is shut down", send(ends[0], "a", 1, 0));
    }
    pthread_join(thread, NULL);
    close_pair();

    new_pair(type);
    fill();
    thread = in_a_while((struct later){ends[1], CLOSE, 0, NULL});
    result("until it is closed", send(ends[0], "a", 1, 0));
    pthread_join(thread, NULL);
    result("the next one", send(ends[0], "a", 1, 0));
    close(ends[0]);
}

static void signals(int type) {
    new_pair(type);
    struct sigaction action = {.sa_handler = count};
    sigaction(SIGALRM, &action, NULL);
    ualarm(30000, 0);
    result("a signal in between", recv(ends[0], got, 9, 0));
    action.sa_flags = SA_RESTART;
    sigaction(SIGALRM, &action, NULL);
    alarms = 0;
    pthread_t thread = in_a_while((struct later){ends[1], SEND, 0, "after"});
    ualarm(5000, 0);
    result("with SA_RESTART", recv(ends[0], got, 9, 0));
    pthread_join(thread, NULL);
    check("  and it came", alarms == 1);

    fill();
    action.sa_flags = 0;
    sigaction(SIGALRM, &action, NULL);
    ualarm(30000, 0);
    result("while there is no room", send(ends[0], "a", 1, 0));
    close_pair();
}

static void *send_in_parts(void *argument) {
    (void)argument;
    for (int i = 0; i < 5; i++) {
        usleep(5000);
        send(ends[1], "1234", 4, 0);
    }
    return NULL;
}

static void wait_for_all(int type) {
    new_pair(type);
    pthread_t thread;
    or_fail(pthread_create(&thread, NULL, send_in_parts, NULL));
    result("20 bytes, MSG_WAITALL", recv(ends[0], got, 20, MSG_WAITALL));
    pthread_join(thread, NULL);
    while (recv(ends[0], got, 20, MSG_DONTWAIT) > 0) {
    }
    send(ends[1], "1234", 4, 0);
    result("look, MSG_WAITALL", recv(ends[0], got, 20, MSG_WAITALL | MSG_PEEK | MSG_DONTWAIT));
    if (type == SOCK_STREAM) {
        struct sigaction action = {.sa_handler = count};
        sigaction(SIGALRM, &action, NULL);
        ualarm(30000, 0);
        result("until a signal", recv(ends[0], got, 20, MSG_WAITALL));
        send(ends[1], "123", 3, 0);
        thread = in_a_while((struct later){ends[1], CLOSE, 0, NULL});
        result("until the end", recv(ends[0], got, 20, MSG_WAITALL));
        pthread_join(thread, NULL);
        close(ends[0]);
        return;
    }
    close_pair();
}

// Much more than fits: whoever sends has to wait again and again.
static void much(int type) {
    new_pair(type);
    const long all = 2000000;
    long piece = type == SOCK_STREAM ? (long)sizeof data : 1000;
    pid_t child = fork();
    if (child == 0) {
        close(ends[1]);
        for (long sent = 0; sent < all;) {
            long more = send(ends[0], data + sent % (long)sizeof data, piece, 0);
            if (more != piece) {
                _exit(1);
            }
            sent += more;
        }
        _exit(0);
    }
    close(ends[0]);
    long total = 0, wrong = 0, more;
    while (total < all && (more = recv(ends[1], got, type == SOCK_STREAM ? 77777 : 3000, 0)) > 0) {
        for (long i = 0; i < more; i++) {
            wrong += got[i] != data[(total + i) % (long)sizeof data];
        }
        total += more;
    }
    int status = -1;
    waitpid(child, &status, 0);
    result("bytes in all", total);
    result("wrong ones", wrong);
    result("the sender's status", status);
    close(ends[1]);
}

// Several senders and several receivers at the same two ends. Everything arrives once and whole:
// small pieces of a stream are never torn apart either, however full it is.
enum { SENDERS = 3, RECEIVERS = 3, EACH = 4000 };
static unsigned char seen[SENDERS][EACH];
static int torn, twice;

static void *send_numbers(void *argument) {
    uint32_t sender = (uint32_t)(uintptr_t)argument;
    for (uint32_t i = 0; i < EACH; i++) {
        uint32_t record[25];
        for (int word = 0; word < 25; word++) {
            record[word] = sender << 24 | i;
        }
        send(ends[0], record, sizeof record, 0);
    }
    return NULL;
}

static void *receive_numbers(void *argument) {
    (void)argument;
    for (;;) {
        uint32_t record[25];
        long length = recv(ends[1], record, sizeof record, 0);
        if (length <= 0) {
            return NULL;
        }
        uint32_t sender = record[0] >> 24, number = record[0] & 0xffffff;
        int whole = length == sizeof record && sender < SENDERS && number < EACH;
        for (int word = 1; whole && word < 25; word++) {
            whole = record[word] == record[0];
        }
        if (!whole) {
            __atomic_add_fetch(&torn, 1, __ATOMIC_RELAXED);
        } else if (__atomic_exchange_n(&seen[sender][number], 1, __ATOMIC_RELAXED)) {
            __atomic_add_fetch(&twice, 1, __ATOMIC_RELAXED);
        }
    }
}

static void many_at_once(int type) {
    new_pair(type);
    memset(seen, 0, sizeof seen);
    torn = twice = 0;
    pthread_t senders[SENDERS], receivers[RECEIVERS];
    for (int i = 0; i < RECEIVERS; i++) {
        or_fail(pthread_create(&receivers[i], NULL, receive_numbers, NULL));
    }
    for (int i = 0; i < SENDERS; i++) {
        or_fail(pthread_create(&senders[i], NULL, send_numbers, (void *)(uintptr_t)i));
    }
    for (int i = 0; i < SENDERS; i++) {
        pthread_join(senders[i], NULL);
    }
    // The receivers take what is left, and then they see the end.
    while (recv(ends[1], got, 1, MSG_PEEK | MSG_DONTWAIT) > 0) {
        usleep(1000);
    }
    shutdown(ends[1], SHUT_RD);
    for (int i = 0; i < RECEIVERS; i++) {
        pthread_join(receivers[i], NULL);
    }
    int arrived = 0;
    for (int i = 0; i < SENDERS * EACH; i++) {
        arrived += seen[i / EACH][i % EACH];
    }
    result("arrived", arrived);
    result("torn", torn);
    result("twice", twice);
    close_pair();
}

static void events(const char *what, int epoll) {
    struct epoll_event event = {0};
    int ready = epoll_wait(epoll, &event, 1, 0);
    printf("  %s: %d", what, ready);
    if (ready > 0) {
        printf(" %#x", event.events);
    }
    printf("\n");
}

static void with_epoll(int type) {
    new_pair(type);
    int epoll = epoll_create1(0);
    struct epoll_event event = {.events = EPOLLIN | EPOLLOUT | EPOLLRDHUP | EPOLLET};
    result("EPOLL_CTL_ADD", epoll_ctl(epoll, EPOLL_CTL_ADD, ends[0], &event));
    events("at first", epoll);
    events("again", epoll);
    send(ends[1], "one", 3, 0);
    events("something came", epoll);
    send(ends[1], "two", 3, 0);
    events("something more", epoll);
    events("again", epoll);
    shutdown(ends[1], SHUT_WR);
    events("the other end sends nothing more", epoll);
    close(ends[1]);
    events("it is closed", epoll);
    events("again", epoll);
    close(epoll);
    close(ends[0]);
}

// The pair is made by a process that is gone when its child asks who made it.
static void gone_maker(int type) {
    int gone[2], done[2];
    pipe(gone);
    pipe(done);
    pid_t maker = fork();
    if (maker == 0) {
        pid_t own = getpid();
        new_pair(type);
        if (fork() == 0) {
            char byte;
            read(gone[0], &byte, 1);
            check("  the maker is gone", kill(own, 0) == -1 && errno == ESRCH);
            struct ucred seen_maker = {0};
            socklen_t length = sizeof seen_maker;
            getsockopt(ends[1], SOL_SOCKET, SO_PEERCRED, &seen_maker, &length);
            check("  the number that it had", seen_maker.pid == own);
            check("  and the user", seen_maker.uid == geteuid() && seen_maker.gid == getegid());
        }
        _exit(0);
    }
    close(done[1]);
    waitpid(maker, NULL, 0);
    write(gone[1], "a", 1);
    // Until the last process that has the other end is gone, too.
    char byte;
    read(done[0], &byte, 1);
    close(done[0]);
    close(gone[0]);
    close(gone[1]);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    signal(SIGPIPE, count);
    alarm(30);
    for (unsigned i = 0; i < sizeof data; i++) {
        data[i] = (char)(i * 31 + i / 251);
    }
    for (unsigned i = 0; i < sizeof kinds / sizeof *kinds; i++) {
        int type = kinds[i].type;
        printf("%s\n", kinds[i].name);
        waiting_for_data(type);
        waiting_for_room(type);
        signals(type);
        wait_for_all(type);
        much(type);
        many_at_once(type);
        with_epoll(type);
        gone_maker(type);
    }
    return 0;
}
