# Memory and running out of it

Status: the first part is built (stage 4, steps P1a and P1b): pages on demand, copy-on-write,
files in memory, and what happens when memory runs out. The rest of this file, from "Three
layers" on, is a plan.

## Pages on demand

`mmap`, `brk` and the stack only note which addresses a program may use, and how (an *area*,
`kernel/src/memory/`; Linux's VMA). A page of memory comes with the first touch: the CPU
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

## Files in memory

`mmap` of a file maps the pages of its page cache (`docs/vfs.md`), the same frames that `read`
and `write` use. So all programs that run one binary share its code, and a library is in memory
once. `execve` maps programs this way too, instead of copying them.

- **`MAP_PRIVATE`:** read-only until the program writes; then it gets its own copy, as after
  `fork`. The file never changes.
- **`MAP_SHARED`:** writes go to the file, and everyone sees them. Shared memory without a file
  is a tmpfs file without a name.
- A page past the end of the file is `SIGBUS`, also when the file became shorter meanwhile.

**Who has written?** A program that writes to shared memory tells nobody. So a shared page is
read-only at first although the program may write to it; the first write faults, and the kernel
notes that the page is dirty, gives it blocks on the disk (a full disk is a `SIGBUS` now, not
lost data later) and sets the file's `mtime`. Writing the file back takes the right to write
away again, everywhere, *before* it copies the page: the next write is then noticed too, and
none can fall between the copy and the "clean" mark.

**Finding everyone.** Truncating, writing back and evicting have to reach every program that
maps the file, so the page cache lists its address spaces (Linux's `i_mmap`). `fork` adds the
child after its parent and hands on which round of visits the parent has already had: a child
of a visited parent has nothing left to change, and is skipped. Without that, a round would
never end while programs fork faster than it goes on.

**Locks:** the file's write lock, then a process's memory lock, then the cache's pages. A
process's memory lock is never held while waiting for a disk, because writing back holds the
disk and waits for that lock. A fault that needs the disk therefore takes two steps: it finds
out which page is missing, reads it with no lock held, and looks at everything again.

**A file that runs cannot be written** (`ETXTBSY`), and a file open for writing cannot be run.

**`mremap`** moves page table entries, not data. **`madvise`** knows everything Linux does
except `MADV_FREE` (step P5) and what needs huge or broken pages.

Different from Linux, for now:

- `mremap` moves one mapping per call (Linux 6.17 can move several of the same length);
- `MADV_REMOVE` works only on files in memory (ext4: `EOPNOTSUPP`), and block devices cannot
  be mapped (`ENODEV`);
- a fault brings in one page, never its neighbours.

## Giving cached pages back

A clean page of a file on a disk can be read again, so it is the first thing to go when memory
is short (`kernel/src/vfs/evict.rs`). In this order, 64 frames at a time (`pressure::reclaim`):

1. clean pages that no program maps;
2. clean pages of the disks' own caches (metadata; `Buffers` in `/proc/meminfo`), but not the
   64 used last;
3. what the kernel's heap has left over;
4. clean pages that programs map: they are taken out of every page table first, with a TLB
   shootdown, and go only if nobody has them then. Not below 1/32 of the memory: these are
   mostly the code of running programs, and without a floor all of them would do nothing but
   read it again, while the program that takes all the memory never had to stop.

If that gives nothing, and the caller holds no lock, dirty pages are written back and then go
too (`reclaim_dirty`).

Which page goes is decided by the *clock* algorithm: a hand goes round over all pages; one used
since its last visit stays for another round, one that was not goes. That is close to "used
longest ago" without a list to update at every use.

A dirty page, one that a syscall is copying, and the pages of tmpfs (they *are* the file) never
go. If there is no memory at all for a page that `read` needs, it goes through one frame of the
reserve, one reader at a time, and is not kept: programs can still be read from the disk.

`MemAvailable` counts the free memory above the reserve and what steps 1 and 2 can give.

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
pipes counts as the kernel's memory too. The number of processes and threads together is limited
by the reserve, 8 KiB of it for each (about 700 in the tests); past that, `fork` and `clone` give
`EAGAIN`, as Linux does.

**A page that a program touches** has no way to fail: there is no call that could return an
error. So the kernel tries, in this order:

1. to get memory back: cached pages, written back first if need be (above);
2. to wait, up to a second, if another process was just killed for the same reason and its
   memory is not free yet;
3. to kill the process that asked, with `SIGKILL` and a line in the log, in Linux's words:
   `Out of memory: Killed process 68 (/checks/lowmemory), resident 134248 kB`.

That is not always the right one: a small program may touch a page just after a large one took
the last. After a `fork` that is easy to overlook: the first write to each shared page needs a
new one. (`lowmemory` itself was killed so now and then, until it began to make its
pages its own before it starts the program that takes all the memory.) Choosing the victim (`oom_score_adj`) comes in step P5. What holds already: the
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
kernel's self-tests `selftest/cow.rs` and `selftest/mapped.rs` (step by step, and races between
CPUs: fork, writing back, evicting and truncating against programs that write all the time),
and `userspace/tests/` `cow.c`, `lazy.c`, `mapfile.c`, `mremap.c`, `madvise.c` and `busy.c`,
compared with Linux. `/checks/ext4`, `/checks/erofs` and `/checks/write` also read and write
through mappings.

Not yet: page tables that became empty are freed only with the whole address space.

## What a user may keep in pipes and sockets

What waits in a pipe is in the kernel's memory. It is in no program's `resident`, so nobody would
be killed for it, and a page that somebody touches ends the wrong one. Until 2027-01-01 there was
no limit: one program without any rights filled all of the tests' memory (147856 of 147856 KiB),
and another user's program got none. Now there are two limits for each user
(`kernel/src/quota.rs`), in Linux's files:

| `/proc/sys/fs/` | At first | Above it |
| --- | --- | --- |
| `pipe-user-pages-soft` | 64 MiB as on Linux, but at most 1/8 of the memory | new pipes hold 8 KiB and not 64, and none can be made larger (`EPERM`); only 8 KiB or one message wait at each end of a socket |
| `pipe-user-pages-hard` | 256 MiB, but at most 1/4 of the memory (**Linux: none**) | no new pipes: `ENFILE`, and `ENOMEM` for a FIFO; no new sockets (`ENFILE`), and nothing more goes into those there are (`ENOBUFS`) |

Sockets are in the same count, which Linux does not do; `docs/sockets.md` has what is different for
them. The rest here is about pipes.

Nothing that works stops working at the soft limit, it only gets slower. A small pipe still takes
writes of up to `PIPE_BUF` bytes in one piece, and `poll` and `epoll` say of it what a write will
do. A shell's pipelines took 94 ms instead of 81.

- **Who it counts for:** the real user of the program that makes the pipe, for as long as the pipe
  is there. After `fork` it is still one pipe, and counts once, until the last one closes it.
  After `setuid` it still counts for the user of before, and new ones for the new user. A
  set-user-ID program counts for the user who has started it.
- **What counts:** the pages that a pipe can hold at most, full or not, as on Linux. Here that is
  one more than its size, as the bytes may begin in the middle of a page. So the limit is what is
  really used, and not only about.
- **Root has no limits.** It is asked when the pipe is made. What root has made and given away
  stays large, but the user cannot make it larger.
- **0 switches a limit off**, as on Linux. There `pipe-user-pages-hard` is 0 at first; here it is
  on from the start, and root can switch it off or change it at any time. What is there already
  stays.

At the hard limit a program gets errors that it may not expect, and the reason may be another
program of the same user. So the log names the one that has the most, counting each pipe and each
pair once (in one line):

```
user 1000 is at the limit for pipes and sockets, 262144 kB:
    /bin/example has the most, 251904 kB (process 812)
```

At most once a minute for each user, or a program that tries again and again would fill the log.
The name is the path of the program, so the user chooses it: control characters are written as
`\n` or `\u{1b}`, and cannot begin a line that looks like the kernel's.

### The most that a user can take

The soft limit alone stops nobody. Above it each pipe still takes 3 pages, a program can have 4096
descriptors (1024 at first; the writing end can be closed, and the data stays), and there are many
programs:

| | the tests' machine, 158 MiB | 16 GiB |
| --- | --- | --- |
| soft limit | 19.9 MiB | 64 MiB |
| most processes (`pressure::process_limit`) | about 630 | 16384 |
| soft limit, and 12 KiB for each of their 4096 descriptors | 29 GiB, so **all of it** | 767 GiB, so **all of it** |
| the same with sockets, each with one message of 208 KiB | 0.5 TiB | 13 TiB |
| with the hard limit | **39.7 MiB** | **256 MiB** |

That is why there is a hard limit at first, unlike on Linux. The records of the pipes come on top,
about 1 KiB for each, which has at least 12 KiB in the count. Each user has limits of their own;
only root can make users.

**Not limited by this:** what else a program makes the kernel keep, such as the records of open
files (about 1 KiB for each descriptor). Linux has `file-max` for it, and OchraOS nothing yet.

When a program is killed for want of memory, the log also says which user has the most in pipes.
Who of them is to go is decided with the OOM killer (step P5): a pipe may belong to several
programs, and the one who filled it may be gone.

Tests: `userspace/tests/pipe_limit_root.c` (its expected output comes from Linux),
`userspace/checks/lowmemory.c` (one program and 40 of one user, and the neighbour who wants 16
MiB; pipelines of a shell above both limits; the line in the log; 0 for no limit),
`kernel/src/selftest/quota.rs`.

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
| Files in memory, clean pages of cached files given back | stage 4, P1b (done) |
| OOM killer, `oom_score_adj` | stage 4, P5 |
| PSI, cgroups v2 memory controller | stage 5 (with cgroups v2) |
| `MADV_FREE` | stage 4, P5 |
| `ochra-oomd`, pressure levels, "Force quit" | stages 6–7 (they need the desktop) |
| Memory compression | performance and power track |
| Kernel heap by type | kernel hardening track |
