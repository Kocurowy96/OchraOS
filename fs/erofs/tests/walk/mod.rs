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

use std::cell::RefCell;
use std::sync::Arc;

pub use images::{apply_patches, from_text, to_text};
use ochra_erofs::{Cache, Decompressed, Device, Error, FileType, Filesystem, Inode, Recent};

/// Directory entries visited in all.
const MAX_ENTRIES: usize = 20_000;
/// File bytes read in all.
const MAX_BYTES: u64 = 4 << 20;
const MAX_DEPTH: usize = 16;
/// Names looked up, and inodes read, per directory: more of a large one add time, not
/// coverage.
const NAMES_PER_DIRECTORY: usize = 64;

/// A [`Cache`] for one thread.
pub struct Extents {
    recent: RefCell<Recent>,
    /// The size of each extent it had to have decompressed.
    pub sizes: RefCell<Vec<usize>>,
}

impl Extents {
    /// Keeps at most `limit` bytes, or one extent.
    pub fn new(limit: usize) -> Self {
        Self {
            recent: RefCell::new(Recent::new(limit)),
            sizes: RefCell::default(),
        }
    }

    pub fn kept(&self) -> usize {
        self.recent.borrow().size()
    }
}

impl Cache for Extents {
    fn get(
        &self,
        nid: u64,
        offset: u64,
        decompress: &mut dyn FnMut() -> Result<Decompressed, Error>,
    ) -> Result<Arc<Decompressed>, Error> {
        if let Some(extent) = self.recent.borrow_mut().find(nid, offset) {
            return Ok(extent);
        }
        let extent = Arc::new(decompress()?);
        self.sizes.borrow_mut().push(extent.size());
        drop(self.recent.borrow_mut().keep(extent.clone()));
        Ok(extent)
    }
}

struct Budget {
    entries: usize,
    bytes: u64,
    /// What files are read into.
    buffer: Vec<u8>,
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
        buffer: vec![0; 65536],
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
    // Enough for a usual file, so its extents are decompressed once.
    let cache = Extents::new(1 << 20);
    let buffer = &mut budget.buffer;
    if let Ok(count) = filesystem.read_cached(inode, 0, buffer, &cache) {
        assert_eq!(count as u64, inode.size.min(65536));
        budget.bytes = budget.bytes.saturating_sub(count as u64);
    }
    for part in 1..=16 {
        let offset = inode.size / 16 * part;
        let _ = filesystem.read_cached(inode, offset.saturating_sub(1), &mut buffer[..1], &cache);
    }
    // Decompressing costs time as reading does.
    let decompressed: usize = cache.sizes.borrow().iter().sum();
    budget.bytes = budget.bytes.saturating_sub(decompressed as u64);
}
