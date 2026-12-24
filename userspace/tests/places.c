// SPDX-License-Identifier: MIT OR Apache-2.0
//
// O_PATH (open(2)): a descriptor that says where a file is, without the file being open. And
// the links in /proc/self/fd, which lead to the file itself, whatever its name is now.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "common.h"

#ifndef O_PATH
#define O_PATH 010000000
#endif

static char *link_to(int fd) {
    static char name[64];
    snprintf(name, sizeof name, "/proc/self/fd/%d", fd);
    return name;
}

// Reads what `fd` has from the start on and prints it.
static void show(const char *what, int fd) {
    char text[64] = "";
    ssize_t count = pread(fd, text, sizeof text - 1, 0);
    printf("%s: %zd \"%s\"\n", what, count, text);
    fflush(stdout);
}

static void path_only(void) {
    char byte;
    struct stat s;
    int file = open("file", O_PATH);
    check("O_PATH", file >= 0);
    report("read", read(file, &byte, 1));
    report("write", write(file, "x", 1));
    report("lseek", lseek(file, 0, SEEK_SET));
    report("fchmod", fchmod(file, 0600));
    report("fchown", fchown(file, -1, -1));
    report("ftruncate", ftruncate(file, 0));
    report("fsync", fsync(file));
    report("F_SETFL", fcntl(file, F_SETFL, O_NONBLOCK));
    report("fstat", fstat(file, &s));
    check("a file of 7 bytes", S_ISREG(s.st_mode) && s.st_size == 7);
    check("F_GETFL says so", (fcntl(file, F_GETFL) & O_PATH) != 0);
    int copy = dup(file);
    check("a duplicate too", (fcntl(copy, F_GETFL) & O_PATH) != 0);
    close(copy);
    // It can be opened after all.
    int opened = open(link_to(file), O_RDONLY);
    show("opened through its link", opened);
    close(opened);
    report("chmod through its link", chmod(link_to(file), 0400));
    stat("file", &s);
    check("changed", (s.st_mode & 0777) == 0400);
    report("openat from a file", openat(file, "x", O_RDONLY));
    report("O_DIRECTORY", open("file", O_PATH | O_DIRECTORY));
    close(file);
    // Naming a file takes no permission to read it (root may read it anyway).
    chmod("file", 0);
    file = open("file", O_PATH);
    check("a file without permissions", file >= 0);
    chmod("file", 0600);
    close(file);
    // Other flags are ignored: nothing is created or cut.
    report("O_CREAT", open("missing", O_PATH | O_CREAT, 0600));
    close(open("file", O_PATH | O_TRUNC | O_RDWR));
    stat("file", &s);
    report("not cut", s.st_size);
}

static void directories_and_links(void) {
    char text[64] = "";
    struct stat s;
    int directory = open("sub", O_PATH | O_DIRECTORY);
    int inside = openat(directory, "inner", O_RDONLY);
    show("openat from a place", inside);
    close(inside);
    report("fchdir", fchdir(directory));
    report("stat in there", stat("inner", &s));
    chdir("..");
    report("getdents", syscall(217 /* getdents64 */, directory, text, sizeof text));
    close(directory);

    report("O_NOFOLLOW on a link", open("link", O_RDONLY | O_NOFOLLOW));
    int link = open("link", O_PATH | O_NOFOLLOW);
    fstat(link, &s);
    check("a link itself", S_ISLNK(s.st_mode));
    report("readlinkat with no name", readlinkat(link, "", text, sizeof text));
    check("its target", strcmp(text, "file") == 0);
    report("fstatat with no name", fstatat(link, "", &s, AT_EMPTY_PATH));
    check("still the link", S_ISLNK(s.st_mode));
    close(link);
    int file = open("file", O_PATH);
    report("readlinkat of a file", readlinkat(file, "", text, sizeof text));
    report("readlink with no name", readlink("", text, sizeof text));
    close(file);
}

static void links_to_files(void) {
    char text[256] = "", wanted[256] = "";
    int file = open("gone", O_RDWR | O_CREAT, 0600);
    write(file, "still here", 10);
    unlink("gone");
    ssize_t length = readlink(link_to(file), text, sizeof text - 1);
    getcwd(wanted, sizeof wanted);
    strcat(wanted, "/gone (deleted)");
    check("the link of a removed file", length > 0 && strcmp(text, wanted) == 0);
    int again = open(link_to(file), O_RDONLY);
    show("opened again", again);
    close(again);
    again = open(link_to(file), O_WRONLY | O_TRUNC);
    struct stat s;
    fstat(file, &s);
    report("cut through the link", s.st_size);
    close(again);
    // A new file of the same name is another one.
    close(open("gone", O_WRONLY | O_CREAT, 0600));
    struct stat other;
    stat(link_to(file), &s);
    stat("gone", &other);
    check("not the new file", s.st_ino != other.st_ino);
    lstat(link_to(file), &s);
    check("the link is a link", S_ISLNK(s.st_mode));
    report("its permissions", s.st_mode & 0777);
    unlink("gone");
    close(file);
    report("closed", open(link_to(file), O_RDONLY));

    int ends[2];
    pipe(ends);
    length = readlink(link_to(ends[0]), text, sizeof text - 1);
    text[length > 0 ? length : 0] = 0;
    check("a pipe's link", strncmp(text, "pipe:[", 6) == 0);
    int writer = open(link_to(ends[1]), O_WRONLY);
    report("written through a new end", write(writer, "pipe", 4));
    int reader = open(link_to(ends[1]), O_RDONLY | O_NONBLOCK);
    memset(text, 0, sizeof text);
    report("read through a new end", read(reader, text, sizeof text));
    check("the same pipe", strcmp(text, "pipe") == 0);
    close(ends[1]);
    report("a writer is left", read(reader, text, 1));
    close(writer);
    report("none is left", read(reader, text, 1));
    close(reader);
    close(ends[0]);

    check("the current directory", stat("/proc/self/cwd/file", &s) == 0);
    check("the root", stat("/proc/self/root/proc", &s) == 0 && S_ISDIR(s.st_mode));
    struct stat program;
    stat("/proc/self/exe", &program);
    check("the program", S_ISREG(program.st_mode) && (program.st_mode & 0111));
}

int main(void) {
    char name[] = "/tmp/places-XXXXXX";
    char *directory = mkdtemp(name);
    chdir(directory);
    int fd = open("file", O_WRONLY | O_CREAT, 0600);
    write(fd, "content", 7);
    close(fd);
    symlink("file", "link");
    mkdir("sub", 0700);
    fd = open("sub/inner", O_WRONLY | O_CREAT, 0600);
    write(fd, "inner", 5);
    close(fd);
    path_only();
    directories_and_links();
    links_to_files();
    unlink("file");
    unlink("link");
    unlink("sub/inner");
    rmdir("sub");
    chdir("/");
    report("rmdir", rmdir(directory));
    return 0;
}
