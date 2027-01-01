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
  modules do.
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
- **No kernel addresses in `/proc`:** fields that would show them are always 0, as in Linux
  (`kstkeip`, `kstkesp`, `wchan` in `stat`); nothing in `/proc` or `/sys` reveals where the
  kernel lies (KASLR).
- **Firewall:** at first no service listens externally; nftables compatibility later. The one
  exception is SSH on the server edition: only with a key, never with a password, and not at all
  until there is one. Images contain no password, no key and no host key
  (`docs/architecture.md`, "The headless disk image").
- **Accessibility** is a requirement of the desktop from the start, not an add-on: a system
  that some people cannot use safely is not secure for them. See `docs/architecture.md`
  (Desktop).

## Ochra Guard

Data protection modelled on macOS TCC, but permissions belong to a **process**, not an
application — consent for one terminal command does not leak to the next. Enforced in the
kernel, so it applies to root too.

| Level | Examples | Rule |
| --- | --- | --- |
| Free | workspaces (e.g. `~/dev`), Downloads | no prompts |
| Private | Documents, Pictures | ask once per program, remembered |
| Secrets | browser cookies and passwords, SSH and GPG keys, password managers | owner app only; others ask on every access, consent expires after minutes, never "always" for generic tools |
| System | `/usr`, system configuration | signed system services only |

- Consent scopes: "this command only" (default), "until this terminal tab closes", "always for
  this program". The prompt shows the full command line.
- Interpreters (python, bash, node): consent is bound to the script (path + hash).
- **Secrets + network:** a process that read secrets (and its children) must ask before
  sending anything over the network.
- **Wine:** no `Z:` drive mapping of `/` by default.
- **JIT (writable and executable memory):** an exception to W^X granted per application with
  the user's consent (like macOS's `allow-jit` entitlement). Ready-made profiles for
  Wine/Proton (Windows programs often allocate `PAGE_EXECUTE_READWRITE`) and the JVM.
  Implemented together with Wine (stage 7).
- Audit log in Settings with revocation; a weekly privacy summary.
- Camera, microphone, screen capture, location: consent + indicator in the panel.
- Clipboard: readable only by the focused application.
- Ransomware: a process mass-rewriting private files is paused with a prompt.
- **User namespaces** (stage 7) only with consent: inside one, a program is root over its
  own namespace, which on Linux has exposed many kernel bugs to unprivileged users.
  Flatpak and Chrome's sandbox get ready-made profiles; anything else asks.
- Later: per-app outbound firewall (Little Snitch style).
- Kernel hooks designed during stages 2–4; full Ochra Guard with the GUI at stages 6–7.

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
- Disk unlock at boot, always with a password or recovery key as fallback.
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
