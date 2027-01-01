// SPDX-License-Identifier: MIT OR Apache-2.0
//
// A descriptor of a process gives no rights: pidfd_send_signal(2) checks each time who asks, as
// kill(2) does. Who has opened it, and as whom, does not matter; nor does it that the descriptor
// was given to a child.
//
// Must start as root (the "_root" in the name): on the host, `cargo xtask` compares with
// pidfd_root.expected, which CI checks against the host Linux run under sudo. The IDs used
// (4001, 4002) belong to nobody.

#define _GNU_SOURCE
#include <signal.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

static int open_process(pid_t pid) {
    return syscall(SYS_pidfd_open, pid, 0);
}

static int send(int fd, int signal) {
    return syscall(SYS_pidfd_send_signal, fd, signal, NULL, 0);
}

// A child of user `user` that waits to be killed.
static pid_t child_of(uid_t user) {
    int ready[2];
    pipe(ready);
    pid_t child = fork();
    if (child == 0) {
        if (setresuid(user, user, user) != 0) {
            _exit(1);
        }
        write(ready[1], "x", 1);
        for (;;) {
            pause();
        }
    }
    char byte;
    close(ready[1]);
    read(ready[0], &byte, 1);
    close(ready[0]);
    return child;
}

int main(void) {
    alarm(20);
    pid_t first = child_of(4001), second = child_of(4002), root = child_of(0);
    int to_first = open_process(first), to_second = open_process(second);
    int to_root = open_process(root);
    report("root may signal user 4001", send(to_first, 0));
    report("and user 4002", send(to_second, 0));

    // The same descriptors, opened as root.
    fflush(stdout);
    pid_t asker = fork();
    if (asker == 0) {
        setresuid(4001, 4001, 4001);
        report("user 4001 may signal its own", send(to_first, 0));
        report("but not 4002", send(to_second, SIGKILL));
        report("nor root", send(to_root, SIGKILL));
        report("only SIGCONT, as all are in one session", send(to_second, SIGCONT));
        int own = open_process(second);
        check("it may open one of 4002", own >= 0);
        report("which is no use", send(own, SIGKILL));
        _exit(0);
    }
    waitpid(asker, NULL, 0);

    // The process that opened them gives up its rights, for a while.
    setresuid(-1, 4002, -1);
    report("as 4002, with root as the real user", send(to_first, 0));
    setresuid(4002, 4002, 0);
    report("as 4002", send(to_first, 0));
    report("its own", send(to_second, 0));
    setresuid(-1, 0, -1);
    report("as root again", send(to_first, SIGKILL));
    siginfo_t info;
    report("it was killed", waitid(P_PIDFD, to_first, &info, WEXITED) == 0 ? info.si_status : -1);
    check("the user of the child", info.si_uid == 4001);
    send(to_second, SIGKILL);
    send(to_root, SIGKILL);
    while (waitpid(-1, NULL, 0) > 0) {
    }
    return 0;
}
