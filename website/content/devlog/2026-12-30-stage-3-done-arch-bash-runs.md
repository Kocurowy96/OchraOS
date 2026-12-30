+++
title = "Stage 3 is done, and Arch Linux's bash runs"
date = 2026-12-30
description = "Disks you can boot from, memory handed out by the page, and a boot test that failed only on Intel Xeon 6 machines."
+++

Stage 3 is finished (tag `stage-3`). OchraOS now boots from an ext4 partition on a virtual disk, writes ext2 and ext4, and reads EROFS, a compressed read-only format, including its LZ4 compression. The filesystem code lives in crates of its own, with no `unsafe` and no panics, and is fuzzed on the host. After each write test the disk is checked by `e2fsck` and `debugfs` from e2fsprogs, so the judge is not our own code.

Stage 4 has begun, and it is about running the programs of a real distribution.

**Memory by the page.** A program now gets memory only when it touches it, and `fork` copies a page only when someone writes to it. When memory runs out, a syscall answers `ENOMEM`, or the one program whose page cannot be had is killed. The kernel is meant not to panic in that situation, and tests that use up memory in every way we could think of check it.

**Arch Linux's bash and coreutils.** The test disk holds 48 packages from one fixed day of the Arch Linux Archive. Their PGP signatures are checked when the list is made, and their SHA-256 at every build. Eleven scripts use bash and every program of coreutils but one, once in OchraOS and once on the host in a container, and all eleven print the same.

**Do the tests find bugs?** We put eight bugs into the futex code, one at a time. Four were found at once. Four were not, so we wrote new tests, and three of those four are now caught. The last one has a window of a few nanoseconds, and no test can see it unless we widen the window on purpose, so that code has to be right by its reasoning.

**A test that failed only on Intel Xeon 6.** The `smep` test failed in CI now and then, but never on our AMD laptop. We ran a probe on CI's machines. On the 6 machines with Intel Xeon 6 processors (6973P-C and 6975P-C) the kernel sometimes got a "page not present" fault when it called a page it had mapped a moment before; in the first run the unchanged test failed in 40 of 41 boots there. On the 12 AMD EPYC machines it never happened. Reading and writing such a page was always fine, so only fetching instructions seems to be affected. Our explanation is that the processor looks the page up ahead of time, before the new entry is visible to it. That is our conclusion from the measurements: we found no sentence in Intel's manual that says it. A program that hits the fault simply tries again, so the kernel stays as it was, and the test now runs `invlpg` before the call.

**Threads.** Programs can now start threads. In our test scripts, Python's threads and Arch's `sort --parallel` give the same results as on Linux.

Next: `epoll` and the rest of what python needs.
