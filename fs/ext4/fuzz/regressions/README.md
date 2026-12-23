<!-- SPDX-License-Identifier: GPL-2.0-only -->

# Fuzzing regressions

Every crash the ext4 fuzzer found, as text: the image's size and its non-zero bytes in hex
(`fs/testing/images.rs`, `to_text`). `cargo test -p ochra-ext4` replays them all
(`tests/fuzz_regressions.rs`); `cargo xtask fuzz --regression ext4 <target> <crash file>` adds
one. Keep a file even after the bug is fixed: it guards against the bug coming back.
