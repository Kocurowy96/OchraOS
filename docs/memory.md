# Memory and running out of it

Status: plan, nothing of it is built yet. Today a memory allocation that fails gives the
caller `ENOMEM` (or `ENOSPC` on tmpfs), and nothing is ever killed.

Goal: under memory pressure the system stays responsive, the user decides what to close,
and the kernel's last resort never takes the desktop down.

## Three layers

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
  Comes with the rest of `madvise` (stage 4).
- **Kernel heap kept apart by type** (as XNU's `kalloc_type`): objects of different types
  never share a slab. A use-after-free then cannot put data the attacker controls where a
  freed object of another type was. The kernel is safe Rust outside `ochra-frame`, so such
  bugs are rare, but this costs little and also covers the `unsafe` code and the drivers.

## When

Proposed, to be settled when each stage is planned:

| Piece | Stage or track |
| --- | --- |
| OOM killer, `oom_score_adj` | stage 4 (larger programs, threads) |
| PSI, cgroups v2 memory controller | stage 5 (with cgroups v2) |
| `MADV_FREE` | stage 4 (with `madvise`) |
| `ochra-oomd`, pressure levels, "Force quit" | stages 6–7 (they need the desktop) |
| Memory compression | performance and power track |
| Kernel heap by type | kernel hardening track |
