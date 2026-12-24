// SPDX-License-Identifier: MIT OR Apache-2.0
//
// mount(2) and umount2(2): the errors, in the order Linux checks them; a tmpfs mounted with
// options, in use (EBUSY), unmounted lazily (MNT_DETACH) and by expiry (MNT_EXPIRE); a
// read-only tmpfs refusing every change with EROFS; unmounting right after the last program on
// it has ended; and a user who is not root.
//
// Must start as root (the "_root" in the name): on the host, `cargo xtask` compares with
// mount_root.expected, which CI checks against the host Linux run under sudo. Everything is
// mounted only below a new directory under /tmp, and unmounted again.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

static char directory[] = "/tmp/mount-XXXXXX";
static char target[64];
static char file[64];
static char inside[80];

static dev_t device_of(const char *path) {
    struct stat status;
    if (stat(path, &status) != 0) {
        return (dev_t)-1;
    }
    return status.st_dev;
}

static void errors(void) {
    report("unknown type", mount("none", target, "nosuchfs", 0, NULL));
    report("missing target", mount("none", "/tmp/no-such-mount-target", "tmpfs", 0, NULL));
    report("no type", mount("none", target, NULL, 0, NULL));
    report("ext4 from a character device", mount("/dev/null", target, "ext4", MS_RDONLY, NULL));
    report("ext4 from a missing device",
           mount("/tmp/no-such-device", target, "ext4", MS_RDONLY, NULL));
    report("ext4 without a source", mount(NULL, target, "ext4", MS_RDONLY, NULL));
    report("tmpfs on a file", mount("test", file, "tmpfs", 0, NULL));
    report("tmpfs with an unknown option", mount("test", target, "tmpfs", 0, "bogus=1"));
    report("umount2 of a missing path", umount2("/tmp/no-such-mount-target", 0));
    report("umount2 of a directory that is no mount", umount2(directory, 0));
    report("umount2 with unknown flags", umount2(target, 0x100));
}

static void busy_and_expiry(void) {
    dev_t parent = device_of(directory);
    report("mount tmpfs mode=0700", mount("test", target, "tmpfs", 0, "mode=0700"));
    struct stat status;
    report("stat", stat(target, &status));
    printf("  mode %o\n", status.st_mode & 07777);
    check("  a device of its own", status.st_dev != parent);
    int fd = open(inside, O_CREAT | O_WRONLY, 0600);
    check("open a file in it", fd >= 0);
    report("umount2 while a file is open", umount2(target, 0));
    report("umount2 MNT_EXPIRE | MNT_DETACH", umount2(target, MNT_EXPIRE | MNT_DETACH));
    close(fd);
    report("umount2 MNT_EXPIRE", umount2(target, MNT_EXPIRE));
    report("umount2 MNT_EXPIRE again", umount2(target, MNT_EXPIRE));
    check("back on the parent's device", device_of(target) == parent);
    report("mount with the old magic flags", mount("test", target, "tmpfs", 0xc0ed0000, NULL));
    report("umount2", umount2(target, 0));
}

static void lazy(void) {
    dev_t parent = device_of(directory);
    report("mount tmpfs", mount("test", target, "tmpfs", 0, NULL));
    int fd = open(inside, O_CREAT | O_RDWR, 0600);
    check("open a file in it", fd >= 0);
    report("umount2 MNT_DETACH while it is open", umount2(target, MNT_DETACH));
    check("gone from the tree", device_of(target) == parent);
    report("write to the open file", write(fd, "ochra", 5));
    struct stat status;
    report("fstat", fstat(fd, &status));
    printf("  size %ld\n", (long)status.st_size);
    close(fd);
}

static void read_only(void) {
    report("mount tmpfs read-only", mount("test", target, "tmpfs", MS_RDONLY, NULL));
    report("create a file", open(inside, O_CREAT | O_WRONLY, 0600));
    char subdirectory[96];
    snprintf(subdirectory, sizeof subdirectory, "%s/sub", target);
    report("mkdir", mkdir(subdirectory, 0700));
    report("access W_OK", access(target, W_OK));
    report("access R_OK", access(target, R_OK));
    report("chmod", chmod(target, 0755));
    report("umount2", umount2(target, 0));
}

static void not_root(void) {
    printf("as user 65534:\n");
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        if (setuid(65534) != 0) {
            printf("  setuid failed\n");
        }
        report("  mount", mount("test", "/tmp", "tmpfs", 0, NULL));
        report("  umount2", umount2("/tmp", 0));
        fflush(stdout);
        _exit(0);
    }
    int status = 0;
    waitpid(child, &status, 0);
    printf("  (child exited with %d)\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);
}

static void copy_this_program(const char *to) {
    char bytes[4096];
    ssize_t count;
    int from = open("/proc/self/exe", O_RDONLY);
    int fd = open(to, O_CREAT | O_WRONLY, 0700);
    while ((count = read(from, bytes, sizeof bytes)) > 0) {
        write(fd, bytes, (size_t)count);
    }
    close(from);
    close(fd);
}

// Whoever has waited for a program can unmount the filesystem it came from at once, even if the
// program's current directory and its root were there too. Many times, as a kernel that lets go
// of them a little too late is only sometimes caught.
static void after_exit(void) {
    enum { ROUNDS = 200 };
    int ran = 0, unmounted = 0;
    for (int round = 0; round < ROUNDS; round++) {
        mount("test", target, "tmpfs", 0, NULL);
        copy_this_program(inside);
        pid_t child = fork();
        if (child == 0) {
            chdir(target);
            if (round % 2 == 1) {
                chroot(".");
            }
            execl("./inside", "inside", "child", NULL);
            _exit(127);
        }
        int status = -1;
        waitpid(child, &status, 0);
        ran += status == 0;
        // Later rounds need the place, so it goes in any case.
        if (umount2(target, 0) == 0) {
            unmounted++;
        } else {
            umount2(target, MNT_DETACH);
        }
    }
    report("programs that ran", ran);
    report("unmounted right after", unmounted);
}

int main(int argc, char **argv) {
    (void)argv;
    if (argc > 1) {
        return 0;
    }
    check("mkdtemp", mkdtemp(directory) != NULL);
    snprintf(target, sizeof target, "%s/target", directory);
    snprintf(file, sizeof file, "%s/file", directory);
    snprintf(inside, sizeof inside, "%s/inside", target);
    report("mkdir target", mkdir(target, 0755));
    int fd = open(file, O_CREAT | O_WRONLY, 0600);
    check("create a file", fd >= 0);
    close(fd);

    errors();
    busy_and_expiry();
    lazy();
    read_only();
    after_exit();
    not_root();

    report("unlink", unlink(file));
    report("rmdir target", rmdir(target));
    report("rmdir", rmdir(directory));
    return 0;
}
