// SPDX-License-Identifier: GPL-2.0-only

//! The fuzzer's bytes are a whole image (at most 512 KiB, `cargo xtask fuzz` sets
//! `-max_len`); the seeds are small filesystems from mkfs. Most mutations break the
//! superblock, so this target mostly tests the first checks; `patches` goes deeper.

#![no_main]

#[path = "../../tests/walk/mod.rs"]
mod walk;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    walk::exercise(data);
});
