// SPDX-License-Identifier: MIT OR Apache-2.0
//
// The EROFS filesystem on the disk nvme2n3 (xtask/src/erofs.rs), mounted with mount(2) and
// used through the usual system calls. It is made from the same files as the ext4 partition
// and the initramfs, so every file under the mount must be the one in /. Run by /init as
// root; like /checks/ext4 it checks its own results and ends with "erofs: all checks passed
// (N of them)" (which `cargo xtask test` looks for) or how many failed.
//
// Covered: mount(2) errors (not EROFS, options, a disk that may not be written), a mount
// for writing that is read-only, a second mount, the mount in /proc/mounts, stat(2),
// getdents64(2) through readdir, read(2), mmap(2), pread(2), readlink(2), execve(2) of a program on
// the disk, large directories, hard links, EROFS for every change, fsync(2), EBUSY,
// mount(8) without a type, several processes reading at once from a fresh mount, and
// umount2(2).

#define _GNU_SOURCE
#define NAME "erofs"
#define DEVICE makedev(259, 11)
#include "tree.h"

// Compressed files take less than their length; none takes more than its whole blocks.
static int right_blocks(const struct stat *status, const char *bytes, size_t length) {
    (void)bytes;
    return status->st_blocks * 512 <= (long)(length + 4095) / 4096 * 4096 &&
           (status->st_blocks > 0) == (length > 0);
}

#define READERS 4

// `mount` without a type tries every filesystem in /proc/filesystems until one fits.
static void check_mount_without_type(void) {
    subject = "/bin/mount without -t";
    pid_t child = fork();
    if (child == 0) {
        char *argv[] = {"mount", "-r", "/dev/nvme2n3", DISK, NULL};
        char *envp[] = {NULL};
        execve("/bin/mount", argv, envp);
        _exit(127);
    }
    int status = -1;
    expect("wait", waitpid(child, &status, 0) == child);
    expect("mounted it", WIFEXITED(status) && WEXITSTATUS(status) == 0);
    check_proc_mounts("/dev/nvme2n3 " DISK " erofs ro,relatime 0 0\n");
}

// Several processes compare the same files at once, just after mounting: nothing is cached
// yet, so they read the same inodes and pages at the same time.
static void check_readers(void) {
    subject = "readers";
    fflush(stdout);
    pid_t readers[READERS];
    for (int i = 0; i < READERS; i++) {
        readers[i] = fork();
        if (readers[i] == 0) {
            failures = 0;
            compare("/bin");
            compare("/tests");
            fflush(stdout);
            _exit(failures != 0);
        }
    }
    for (int i = 0; i < READERS; i++) {
        int status = -1;
        expect("wait", readers[i] > 0 && waitpid(readers[i], &status, 0) == readers[i]);
        expect("a reader found every file right", WIFEXITED(status) && WEXITSTATUS(status) == 0);
    }
}

int main(void) {
    struct stat status, other;
    subject = "setup";
    expect("mkdir " DISK, mkdir(DISK, 0755) == 0);
    expect("mkdir " AGAIN, mkdir(AGAIN, 0755) == 0);

    subject = "mount";
    expect_error("mount an ext4 filesystem", mount("/dev/sdb3", DISK, "erofs", MS_RDONLY, NULL),
                 EINVAL);
    expect_error("mount it as ext4", mount("/dev/nvme2n3", DISK, "ext4", MS_RDONLY, NULL), EINVAL);
    expect_error("mount it with an unknown option",
                 mount("/dev/nvme2n3", DISK, "erofs", MS_RDONLY, "bogus"), EINVAL);
    // A disk that may not be written is refused before anything is read from it.
    expect_error("mount the foreign SATA disk writable",
                 mount("/dev/sdc3", DISK, "erofs", 0, NULL), EACCES);
    expect("nothing mounted yet", stat(DISK, &status) == 0 && stat("/tmp", &other) == 0 &&
                                      status.st_dev == other.st_dev);
    // Asked for writing, the mount succeeds and is read-only, as on Linux.
    expect("mount it", mount("/dev/nvme2n3", DISK, "erofs", 0, NULL) == 0);
    check_proc_mounts("/dev/nvme2n3 " DISK " erofs ro,relatime 0 0\n");
    expect("stat its root",
           stat(DISK, &status) == 0 && status.st_dev == DEVICE && S_ISDIR(status.st_mode));

    int compared = compare("");
    subject = "the tree";
    expect("enough files compared", compared > 50);
    check_htree();
    check_read_only();
    check_exec();

    // Reading from the middle, across the end, and past it.
    subject = DISK "/bin/busybox";
    int fd = open(DISK "/bin/busybox", O_RDONLY);
    int original = open("/bin/busybox", O_RDONLY);
    char bytes[5000], expected[5000];
    expect("open and stat", fd >= 0 && original >= 0 && fstat(fd, &status) == 0);
    expect("compressed", status.st_blocks * 512 < status.st_size);
    expect("pread across pages", pread(fd, bytes, 5000, 4000) == 5000 &&
                                     pread(original, expected, 5000, 4000) == 5000 &&
                                     memcmp(bytes, expected, 5000) == 0);
    expect("pread across the end", pread(fd, bytes, 5000, status.st_size - 7) == 7 &&
                                       pread(original, expected, 7, status.st_size - 7) == 7 &&
                                       memcmp(bytes, expected, 7) == 0);
    expect("pread past the end", pread(fd, bytes, 5000, status.st_size + 4096) == 0);
    // Linux's EROFS has no fsync operation, for files or directories.
    expect_error("fsync", fsync(fd), EINVAL);
    close(fd);
    close(original);

    // A second mount: one volume per disk, and it is read-only, so not writable as well
    // (Linux's get_tree_bdev).
    subject = AGAIN;
    expect_error("mount it again writable", mount("/dev/nvme2n3", AGAIN, "erofs", 0, NULL), EBUSY);
    expect("mount it again", mount("/dev/nvme2n3", AGAIN, "erofs", MS_RDONLY, NULL) == 0);
    expect("the same inode", stat(DISK "/htree/target", &status) == 0 &&
                                 stat(AGAIN "/htree/target", &other) == 0 &&
                                 status.st_ino == other.st_ino && status.st_dev == other.st_dev);

    subject = "umount2";
    fd = open(DISK "/init", O_RDONLY);
    expect("open", fd >= 0);
    expect_error("umount2 with a file open", umount2(DISK, 0), EBUSY);
    close(fd);
    expect("umount2", umount2(DISK, 0) == 0);
    expect("umount2 the second", umount2(AGAIN, 0) == 0);
    expect("nothing mounted any more", stat(DISK, &status) == 0 && stat("/tmp", &other) == 0 &&
                                           status.st_dev == other.st_dev);

    check_mount_without_type();
    check_readers();
    subject = "cleanup";
    expect("umount2", umount2(DISK, 0) == 0);
    expect("rmdir", rmdir(DISK) == 0 && rmdir(AGAIN) == 0);
    return finish();
}
