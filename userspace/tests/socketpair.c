// SPDX-License-Identifier: MIT OR Apache-2.0
//
// socketpair(2) of all three kinds, one step at a time: what is read of what was sent, messages
// that are empty, cut or too long, sendmsg(2) and recvmsg(2), what closing and shutdown(2) mean
// for the other end, poll(2), getsockopt(2), and everything that is refused. What takes several
// processes or threads is in socketpair_wait.c.

#define _GNU_SOURCE
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <unistd.h>

#include "common.h"

static const struct {
    int type;
    const char *name;
} kinds[] = {{SOCK_STREAM, "stream"}, {SOCK_DGRAM, "datagram"}, {SOCK_SEQPACKET, "seqpacket"}};

// `struct msghdr` as the kernel has it. The C library looks through messages by itself before it
// asks the kernel (and would read from the bad addresses here), so they go straight there.
struct message {
    void *msg_name;
    int msg_namelen;
    struct iovec *msg_iov;
    size_t msg_iovlen;
    void *msg_control;
    size_t msg_controllen;
    unsigned msg_flags;
};

static long send_message(int fd, const struct message *message) {
    return syscall(SYS_sendmsg, fd, message, 0);
}

static long receive_message(int fd, struct message *message, int flags) {
    return syscall(SYS_recvmsg, fd, message, flags);
}

static int ends[2];
static char data[300000], got[300000];
// As many bytes as may wait at one end.
static int capacity;
static volatile sig_atomic_t broken_pipes;

static void count_broken_pipe(int signal) {
    (void)signal;
    broken_pipes++;
}

// Like `report`, with the SIGPIPE that came, if any.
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
    close(ends[0]);
    close(ends[1]);
    if (socketpair(AF_UNIX, type | SOCK_NONBLOCK, 0, ends) != 0) {
        report("socketpair", -1);
        exit(1);
    }
}

static void look(const char *what, int fd) {
    struct pollfd poll_fd = {fd, 0x3fff, 0};
    poll(&poll_fd, 1, 0);
    printf("  %s: poll %#x\n", what, (unsigned)(unsigned short)poll_fd.revents);
}

static long take(int fd) {
    return recv(fd, got, sizeof got, 0);
}

static void sending_and_receiving(int type) {
    new_pair(type);
    look("new", ends[0]);
    result("nothing there", take(ends[0]));
    result("nothing there, and no room", recv(ends[0], got, 0, 0));
    result("a read of nothing", read(ends[0], got, 0));
    result("send nothing", send(ends[0], data, 0, 0));
    look("then", ends[1]);
    result("receive that", take(ends[1]));
    result("write nothing", write(ends[0], data, 0));
    result("receive that", take(ends[1]));

    send(ends[0], "hello", 5, 0);
    write(ends[0], "world!", 6);
    int waiting = -1;
    result("FIONREAD", ioctl(ends[1], FIONREAD, &waiting));
    printf("  waiting: %d\n", waiting);
    look("something there", ends[1]);
    result("look at 20", recv(ends[1], got, 20, MSG_PEEK));
    result("look at 3", recv(ends[1], got, 3, MSG_PEEK));
    result("receive 3", recv(ends[1], got, 3, 0));
    printf("  that is: %.3s\n", got);
    result("receive 3, MSG_TRUNC", recv(ends[1], got, 3, MSG_TRUNC));
    printf("  that is: %.3s\n", got);
    result("receive the rest", take(ends[1]));
    send(ends[0], "abc", 3, 0);
    result("no room at all", recv(ends[1], got, 0, 0));
    result("receive after that", take(ends[1]));

    // In both directions at once.
    send(ends[0], "to one", 6, 0);
    send(ends[1], "to zero", 7, 0);
    result("one end", take(ends[0]));
    result("the other", take(ends[1]));

    // Longer than what the kernel copies at once, and a longer buffer still.
    result("write 100000", write(ends[0], data, 100000));
    write(ends[0], "next", 4);
    memset(got, 0, sizeof got);
    result("read up to 150000", read(ends[1], got, 150000));
    check("  the same bytes", memcmp(got, data, 100000) == 0);
    result("read again", read(ends[1], got, 150000));
    result("write 200000", write(ends[0], data, 200000));
    struct iovec parts[3] = {{got, 70000}, {got + 70000, 1}, {got + 70001, 150000}};
    memset(got, 0, sizeof got);
    result("readv", readv(ends[1], parts, 3));
    check("  the same bytes", memcmp(got, data, 200000) == 0);
}

static void bad_addresses(int type) {
    new_pair(type);
    char *bad = (char *)8;
    send(ends[0], "hello", 5, 0);
    result("receive to a bad address", recv(ends[1], bad, 5, 0));
    result("receive after that", take(ends[1]));
    result("send from a bad address", send(ends[0], bad, 5, 0));
    result("receive after that", take(ends[1]));
    result("recvmsg", receive_message(ends[1], (struct message *)bad, 0));
    result("sendmsg", send_message(ends[1], (struct message *)bad));
}

static void messages(int type) {
    new_pair(type);
    char first[4] = "", second[4] = "";
    struct iovec parts[2] = {{first, 3}, {second, 2}};
    struct sockaddr_un name;
    union {
        struct cmsghdr header;
        char space[64];
    } control;
    struct message message = {.msg_name = &name,
                             .msg_namelen = sizeof name,
                             .msg_iov = parts,
                             .msg_iovlen = 2,
                             .msg_control = &control,
                             .msg_controllen = sizeof control,
                             .msg_flags = 0x77};
    send(ends[0], "1234567", 7, 0);
    result("recvmsg", receive_message(ends[1], &message, MSG_CMSG_CLOEXEC));
    printf("  that is: %s %s, flags %#x, name %d, control %zu\n", first, second,
           message.msg_flags, message.msg_namelen, message.msg_controllen);
    memcpy(first, "ab", 3);
    memcpy(second, "c", 2);
    parts[0].iov_len = 2;
    message.msg_name = NULL;
    message.msg_control = NULL;
    message.msg_controllen = 0;
    while (take(ends[1]) > 0) {
    }
    result("sendmsg", send_message(ends[0], &message));
    result("receive it", take(ends[1]));
    printf("  that is: %s\n", got);
    send(ends[0], "ok", 2, MSG_EOR);
    result("recvmsg, all of it", receive_message(ends[1], &message, 0));
    printf("  flags %#x\n", message.msg_flags);
    message.msg_iovlen = 0;
    result("sendmsg without buffers", send_message(ends[0], &message));
    result("receive that", take(ends[1]));
    message.msg_iovlen = 1025;
    result("sendmsg with too many", send_message(ends[0], &message));
    result("recvmsg with too many", receive_message(ends[1], &message, 0));
    message.msg_iovlen = 1;
    message.msg_namelen = -1;
    result("recvmsg, no name of -1 bytes", receive_message(ends[1], &message, 0));
    message.msg_name = &name;
    result("recvmsg, name of -1 bytes", receive_message(ends[1], &message, 0));
}

// Where messages go is known already, so an address is a mistake, or does not matter.
static void addresses(int type) {
    new_pair(type);
    struct sockaddr_un name = {.sun_family = AF_UNIX, .sun_path = "/no/such/place"};
    struct sockaddr *address = (struct sockaddr *)&name;
    result("sendto a path", sendto(ends[0], "a", 1, 0, address, sizeof name));
    strcpy(name.sun_path, "/dev/null");
    result("sendto what is no socket", sendto(ends[0], "a", 1, 0, address, sizeof name));
    memcpy(name.sun_path, "\0nobody", 8);
    result("sendto a name that nobody has", sendto(ends[0], "a", 1, 0, address, 9));
    result("sendto without a name", sendto(ends[0], "a", 1, 0, address, 2));
    name.sun_family = AF_INET;
    result("sendto another family", sendto(ends[0], "a", 1, 0, address, sizeof name));
    result("sendto, too long", sendto(ends[0], "a", 1, 0, address, 129));
    result("sendto, no bytes of it", sendto(ends[0], "a", 1, 0, address, 0));
    while (take(ends[1]) > 0) {
    }
    send(ends[0], "a", 1, 0);
    socklen_t length = sizeof name;
    result("recvfrom", recvfrom(ends[1], got, 9, 0, address, &length));
    printf("  name of the sender: %d\n", (int)length);
}

static void full(int type) {
    new_pair(type);
    int longest = capacity - 32;
    result("the longest message", send(ends[0], data, longest, 0) == longest);
    result("receive it", take(ends[1]) == longest);
    if (type != SOCK_STREAM) {
        result("one byte more", send(ends[0], data, longest + 1, 0));
    }
    // One that is long, and then what is left.
    int sent = 0;
    while (send(ends[0], data, 1000, 0) > 0) {
        sent++;
    }
    result("full", -1);
    check("  after some", sent > 50);
    look("then", ends[0]);
    result("the other direction", send(ends[1], "x", 1, 0));
    // There is room now, but nobody is told for so little.
    recv(ends[1], got, 1000, 0);
    look("a little room", ends[0]);
    long count = 1;
    while ((count = recv(ends[1], got, 1000, 0)) > 0) {
    }
    look("empty", ends[0]);
    if (type != SOCK_STREAM) {
        // Messages without a byte take room as well, or a program could send any number of them.
        int empty = 0;
        while (empty < 100000 && send(ends[0], data, 0, 0) == 0) {
            empty++;
        }
        check("  empty messages until it is full", empty > 50 && empty < 100000 && errno == EAGAIN);
    }
}

static void no_partner(int type) {
    printf(" the other end is closed\n");
    new_pair(type);
    send(ends[1], "left", 4, 0);
    close(ends[1]);
    look("closed", ends[0]);
    result("receive what is left", take(ends[0]));
    result("receive", take(ends[0]));
    result("send", send(ends[0], "a", 1, 0));
    result("send again", send(ends[0], "a", 1, 0));
    result("send nothing", send(ends[0], "a", 0, 0));
    result("write", write(ends[0], "a", 1));
    result("send, MSG_NOSIGNAL", send(ends[0], "a", 1, MSG_NOSIGNAL));
    look("then", ends[0]);
    struct sockaddr_un name;
    socklen_t length = sizeof name;
    result("getpeername", getpeername(ends[0], (struct sockaddr *)&name, &length));
    result("shutdown", shutdown(ends[0], SHUT_RDWR));
    look("then", ends[0]);

    printf(" the other end is closed and has not read everything\n");
    new_pair(type);
    send(ends[0], "unread", 6, 0);
    close(ends[1]);
    look("closed", ends[0]);
    result("receive", take(ends[0]));
    result("receive again", take(ends[0]));
    look("then", ends[0]);

    new_pair(type);
    send(ends[1], "left", 4, 0);
    send(ends[0], "unread", 6, 0);
    close(ends[1]);
    result("send", send(ends[0], "a", 1, 0));
    result("receive", take(ends[0]));
    result("receive again", take(ends[0]));
    result("send", send(ends[0], "a", 1, 0));

    // The same, but receiving at once: which comes first, the error or what is left?
    new_pair(type);
    send(ends[1], "left", 4, 0);
    send(ends[0], "unread", 6, 0);
    close(ends[1]);
    result("receive", take(ends[0]));
    result("receive again", take(ends[0]));
    result("and again", take(ends[0]));

    new_pair(type);
    send(ends[0], "unread", 6, 0);
    close(ends[1]);
    for (int time = 0; time < 2; time++) {
        int error = -1;
        length = sizeof error;
        getsockopt(ends[0], SOL_SOCKET, SO_ERROR, &error, &length);
        printf("  SO_ERROR: %d\n", error);
    }
}

static void shutting_down(int type) {
    static const char *const hows[] = {"SHUT_RD", "SHUT_WR", "SHUT_RDWR"};
    for (int how = SHUT_RD; how <= SHUT_RDWR; how++) {
        printf(" %s\n", hows[how]);
        new_pair(type);
        send(ends[0], "to one", 6, 0);
        send(ends[1], "to zero", 7, 0);
        result("shutdown", shutdown(ends[0], how));
        look("this end", ends[0]);
        look("the other", ends[1]);
        result("send", send(ends[0], "a", 1, 0));
        result("send nothing", send(ends[0], "a", 0, 0));
        result("the other sends", send(ends[1], "a", 1, 0));
        for (int time = 0; time < 3; time++) {
            result("receive", take(ends[0]));
        }
        for (int time = 0; time < 3; time++) {
            result("the other receives", take(ends[1]));
        }
        look("this end", ends[0]);
        look("the other", ends[1]);
    }
    new_pair(type);
    result("shutdown 3", shutdown(ends[0], 3));
    result("shutdown -1", shutdown(ends[0], -1));
}

// A socket is a file, too.
static void as_a_file(int type) {
    new_pair(type);
    struct stat status, other;
    fstat(ends[0], &status);
    fstat(ends[1], &other);
    printf("  mode %o, links %ld, size %ld, device %ld\n", status.st_mode, (long)status.st_nlink,
           (long)status.st_size, (long)status.st_rdev);
    check("  mine", status.st_uid == geteuid() && status.st_gid == getegid());
    check("  each has its own number",
          status.st_ino != other.st_ino && status.st_dev == other.st_dev);
    // An address in the kernel's memory would be a large one, and nobody's business.
    check("  which is no address", status.st_ino < 1UL << 32);
    char path[64], link[64] = "", expected[64];
    snprintf(path, sizeof path, "/proc/self/fd/%d", ends[0]);
    snprintf(expected, sizeof expected, "socket:[%lu]", (unsigned long)status.st_ino);
    readlink(path, link, sizeof link - 1);
    check("  its name in /proc", strcmp(link, expected) == 0);
    result("open that", open(path, O_RDWR));
    result("lseek", lseek(ends[0], 0, SEEK_SET));
    result("pread", pread(ends[0], got, 1, 0));
    result("pwrite", pwrite(ends[0], "a", 1, 0));
    result("fsync", fsync(ends[0]));
    result("ftruncate", ftruncate(ends[0], 0));
    result("TIOCGWINSZ", ioctl(ends[0], TIOCGWINSZ, got));
    printf("  F_GETFL %#x\n", (unsigned)fcntl(ends[0], F_GETFL));
    int file = open("/proc/self/exe", O_RDONLY);
    off_t start = 0;
    result("sendfile to it", sendfile(ends[0], file, &start, 5000));
    result("receive that", take(ends[1]));
    close(file);
}

static void number_option(const char *name, int option) {
    int value = -1;
    socklen_t length = sizeof value;
    long answer = getsockopt(ends[0], SOL_SOCKET, option, &value, &length);
    printf("  %s: %ld, %d in %d bytes\n", name, answer, value, (int)length);
}

static void options(int type) {
    new_pair(type);
    number_option("SO_TYPE", SO_TYPE);
    number_option("SO_DOMAIN", SO_DOMAIN);
    number_option("SO_PROTOCOL", SO_PROTOCOL);
    number_option("SO_ERROR", SO_ERROR);
    number_option("SO_ACCEPTCONN", SO_ACCEPTCONN);
    struct ucred maker = {0};
    socklen_t length = sizeof maker;
    result("SO_PEERCRED", getsockopt(ends[0], SOL_SOCKET, SO_PEERCRED, &maker, &length));
    check("  that is me",
          maker.pid == getpid() && maker.uid == geteuid() && maker.gid == getegid());
}

static void option_mistakes(void) {
    new_pair(SOCK_STREAM);
    int value = 0;
    socklen_t length = -1;
    result("room for -1 bytes", getsockopt(ends[0], SOL_SOCKET, SO_TYPE, &value, &length));
    length = 0;
    result("for none", getsockopt(ends[0], SOL_SOCKET, SO_TYPE, &value, &length));
    length = 2;
    value = -1;
    result("for two", getsockopt(ends[0], SOL_SOCKET, SO_TYPE, &value, &length));
    printf("  %#x in %d\n", (unsigned)value, (int)length);
    length = 100;
    result("for 100", getsockopt(ends[0], SOL_SOCKET, SO_TYPE, got, &length));
    printf("  in %d\n", (int)length);
    length = 5;
    result("SO_PEERCRED for 5", getsockopt(ends[0], SOL_SOCKET, SO_PEERCRED, got, &length));
    printf("  in %d\n", (int)length);
    result("no length", getsockopt(ends[0], SOL_SOCKET, SO_TYPE, &value, NULL));
    length = 4;
    result("no value", getsockopt(ends[0], SOL_SOCKET, SO_TYPE, NULL, &length));
    result("no such option", getsockopt(ends[0], SOL_SOCKET, 999, &value, &length));
    result("no such level", getsockopt(ends[0], 6, 1, &value, &length));
    result("set no such option", setsockopt(ends[0], SOL_SOCKET, 999, &value, 4));
    result("set at no such level", setsockopt(ends[0], 6, 1, &value, 4));
    result("set with two bytes", setsockopt(ends[0], SOL_SOCKET, SO_PASSCRED, &value, 2));
    result("set with -1", setsockopt(ends[0], SOL_SOCKET, SO_PASSCRED, &value, -1));

    struct sockaddr_un name;
    memset(&name, 1, sizeof name);
    length = sizeof name;
    result("getsockname", getsockname(ends[0], (struct sockaddr *)&name, &length));
    printf("  %d bytes, family %d\n", (int)length, name.sun_family);
    length = 1;
    result("with room for one byte", getsockname(ends[0], (struct sockaddr *)&name, &length));
    printf("  %d bytes\n", (int)length);
    length = -1;
    result("for -1", getsockname(ends[0], (struct sockaddr *)&name, &length));
}

static void not_a_socket(void) {
    int pipe_ends[2];
    pipe(pipe_ends);
    struct message message = {0};
    int value = 0;
    socklen_t length = sizeof value;
    for (int time = 0; time < 2; time++) {
        int fd = time == 0 ? pipe_ends[1] : 99;
        printf(" %s\n", time == 0 ? "a pipe" : "a closed descriptor");
        result("send", send(fd, "a", 1, 0));
        result("recv", recv(fd, got, 1, 0));
        result("sendmsg", send_message(fd, &message));
        result("recvmsg", receive_message(fd, &message, 0));
        result("shutdown", shutdown(fd, SHUT_RD));
        result("getsockopt", getsockopt(fd, SOL_SOCKET, SO_TYPE, &value, &length));
        result("setsockopt", setsockopt(fd, SOL_SOCKET, SO_PASSCRED, &value, length));
        result("getsockname", getsockname(fd, (struct sockaddr *)got, &length));
        result("getpeername", getpeername(fd, (struct sockaddr *)got, &length));
    }
    close(pipe_ends[0]);
    close(pipe_ends[1]);
}

static void making(void) {
    static const struct {
        const char *what;
        int family, type, protocol;
    } tries[] = {
        {"protocol AF_UNIX", AF_UNIX, SOCK_STREAM, AF_UNIX},
        {"another protocol", AF_UNIX, SOCK_STREAM, 2},
        {"SOCK_RAW", AF_UNIX, SOCK_RAW, 0},
        {"SOCK_RDM", AF_UNIX, SOCK_RDM, 0},
        {"type 0", AF_UNIX, 0, 0},
        {"type 11", AF_UNIX, 11, 0},
        {"an unknown flag", AF_UNIX, SOCK_STREAM | 0x100, 0},
        {"family 0", 0, SOCK_STREAM, 0},
        {"family 1000", 1000, SOCK_STREAM, 0},
        {"family -1", -1, SOCK_STREAM, 0},
        {"SOCK_CLOEXEC", AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0},
    };
    int pair[2];
    for (unsigned i = 0; i < sizeof tries / sizeof *tries; i++) {
        // Straight to the kernel: the C library has an opinion on flags of its own.
        long answer = syscall(SYS_socketpair, tries[i].family, tries[i].type, tries[i].protocol, pair);
        result(tries[i].what, answer);
        if (answer == 0) {
            int type = 0;
            socklen_t length = sizeof type;
            getsockopt(pair[0], SOL_SOCKET, SO_TYPE, &type, &length);
            printf("  type %d, close on exec %d %d, F_GETFL %#x\n", type, fcntl(pair[0], F_GETFD),
                   fcntl(pair[1], F_GETFD), (unsigned)fcntl(pair[0], F_GETFL));
            close(pair[0]);
            close(pair[1]);
        }
    }
    int before = dup(0);
    close(before);
    result("into a bad pointer", syscall(SYS_socketpair, AF_UNIX, SOCK_STREAM, 0, 8));
    int after = dup(0);
    close(after);
    check("  no descriptor is left", before == after);
}

// A message may carry more than bytes. Either that arrives, or sending fails and nothing does:
// a program that is told "sent" counts on it.
static long send_with(int type, const void *value, size_t size) {
    union {
        struct cmsghdr header;
        char space[64];
    } control;
    memset(&control, 0, sizeof control);
    char byte = '!';
    struct iovec part = {&byte, 1};
    struct message message = {.msg_iov = &part,
                             .msg_iovlen = 1,
                             .msg_control = &control,
                             .msg_controllen = CMSG_SPACE(size)};
    control.header.cmsg_len = CMSG_LEN(size);
    control.header.cmsg_level = SOL_SOCKET;
    control.header.cmsg_type = type;
    memcpy(CMSG_DATA(&control.header), value, size);
    return send_message(ends[0], &message);
}

static long receive_with(int type, void *value, size_t size) {
    union {
        struct cmsghdr header;
        char space[64];
    } control;
    memset(&control, 0, sizeof control);
    char byte;
    struct iovec part = {&byte, 1};
    struct message message = {.msg_iov = &part,
                             .msg_iovlen = 1,
                             .msg_control = &control,
                             .msg_controllen = sizeof control};
    long received = receive_message(ends[1], &message, 0);
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    if (received == 1 && (!header || header->cmsg_type != type || header->cmsg_len != CMSG_LEN(size))) {
        return 0;
    }
    memcpy(value, CMSG_DATA(&control.header), size);
    return received;
}

static void with_a_message(int kind) {
    new_pair(kind);
    int pipe_ends[2], copy = -1;
    pipe(pipe_ends);
    long sent = send_with(SCM_RIGHTS, &pipe_ends[1], sizeof(int));
    long received = receive_with(SCM_RIGHTS, &copy, sizeof copy);
    int arrived = sent == 1 && received == 1 && write(copy, "a", 1) == 1 && read(pipe_ends[0], got, 2) == 1;
    check("  a descriptor arrives, or nothing does", arrived || (sent == -1 && received == -1));
    close(pipe_ends[0]);
    close(pipe_ends[1]);
    if (copy >= 0) {
        close(copy);
    }

    new_pair(kind);
    struct ucred own = {getpid(), getuid(), getgid()}, seen = {0};
    int on = 1;
    int asked = setsockopt(ends[1], SOL_SOCKET, SO_PASSCRED, &on, sizeof on);
    sent = send_with(SCM_CREDENTIALS, &own, sizeof own);
    received = receive_with(SCM_CREDENTIALS, &seen, sizeof seen);
    arrived = asked == 0 && sent == 1 && received == 1 && memcmp(&own, &seen, sizeof own) == 0;
    check("  credentials arrive, or all of it is refused",
          arrived || (asked == -1 && sent == -1 && received == -1));
    // Asked for, and then not sent by the program: the kernel adds them.
    new_pair(kind);
    asked = setsockopt(ends[1], SOL_SOCKET, SO_PASSCRED, &on, sizeof on);
    send(ends[0], "a", 1, 0);
    received = receive_with(SCM_CREDENTIALS, &seen, sizeof seen);
    check("  so do those that were asked for",
          received == 1 ? asked == 0 && seen.pid == getpid() : received == 0 && asked == -1);

    new_pair(kind);
    int none = 0;
    result("something unknown", send_with(99, &none, sizeof none));
    result("no descriptor", send_with(SCM_RIGHTS, &none, 0));
    union {
        struct cmsghdr header;
        char space[64];
    } control;
    memset(&control, 0, sizeof control);
    struct iovec part = {"a", 1};
    struct message message = {.msg_iov = &part, .msg_iovlen = 1, .msg_control = &control};
    control.header.cmsg_level = SOL_SOCKET;
    control.header.cmsg_type = SCM_RIGHTS;
    control.header.cmsg_len = 5;
    message.msg_controllen = 32;
    result("shorter than its header", send_message(ends[0], &message));
    control.header.cmsg_len = 33;
    result("longer than all of it", send_message(ends[0], &message));
    control.header.cmsg_level = 77;
    control.header.cmsg_len = CMSG_LEN(4);
    result("for somebody else", send_message(ends[0], &message));
    message.msg_controllen = 10;
    result("no whole header", send_message(ends[0], &message));
    message.msg_controllen = 1UL << 32;
    result("4 GiB", send_message(ends[0], &message));
    message.msg_controllen = 32;
    message.msg_control = (void *)8;
    result("at a bad address", send_message(ends[0], &message));
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    signal(SIGPIPE, count_broken_pipe);
    for (unsigned i = 0; i < sizeof data; i++) {
        data[i] = (char)(i * 31 + i / 251);
    }
    ends[0] = ends[1] = -1;
    for (unsigned i = 0; i < sizeof kinds / sizeof *kinds; i++) {
        int type = kinds[i].type;
        printf("%s\n", kinds[i].name);
        new_pair(type);
        socklen_t length = sizeof capacity;
        getsockopt(ends[0], SOL_SOCKET, SO_SNDBUF, &capacity, &length);
        sending_and_receiving(type);
        bad_addresses(type);
        messages(type);
        addresses(type);
        full(type);
        no_partner(type);
        shutting_down(type);
        as_a_file(type);
        options(type);
        with_a_message(type);
    }
    printf("mistakes\n");
    option_mistakes();
    not_a_socket();
    making();
    return 0;
}
