# Security

Security is priority number one.

## Basics

- **Accounts:** the first user is an administrator. Login via greetd with an iced front-end.
- **Privilege elevation:** `sudo-rs` in the terminal, polkit in the GUI. The user picks the
  confirmation style: password, UAC-style click, or a hardware key touch. The dialog is drawn
  by the compositor, so no app can click or fake it. No "no confirmation" mode by default.
- **Disk encryption:** enabled by default in the installer, can be unticked (from stage 7).
- **Updates:** A/B images signed with Ed25519 and verified before install, and again at every start,
  also with Secure Boot off. An old version with a known hole does not start any more once its
  successors are in place (`docs/updates.md`, "No way back to an old version").
- **Kernel:** SMEP/SMAP, KASLR, W^X, `unsafe` confined to one crate.
- **W^X for processes:** by default no user memory is writable and executable at once (ELF
  segments give `ENOEXEC`, `mmap`/`mprotect` give `EACCES`). JIT compilers get an exception
  per application through Ochra Guard (see below).
- **Memory of other programs:** every page a program gets is zeroed right before; a page
  shared since `fork` is copied before anyone writes to it, by one path for the program's
  own writes and the kernel's, and no CPU keeps an old writable entry (`docs/memory.md`). The
  tests look for old data and for races like "Dirty COW".
- **Running out of memory** ends or refuses the programs that ask for more; it never stops
  the kernel (`docs/memory.md`).
- **AVX state:** CR4.OSXSAVE stays off until the kernel saves the extended state with
  `xsave` on task switches; until then programs see no AVX (CPUID reports OSXSAVE clear), so
  they cannot leave AVX registers to leak into another process.
- **SMAP and the AC flag:** user programs may set RFLAGS.AC, and an interrupt does not clear
  it, so every kernel entry clears it (as Linux's `clac`); otherwise SMAP would be off while
  the kernel handles an interrupt from such a program.
- **Signal frames:** `rt_sigreturn` takes registers from user memory, so only the flags a
  program may set itself are restored (interrupts stay on, I/O privilege stays 0), the
  selectors never come from the frame, unsupported MXCSR bits are cleared before `fxrstor`,
  and an instruction pointer in the kernel half becomes the program's own fault.
- **User and group IDs:** a process may change its IDs with `setuid`, `setresuid`,
  `setgroups` and the rest, by Linux's rules. There are no capabilities yet: an effective
  user ID of 0 has every privilege, any other none (`CAP_SETUID`, `CAP_KILL`… come to the
  same for the usual cases). Once the IDs differ, the checks that depend on them apply as on
  Linux: `kill` only to processes of the same real or saved user (`SIGCONT` within a
  session), `access` as the real user, new files owned by the effective one.
- **setuid and setgid bits:** `execve` ignores them, so no program gains privileges by being
  run; it copies the effective IDs to the saved ones, as Linux does. The bits come with
  real accounts, together with the rules that keep them safe (no new privileges, secure
  environment for the dynamic linker).
- **One access decision:** every file access is decided in one VFS function (`may_access`,
  see `docs/vfs.md`), with a hook for Ochra Guard that can only refuse, as Linux security
  modules do. What the hook still lacks: "What the hook of today lacks", below.
- **Writing to disks:** until ext4 journalling exists, OchraOS writes only to virtual disks
  (tests); a real disk is never written. A filesystem is not mounted for writing when it
  has a feature OchraOS only reads (`EROFS`), or one Linux would not write either: an
  unknown read-only compatible feature, or a journal that needs recovery (`EINVAL`). One
  marked read-only (the `read-only` feature) is mounted read-only. A filesystem mounted
  for writing is marked "not clean" until it is unmounted cleanly. The same holds for the
  root disk: `root=… rw` on a disk that is not QEMU's mounts it read-only, as Linux does
  after `EACCES`.
- **DMA without an IOMMU (known limitation):** devices (NVMe, AHCI, later network and GPU)
  can read and write any physical memory, since VT-d / AMD-Vi is not used yet. A malicious
  or broken device, or a Thunderbolt/PCIe device plugged in, is not contained. Planned:
  IOMMU page tables per device before untrusted external devices are supported.
- **Meltdown:** user page tables map the kernel half (supervisor-only) for now. Before
  OchraOS runs on a CPU affected by Meltdown (e.g. Haswell, as in the ThinkPad T440p), the
  kernel needs KPTI (separate user page tables without the kernel), switched off when
  `IA32_ARCH_CAPABILITIES` reports `RDCL_NO`. Not implemented yet.
- **No `TIOCSTI`:** the ioctl that pushes characters into a terminal's input, as if typed,
  is not implemented and always fails with `EIO` (what Linux 6.2+ answers when
  `dev.tty.legacy_tiocsti` is 0). A program that can write to a terminal must not be able to
  type commands into the shell that reads it.
- **`/proc` of other processes:** `/proc/<pid>/environ`, `fd/` and `maps` of another process
  are shown only after a check modelled on Linux's `ptrace_may_access` (same user and no
  set-ID transition, or root).
- **No kernel addresses for programs:** fields of `/proc` that would show them are always 0, as
  in Linux (`kstkeip`, `kstkesp`, `wchan` in `stat`); nothing in `/proc` or `/sys` reveals where
  the kernel lies (KASLR). An address is never an identifier that a program can see either, such
  as an inode number: it helps an attack on the kernel's heap, and it comes back for something
  else once the memory is used again. What has no number of its own gets one from a counter, which
  tells in which order things were made and no more. Pipes did it wrong until 2027-01-01. Now
  `userspace/tests/addresses.c` looks at one of every kind of descriptor and at all of `/proc`.
- **Firewall:** at first no service listens externally; nftables compatibility later. The one
  exception is SSH on the server edition: only with a key, never with a password, and not at all
  until there is one. Images contain no password, no key and no host key
  (`docs/architecture.md`, "The headless disk image").
- **Accessibility** is a requirement of the desktop from the start, not an add-on: a system
  that some people cannot use safely is not secure for them. See `docs/architecture.md`
  (Desktop).

## Ochra Guard

Data protection modelled on macOS TCC, but permissions belong to a **process**, not an application
— consent for one terminal command does not leak to the next. Enforced in the kernel, so it
applies to root too. A plan: nothing of it exists yet but the hook in the VFS.

| Level | Examples | Rule |
| --- | --- | --- |
| Free | workspaces (e.g. `~/dev`), Downloads, `/tmp`, `/var` | no prompts |
| Private | Documents, Pictures | ask once per program, remembered |
| Autostart | shell start-up files, user services, `authorized_keys` | reading is free; every change asks, and the prompt shows it |
| Secrets | browser cookies and passwords, SSH and GPG keys, password managers | owner app only; others ask on every access, consent expires after minutes, never "always" for generic tools |
| System | `/usr`, system configuration, Guard's own rules (wherever they are) | signed system services only; in Classic also pacman (below) |

- Consent scopes: "this command only" (default), "until this terminal tab closes", "always for
  this program". The prompt shows the full command line.
- **Choosing a file is consent.** A file that the user picks in the system's own "Open" dialog
  (`ochra-portal`) is handed to the program without another question. That is the normal way for
  applications of the desktop, and the reason why there need not be many prompts.
- A prompt is about a level or a folder, never about single files: `grep -r` in Documents asks
  once.
- **Secrets + network:** a process that read secrets (and its children) must ask before sending
  anything over the network. What this can and cannot do: see "Passing things on".
- **Wine:** no `Z:` drive mapping of `/` by default.
- **JIT (writable and executable memory):** an exception to W^X granted per application with the
  user's consent (like macOS's `allow-jit` entitlement). Ready-made profiles for Wine/Proton
  (Windows programs often allocate `PAGE_EXECUTE_READWRITE`) and the JVM. Implemented together
  with Wine (stage 7).
- Audit log in Settings with revocation; a weekly privacy summary.
- Camera, microphone, screen capture, location: consent + indicator in the panel.
- Clipboard: readable only by the focused application.
- **User namespaces** (stage 7) only with consent: inside one, a program is root over its own
  namespace, which on Linux has exposed many kernel bugs to unprivileged users. Flatpak and
  Chrome's sandbox get ready-made profiles; anything else asks.
- Later: per-app outbound firewall (Little Snitch style).

### When, and what the kernel needs now

| | Possible from | In the kernel, before that |
| --- | --- | --- |
| Other programs' processes | the rules: with the first debugger that runs (not planned yet); losing consents: stage 7 | a rule from now on: `ptrace`, `process_vm_*` and `/proc/<pid>/mem` do not exist, and whoever adds them asks `may_inspect` first. **Preparation 4** |
| Who a program is | stage 7 (packages) | **preparation 3** |
| Autostart | stage 7 | **preparation 1:** the hook has to know where a file is |
| Use of keys | the agents' sockets: stage 5; consent: stage 7 | the other end of a socket is remembered as an identity, not a number (P4a3); **preparation 1** for `connect` |
| Keyboard and input | stage 6 (evdev, sessions) | nothing |
| Without a desktop | services, in their unit file: stage 5; commands: stage 7 | nothing |
| How a prompt behaves | stage 7 | **preparation 2:** the hook has to be able to wait |
| When Guard is not running | stage 7 | nothing |
| Passing things on | stage 7 | nothing |
| Ransomware | pausing: stage 5 (cgroups v2); old versions of files: stage 7 | nothing |
| AI agents | stage 7 | nothing |
| Local network | stage 5 (`connect`); prompts: stage 7 | **preparation 1** for `connect` |
| YOLO Mode | stage 7 | nothing |
| pacman in Classic | stage 7 | nothing |

### What the hook of today lacks

`policy_hook` in `kernel/src/vfs/permission.rs` is asked after the mode bits, and can only refuse.
That is right. But it gets only the file's metadata, the caller's user and groups, and read, write
or execute. Found by reading every place that asks it (2027-01-01; nothing is changed yet):

| Missing | Today | What goes wrong with it |
| --- | --- | --- |
| **who:** the program | the user and the groups | all programs of a user look the same |
| **where:** the place of the file | its metadata; for a new name only that of the folder | levels are folders and names. Renaming a file to `.bashrc` looks like "writes to the home directory" |
| **what:** the kind of access | read, write, execute | creating, renaming and deleting are all "writes to the folder"; starting a program and passing through a folder are both "execute" |
| **whether it is meant** | `access` and `utimensat` ask just like `open` | a prompt for something that nobody does |
| **leave to wait** | `unlink` and `rmdir` ask under the lock of the folder, `rename` even under the one lock for all renames | while one prompt is open, nobody in the whole system could rename a file |

And some do not ask at all:

- **`link`** looks only at the folder for the new name, not at the file. A second name in `~/dev`
  for a file in Documents, and the file is Free. (On one filesystem, as in Classic. Linux has
  `fs.protected_hardlinks` for a similar reason.)
- `chmod`, `chown` and setting times only compare the owner; `mount`, `umount`, `chroot` and `mknod`
  for devices only ask whether the caller is root. All of these are ways around a level.
- Mapping code from a file (the program loader, `mmap`, `mprotect`), which is how a foreign
  library gets in.
- `stat`, `readlink` and `O_PATH`: this stays so. Who knows a name may see that the file is there
  and how large it is; to list a folder is to read it, and asks.

**What to prepare early,** so that not half of the kernel has to change later. None of it has a
policy, and no program sees a difference:

1. **One question for all.** Instead of three arguments one small structure: the program, the
   place (a `Path`, or a folder and a name), the kind of access, and whether it is meant. All of
   the places above ask it: about twenty. Every file or socket syscall that is added until then
   makes it more.
2. **First ask, then lock.** The question comes before any lock. Under the lock there is only a
   look whether these are still the same files; if not, it starts again. So a question may take a
   minute. Only `rename`, `unlink` and `rmdir` have to change.
3. **A field for the program's identity** in the record of a process: `execve` sets it, `fork`
   passes it on. Empty until there are packages.
4. **`may_inspect` moves** from `/proc` to the processes, and is told what for: to look, or to
   steer. Today it lets root do everything, so Guard has to be asked after it, for root as well.

When: 1 and 2 are the first step of stage 5, before sockets with names, `connect` and `ochra-init`
add their own places; 3 and 4 go along with them, as they are small. Everything else can wait for
stage 7: the levels, the rules, the prompts, and remembering the level of a folder, so that not
every `open` has to walk up the tree.

`access` is answered with "yes" where a prompt could still allow it. With "no", a program that
looks first would never open the file, and nobody would ever be asked.

### Other programs' processes

Consent for a program is worth nothing if another one can steer it from inside.

- `ptrace`, `process_vm_readv`, `process_vm_writev` and `/proc/<pid>/mem` follow Linux's rules
  (same user, not after a change of user), and then ours:
  - **A program that is looked into loses its consents,** until it starts anew. What it does then,
    it does for the one who steers it. New questions say so: "firefox, controlled by gdb".
  - **Programs that own secrets** (browsers, password managers, key agents) and Guard itself are
    not for looking into. For the first three the user can allow it once; for Guard nobody can,
    root included.
- **A program with a foreign library loses its consents, too.** `LD_PRELOAD` is only one of the
  ways in, and the kernel does not carry it out: the loader in user space does. What the kernel
  sees, in every case, is code that is mapped. So a program keeps its "always" only as long as all
  code in it comes from its own file or from signed packages. Anything else, and it goes on
  without consents and has to ask. A library from `LD_PRELOAD` is mapped before the program's
  first own instruction, so there is no moment in between.
- Code that a program makes itself (JIT) is its own: that is what the exception for JIT is for.

What that does to ordinary programs:

- **gdb, strace, debuggers in IDEs work** for programs out of a workspace: those have no consents
  to lose. `strace` of a program from `/usr` works as well; it only asks for private files again.
- `gdb -p` or `strace -p` on a browser asks first. On Linux it just works.
- Crash handlers that look into their own program (Chrome, Firefox) are the same program: allowed.
- Programs with plugins as libraries in the home directory (python modules in a venv, VS Code
  extensions, games with Steam's overlay) are asked each time, as "always" does not hold for them.
  A program's own plugin, such as Widevine in Firefox, can be listed in its profile.
- **Not covered:** scripts that a program loads by itself: modules of python and node (also
  through variables such as `PYTHONSTARTUP` and `NODE_OPTIONS`), macros in documents, `.vimrc`. To
  the kernel those are just files that are read.

### Who a program is

"Always" needs a name that an update does not change and an attacker cannot take.

| Program from | It is | After an update | After a swap of the file |
| --- | --- | --- | --- |
| the system image (Stable) | package + our signature | the same | cannot happen: the image is signed |
| a package (Classic) | package + the signer's key | the same | another program: its hash is not the one from the signed package |
| Flatpak | application ID + the key of its source | the same | as above |
| anywhere else | path + hash | **another program, asks again** | another program |
| a script | interpreter + path + hash of the script | asks again | another program |

- Guard keeps the hashes of a package's files when it is installed, on the level System. pacman's
  own list (`/var/lib/pacman`) is not signed, so it does not count.
- So programs that one builds oneself ask again after every build. In a workspace nothing asks
  anyway.
- The kernel keeps the hash of a program together with its pages in memory, and forgets it when
  somebody writes to the file. Without that, starting a browser would mean reading 200 MB each
  time.
- `python script.py` is the script; `python -c …` and `bash -c …` are nobody, and get only "this
  command".

### Autostart

Who can change what starts by itself comes back after every reboot, and with the user's own shell
around it. So changing it asks each time, even for programs that may do everything else in the
home directory: `.bashrc`, `.profile`, `.zshrc`, `.zshenv`, `config.fish` and `conf.d`, user
services and timers, `~/.config/autostart`, `environment.d`, `~/.ssh/authorized_keys`, and
`~/.ssh/config` and `~/.gitconfig`, which can both name programs to run.

- The prompt shows **the lines that change**, not just the name of the file.
- Installers such as rustup, nvm or conda add a line to these files. They will ask; that is the
  point.
- It counts for the name, so "write a new file and rename it", as editors do, asks too.

### Use of keys

To sign with a key is as good as to have it, for as long as one can ask. So the sockets of
`ssh-agent`, `gpg-agent` and password managers are secrets like the key files: connecting to them
asks.

- The prompt can name the program and the key. Where the login goes to, only the agent knows, and
  only if the SSH client tells it (OpenSSH 8.9 and later). So later an own agent that asks by
  itself ("git wants to log in at github.com").
- `git push` from the user's own terminal: "until this terminal tab closes" is meant for this.
- **Forwarded agents** (`ssh -A`): the one who asks is on another computer, and here it is always
  `ssh`. Off by default, and every use asks.

### Keyboard and input

- Programs get keys only while they have the focus. `/dev/input` belongs to the session service,
  which gives it to the compositor and to nobody else (stage 6). Reading all keys (for shortcuts
  that work everywhere, push to talk) and making input (`uinput`, the compositor's protocols for
  it, the accessibility interface) needs consent.
- **Screen readers work from the first screen on:** installer, login, Ochra Welcome. Orca is part
  of the signed system and has its consents from the start; the user switches it on with a key,
  and no prompt stands in between that they could not read. Guard's own prompts can be read and
  answered with it.
- The accessibility interface shows the text of all windows and can press all buttons. It is as
  powerful as the keyboard itself, and its prompt says so.
- **Not covered:** programs for X11 under XWayland can read the keys meant for each other, as X11
  has no notion of this. They cannot see those of Wayland programs.

### Without a desktop

On a server or over SSH nobody sees a window. There the requests wait in a list:

- `ochra-guard requests` shows who asks for what, since when, and from which terminal.
  `ochra-guard allow` with the number of a request answers it, and `ochra-guard allow <program>
  <folder>` gives a consent beforehand.
- **A program in a terminal waits two minutes,** as with a window, and then hears "no". The
  request stays in the list for a day. Whoever allows it later need not start the program again:
  its next attempt works.
- Services get what they may use from their unit file, which root writes (level System). They
  never wait, and hear "no" at once.
- Names and command lines are shown with their control characters made visible. Otherwise a
  program could draw over the list, and have another request allowed than the one that is read.

**How does Guard tell the user from a program that runs in their terminal?** That one can start
the same command, and it can write to the terminal what it likes. So all three of these have to
hold:

1. **The login shell itself has started `ochra-guard`,** in the foreground: its parent is the
   shell that `sshd` or `login` started, and that shell was not looked into (above). A program
   further down is a child of something else. What the shell does at start is protected as
   Autostart.
2. **The keys come from a person.** The other end of the terminal is held by `sshd`, the console
   or the signed terminal emulator. In `tmux`, `screen` or `expect` it is held by a program of the
   user, which can type by itself.
3. **The user confirms** with the password of `sudo`, or at the computer itself with a touch of a
   hardware key. Who has no password yet (a server that was set up with an SSH key only) sets one
   first. Meanwhile the kernel gives the terminal to `ochra-guard` alone: nobody else reads from
   it or writes to it.

**In `tmux` and the like the command refuses, and says what to do:**

```
Consents cannot be given inside tmux, because tmux can type by itself.
Open a second SSH session without tmux and run:  ochra-guard requests
Your program goes on waiting, or asks again.
```

- The third one alone would not do: a program could draw the same question before and keep the
  password. It could still do that, but the password alone is then no use to it: it cannot be the
  shell's child.
- Stronger, and simpler: a hardware key with its own display, or the prompt on the user's phone or
  desktop. To be thought about with Kocur Link.

### How a prompt behaves

- After **two refusals** of the same question the program is not asked about any more: it gets
  `EACCES` at once, until the user changes that in Settings. Otherwise it would only have to be
  annoying enough.
- "Allow" works only after a second, is never the default, and neither Enter nor Space reaches it
  by accident: somebody may be typing at the moment the window comes up. For a screen reader the
  second starts when the question has been read out.
- The program waits in its `open`, as for a slow disk. A signal ends the wait. **No answer within
  two minutes is a refusal, but it does not count as one of the two:** nobody has said no. The
  next attempt asks again.
- Programs are not made for this: one that opens private files in its main thread stands still
  while the prompt is there. macOS has the same problem.

### When Guard is not running

- The kernel refuses what it has no answer for. What was decided before holds on until it expires.
  The system itself needs no consents, so it starts, and somebody can log in and look.
- `ochra-init` starts Guard again. If it crashes again and again, the desktop says so.
- **Its rules are changed by Guard alone, not even by root.** That means more than one file:
  - writing to the file, renaming it, mounting something over it or over its folder;
  - writing to the disk below a mounted filesystem (`/dev/nvme0n1p3`), which Linux lets root do;
  - looking into Guard's process, or stopping it: no signal from outside reaches it but from
    `ochra-init`;
  - loading code into the kernel: there are no modules, no `/dev/mem`, no `kexec`, and if they
    ever come, they ask here first.
- **Not covered:** who starts another system on this computer can change the file. Against that
  there is the encryption of the disk.

### Passing things on

Consents are checked when a file is opened. Who has it open can read it, as everywhere in Unix.

| A program with consent passes on | What happens |
| --- | --- |
| the open file to a child (`fork`, `execve`, `cmd < file`) | works: it is the same command, which the prompt has shown |
| the open file to another program (`SCM_RIGHTS`, `pidfd_getfd`) | private: works, as portals do it. Secrets: refused, unless that one has consent, too |
| what it has read: in a file, a pipe, shared memory, over D-Bus | **not prevented** |
| what it does on request, such as a file manager with a D-Bus interface | **not prevented;** such programs must ask whom they work for |

- After a revocation files that are open stay open, and mapped ones stay mapped. The way to be
  sure is to end the program; Settings offer that.
- **Secrets + network** follows a process and its children, and what they write into pipes and
  socketpairs, so `cat key | curl` asks. The program that owns the secret is left out: `ssh` may
  use the network. It does not follow files, shared memory and sockets with names, D-Bus among
  them: the first message to the desktop would mark every program on it. So it stops mistakes and
  simple malware, not two programs that work together. Everything else would mean to follow every
  byte, which no system for daily use does.
- A descriptor that is refused on its way through `SCM_RIGHTS` does not arrive, and the message
  says that something is missing (`MSG_CTRUNC`), as with Linux's security modules.

### Ransomware

Only the level Private. Workspaces (`node_modules`, build directories), `/var` and `/tmp` are left
out: there programs rewrite thousands of files every day.

- **Deleting many files raises no prompt.** They can be brought back for 30 days, within 5 % of
  the disk; the oldest go first. Deleting then is only a move, and costs nothing. When the disk is
  full, real files win. Who wants a file gone for good says so, in the file manager or with a
  command.
- **A program is paused** when it turns the content of many files *of different kinds* into data
  that look random. Photos and archives look random anyway, so what counts is the change: a text
  or a document that became noise, or a picture that is none any more. A new file full of noise in
  place of a deleted one counts the same.
- **Paused, not killed:** the whole tree of processes stands still (the freezer of cgroups v2,
  which the program cannot tell from a slow computer). If the user says that it is fine, it goes
  on where it was. Its network connections may have timed out by then.

**What can be brought back:**

| What happened to the file | Up to 64 MB | Larger (films, disk images, databases) |
| --- | --- | --- |
| deleted | yes | yes, if it fits into the 5 % |
| replaced: a new file was written and renamed, as most programs do | yes | yes, if it fits into the 5 % |
| overwritten or shortened in place | yes, it was copied before the first change | **no. Not protected** |

- **Larger files are not protected from being overwritten.** ext4 has no cheap copy: 20 GB would
  have to be written before the first change. With Btrfs (after stage 8) it is free, for all
  sizes.
- A file that is larger than the whole 5 % is gone at once when it is deleted (on a disk of 500
  GB, from 25 GB on). The file manager says so before. A command like `rm` cannot.
- Large files push each other out: who deletes a hundred films quickly gets back only the last
  ones.
- Will ask without need: encrypting a folder in place by hand. Backup programs (restic, borg) will
  not: they leave the originals alone.
- **Not covered:** who encrypts slowly, or only small parts of each file. And what leaves the
  computer before: against theft there are the consents, not this.

### AI agents

A ready-made profile for programs such as Claude Code, which run commands that somebody else may
have talked them into: a text on a web page, an issue, a file in the project.

- A profile is a **ceiling for the program and everything it starts.** `bash`, `git` and `npm`
  under an agent get no more than the agent, whatever consents they have elsewhere. Nobody gets
  out from under it.
- Without asking: the project's folder, its own settings and cache, reading the system. Never:
  secrets, Autostart, Guard's rules. Everything else asks, and the prompt says "Claude Code, by
  way of npm".
- Network: its own service and the package registries are in the profile; other addresses ask once
  each. `git push` uses a key, so it asks.
- An agent cannot allow itself anything: its shell is not the login shell (above).
- In the kernel it is the same thing as Landlock, by which Linux programs limit themselves. So
  Landlock's syscalls come along with it, in stage 7 next to seccomp; the agents' own sandboxes
  (bubblewrap) then work as well.
- **Not covered:** what the agent writes into the project. Somebody will run that, outside of the
  profile.

### Local network

Printers, routers, cameras and other people's computers trust whoever is in the same network. So
connecting to private and link-local addresses, multicast and broadcast asks once per program.
Internet addresses do not.

- Without asking: the gateway as a way to somewhere else, and port 53 of the name servers that the
  system uses. These are mostly the router at home, and C libraries ask them from within every
  program.
- Will ask: looking for printers and TVs, Steam's downloads from a computer nearby, KDE Connect.
- `ssh`, `ping` and the like from a signed package, typed into the login shell: the user has just
  named the address, so there is no prompt.
- Services on a server are in no one's way: their unit file says it.
- The computer itself (`127.0.0.1`) is not part of this, although programs there can be just as
  trusting.

### YOLO Mode

For those who want no questions. It answers all of them with "yes".

- In Settings at the very bottom, not in Ochra Welcome and not in any prompt. It is switched on
  with a password or hardware key, in a dialog of the compositor; no command does it. A mark in
  the panel stays as long as it is on.
- **It starts only after a wait,** with a cancel button, so nobody is talked into it in the heat
  of a moment. How long depends on the profile of the account: about **30 minutes for developers,
  4 to 6 hours for everybody else.** The profile is new, and so far it decides nothing but this.
  Who does not choose one is "everybody else".
- **Changing the profile never shortens the wait.** One that has begun goes on as it was. And for
  a new one the developers' profile counts only after the longer wait has passed once; otherwise
  "cancel, change the profile, begin again" would be the way around.
- Only the time counts that the computer is on, by the kernel's own clock. The time of day can be
  set by root.
- **Never switched off by it:** the protection of other programs' processes, and that of Guard
  itself and its rules ("When Guard is not running"). Otherwise a program could use the time to
  stay.
- The audit log goes on.

### pacman in Classic

Only signed services change the level System; but in Classic the user installs packages right into
`/usr`. The way out is not an exception for pacman. It is as good as one for everybody with root,
who can start the real pacman with options of their own: `--hookdir` runs any script, `--config`
switches the checks off.

**Guard runs the installation.** `pacman` in the terminal is a small front of ours. It hands its
arguments to Guard, and Guard starts the real, unchanged pacman in a clean room: with an
environment of its own (no `LD_PRELOAD`, no `BASH_ENV`), the configuration from the level System,
a `/tmp` that nobody else sees, and no way to look into it from outside. Before anything is
written, Guard has done its own checks and asked everything that can be known beforehand.

**1. Which packages**

| Package | What happens |
| --- | --- |
| signature good, by a key that is on the level System | no question. Guard checks it itself, so `SigLevel = Never` changes nothing |
| no signature, or one that nobody here trusts (the AUR, built on this computer) | **a question, not a refusal** |
| older than the one installed | a question: its signature is good, but so are its known holes |
| Guard, the kernel and the programs of the level System | only with **our** signature, not with Arch's |

The question for a package without a trusted signature shows:

- its name and version;
- **where it is from,** in two parts: what Guard knows itself (the file, and which program has
  made or downloaded it), and what the package says of itself (packager, web address), marked as
  "not checked";
- whether it has an install script or hooks, with a button to read them;
- **whether it adds something that runs by itself or as root:** a service or timer, autostart, a
  program with the set-user-ID bit or with file capabilities, a rule for `sudo` or polkit. Each is
  named, as in "adds a service that runs as root: `foo.service`";
- what it replaces.

The consent is for this one package, by its hash. The next version asks again.

**Many packages are one question.** An update of fifteen packages from the AUR is one window with
a list, not fifteen windows: a line for each, with its name, where it is from, and marks for
scripts, services and root. Those with such a mark are at the top. Each can be opened and each can
be taken out. "Allow" is for exactly the packages in the list, each by its own hash: if one of the
files is changed afterwards, or another one is added, that one asks again.

**2. What may be written**

| Who | May write |
| --- | --- |
| pacman | the files in the packages' lists. Guard compares them with the hashes in the lists afterwards, and only then they count as the package's |
| install scripts and hooks of the packages | nothing in System by themselves. They may start the **makers** |
| a maker: a known tool that makes files which are in no package | its own files, and no others (below) |
| anything else | a question with the script, the command and the path; the answer is kept for this package's hash |

That last question can come in the middle of an installation, as nobody knows beforehand what a
script does. After a "no" the script fails and pacman goes on, as it does on Arch when a script
fails.

Makers are on a list that comes with the system and is signed with it:

| Maker | Its files | Are they code? |
| --- | --- | --- |
| `ldconfig` | `/etc/ld.so.cache` | no, but it says which libraries are loaded |
| `locale-gen` | `/usr/lib/locale/` | no |
| `gtk-update-icon-cache`, `update-mime-database`, `update-desktop-database`, `glib-compile-schemas` | their caches in `/usr/share/` | no |
| `systemd-sysusers` | new accounts for services in `/etc/passwd`, `group`, `shadow`, `gshadow`; existing lines stay as they are | no |
| `mkinitcpio` or `dracut` | `/boot/initramfs-*` | **yes, and it runs before Guard does** |
| `depmod` | `/usr/lib/modules/*/modules.*` | no |
| `dkms` | `/usr/lib/modules/*/updates/` | **yes, for the kernel** |

- Guard starts a maker with the command line from the list, and it can read only from the level
  System. So root cannot tell `ldconfig` to take libraries from `/tmp`.
- What a maker has written gets no signature. It is marked as "made on this computer", with its
  hash, so a later change is noticed. Programs need more than that to keep an "always": code made
  here counts as foreign.
- **DKMS:** OchraOS loads no kernel modules, so what it builds lies there and does nothing. If
  modules come with the drivers of stage 8, one that was built here needs the computer's own key
  (see "Signing keys"), and every single one asks, as it may do what the kernel may, Guard
  included.

**3. Hooks that come from elsewhere**

- Hooks in `/etc/pacman.d/hooks` and from `--hookdir` need **a consent of their own,** for the
  hash of the hook file and of the script it starts. Without it pacman goes on without that hook,
  and says so.
- That counts as well for a file there that only switches off a hook of the system (the same name,
  or a link to `/dev/null`): without the hook for the initramfs the next start may fail.
- Hooks that a package without a trusted signature brings are shown in the question for the
  package. They would run at every later installation.

**4. Keys and repositories**

A package with a trusted signature asks nothing. So whoever may add a key may install anything,
and a new key is a larger step than any single package.

- **The first keys come with the system.** Its image, signed by us, has the main keys of Arch
  Linux, and the keys of its packagers that enough of the main keys have signed (Arch's own rule:
  three). They are on the level System, in a list of Guard's own. pacman's keyring
  (`/etc/pacman.d/gnupg`) is not asked, as anybody with root can change it.
- **Who keeps the list up to date:** the packagers' keys come from Arch, in the package
  `archlinux-keyring`. Guard takes a new one without a question only if it follows Arch's rule and
  the package itself has a trusted signature. Which main keys count is decided by OchraOS alone,
  in a package with our signature. A key that was withdrawn stops counting at once, and asks
  nobody.
- **A new key from anywhere else** (`pacman-key --lsign-key`, or a package that brings a keyring
  along) **needs a consent of its own,** with the password or hardware key:

  > The owner of this key will be able to install programs on this computer without asking you,
  > now and later, and with root's rights.

  Below it are the key's fingerprint, the name it gives itself ("not checked"), and the repository
  it is for. It counts for that repository only. Settings show all such keys, and take them away
  again.
- **A new repository** in `pacman.conf` asks in the same way, with its name, its address and its
  key. One without signatures can be added, too, but then each of its packages is a package
  without a trusted signature, and asks.
- **Nobody takes over a package unnoticed:** if a package from an added repository would replace
  one that came from Arch or from us, that is a question, even with a trusted signature.
- A consent for a package is never one for a key. And as the list of keys is one of Guard's rules,
  YOLO Mode does not answer this question.

**Is it tight? No.** It is tight against root from outside: nobody gets to write to `/usr` by
starting pacman in a clever way. It is not tight against what is installed:

- **An install script has root's rights everywhere but in System,** and the makers work with what
  its package brings. Who trusts a packager trusts them with everything but Guard, as on every
  distribution.
- **A package that was allowed without a signature stays.** From then on its programs, services
  and hooks are part of the system. The question is the last chance to say no.
- **The initramfs runs before Guard.** Who can change what goes into it (a package, or somebody
  with a consent for `/etc/mkinitcpio.conf`) is there first at the next start. Only Stable has an
  answer to that, with its signed image.
- **Nobody can say that a made file is right,** only that it has not changed since.
- Programs that use pacman's library directly (`pamac`, PackageKit, and with it KDE's Discover) do
  not go through the front. They hear "no" until they are changed to ask Guard.

`sudo vim /etc/fstab` is a change of the system configuration by hand: it asks, for this command,
in both modes. In Stable the change goes to the data partition.

### Where this is not as on Linux

With SELinux or AppArmor most of it can happen on Linux, too, so programs can cope with it. But:

- **Root may hear "no":** opening a private file (`EACCES`), writing to a disk below its mounted
  filesystem, looking into Guard or killing it (`EPERM`). Backup programs that run as root need a
  consent, once.
- `open` may take as long as a person needs to answer.
- `access` may say "yes", and `open` "no" a moment later.
- Attaching a debugger to a program that owns secrets asks first.

### What Guard does not do

- **No antivirus.** A list of known malware is always late, and a scanner that reads everything is
  itself a target.
- **No blocking of downloads.** A program from the internet starts like any other, but it has no
  consents. What it wants, it has to ask for.
- It does not protect from a program that the user allows everything, nor from bugs in the kernel.

### USB protection (BadUSB)

1. A new HID device (keyboard) is not activated until Ochra Guard allows it; its keystrokes do
   not reach the system.
2. Approval of a new keyboard = typing a random code on that keyboard (like a Bluetooth PIN),
   not just clicking "Allow". Typos can be retried; input that does not match the code
   disconnects the device and raises an alert.
3. Exception: if no other working input device exists (e.g. the first keyboard of a desktop
   PC), the keyboard works immediately under strict typing-rhythm monitoring.
4. Injection detection: a longer run of keystrokes a few milliseconds apart with near-zero
   variance blocks the device. Single short gaps (key rollover) are not enough. Held
   keystrokes are shown in the alert ("this device tried to type: ...").
5. Lock screen: new unknown HID devices are blocked; known ones may work (docking stations),
   with injection detection and a password attempt limit.
6. Disk encryption: the boot-time password is typed before Ochra Guard runs, so the
   bootloader and early boot accept keyboards without these rules.
7. Legitimate fast "typists" — barcode scanners, YubiKey OTP, gaming keyboard macros — are
   marked once by the user after passing the code test.
8. Composite devices (storage + keyboard) raise suspicion but are not proof of an attack.
9. Device IDs (VID, PID, serial) are self-reported and spoofable: they only spare repeated
   prompts; injection detection always stays on. Real trust comes only from cryptographic
   signatures (Kocur Link).

## Hardware keys (FIDO2: YubiKey, Nitrokey, SoloKeys)

- Login as a second factor (password + key) or passwordless (key + PIN).
- Privilege confirmation by touching the key.
- Disk unlock at boot, always with a password or recovery key as fallback. Password and key work
  only together with a secret of this computer; the recovery key works without
  (`docs/updates.md`).
- Optional: removing the key locks the screen.
- From stage 7.

## Supply chain

Lesson from the xz backdoor (2024): open code allows audits but does not guarantee them, and
attacks can come through trust and pressure on a maintainer.

- Build only from Git sources, never from release tarballs. CI flags unexplained binary files.
- External sources (musl, BusyBox) are pinned to a tag and a commit hash; the build fails if
  the checked-out commit is not the pinned one. A mirror may stand in for an unreachable
  project server, but from it only the pinned commit is fetched, by its hash: a mirror can
  make the build fail, never change what is built.
- Reproducible builds: the same source gives the same image, bit for bit.
- Commit rights are granted slowly. Changes to CI, build scripts and Ochra Guard always need
  review by two people.
- Pressure like "add me as maintainer, you can't keep up" is a warning sign.
- Arch packages are an external dependency: follow Arch security advisories, be able to pin a
  package version in the image quickly.
- Vulnerability reports: `SECURITY.md`, fast response, public thanks in the Hall of Fame.
- GitHub watches the repository (since 2026-12-12): CodeQL code scanning (default setup:
  Rust, C, the Actions workflows), Dependabot alerts for vulnerable or malicious
  dependencies and security update pull requests, and secret scanning with push protection
  (a push that contains a known kind of secret is refused). Their pull requests and Copilot
  Autofix suggestions are reviewed and tested like any other change; an Autofix suggestion
  that is taken counts as AI-assisted (`CONTRIBUTING.md`).

## Signing keys

- Images are signed with plain Ed25519 (minisign style), not PGP.
- Hierarchy:
  1. **Root key** — generated offline, encrypted backups kept offline, used rarely. OchraOS
     trusts only this key.
  2. **Release key** — offline, on a YubiKey, certified by the root key. Signs Stable and
     Beta releases (their `SHA256SUMS`), only after the owner's local rebuild matched CI's
     (`docs/releases.md`, "Release pipeline").
  3. **Nightly key** — in CI secrets, signs only Nightly builds; a CI compromise can only
     forge those. (Until 2026-12-14 this key signed Beta too.)
- Lost YubiKey: revoke and certify a new release key with the root key.
- Signing keys never live on any server (cloud or homelab).
- Commits signed with an SSH key; GitHub login with a hardware key; signed commits required
  on `main`.

### Key backups

The general procedure; where the copies are and on what is never written down in the
repository.

- The root key exists only offline: it is made on a machine without a network, and only
  encrypted copies leave it.
- At least two encrypted copies, on different kinds of media, kept in different places, so
  one fire or theft cannot take both.
- The passphrase is kept apart from the copies.
- A revocation statement for each key is prepared when the key is made and kept with the
  copies, so a lost key can be revoked even without it.
- Once a year a copy is restored on an offline machine and checked against the public key,
  so a backup that no longer reads is found while the other one still does.

## Secure Boot

- First: OchraOS's own Secure Boot key, certified by the root key, is added to the
  firmware's `db` next to Microsoft's keys (not instead of them, so Windows and option ROMs
  keep booting). The user enrols it once in the firmware setup; the bootloader and the
  kernel are signed with it.
- Later: shim, signed by Microsoft, with a Machine Owner Key (MOK), so OchraOS boots on
  Secure Boot machines without touching the firmware's keys. The user confirms the MOK once
  at the next boot.

Other possibilities, for when the plan above does not fit:

| | For | Against |
| --- | --- | --- |
| The firmware's "setup mode": the installer puts our key and Microsoft's in by itself (as `sbctl` does) | no key to enrol by hand | the user has to clear the old keys first; a mistake can leave a graphics card without its option ROM |
| A key made on the computer itself | needed for what is built there: the initramfs in Classic, own kernels | the key lies on the same computer; who becomes root can sign |
| Keys already in the variables of a virtual machine | nothing to do for the user of the server image | each tool for virtual machines keeps them in its own way |
| Secure Boot off | works everywhere | nobody checks `ochra-boot` itself; what it checks then is in `docs/updates.md` |

With shim, `ochra-boot` cannot rely on the firmware's `LoadImage` alone to check Limine: the
firmware does not know the MOK. shim 16 offers a function of its own for this; to be tried.
