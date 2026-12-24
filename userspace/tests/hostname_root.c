// SPDX-License-Identifier: MIT OR Apache-2.0
//
// sethostname(2) and setdomainname(2), and the same through /proc/sys/kernel. As root, in a
// UTS namespace of its own on the host, so that the machine keeps its name.

#define _GNU_SOURCE
#include <fcntl.h>
#include <sched.h>
#include <string.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

static void show(const char *what) {
    struct utsname names;
    char text[80] = "";
    uname(&names);
    int fd = open("/proc/sys/kernel/hostname", O_RDONLY);
    ssize_t count = read(fd, text, sizeof text - 1);
    close(fd);
    printf("%s: \"%s\", \"%s\", %zd bytes, %s\n", what, names.nodename, names.domainname, count,
           strncmp(text, names.nodename, strlen(names.nodename)) == 0 ? "the same" : "different");
    fflush(stdout);
}

int main(void) {
    // OchraOS has no namespaces, and no name to keep.
    unshare(CLONE_NEWUTS);
    report("sethostname", sethostname("first", 5));
    report("setdomainname", setdomainname("example.org", 11));
    show("both");
    report("shorter", sethostname("ab", 2));
    show("no rest of the old one");
    char longest[65];
    memset(longest, 'x', sizeof longest);
    report("64 bytes", sethostname(longest, 64));
    show("the longest");
    report("65 bytes", sethostname(longest, 65));
    report("less than none", sethostname(longest, -1));
    report("a bad address", sethostname((void *)8, 5));
    int fd = open("/proc/sys/kernel/hostname", O_WRONLY);
    report("written", write(fd, "second\n", 7));
    close(fd);
    show("one line of it");
    pid_t child = fork();
    if (child == 0) {
        setuid(1000);
        report("by a user", sethostname("third", 5));
        report("open", open("/proc/sys/kernel/hostname", O_WRONLY));
        _exit(0);
    }
    waitpid(child, NULL, 0);
    show("still");
    return 0;
}
