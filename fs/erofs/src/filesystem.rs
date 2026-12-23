// SPDX-License-Identifier: GPL-2.0-only

//! An open filesystem.

use alloc::vec;
use alloc::vec::Vec;

use crate::inode::{COMPACT, EXTENDED, SLOT, is_extended};
use crate::{Device, Error, FileType, Inode, Superblock};

/// The longest target of a symbolic link: Linux's `PATH_MAX` with its zero byte.
const TARGET_MAX: u64 = 4095;

/// An open EROFS filesystem. Nothing in it changes, so it needs no lock.
pub struct Filesystem<D> {
    device: D,
    superblock: Superblock,
}

impl<D: Device> Filesystem<D> {
    /// Reads the superblock and checks that the filesystem can be read and that its root is
    /// a directory.
    pub fn open(device: D) -> Result<Self, Error> {
        let superblock = Superblock::read(&device)?;
        let filesystem = Self { device, superblock };
        if filesystem.root()?.file_type != FileType::Directory {
            return Err(Error::Invalid("the root is not a directory"));
        }
        Ok(filesystem)
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    pub fn superblock(&self) -> &Superblock {
        &self.superblock
    }

    /// The root directory.
    pub fn root(&self) -> Result<Inode, Error> {
        self.read_inode(self.superblock.root)
    }

    /// Reads inode `nid`.
    pub fn read_inode(&self, nid: u64) -> Result<Inode, Error> {
        self.inode(nid).map_err(|error| error.in_inode(nid))
    }

    fn inode(&self, nid: u64) -> Result<Inode, Error> {
        let start = nid
            .checked_mul(SLOT)
            .and_then(|offset| {
                self.superblock
                    .block_start(self.superblock.metadata)
                    .checked_add(offset)
            })
            .ok_or(Error::corrupted("inode number"))?;
        let mut bytes = [0; EXTENDED];
        let (compact, rest) = bytes
            .split_at_mut_checked(COMPACT)
            .ok_or(Error::corrupted("inode"))?;
        self.read_at(start, compact)?;
        if is_extended(compact)? {
            self.read_at(start.saturating_add(COMPACT as u64), rest)?;
        }
        Inode::parse(&self.superblock, nid, start, &bytes)
    }

    /// The target of the symbolic link `inode`. As current Linux, one that is empty or holds
    /// a zero byte is corrupted.
    pub fn read_link(&self, inode: &Inode) -> Result<Vec<u8>, Error> {
        if inode.file_type != FileType::Symlink {
            return Err(Error::NotSymlink);
        }
        let bad = Error::corrupted("the target of a symbolic link").in_inode(inode.nid);
        if inode.size == 0 || inode.size > TARGET_MAX {
            return Err(bad);
        }
        let mut target = vec![0; usize::try_from(inode.size).map_err(|_| bad)?];
        self.read(inode, 0, &mut target)?;
        if target.contains(&0) {
            return Err(bad);
        }
        Ok(target)
    }

    /// Fills `buffer` with the bytes at `offset` of the device, if it has them.
    pub(crate) fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        let end = offset.checked_add(buffer.len() as u64);
        if end.is_none_or(|end| end > self.device.size()) {
            return Err(Error::PastTheEnd(offset));
        }
        self.device.read(offset, buffer)
    }
}
