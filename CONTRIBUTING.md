# Contributing to OchraOS

Thanks for your interest! Read this before opening a pull request.

## Getting started

```
cargo xtask build    # build
cargo xtask run      # boot in QEMU
cargo xtask test     # run tests
```

You need:

- Rust (the version is pinned in `rust-toolchain.toml`; rustup installs it automatically),
- QEMU (`qemu-system-x86_64`) and OVMF,
- for building Limine from source: `gcc`, GNU `ld`, `make`, `nasm`, `curl`, `tar`,
- `mtools` for writing the FAT boot image,
- `sfdisk` (util-linux) for the partition tables of the test disks,
- e2fsprogs 1.47 or newer (`mkfs.ext4`, `debugfs`, `e2fsck`) for their ext4 filesystem,
- erofs-utils 1.7 or newer (`mkfs.erofs`, `fsck.erofs`) for their EROFS filesystem,
- `setfattr` (attr) for `cargo test -p ochra-erofs`.

For `cargo xtask fuzz` (fuzzing the filesystem parsers in `fs/`) also:

- the nightly compiler pinned in `fs/*/fuzz/rust-toolchain.toml` (rustup installs it
  when a command runs there; it is used for nothing else),
- `cargo install cargo-fuzz --version 0.13.2 --locked`.

A crash it finds is kept as a regression test with `cargo xtask fuzz --regression <format>
<target> <file>`, which `cargo test -p ochra-<format>` then replays.

On Arch / Garuda:

```
sudo pacman -S --needed qemu-system-x86 edk2-ovmf gcc make nasm mtools curl util-linux e2fsprogs erofs-utils attr
```

## Code style

- `cargo fmt` and `cargo clippy -- -D warnings` must be clean.
- Small pull requests, each with a test.
- A change someone using OchraOS would notice gets a line in `CHANGELOG.md` under
  **Unreleased**, in plain words; security fixes go under **Security**.
- Every `unsafe` block has a `// SAFETY:` comment.
- **An address in the kernel is never an identifier that a program can see:** not an inode
  number, not a name in `/proc`, not a cookie. Use a counter. A new kind of descriptor gets a
  line in `userspace/tests/addresses.c`, which looks for such addresses.
- SPDX licence header at the top of every source file.

## Tests

- **A test that has tried nothing has failed.** "No mistakes found" proves something only
  together with the number of attempts. So every loop that ends by time, by an error or with
  a list that can be empty counts what it did, and zero is a failure. Two empty outputs are
  not "the same result" either, and a check that is skipped because it does not find what it
  looks for has failed, too.
- To see that a test can fail, break the code on purpose, and look at the reason it gives. A
  time limit that runs out is no such reason.

## Developer Certificate of Origin (DCO)

Every commit must be signed off by a human (`git commit -s`):

```
Signed-off-by: Your Name <you@example.com>
```

By signing off you certify that you have the right to submit the change under the project's
licence ([developercertificate.org](https://developercertificate.org)).

## AI-assisted contributions

AI-assisted code is welcome, under these rules:

- An AI model **never** signs off. The human who submits the change signs off and takes full
  responsibility for it.
- Add an `Assisted-by:` trailer, e.g. `Assisted-by: Claude:claude-opus-5-5`.

| Kind of change | Trailers | Pull request description |
| --- | --- | --- |
| Human + AI | human `Signed-off-by:` + `Assisted-by:` | welcome: what was written by hand and what by AI, and a short note from the model on why it was done this way |
| Fully AI-written | human `Signed-off-by:` + `Assisted-by:` + label `ai-generated` | required: test report following the project procedures and the reasoning; an extra review by a second person |

These rules apply equally to the project owner.

## Licences

- Kernel: GPL-2.0-only
- Userspace components: MIT OR Apache-2.0
- Artwork: CC BY-SA 4.0

## Conduct

Be kind. The project follows the Contributor Covenant.

## Hall of Fame

Contributors (opt-in) appear in Settings → About → Hall of Fame, ordered by the date of their
first contribution.
