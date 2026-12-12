// SPDX-License-Identifier: GPL-2.0-only

//! What the fuzzer does with an image, shared by the fuzz targets (`fuzz/fuzz_targets/`) and
//! the regression tests (`fuzz_regressions.rs`): mount it, walk every directory, look names
//! up, read every file, symlink and xattr list, and `statfs`. Errors are expected (the
//! image is random); a panic is a bug in the crate.
//!
//! The walk is bounded, so a valid but huge structure (a directory whose entries all point
//! back at it) ends quickly instead of looking like a hang.
//!
//! [`exercise_writes`] then changes the image (the `writes` target): files written,
//! reserved, truncated, created, linked, renamed and removed, wherever the image allows,
//! and the result read again.
//!
//! Also the two formats around it: patches applied to a base image (the `patches` and
//! `writes` targets), and the text form of a crash kept as a regression test.

#![allow(
    dead_code,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use std::cell::RefCell;

use ochra_ext4::{Context, FileType, Filesystem, Inode, NewInode, Time};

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

/// Inodes the change phase picks up: directories and files to change.
const CHANGED_DIRECTORIES: usize = 6;
const CHANGED_FILES: usize = 6;

/// Mounts `image` for writing, changes it in every way the crate can, then goes through the
/// result as [`exercise`] does. A refused change is fine (the image is random); a panic is
/// a bug, and so is a free count larger than the filesystem.
pub fn exercise_writes(image: &[u8]) {
    let device = RefCell::new(image.to_vec());
    let Ok(mut filesystem) = Filesystem::open(&device) else {
        return;
    };
    let context = Context {
        now: Time {
            seconds: 1_700_000_000,
            nanoseconds: 0,
        },
        privileged: false,
    };
    if filesystem.enable_writes(context.now).is_err() {
        return;
    }
    let Ok(root) = filesystem.root() else {
        return;
    };
    let mut directories = vec![root.number];
    let mut files = Vec::new();
    collect(&filesystem, &root, &mut directories, &mut files);

    for (index, file) in files.iter().copied().enumerate() {
        let block = u64::from(filesystem.superblock().block_size);
        let data = vec![index as u8 ^ 0x5a; 5000];
        let _ = filesystem.write(file, 0, &data, context);
        let size = filesystem
            .read_inode_for_change(file)
            .map_or(0, |inode| inode.size);
        let _ = filesystem.write(file, size + 3 * block + 7, &data[..100], context);
        let _ = filesystem.reserve(file, size / 2, 4 * block, context);
        let _ = filesystem.write_data(file, size / 2 + 10, &data[..3000], context);
        let _ = filesystem.truncate(file, size / 3, context);
    }
    for (index, directory) in directories.iter().copied().enumerate() {
        let name = |what: &str| format!("{what}-{index}").into_bytes();
        let new = |file_type| NewInode {
            file_type,
            permissions: 0o644,
            uid: 0,
            gid: 0,
            device: 0x0103,
        };
        let _ = filesystem.create(
            directory,
            &name("file"),
            new(FileType::Regular),
            b"",
            context,
        );
        let _ = filesystem.create(
            directory,
            &name("dir"),
            new(FileType::Directory),
            b"",
            context,
        );
        let _ = filesystem.create(
            directory,
            &name("fast"),
            new(FileType::Symlink),
            b"target",
            context,
        );
        let _ = filesystem.create(
            directory,
            &name("slow"),
            new(FileType::Symlink),
            &[b'x'; 300],
            context,
        );
        let _ = filesystem.create(
            directory,
            &name("node"),
            new(FileType::CharacterDevice),
            b"",
            context,
        );
        if let Some(file) = files.get(index) {
            let _ = filesystem.link(*file, directory, &name("link"), context);
        }
        let _ = filesystem.rename(
            directory,
            &name("file"),
            root.number,
            &name("moved"),
            context,
        );
        let _ = filesystem.rename(directory, &name("dir"), root.number, &name("fast"), context);
        if let Some(other) = directories.get(index + 1) {
            let _ = filesystem.rename(directory, &name("dir"), *other, b"into", context);
            let _ = filesystem.rename(root.number, &name("moved"), *other, &name("slow"), context);
        }
        for victim in ["slow", "node", "link"] {
            if let Ok(removed) = filesystem.unlink(directory, &name(victim), context) {
                let _ = filesystem.release(removed.inode.number, context);
            }
        }
        if let Ok(removed) = filesystem.rmdir(directory, &name("dir"), context) {
            let _ = filesystem.release(removed.inode.number, context);
        }
    }
    // Names the image had: removed, files released.
    let mut entries = Vec::new();
    let _ = filesystem.read_dir(&root, 0, |entry| {
        if entries.len() < 8 && entry.name != b"." && entry.name != b".." {
            entries.push((entry.name.to_vec(), entry.file_type));
        }
        true
    });
    for (name, kind) in entries {
        let removed = if kind == Some(FileType::Directory) {
            filesystem.rmdir(root.number, &name, context)
        } else {
            filesystem.unlink(root.number, &name, context)
        };
        if let Ok(removed) = removed {
            let _ = filesystem.release(removed.inode.number, context);
        }
    }

    let statfs = filesystem.statfs();
    let superblock = filesystem.superblock();
    assert!(statfs.free_blocks <= superblock.blocks_count);
    assert!(statfs.free_files <= u64::from(superblock.inodes_count));
    let _ = filesystem.finish_writes(context.now);
    drop(filesystem);
    exercise(&device.into_inner());
}

/// Up to a few directories and regular files below `directory`, breadth first.
fn collect(
    filesystem: &Filesystem<&RefCell<Vec<u8>>>,
    directory: &Inode,
    directories: &mut Vec<u32>,
    files: &mut Vec<u32>,
) {
    let mut queue = vec![directory.clone()];
    let mut visited = 0;
    while let Some(current) = queue.pop() {
        visited += 1;
        if visited > 64 {
            return;
        }
        let mut entries = Vec::new();
        let _ = filesystem.read_dir(&current, 0, |entry| {
            if entry.name != b"." && entry.name != b".." {
                entries.push(entry.inode);
            }
            entries.len() < 256
        });
        for number in entries {
            let Ok(inode) = filesystem.read_inode(number) else {
                continue;
            };
            match inode.file_type {
                FileType::Directory
                    if directories.len() < CHANGED_DIRECTORIES
                        && !directories.contains(&number) =>
                {
                    directories.push(number);
                    queue.push(inode);
                }
                FileType::Regular if files.len() < CHANGED_FILES && !files.contains(&number) => {
                    files.push(number)
                }
                _ => {}
            }
        }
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
