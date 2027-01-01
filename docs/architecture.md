# Architecture

## Vision

OchraOS is a from-scratch OS in Rust whose kernel speaks the Linux ABI. Linux binaries — and
therefore Wine and, eventually, Steam — run natively. The system aims to be beautiful,
lightweight and safe, for power users and for less technical people alike.

## Kernel

- Monolithic kernel with all low-level `unsafe` confined to one small crate ("framekernel",
  as in Asterinas). The rest of the kernel is safe Rust.
- x86_64 only, UEFI only, minimum x86-64-v2.
- Boot: Limine first. At stage 7 a small `ochra-boot` comes before it, which picks the slot for
  A/B updates (`docs/updates.md`); later it becomes an own UEFI bootloader (Material 3 Expressive
  look) that speaks the Limine protocol and takes Limine's place, so the kernel needs no changes.
  Dual boot by chain-loading `bootmgfw.efi`.
- Designed for SMP from the start. SMEP/SMAP, KASLR, W^X.
- Linux driver compatibility layer (LinuxKPI-style) at stage 8.

### ABI target

The kernel implements the syscall interface of one Linux release, the **ABI target**:
currently Linux **6.12** (an LTS release). `uname` reports it, so programs and C libraries
that check the kernel version (glibc refuses kernels older than it was built for) see what
they may use:

| Field | Value |
| --- | --- |
| `sysname` | `Linux` (the interface programs talk to) |
| `release` | `6.12.0-ochra` (the ABI target, marked as ours by the suffix) |
| `version` | `OchraOS <kernel version>`, e.g. `OchraOS 0.0.0` (what really runs) |
| `machine` | `x86_64` |

Syscalls the target has but OchraOS does not implement yet return `ENOSYS`, as Linux does
for syscalls it lacks; programs fall back where they can. The target moves to a newer
release only when the kernel implements what that release adds and the programs we care
about need it.

## Hardware

| Phase | Platform |
| --- | --- |
| Start | QEMU/KVM: NVMe disk first (stage 3); virtio-blk, virtio-scsi and virtio-net together in stage 5 |
| First real hardware | ThinkPad T440p |
| Next | ProDesk 600 G4, ThinkPad T460s |
| Last | gaming laptop with RTX 4060 |

## Filesystem layout

Linux FHS with merged `/usr` (as in Arch), because Linux binaries hard-code these paths.

| Path | Content | Stable mode |
| --- | --- | --- |
| `/usr` | programs and libraries (`/bin`, `/lib` link into `/usr`) | EROFS image, read-only |
| `/usr/lib/ochra`, `/usr/share/ochra` | OchraOS components, recipes, themes | in the image |
| `/etc` | system configuration | defaults from the image + changes on the data partition |
| `/var` | logs, caches, package databases, containers | data partition |
| `/home` | user files | data partition |

The file manager shows friendly locations (This computer, Documents, Downloads) and hides the
system tree behind an "advanced" option.

## Install modes and packages

| Mode | Filesystem | Updates | pacman |
| --- | --- | --- | --- |
| Stable (recommended) | A/B: EROFS system image + ext4 data partition | new image on the other slot, automatic fallback | in a default Arch container, apps exported to the menu |
| Classic | ext4, writable `/` | pacman | directly on the system |
| Btrfs (after stage 8) | Btrfs with snapshots | pacman + snapshot | directly on the system |

- Stages 0–6 use a plain writable rootfs; A/B arrives around stage 7.
- Flatpak available in every mode.
- apk and apt only inside containers (`ochra-box create debian`), never on the main `/`.
- The installer describes modes by what they give, never by calling anyone a beginner.
- The disk, the three attempts of a slot, and the repair of a broken system: `docs/updates.md`.

## Editions

One kernel and one set of packages; the editions differ in how many of them they have.

| Edition | Content | Install modes | From |
| --- | --- | --- | --- |
| Desktop | everything | Stable (A/B), Classic | stage 7 |
| Server (headless) | no graphics; managed over SSH | Stable (A/B), Classic | disk image for virtual machines after stage 5, installer at stage 7 |
| Minimal | the system and a terminal; the user adds the rest with pacman | Classic | stage 7 |
| Container | the base image alone, without a kernel: `ochra-box create ochraos` | – | stage 7 |

All start from one **base image** (rootfs): the directory layout, glibc, bash, coreutils, pacman
with its keys, and certificates. The server adds the kernel, `ochra-init` and SSH to it. The
container is the base image as it is.

Minimal has no A/B: there the system is a signed image that nobody can change, which is no place to
add things to.

In Stable, pacman works in a container. By default that is **Arch's**; `ochraos` can be chosen
instead:

| | Arch (default) | `ochraos` |
| --- | --- | --- |
| Made by | Arch, often; signed by Arch | us, with every release; signed by us |
| Packages at first | the newest | those of the release, tested together |
| After `pacman -Syu` | the newest | the newest as well, unless we pin it to a day of the Arch Linux Archive |
| Guides and the AUR | written for exactly this | the same packages, but scripts that look for `ID=arch` and not `ID_LIKE` fail |
| Without a network | has to be downloaded | can be on the ISO |

### The headless disk image

The first edition that people can use: after stage 5, before there is a desktop or an installer. A
ready disk image for virtual machines, with one writable ext4 partition as in Classic, since A/B
comes at stage 7. It needs virtio-blk, virtio-scsi and virtio-net: most virtual machines offer
their disks through one of the first two.

**How it gets its SSH key.** The image has no account, no password and no key in it, and the host's
own keys and the machine ID are made at the first start. (The build fails if it finds one of these
in the image.) Three places are looked at, in this order. **The first one with a key wins,** and the
others are not read:

1. **cloud-init's disk:** a small disk or ISO with the label `CIDATA` and the files `user-data` and
   `meta-data` ("NoCloud"). Most tools for virtual machines can make one. `ochra-init` reads it
   itself; cloud-init as a whole would bring Python and much more.
2. **A file on the ESP,** `ochra-setup.toml`. The ESP is FAT, so it can be put there from any system
   before the first start. It is deleted as soon as there is a user, also when it was not read.
3. **The console** of the virtual machine (screen or serial), which asks for a user, a password and
   a public key.

- **Only at the first start.** Once there is a user, the first two are never looked at again,
  whatever is plugged in. Until then the console goes on asking, and a restart does not count as
  the second start.
- **No passwords in plain text.** A file may have a password only as a hash. One with a plain
  password (`plain_text_passwd`, `password`, `chpasswd`) is refused as a whole, and the console
  says why. Without a hash no password works, at the console neither, until the user has set one at
  the first login over SSH (`sudo` asks for it).
- **Of cloud-init only this:** in `user-data`, which has to begin with `#cloud-config`, `hostname`,
  `ssh_authorized_keys`, and of the first entry in `users` its `name`, `passwd` (a hash) and
  `ssh_authorized_keys`; in `meta-data`, `local-hostname`. Everything else (`runcmd`, `packages`,
  `write_files`…) is not done, and the console lists what was left out. Scripts are refused.

SSH starts only when there is a key. It takes only keys, never passwords, and not root.

### Later: a host for containers

An idea for the server edition, once there are namespaces, seccomp and overlayfs (stage 7) and a
network for containers (virtual interfaces, a bridge, address translation).

## Installer and live ISO

OchraOS ships as a live ISO with an installer app. The boot menu offers:

- **Try OchraOS** — the full desktop from the USB stick, with an Install icon on the desktop.
- **Install OchraOS** — the installer straight away, full screen.

Why live: users can check their hardware (Wi-Fi, sound, GPU) before anything is
overwritten, which matters for a niche OS with its own drivers. It also doubles as a demo.

Thanks to A/B, installing is quick: create the partitions, copy the signed system image to
slots A and B, set up the bootloader and encryption — no package-by-package install. Both
slots are filled at once, so there is something to go back to from the first day. The ISO is
larger because it carries the whole desktop; EROFS compression keeps that reasonable.

The steps of the installer, its rules and a clickable prototype: `docs/installer.md`.

The installer arrives at stage 7 (it needs the GUI). Before that, OchraOS boots from an image
in QEMU, or on real hardware from a USB stick written with `dd`, without installation.

### Boot picker (`ochra-boot`, second step)

The first step of `ochra-boot` has no menu: it picks the slot and starts Limine
(`docs/updates.md`). This is the second one, an idea for stage 7 or later.

The own bootloader should be pleasant to look at and quick to use, not a text menu:

- **Look:** a full-screen themed menu in the style of Ventoy's (background artwork, the
  OchraOS colours and mascots, a clear list of what can boot), only the look, not Ventoy's
  way of booting ISO files.
- **Choosing:** like the macOS startup picker or OpenCore's OpenCanopy: one large icon per
  system (OchraOS slots A and B, Windows, recovery, a USB stick), picked with the arrow keys
  or the mouse; the last choice is remembered and boots after a short timeout.
- It stays a Limine-protocol bootloader (see [Kernel](#kernel)), so the kernel does not
  change; it must also work with a keyboard only and on a plain framebuffer.

### Custom images (`ochra-forge`, idea for stage 7 or later)

A tool to build a custom OchraOS ISO, in the spirit of NTLite for Windows: start from a
release image, then add or remove packages and Flatpaks, preset settings (language,
keyboard, theme, accounts), add drivers and files, pre-answer the installer for an
unattended install, and write a new ISO, signed with the user's own key. Needs the
installer, A/B images and the package recipes first; the name is a working title.

## OS identification

`/etc/os-release` identifies the system to tools such as fastfetch:

```
NAME="OchraOS"
ID=ochraos
ID_LIKE=arch
PRETTY_NAME="OchraOS Hematyt (Stable 2027.1.3)"
VERSION_ID=2027.1.3
VERSION_CODENAME=hematyt
LOGO=ochraos
```

`ID_LIKE=arch` makes scripts and installers that detect the distribution treat OchraOS like
Arch (for example, they use pacman). Build metadata (build host, commit) is added as extra
fields.

## Init and systemd compatibility

`ochra-init` (Rust) is PID 1 and service manager. It implements the systemd interfaces
programs actually use — API compatibility, as elogind does:

| Interface | Needed by | Difficulty |
| --- | --- | --- |
| libsystemd: `sd_notify`, journal | daemons | low |
| `.service` unit files (subset) | Arch packages that install services | medium |
| logind over D-Bus (`org.freedesktop.login1`) | Wayland compositors, sessions, GPU access | high |
| udev / libudev | device discovery (alternative: eudev) | medium |

Users may swap in real systemd later; that requires cgroups v2, namespaces and fanotify.

## Desktop

- **OchraWM:** own Wayland compositor built on Smithay, XWayland for X11 apps. Default look:
  Material 3 Expressive; other styles available.
- **Shell** (panel or dock, start menu, quick settings, notifications) are separate programs
  talking to the compositor via layer-shell. Windows-like layout by default; macOS-like
  layout selectable.
- **Toolkit:** iced (MIT) for system apps and the shell, own M3E theme. egui only for
  developer tools. Later: M3E theme for GTK and Qt, accent colour via xdg-desktop-portal.
- **Ochra Welcome:** first-login configurator — layout, style, startup apps, environments
  (`docs/installer.md`, with a clickable prototype). One set of keyboard shortcuts, whatever the
  layout.
- **Recipes:** declarative TOML files describing an environment (e.g. Affinity via Wine: fonts,
  DXVK/vkd3d). A recipe shows its changes before running. The program itself always comes from
  its maker, never from our servers: where the maker wants people to sign in or to pay, the recipe
  opens the official page, and after the download it checks the publisher's signature and installs
  the program.
- **Widgets, desktop mascots, live wallpapers** — optional, off by default. Wallpapers are
  shaders + video + a scene manifest only (no HTML/JS), and pause when hidden or on battery.
- **Accessibility** from the start, as a requirement of OchraWM and every system app: a
  feature that cannot be used with it is not done.
  - Screen readers: every app exposes its widgets through AT-SPI (iced through AccessKit),
    so Orca works; the compositor's own dialogs too, Ochra Guard's prompts included.
  - Everything works from the keyboard alone, with a visible focus.
  - High contrast, large text, reduced motion, colour filters, a screen magnifier, sticky
    and slow keys.
  - Checked in tests, not only by hand.

## Windows applications

One GUI app installs and manages Windows programs and picks the route automatically:

| Route | When | Pros | Cons |
| --- | --- | --- | --- |
| Wine (one prefix per app) | default for programs | light, good GPU via DXVK | some programs fail |
| Proton | games, also outside Steam | best game compatibility | games only |
| Windows in a VM | when Wine and Proton fail (e.g. Office) | near-full compatibility, isolated | no real GPU, at least 4 GB RAM, some anti-cheats block VMs |

- Route chosen from the recipe database; unknown programs try Wine first and offer the VM on
  failure.
- The VM starts with the first Windows app and suspends when none is used.
- Folder access for the VM goes through Ochra Guard.
- Windows requires the user's own legal licence (IoT LTSC is not sold to individuals).

## Ochra SDK

Own API for applications, in userspace (as `windows.h` is userspace on top of NT): a crate
with M3E widgets on iced plus D-Bus interfaces for accent colour, quick-settings tiles,
widgets and recipes. Apps built with it also run on ordinary Linux with fallbacks.

## Kocur Link

Open, documented protocol for the owner's devices (KocurDeck, keyboard, KocurLeds): pairing
pop-up, settings inside OchraOS Settings, firmware updates with system updates, accent colour
synced to room lights. Devices authenticate with a cryptographic signature.

## Lightness budget

| State | Budget (used memory, excluding cache) |
| --- | --- |
| Kernel + init, no GUI | under 64 MB |
| Idle desktop (OchraWM + shell) | under 500 MB |

Measured in CI; a change that exceeds the budget fails the build. Services start on demand,
no telemetry (crash reports only if the user turned them on, each shown before it is sent), the
compositor redraws only damaged regions, system apps are native Rust.

## Principles

- **Close means close.** Closing the last window ends an app (this can be switched off).
  Background apps must ask (via Ochra SDK) and are listed with a toggle; nothing starts by itself
  without consent.
- **Updates never interrupt.** A/B installs in the background, no forced restarts, throttled
  while a game runs.
- **Nothing pushed on the user.** No ads, no suggested apps, no forced online accounts.
- **Old hardware is a first-class citizen.**
- **One Settings app,** searchable, plain language, every option links to the manual.
- **Open instead of closed ecosystems.**

## Components

Write our own only what gives OchraOS its character; reuse proven pieces.

| Group | Own components |
| --- | --- |
| Boot and kernel | `ochra-kernel`, `ochra-boot` |
| System services | `ochra-init`, `ochra-journal`, libsystemd compatibility, `ochra-logind`, `ochra-guard`, `ochra-portal`, `ochra-update`, `ochra-box`, `kocur-link` |
| Desktop | OchraWM, `ochra-shell`, `ochra-greeter` |
| Applications | installer, Ochra Welcome, Settings, file manager, terminal, task manager, OchraStore (optional), Windows apps manager, text editor, `ochra-crash`, recovery mode |
| Developer tools | `xtask`, syscall tests, RAM budget check, `ochra-build`, release script, Ochra SDK, recipe format, docs (mdBook), `ochra-forge` (custom ISOs, idea) |

Reused: NetworkManager or iwd, PipeWire, greetd, `sudo-rs`, polkit, Flatpak, Wine, Proton,
FreeRDP, QEMU, mpv, Firefox or Chromium, Smithay, iced.

## First boot and crash screen

- First serial output: ASCII-art cat in ochre and pine colours, not "Hello, world".
- Stable crash screen: Selenit the Devon Rex, a QR code, full log saved in the background.
- Beta/Nightly crash screen: registers, symbolised backtrace, last syscalls, commit hash.
