// SPDX-License-Identifier: GPL-2.0-only

//! What the fuzzer does with an image, shared by the fuzz targets (`fuzz/fuzz_targets/`) and
//! the regression tests (`fuzz_regressions.rs`): mount it, walk every directory, look names
//! up, read every file, symlink and xattr list, and `statfs`. Errors are expected (the
//! image is random); a panic is a bug in the crate.
//!
//! The walk is bounded, so a valid but huge structure (a directory whose entries all point
//! back at it) ends quickly instead of looking like a hang.
//!
//! Also the two formats around it: patches applied to a base image (the `patches` target),
//! and the text form of a crash kept as a regression test.

#![allow(
    dead_code,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use ochra_ext4::{FileType, Filesystem, Inode};

/// Directory entries visited in all.
const MAX_ENTRIES: usize = 20_000;
/// File bytes read in all.
const MAX_BYTES: u64 = 4 << 20;
const MAX_DEPTH: usize = 16;
/// Names looked up per directory (each lookup may scan the whole directory).
const LOOKUPS_PER_DIRECTORY: usize = 64;
/// Inodes read per directory: more entries of a large directory add time, not coverage.
const INODES_PER_DIRECTORY: usize = 128;

struct Budget {
    entries: usize,
    bytes: u64,
}

/// Mounts `image` and goes through everything in it.
pub fn exercise(image: &[u8]) {
    let Ok(filesystem) = Filesystem::open(image) else {
        return;
    };
    let statfs = filesystem.statfs();
    assert!(statfs.block_size >= 1024);
    let Ok(root) = filesystem.root() else {
        return;
    };
    let mut budget = Budget {
        entries: MAX_ENTRIES,
        bytes: MAX_BYTES,
    };
    walk(&filesystem, &root, 0, &mut budget);
}

fn walk(filesystem: &Filesystem<&[u8]>, directory: &Inode, depth: usize, budget: &mut Budget) {
    if depth > MAX_DEPTH {
        return;
    }
    let _ = filesystem.xattrs(directory);
    let mut entries = Vec::new();
    let _ = filesystem.read_dir(directory, 0, |entry| {
        assert!(
            entry.next > entry.offset,
            "an entry must move the position on"
        );
        assert!(!entry.name.is_empty() || entry.inode != 0);
        if budget.entries == 0 {
            return false;
        }
        budget.entries -= 1;
        entries.push((entry.name.to_vec(), entry.inode, entry.next));
        true
    });
    // Reading on from an entry's successor gives the rest of the list.
    if let Some((_, _, next)) = entries.first() {
        let mut count = 0;
        let _ = filesystem.read_dir(directory, *next, |_| {
            count += 1;
            count < 4
        });
    }
    for (index, (name, number, _)) in entries.into_iter().enumerate() {
        if index < LOOKUPS_PER_DIRECTORY {
            let _ = filesystem.lookup(directory, &name);
            let _ = filesystem.lookup_with_index(directory, &name);
        }
        if name == b"." || name == b".." || index >= INODES_PER_DIRECTORY {
            continue;
        }
        let Ok(inode) = filesystem.read_inode(number) else {
            continue;
        };
        let _ = filesystem.xattrs(&inode);
        match inode.file_type {
            FileType::Directory => walk(filesystem, &inode, depth + 1, budget),
            FileType::Regular => read_file(filesystem, &inode, budget),
            FileType::Symlink => {
                if let Ok(target) = filesystem.read_link(&inode) {
                    assert!(target.len() < 65536);
                }
            }
            _ => {}
        }
    }
}

/// Reads the first 64 KiB, then one byte at 16 places spread over the file and the last
/// one: every part of a large extent tree gets mapped, without reading it all (each block
/// of a fragmented file costs a walk down the tree, which slows the fuzzer down).
fn read_file(filesystem: &Filesystem<&[u8]>, inode: &Inode, budget: &mut Budget) {
    let mut buffer = vec![0; 65536];
    if budget.bytes == 0 {
        return;
    }
    let Ok(count) = filesystem.read(inode, 0, &mut buffer) else {
        return;
    };
    assert!(count <= buffer.len());
    budget.bytes = budget.bytes.saturating_sub(count as u64);
    for part in 1..=16 {
        let offset = inode.size / 16 * part;
        let _ = filesystem.read(inode, offset.saturating_sub(1), &mut buffer[..1]);
    }
}

/// The `patches` target's input: patches to a base image. Each is a 4-byte little-endian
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
/// the e2fsprogs version that made the fuzzer's seeds.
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
