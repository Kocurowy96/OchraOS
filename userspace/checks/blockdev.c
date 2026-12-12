// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Block device files on the test disks that `cargo xtask` attaches (xtask/src/disk.rs, whose
// layout and patterns this repeats): nvme0n1 and sdb are writable, nvme1n1 and sdc read-only
// (not QEMU's disks, as far as the kernel knows). Run by /init as
// root. The host has no such disks, so unlike /tests this is not compared with the host: it
// checks every result itself, prints a line for each check that fails, and ends with
// "blockdev: all N checks passed" (which `cargo xtask test` looks for) or how many failed.
//
// Covered: stat(2) of the nodes, read(2), pread(2), pwrite(2), lseek(2) with every whence,
// the size and read-only ioctls, BLKFLSBUF, fsync(2), mknod(2) of a block device, ENOSPC at
// the end, EPERM on the read-only disk, EACCES for a user who is not root.
//
// Writes go to the scratch partition, inside a range the kernel's self-test has already
// filled with `written`; this program puts the same bytes back at the end, so xtask's check
// of the disk image afterwards stays the same.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

// Block device ioctls (Linux's include/uapi/linux/fs.h; musl has no kernel headers).
#define BLKROGET 0x125e
#define BLKGETSIZE 0x1260
#define BLKFLSBUF 0x1261
#define BLKSSZGET 0x1268
#define BLKPBSZGET 0x127b
#define BLKGETSIZE64 0x80081272

// The test disks' layout, in 512-byte blocks.
#define BLOCK 512ULL
#define PATTERN_START 2048ULL
#define PATTERN_SIZE (32768ULL * BLOCK)
#define SCRATCH_START 34816ULL
#define SCRATCH_SIZE (16384ULL * BLOCK)

static int checks, failures;
// The device the checks are about, for the failure messages.
static const char *device = "";

static void expect(const char *what, int ok) {
    checks++;
    if (!ok) {
        failures++;
        printf("blockdev: FAILED %s: %s (errno %d)\n", device, what, errno);
        fflush(stdout);
    }
}

// Opens /dev/<name> and makes it the device the checks are about.
static int open_device(const char *name, int flags) {
    static char path[64];
    snprintf(path, sizeof path, "/dev/%s", name);
    device = name;
    return open(path, flags);
}

// The word at byte `offset` of the disk, in the pattern partition (`disk::pattern`).
static uint64_t pattern(uint64_t offset) {
    return (offset ^ 0x4f43485241000000ULL) * 0x9e3779b97f4a7c15ULL;
}

// What the kernel's self-test wrote at byte `offset` of the scratch partition.
static uint64_t written(uint64_t offset) {
    return pattern(offset) ^ 0x5343524154434821ULL;
}

// Byte `offset` of the disk, given its word.
static uint8_t byte_of(uint64_t (*word)(uint64_t), uint64_t offset, uint64_t change) {
    uint64_t value = word(offset & ~7ULL) ^ change;
    return (uint8_t)(value >> (8 * (offset % 8)));
}

// Whether `bytes`, from byte `offset` of the disk, are `word`'s bytes XOR `change`.
static int matches(const uint8_t *bytes, size_t length, uint64_t offset,
                   uint64_t (*word)(uint64_t), uint64_t change) {
    for (size_t i = 0; i < length; i++) {
        if (bytes[i] != byte_of(word, offset + i, change)) {
            return 0;
        }
    }
    return 1;
}

static void fill(uint8_t *bytes, size_t length, uint64_t offset, uint64_t change) {
    for (size_t i = 0; i < length; i++) {
        bytes[i] = byte_of(written, offset + i, change);
    }
}

static void check_node(const char *name, unsigned major_number, unsigned minor_number) {
    char path[64];
    snprintf(path, sizeof path, "/dev/%s", name);
    device = name;
    struct stat info;
    expect("stat", stat(path, &info) == 0 && S_ISBLK(info.st_mode) &&
                       (info.st_mode & 07777) == 0660 && info.st_uid == 0 &&
                       major(info.st_rdev) == major_number &&
                       minor(info.st_rdev) == minor_number);
}

static void check_pattern_partition(const char *name, int writable) {
    int fd = open_device(name, O_RDONLY);
    expect("open", fd >= 0);

    uint64_t size64 = 0;
    unsigned long blocks = 0;
    int logical = 0, readonly = -1;
    unsigned physical = 0;
    expect("BLKGETSIZE64", ioctl(fd, BLKGETSIZE64, &size64) == 0 && size64 == PATTERN_SIZE);
    expect("BLKGETSIZE", ioctl(fd, BLKGETSIZE, &blocks) == 0 && blocks == PATTERN_SIZE / 512);
    expect("BLKSSZGET", ioctl(fd, BLKSSZGET, &logical) == 0 && logical == 512);
    expect("BLKPBSZGET", ioctl(fd, BLKPBSZGET, &physical) == 0 && physical == 512);
    expect("BLKROGET", ioctl(fd, BLKROGET, &readonly) == 0 && readonly == !writable);
    errno = 0;
    expect("an unknown ioctl gives ENOTTY", ioctl(fd, 0x1234, 0) == -1 && errno == ENOTTY);

    // read(2) from the start, then on from where it stopped.
    static uint8_t bytes[70000];
    expect("read 4096", read(fd, bytes, 4096) == 4096);
    expect("the first 4096 bytes", matches(bytes, 4096, PATTERN_START * BLOCK, pattern, 0));
    expect("read 3 more", read(fd, bytes, 3) == 3);
    expect("the next 3", matches(bytes, 3, PATTERN_START * BLOCK + 4096, pattern, 0));

    // pread(2) at odd places and lengths, across page boundaries.
    const struct {
        uint64_t offset;
        size_t length;
    } reads[] = {{4093, 10}, {1, 1}, {12345, 20000}, {PATTERN_SIZE - 5, 5}};
    for (unsigned i = 0; i < sizeof reads / sizeof *reads; i++) {
        char what[64];
        snprintf(what, sizeof what, "pread %zu at %llu", reads[i].length,
                 (unsigned long long)reads[i].offset);
        expect(what, pread(fd, bytes, reads[i].length, (off_t)reads[i].offset) ==
                             (ssize_t)reads[i].length &&
                         matches(bytes, reads[i].length, PATTERN_START * BLOCK + reads[i].offset,
                                 pattern, 0));
    }
    // Reads that reach the end stop there; at the end there is nothing more.
    expect("pread across the end", pread(fd, bytes, 100, PATTERN_SIZE - 8) == 8);
    expect("pread at the end", pread(fd, bytes, 100, PATTERN_SIZE) == 0);
    expect("pread past the end", pread(fd, bytes, 100, PATTERN_SIZE + 4096) == 0);

    // lseek(2): the position stays between 0 and the size.
    expect("SEEK_END", lseek(fd, 0, SEEK_END) == (off_t)PATTERN_SIZE);
    expect("read at the end", read(fd, bytes, 10) == 0);
    expect("SEEK_END -3", lseek(fd, -3, SEEK_END) == (off_t)PATTERN_SIZE - 3);
    expect("read the last 3", read(fd, bytes, 10) == 3 &&
                                  matches(bytes, 3, PATTERN_START * BLOCK + PATTERN_SIZE - 3,
                                          pattern, 0));
    errno = 0;
    expect("SEEK_SET past the end", lseek(fd, PATTERN_SIZE + 1, SEEK_SET) == -1 &&
                                        errno == EINVAL);
    errno = 0;
    expect("SEEK_CUR before the start", lseek(fd, -1 - (off_t)PATTERN_SIZE, SEEK_CUR) == -1 &&
                                            errno == EINVAL);
    expect("SEEK_DATA", lseek(fd, 100, SEEK_DATA) == 100);
    expect("SEEK_HOLE", lseek(fd, 100, SEEK_HOLE) == (off_t)PATTERN_SIZE);
    errno = 0;
    expect("SEEK_DATA at the end", lseek(fd, PATTERN_SIZE, SEEK_DATA) == -1 && errno == ENXIO);
    expect("fsync", fsync(fd) == 0);
    expect("close", close(fd) == 0);
}

static void check_writes(const char *name) {
    int fd = open_device(name, O_RDWR);
    expect("open for writing", fd >= 0);

    // Inside the self-test's write of blocks 1000-2199, at an odd offset, over many pages.
    static uint8_t data[70000], back[70000];
    const uint64_t offset = 2000 * BLOCK + 7;
    const uint64_t at = SCRATCH_START * BLOCK + offset;
    fill(data, sizeof data, at, ~0ULL);
    expect("pwrite 70000", pwrite(fd, data, sizeof data, offset) == (ssize_t)sizeof data);
    expect("read back from the cache", pread(fd, back, sizeof back, offset) == (ssize_t)sizeof back &&
                                           matches(back, sizeof back, at, written, ~0ULL));
    expect("fsync", fsync(fd) == 0);
    // The cache forgets the pages: the next read comes from the disk.
    expect("BLKFLSBUF", ioctl(fd, BLKFLSBUF, 0) == 0);
    expect("read back from the disk", pread(fd, back, sizeof back, offset) == (ssize_t)sizeof back &&
                                          matches(back, sizeof back, at, written, ~0ULL));
    // The self-test's bytes back, as xtask expects them in the image.
    fill(data, sizeof data, at, 0);
    expect("pwrite the old bytes", pwrite(fd, data, sizeof data, offset) == (ssize_t)sizeof data);
    expect("fdatasync", fdatasync(fd) == 0);
    expect("BLKFLSBUF again", ioctl(fd, BLKFLSBUF, 0) == 0);
    expect("the old bytes are back", pread(fd, back, sizeof back, offset) == (ssize_t)sizeof back &&
                                         matches(back, sizeof back, at, written, 0));

    // At the end: a write that reaches it is cut there (the self-test's bytes again), one
    // at or past it has no space, and an empty one is not refused.
    fill(data, 8, SCRATCH_START * BLOCK + SCRATCH_SIZE - 4, 0);
    expect("pwrite across the end", pwrite(fd, data, 8, SCRATCH_SIZE - 4) == 4);
    errno = 0;
    expect("pwrite at the end", pwrite(fd, data, 8, SCRATCH_SIZE) == -1 && errno == ENOSPC);
    errno = 0;
    expect("pwrite past the end", pwrite(fd, data, 8, SCRATCH_SIZE + 512) == -1 &&
                                      errno == ENOSPC);
    expect("an empty pwrite at the end", pwrite(fd, data, 0, SCRATCH_SIZE) == 0);
    expect("write after SEEK_END", lseek(fd, -4, SEEK_END) == (off_t)SCRATCH_SIZE - 4 &&
                                       write(fd, data, 8) == 4);
    expect("fsync at the end", fsync(fd) == 0);
    expect("close", close(fd) == 0);
}

static void check_read_only(const char *name) {
    int fd = open_device(name, O_RDWR);
    expect("open the read-only disk for writing", fd >= 0);
    int readonly = 0;
    expect("BLKROGET", ioctl(fd, BLKROGET, &readonly) == 0 && readonly == 1);
    uint8_t byte = 0;
    errno = 0;
    expect("pwrite gives EPERM", pwrite(fd, &byte, 1, 0) == -1 && errno == EPERM);
    errno = 0;
    expect("an empty pwrite gives EPERM", pwrite(fd, &byte, 0, 0) == -1 && errno == EPERM);
    expect("fsync", fsync(fd) == 0);
    expect("close", close(fd) == 0);
}

// A block device node made by hand: the same disk through it; a number no disk has.
static void check_mknod(void) {
    device = "mknod";
    expect("mknod 259:1", mknod("/tmp/pattern", S_IFBLK | 0600, makedev(259, 1)) == 0);
    int fd = open("/tmp/pattern", O_RDONLY);
    uint8_t bytes[16];
    expect("read through the new node", fd >= 0 && pread(fd, bytes, 16, 8) == 16 &&
                                            matches(bytes, 16, PATTERN_START * BLOCK + 8,
                                                    pattern, 0));
    close(fd);
    expect("mknod 259:99", mknod("/tmp/nothing", S_IFBLK | 0600, makedev(259, 99)) == 0);
    errno = 0;
    expect("open a disk that is not there", open("/tmp/nothing", O_RDONLY) == -1 &&
                                                errno == ENXIO);
    expect("unlink the nodes", unlink("/tmp/pattern") == 0 && unlink("/tmp/nothing") == 0);
}

// A user who is not root may not open the nodes (rw-rw---- root:root) or drop the cache,
// even through a descriptor root opened. It must leave root's group too, or the group bits
// would let it open them.
static void check_user(void) {
    int fd = open_device("nvme0n1p1", O_RDONLY);
    pid_t child = fork();
    if (child == 0) {
        if (setgroups(0, NULL) != 0 || setgid(1000) != 0 || setuid(1000) != 0) {
            _exit(10);
        }
        if (open("/dev/nvme0n1p1", O_RDONLY) != -1 || errno != EACCES) {
            _exit(11);
        }
        if (ioctl(fd, BLKFLSBUF, 0) != -1 || errno != EACCES) {
            _exit(12);
        }
        _exit(0);
    }
    int status = -1;
    expect("wait for the user", waitpid(child, &status, 0) == child);
    char what[64];
    snprintf(what, sizeof what, "the user is refused (status %d)", status);
    expect(what, WIFEXITED(status) && WEXITSTATUS(status) == 0);
    close(fd);
}

int main(void) {
    check_node("nvme0n1", 259, 0);
    check_node("nvme0n1p1", 259, 1);
    check_node("nvme0n1p3", 259, 3);
    check_node("nvme1n1", 259, 4);
    check_node("nvme1n1p2", 259, 6);
    check_node("sda", 8, 0);
    check_node("sdb", 8, 16);
    check_node("sdb1", 8, 17);
    check_node("sdb3", 8, 19);
    check_node("sdc", 8, 32);
    check_node("sdc2", 8, 34);
    check_pattern_partition("nvme0n1p1", 1);
    check_pattern_partition("nvme1n1p1", 0);
    check_pattern_partition("sdb1", 1);
    check_pattern_partition("sdc1", 0);
    check_writes("nvme0n1p2");
    check_writes("sdb2");
    check_read_only("nvme1n1p2");
    check_read_only("sdc2");
    check_mknod();
    check_user();
    if (failures == 0) {
        printf("blockdev: all %d checks passed\n", checks);
    } else {
        printf("blockdev: %d of %d checks failed\n", failures, checks);
    }
    return failures != 0;
}
