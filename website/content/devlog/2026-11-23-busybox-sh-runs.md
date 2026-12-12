+++
title = "BusyBox sh runs: stage 2 is done"
date = 2026-11-23
description = "Pipes, fork, signals, and tests that compare every program with real Linux."
+++

Stage 2 had one goal: run a real Linux shell. It does. BusyBox's `sh`, a compact shell used on many small Linux systems, is built from source against the musl C library and starts as the first program.

Getting there took the classic toolbox of a Unix: `fork` (copy a process), `execve` (turn it into another program), pipes (connect one program's output to another's input) and signals, the kernel's way of tapping a process on the shoulder: "stop", "a child finished", "you crashed".

**How do we know it is right?** Every small test program runs twice, on OchraOS and on the Linux host. The output and the exit status must be identical, so "looks about right" doesn't count. Then the boot test types `echo shell got $((6 * 7))` into the shell and checks that the answer comes back.

**Do the tests actually test?** After writing a test, we break the kernel on purpose and watch it fail. Turn off the growing of the program stack, and the stack test dies with a segmentation fault, as it should. A check that cannot fail is worth nothing.

**A bug found on the way:** a user program could set one CPU flag (`AC`) that switches off one of the kernel's own protections (SMAP) while it handles an interrupt. The flag is now cleared every time the kernel is entered.

**Not yet:** Ctrl-C does nothing, there is no line editing, and `echo *` finds no files, because the kernel can't list a directory yet. That is stage 3: files and disks.
