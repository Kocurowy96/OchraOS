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
// in /proc/mounts, stat(2), getdents64(2) through readdir, read(2), mmap(2), readlink(2), execve(2)
// of a program on the disk, the directories with an index (htree/), EROFS for every
// change, EBUSY, a second mount of the same disk, the read-only NVMe disk, a filesystem
// marked read-only (on nvme2n2), and umount2(2).

#define _GNU_SOURCE
#define NAME "ext4"
#define DEVICE makedev(8, 19)
#include "tree.h"

// Exactly the blocks that hold something: mkfs.ext4 leaves out those with only zeros, so the
// file has a hole there. A large file has one more, with the list of the others.
static int right_blocks(const struct stat *status, const char *bytes, size_t length) {
    long full = 0;
    for (size_t start = 0; start < length; start += 4096) {
        size_t end = start + 4096 < length ? start + 4096 : length;
        size_t at = start;
        while (at < end && bytes[at] == 0) {
            at++;
        }
        full += at < end;
    }
    return status->st_blocks == full * 8 || status->st_blocks == (full + 1) * 8;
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
    check_proc_mounts("/dev/sdb3 " DISK " ext4 ro,relatime 0 0\n");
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
    // Mounted already, and still EACCES before EBUSY: Linux opens the device first.
    expect_error("mount it again writable", mount("/dev/nvme1n1p3", AGAIN, "ext4", 0, NULL),
                 EACCES);
    expect("umount2 it", umount2(DISK, 0) == 0);

    // A filesystem marked read-only (the `read-only` feature, xtask/src/written.rs) on a disk
    // that may be written. As on Linux, a writable mount of it as ext4 is read-only instead;
    // ext2 does not know the feature, so not as ext2.
    subject = "/dev/nvme2n2";
    expect_error("mount it writable as ext2", mount("/dev/nvme2n2", DISK, "ext2", 0, NULL),
                 EINVAL);
    expect("mount it writable as ext4", mount("/dev/nvme2n2", DISK, "ext4", 0, NULL) == 0);
    check_proc_mounts("/dev/nvme2n2 " DISK " ext4 ro,relatime 0 0\n");
    subject = "/dev/nvme2n2";
    expect_error("create a file", open(DISK "/new", O_CREAT | O_WRONLY, 0644), EROFS);
    expect_error("open a file for writing", open(DISK "/hello.txt", O_WRONLY), EROFS);
    size_t hello_length = 0;
    char *hello = slurp(DISK "/hello.txt", &hello_length);
    expect("read a file", hello && hello_length == 10 && memcmp(hello, "read only\n", 10) == 0);
    free(hello);
    expect("umount2 it", umount2(DISK, 0) == 0);
    expect("mount it read-only as ext2", mount("/dev/nvme2n2", DISK, "ext2", MS_RDONLY, NULL) == 0);
    check_proc_mounts("/dev/nvme2n2 " DISK " ext2 ro,relatime 0 0\n");
    subject = "/dev/nvme2n2";
    expect("umount2 it read-only", umount2(DISK, 0) == 0);

    subject = "cleanup";
    expect("rmdir", rmdir(DISK) == 0 && rmdir(AGAIN) == 0);
    return finish();
}
