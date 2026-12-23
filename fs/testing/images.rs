// SPDX-License-Identifier: GPL-2.0-only

//! The formats around fuzzing a filesystem image, shared by the crates in `fs/` (their
//! tests, fuzz targets and `to-regression` tools include this file with `#[path]`): patches
//! applied to a base image, and the text form of a crash kept as a regression test.

#![allow(
    dead_code,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used
)]

/// The input of a `patches` target: patches to a base image. Each is a 4-byte little-endian
/// offset (taken modulo the image size), a length byte and that many bytes (cut off at the
/// end of the image).
pub fn apply_patches(base: &[u8], data: &[u8]) -> Vec<u8> {
    let mut image = base.to_vec();
    let mut rest = data;
    while rest.len() >= 5 && !image.is_empty() {
        let offset = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize % image.len();
        let length = usize::from(rest[4]).min(rest.len() - 5);
        let bytes = &rest[5..5 + length];
        let end = (offset + length).min(image.len());
        image[offset..end].copy_from_slice(&bytes[..end - offset]);
        rest = &rest[5 + length..];
    }
    image
}

/// Bytes per line of the text form.
const LINE_BYTES: usize = 32;

/// The text form of an image kept in `fuzz/regressions/`: comment lines (`#`), then
/// `size N`, then a line per run of non-zero bytes (at most 32 of them): its offset and the
/// bytes, in hex. Images are mostly zeros, so this stays small, and it does not depend on
/// the version of the tools that made the fuzzer's seeds.
pub fn to_text(image: &[u8], comment: &str) -> String {
    let mut text = String::new();
    for line in comment.lines() {
        text.push_str(&format!("# {line}\n"));
    }
    text.push_str(&format!("size {}\n", image.len()));
    let mut at = 0;
    while at < image.len() {
        if image[at] == 0 {
            at += 1;
            continue;
        }
        let end = (at..image.len().min(at + LINE_BYTES))
            .find(|index| image[*index] == 0)
            .unwrap_or(image.len().min(at + LINE_BYTES));
        let hex: String = image[at..end]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        text.push_str(&format!("{at:x} {hex}\n"));
        at = end;
    }
    text
}

/// Reads the text form back.
pub fn from_text(text: &str) -> Vec<u8> {
    let mut image = Vec::new();
    for line in text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        if let Some(size) = line.strip_prefix("size ") {
            image = vec![0; size.parse().expect("a size")];
            continue;
        }
        let (offset, hex) = line.split_once(' ').expect("an offset and bytes");
        let offset = usize::from_str_radix(offset, 16).expect("a hex offset");
        for (index, pair) in hex.as_bytes().chunks(2).enumerate() {
            let pair = std::str::from_utf8(pair).unwrap();
            image[offset + index] = u8::from_str_radix(pair, 16).expect("a hex byte");
        }
    }
    image
}
