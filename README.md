# OchraOS

[![CI](https://github.com/Kocurowy96/OchraOS/actions/workflows/ci.yml/badge.svg)](https://github.com/Kocurowy96/OchraOS/actions/workflows/ci.yml)

A hobby operating system written from scratch in Rust. Its kernel speaks the Linux syscall
ABI, so unmodified Linux programs run on it natively, with no translation layer. The goal is
a beautiful, light and safe desktop system: an Arch-based userspace, an own Wayland
compositor (OchraWM, Material 3 Expressive), and Windows programs and Steam games through
Wine and Proton.

> **Status: early development (stage 3 of 9).** OchraOS boots in QEMU, runs BusyBox and
> reads and writes NVMe and SATA disks, but it has no installer, no graphics and no releases yet. It
> is not something to use on a real computer. See [what works today](#what-works-today) and
> the [roadmap](docs/roadmap.md).

![OchraOS boots in QEMU from an ext4 partition (root=PARTUUID=…), then a BusyBox shell shows /proc/mounts, lists the root, reads a file init wrote to the disk and runs a musl program](art/boot.gif)

## Highlights

- **Linux programs, unchanged.** The kernel implements Linux's system calls (the
  [ABI target](docs/architecture.md#abi-target) is Linux 6.12), checked against Linux itself:
  every syscall has a small test program whose output must match the host's.
- **Safe Rust kernel.** All low-level `unsafe` lives in one small crate, `ochra-frame`; the
  rest of the kernel is safe Rust, and CI enforces it.
- **Secure by default.** SMEP, SMAP, UMIP, NX, W^X and KASLR from the first boot; more in
  [security](docs/security.md) (Ochra Guard, USB protection, supply chain).
- **Built for multicore** from the start: every CPU schedules tasks, with no unsynchronised
  global state.
- **Readable.** Code comments explain *why*, design decisions are written down
  ([decisions](docs/decisions.md)), and a [changelog](CHANGELOG.md) says what changed in
  plain words.

## What works today

| Area | State |
| --- | --- |
| Boot | UEFI through Limine, x86_64; serial console |
| Memory | own page tables, frame allocator and heap, guard pages, per-process address spaces |
| CPUs | SMP, local APIC and timer on every CPU, preemptive scheduler |
| Processes | `fork`, `vfork`, `execve`, threads and futexes, signals, timers, sessions and job control; `epoll`, `eventfd`, `timerfd` |
| Files | VFS with a page cache, tmpfs, procfs, sysfs, initramfs, pipes, terminals with termios; ext2, ext3 and ext4, read and written (`mount`, `umount`; only QEMU's disks are written); EROFS, also compressed with LZ4, read-only; booting from either (`root=`) |
| Disks | ACPI, PCI, NVMe (MSI-X interrupts) and SATA through AHCI (MSI), reads and writes, GPT partitions, block cache, `/dev/nvme*` and `/dev/sd*` |
| Userspace | BusyBox shell and tools on musl, with Ctrl-C, Ctrl-Z, `jobs` and `fg`; bash, coreutils and python from Arch Linux (glibc), the first two compared with Linux in CI |

Next: `pidfd`, `socketpair`, and all of python (stage 4).

## How it fits together

```mermaid
flowchart TB
    user["Userspace: unchanged Linux programs<br/>BusyBox and musl today, glibc and Wayland apps later"]
    kernel["kernel/: system calls, processes, VFS, page cache, drivers' logic<br/>safe Rust only (forbid unsafe_code)"]
    fs["fs/ext4, fs/erofs: filesystem formats<br/>no unsafe, no panics, fuzzed"]
    frame["frame/ (ochra-frame): boot, CPU, page tables, interrupts, registers<br/>all of the unsafe code, each block with a SAFETY comment"]
    hw[("Hardware, or QEMU")]

    user -- "Linux system calls" --> kernel
    kernel --> fs
    kernel --> frame
    frame --> hw

    classDef unsafeCode fill:#CC7722,stroke:#8a4f16,color:#ffffff
    classDef safeCode fill:#047857,stroke:#03543f,color:#ffffff
    class frame unsafeCode
    class kernel,fs safeCode
```

Only `ochra-frame` (ochre) may contain `unsafe`; CI fails if it appears anywhere else
(`cargo xtask check-unsafe`).

## Roadmap

| Stage | Goal | |
| --- | --- | --- |
| 0 | Foundation: boot, serial log, CI | ✅ |
| 1 | Core: memory, interrupts, scheduler | ✅ |
| 1.5 | SMP | ✅ |
| 2 | Linux ABI: processes, signals, BusyBox | ✅ |
| 3 | Files and disks: VFS, TTY, NVMe, ext4 | 🚧 |
| 4 | Full userspace: glibc, threads, an Arch rootfs | |
| 5 | Network and an own init | |
| 6 | Graphics and sessions: a Wayland compositor shows a window | |
| 7 | Desktop applications: Wine, audio, USB, installer | |
| 8 | Real hardware and GPU: Steam with Proton on an RTX 4060 | |
| 9 | Windows apps in a VM, shown as ordinary windows | |

Each stage ends with a "Done when" check that must pass in CI; details in
[docs/roadmap.md](docs/roadmap.md).

## Getting OchraOS

There are no releases yet. Once there are, they come in three channels: **Stable** (tested
snapshots every few weeks, versions like `2027.1.3`), **Beta** and **Nightly**; see
[releases](docs/releases.md). Until then, build it from source.

### Building and running

You need Linux on x86_64 and:

- [rustup](https://rustup.rs) (the toolchain is pinned in `rust-toolchain.toml` and
  installed by itself),
- QEMU (`qemu-system-x86_64`) and OVMF (UEFI firmware for QEMU),
- GCC, make, git, curl and tar (to build musl, BusyBox and Limine from source),
- `sfdisk` (util-linux), e2fsprogs 1.47 or newer and erofs-utils 1.7 or newer for the test
  disks, and coreutils.

On Arch: `pacman -S qemu-full edk2-ovmf gcc make git curl util-linux e2fsprogs erofs-utils`. On
Debian or Ubuntu: `apt install qemu-system-x86 ovmf gcc make git curl fdisk e2fsprogs
erofs-utils`.

```bash
cargo xtask run
```

builds everything and boots OchraOS in a QEMU window (4 CPUs, two NVMe and two SATA test
disks), with
the serial console in your terminal, where you land in a BusyBox shell. Close the QEMU
window to stop it.

| Command | What it does |
| --- | --- |
| `cargo xtask build` | builds the kernel and a bootable image (`--release` for an optimised one) |
| `cargo xtask run` | boots the image in QEMU |
| `cargo xtask run --root` | boots without the initramfs, from the ext4 partition of the test disk (`root=PARTUUID=…`) |
| `cargo xtask test` | boots in QEMU without a window, many times, and checks the log (self-tests, crash reports, Linux ABI comparison) |
| `cargo xtask test boot --repeat 5` | only the named test cases, each booted N times |
| `cargo xtask check-unsafe` | fails if `unsafe` appears outside `frame/`, and checks the rules of the crates in `fs/` |
| `cargo xtask fuzz --time 600` | fuzzes the ext4 and EROFS crates, 10 minutes per target (`fuzz erofs` for one of them; needs `cargo-fuzz`; see below) |
| `cargo xtask record` | records the boot from ext4 into `art/boot.cast` and `art/boot.gif` (needs asciinema 3 and agg; see [art/](art/README.md)) |

Fuzzing needs the nightly compiler pinned in `fs/*/fuzz/rust-toolchain.toml` (rustup
installs it there by itself) and `cargo install cargo-fuzz --version 0.13.2 --locked`.
Nothing it builds goes into OchraOS.

## Repository layout

```text
kernel/     the kernel (no_std, safe Rust only)
frame/      ochra-frame: boot entry, CPU and memory code, register access (all the unsafe)
fs/         filesystem formats (ext4, EROFS) as crates without unsafe code or panics, fuzzed
xtask/      build, run and test helper (cargo xtask)
userspace/  /init script, BusyBox configuration, test programs
art/        mascots (SVG) and the boot GIF, with the recording it is made from
docs/       design documents
journal/    development journal, one file per day
```

## Documentation

- [Roadmap](docs/roadmap.md): the stages and their "Done when" checks
- [Architecture](docs/architecture.md): kernel, filesystem layout, desktop, components
- [VFS](docs/vfs.md) and [storage](docs/storage.md): files, page cache, disks
- [Memory](docs/memory.md): running out of memory, the OOM killer and `ochra-oomd` (plan)
- [Security](docs/security.md): Ochra Guard, USB protection, keys, supply chain
- [Releases](docs/releases.md): channels, versions, codenames, how a release is built and signed
- [Branding](docs/branding.md): colours and the three cat mascots
- [Design decisions](docs/decisions.md)
- [Changelog](CHANGELOG.md)

## Contributing

Contributions are welcome; read [CONTRIBUTING.md](CONTRIBUTING.md) first (Developer
Certificate of Origin sign-off, rules for AI-assisted contributions, code style) and the
[code of conduct](CODE_OF_CONDUCT.md).

To report a vulnerability, follow [SECURITY.md](SECURITY.md); please do not open a public
issue.

## Licence

- Kernel: [GPL-2.0-only](LICENSES/GPL-2.0-only.txt)
- Userspace components and tools: MIT OR Apache-2.0
- Artwork: CC BY-SA 4.0

Every source file carries an SPDX header naming its licence.
