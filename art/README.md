<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->
<!-- SPDX-FileCopyrightText: 2026 Kocurowy96 -->

# Artwork

Everything in this directory is under CC-BY-SA-4.0 (`LICENSES/CC-BY-SA-4.0.txt`).

- `mascots/`: the mascots, as SVG source files (`docs/decisions.md`).
- `boot.gif`: OchraOS booting from the ext4 partition of the test disk, as shown in the
  top-level README.
- `boot.cast`: the recording the GIF is made from: the serial console in asciinema's
  text format (asciicast v3). It can be played in a terminal with
  `asciinema play art/boot.cast`.

Both are made by `cargo xtask record` (`xtask/src/record.rs`): it builds an optimised
kernel, boots it in QEMU from the disk with `root=PARTUUID=… rw` and no initramfs, records
the console with asciinema 3 while it types a few commands into the shell, and turns the
recording into the GIF with agg 1.9
(`cargo install --locked --git https://github.com/asciinema/agg --tag v1.9.0`). Record
again when what the boot shows changes noticeably.

Binary files cannot hold an SPDX header, so their licence is in a file beside them with
`.license` appended to the name (the REUSE convention): `boot.gif.license`,
`boot.cast.license`.
