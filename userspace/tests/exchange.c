// SPDX-License-Identifier: MIT OR Apache-2.0
//
// renameat2(2) with RENAME_EXCHANGE: two names swap what they stand for.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#include "common.h"

static long exchange(const char *old, const char *new) {
    return syscall(SYS_renameat2, AT_FDCWD, old, AT_FDCWD, new, 2);
}

static void make(const char *name, const char *text) {
    int fd = open(name, O_WRONLY | O_CREAT, 0600);
    write(fd, text, strlen(text));
    close(fd);
}

static void show(const char *name) {
    char text[32] = "";
    int fd = open(name, O_RDONLY);
    ssize_t count = read(fd, text, sizeof text - 1);
    printf("%s: %zd \"%s\"\n", name, count, text);
    fflush(stdout);
    close(fd);
}

static long links(const char *name) {
    struct stat s;
    return stat(name, &s) == 0 ? (long)s.st_nlink : -1;
}

int main(void) {
    char name[] = "/tmp/exchange-XXXXXX";
    char *directory = mkdtemp(name);
    chdir(directory);
    make("a", "first");
    make("b", "second");
    mkdir("one", 0700);
    mkdir("two", 0700);
    make("two/inner", "inner");

    report("two files", exchange("a", "b"));
    show("a");
    show("b");
    report("a file and a directory", exchange("a", "one"));
    show("one");
    check("a is a directory", access("a/.", F_OK) == 0);
    report("across directories", exchange("a", "two/inner"));
    show("a");
    check("the directory went there", access("two/inner/.", F_OK) == 0);
    report("links of the directory that got it", links("two"));
    char path[256] = "", wanted[256];
    chdir("two/inner");
    getcwd(path, sizeof path);
    chdir("../..");
    snprintf(wanted, sizeof wanted, "%s/two/inner", directory);
    check("its parent is the other one", strcmp(path, wanted) == 0);

    report("with itself", exchange("a", "a"));
    report("a directory and its own content", exchange("two", "two/inner"));
    report("the content first", exchange("two/inner", "two"));
    report("the new name is missing", exchange("a", "missing"));
    report("the old name is missing", exchange("missing", "a"));
    report("with RENAME_NOREPLACE", syscall(SYS_renameat2, AT_FDCWD, "a", AT_FDCWD, "b", 3));
    report("an unknown flag", syscall(SYS_renameat2, AT_FDCWD, "a", AT_FDCWD, "b", 8));

    unlink("a");
    unlink("b");
    unlink("one");
    rmdir("two/inner");
    rmdir("two");
    chdir("/");
    report("rmdir", rmdir(directory));
    return 0;
}
