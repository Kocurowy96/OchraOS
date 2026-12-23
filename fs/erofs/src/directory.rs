// SPDX-License-Identifier: GPL-2.0-only

//! Directories (Linux: `fs/erofs/namei.c` and `dir.c`).
//!
//! A directory is a file made of blocks that can each be read alone. A block starts with
//! 12-byte entries (nid, where the name starts in the block, type), and the names follow
//! them without separators: a name ends where the next one starts, the last one at a zero
//! byte or at the end of the block. The first name starts right behind the last entry, so
//! its offset also says how many entries there are. The names are sorted through the whole
//! directory, `.` and `..` among them (so they need not come first: `-` sorts before `.`).

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::bytes::{u8_at, u16_at, u64_at};
use crate::{Device, Error, FileType, Filesystem, Inode};

/// The size of an entry.
const ENTRY: usize = 12;
/// The longest name.
const NAME_MAX: usize = 255;

/// An entry, as [`Filesystem::read_dir`] shows it.
#[derive(Clone, Copy, Debug)]
pub struct DirectoryEntry<'a> {
    pub name: &'a [u8],
    pub nid: u64,
    /// `None` for a type EROFS does not define.
    pub file_type: Option<FileType>,
    /// Where the entry after this one is, for [`Filesystem::read_dir`] to go on from; larger
    /// than any before it.
    pub next: u64,
}

/// One block of a directory.
struct Block {
    bytes: Vec<u8>,
    /// Its entries: at least one.
    count: usize,
}

impl Block {
    fn new(bytes: Vec<u8>) -> Result<Self, Error> {
        let names = usize::from(u16_at(&bytes, 8)?);
        if names == 0 || names % ENTRY != 0 || names >= bytes.len() {
            return Err(Error::corrupted("the first name of a directory block"));
        }
        Ok(Self {
            bytes,
            count: names / ENTRY,
        })
    }

    /// The bytes of the entry `index`, and those after it.
    fn entry(&self, index: usize) -> Result<&[u8], Error> {
        index
            .checked_mul(ENTRY)
            .and_then(|offset| self.bytes.get(offset..))
            .ok_or(Error::corrupted("directory entry"))
    }

    fn nid(&self, index: usize) -> Result<u64, Error> {
        u64_at(self.entry(index)?, 0)
    }

    fn file_type(&self, index: usize) -> Result<Option<FileType>, Error> {
        Ok(FileType::from_entry(u8_at(self.entry(index)?, 10)?))
    }

    fn name(&self, index: usize) -> Result<&[u8], Error> {
        let start = usize::from(u16_at(self.entry(index)?, 8)?);
        let next = index.saturating_add(1);
        let name = if next < self.count {
            let end = usize::from(u16_at(self.entry(next)?, 8)?);
            self.bytes.get(start..end)
        } else {
            self.bytes
                .get(start..)
                .and_then(|rest| rest.split(|byte| *byte == 0).next())
        };
        // A `/` or zero byte could never be looked up, and would confuse programs that
        // build paths.
        name.filter(|name| !name.is_empty() && name.len() <= NAME_MAX)
            .filter(|name| !name.iter().any(|byte| matches!(byte, 0 | b'/')))
            .ok_or(Error::corrupted("a name in a directory"))
    }

    /// The entry named `name`.
    fn find(&self, name: &[u8]) -> Result<Option<usize>, Error> {
        let mut low = 0;
        let mut high = self.count;
        while low < high {
            let middle = usize::midpoint(low, high);
            match self.name(middle)?.cmp(name) {
                Ordering::Less => low = middle.saturating_add(1),
                Ordering::Greater => high = middle,
                Ordering::Equal => return Ok(Some(middle)),
            }
        }
        Ok(None)
    }
}

impl<D: Device> Filesystem<D> {
    /// Looks `name` up in `directory`: the nid it names, if it is there.
    pub fn lookup(&self, directory: &Inode, name: &[u8]) -> Result<Option<u64>, Error> {
        self.find(directory, name)
            .map_err(|error| error.in_inode(directory.nid))
    }

    fn find(&self, directory: &Inode, name: &[u8]) -> Result<Option<u64>, Error> {
        // The name can only be in the last block whose first name is not after it.
        let mut candidate = None;
        let mut low = 0;
        let mut high = self.superblock().blocks_for(directory.size);
        while low < high {
            let middle = u64::midpoint(low, high);
            let block = self.directory_block(directory, middle)?;
            if block.name(0)? <= name {
                candidate = Some(block);
                low = middle.saturating_add(1);
            } else {
                high = middle;
            }
        }
        let Some(block) = candidate else {
            return Ok(None);
        };
        match block.find(name)? {
            Some(index) => Ok(Some(block.nid(index)?)),
            None => Ok(None),
        }
    }

    /// Calls `visit` with each entry of `directory` from position `from` on (0, or the
    /// `next` of an entry), until it returns `false`. `.` and `..` are entries like others.
    pub fn read_dir(
        &self,
        directory: &Inode,
        from: u64,
        mut visit: impl FnMut(DirectoryEntry<'_>) -> bool,
    ) -> Result<(), Error> {
        self.list(directory, from, &mut visit)
            .map_err(|error| error.in_inode(directory.nid))
    }

    fn list(
        &self,
        directory: &Inode,
        from: u64,
        visit: &mut dyn FnMut(DirectoryEntry<'_>) -> bool,
    ) -> Result<(), Error> {
        let size = self.superblock().block_size;
        // A position between two entries (a program may seek anywhere) means the later one.
        let mut first = usize::try_from(from % size)
            .unwrap_or(usize::MAX)
            .div_ceil(ENTRY);
        for number in from / size..self.superblock().blocks_for(directory.size) {
            let block = self.directory_block(directory, number)?;
            let start = number.saturating_mul(size.get());
            for index in first..block.count {
                let following = index.saturating_add(1);
                let next = if following < block.count {
                    following.saturating_mul(ENTRY)
                } else {
                    block.bytes.len()
                };
                let entry = DirectoryEntry {
                    name: block.name(index)?,
                    nid: block.nid(index)?,
                    file_type: block.file_type(index)?,
                    next: start.saturating_add(next as u64),
                };
                if !visit(entry) {
                    return Ok(());
                }
            }
            first = 0;
        }
        Ok(())
    }

    /// Block `number` of `directory`; the last one ends with the directory.
    fn directory_block(&self, directory: &Inode, number: u64) -> Result<Block, Error> {
        if directory.file_type != FileType::Directory {
            return Err(Error::NotDirectory);
        }
        let size = self.superblock().block_size.get();
        let mut bytes = vec![0; usize::try_from(size).unwrap_or(0)];
        let count = self.read(directory, number.saturating_mul(size), &mut bytes)?;
        bytes.truncate(count);
        Block::new(bytes)
    }
}
