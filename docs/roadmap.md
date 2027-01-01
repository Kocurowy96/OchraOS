# Roadmap

Every stage ends with something that can be run and checked. No dates — this is a hobby project.

## Stage 0 — Foundation ✅

Rust `no_std` kernel, Limine bootloader (UEFI), QEMU, serial logging, `cargo xtask`, CI.

**Done when:** the kernel boots in QEMU and prints a log (and the ASCII-art cat) on the serial
port; CI boots it headless and checks the log.

Checklist:
- [x] `rust-toolchain.toml`, workspace, target `x86_64-unknown-none`
- [x] Limine boot in QEMU with OVMF
- [x] serial logger (COM1), coloured output (ochre `#CC7722`, pine `#047857`)
- [x] GDT, IDT, readable exception handlers (page fault, double fault)
- [x] `cargo xtask build|run|test`
- [x] GitHub Actions: fmt, clippy, build, headless boot test

## Stage 1 — Core ✅

Paging, physical frame allocator, kernel heap, interrupts, APIC, timer, scheduler, processes
and threads.

**Done when:** two kernel tasks switch on the timer interrupt.

Checklist:
- [x] `ochra-frame` crate (`frame/`) holds all low-level `unsafe`; `kernel` is
      `#![forbid(unsafe_code)]`
- [x] PIE kernel with KASLR; SMEP/SMAP/UMIP enabled when CPUID reports them
- [x] physical frame allocator (+ debug self-test)
- [x] own page tables: W^X, NX, guard pages under every kernel stack (IST and task stacks);
      SMEP/SMAP self-test with a user page
- [x] kernel heap with an own simple allocator, no external allocator crate (+ debug self-test)
- [x] interrupts: legacy PIC masked, local APIC (x2APIC, falling back to xAPIC), IRQ-safe locks
- [x] LAPIC timer, calibrated
- [x] scheduler: kernel tasks with their own stacks, context switch, round-robin on the timer
- [x] boot test checks that tasks A and B interleave (order only, never timing: TCG in CI is
      not stable in time)

## Stage 1.5 — SMP ✅

Start the other CPU cores (application processors), per-CPU GDT/TSS/IST and data, scheduler
on every core.

**Done when:** tasks run on more than one core in QEMU with `-smp 4`.

Checklist:
- [x] APs started through the Limine MP request; each loads the kernel page tables and
      switches on SMEP/SMAP/UMIP/WP
- [x] per-CPU data through the GS base (CPU index, APIC ID, current task) + self-test
- [x] own GDT, TSS and double fault stack (with a guard page) on every CPU + crash test
- [x] local APIC and timer on every CPU (calibrated once)
- [x] a panic or fatal exception stops every CPU
- [x] scheduler on every CPU (one global run queue, an idle task per CPU)
- [x] boot test: tasks run on at least two CPUs (order and set only, never timing); a
      single-CPU boot still works

## Stage 2 — Linux ABI

`syscall` entry with Linux numbering, ELF loader with auxv, Ring 3, signals, initramfs (cpio).

**Done when:** a static musl "hello" runs, then busybox `sh` works (`fork`, `execve`, `wait4`,
`pipe`).

Checklist:
- [x] P1: per-process address spaces with TLB shootdown; ring 3 and the `syscall` entry
      (`swapgs`, `TSS.RSP0`, `sysret` hardening); `copy_from_user`/`copy_to_user` with SMAP
      and exception fixup (`EFAULT`, never a panic); syscall table with Linux numbers
- [x] P2: initramfs (cpio, Limine module), ELF loader with auxv, `brk`/`mmap`/`munmap`/
      `mprotect`, TLS, ChaCha20 CSPRNG in `frame` (seeded from RDRAND, RDSEED and the TSC,
      with CPUID and sanity checks) for `AT_RANDOM`, ASLR and `getrandom`; musl "hello"
- [x] P3: wait queues, blocking and wake-up from another CPU, task exit; processes (`fork`,
      `execve`, `exit`, `wait4`), zombies until `wait4`, orphans to PID 1, panic when init
      dies, address space freed with TLB shootdown; file descriptors, pipes, console;
      test that a new process starts with a clean FPU/SSE state (FCW 0x37F, MXCSR 0x1F80,
      XMM zero) and never sees another process's registers; a gap of 256 pages below the
      stack like Linux's `stack_guard_gap`, so `mmap` cannot place a mapping right under it
      (Stack Clash), with a test
- [x] P4: signals (`rt_sigaction`, `rt_sigprocmask`, `kill`, delivery, `rt_sigreturn`),
      `EINTR` and `SA_RESTART`, `SIGPIPE`, `SIGCHLD`; busybox `sh` as init (`#!` scripts,
      symbolic links, `/dev/null`, `open`/`stat` on the initramfs); boot test with a shell
      script and an interactive shell on the console
- [x] every syscall has a small C test program; its deterministic output is compared with
      the same program run on the host Linux

## Stage 3 — Files and disks

VFS, tmpfs, ext2 then ext4, EROFS (read-only), AHCI and NVMe, minimal `/proc`, `/sys`, `/dev`;
directory reading (`getdents64`); terminal control (termios, line editing, Ctrl-C and other
signals from the terminal) and job control (sessions, process groups, `setpgid`,
`tcsetpgrp`), moved here from stage 2.

**Done when:** the system boots from an ext4 partition on a virtual disk.

Checklist:
- [x] P1: VFS with a page cache (which file-backed `mmap` and `ld.so` will use in stage 4);
      mode, owner and group stored and checked in the VFS; the initramfs unpacked into tmpfs
      as the root; creating, writing, renaming and removing files and directories,
      `getdents64`; `/dev` (`null`, `zero`, `full`, `random`, `urandom`, `console`, `tty`);
      wall clock from the RTC, `CLOCK_MONOTONIC` from the TSC (constant rate checked
      through CPUID), `clock_gettime`, `gettimeofday`, `nanosleep`
- [x] P2: TTY with termios (canonical and raw mode, echo, Ctrl-C/Ctrl-Z/Ctrl-\\) on the
      serial console and on pseudo-terminals (`/dev/ptmx`, devpts), sessions and process
      groups, stopping and continuing processes, `poll`, `ppoll`, `select`, `pselect6`;
      ash with line editing and job control; minimal `/proc` and `/sys`
- [x] P3: disks (`docs/storage.md`), in three pitstops. First done: switches and wake-ups
      without waiting for a tick (idle tasks out of the run queue, reschedule IPIs,
      asynchronous console output), with a latency test
  - [x] P3a: ACPI tables, PCI over ECAM (MCFG), MMIO and DMA frames in `ochra-frame`; NVMe
        with polling (reads, PRP lists, splitting by `MDTS`, timeouts); block devices with
        bounds checks that cannot overflow; GPT with CRC32 and the backup header; test disks
        made by `sfdisk` without root
  - [x] P3b: MSI-X and the I/O APIC (serial input by interrupt); writing and flushing, on
        QEMU's disks only; block cache with writeback; block device files, their ioctls,
        `/proc/partitions`; `fsync`, `fdatasync`, `syncfs`, `sync`
  - [x] Between P3b and P3c: user and group IDs (`setuid` and the rest, as Linux, without
        capabilities), `kill` permissions, `access` by the real IDs; `cargo xtask test
        <case> --repeat N`; every wait queue registration after marking the task sleeping,
        with a lock contention self-test
  - [x] P3c: AHCI with MSI; the ext4 partition made by `mkfs.ext4 -d` (every feature given
        with `-O`, fixed UUID, hash seed and time), `e2fsck -fn` in CI; final tests (SATA
        disks next to NVMe, a 2 TiB sparse disk for block numbers above 2^32)
- [x] P4: ext2 (read and write), then ext4 (extents, 64bit, flex_bg, metadata checksums),
      writing without the journal (see `docs/decisions.md`); `mount`, `umount2`; the kernel
      mounts `root=`; boot test from ext4 on a virtual NVMe disk; in CI, after the write
      test, `e2fsck -fn` on the image and its contents compared through `debugfs`. Plan in
      `docs/ext4.md`:
  - [x] P4a: `ochra-ext4` crate, read-only (block maps, extents, directories with htree
        lookup, symlinks, xattrs, crc32c verified on every read); every on-disk field
        checked, errors (`EUCLEAN`/`EBADMSG`/`EIO`) instead of panics; fuzzed on the host (cargo
        fuzz, seeds from `mkfs`); VFS superblock, `mount`/`umount2`
  - [x] P4b: writing, with every metadata checksum computed on every change; htree
        directories kept valid on writes; a test directory with thousands of files; host
        operation sequences and CI images checked by `e2fsck -fn` and `debugfs`
    - [x] P4b1: writing in the `ochra-ext4` crate (ext2, ext3, ext4), random operation
          sequences on the host checked by `e2fsck -fn`
    - [x] P4b2: the kernel (page writeback, writable mounts, open unlinked files), write
          tests in QEMU, `e2fsck -fn` and `debugfs` on the images in CI
  - [x] P4c: `root=` on NVMe and SATA, init from the ext4 root, stage 3 "Done when" test;
        a GIF of the boot for the README, recorded from the serial console with asciinema
        and turned into a GIF with agg
    - [x] P4c1: `root=` in Linux's forms (`/dev/…`, `PARTUUID=`, `PARTLABEL=`, numbers),
          the root disk mounted in place of the initramfs, init as Linux chooses it,
          Linux's messages and a panic for a bad `root=`; boot tests from NVMe (written,
          then checked by `e2fsck -fn`) and from SATA (read-only)
    - [x] P4c2: the GIF of the boot for the README (`cargo xtask record`, `art/boot.gif`)
- [x] P5: EROFS (read-only), from `mkfs.erofs` images. Plan in `docs/erofs.md`:
  - [x] P5a: `ochra-erofs` crate without compression (compact and extended inodes, inline
        data, chunks, sorted directories), with ext4's rules: every field checked, no
        panics, fuzzed; `mount -t erofs`, booting from it with `root=`
  - [x] P5b: LZ4 with our own decompressor (fuzzed too) and a cache of the last decompressed
        extents; the boot test from an LZ4 image

## Stage 4 — Full userspace

Dynamic glibc, `futex`, threads, file-backed `mmap`, `epoll`.

**Done when:** in CI the system boots from a partition with Arch Linux, and bash, coreutils
and python (glibc) give the same results there as on Linux.

Checklist (the decisions behind it are in `docs/decisions.md`, 2026-12-23):
- [x] P1a: memory by the page (`docs/memory.md`): pages on demand, always zeroed, `fork` with
      copy-on-write, `MADV_DONTNEED`; a reserve for the kernel, `ENOMEM` from syscalls before
      it is touched, `SIGKILL` for the program whose page cannot be had, never a panic; tests
      of races between CPUs and of every way to use up memory; kernel stacks measured, in the
      release build too
- [x] P1b: `mmap` of files (private and shared), `msync`, `mremap`, the rest of `madvise`
      except `MADV_FREE`; clean pages of the page cache given back when memory is short,
      before anyone is killed, and written back first if they are dirty
- [x] P2: a disk with Arch Linux (packages of a fixed day from the Arch Linux Archive, their
      PGP signatures verified when the list is made, their SHA-256 at every build); `ld.so`,
      bash and coreutils, compared with the same programs on the host in a bwrap container;
      `statx`, `statfs`, `prlimit64`, `sigaltstack`, `preadv2`/`pwritev2`, a correct
      `st_blocks`, and what else they call. The Arch tests are a group of their own, with
      their own time limit and memory
- [x] P3a: a record for each thread, apart from its process: signals (mask, pending ones, the
      alternate stack), user and group IDs, name, CPU time; nothing new for programs yet
- [x] P3b: threads: `clone3`, robust locks and the rest of `futex` without priorities,
      `exit_group`, `execve` from a thread, a real `vfork`, `sigwait`, `/proc/<pid>/task`; tests
      with several threads, also of memory that several CPUs use and change
- [ ] P4: what event loops need, then python:
  - [x] P4a1: `epoll`, `eventfd`, `timerfd`; wait queues that also tell watches
        (`docs/events.md`)
  - [x] P4a2: process numbers that are used again; `pidfd`, `waitid`
  - [x] P4a3: of the sockets only `socketpair`, with `sendmsg` and `recvmsg`
        (`docs/sockets.md`)
  - [ ] P4a4: starting and ending a process takes 2 ms in most cases and 0.16 ms in some. First
        measure where the time goes: which step, and on which CPU. Before P4b, as
        `multiprocessing` starts many processes
  - [ ] P4b: python with threads, asyncio, `multiprocessing` (the `fork` method), sqlite3, file
        locks, and chosen modules of CPython's own tests, with the reason for each test left out
- [ ] P5, in this order:
  - [ ] what one user may take, one step after the other, and with a reserve for root in the first
        three: processes (`RLIMIT_NPROC`); open files of the whole system (`file-max`); pseudo
        terminals, as nobody can log in and repair anything without a free one; the size of a
        tmpfs and the number of its files; timers and mappings
  - [ ] the OOM killer with `oom_score_adj` (and who answers for what waits in pipes and sockets;
        the kernel counts it for each user already, `docs/memory.md`), `MADV_FREE`
  - [ ] `switch_root` and `root=UUID=` with our BusyBox; the "Done when" test

Not in this stage: AVX, the vDSO, swap, other sockets, a real mkinitcpio image.

## Stage 5 — Network and init

First step, before there are more places that ask it: the hook for Ochra Guard learns which program
asks, for which place and what for, and is asked before any lock is taken (`docs/security.md`, "What
the hook of today lacks"). It still allows everything.

virtio-net, virtio-blk and virtio-scsi (the same queues; many virtual machines offer their
disks only through the last one), TCP/IP (e.g. smoltcp), sockets (also what python's
`forkserver` needs: AF_UNIX with names, and `SCM_RIGHTS`), own init in Rust
(`ochra-init`), cgroups v2 (`ochra-init` puts every service in a group of its own, so it can
be limited and stopped whole). What `pidfd` still lacks of Linux 6.12: `PIDFD_THREAD`,
`pidfd_getfd` and `/proc/<pid>/fdinfo` (`docs/processes.md`). What sockets lack:
`SCM_CREDENTIALS`, `SO_PASSCRED`, `SO_PEERPIDFD`, options that can be set (`docs/sockets.md`).

**Done when:** `pacman -S` downloads a package from the internet and installs it. The
kernel only has to run pacman and its libraries (libarchive, gpgme for the signatures)
like any other Linux programs, so this is a test of the ABI and the network, not new
kernel code for packages.

After it, the first image for others to try: a disk image of the server edition for virtual
machines, without graphics (`docs/architecture.md`, "The headless disk image").

## Stage 6 — Graphics and sessions

Framebuffer, DRM via virtio-gpu, evdev, logind-compatible session service.

**Done when:** a Wayland compositor shows a window.

Test desktops before OchraWM: each rung is an existing desktop that has to run before the
next one, and tests a part of the system OchraWM will need:

1. **weston, then sway**: DRM/KMS, evdev input, shared memory between client and compositor
   (`memfd`, `mmap` of shared buffers), the Wayland protocol over Unix sockets.

Working well inside a virtual machine, where most people will first try OchraOS. Goal: the
mouse moves smoothly in and out of the VM window, the resolution follows the window, and
drag and drop works in VMware. In this order:

1. **An absolute pointer**: vmmouse (VMware, VirtualBox) and virtio-tablet (QEMU). With it
   the pointer is wherever the host's is, without grabbing the mouse.
2. **vmwgfx**, VMware's graphics device (also VirtualBox's VMSVGA), with DRM/KMS.
3. **open-vm-tools**: resolution following the window, clipboard, drag and drop, clean
   shutdown from the host.
4. **spice-vdagent** for QEMU/SPICE: resolution following the window, clipboard.
5. **VirtualBox Guest Additions**: the same for VirtualBox.

open-vm-tools, spice-vdagent and the userspace half of Guest Additions are Linux programs
and run unchanged; their kernel halves (the vmmouse and virtio input drivers, vmwgfx,
`vboxguest`) are OchraOS drivers that offer Linux's interfaces.

## Stage 7 — Desktop applications

Wine, audio (PipeWire), USB, Arch packages, A/B updates, installer, Ochra Welcome
(`docs/installer.md`). Ideas for this stage or later (`docs/architecture.md`): the `ochra-boot`
picker, and `ochra-forge` for custom ISOs.

A/B updates and recovery (`docs/updates.md`) need: the first step of `ochra-boot`, which picks the
slot before Limine; writing to FAT; the system image checked as it is read; a driver for the
hardware watchdog; a restart after a panic; encryption of the data partition. First of all, a small
trial of `ochra-boot` against systemd-boot.

Ochra Guard with its levels, rules and prompts (`docs/security.md`), and with it Landlock's
syscalls. On a server without a desktop, its command.

One base image (rootfs), from which the server edition and the container `ochra-box create ochraos`
are made.

Containers and sandboxes, which `ochra-box` (apk and apt in containers), Flatpak and
Chrome's sandbox need: namespaces (mount, PID, network, IPC, UTS, cgroup), seccomp filters,
and overlayfs. User namespaces let any program act as root inside its own namespace, a
large attack surface on Linux, so a program gets one only with Ochra Guard's consent
(`docs/security.md`); Flatpak and Chrome get it through ready-made profiles.

**Done when:** a simple Windows program runs through Wine.

The test desktop ladder continues (rung 1 is in stage 6), then OchraWM:

2. **XFCE**: X11 through Xorg and XWayland, the path Steam and Wine take.
3. **KDE Plasma**: D-Bus and system services, Qt, and performance under a large desktop.
4. **OchraWM**: the own compositor, on a base the three rungs above have checked.

## Stage 8 — Real hardware and GPU

Linux driver compatibility layer (LinuxKPI-style), NVIDIA open kernel modules. (cgroups v2
moved to stage 5, namespaces and seccomp to stage 7, where the first programs need them.)

**Done when:** Steam with Proton runs a game on the RTX 4060.

## Stage 9 — Virtualisation and Windows in a VM

KVM (Linux's `/dev/kvm` interface, so QEMU runs unchanged with hardware virtualisation),
virtual TPM and Secure Boot for the guest, Windows apps shown as individual OchraWM windows
(RDP RemoteApp).

**Done when:** a Windows application inside the VM opens as a normal window on the OchraOS
desktop.

## After stage 9: ongoing tracks

Stage 9 ends the roadmap, not the project. After it, development goes on in parallel
tracks instead of numbered stages. Each track moves in small pitstops of its own, with the
same rules as the stages: every step ends with something that can be run and checked, and
a journal entry. A track may start earlier when a stage needs part of it.

- **Kernel hardening:** fewer and smaller `unsafe` blocks in `ochra-frame`, fuzzing of
  every parser that takes outside input, KPTI and IOMMU isolation (`docs/security.md`),
  more of the kernel checked by tests and by Linux's own test suites.
- **Hardware:** more devices and real machines (laptops first: power buttons, lids,
  backlight, Wi-Fi, Bluetooth, sound), and drivers kept working as Linux's ABI moves on.
- **Desktop and applications:** OchraWM, the shell, Settings and the Ochra SDK apps, grown
  release by release. They do not wait for stage 6: they can be developed on the owner's
  Garuda Linux machine from day one, and thanks to the Linux ABI they run unchanged on
  OchraOS once stage 6 is done.
- **Performance and power:** measured, not guessed; budgets checked in CI. Running out of
  memory (OOM killer, `ochra-oomd`, "Force quit", memory compression): `docs/memory.md`.
  - **A tickless kernel:** today every CPU takes a timer interrupt 100 times a second,
    even when it has nothing to do. A CPU that idles should sleep until its next timer is
    due (Linux's `NO_HZ_IDLE`), so it can reach deep sleep states and the battery lasts.
  - **The kernel's memory budget checked in CI:** the boot test measures what the kernel
    uses after boot (heap, page tables, caches) and fails over the budget, as the
    lightness budget in `docs/architecture.md` asks (kernel and init under 64 MB).
  - **Hibernation**, later: memory written to swap and restored at the next boot.
  - **Boot time.** Targets: the kernel reaches init in under 1 second on an NVMe disk; the
    login screen appears in under 3 seconds after the bootloader. Measured from the
    start, not added at the end:
    - the kernel records a TSC timestamp at each step of the boot (firmware hand-off,
      memory, CPUs, disks, the root filesystem, init) and makes them readable from
      userspace;
    - `ochra-analyze`, a tool in the style of `systemd-analyze`, shows where the time went,
      in the kernel and in the services after it;
    - CI checks a boot time budget in QEMU, as it checks the memory budget. CI's QEMU has
      KVM (every test log names the accelerator in its first line), but it is a virtual
      machine on a shared host, whose timing varies (the boot tests check order, never
      timing). So that budget is generous and catches large regressions; the targets
      themselves are measured on real hardware.
- **Security:** Ochra Guard, signing and supply chain (`docs/security.md`), and the
  response to vulnerability reports (`SECURITY.md`).

### Ideas for the tracks

- **Ochra VM** (working name): a virtual machine manager built directly on QEMU, which it
  drives through QMP (QEMU's JSON control protocol), without libvirt.
  - A simple mode by default (name, system, memory, disk; the rest chosen for the user) and
    an advanced mode with every setting.
  - A wizard that downloads a system's ISO and checks it against the published checksums
    before the first boot.
  - Snapshots.
  - Status: an idea. Not before stage 6 (it needs the desktop); on OchraOS itself only
    with KVM (stage 9), as QEMU without it is too slow for a desktop guest. Until then it
    could be developed on Linux, as OchraWM is.
