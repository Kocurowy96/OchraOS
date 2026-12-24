// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Writes an ext2/3/4 filesystem through the usual system calls: `/checks/write DEVICE TYPE`
// mounts DEVICE (a whole disk with a filesystem of TYPE, made by xtask/src/written.rs,
// whose names and contents this repeats; they must change together), changes it in every
// way the kernel can, checks each result, unmounts it, mounts it again and checks that
// everything came back from the disk. Run by /init as root. It prints a line for each check
// that fails and ends with "write (DEVICE, TYPE): all N checks passed" (which `cargo xtask
// test` looks for) or how many failed. After the boot, xtask lets e2fsprogs check the tree
// it leaves (`check_final_tree` below, plus `after-remount`).
//
// Covered: mount(2) for writing (and EBUSY for a second mount read-only); creat, open with
// O_EXCL, O_TRUNC and O_APPEND; write and pwrite (also far past the end: holes); read
// back from the page cache and, after the remount, from the disk; ftruncate and truncate,
// shrinking and growing; mkdir, rmdir, unlink, rename (onto an existing file, a directory
// to another parent, EXDEV), link, symlink, mknod of a character device; chmod, chown,
// utimensat (with nanoseconds where the inodes keep them); a directory of 3000 files with
// half of them removed; names removed from and added to a directory with an index; a file
// written and read after its last name went; stores through a shared mapping (also behind the
// end of the file, and with nothing but umount2 to write them back); filling the filesystem
// (a short write, then ENOSPC, and SIGBUS for a store into a hole) and getting the space back;
// fsync, fdatasync, msync, syncfs, sync; and the errors
// EEXIST, ENOTEMPTY, ENOTDIR, EISDIR, ENOENT, ENAMETOOLONG, EFBIG, EXDEV and EBUSY.

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <time.h>
#include <unistd.h>

// xtask/src/written.rs.
#define INDEXED 400
#define EXISTING 10000
#define DATA_SIZE (3 << 20)
#define MANY 3000
#define MAPPED_SIZE 100000

#define DISK "/tmp/write"
#define AGAIN "/tmp/write-again"

static int checks, failures;
// What the checks are about, for the failure messages.
static const char *subject = "";
static const char *device, *type;
// The filesystem's inodes keep nanoseconds (the ext2 one has 128-byte inodes, which do not).
static int nanoseconds;

static void expect(const char *what, int ok) {
    checks++;
    if (!ok) {
        failures++;
        printf("write (%s): FAILED %s: %s (errno %d)\n", device, subject, what, errno);
        fflush(stdout);
    }
}

// That `result` is -1 with errno `error`.
static void expect_error(const char *what, long result, int error) {
    char text[160];
    snprintf(text, sizeof text, "%s gives errno %d (got %ld)", what, error, result);
    int ok = result == -1 && errno == error;
    errno = result == -1 ? errno : 0;
    expect(text, ok);
}

// Byte `offset` of data.bin and of the start of `truncated` (`data_byte` in written.rs).
static unsigned char data_byte(uint64_t offset) {
    return (unsigned char)(offset * 131 + (offset >> 13));
}

// existing.txt as made, and after the 100 bytes at 5000 were overwritten.
static unsigned char original_byte(uint64_t offset) {
    return 'a' + offset % 26;
}

static unsigned char existing_byte(uint64_t offset) {
    if (offset >= 5000 && offset < 5100) {
        return 'X';
    }
    return original_byte(offset);
}

static unsigned char sparse_byte(uint64_t offset) {
    if (offset >= (5 << 20) && offset < (5 << 20) + 3) {
        return "end"[offset - (5 << 20)];
    }
    if (offset >= (6 << 20) && offset < (6 << 20) + 4) {
        return "tail"[offset - (6 << 20)];
    }
    return 0;
}

static unsigned char truncated_byte(uint64_t offset) {
    return offset < 5000 ? data_byte(offset) : 0;
}

// Writes `size` bytes of `byte` at the file's position, in pieces of an odd size, so that
// they straddle pages. Returns whether all went in.
static int write_pattern(int fd, uint64_t size, unsigned char (*byte)(uint64_t)) {
    static unsigned char buffer[100000];
    uint64_t done = 0;
    while (done < size) {
        size_t count = size - done < sizeof buffer ? size - done : sizeof buffer;
        for (size_t at = 0; at < count; at++) {
            buffer[at] = byte(done + at);
        }
        if (write(fd, buffer, count) != (ssize_t)count) {
            return 0;
        }
        done += count;
    }
    return 1;
}

// That the file at `path` holds exactly `size` bytes of `byte`, read in pieces.
static void check_file(const char *path, uint64_t size, unsigned char (*byte)(uint64_t)) {
    static unsigned char buffer[65536];
    char what[200];
    snprintf(what, sizeof what, "%s holds its %llu bytes", path, (unsigned long long)size);
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        expect(what, 0);
        return;
    }
    uint64_t offset = 0;
    int same = 1;
    for (;;) {
        ssize_t count = read(fd, buffer, sizeof buffer);
        if (count <= 0) {
            same = same && count == 0;
            break;
        }
        for (ssize_t at = 0; at < count && same; at++) {
            same = buffer[at] == byte(offset + at);
        }
        offset += count;
    }
    close(fd);
    expect(what, same && offset == size);
}

// That the file at `path` holds exactly `text`.
static void check_text(const char *path, const char *text) {
    char buffer[256], what[200];
    snprintf(what, sizeof what, "%s holds %s", path, text);
    int fd = open(path, O_RDONLY);
    ssize_t count = fd < 0 ? -1 : read(fd, buffer, sizeof buffer);
    if (fd >= 0) {
        close(fd);
    }
    expect(what, count == (ssize_t)strlen(text) && memcmp(buffer, text, count) == 0);
}

// Makes the file at `path` with `text` in it.
static void make_text(const char *path, const char *text) {
    char what[200];
    snprintf(what, sizeof what, "create %s", path);
    int fd = open(path, O_CREAT | O_EXCL | O_WRONLY, 0644);
    expect(what, fd >= 0 && write(fd, text, strlen(text)) == (ssize_t)strlen(text));
    if (fd >= 0) {
        close(fd);
    }
}

static int compare_names(const void *a, const void *b) {
    return strcmp(*(char *const *)a, *(char *const *)b);
}

// The names in the directory `path` but `.` and `..`, sorted; their count in `count` (-1
// if it cannot be read).
static char **names(const char *path, int *count) {
    DIR *directory = opendir(path);
    *count = -1;
    if (directory == NULL) {
        return NULL;
    }
    int capacity = 64;
    char **all = malloc(capacity * sizeof *all);
    *count = 0;
    struct dirent *entry;
    while ((entry = readdir(directory)) != NULL) {
        if (strcmp(entry->d_name, ".") == 0 || strcmp(entry->d_name, "..") == 0) {
            continue;
        }
        if (*count == capacity) {
            capacity *= 2;
            all = realloc(all, capacity * sizeof *all);
        }
        all[(*count)++] = strdup(entry->d_name);
    }
    closedir(directory);
    qsort(all, *count, sizeof *all, compare_names);
    return all;
}

static void free_names(char **all, int count) {
    for (int index = 0; index < count; index++) {
        free(all[index]);
    }
    free(all);
}

static int count_names(const char *path) {
    int count;
    char **all = names(path, &count);
    free_names(all, count < 0 ? 0 : count);
    return count;
}

static int exists(const char *path) {
    struct stat status;
    return lstat(path, &status) == 0;
}

// The mount is in /proc/mounts as Linux shows it.
static void check_proc_mounts(const char *mode) {
    char line[200], mounts[8192];
    snprintf(line, sizeof line, "%s %s %s %s,relatime 0 0\n", device, DISK, type, mode);
    int fd = open("/proc/mounts", O_RDONLY);
    ssize_t length = fd < 0 ? -1 : read(fd, mounts, sizeof mounts - 1);
    if (fd >= 0) {
        close(fd);
    }
    mounts[length < 0 ? 0 : length] = 0;
    expect(line, strstr(mounts, line) != NULL);
}

static void check_start(void) {
    subject = "the filesystem as made";
    check_file(DISK "/existing.txt", EXISTING, original_byte);
    expect("indexed/ holds its files", count_names(DISK "/indexed") == INDEXED);
}

static void write_files(void) {
    struct stat status;
    subject = "data.bin";
    int fd = open(DISK "/data.bin", O_CREAT | O_EXCL | O_WRONLY, 0644);
    expect("create", fd >= 0);
    expect("write 3 MiB", write_pattern(fd, DATA_SIZE, data_byte));
    expect("the size", fstat(fd, &status) == 0 && status.st_size == DATA_SIZE &&
                           S_ISREG(status.st_mode) && (status.st_mode & 07777) == 0644);
    expect("fsync", fsync(fd) == 0);
    expect("fdatasync", fdatasync(fd) == 0);
    close(fd);
    check_file(DISK "/data.bin", DATA_SIZE, data_byte);
    expect_error("create it again with O_EXCL",
                 open(DISK "/data.bin", O_CREAT | O_EXCL | O_WRONLY, 0644), EEXIST);

    // Far past the end: the bytes between are a hole and read as zeros.
    subject = "sparse";
    fd = open(DISK "/sparse", O_CREAT | O_WRONLY, 0644);
    expect("create", fd >= 0);
    expect("write at 5 MiB", pwrite(fd, "end", 3, 5 << 20) == 3);
    expect("write at 6 MiB", pwrite(fd, "tail", 4, 6 << 20) == 4);
    expect("the size", fstat(fd, &status) == 0 && status.st_size == (6 << 20) + 4);
    close(fd);
    check_file(DISK "/sparse", (6 << 20) + 4, sparse_byte);

    subject = "appended";
    fd = open(DISK "/appended", O_CREAT | O_WRONLY | O_APPEND, 0644);
    expect("create", fd >= 0);
    expect("write", write(fd, "one\n", 4) == 4);
    expect("seek to the start", lseek(fd, 0, SEEK_SET) == 0);
    expect("write at the end anyway", write(fd, "two\n", 4) == 4);
    close(fd);
    check_text(DISK "/appended", "one\ntwo\n");

    subject = "truncated";
    fd = open(DISK "/truncated", O_CREAT | O_WRONLY, 0644);
    expect("create and write", fd >= 0 && write_pattern(fd, 10000, data_byte));
    close(fd);
    fd = open(DISK "/truncated", O_WRONLY | O_TRUNC);
    expect("O_TRUNC empties it", fd >= 0 && fstat(fd, &status) == 0 && status.st_size == 0);
    expect("write again", write_pattern(fd, 10000, data_byte));
    expect("ftruncate to 5000", ftruncate(fd, 5000) == 0);
    close(fd);
    expect("truncate to 8000", truncate(DISK "/truncated", 8000) == 0);
    check_file(DISK "/truncated", 8000, truncated_byte);

    // Into the middle of a file the filesystem was made with.
    subject = "existing.txt";
    fd = open(DISK "/existing.txt", O_WRONLY);
    char x[100];
    memset(x, 'X', sizeof x);
    expect("overwrite 100 bytes", fd >= 0 && pwrite(fd, x, sizeof x, 5000) == (ssize_t)sizeof x);
    close(fd);
    check_file(DISK "/existing.txt", EXISTING, existing_byte);

    // Past the largest size any of the filesystems can have (16 TiB, with 4 KiB blocks).
    subject = "past the largest size";
    fd = open(DISK "/data.bin", O_WRONLY);
    expect_error("pwrite at 1 PiB", pwrite(fd, "x", 1, (off_t)1 << 50), EFBIG);
    close(fd);
}

static void directories(void) {
    struct stat status, other;
    char path[300];
    subject = "directories";
    expect("mkdir dir", mkdir(DISK "/dir", 0755) == 0);
    expect("mkdir dir/sub", mkdir(DISK "/dir/sub", 0755) == 0);
    expect("mkdir dir/many", mkdir(DISK "/dir/many", 0755) == 0);
    expect_error("mkdir dir again", mkdir(DISK "/dir", 0755), EEXIST);
    make_text(DISK "/dir/sub/file", "nested\n");
    expect("dir counts its subdirectories", stat(DISK "/dir", &status) == 0 &&
                                                status.st_nlink == 4);
    expect("mkdir gone", mkdir(DISK "/gone", 0755) == 0);
    expect("rmdir gone", rmdir(DISK "/gone") == 0 && !exists(DISK "/gone"));
    expect_error("rmdir a full directory", rmdir(DISK "/dir"), ENOTEMPTY);
    expect_error("rmdir a file", rmdir(DISK "/dir/sub/file"), ENOTDIR);
    expect_error("unlink a directory", unlink(DISK "/dir/sub"), EISDIR);
    expect_error("unlink a missing file", unlink(DISK "/missing"), ENOENT);
    char long_name[300] = DISK "/";
    memset(long_name + strlen(long_name), 'n', 256);
    long_name[strlen(DISK "/") + 256] = 0;
    expect_error("create a name of 256 bytes", open(long_name, O_CREAT | O_WRONLY, 0644),
                 ENAMETOOLONG);

    // A directory too large for one block, then half of it removed.
    subject = "dir/many";
    int made = 0;
    for (int index = 0; index < MANY; index++) {
        snprintf(path, sizeof path, DISK "/dir/many/file-%04d", index);
        int fd = open(path, O_CREAT | O_EXCL | O_WRONLY, 0644);
        made += fd >= 0;
        if (fd >= 0) {
            close(fd);
        }
    }
    expect("3000 files made", made == MANY);
    expect("3000 files listed", count_names(DISK "/dir/many") == MANY);
    int removed = 0;
    for (int index = 0; index < MANY; index += 2) {
        snprintf(path, sizeof path, DISK "/dir/many/file-%04d", index);
        removed += unlink(path) == 0;
    }
    expect("every other one removed", removed == MANY / 2);
    expect("1500 files listed", count_names(DISK "/dir/many") == MANY / 2);

    // A directory moved to another parent gets a new "..".
    subject = "a directory moved";
    expect("mkdir", mkdir(DISK "/moving-dir", 0755) == 0);
    expect("rename it into dir", rename(DISK "/moving-dir", DISK "/dir/moved-dir") == 0);
    expect("its .. is dir", stat(DISK "/dir/moved-dir/..", &status) == 0 &&
                                stat(DISK "/dir", &other) == 0 &&
                                status.st_ino == other.st_ino);
    expect("rmdir it", rmdir(DISK "/dir/moved-dir") == 0);
}

// Names removed from a directory with an index keep the index; adding one drops it. Every
// lookup must work either way.
static void indexed(void) {
    char path[300];
    subject = "indexed";
    int removed = 0;
    for (int index = 0; index < 100; index++) {
        snprintf(path, sizeof path, DISK "/indexed/entry-%03d", index);
        removed += unlink(path) == 0;
    }
    expect("100 names removed", removed == 100);
    int found = 0, gone = 0;
    for (int index = 0; index < INDEXED; index++) {
        snprintf(path, sizeof path, DISK "/indexed/entry-%03d", index);
        found += exists(path);
        gone += index < 100 && !exists(path);
    }
    expect("the others are found", found == INDEXED - 100 && gone == 100);
    int added = 0;
    for (int index = 0; index < 50; index++) {
        snprintf(path, sizeof path, DISK "/indexed/added-%03d", index);
        int fd = open(path, O_CREAT | O_EXCL | O_WRONLY, 0644);
        added += fd >= 0;
        if (fd >= 0) {
            close(fd);
        }
    }
    expect("50 names added", added == 50);
    expect("350 names listed", count_names(DISK "/indexed") == INDEXED - 100 + 50);
    expect("old and new names found", exists(DISK "/indexed/entry-399") &&
                                          exists(DISK "/indexed/added-049"));
}

static void names_and_links(void) {
    struct stat status, other;
    char target[64];
    subject = "rename";
    make_text(DISK "/moving", "moved\n");
    expect("rename", rename(DISK "/moving", DISK "/renamed") == 0);
    expect("the old name is gone", !exists(DISK "/moving"));
    check_text(DISK "/renamed", "moved\n");
    make_text(DISK "/victim", "victim\n");
    make_text(DISK "/other", "replacer\n");
    expect("rename onto a file", rename(DISK "/other", DISK "/victim") == 0);
    expect("the moved name is gone", !exists(DISK "/other"));
    check_text(DISK "/victim", "replacer\n");
    make_text("/tmp/write-elsewhere", "x");
    expect_error("rename from another filesystem",
                 rename("/tmp/write-elsewhere", DISK "/elsewhere"), EXDEV);
    unlink("/tmp/write-elsewhere");

    subject = "link";
    make_text(DISK "/link-a", "linked\n");
    expect("link", link(DISK "/link-a", DISK "/link-b") == 0);
    expect("one inode, two links", stat(DISK "/link-a", &status) == 0 &&
                                       stat(DISK "/link-b", &other) == 0 &&
                                       status.st_ino == other.st_ino && status.st_nlink == 2);

    subject = "symlink";
    expect("symlink", symlink("data.bin", DISK "/symlink") == 0);
    ssize_t length = readlink(DISK "/symlink", target, sizeof target);
    expect("readlink", length == 8 && memcmp(target, "data.bin", 8) == 0);
    expect("followed", stat(DISK "/symlink", &status) == 0 && status.st_size == DATA_SIZE);

    subject = "mknod";
    expect("a character device", mknod(DISK "/null", S_IFCHR | 0666, makedev(1, 3)) == 0);
    expect("stat it", stat(DISK "/null", &status) == 0 && S_ISCHR(status.st_mode) &&
                          (status.st_mode & 07777) == 0666 && status.st_rdev == makedev(1, 3));
    int fd = open(DISK "/null", O_RDWR);
    char byte;
    expect("it is /dev/null", fd >= 0 && write(fd, "x", 1) == 1 && read(fd, &byte, 1) == 0);
    close(fd);
}

// What chmod, chown and utimensat left (also after the remount).
static void check_modes(void) {
    struct stat status;
    expect("stat", stat(DISK "/modes", &status) == 0);
    expect("mode and owner", (status.st_mode & 07777) == 0600 && status.st_uid == 1000 &&
                                 status.st_gid == 1000);
    expect("times", status.st_atim.tv_sec == 1600000000 && status.st_mtim.tv_sec == 1700000000);
    if (nanoseconds) {
        expect("nanoseconds", status.st_atim.tv_nsec == 123456789 &&
                                  status.st_mtim.tv_nsec == 500000000);
    } else {
        // Like Linux: an inode without room for them keeps none.
        expect("no nanoseconds", status.st_atim.tv_nsec == 0 && status.st_mtim.tv_nsec == 0);
    }
}

static void attributes(void) {
    subject = "modes";
    make_text(DISK "/modes", "");
    expect("chmod", chmod(DISK "/modes", 0600) == 0);
    expect("chown", chown(DISK "/modes", 1000, 1000) == 0);
    struct timespec times[2] = {{1600000000, 123456789}, {1700000000, 500000000}};
    expect("utimensat", utimensat(AT_FDCWD, DISK "/modes", times, 0) == 0);
    check_modes();
}

// A file written and read after its last name went; its blocks go with its last close.
static void unlinked_while_open(void) {
    static unsigned char buffer[1 << 20];
    struct stat status;
    subject = "unlinked while open";
    int fd = open(DISK "/unlinked", O_CREAT | O_RDWR, 0644);
    expect("create and write 1 MiB", fd >= 0 && write_pattern(fd, 1 << 20, data_byte));
    expect("unlink it", unlink(DISK "/unlinked") == 0 && !exists(DISK "/unlinked"));
    expect("no links", fstat(fd, &status) == 0 && status.st_nlink == 0);
    expect("write more", pwrite(fd, "more", 4, 1 << 20) == 4);
    expect("read back", pread(fd, buffer, sizeof buffer, 0) == (ssize_t)sizeof buffer);
    int same = 1;
    for (size_t at = 0; at < sizeof buffer && same; at++) {
        same = buffer[at] == data_byte(at);
    }
    expect("the same bytes", same);
    expect("fsync", fsync(fd) == 0);
    expect("close", close(fd) == 0);
}

// Writes until the filesystem is full; the space must come back when the file goes.
// A file written through memory, which must hold `data_byte` in the end, on the disk too.
static void mapped(void) {
    subject = "mapped";
    int fd = open(DISK "/mapped", O_CREAT | O_RDWR, 0644);
    expect("create", fd >= 0 && ftruncate(fd, MAPPED_SIZE) == 0);
    unsigned char *area = mmap(NULL, MAPPED_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    expect("mmap", area != MAP_FAILED);
    // Every page is a hole until its first store. From the back to the front.
    for (long offset = MAPPED_SIZE; offset-- > 0;) {
        area[offset] = data_byte(offset);
    }
    check_file(DISK "/mapped", MAPPED_SIZE, data_byte);
    // Behind the end of the file there is memory up to the end of the page, but no file.
    area[MAPPED_SIZE] = 'X';
    area[4096] = ~data_byte(4096);
    expect("msync", msync(area, MAPPED_SIZE, MS_SYNC) == 0);
    unsigned char byte = 1;
    expect("make it longer", ftruncate(fd, MAPPED_SIZE + 100) == 0);
    expect("a store behind the old end is gone",
           pread(fd, &byte, 1, MAPPED_SIZE) == 1 && byte == 0 && area[MAPPED_SIZE] == 0);
    area[MAPPED_SIZE + 5] = 'Y';
    expect("shorter again", ftruncate(fd, MAPPED_SIZE) == 0);
    area[MAPPED_SIZE + 6] = 'Z';
    expect("write behind the end", pwrite(fd, "", 1, MAPPED_SIZE + 50) == 1);
    expect("zeros up to there", area[MAPPED_SIZE + 5] == 0 && area[MAPPED_SIZE + 6] == 0);
    expect("and shorter", ftruncate(fd, MAPPED_SIZE) == 0);
    // The page is clean since msync. Nothing else says that it changed again, and only the
    // umount writes it back.
    struct stat before, after;
    struct timespec moment = {0, 20000000};
    expect("fsync", fsync(fd) == 0 && fstat(fd, &before) == 0);
    nanosleep(&moment, NULL);
    area[4096] = data_byte(4096);
    expect("a store changes the time", fstat(fd, &after) == 0 &&
                                           (!nanoseconds || after.st_mtim.tv_sec > before.st_mtim.tv_sec ||
                                            after.st_mtim.tv_nsec > before.st_mtim.tv_nsec));
    close(fd);
    expect("munmap", munmap(area, MAPPED_SIZE) == 0);
    check_file(DISK "/mapped", MAPPED_SIZE, data_byte);
}

static sigjmp_buf recover;

static void on_bus_error(int signal) {
    siglongjmp(recover, signal);
}

// Whether a store at `address` works (0), or the signal it gives.
static int store(volatile unsigned char *address) {
    int signal = sigsetjmp(recover, 1);
    if (signal == 0) {
        *address = 'S';
    }
    return signal;
}

static void fill(void) {
    struct stat status;
    // A file that is one hole, mapped.
    int hole = open(DISK "/hole", O_CREAT | O_RDWR, 0644);
    ftruncate(hole, 8192);
    unsigned char *area = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, hole, 0);
    signal(SIGBUS, on_bus_error);
    static unsigned char buffer[1 << 20];
    subject = "a full filesystem";
    memset(buffer, 0x5a, sizeof buffer);
    int fd = open(DISK "/fill", O_CREAT | O_WRONLY, 0644);
    expect("create", fd >= 0);
    uint64_t total = 0;
    ssize_t count = 0;
    int short_write = 0;
    // Bounded, in case the filesystem never says it is full.
    for (int round = 0; round < 64; round++) {
        count = write(fd, buffer, sizeof buffer);
        if (count != (ssize_t)sizeof buffer) {
            short_write = count > 0;
            break;
        }
        total += count;
    }
    if (short_write) {
        // As on Linux: what fitted went in, the next write fails.
        total += count;
        count = write(fd, buffer, sizeof buffer);
    }
    expect_error("the write after the space ran out", count, ENOSPC);
    expect("something was written", total > 0);
    expect("the size is what was written", fstat(fd, &status) == 0 &&
                                               (uint64_t)status.st_size == total);
    close(fd);
    expect("read a page of the hole", area[4096] == 0);
    expect("no block for a store: SIGBUS", store(area) == SIGBUS && store(area + 4096) == SIGBUS);
    expect("unlink it", unlink(DISK "/fill") == 0);
    expect("now there is one", store(area) == 0 && msync(area, 8192, MS_SYNC) == 0);
    munmap(area, 8192);
    close(hole);
    expect("unlink the hole", unlink(DISK "/hole") == 0);
    fd = open(DISK "/after-fill", O_CREAT | O_WRONLY, 0644);
    expect("the space came back", fd >= 0 && write(fd, buffer, sizeof buffer) == (ssize_t)sizeof buffer);
    close(fd);
    expect("unlink that too", unlink(DISK "/after-fill") == 0);
}

static void sync_all(void) {
    subject = "sync";
    int fd = open(DISK, O_RDONLY | O_DIRECTORY);
    expect("syncfs", fd >= 0 && syncfs(fd) == 0);
    expect("fsync of a directory", fsync(fd) == 0);
    close(fd);
    sync();
}

// The tree as it must be after all of the above; after the remount, from the disk. xtask
// checks the same with debugfs after the boot.
static void check_final_tree(void) {
    struct stat status, other;
    char path[300];
    subject = "the tree";
    static const char *const root[] = {
        "appended", "data.bin", "dir",   "existing.txt", "indexed", "link-a", "link-b",
        "lost+found", "mapped", "modes", "null", "renamed", "sparse", "symlink", "truncated",
        "victim",
    };
    int count = 0;
    char **all = names(DISK, &count);
    int same = count == (int)(sizeof root / sizeof *root);
    for (int index = 0; same && index < count; index++) {
        same = strcmp(all[index], root[index]) == 0;
    }
    free_names(all, count < 0 ? 0 : count);
    expect("the names in /", same);
    check_file(DISK "/data.bin", DATA_SIZE, data_byte);
    check_file(DISK "/mapped", MAPPED_SIZE, data_byte);
    check_file(DISK "/sparse", (6 << 20) + 4, sparse_byte);
    check_file(DISK "/truncated", 8000, truncated_byte);
    check_file(DISK "/existing.txt", EXISTING, existing_byte);
    check_text(DISK "/appended", "one\ntwo\n");
    check_text(DISK "/renamed", "moved\n");
    check_text(DISK "/victim", "replacer\n");
    check_text(DISK "/link-a", "linked\n");
    check_text(DISK "/dir/sub/file", "nested\n");
    expect("link-a and link-b", stat(DISK "/link-a", &status) == 0 &&
                                    stat(DISK "/link-b", &other) == 0 &&
                                    status.st_ino == other.st_ino && status.st_nlink == 2);
    char target[64];
    ssize_t length = readlink(DISK "/symlink", target, sizeof target);
    expect("the symlink", length == 8 && memcmp(target, "data.bin", 8) == 0);
    expect("the device node", stat(DISK "/null", &status) == 0 && S_ISCHR(status.st_mode) &&
                                  status.st_rdev == makedev(1, 3));
    check_modes();
    expect("dir", count_names(DISK "/dir") == 2 && stat(DISK "/dir", &status) == 0 &&
                      status.st_nlink == 4);
    int odd = 0, even = 0;
    for (int index = 0; index < MANY; index++) {
        snprintf(path, sizeof path, DISK "/dir/many/file-%04d", index);
        if (exists(path) && index % 2) {
            odd++;
        } else if (exists(path)) {
            even++;
        }
    }
    expect("dir/many", odd == MANY / 2 && even == 0 && count_names(DISK "/dir/many") == MANY / 2);
    int entries = 0;
    for (int index = 0; index < INDEXED; index++) {
        snprintf(path, sizeof path, DISK "/indexed/entry-%03d", index);
        entries += exists(path) == (index >= 100);
    }
    for (int index = 0; index < 50; index++) {
        snprintf(path, sizeof path, DISK "/indexed/added-%03d", index);
        entries += exists(path);
    }
    expect("indexed", entries == INDEXED + 50 && count_names(DISK "/indexed") == 350);
}

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: write DEVICE TYPE\n");
        return 2;
    }
    device = argv[1];
    type = argv[2];
    nanoseconds = strcmp(type, "ext2") != 0;
    // The modes asked for are the modes made.
    umask(0);

    subject = "mount";
    expect("mkdir " DISK, mkdir(DISK, 0755) == 0);
    expect("mkdir " AGAIN, mkdir(AGAIN, 0755) == 0);
    expect("mount it for writing", mount(device, DISK, type, 0, NULL) == 0);
    check_proc_mounts("rw");
    expect_error("mount it again read-only", mount(device, AGAIN, type, MS_RDONLY, NULL), EBUSY);

    check_start();
    write_files();
    directories();
    indexed();
    names_and_links();
    attributes();
    unlinked_while_open();
    mapped();
    fill();
    sync_all();
    check_final_tree();

    subject = "remount";
    int fd = open(DISK "/data.bin", O_RDONLY);
    expect_error("umount2 with a file open", umount2(DISK, 0), EBUSY);
    close(fd);
    expect("umount2", umount2(DISK, 0) == 0);
    expect("mount it again", mount(device, DISK, type, 0, NULL) == 0);
    check_final_tree();
    make_text(DISK "/after-remount", "second mount\n");
    subject = "the end";
    expect("umount2", umount2(DISK, 0) == 0);
    expect("rmdir", rmdir(DISK) == 0 && rmdir(AGAIN) == 0);

    const char *name = strrchr(device, '/') ? strrchr(device, '/') + 1 : device;
    if (failures == 0) {
        printf("write (%s, %s): all %d checks passed\n", name, type, checks);
    } else {
        printf("write (%s, %s): %d of %d checks failed\n", name, type, failures, checks);
    }
    return failures != 0;
}
