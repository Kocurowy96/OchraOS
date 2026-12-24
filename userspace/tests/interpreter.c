// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Programs that name an interpreter (PT_INTERP, the dynamic linker of an ELF file): the
// kernel loads both and starts the interpreter. Here this very program is the interpreter of
// small ELF files made on the spot; and the errors of execve(2) when it is not one.

#define _GNU_SOURCE
#include <elf.h>
#include <fcntl.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common.h"

#define ADDRESS 0x10000000UL

struct image {
    Elf64_Ehdr header;
    Elf64_Phdr segments[3];
    char interpreter[128];
};

// Writes an ELF file whose one page of "code" is itself, with this interpreter. `length` is
// what the header says about the name (0: as long as it is).
static void make(const char *name, const char *interpreter, size_t length) {
    struct image image = {0};
    memcpy(image.header.e_ident, ELFMAG "\2\1\1", 7);
    image.header.e_type = ET_EXEC;
    image.header.e_machine = EM_X86_64;
    image.header.e_version = 1;
    image.header.e_entry = ADDRESS + 0x123;
    image.header.e_phoff = offsetof(struct image, segments);
    image.header.e_ehsize = sizeof image.header;
    image.header.e_phentsize = sizeof image.segments[0];
    image.header.e_phnum = 3;
    strcpy(image.interpreter, interpreter);
    size_t at = offsetof(struct image, interpreter);
    image.segments[0] = (Elf64_Phdr){.p_type = PT_PHDR, .p_flags = PF_R, .p_offset = 64,
                                     .p_vaddr = ADDRESS + 64, .p_filesz = 168, .p_memsz = 168};
    image.segments[1] = (Elf64_Phdr){.p_type = PT_INTERP, .p_flags = PF_R, .p_offset = at};
    image.segments[1].p_vaddr = ADDRESS + at;
    image.segments[1].p_filesz = length ? length : strlen(interpreter) + 1;
    image.segments[1].p_memsz = image.segments[1].p_filesz;
    image.segments[2] = (Elf64_Phdr){.p_type = PT_LOAD, .p_flags = PF_R | PF_X,
                                     .p_vaddr = ADDRESS, .p_filesz = sizeof image,
                                     .p_memsz = sizeof image, .p_align = 4096};
    int fd = open(name, O_WRONLY | O_CREAT | O_TRUNC, 0700);
    write(fd, &image, sizeof image);
    close(fd);
}

static void run(const char *what, const char *name) {
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        execl(name, name, "as the interpreter", NULL);
        report(what, -1);
        _exit(1);
    }
    int status;
    waitpid(child, &status, 0);
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 1) {
        report(what, WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status));
    }
}

static void put(const char *name, const char *text, mode_t mode) {
    int fd = open(name, O_WRONLY | O_CREAT | O_TRUNC, 0700);
    write(fd, text, strlen(text));
    fchmod(fd, mode);
    close(fd);
}

// What the kernel tells the interpreter about the program.
static int as_interpreter(char **argv) {
    check("the program's name", strcmp(argv[0], "program") == 0);
    check("AT_ENTRY is the program's", getauxval(AT_ENTRY) == ADDRESS + 0x123);
    check("AT_PHDR too", getauxval(AT_PHDR) == ADDRESS + 64);
    report("AT_PHNUM", getauxval(AT_PHNUM));
    const char *base = (const char *)getauxval(AT_BASE);
    check("AT_BASE is the interpreter's", base != NULL && memcmp(base, ELFMAG, 4) == 0);
    check("which is this code", (uintptr_t)as_interpreter - (uintptr_t)base < 1 << 20);
    check("the program is there", memcmp((const char *)ADDRESS, ELFMAG, 4) == 0);
    char name[256] = "";
    readlink("/proc/self/exe", name, sizeof name - 1);
    check("/proc/self/exe is the program", strstr(name, "/program") != NULL);
    return 7;
}

int main(int argc, char **argv) {
    if (argc > 1) {
        return as_interpreter(argv);
    }
    char self[256] = "", directory[] = "/tmp/interpreter-XXXXXX";
    readlink("/proc/self/exe", self, sizeof self - 1);
    mkdtemp(directory);
    chdir(directory);

    make("program", self, 0);
    run("runs", "program");
    make("program", "./missing", 0);
    run("a missing interpreter", "program");
    make("program", "/tmp", 0);
    run("a directory", "program");
    put("text", "This is certainly not an ELF file, but it is longer than an ELF header is.",
        0700);
    make("program", "./text", 0);
    run("a text", "program");
    put("text", "short", 0700);
    run("a short text", "program");
    put("text", "This is certainly not an ELF file, but it is longer than an ELF header is.",
        0600);
    run("not executable", "program");
    // The kernel does not look for an interpreter's own interpreter.
    make("second", "./missing", 0);
    make("program", "./text", 6);
    run("a name without its end", "program");
    make("program", "./text", 1);
    run("a name of one byte", "program");
    make("program", "./text", 5000);
    run("a name that is too long", "program");
    unlink("program");
    unlink("second");
    unlink("text");
    chdir("/");
    report("rmdir", rmdir(directory));
    return 0;
}
