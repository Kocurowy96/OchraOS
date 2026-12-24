// SPDX-License-Identifier: MIT OR Apache-2.0
//
// chroot(2): another directory becomes `/` for a process and its children. As root only.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

static void show_directory(const char *what) {
    char path[256];
    printf("%s: %s\n", what, getcwd(path, sizeof path) ? path : "none");
    fflush(stdout);
}

static ino_t inode(const char *path) {
    struct stat s;
    return stat(path, &s) == 0 ? s.st_ino : 0;
}

int main(void) {
    // On the host the test starts wherever xtask runs.
    chdir("/");
    mkdir("/tmp/jail", 0755);
    mkdir("/tmp/jail/inside", 0755);
    close(open("/tmp/jail/file", O_WRONLY | O_CREAT, 0644));
    symlink("/file", "/tmp/jail/inside/link");
    ino_t top = inode("/"), jail = inode("/tmp/jail");

    report("chroot to a file", chroot("/tmp/jail/file"));
    report("chroot to nothing", chroot("/tmp/missing"));
    pid_t child = fork();
    if (child == 0) {
        setuid(1000);
        report("chroot by a user", chroot("/tmp/jail"));
        report("a user and a file", chroot("/tmp/jail/file"));
        _exit(0);
    }
    waitpid(child, NULL, 0);

    child = fork();
    if (child == 0) {
        report("chroot", chroot("/tmp/jail"));
        check("/ is the new one", inode("/") == jail);
        // The current directory stays, and is outside now. (The C library hides what the
        // kernel says about it: "(unreachable)/".)
        show_directory("outside");
        check("still the old directory", inode(".") == top);
        report("the way out is open", access("tmp/jail/file", F_OK));
        report("chdir", chdir("/inside"));
        show_directory("inside");
        check("a link starts at the new root", inode("link") == inode("/file"));
        check("/.. is /", inode("/..") == jail && inode("../../..") == jail);
        report("/tmp is not there", access("/tmp", F_OK));

        pid_t inner = fork();
        if (inner == 0) {
            check("a child has the same root", inode("/") == jail);
            report("and one deeper", chroot("."));
            show_directory("deeper");
            _exit(0);
        }
        waitpid(inner, NULL, 0);
        check("which is its own", inode("/") == jail);
        _exit(0);
    }
    waitpid(child, NULL, 0);
    check("ours is the old one", inode("/") == top);

    unlink("/tmp/jail/inside/link");
    rmdir("/tmp/jail/inside");
    unlink("/tmp/jail/file");
    report("rmdir", rmdir("/tmp/jail"));
    return 0;
}
