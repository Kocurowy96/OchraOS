// SPDX-License-Identifier: MIT OR Apache-2.0
//
// statx(2), statfs(2) and what stat(2) says about sparse files: which fields come, how many
// blocks a file with holes takes, and the errors.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <unistd.h>

#include "common.h"

static char *directory;

static int same_as_stat(const struct statx *x, const struct stat *s) {
    return x->stx_ino == s->st_ino && x->stx_mode == s->st_mode && x->stx_nlink == s->st_nlink &&
           x->stx_uid == s->st_uid && x->stx_gid == s->st_gid &&
           x->stx_size == (uint64_t)s->st_size && x->stx_blocks == (uint64_t)s->st_blocks &&
           x->stx_blksize == (uint32_t)s->st_blksize &&
           x->stx_mtime.tv_sec == s->st_mtim.tv_sec &&
           x->stx_mtime.tv_nsec == (uint32_t)s->st_mtim.tv_nsec &&
           x->stx_ctime.tv_sec == s->st_ctim.tv_sec &&
           ((x->stx_dev_major << 8) | x->stx_dev_minor) == s->st_dev;
}

static long raw_statx(int dirfd, const char *path, int flags, unsigned mask, void *buffer) {
    return syscall(SYS_statx, dirfd, path, flags, mask, buffer);
}

static void fields(int fd) {
    struct statx x;
    struct stat s;
    memset(&x, 0xff, sizeof x);
    report("statx a file", statx(AT_FDCWD, "file", 0, STATX_BASIC_STATS, &x));
    stat("file", &s);
    check("as stat says", same_as_stat(&x, &s));
    check("the basic fields are there", (x.stx_mask & STATX_BASIC_STATS) == STATX_BASIC_STATS);
    check("no birth time unless asked for", (x.stx_mask & STATX_BTIME) == 0);
    check("the size", x.stx_size == 5);
    check("a field that did not come is zero", x.stx_btime.tv_sec == 0);
    check("so is the end", ((const char *)&x)[sizeof x - 1] == 0);

    statx(AT_FDCWD, "file", 0, STATX_BASIC_STATS | STATX_BTIME, &x);
    check("birth time", (x.stx_mask & STATX_BTIME) != 0);
    check("not after the last change",
          x.stx_btime.tv_sec < x.stx_ctime.tv_sec ||
              (x.stx_btime.tv_sec == x.stx_ctime.tv_sec &&
               x.stx_btime.tv_nsec <= x.stx_ctime.tv_nsec));
    // The mask says what is wanted; what costs nothing comes anyway.
    statx(AT_FDCWD, "file", 0, 0, &x);
    check("the size without asking", (x.stx_mask & STATX_SIZE) && x.stx_size == 5);

    report("by descriptor", statx(fd, "", AT_EMPTY_PATH, STATX_BASIC_STATS, &x));
    check("the same file", same_as_stat(&x, &s));
    report("a link itself", statx(AT_FDCWD, "link", AT_SYMLINK_NOFOLLOW, STATX_BASIC_STATS, &x));
    check("is a link", S_ISLNK(x.stx_mode));
    report("through the link", statx(AT_FDCWD, "link", 0, STATX_BASIC_STATS, &x));
    check("is a file", S_ISREG(x.stx_mode));
    report("a device", statx(AT_FDCWD, "/dev/null", 0, STATX_BASIC_STATS, &x));
    report("major", x.stx_rdev_major);
    report("minor", x.stx_rdev_minor);

    const uint64_t mount_root = 0x2000;
    statx(AT_FDCWD, "/proc", 0, STATX_BASIC_STATS, &x);
    check("/proc is the root of a mount",
          (x.stx_attributes_mask & mount_root) && (x.stx_attributes & mount_root));
    statx(AT_FDCWD, "/proc/self", 0, STATX_BASIC_STATS, &x);
    check("/proc/self is not",
          (x.stx_attributes_mask & mount_root) && !(x.stx_attributes & mount_root));
}

static void errors(int fd) {
    struct statx x;
    report("an unknown flag", raw_statx(AT_FDCWD, "file", 0x10000, 0, &x));
    report("both ways to be fresh", raw_statx(AT_FDCWD, "file", 0x6000, 0, &x));
    report("the reserved bit", raw_statx(AT_FDCWD, "file", 0, 0x80000000, &x));
    report("no such file", raw_statx(AT_FDCWD, "missing", 0, 0, &x));
    report("an empty path", raw_statx(fd, "", 0, 0, &x));
    report("a bad descriptor", raw_statx(-1, "", AT_EMPTY_PATH, 0, &x));
    report("a file as a directory", raw_statx(fd, "file", 0, 0, &x));
    report("a bad buffer", raw_statx(AT_FDCWD, "file", 0, 0, (void *)8));
    // Nothing is mounted on demand here, but programs pass the flag.
    struct stat s;
    report("fstatat with AT_NO_AUTOMOUNT", fstatat(AT_FDCWD, "file", &s, AT_NO_AUTOMOUNT));
}

// How many 512-byte units the file takes now.
static long blocks(int fd) {
    struct stat s;
    fstat(fd, &s);
    return s.st_blocks;
}

static void holes(void) {
    int fd = open("sparse", O_RDWR | O_CREAT | O_TRUNC, 0600);
    report("an empty file", blocks(fd));
    ftruncate(fd, 1 << 20);
    report("only a hole", blocks(fd));
    pwrite(fd, "x", 1, 40960);
    report("with one page", blocks(fd));
    pwrite(fd, "x", 1, 40961);
    report("still one", blocks(fd));
    pwrite(fd, "x", 1, 81920);
    report("with two", blocks(fd));

    report("data from 0", lseek(fd, 0, SEEK_DATA));
    report("data from inside it", lseek(fd, 40970, SEEK_DATA));
    report("the position moved", lseek(fd, 0, SEEK_CUR));
    report("a hole from 0", lseek(fd, 0, SEEK_HOLE));
    report("a hole from the data", lseek(fd, 40960, SEEK_HOLE));
    report("more data", lseek(fd, 45056, SEEK_DATA));
    report("no more data", lseek(fd, 90112, SEEK_DATA));
    report("a hole at the end", lseek(fd, 90112, SEEK_HOLE));
    report("past the end", lseek(fd, 1 << 20, SEEK_DATA));
    report("past the end for a hole", lseek(fd, 1 << 20, SEEK_HOLE));
    report("before the start", lseek(fd, -1, SEEK_DATA));

    ftruncate(fd, 50000);
    report("cut after the first", blocks(fd));
    report("the end counts as a hole", lseek(fd, 45056, SEEK_HOLE));
    ftruncate(fd, 0);
    report("empty again", blocks(fd));
    close(fd);
}

static void filesystems(int fd) {
    struct statfs f, g;
    report("statfs /proc", statfs("/proc", &f));
    check("procfs", f.f_type == 0x9fa0);
    report("its block size", f.f_bsize);
    report("its blocks", f.f_blocks);
    report("longest name", f.f_namelen);
    report("statfs here", statfs(".", &f));
    report("fstatfs", fstatfs(fd, &g));
    check("the same filesystem", f.f_type == g.f_type && f.f_blocks == g.f_blocks &&
                                     f.f_bsize == g.f_bsize);
    check("it has room", f.f_blocks > 0 && f.f_bfree > 0 && f.f_bfree <= f.f_blocks &&
                             f.f_bavail <= f.f_bfree);
    check("names", f.f_namelen == 255);
    int ends[2];
    pipe(ends);
    report("fstatfs of a pipe", fstatfs(ends[0], &g));
    check("pipefs", g.f_type == 0x50495045);
    close(ends[0]);
    close(ends[1]);
    report("no such place", statfs("missing", &f));
    report("a bad descriptor", fstatfs(-1, &f));
    report("a bad buffer", syscall(SYS_statfs, "/proc", (void *)8));
}

int main(void) {
    char name[] = "/tmp/stat-XXXXXX";
    directory = mkdtemp(name);
    chdir(directory);
    int fd = open("file", O_RDWR | O_CREAT, 0640);
    write(fd, "hello", 5);
    symlink("file", "link");
    fields(fd);
    errors(fd);
    holes();
    filesystems(fd);
    unlink("file");
    unlink("link");
    unlink("sparse");
    chdir("/");
    report("rmdir", rmdir(directory));
    return 0;
}
