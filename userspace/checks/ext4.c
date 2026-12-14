// SPDX-License-Identifier: MIT OR Apache-2.0
//
// The ext4 filesystem on partition 3 of the test disks (xtask/src/ext4.rs, whose names this
// repeats), mounted with mount(2) and used through the usual system calls. It is made from
// the same files as the initramfs, so every file under the mount must be the one in /.
// Run by /init as root. The host has no such disks, so like /checks/blockdev it checks its
// own results, prints a line for each check that fails, and ends with "ext4: all checks
// passed (N of them)" (which `cargo xtask test` looks for) or how many failed.
//
// Covered: mount(2) errors (not ext4, a writable mount of a disk that may not be written, a
// second mount in another mode, options, ext2 and ext3), the mount
// in /proc/mounts, stat(2), getdents64(2) through readdir, read(2), readlink(2), execve(2)
// of a program on the disk, the directories with an index (htree/), EROFS for every
// change, EBUSY, a second mount of the same disk, the read-only NVMe disk, a filesystem
// marked read-only (on nvme2n2), and umount2(2).
// Not yet: mmap(2) of a file, which comes in stage 4.

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

// xtask/src/ext4.rs.
#define TIME 1764547200
#define MANY_FILES 5000
#define LINKS 10000
#define TARGET_DATA "one inode, many names\n"

#define DISK "/tmp/disk"
#define AGAIN "/tmp/again"

static int checks, failures;
// The path the checks are about, for the failure messages.
static const char *subject = "";

static void expect(const char *what, int ok) {
    checks++;
    if (!ok) {
        failures++;
        printf("ext4: FAILED %s: %s (errno %d)\n", subject, what, errno);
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

static void many_name(char *name, int index) {
    sprintf(name, "file-%05d", index);
}

// `link-00042-` filled up with `x` to 200 bytes.
static void link_name(char *name, int index) {
    int length = sprintf(name, "link-%05d-", index);
    memset(name + length, 'x', 200 - length);
    name[200] = 0;
}

// The whole file at `path` (NULL if it cannot be read); its length in `length`.
static char *slurp(const char *path, size_t *length) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return NULL;
    }
    size_t size = 0, capacity = 65536;
    char *bytes = malloc(capacity);
    for (;;) {
        if (size == capacity) {
            capacity *= 2;
            bytes = realloc(bytes, capacity);
        }
        ssize_t count = read(fd, bytes + size, capacity - size);
        if (count < 0) {
            free(bytes);
            close(fd);
            return NULL;
        }
        if (count == 0) {
            break;
        }
        size += (size_t)count;
    }
    close(fd);
    *length = size;
    return bytes;
}

static int compare_names(const void *a, const void *b) {
    return strcmp(*(char *const *)a, *(char *const *)b);
}

// The names in the directory `path` but `.` and `..`, sorted; their count in `count`.
static char **names(const char *path, int *count) {
    DIR *directory = opendir(path);
    if (directory == NULL) {
        *count = -1;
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
    for (int i = 0; i < count; i++) {
        free(all[i]);
    }
    free(all);
}

// Whether `name` is skipped at the top: only on the disk (lost+found, htree), or mounted
// over in the running system (dev, tmp, proc, sys), so not the initramfs's directory any
// more.
static int skipped_at_top(const char *name) {
    static const char *const skipped[] = {"lost+found", "htree", "dev", "tmp", "proc", "sys"};
    for (size_t index = 0; index < sizeof skipped / sizeof *skipped; index++) {
        if (strcmp(name, skipped[index]) == 0) {
            return 1;
        }
    }
    return 0;
}

// Compares `relative` under the mount with the same path in /, and below it; returns how
// many files it compared.
static int compare(const char *relative) {
    char on_disk[512], in_memory[512];
    snprintf(on_disk, sizeof on_disk, DISK "%s", relative);
    snprintf(in_memory, sizeof in_memory, "%s", relative[0] ? relative : "/");
    subject = on_disk;
    struct stat disk, memory;
    expect("lstat on the disk", lstat(on_disk, &disk) == 0);
    expect("lstat in the initramfs", lstat(in_memory, &memory) == 0);
    expect("the same mode", disk.st_mode == memory.st_mode);
    expect("owned by root", disk.st_uid == 0 && disk.st_gid == 0);
    expect("the times of the image", disk.st_mtim.tv_sec == TIME && disk.st_mtim.tv_nsec == 0 &&
                                         disk.st_atim.tv_sec == TIME &&
                                         disk.st_ctim.tv_sec == TIME);
    expect("the disk's device", disk.st_dev == makedev(8, 19));
    if (S_ISREG(disk.st_mode)) {
        expect("the same size", disk.st_size == memory.st_size);
        expect("blocks for the size", disk.st_blocks * 512 >= disk.st_size);
        size_t disk_length = 0, memory_length = 0;
        char *disk_bytes = slurp(on_disk, &disk_length);
        char *memory_bytes = slurp(in_memory, &memory_length);
        expect("the same contents", disk_bytes && memory_bytes && disk_length == memory_length &&
                                        memcmp(disk_bytes, memory_bytes, disk_length) == 0);
        free(disk_bytes);
        free(memory_bytes);
        return 1;
    }
    if (S_ISLNK(disk.st_mode)) {
        char disk_target[256] = {0}, memory_target[256] = {0};
        ssize_t length = readlink(on_disk, disk_target, sizeof disk_target - 1);
        expect("the same target", length > 0 && length == disk.st_size &&
                                      readlink(in_memory, memory_target,
                                               sizeof memory_target - 1) == length &&
                                      strcmp(disk_target, memory_target) == 0);
        return 1;
    }
    expect("a directory", S_ISDIR(disk.st_mode));
    int disk_count = 0, memory_count = 0;
    char **disk_names = names(on_disk, &disk_count);
    char **memory_names = names(in_memory, &memory_count);
    subject = on_disk;
    expect("listed", disk_count >= 0 && memory_count >= 0);
    int compared = 1;
    int top = relative[0] == 0;
    // Both lists are sorted: walk them side by side.
    int i = 0, j = 0;
    while (i < disk_count || j < memory_count) {
        int order = i == disk_count     ? 1
                    : j == memory_count ? -1
                                        : strcmp(disk_names[i], memory_names[j]);
        if (order == 0 && !(top && skipped_at_top(disk_names[i]))) {
            char child[512];
            snprintf(child, sizeof child, "%s/%s", relative, disk_names[i]);
            compared += compare(child);
        } else if (order < 0 && !(top && skipped_at_top(disk_names[i]))) {
            subject = disk_names[i];
            expect("only on the disk", 0);
        } else if (order > 0 && !top) {
            subject = memory_names[j];
            expect("only in the initramfs", 0);
        }
        i += order <= 0;
        j += order >= 0;
    }
    free_names(disk_names, disk_count);
    free_names(memory_names, memory_count);
    return compared;
}

// The indexed directories: every name is found, and listed once.
static void check_htree(void) {
    subject = DISK "/htree";
    struct stat target, status;
    expect("stat target", stat(DISK "/htree/target", &target) == 0);
    expect("target's links", target.st_nlink == LINKS + 1);
    size_t length = 0;
    char *bytes = slurp(DISK "/htree/target", &length);
    expect("target's contents", bytes && length == strlen(TARGET_DATA) &&
                                    memcmp(bytes, TARGET_DATA, length) == 0);
    free(bytes);

    char path[600], name[300];
    int found = 0;
    for (int index = 0; index < MANY_FILES; index++) {
        many_name(name, index);
        snprintf(path, sizeof path, DISK "/htree/many/%s", name);
        found += stat(path, &status) == 0 && S_ISREG(status.st_mode) && status.st_size == 0;
    }
    expect("every file in many/", found == MANY_FILES);
    expect_error("stat many/file-05000", stat(DISK "/htree/many/file-05000", &status), ENOENT);
    found = 0;
    for (int index = 0; index < LINKS; index++) {
        link_name(name, index);
        snprintf(path, sizeof path, DISK "/htree/links/%s", name);
        found += stat(path, &status) == 0 && status.st_ino == target.st_ino;
    }
    expect("every link in links/", found == LINKS);
    link_name(name, LINKS);
    snprintf(path, sizeof path, DISK "/htree/links/%s", name);
    expect_error("stat a link that is not there", stat(path, &status), ENOENT);
    // NAME_MAX is 255.
    memset(name, 'x', 256);
    name[256] = 0;
    snprintf(path, sizeof path, DISK "/htree/links/%.256s", name);
    expect_error("stat a name of 256 bytes", stat(path, &status), ENAMETOOLONG);

    // Listed: each once, with the right inode and type.
    DIR *directory = opendir(DISK "/htree/links");
    expect("opendir links/", directory != NULL);
    static char seen[LINKS];
    int listed = 0, right = 0;
    struct dirent *entry;
    while (directory && (entry = readdir(directory)) != NULL) {
        if (entry->d_name[0] == '.') {
            continue;
        }
        listed++;
        int index = atoi(entry->d_name + 5);
        link_name(name, index);
        if (index >= 0 && index < LINKS && !seen[index] && strcmp(name, entry->d_name) == 0 &&
            entry->d_ino == target.st_ino && entry->d_type == DT_REG) {
            seen[index] = 1;
            right++;
        }
    }
    if (directory) {
        closedir(directory);
    }
    expect("links/ lists every link once", listed == LINKS && right == LINKS);
    int count = 0;
    char **all = names(DISK "/htree/many", &count);
    expect("many/ lists every file", count == MANY_FILES);
    free_names(all, count);
}

// Every change is refused.
static void check_read_only(void) {
    subject = DISK;
    struct stat status;
    expect_error("open O_WRONLY", open(DISK "/init", O_WRONLY), EROFS);
    expect_error("open O_RDWR", open(DISK "/init", O_RDWR), EROFS);
    expect_error("open O_RDONLY | O_TRUNC", open(DISK "/init", O_RDONLY | O_TRUNC), EROFS);
    expect_error("open O_CREAT", open(DISK "/new", O_CREAT | O_WRONLY, 0644), EROFS);
    expect_error("mkdir", mkdir(DISK "/new", 0755), EROFS);
    expect_error("mknod", mknod(DISK "/node", S_IFREG | 0644, 0), EROFS);
    expect_error("symlink", symlink("init", DISK "/link"), EROFS);
    expect_error("link", link(DISK "/init", DISK "/link"), EROFS);
    expect_error("unlink", unlink(DISK "/init"), EROFS);
    expect_error("rmdir", rmdir(DISK "/htree/many"), EROFS);
    expect_error("rename", rename(DISK "/init", DISK "/init2"), EROFS);
    expect_error("chmod", chmod(DISK "/init", 0700), EROFS);
    expect_error("chown", chown(DISK "/init", 1, 1), EROFS);
    expect_error("utimensat", utimensat(AT_FDCWD, DISK "/init", NULL, 0), EROFS);
    expect_error("truncate", truncate(DISK "/init", 0), EROFS);
    expect_error("access W_OK", access(DISK "/init", W_OK), EROFS);
    expect("access R_OK", access(DISK "/init", R_OK) == 0);
    // An existing name is EEXIST first, as Linux checks it before the mount.
    expect_error("mkdir of an existing name", mkdir(DISK "/htree", 0755), EEXIST);
    expect("nothing changed", stat(DISK "/init", &status) == 0 && status.st_mtim.tv_sec == TIME);
}

// A program on the disk runs.
static void check_exec(void) {
    subject = DISK "/bin/hello";
    pid_t child = fork();
    if (child == 0) {
        int null = open("/dev/null", O_WRONLY);
        dup2(null, 1);
        char *argv[] = {"hello", NULL};
        char *envp[] = {NULL};
        execve(DISK "/bin/hello", argv, envp);
        _exit(127);
    }
    int status = -1;
    expect("wait", waitpid(child, &status, 0) == child);
    expect("ran and exited with 0", WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

// The mount is in /proc/mounts as Linux shows it.
static void check_proc_mounts(const char *line) {
    subject = "/proc/mounts";
    size_t length = 0;
    char *mounts = slurp("/proc/mounts", &length);
    expect(line, mounts && memmem(mounts, length, line, strlen(line)) != NULL);
    free(mounts);
}

int main(void) {
    struct stat status, other;
    subject = "setup";
    expect("mkdir " DISK, mkdir(DISK, 0755) == 0);
    expect("mkdir " AGAIN, mkdir(AGAIN, 0755) == 0);

    subject = "mount";
    expect_error("mount the scratch partition", mount("/dev/sdb2", DISK, "ext4", MS_RDONLY, NULL),
                 EINVAL);
    expect_error("mount the whole disk", mount("/dev/sdb", DISK, "ext4", MS_RDONLY, NULL), EINVAL);
    // Only QEMU's own disks may be written (docs/security.md): a writable mount of another
    // disk is EACCES, as Linux answers for a read-only block device.
    expect_error("mount the foreign SATA disk writable", mount("/dev/sdc3", DISK, "ext4", 0, NULL),
                 EACCES);
    expect_error("mount the foreign NVMe disk writable",
                 mount("/dev/nvme1n1p3", DISK, "ext4", 0, NULL), EACCES);
    expect_error("mount it with an unknown option", mount("/dev/sdb3", DISK, "ext4", MS_RDONLY, "bogus"),
                 EINVAL);
    expect_error("mount it as ext2", mount("/dev/sdb3", DISK, "ext2", MS_RDONLY, NULL), EINVAL);
    expect_error("mount it as ext3", mount("/dev/sdb3", DISK, "ext3", MS_RDONLY, NULL), EINVAL);
    expect_error("mount a missing device", mount("/dev/sdz3", DISK, "ext4", MS_RDONLY, NULL),
                 ENOENT);
    expect("nothing mounted yet", stat(DISK, &status) == 0 && stat("/tmp", &other) == 0 &&
                                      status.st_dev == other.st_dev);
    expect("mount it read-only", mount("/dev/sdb3", DISK, "ext4", MS_RDONLY, NULL) == 0);
    check_proc_mounts("/dev/sdb3 " DISK " ext4 ro 0 0\n");
    expect("stat its root", stat(DISK, &status) == 0 && status.st_ino == 2 &&
                                status.st_dev == makedev(8, 19) && S_ISDIR(status.st_mode));

    int compared = compare("");
    subject = "the tree";
    expect("enough files compared", compared > 50);
    check_htree();
    check_read_only();
    check_exec();

    // A second mount of the same disk shows the same inodes.
    subject = AGAIN;
    // One volume per disk, in one mode (Linux's get_tree_bdev): not writable as well.
    expect_error("mount it again writable", mount("/dev/sdb3", AGAIN, "ext4", 0, NULL), EBUSY);
    expect("mount it again", mount("/dev/sdb3", AGAIN, "ext4", MS_RDONLY, NULL) == 0);
    expect("the same inode", stat(DISK "/htree/target", &status) == 0 &&
                                 stat(AGAIN "/htree/target", &other) == 0 &&
                                 status.st_ino == other.st_ino && status.st_dev == other.st_dev);

    // Busy while a file is open or a directory is current.
    subject = "umount2";
    int fd = open(DISK "/init", O_RDONLY);
    expect("open", fd >= 0);
    expect_error("umount2 with a file open", umount2(DISK, 0), EBUSY);
    close(fd);
    expect("chdir into it", chdir(DISK "/htree") == 0);
    expect_error("umount2 with a current directory in it", umount2(DISK, 0), EBUSY);
    expect("chdir out", chdir("/") == 0);
    expect_error("umount2 of a directory in it", umount2(DISK "/htree", 0), EINVAL);
    expect("umount2", umount2(DISK, 0) == 0);
    expect("umount2 the second", umount2(AGAIN, 0) == 0);
    expect("nothing mounted any more", stat(DISK, &status) == 0 && stat("/tmp", &other) == 0 &&
                                           status.st_dev == other.st_dev);
    int count = 0;
    char **left = names(DISK, &count);
    expect("the mount point is empty again", count == 0);
    free_names(left, count);

    // The read-only NVMe disk holds the same filesystem.
    subject = "/dev/nvme1n1p3";
    expect("mount the read-only disk", mount("/dev/nvme1n1p3", DISK, "ext4", MS_RDONLY, NULL) == 0);
    size_t disk_length = 0, memory_length = 0;
    char *disk_bytes = slurp(DISK "/bin/busybox", &disk_length);
    char *memory_bytes = slurp("/bin/busybox", &memory_length);
    expect("busybox from it", disk_bytes && memory_bytes && disk_length == memory_length &&
                                  memcmp(disk_bytes, memory_bytes, disk_length) == 0);
    free(disk_bytes);
    free(memory_bytes);
    expect("stat it", stat(DISK, &status) == 0 && status.st_dev == makedev(259, 7));
    expect("umount2 it", umount2(DISK, 0) == 0);

    // A filesystem marked read-only (the `read-only` feature, xtask/src/written.rs) on a disk
    // that may be written. As on Linux, a writable mount of it as ext4 is read-only instead;
    // ext2 does not know the feature, so not as ext2.
    subject = "/dev/nvme2n2";
    expect_error("mount it writable as ext2", mount("/dev/nvme2n2", DISK, "ext2", 0, NULL),
                 EINVAL);
    expect("mount it writable as ext4", mount("/dev/nvme2n2", DISK, "ext4", 0, NULL) == 0);
    check_proc_mounts("/dev/nvme2n2 " DISK " ext4 ro 0 0\n");
    subject = "/dev/nvme2n2";
    expect_error("create a file", open(DISK "/new", O_CREAT | O_WRONLY, 0644), EROFS);
    expect_error("open a file for writing", open(DISK "/hello.txt", O_WRONLY), EROFS);
    size_t hello_length = 0;
    char *hello = slurp(DISK "/hello.txt", &hello_length);
    expect("read a file", hello && hello_length == 10 && memcmp(hello, "read only\n", 10) == 0);
    free(hello);
    expect("umount2 it", umount2(DISK, 0) == 0);
    expect("mount it read-only as ext2", mount("/dev/nvme2n2", DISK, "ext2", MS_RDONLY, NULL) == 0);
    check_proc_mounts("/dev/nvme2n2 " DISK " ext2 ro 0 0\n");
    subject = "/dev/nvme2n2";
    expect("umount2 it read-only", umount2(DISK, 0) == 0);

    subject = "cleanup";
    expect("rmdir", rmdir(DISK) == 0 && rmdir(AGAIN) == 0);
    if (failures == 0) {
        printf("ext4: all checks passed (%d of them)\n", checks);
    } else {
        printf("ext4: %d of %d checks failed\n", failures, checks);
    }
    return failures != 0;
}
