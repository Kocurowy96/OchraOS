// SPDX-License-Identifier: GPL-2.0-only

//! EROFS ("Enhanced Read-Only File System") as it is on the disk, read from an untrusted
//! image (see `docs/erofs.md`).
//!
//! An EROFS image is written once, whole, by `mkfs.erofs`, and only read afterwards. So
//! nothing in it exists to help changes: no bitmaps of free blocks, no journal, no block
//! groups. The superblock at byte 1024 says where the metadata area starts, and an inode's
//! number (its "nid") is simply its place there, in 32-byte slots: nid 40 is 1280 bytes into
//! the area. The names in a directory are sorted, so a lookup is a binary search, with no
//! index to build or check. The last, partial block of a file can sit right behind its inode,
//! where reading the inode has already brought it into the cache.
//!
//! Everything read from the disk is checked before it is used: a field that is out of range
//! gives [`Error::Corrupted`]. Only the superblock has a checksum, so unlike on ext4 most
//! damage can only be noticed by what it breaks. The crate never panics on bad data; the
//! lints in `Cargo.toml` rule out the usual ways to.
//!
//! The crate knows nothing about the kernel: it reads through a [`Device`] (the kernel's
//! block cache, or an image in memory for tests and fuzzing). Nothing in it changes after
//! [`Filesystem::open`], so any number of threads may read at once without a lock.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod bytes;
mod checksum;
mod data;
mod directory;
mod error;
mod filesystem;
mod inode;
mod superblock;

pub use directory::DirectoryEntry;
pub use error::{Error, Problem};
pub use filesystem::Filesystem;
pub use inode::{FileType, Inode};
pub use superblock::{Superblock, Time};

/// Where the filesystem's bytes come from.
pub trait Device {
    /// The size in bytes.
    fn size(&self) -> u64;

    /// Fills `buffer` with the bytes at `offset`. The range is always inside
    /// [`size`](Self::size); a failure is [`Error::Io`].
    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error>;
}

/// An image in memory (tests and fuzzing).
impl Device for [u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        let start = usize::try_from(offset).map_err(|_| Error::Io)?;
        let end = start.checked_add(buffer.len()).ok_or(Error::Io)?;
        let bytes = self.get(start..end).ok_or(Error::Io)?;
        buffer.copy_from_slice(bytes);
        Ok(())
    }
}

impl<D: Device + ?Sized> Device for &D {
    fn size(&self) -> u64 {
        (**self).size()
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        (**self).read(offset, buffer)
    }
}
