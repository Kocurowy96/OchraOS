// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Who a process is (man 7 credentials): setuid(2), setgid(2), setreuid(2), setregid(2),
// setresuid(2), setresgid(2), getresuid(2), getresgid(2), setgroups(2), getgroups(2); and
// what the IDs decide: file access by the effective IDs, access(2) by the real ones
// (faccessat(2) with AT_EACCESS by the effective ones), the owner of a new file, who may
// send whom a signal with kill(2), and the saved IDs after execve(2).
//
// Must start as root (the "_root" in the name): on the host, `cargo xtask` compares with
// credentials_root.expected, which CI checks against the host Linux run under sudo. Each
// change of IDs happens in a child process, so the next part starts as root again. The IDs
// used (4001…, 4101…) belong to nobody; files are made only in a new directory under /tmp.

#define _GNU_SOURCE
#include <fcntl.h>
#include <grp.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

static void user_ids(void) {
    uid_t real = 1, effective = 1, saved = 1;
    if (getresuid(&real, &effective, &saved) != 0) {
        printf("getresuid failed\n");
    }
    printf("  user IDs: %u %u %u\n", real, effective, saved);
    fflush(stdout);
}

static void group_ids(void) {
    gid_t real = 1, effective = 1, saved = 1;
    if (getresgid(&real, &effective, &saved) != 0) {
        printf("getresgid failed\n");
    }
    printf("  group IDs: %u %u %u\n", real, effective, saved);
    fflush(stdout);
}

// Runs `body` in a child process and reports how the child ended.
static void in_child(const char *title, void (*body)(void)) {
    printf("%s\n", title);
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        body();
        fflush(stdout);
        _exit(0);
    }
    int status = 0;
    waitpid(child, &status, 0);
    if (WIFEXITED(status)) {
        printf("  (child exited with %d)\n", WEXITSTATUS(status));
    } else {
        printf("  (child killed by signal %d)\n", WTERMSIG(status));
    }
    fflush(stdout);
}

// Unprivileged changes of the user IDs; then what they mean for files and signals.
static void dropped_user(void) {
    report("setresuid 4001 4002 4003", setresuid(4001, 4002, 4003));
    user_ids();
    report("setuid to the saved ID", setuid(4003));
    user_ids();
    report("setuid to an ID it does not hold", setuid(5));
    report("setuid -1", setuid((uid_t)-1));
    report("setreuid effective to the real ID", setreuid((uid_t)-1, 4001));
    user_ids();
    report("setreuid real to the saved ID", setreuid(4003, (uid_t)-1));
    report("setreuid effective to the saved ID", setreuid((uid_t)-1, 4003));
    user_ids();
    report("setresuid saved to the real ID", setresuid((uid_t)-1, (uid_t)-1, 4001));
    user_ids();
    report("setresuid real to an ID it does not hold", setresuid(7, (uid_t)-1, (uid_t)-1));
    report("setgroups without the privilege", setgroups(0, NULL));
    report("setgid without the privilege", setgid(7));
    report("setgid to its own real group", setgid(0));

    // Real user 4001, effective 4003. "mine" belongs to 4001, readable by its owner only.
    report("open root's file", open("secret", O_RDONLY));
    report("open the real user's file", open("mine", O_RDONLY));
    report("access the real user's file", access("mine", R_OK));
    report("faccessat it with AT_EACCESS", faccessat(AT_FDCWD, "mine", R_OK, AT_EACCESS));
    int fd = open("made", O_WRONLY | O_CREAT | O_EXCL, 0600);
    check("create a file", fd >= 0);
    close(fd);
    struct stat info;
    report("stat it", stat("made", &info));
    printf("  its owner: %u, group %u\n", info.st_uid, info.st_gid);
    fflush(stdout);

    // Signals: the parent is root's; a grandchild has the same IDs as this process.
    report("kill the root parent with 0", kill(getppid(), 0));
    report("kill it with SIGCONT, in the same session", kill(getppid(), SIGCONT));
    report("kill itself with 0", kill(getpid(), 0));
    report("kill its group with 0", kill(0, 0));
    report("kill everyone it may with 0", kill(-1, 0));
    pid_t grandchild = fork();
    if (grandchild == 0) {
        for (;;) {
            pause();
        }
    }
    report("kill a process of its own user", kill(grandchild, SIGKILL));
    int status = 0;
    waitpid(grandchild, &status, 0);
    printf("  that process: killed by signal %d\n", WIFSIGNALED(status) ? WTERMSIG(status) : -1);
}

// The same rules for groups, once the user is not root any more.
static void dropped_group(void) {
    report("setresgid 4101 4102 4103", setresgid(4101, 4102, 4103));
    group_ids();
    report("setresuid 4001 4001 4001", setresuid(4001, 4001, 4001));
    report("setgid to the saved group", setgid(4103));
    group_ids();
    report("setgid to a group it does not hold", setgid(5));
    report("setregid effective to the real group", setregid((gid_t)-1, 4101));
    group_ids();
    report("setregid real to the saved group", setregid(4103, (gid_t)-1));
    report("setresgid saved to the real group", setresgid((gid_t)-1, (gid_t)-1, 4101));
    group_ids();
    report("setresgid real to a group it does not hold", setresgid(9, (gid_t)-1, (gid_t)-1));
    report("setgid -1", setgid((gid_t)-1));
    report("setresuid back to root", setresuid(0, 0, 0));
}

// Root's setuid sets all three IDs: no way back.
static void root_setuid(void) {
    report("setuid 4001", setuid(4001));
    user_ids();
    report("setuid 0", setuid(0));
    report("setreuid effective to 0", setreuid((uid_t)-1, 0));
}

// seteuid keeps root as the saved ID, so root comes back.
static void effective_only(void) {
    report("seteuid 4001", seteuid(4001));
    user_ids();
    report("open root's file", open("secret", O_RDONLY));
    report("access it (the real user is root)", access("secret", R_OK));
    report("seteuid 0", seteuid(0));
    user_ids();
    int fd = open("secret", O_RDONLY);
    check("open root's file again", fd >= 0);
    close(fd);
    report("setreuid effective to 4001", setreuid((uid_t)-1, 4001));
    user_ids();
    report("setreuid effective back to 0", setreuid((uid_t)-1, 0));
    user_ids();
}

// execve copies the effective IDs to the saved ones.
static void exec_saved(void) {
    report("setresuid 0 0 4001", setresuid(0, 0, 4001));
    report("setresgid 0 0 4101", setresgid(0, 0, 4101));
    fflush(stdout);
    char *arguments[] = {"credentials_root", "after-exec", NULL};
    char *environment[] = {NULL};
    execve("/proc/self/exe", arguments, environment);
    report("execve", -1);
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "after-exec") == 0) {
        printf("  after execve:\n");
        user_ids();
        group_ids();
        return 0;
    }

    printf("as started:\n");
    user_ids();
    group_ids();

    // Supplementary groups (their list as started differs between systems: not printed).
    gid_t groups[4] = {30, 10, 20, 0};
    report("setgroups 30 10 20", setgroups(3, groups));
    report("getgroups 0", getgroups(0, NULL));
    memset(groups, 0, sizeof groups);
    report("getgroups 3", getgroups(3, groups));
    printf("  groups: %u %u %u (sorted)\n", groups[0], groups[1], groups[2]);
    report("getgroups 2", getgroups(2, groups));
    report("getgroups -1", getgroups(-1, groups));
    report("setgroups 65537", setgroups(65537, groups));
    report("setgroups from a bad address", setgroups(2, (gid_t *)8));
    gid_t twice[2] = {5, 5};
    report("setgroups 5 5", setgroups(2, twice));
    report("getgroups 0 again", getgroups(0, NULL));
    report("setgroups none", setgroups(0, NULL));
    report("getgroups 0 at last", getgroups(0, NULL));

    char directory[] = "/tmp/ochra-credentials-XXXXXX";
    check("mkdtemp", mkdtemp(directory) != NULL);
    report("let everyone write in it", chmod(directory, 0777));
    report("chdir into it", chdir(directory));
    int fd = open("secret", O_WRONLY | O_CREAT | O_EXCL, 0600);
    check("create secret", fd >= 0);
    close(fd);
    report("chmod secret 0600", chmod("secret", 0600));
    fd = open("mine", O_WRONLY | O_CREAT | O_EXCL, 0400);
    check("create mine", fd >= 0);
    close(fd);
    report("chown mine to 4001", chown("mine", 4001, (gid_t)-1));
    report("chmod mine 0400", chmod("mine", 0400));

    in_child("dropping the user:", dropped_user);
    in_child("dropping the group:", dropped_group);
    in_child("setuid as root:", root_setuid);
    in_child("seteuid and back:", effective_only);
    in_child("execve:", exec_saved);

    report("unlink secret", unlink("secret"));
    report("unlink mine", unlink("mine"));
    report("unlink made", unlink("made"));
    report("chdir /", chdir("/"));
    report("rmdir the directory", rmdir(directory));
    return 0;
}
