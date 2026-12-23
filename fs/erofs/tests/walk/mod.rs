// SPDX-License-Identifier: GPL-2.0-only

//! What the fuzzer does with an image, shared by the fuzz targets (`fuzz/fuzz_targets/`),
//! the regression tests (`fuzz_regressions.rs`) and the damaged images of `images.rs`:
//! open it, walk every directory, look names up, read every file and symlink. Errors are
//! expected (the image is random); a panic is a bug in the crate.
//!
//! The walk is bounded, so a valid but huge structure (a directory whose entries all point
//! back at it) ends quickly instead of looking like a hang.

#![allow(
    dead_code,
    unused_imports,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

#[path = "../../../testing/images.rs"]
mod images;

pub use images::{apply_patches, from_text, to_text};
use ochra_erofs::{Device, FileType, Filesystem, Inode};

/// Directory entries visited in all.
const MAX_ENTRIES: usize = 20_000;
/// File bytes read in all.
const MAX_BYTES: u64 = 4 << 20;
const MAX_DEPTH: usize = 16;
/// Names looked up, and inodes read, per directory: more of a large one add time, not
/// coverage.
const NAMES_PER_DIRECTORY: usize = 64;

struct Budget {
    entries: usize,
    bytes: u64,
}

/// Opens `image` and goes through everything in it. Returns how many inodes could be read.
pub fn exercise(image: &[u8]) -> usize {
    let Ok(filesystem) = Filesystem::open(image) else {
        return 0;
    };
    assert!((512..=4096).contains(&filesystem.superblock().block_size.get()));
    let Ok(root) = filesystem.root() else {
        panic!("the root was read when the filesystem was opened");
    };
    let mut budget = Budget {
        entries: MAX_ENTRIES,
        bytes: MAX_BYTES,
    };
    1 + walk(&filesystem, &root, 0, &mut budget)
}

fn walk<D: Device>(
    filesystem: &Filesystem<D>,
    directory: &Inode,
    depth: usize,
    budget: &mut Budget,
) -> usize {
    if depth > MAX_DEPTH {
        return 0;
    }
    let mut entries = Vec::new();
    let mut position = 0;
    let _ = filesystem.read_dir(directory, 0, |entry| {
        assert!(entry.next > position, "an entry must move the position on");
        assert!(!entry.name.is_empty() && !entry.name.contains(&b'/'));
        position = entry.next;
        if budget.entries == 0 {
            return false;
        }
        budget.entries -= 1;
        entries.push((entry.name.to_vec(), entry.nid, entry.next));
        true
    });
    // Reading on from an entry's successor, or from between two entries, gives the rest.
    if let Some((_, _, next)) = entries.first() {
        for from in [*next, *next + 5] {
            let mut count = 0;
            let _ = filesystem.read_dir(directory, from, |_| {
                count += 1;
                count < 4
            });
        }
    }
    let mut read = 0;
    for (name, nid, _) in entries.into_iter().take(NAMES_PER_DIRECTORY) {
        let _ = filesystem.lookup(directory, &name);
        if name == b"." || name == b".." {
            continue;
        }
        let Ok(inode) = filesystem.read_inode(nid) else {
            continue;
        };
        read += 1;
        match inode.file_type {
            FileType::Directory => read += walk(filesystem, &inode, depth + 1, budget),
            FileType::Regular => read_file(filesystem, &inode, budget),
            FileType::Symlink => {
                if let Ok(target) = filesystem.read_link(&inode) {
                    assert!(!target.is_empty() && target.len() < 4096);
                }
            }
            _ => assert_eq!(filesystem.read(&inode, 0, &mut [0; 16]), Ok(0)),
        }
    }
    read
}

/// Reads the first 64 KiB, then one byte at 16 places spread over the file and the last
/// one: a file may claim to be larger than any disk.
fn read_file<D: Device>(filesystem: &Filesystem<D>, inode: &Inode, budget: &mut Budget) {
    if budget.bytes == 0 {
        return;
    }
    let mut buffer = vec![0; 65536];
    if let Ok(count) = filesystem.read(inode, 0, &mut buffer) {
        assert_eq!(count as u64, inode.size.min(65536));
        budget.bytes = budget.bytes.saturating_sub(count as u64);
    }
    for part in 1..=16 {
        let offset = inode.size / 16 * part;
        let _ = filesystem.read(inode, offset.saturating_sub(1), &mut buffer[..1]);
    }
}
