# OchraOS — working guide for Claude Code

## What this project is

OchraOS is a hobby operating system written from scratch in Rust. Its kernel implements the
Linux syscall ABI, so unmodified Linux binaries run on it natively (no translation layer).
Long term: an Arch-based userspace, an own Wayland compositor (OchraWM, Material 3 Expressive
style), Wine/Proton, and Steam games on an RTX 4060.

It is the successor of OxideOS (an archived C++ hobby OS). Owner: Kocurowy96.

OchraOS is never finished: stage 9 ends the roadmap, not the project.

The owner reads code very well but writes it from scratch less fluently, and is learning Rust
through this project. So:
- prefer clear, readable code over clever code,
- comment *why*, not *what*,
- when you introduce a non-obvious concept (paging, APIC, auxv…), explain it briefly in the
  chat (in Polish) and in a short doc comment.

## Current stage

**Stage 4 — Full userspace.** See `docs/roadmap.md`. (Stage 0 done: CI green on `a97b643`;
stage 1 done: tag `stage-1`; stage 1.5 done: tag `stage-1.5`; stage 2 done: tag `stage-2`;
stage 3 done: tag `stage-3`.)
Do not start work that belongs to a later stage unless the owner asks for it.

## Working mode (from stage 1)

Work through the steps of a stage without stopping after each; the owner reads the code as
it lands. Stage 1 pitstops were P1 after steps 1–2, P2 after 3–5, P3 after 6–7, P4 after 8–9 (tag
`stage-1`). Stage 1.5: P1 after steps 1–3, P2 after 4–5, P3 after 6–7 (tag `stage-1.5`).

At a pitstop: `cargo fmt`, `cargo clippy` and `cargo xtask test` green; a short report (what
was done, what differs from the plan, open questions); a journal entry; everything staged;
then commit and push following rule 9.

Between pitstops, stop right away only when:
- a design decision is needed that the docs do not cover,
- a new dependency is needed,
- a test fails and you cannot fix it,
- a change touches the rules, licences or security.

## Repository layout

```
kernel/     the kernel crate (no_std, target x86_64-unknown-none), safe Rust only
frame/      ochra-frame: boot entry, arch code, drivers' register access — all low-level unsafe
fs/         filesystem formats as no_std crates (fs/ext4, fs/erofs; later fs/fat): no unsafe,
            no panics, no dependencies, fuzzed on the host (fs/*/fuzz/)
xtask/      build / run / test helper, used as `cargo xtask <cmd>`
art/        artwork (SVG mascots), the boot GIF and its recording (cargo xtask record)
website/    the project website (Zola); its rules are in website/CLAUDE.md
docs/       design documents — read the relevant one before a larger change
journal/    session journal, one file per day (journal/YYYY-MM-DD.md)
```

## Commands

Created during stage 0; keep this list up to date:

```
cargo xtask build    # build the kernel and the bootable image (--release: optimised)
cargo xtask run      # boot in QEMU (UEFI via OVMF), 4 cores, serial in the terminal
cargo xtask run --root  # boot without the initramfs, from the test disk's ext4 (root=PARTUUID=…)
cargo xtask record   # record the boot from ext4: art/boot.cast (asciinema), art/boot.gif (agg)
cargo xtask test     # boot in QEMU headless and check the serial log
cargo xtask test onecpu --repeat 20  # only the named cases, each N times (flaky hunts)
cargo xtask test usertests --programs futex,fork  # only the named programs of userspace/tests/
cargo xtask test-arch  # Arch Linux's bash and coreutils, in OchraOS and on the host (bwrap)
cargo xtask test-arch text ld  # only the named scripts of userspace/arch/cases/
cargo xtask arch-list  # choose the Arch packages anew, with PGP check (needs pacman)
OCHRA_ACCEL=tcg cargo xtask test boot  # without KVM (slow), as on a machine that has none
cargo xtask check-unsafe  # fail if `unsafe` appears in code outside frame/
cargo xtask fuzz --time 600  # fuzz the ext4 and EROFS crates (pinned nightly + cargo-fuzz 0.13.2)
cargo xtask fuzz erofs patches  # only one format, or only the named targets
cargo test -p ochra-ext4  # host tests of the ext4 crate (images from mkfs, regressions)
cargo test -p ochra-erofs  # the same for the EROFS crate
```

The owner's machine is Garuda Linux (Arch-based). OVMF lives in `/usr/share/edk2/x64/`.

### Heavy commands (after the laptop froze on 2026-12-12)

A `cargo test -p ochra-ext4` once used up all memory and swap; even the OOM killer hung and
the machine needed a reboot. On the owner's machine:

- Run heavy commands (`cargo xtask test`, `cargo test` of crates with disk images, fuzzing)
  inside a memory limit, with no swap:
  `systemd-run --user --scope -p MemoryMax=4G -p MemorySwapMax=0 <command>` (raise the
  limit only as far as the command needs).
- `cargo fuzz` always runs with `-rss_limit_mb` and `-max_total_time` (`cargo xtask fuzz`
  passes both).
- Images and test files go under `build/`, never `/tmp` (a tmpfs, so files there are
  memory).
- Tests never read a large file whole: they read and compare it piece by piece.

A test that has tried nothing has failed (`CONTRIBUTING.md`, "Tests"): count the attempts.

## Hard rules

1. **One stage at a time.** A stage is done only when its "Done when" check passes in CI.
2. **Linux ABI is the spec.** Syscall numbers and behaviour follow Linux; check the man pages,
   do not guess. Every implemented syscall gets a small test binary.
3. **`unsafe` is confined.** Low-level `unsafe` lives only in `ochra-frame` (`frame/`); every
   other crate is safe Rust (`cargo xtask check-unsafe` enforces it in CI). Every `unsafe`
   block has a `// SAFETY:` comment explaining why it is sound.
   - Macros exported from `ochra-frame` must not take arbitrary code blocks and wrap them in
     `unsafe`. Every such macro carries a `// SAFETY:` comment justifying it.
4. **Design for SMP** from the start (no unsynchronised global mutable state), even while only
   one core is used.
5. **Turn on SMEP/SMAP** as soon as paging is up; keep W^X for kernel memory.
6. **No unexplained binary files** in the repository. Build only from source.
7. **Toolchain pinned** in `rust-toolchain.toml`. `cargo fmt` clean, `cargo clippy` with
   `-D warnings` clean.
   - Exception: the fuzzing crates (`fs/*/fuzz/`) pin their own nightly; nothing they build
     goes into the kernel or the boot image (`docs/decisions.md`).
8. **Licences:** kernel `GPL-2.0-only`; userspace components `MIT OR Apache-2.0`; artwork
   `CC-BY-SA-4.0`. Put an SPDX header at the top of every source file.
9. **Commits at pitstops.** At a pitstop (see "Working mode") you run `git commit -s` with an
   `Assisted-by: Claude:<model-id>` trailer, then `git push`. Each run goes through a
   permission prompt the owner approves, and the signature is confirmed in the SSH agent:
   that approval is the owner's DCO certification.
   - Before committing, show `git status` and a short summary of the diff.
   - If no permission prompt would appear (e.g. a bypass permission mode), ask in the chat and
     wait for an explicit yes before each commit and push.
   - Never add `git commit` or `git push` to the allowed-commands list without asking.
   - Forbidden unless the owner explicitly asks: `--no-verify`, disabling `gpgsign`,
     `--amend`, force push, any other history rewrite.
   - Never write a `Signed-off-by:` line yourself (`-s` adds the owner's), and no
     `Co-Authored-By:` trailer.
   - Message: one `-m` per paragraph, each paragraph on a single line, no backticks, `$` or
     `!` inside the quotes.
   - A pull request description ends with the line `Assisted-by: Claude:<model-id>`, as
     the commits do (no other attribution line).
10. **Journal.** Before the session ends, add an entry to `journal/YYYY-MM-DD.md`:
    what was done, what is broken, what is next.
11. **Language:** every file in the repository is in English. Talk to the owner in Polish.
    - Exception: translations of a user interface (for example in `docs/prototypes/`), next to
      the English text.
12. **An address in the kernel is never an identifier that a program can see:** not an inode
    number, not a name in `/proc`, not a cookie. Use a counter. `userspace/tests/addresses.c`
    looks at every kind of descriptor: a new kind gets a line there.

## Read more

- `docs/roadmap.md` — stages 0–9 and their "Done when" checks
- `docs/architecture.md` — kernel, filesystem layout, init, desktop, components
- `docs/security.md` — Ochra Guard, USB protection, keys, supply chain
- `docs/releases.md` — channels, versioning, codenames, the release pipeline
- `docs/updates.md` — A/B slots, `ochra-boot`, signatures at the start, recovery (plan, stage 7)
- `docs/installer.md` — the installer and Ochra Welcome, with clickable prototypes (plan, stage 7)
- `docs/vfs.md` — the VFS: inodes, dentries, mounts, page cache, permissions, locking
- `docs/ext4.md` — ext2/ext4: parsing untrusted images, htree, checksums, fuzzing
- `docs/erofs.md` — EROFS: the format in short, LZ4, what is refused, tests
- `docs/memory.md` — pages on demand, copy-on-write, running out of memory; OOM killer,
  `ochra-oomd`, ideas from macOS (plan)
- `docs/events.md` — wait queues, `epoll`, `eventfd`, `timerfd`: who frees a watch, lock order,
  limits
- `docs/sockets.md` — pairs of sockets: the three kinds, limits, what is refused until stage 5
- `docs/processes.md` — starting programs, futexes, signals, timers, CPU time, limits
- `docs/decisions.md` — log of design decisions
- `CONTRIBUTING.md` — DCO, AI-assisted contributions, code style
