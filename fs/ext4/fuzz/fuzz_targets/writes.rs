// SPDX-License-Identifier: GPL-2.0-only

//! Like `patches`, the fuzzer's bytes are patches to a valid ext4 image; then the image is
//! changed (`walk::exercise_writes`): written, truncated, names added, renamed and removed.
//! Writing must refuse a damaged image, never panic on it.

#![no_main]

#[path = "../../tests/walk/mod.rs"]
mod walk;

/// The base image, made by `cargo xtask fuzz` with mkfs.ext4 (no binaries in the
/// repository, rule 6), which passes its path.
static BASE: &[u8] = include_bytes!(env!("OCHRA_EXT4_FUZZ_BASE"));

libfuzzer_sys::fuzz_target!(|data: &[u8]| walk::exercise_writes(&walk::apply_patches(BASE, data)));
