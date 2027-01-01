# Changelog

What changed in OchraOS, written for people who use it rather than for developers. The
technical details are in the commit history, `docs/decisions.md` and the journal.

- Newest changes first. Each change is filed under one of: **Added** (something new you can
  use), **Changed**, **Fixed** (a bug you could have run into), **Security** (anything that
  affects how safe the system is; a fixed vulnerability is named with its CVE ID and
  advisory once it has one), **Removed**.
- Changes that are not released yet go under **Unreleased**. There are no releases yet: until
  the first one, the history is grouped by development stage (`docs/roadmap.md`), each ending
  at its Git tag. Releases will be named as in `docs/releases.md` (`2027.1.3`…).
- A change that makes no difference to someone using the system (a refactoring, a test, a
  build script) is not listed.

## Unreleased

Stage 4, full userspace (in progress).

### Added

- Programs can map files into memory (`mmap`), privately or shared with other programs, make
  such mappings longer, shorter or move them (`mremap`), write them to the disk (`msync`), and
  use the hints of `madvise`, all but `MADV_FREE`.
- Programs of Linux distributions that use shared libraries run: bash and coreutils of Arch
  Linux give the same results as on Linux.
- Programs can have several threads, which run on several CPUs at once: those of C libraries
  (`pthread`), and python's. `sort` uses them for large files.
- Programs that wait for many things at once, such as servers and event loops, can use `epoll`,
  `eventfd` and `timerfd`. With `pidfd` they can wait for the end of other programs in the same way,
  and send them signals that never reach the wrong one.
- Programs can talk to each other through pairs of sockets (`socketpair`).
- Starting a program from a large one is fast (`vfork`, `posix_spawn`): nothing is copied.
- `statx`, `statfs`, `fallocate`, `copy_file_range`, `sendfile`, named pipes (`mkfifo`),
  `chroot`, `O_PATH`, and paths like `/dev/fd/63` and `/proc/self/fd/0`.
- Timers (`alarm`, `setitimer`, `timer_create`), resource limits (`ulimit`), CPU time of
  programs (`time`, `getrusage`), signal handlers on a stack of their own (`sigaltstack`).
- The machine's name can be set (`hostname`).
- The numbers of processes are used again, as on Linux, up to `/proc/sys/kernel/pid_max`.
- `debug` on the kernel's command line shows its detailed messages, as on Linux.

### Changed

- Programs take memory only for what they use: a page comes when it is first touched, and
  starting a program from another one (`fork`) no longer copies all of its memory.
- Programs that run from the same file share its code in memory. A running program's file
  cannot be written to ("Text file busy"), as on Linux.
- Files that were read stay in memory only as long as there is room: when a program needs the
  memory, they go first. `free` shows how much of them there is.
- When memory runs out, the program that asks for more gets an error, or is ended if there is
  no other way (a line in the log says which one). The system goes on, and a shell still
  answers beside a fork bomb.

### Fixed

- A program that was stopped and continued at nearly the same moment could stay stopped.
- A filesystem could be "busy" for a moment after the last program from it had ended, so
  `umount` right after it sometimes failed.
- `du` and `ls -s` showed numbers made from the length of files, not the room they take.
- After a program changed its user, that user could read its private files in `/proc`.
- `pread` and `pwrite` on `/dev/zero`, `/dev/null`, `/dev/full` and `/dev/urandom` failed.
- Keys typed on the serial console got no answer while a lot of output was coming.

### Security

- The inode number of a pipe was an address in the kernel's memory. Every program could read it
  with `fstat` or in `/proc/<pid>/fd`, which is a help for an attack on the kernel.
- One program could fill all the memory with pipes that nobody reads, and nothing was left for the
  programs of others. Now a user has a limit for it, as on Linux (`pipe-user-pages-soft` and
  `pipe-user-pages-hard` in `/proc/sys/fs`), and the second one is on from the start. The log says
  which program has the most.
- A program could add lines to the kernel's log that looked like the kernel's own, or hide some of
  it, with special characters in its path. They are shown as text now, such as `\n`. Nor can a
  program's name add lines to `/proc/<pid>/status` any more.

## Stage 3: files and disks — 2026-12-23

Tag `stage-3`.

### Added

- OchraOS boots from an ext4 partition: without an initramfs, the kernel mounts the disk
  given by `root=` (`root=PARTUUID=…`, `root=/dev/nvme0n1p3` and Linux's other forms; `ro`
  or `rw`) and starts `/sbin/init` from it, or the program `init=` names. A wrong `root=`
  shows Linux's error messages and the list of every partition with its PARTUUID.
  `cargo xtask run --root` tries it in QEMU, and the README shows it as an animation.
- EROFS filesystems (the read-only format Linux distributions use for system images) can be
  mounted and read, and OchraOS boots from one. Files in them can be compressed with LZ4;
  images with another compression are refused with a message.
- Disks with ext2, ext3 or ext4 filesystems can be mounted with `mount` and read: files,
  directories (also very large ones with an index), symbolic links and programs on them.
  They can also be mounted for writing (only the QEMU emulator's disks, as with every
  write to a disk): files and directories can be created, written, renamed and removed,
  and changes reach the disk within 5 seconds, or at once with `sync`. A filesystem marked
  read-only, or with a feature OchraOS cannot write yet, is never written. Damaged
  filesystems give an error message instead of a crash; the code that reads them is fuzzed
  for exactly that.
- `mount` and `umount` work for disks, tmpfs, `/proc` and `/sys`, including lazy
  (`umount -l`) unmounts and the usual "target is busy" refusal.
- SATA disks (AHCI controllers) are found, read and written like NVMe disks, and appear as
  `/dev/sda`, `/dev/sda1`… with Linux's names and numbers. As with NVMe, only the QEMU
  emulator's disks are ever written.
- Disks larger than 2 TiB are read at the right place (tested with a 2 TiB disk on NVMe
  and SATA).
- Programs can switch to another user or group (`su`-style tools, services that drop
  root), with the same rules as on Linux.
- OchraOS writes to disks, and keeps recently used parts of them in memory so they are read
  only once. Changes reach the disk within 5 seconds, or at once with `sync` or `fsync`.
- Disks and partitions appear in `/dev` (`/dev/nvme0n1`, `/dev/nvme0n1p1`…) and can be read
  and written with ordinary tools such as `dd`; `/proc/partitions` lists them.
- Disks tell the system when they have finished (interrupts) instead of being asked again
  and again, and keys typed on the serial console arrive the same way.
- OchraOS finds NVMe disks and reads them, including their GPT partition table. If the main
  copy of the table is damaged, it uses the backup copy at the end of the disk, as Linux
  does.
- The hardware description from the firmware (ACPI tables) and the PCI devices are read at
  boot and listed in the log.
- Terminals work as on Linux: line editing, Ctrl+C, Ctrl+Z, `jobs` and `fg` in the shell,
  and pseudo-terminals (`/dev/ptmx`) for terminal programs.
- `/proc/cmdline` shows the options the kernel was started with.
- A first `/proc` and `/sys`, with basic information about processes and the system.
- Files and folders in memory: create, write, rename and delete them, list folders; the clock
  (date and time from the computer's clock, timers, `sleep`).
- `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/random`, `/dev/urandom`, `/dev/console`,
  `/dev/tty`.

### Changed

- Listing a large directory on a disk is faster: the kernel no longer prepares names that do
  not fit in the program's buffer.
- The console no longer shows a kernel line each time a program ends, stops or continues
  (Linux shows none either); it came between a program's output and the shell's prompt.
  Debug builds still show it.
- A disk nothing was written to is no longer asked to flush its cache every 5 seconds.
- Programs that wait for each other (pipes, `poll`, a parent waiting for its child) react in
  microseconds instead of up to 10 milliseconds, and the system log no longer slows programs
  down.

### Fixed

- A program or kernel task waiting for a lock could, rarely, sleep forever after the lock
  was freed (seen as a hang in about one boot in three on a single processor).
- Reading or writing more than 64 KiB in one call gave only the first 64 KiB, unlike Linux.
- `fsync` on a pipe, a terminal or `/dev/null` reported success; it now fails as on Linux.
- A shell job continued with `fg` or `bg` could miss the "continue" signal when several
  processors were busy, and stay stopped.
- A program could, rarely, sleep forever although what it waited for had already happened
  (seen as a hang about once in eight boots under load).

### Security

- The kernel writes only to virtual disks (those of the QEMU emulator), never to a real disk,
  until its ext4 support has a journal. There is no option to change this.
- Disks and other devices use memory in a way that does not let a slow or broken device
  overwrite memory that is already used for something else.
- A program can send signals only to programs of its own user (root to any), and asking
  whether a file may be opened (`access`) answers for the user who started the program.
- The terminal refuses `TIOCSTI` (typing into another program's terminal), a common way for
  one program to take over another's shell.

## Stage 2: Linux programs — 2026-11-23

Tag `stage-2`.

### Added

- Unchanged Linux programs run on OchraOS: programs built with the musl C library, and
  BusyBox, whose shell is the first program the system starts.
- Processes: starting programs, `fork`, waiting for children, pipes between programs, signals
  (Ctrl+C, `kill`, `trap` in scripts), environment variables, shell scripts.
- System calls are checked by test programs, which must give the same results on OchraOS
  as on Linux.

### Security

- Programs run in their own protected memory, and a program that tries to touch the kernel's
  memory, or to run privileged instructions, is stopped without harming the system.

## Stage 1.5: several processors — 2026-11-22

Tag `stage-1.5`.

### Added

- OchraOS uses every processor core, not only the first one.

### Security

- When the kernel crashes, it stops all cores at once and prints a report, so a crash on one
  core cannot keep running on the others.

## Stage 1: the kernel's core — 2026-11-22

Tag `stage-1`.

### Added

- Memory management, a timer and task switching: the kernel can run several things at once.
- Readable crash reports that say what went wrong and where.

### Security

- The kernel's address in memory is random at every boot (KASLR), which makes attacks harder.
- The processor's protections are on: the kernel cannot run or read programs' memory by
  accident (SMEP, SMAP), and no memory is both writable and executable (W^X).
- Every kernel stack has an empty guard page below it, so an overflow stops the system
  instead of silently overwriting other memory.
- The low-level code that the compiler cannot check for memory safety is kept in one small,
  separate part of the kernel; everything else is checked by the compiler.

## Stage 0: first boot — 2026-11-22

Tag `stage-0`.

### Added

- OchraOS boots in the QEMU emulator with UEFI firmware, through the Limine bootloader, and
  says hello on the serial console.
