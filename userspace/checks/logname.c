// SPDX-License-Identifier: MIT OR Apache-2.0
//
// A program whose path is made to look like something else in the kernel's log: it holds the end of
// a line and the beginning of one as the kernel writes them, sequences that clear a line of the
// terminal (with ESC, and with the single character that means the same), one character that turns
// the direction of the text around, and a backslash. The program is killed for a bad address,
// which the kernel logs with that path.
//
// Run by /init. What the kernel has made of the path cannot be seen from here: `cargo xtask test`
// looks for it in the log (`FORGED_IN_LOG`). Here only: it ran, and was killed. Not one of
// /tests, as Linux writes other lines.

#include <signal.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

#define FORGED "/tmp/a\n[INFO  cpu0] kernel: a lie\x1b[2K\xc2\x9b" "2K\xe2\x80\xae\\"

int main(int count, char **arguments) {
    (void)arguments;
    if (count > 1) {
        // Not a constant, or the compiler refuses.
        int *volatile nowhere = (int *)8;
        *nowhere = 1;
        return 0;
    }
    if (symlink("/checks/logname", FORGED) != 0) {
        perror("logname: FAILED symlink");
        return 1;
    }
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        execl(FORGED, FORGED, "fault", NULL);
        _exit(1);
    }
    int status = 0;
    waitpid(child, &status, 0);
    unlink(FORGED);
    if (!WIFSIGNALED(status) || WTERMSIG(status) != SIGSEGV) {
        printf("logname: FAILED the program ended with %#x\n", status);
        return 1;
    }
    puts("logname: a program with a forged path was killed");
    return 0;
}
