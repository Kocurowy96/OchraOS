// SPDX-License-Identifier: GPL-2.0-only

//! The fuzzer's bytes are patches applied to a valid EROFS image (`walk::apply_patches`), so
//! most inputs mount and the changes land in inodes, directories, the indexes of compressed
//! files and their data.

#![no_main]

#[path = "../../tests/walk/mod.rs"]
mod walk;

/// The base image, made by `cargo xtask fuzz` with mkfs.erofs (no binaries in the
/// repository, rule 6), which passes its path.
static BASE: &[u8] = include_bytes!(env!("OCHRA_FUZZ_BASE"));

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    walk::exercise(&walk::apply_patches(BASE, data));
});
