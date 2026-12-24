# Memory and running out of it

Status: the first part is built (stage 4, step P1a): pages on demand, copy-on-write, and
what happens when memory runs out. The rest of this file, from "Three layers" on, is a plan.

## Pages on demand

`mmap`, `brk` and the stack only note which addresses a program may use, and how (an *area*,
`kernel/src/memory.rs`; Linux's VMA). A page of memory comes with the first touch: the CPU
finds nothing at the address and raises a page fault, and the kernel looks the address up in
the areas, maps a page, and lets the program go on as if nothing had happened.

- Every page is zeroed right before it is mapped, so a program never sees what the frame held
  before. There is one place that maps new pages, and it always does it.
- A fault outside every area is `SIGSEGV` with `SEGV_MAPERR`, one against an area's rights is
  `SEGV_ACCERR`.
- When a syscall copies to or from memory without a page, the copy fails first, the page is
  made the same way, and the copy goes on.
- Programs may reserve far more than there is (`MAP_NORESERVE`, `PROT_NONE`; glibc does for
  every thread). A single writable mapping larger than all of the memory is refused with
  `ENOMEM`, as by Linux's default (`vm.overcommit_memory=0`).

**Copy-on-write:** `fork` copies no memory. Parent and child get the same frames, with the
right to write taken away in both; every frame has a count of its users. Whoever writes first
faults, and gets a copy (or, as the last user, the frame itself). The kernel writes for a
program through the program's own addresses, so its writes take the same way.

Taking a right away has to reach every CPU: each keeps recent translations (the TLB), and one
with the old, writable entry would go on writing to a page that is shared by now. So `fork`,
`mprotect`, `munmap` and `madvise` interrupt every CPU that runs the address space and wait
until it has dropped them (a *TLB shootdown*) before a frame is given to anyone else.

## When memory runs out

A part of the memory is a **reserve**: 1/32 of it, at least 2 and at most 128 MiB (5.5 MiB in
the tests' 256 MiB). Who may take from it (`frames::Reserve`):

| Who | How far |
| --- | --- |
| pages of programs, everything syscalls make the kernel keep | not at all |
| init (process 1), for its pages and for `fork` | half of it |
| the kernel for itself: its own page tables, buffers for disks, small lists a syscall needs while it runs | all of it |

**A syscall that makes the kernel keep more memory** (`fork`, `execve`, `mmap`, `brk`,
`open`, `pipe`, creating files, `mount`…) asks first (`pressure::check`), and fails with
`ENOMEM` before it has allocated anything. It fails a little before the reserve begins (a
quarter of its size): then programs still get pages, and can deal with the error. The data in
pipes counts as the kernel's memory too. The number of processes is limited by the reserve,
8 KiB of it for each (about 700 in the tests); past that, `fork` gives `EAGAIN`, as Linux does.

**A page that a program touches** has no way to fail: there is no call that could return an
error. So the kernel tries, in this order:

1. to get memory back (for now, the free pages of its own heap; clean pages of cached files
   come in step P1b);
2. to wait, up to a second, if another process was just killed for the same reason and its
   memory is not free yet;
3. to kill the process that asked, with `SIGKILL` and a line in the log, in Linux's words:
   `Out of memory: Killed process 68 (/checks/lowmemory), resident 134248 kB`.

That is not always the right one: a small program may touch a page just after a large one took
the last. Choosing the victim (`oom_score_adj`) comes in step P5. What holds already: the
kernel does not panic, and the processes that ask for nothing are left alone.

**Init past its limit.** When init has taken its half of the reserve:

- its syscalls fail with `ENOMEM`, like everyone's;
- a page it touches makes it **wait** until somebody gives memory back; it looks again at
  every timer tick (10 ms). The log says `Out of memory: init waits until some is freed`, once
  for each such wait.

It is not killed, because a system without init cannot go on (it would be a kernel panic, as
on Linux). The other half of the reserve is never init's, so the kernel can still write
files back, and end processes, which is what frees memory. If nothing ever does, init waits
forever: other processes run on, but nobody starts new services or takes in orphans. A process
that touches a page meanwhile is killed, which usually ends the wait. An init that itself
holds all the memory cannot be helped by any of this.

Tests: `cargo xtask test lowmemory` (`userspace/checks/lowmemory.c`: programs that touch
everything, a fork bomb, masses of files, pipes and areas, while the shell has to answer),
`lowmemoryinit` (init at its limit), `release` (the same with the kernel people run), the
kernel's self-test `selftest/cow.rs` (races between CPUs), and `userspace/tests/cow.c` and
`lazy.c`, compared with Linux.

Not yet: page tables that became empty are freed only with the whole address space.

## Three layers

Goal: under memory pressure the system stays responsive, the user decides what to close,
and the kernel's last resort never takes the desktop down.

1. **The kernel's OOM killer:** the last resort, when memory runs out completely. Linux's
   rules and interfaces, since programs use them:
   - `/proc/<pid>/oom_score` and `oom_score_adj` (-1000 to 1000);
   - the process with the highest score (mostly memory used) gets `SIGKILL`;
   - `-1000` protects a process, as for `ochra-init` and the compositor;
   - each kill goes to the log.
2. **`ochra-oomd`:** a service in userspace, as `systemd-oomd`, that acts before the kernel
   has to.
   - It watches memory pressure (PSI, `/proc/pressure/memory` and each cgroup's
     `memory.pressure`): how much of the time tasks wait for memory.
   - First it tells applications to free memory (pressure levels, below).
   - Then it shows the "Force quit" window.
   - It kills by itself only what the configuration allows (for example a build in a
     terminal over its limit), a whole cgroup at a time.
   - Needs from the kernel: PSI and cgroups v2 (stage 5).
3. **The "Force quit" window** (macOS's "Force Quit Applications"):
   - it lists the applications with their memory use and marks those that do not respond;
   - one click ends one;
   - it opens with a keyboard shortcut, or by itself from `ochra-oomd`;
   - the compositor draws it, so it works even when the shell hangs.

## Ideas from macOS

- **Memory compression:** before anything goes to swap, pages nobody used for a while are
  compressed in memory (macOS's compressor; on Linux, zswap and zram). It often halves what
  idle applications take, and it is much faster than a disk.
- **Memory pressure levels for applications:**
  - three levels, normal, warning and critical, sent to the applications (macOS's memory
    pressure notifications), so caches shrink before anyone is killed;
  - on OchraOS they are built from Linux's interfaces (PSI triggers that can be `poll`ed,
    a cgroup's `memory.events`);
  - the Ochra SDK offers them as one simple callback.
- **`MADV_FREE`:** an allocator marks memory it freed as "take it if you need it" instead of
  giving it back at once (Linux has it, and jemalloc and glibc's malloc use it). The kernel
  takes those pages only under pressure; until then, using them again costs nothing.
  Comes with the OOM killer (stage 4, P5).
- **Kernel heap kept apart by type** (as XNU's `kalloc_type`): objects of different types
  never share a slab. A use-after-free then cannot put data the attacker controls where a
  freed object of another type was. The kernel is safe Rust outside `ochra-frame`, so such
  bugs are rare, but this costs little and also covers the `unsafe` code and the drivers.

## When

Proposed, to be settled when each stage is planned:

| Piece | Stage or track |
| --- | --- |
| Pages on demand, the reserve, `ENOMEM` and `SIGKILL` without memory | stage 4, P1a (done) |
| Clean pages of cached files given back | stage 4, P1b |
| OOM killer, `oom_score_adj` | stage 4, P5 |
| PSI, cgroups v2 memory controller | stage 5 (with cgroups v2) |
| `MADV_FREE` | stage 4, P5 |
| `ochra-oomd`, pressure levels, "Force quit" | stages 6–7 (they need the desktop) |
| Memory compression | performance and power track |
| Kernel heap by type | kernel hardening track |
