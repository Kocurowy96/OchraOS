// SPDX-License-Identifier: MIT OR Apache-2.0
//
// The less common ways to read and write: several buffers at an offset (preadv2, pwritev2 and
// their flags), file to file (sendfile, copy_file_range), advice (fadvise64), and closing many
// descriptors at once (close_range).

#define _GNU_SOURCE
#include <fcntl.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>

#include "common.h"

#define HIPRI 1
#define SYNC 4
#define APPEND 0x10
#define NOAPPEND 0x20

static long preadv2_(int fd, const struct iovec *v, int n, long offset, int flags) {
    return syscall(SYS_preadv2, fd, v, n, offset, 0L, flags);
}

static long pwritev2_(int fd, const struct iovec *v, int n, long offset, int flags) {
    return syscall(SYS_pwritev2, fd, v, n, offset, 0L, flags);
}

// Prints the whole file, and where its position is.
static void show(const char *what, int fd) {
    char text[128] = "";
    ssize_t count = pread(fd, text, sizeof text - 1, 0);
    for (int i = 0; i < count; i++) {
        text[i] = text[i] ? text[i] : '.';
    }
    printf("%s: \"%s\" at %ld\n", what, text, (long)lseek(fd, 0, SEEK_CUR));
    fflush(stdout);
}

static void vectors(void) {
    int fd = open("file", O_RDWR | O_CREAT | O_TRUNC, 0600);
    struct iovec out[3] = {{"one ", 4}, {NULL, 0}, {"two", 3}};
    report("pwritev", pwritev(fd, out, 3, 2));
    show("the position stays", fd);
    report("pwritev2 at -1", pwritev2_(fd, out, 3, -1, 0));
    show("the position moves", fd);
    report("with RWF_APPEND", pwritev2_(fd, out, 1, 0, APPEND));
    show("at the end", fd);
    report("at -1 with RWF_APPEND", pwritev2_(fd, out + 2, 1, -1, APPEND));
    show("at the end again", fd);
    report("with RWF_SYNC", pwritev2_(fd, out, 1, 0, SYNC));
    report("RWF_APPEND and RWF_NOAPPEND", pwritev2_(fd, out, 1, 0, APPEND | NOAPPEND));
    report("an unknown flag", pwritev2_(fd, out, 1, 0, 0x40000000));
    report("at -2", pwritev2_(fd, out, 1, -2, 0));
    report("pwritev at -1", pwritev(fd, out, 1, -1));

    char first[3] = "", second[8] = "";
    struct iovec in[2] = {{first, 2}, {second, 7}};
    report("preadv", preadv(fd, in, 2, 1));
    printf("got \"%s\" and \"%s\"\n", first, second);
    lseek(fd, 4, SEEK_SET);
    memset(second, 0, sizeof second);
    report("preadv2 at -1", preadv2_(fd, in, 2, -1, HIPRI));
    printf("got \"%s\" and \"%s\"\n", first, second);
    show("the position moved", fd);
    report("an unknown flag", preadv2_(fd, in, 2, 0, 0x40000000));
    report("past the end", preadv(fd, in, 2, 1000));

    int append = open("file", O_WRONLY | O_APPEND);
    report("pwritev with O_APPEND", pwritev(append, out, 1, 0));
    report("RWF_NOAPPEND", pwritev2_(append, out + 2, 1, 0, NOAPPEND));
    show("only the last at the start", fd);
    fcntl(append, F_SETFL, 0);
    pwrite(append, "X", 1, 0);
    show("O_APPEND taken away", fd);
    fcntl(append, F_SETFL, O_APPEND);
    pwrite(append, "Y", 1, 0);
    show("and given back", fd);
    close(append);

    int left = 0;
    lseek(fd, 3, SEEK_SET);
    report("FIONREAD of a file", ioctl(fd, FIONREAD, &left));
    report("to its end", left);

    int ends[2];
    pipe(ends);
    report("preadv from a pipe", preadv(ends[0], in, 1, 0));
    report("pwritev2 to a pipe at -1", pwritev2_(ends[1], out, 1, -1, 0));
    report("pwritev to a pipe", pwritev(ends[1], out, 1, 0));
    close(ends[0]);
    close(ends[1]);
    close(fd);

    // More than the kernel copies at once.
    static char big[3][100000], back[300000];
    struct iovec large[3];
    for (int i = 0; i < 3; i++) {
        memset(big[i], 'a' + i, sizeof big[i]);
        large[i] = (struct iovec){big[i], sizeof big[i]};
    }
    fd = open("big", O_RDWR | O_CREAT | O_TRUNC, 0600);
    report("writev of 300000", writev(fd, large, 3));
    report("read back", pread(fd, back, sizeof back, 0));
    check("the same", memcmp(back, big, sizeof big) == 0);
    lseek(fd, 0, SEEK_SET);
    memset(big, 0, sizeof big);
    report("readv of 300000", readv(fd, large, 3));
    check("the same", memcmp(back, big, sizeof big) == 0);
    close(fd);
}

static void between_files(void) {
    int in = open("big", O_RDONLY), out = open("copy", O_RDWR | O_CREAT | O_TRUNC, 0600);
    off_t offset = 99999;
    report("sendfile", sendfile(out, in, &offset, 100002));
    report("the offset", offset);
    report("the position of the source", lseek(in, 0, SEEK_CUR));
    report("of the target", lseek(out, 0, SEEK_CUR));
    char edge[4] = "";
    pread(out, edge, 3, 0);
    printf("it starts with \"%s\"\n", edge);
    lseek(in, 299990, SEEK_SET);
    report("to the end", sendfile(out, in, NULL, 1000));
    report("after the end", sendfile(out, in, NULL, 1000));
    report("the source moved", lseek(in, 0, SEEK_CUR));
    offset = -1;
    report("a negative offset", sendfile(out, in, &offset, 1));
    report("to a file only read", sendfile(in, out, NULL, 1));
    int ends[2];
    pipe(ends);
    offset = 0;
    report("to a pipe", sendfile(ends[1], in, &offset, 10));
    report("from a pipe", sendfile(out, ends[0], NULL, 1));
    int append = open("copy", O_WRONLY | O_APPEND);
    report("to one with O_APPEND", sendfile(append, in, &offset, 1));

    ftruncate(out, 0);
    lseek(out, 0, SEEK_SET);
    lseek(in, 0, SEEK_SET);
    report("copy_file_range", copy_file_range(in, NULL, out, NULL, 150000, 0));
    report("both positions", lseek(in, 0, SEEK_CUR) == lseek(out, 0, SEEK_CUR));
    off_t from = 199999, to = 5;
    report("at offsets", copy_file_range(in, &from, out, &to, 2, 0));
    report("from", from);
    report("to", to);
    pread(out, edge, 3, 4);
    printf("there is \"%s\"\n", edge);
    from = 300000;
    report("at the end", copy_file_range(in, &from, out, NULL, 10, 0));
    from = 0;
    to = 5;
    report("onto itself", copy_file_range(out, &from, out, &to, 10, 0));
    to = 100;
    report("within one file", copy_file_range(out, &from, out, &to, 10, 0));
    report("flags", copy_file_range(in, &from, out, NULL, 1, 1));
    report("a pipe", copy_file_range(ends[0], NULL, out, NULL, 1, 0));
    report("with O_APPEND", copy_file_range(in, &from, append, NULL, 1, 0));
    report("the wrong way", copy_file_range(out, &from, in, NULL, 1, 0));
    int directory = open(".", O_RDONLY);
    report("a directory", copy_file_range(directory, NULL, out, NULL, 1, 0));
    // Not without reading and writing: cp does that then.
    int proc = open("/proc/version", O_RDONLY);
    from = 0;
    report("from another filesystem", copy_file_range(proc, &from, out, NULL, 1, 0));

    report("fadvise", syscall(SYS_fadvise64, in, 0L, 0L, 2));
    report("unknown advice", syscall(SYS_fadvise64, in, 0L, 0L, 6));
    report("a negative length", syscall(SYS_fadvise64, in, 0L, -1L, 0));
    report("of a pipe", syscall(SYS_fadvise64, ends[0], 0L, 0L, 2));
    report("of nothing", syscall(SYS_fadvise64, -1, 0L, 0L, 2));
    report("fallocate a file only read", syscall(SYS_fallocate, in, 0, 0L, 1L));
    report("a pipe", syscall(SYS_fallocate, ends[1], 0, 0L, 1L));
    report("nothing", syscall(SYS_fallocate, out, 0, 0L, 0L));
    report("before the start", syscall(SYS_fallocate, out, 0, -1L, 1L));
    report("fallocate", syscall(SYS_fallocate, out, 0, 140000L, 60000L));
    report("grew", lseek(out, 0, SEEK_END));
    pread(out, edge, 3, 149998);
    printf("the old end: \"%c\" %d\n", edge[1], edge[2]);
    report("a hole", ftruncate(out, 0) + ftruncate(out, 100000));
    report("filled", syscall(SYS_fallocate, out, 0, 40960L, 1L));
    struct stat s;
    fstat(out, &s);
    report("blocks", s.st_blocks);
}

static long close_range_(unsigned first, unsigned last, unsigned flags) {
    return syscall(436, first, last, flags);
}

static void many(void) {
    for (int fd = 50; fd < 60; fd++) {
        dup2(1, fd);
    }
    report("close_range", close_range_(52, 54, 0));
    report("before it", fcntl(51, F_GETFD));
    report("the first", fcntl(52, F_GETFD));
    report("the last", fcntl(54, F_GETFD));
    report("after it", fcntl(55, F_GETFD));
    report("CLOSE_RANGE_CLOEXEC", close_range_(56, 57, 4));
    report("not marked", fcntl(55, F_GETFD));
    report("marked", fcntl(56, F_GETFD));
    report("the wrong way round", close_range_(57, 56, 0));
    report("unknown flags", close_range_(50, 51, 8));
    report("to the end", close_range_(50, ~0u, 0));
    report("all gone", fcntl(59, F_GETFD));
}

int main(void) {
    char name[] = "/tmp/copying-XXXXXX";
    char *directory = mkdtemp(name);
    chdir(directory);
    vectors();
    between_files();
    many();
    unlink("file");
    unlink("big");
    unlink("copy");
    chdir("/");
    report("rmdir", rmdir(directory));
    return 0;
}
