// SPDX-License-Identifier: GPL-2.0-only

//! Changing directories: adding, removing and repointing entries, making a new
//! directory's first block, and dropping a hash index.
//!
//! The driver does not keep hash indexes up to date. Adding a name (or changing "..") in
//! an indexed directory first turns it into a plain one: its index blocks become empty
//! blocks of entries and the inode loses its index flag. Every name stays where it was, so
//! nothing is lost, and `e2fsck -D` (or Linux, as the directory grows) can index it again.
//! Removing a name keeps the index: the name's block stays where the index says it is.
//! (`docs/ext4.md`, "As built in P4b1".)

use alloc::vec;
use alloc::vec::Vec;

use crate::allocation::Reserve;
use crate::bytes::{put, put_u8, put_u16, put_u32, u32_at};
use crate::checksum::crc32c;
use crate::directory::{
    ENTRY_HEADER, MIN_ENTRY, NAME_LENGTH, RECORD_LENGTH, TAIL_FILE_TYPE, TAIL_SIZE, TYPE,
    entry_size,
};
use crate::filesystem::Filesystem;
use crate::inode::{FileType, Inode, flags};
use crate::map::Run;
use crate::superblock::incompat;
use crate::{Device, Error};

/// An entry found in a block: where it is and what it holds.
#[derive(Clone, Copy)]
struct Found {
    logical: u32,
    start: usize,
    end: usize,
    /// The entry before it in the same block, if any.
    previous: Option<usize>,
    inode: u32,
}

impl<D: Device> Filesystem<D> {
    /// Adds the entry `name` → `number` (of type `kind`) to `directory`: in the first gap
    /// large enough (the last block first, where the newest names are), or in a new block.
    /// The caller has checked that the name is not there yet, and writes the inode.
    pub(crate) fn add_entry(
        &mut self,
        directory: &mut Inode,
        name: &[u8],
        number: u32,
        kind: FileType,
        reserve: Reserve,
    ) -> Result<(), Error> {
        if directory.has_index() {
            self.drop_index(directory)?;
        }
        let blocks = u32::try_from(self.directory_blocks(directory))
            .map_err(|_| Error::corrupted("directory too large"))?;
        let mut block = vec![0; self.block_len()];
        if let Some(last) = blocks.checked_sub(1)
            && self
                .read_directory_block(directory, last, &mut block)?
                .is_none()
            && self.insert_into_block(directory, last, &mut block, name, number, kind)?
        {
            return Ok(());
        }
        let mut logical = 0;
        while let Some(found) =
            self.next_directory_block(directory, logical, blocks.saturating_sub(1), &mut block)?
        {
            if self.insert_into_block(directory, found, &mut block, name, number, kind)? {
                return Ok(());
            }
            logical = found.saturating_add(1);
        }
        // No room anywhere: a new block, all of it for the new entry.
        let end = self.entries_end();
        block.fill(0);
        self.put_entry(&mut block, 0, end, number, name, kind)?;
        self.append_directory_block(directory, block, reserve)
    }

    /// Puts the entry into block `logical` (read into `block`) if it has room: in a free
    /// entry big enough, or after a used one with enough left over after its own name.
    /// Returns whether it did.
    fn insert_into_block(
        &mut self,
        directory: &Inode,
        logical: u32,
        block: &mut [u8],
        name: &[u8],
        number: u32,
        kind: FileType,
    ) -> Result<bool, Error> {
        let needed = entry_size(name.len());
        let mut place = None;
        self.for_each_entry(directory, logical, block, |range, inode, entry_name, _| {
            let length = range.end.saturating_sub(range.start);
            let used = if inode == 0 {
                0
            } else {
                entry_size(entry_name.len())
            };
            if length.saturating_sub(used) >= needed {
                place = Some((range, used));
                return false;
            }
            true
        })?;
        let Some((range, used)) = place else {
            return Ok(false);
        };
        let at = if used == 0 {
            range.start
        } else {
            self.set_record_length(block, range.start, used)?;
            range.start.saturating_add(used)
        };
        let length = range.end.saturating_sub(at);
        self.put_entry(block, at, length, number, name, kind)?;
        self.write_directory_block(directory, logical, block)?;
        Ok(true)
    }

    /// The first block of `directory` from `logical` on, before `end`, that is not a hole,
    /// read into `block`. Holes are skipped whole, so a corrupt size of billions of blocks
    /// costs no more than the blocks that are there.
    fn next_directory_block(
        &self,
        directory: &Inode,
        mut logical: u32,
        end: u32,
        block: &mut [u8],
    ) -> Result<Option<u32>, Error> {
        while logical < end {
            match self.read_directory_block(directory, logical, block)? {
                None => return Ok(Some(logical)),
                Some(hole) => logical = logical.saturating_add(hole.max(1)),
            }
        }
        Ok(None)
    }

    /// Removes the entry `name` from `directory` and returns the inode it named: merged
    /// into the entry before it in the block, or, as the first one, left with inode 0
    /// (Linux's `ext4_generic_delete_entry`).
    pub(crate) fn remove_entry(&mut self, directory: &Inode, name: &[u8]) -> Result<u32, Error> {
        let (found, mut block) = self.find_entry(directory, name)?.ok_or(Error::NotFound)?;
        match found.previous {
            Some(previous) => {
                let length = found.end.saturating_sub(previous);
                self.set_record_length(&mut block, previous, length)?;
            }
            None => put_u32(&mut block, found.start, 0)?,
        }
        self.write_directory_block(directory, found.logical, &mut block)?;
        Ok(found.inode)
    }

    /// Points the entry `name` of `directory` at `number` (of type `kind`) instead; returns
    /// the inode it named before. The name's place does not change, so an index stays
    /// right.
    pub(crate) fn replace_entry(
        &mut self,
        directory: &Inode,
        name: &[u8],
        number: u32,
        kind: FileType,
    ) -> Result<u32, Error> {
        let (found, mut block) = self.find_entry(directory, name)?.ok_or(Error::NotFound)?;
        put_u32(&mut block, found.start, number)?;
        put_u8(
            &mut block,
            found.start.saturating_add(TYPE),
            self.type_byte(kind),
        )?;
        self.write_directory_block(directory, found.logical, &mut block)?;
        Ok(found.inode)
    }

    /// Points `directory`'s ".." (the second entry of its first block) at `parent`.
    pub(crate) fn set_parent(&mut self, directory: &mut Inode, parent: u32) -> Result<(), Error> {
        if directory.has_index() {
            self.drop_index(directory)?;
        }
        let mut block = vec![0; self.block_len()];
        if self
            .read_directory_block(directory, 0, &mut block)?
            .is_some()
        {
            return Err(
                Error::corrupted("directory without a first block").in_inode(directory.number)
            );
        }
        let mut dotdot = None;
        self.for_each_entry(directory, 0, &block, |range, _, name, _| {
            if name == b".." {
                dotdot = Some(range.start);
            }
            dotdot.is_none()
        })?;
        let at = dotdot
            .ok_or(Error::corrupted("directory without \"..\"").in_inode(directory.number))?;
        put_u32(&mut block, at, parent)?;
        self.write_directory_block(directory, 0, &mut block)
    }

    /// Whether `directory` holds nothing but "." and "..".
    pub(crate) fn is_empty_directory(&self, directory: &Inode) -> Result<bool, Error> {
        let mut empty = true;
        self.read_dir(directory, 0, |entry| {
            if entry.name != b"." && entry.name != b".." {
                empty = false;
            }
            empty
        })?;
        Ok(empty)
    }

    /// Gives new directory `directory` its first block: "." and "..".
    pub(crate) fn init_directory(
        &mut self,
        directory: &mut Inode,
        parent: u32,
        reserve: Reserve,
    ) -> Result<(), Error> {
        let mut block = vec![0; self.block_len()];
        let rest = self.entries_end().saturating_sub(MIN_ENTRY);
        self.put_entry(
            &mut block,
            0,
            MIN_ENTRY,
            directory.number,
            b".",
            FileType::Directory,
        )?;
        self.put_entry(
            &mut block,
            MIN_ENTRY,
            rest,
            parent,
            b"..",
            FileType::Directory,
        )?;
        self.append_directory_block(directory, block, reserve)
    }

    /// Turns indexed `directory` into a plain one: the index root keeps "." and "..", each
    /// index node becomes one empty entry, and the inode loses its index flag. The caller
    /// writes the inode.
    fn drop_index(&mut self, directory: &mut Inode) -> Result<(), Error> {
        let blocks = u32::try_from(self.directory_blocks(directory))
            .map_err(|_| Error::corrupted("directory too large"))?;
        let end = self.entries_end();
        let mut block = vec![0; self.block_len()];
        let mut next = 0;
        while let Some(logical) = self.next_directory_block(directory, next, blocks, &mut block)? {
            next = logical.saturating_add(1);
            if !self.is_index_block(directory, logical, &block)? {
                continue;
            }
            if logical == 0 {
                // "." and ".." stay; ".." takes the rest of the block, where the index was.
                let dot = u32_at(&block, 0)?;
                let parent = u32_at(&block, MIN_ENTRY)?;
                block.fill(0);
                self.put_entry(&mut block, 0, MIN_ENTRY, dot, b".", FileType::Directory)?;
                let rest = end.saturating_sub(MIN_ENTRY);
                self.put_entry(
                    &mut block,
                    MIN_ENTRY,
                    rest,
                    parent,
                    b"..",
                    FileType::Directory,
                )?;
            } else {
                block.fill(0);
                self.set_record_length(&mut block, 0, end)?;
            }
            self.write_directory_block(directory, logical, &mut block)?;
        }
        directory.flags &= !flags::INDEX;
        Ok(())
    }

    /// The entry `name` in `directory` and the block it is in, by scanning every block.
    fn find_entry(
        &self,
        directory: &Inode,
        name: &[u8],
    ) -> Result<Option<(Found, Vec<u8>)>, Error> {
        let blocks = u32::try_from(self.directory_blocks(directory))
            .map_err(|_| Error::corrupted("directory too large"))?;
        let mut block = vec![0; self.block_len()];
        let mut next = 0;
        while let Some(logical) = self.next_directory_block(directory, next, blocks, &mut block)? {
            next = logical.saturating_add(1);
            let mut found = None;
            let mut previous = None;
            self.for_each_entry(directory, logical, &block, |range, inode, entry_name, _| {
                if inode != 0 && entry_name == name {
                    found = Some(Found {
                        logical,
                        start: range.start,
                        end: range.end,
                        previous,
                        inode,
                    });
                    return false;
                }
                previous = Some(range.start);
                true
            })?;
            if let Some(found) = found {
                return Ok(Some((found, block)));
            }
        }
        Ok(None)
    }

    /// Writes an entry at `at` of `block`, `length` bytes long.
    fn put_entry(
        &self,
        block: &mut [u8],
        at: usize,
        length: usize,
        number: u32,
        name: &[u8],
        kind: FileType,
    ) -> Result<(), Error> {
        let name_length = u8::try_from(name.len()).map_err(|_| Error::NameTooLong)?;
        if length < entry_size(name.len()) {
            return Err(Error::corrupted("directory entry too short for its name"));
        }
        put_u32(block, at, number)?;
        self.set_record_length(block, at, length)?;
        put_u8(block, at.saturating_add(NAME_LENGTH), name_length)?;
        put_u8(block, at.saturating_add(TYPE), self.type_byte(kind))?;
        put(block, at.saturating_add(ENTRY_HEADER), name)
    }

    /// Stores an entry's `rec_len` (Linux's `ext4_rec_len_to_disk`: in 64 KiB blocks, a
    /// whole block is 65535 and bits 16–17 go into the low two bits).
    fn set_record_length(&self, block: &mut [u8], at: usize, length: usize) -> Result<(), Error> {
        let stored = if length < 65536 {
            length
        } else if length == self.block_len() {
            65535
        } else {
            (length & 65532) | ((length >> 16) & 3)
        };
        let stored =
            u16::try_from(stored).map_err(|_| Error::corrupted("directory entry too long"))?;
        put_u16(block, at.saturating_add(RECORD_LENGTH), stored)
    }

    /// The type byte of an entry: the type with `filetype`, 0 without.
    fn type_byte(&self, kind: FileType) -> u8 {
        if !self.superblock.has_incompat(incompat::FILETYPE) {
            return 0;
        }
        match kind {
            FileType::Regular => 1,
            FileType::Directory => 2,
            FileType::CharacterDevice => 3,
            FileType::BlockDevice => 4,
            FileType::Fifo => 5,
            FileType::Socket => 6,
            FileType::Symlink => 7,
        }
    }

    /// Where the entries of a block end: before the checksum tail with `metadata_csum`.
    fn entries_end(&self) -> usize {
        if self.superblock.metadata_csum() {
            self.block_len().saturating_sub(TAIL_SIZE)
        } else {
            self.block_len()
        }
    }

    /// Writes block `logical` of `directory`, with its checksum tail.
    fn write_directory_block(
        &mut self,
        directory: &Inode,
        logical: u32,
        block: &mut [u8],
    ) -> Result<(), Error> {
        self.seal_directory_block(directory, block)?;
        match self.map(directory, logical)? {
            Run::Data { start, .. } => self.write_block(start, block),
            Run::Zeros { .. } | Run::Unwritten { .. } => {
                Err(Error::corrupted("writing a directory hole").in_inode(directory.number))
            }
        }
    }

    /// With `metadata_csum`: the tail (inode 0, rec_len 12, no name, type 0xde) and its
    /// crc32c from the directory's seed over the block before it.
    fn seal_directory_block(&self, directory: &Inode, block: &mut [u8]) -> Result<(), Error> {
        if !self.superblock.metadata_csum() {
            return Ok(());
        }
        let at = self.block_len().saturating_sub(TAIL_SIZE);
        put_u32(block, at, 0)?;
        put_u16(block, at.saturating_add(RECORD_LENGTH), TAIL_SIZE as u16)?;
        put_u8(block, at.saturating_add(NAME_LENGTH), 0)?;
        put_u8(block, at.saturating_add(TYPE), TAIL_FILE_TYPE)?;
        let covered = block
            .get(..at)
            .ok_or(Error::corrupted("directory block too small"))?;
        let crc = crc32c(directory.checksum_seed, covered);
        put_u32(block, at.saturating_add(8), crc)
    }

    /// Adds `block` at the end of `directory`, which grows by a block.
    fn append_directory_block(
        &mut self,
        directory: &mut Inode,
        mut block: Vec<u8>,
        reserve: Reserve,
    ) -> Result<(), Error> {
        self.seal_directory_block(directory, &mut block)?;
        let logical = u32::try_from(self.directory_blocks(directory))
            .map_err(|_| Error::corrupted("directory too large"))?;
        self.put_new_block(directory, logical, &block, reserve)?;
        directory.size = directory.size.saturating_add(self.superblock.block_bytes());
        Ok(())
    }
}
