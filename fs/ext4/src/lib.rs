// SPDX-License-Identifier: GPL-2.0-only

//! ext2, ext3 and ext4 as they are on the disk, read from an untrusted image (see
//! `docs/ext4.md`).
//!
//! An ext4 filesystem is a row of block groups. Each group has a bitmap of its free blocks,
//! one of its free inodes, and a table of inodes; the superblock at byte 1024 says how large
//! everything is, and the group descriptors right after it say where each group's bitmaps and
//! inode table are. An inode describes one file: its type, owner, size, times, and where its
//! data is, either as a tree of extents (ext4: "blocks 1000–1099 of the file are blocks
//! 52000–52099 of the disk") or as block maps (ext2: a list of block numbers, with lists of
//! lists for larger files). A directory is a file whose data is a list of names and inode
//! numbers.
//!
//! Everything read from the disk is checked before it is used: a field that is out of range
//! gives [`Error::Corrupted`], a checksum that does not match [`Error::BadChecksum`]. The
//! crate never panics on bad data; the lints in `Cargo.toml` rule out the usual ways to.
//!
//! The crate knows nothing about the kernel: it reads through a [`Device`] (the kernel's
//! block cache, or an image in memory for tests and fuzzing).

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod allocation;
mod bytes;
mod checksum;
mod directory;
mod directory_write;
mod error;
mod extent_tree;
mod file;
mod filesystem;
mod group;
mod hash;
mod indirect;
mod inode;
mod map;
mod ops;
mod superblock;
mod xattr;

pub use checksum::crc32c;
pub use directory::DirectoryEntry;
pub use error::{Error, Problem};
pub use filesystem::{Filesystem, ROOT, Statfs};
pub use inode::{FileType, Inode, Time};
pub use ops::{Context, Created, LINK_MAX, NewInode, Removed, Renamed};
pub use superblock::Superblock;
pub use xattr::Xattr;

/// Where the filesystem's bytes come from.
pub trait Device {
    /// The size in bytes.
    fn size(&self) -> u64;

    /// Fills `buffer` with the bytes at `offset`. The range is always inside [`size`]
    /// (`Self::size`); a failure is [`Error::Io`].
    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error>;

    /// Writes `data` at `offset` (inside [`size`](Self::size)). A device that cannot be
    /// written keeps the default, which refuses.
    fn write(&self, _offset: u64, _data: &[u8]) -> Result<(), Error> {
        Err(Error::ReadOnly("the device cannot be written"))
    }

    /// Hears about a problem the crate worked around (a corrupt directory index that a
    /// lookup scanned past): the kernel logs it. Does nothing by default.
    fn report(&self, _problem: &Error) {}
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

impl Device for alloc::vec::Vec<u8> {
    fn size(&self) -> u64 {
        self.as_slice().size()
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.as_slice().read(offset, buffer)
    }
}

/// An image in memory that can be written (tests and fuzzing): the crate only ever holds
/// a shared reference to its device, as the kernel's block cache is shared too.
impl Device for core::cell::RefCell<alloc::vec::Vec<u8>> {
    fn size(&self) -> u64 {
        self.borrow().size()
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.borrow().read(offset, buffer)
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        let start = usize::try_from(offset).map_err(|_| Error::Io)?;
        let end = start.checked_add(data.len()).ok_or(Error::Io)?;
        self.borrow_mut()
            .get_mut(start..end)
            .ok_or(Error::Io)?
            .copy_from_slice(data);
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

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        (**self).write(offset, data)
    }

    fn report(&self, problem: &Error) {
        (**self).report(problem);
    }
}
