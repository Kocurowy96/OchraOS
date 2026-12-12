// SPDX-License-Identifier: GPL-2.0-only

//! Directories: files whose blocks hold a list of entries (`struct ext4_dir_entry_2`).
//!
//! Each entry has an inode number, its own length (`rec_len`, which also covers the free
//! space after it), the name's length, a file type and the name. Entries never cross a
//! block; the last one in a block stretches to its end. A deleted entry is merged into the
//! one before it, or has inode 0. With `metadata_csum`, every block ends with a fake
//! 12-byte entry holding a checksum (the "tail").
//!
//! A large directory can have a hash index (htree): block 0 then holds "." and "..", and,
//! hidden after them, a sorted table of (hash, block) pairs saying which block holds which
//! names; a second (or third) level of such tables sits in blocks that look like a single
//! empty entry. The leaves are ordinary directory blocks. A lookup hashes the name and reads
//! one leaf (or a few, if names with the same hash spill over).

use alloc::vec;
use alloc::vec::Vec;

use crate::bytes::{slice, u8_at, u16_at, u32_at};
use crate::checksum::crc32c;
use crate::filesystem::Filesystem;
use crate::hash;
use crate::inode::{FileType, Inode};
use crate::map::Run;
use crate::superblock::{compat, incompat};
use crate::{Device, Error};

/// The fixed part of an entry: inode (4 bytes), rec_len (2), name length (1), file type
/// (1).
pub(crate) const ENTRY_HEADER: usize = 8;
pub(crate) const RECORD_LENGTH: usize = 4;
pub(crate) const NAME_LENGTH: usize = 6;
pub(crate) const TYPE: usize = 7;
/// The smallest entry (a name of up to 4 bytes).
pub(crate) const MIN_ENTRY: usize = 12;
pub(crate) const MAX_NAME: usize = 255;
/// The checksum tail: an entry with inode 0, rec_len 12, no name and this file type.
pub(crate) const TAIL_SIZE: usize = 12;
pub(crate) const TAIL_FILE_TYPE: u8 = 0xde;
/// In block 0 of an indexed directory: "." (12 bytes), ".." (12 bytes), then the root info.
const ROOT_INFO: usize = 24;
const ROOT_INFO_LENGTH: u8 = 8;
/// Where the (limit, count) pair starts in the root, and in a node (after its fake entry).
const ROOT_TABLE: usize = 32;
const NODE_TABLE: usize = 8;
/// A (hash, block) pair; the first one's hash field holds the limit and count instead.
const INDEX_ENTRY: usize = 8;

/// One directory entry, as `read_dir` hands it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectoryEntry<'a> {
    pub inode: u32,
    pub name: &'a [u8],
    /// The type from the entry, if the filesystem records types (`filetype`).
    pub file_type: Option<FileType>,
    /// Where the entry starts, in bytes from the start of the directory.
    pub offset: u64,
    /// Where the next entry starts: the position to continue from.
    pub next: u64,
}

/// What one level of an index lookup found.
enum Step {
    Found(u32),
    /// Not in this node's range; the level above may continue with its next entry.
    NotHere,
    /// The next hash differs: the name is not in the directory.
    Stop,
}

/// A table of (hash, block) pairs in an index block, checked.
struct Table {
    /// Where the (limit, count) pair is.
    start: usize,
    count: usize,
}

impl Table {
    fn hash(&self, block: &[u8], index: usize) -> Result<u32, Error> {
        u32_at(block, self.entry(index)?)
    }

    /// The directory block a pair points to; the top byte is reserved.
    fn block(&self, block: &[u8], index: usize) -> Result<u32, Error> {
        Ok(u32_at(block, self.entry(index)?.saturating_add(4))? & 0x00ff_ffff)
    }

    fn entry(&self, index: usize) -> Result<usize, Error> {
        index
            .checked_mul(INDEX_ENTRY)
            .and_then(|offset| offset.checked_add(self.start))
            .ok_or(Error::corrupted("index entry out of range"))
    }

    /// The last pair whose hash is at most `hash` (pair 0 covers everything below pair 1).
    fn search(&self, block: &[u8], hash: u32) -> Result<usize, Error> {
        let (mut low, mut high) = (1, self.count);
        while low < high {
            let middle = low.saturating_add(high.saturating_sub(low) / 2);
            if self.hash(block, middle)? > hash {
                high = middle;
            } else {
                low = middle.saturating_add(1);
            }
        }
        Ok(low.saturating_sub(1))
    }
}

impl<D: Device> Filesystem<D> {
    /// Calls `visit` with each entry of directory `directory` that starts at byte `offset`
    /// or later, in the order of the blocks, until it returns `false`. Deleted entries are
    /// skipped; "." and ".." are entries like any other.
    pub fn read_dir(
        &self,
        directory: &Inode,
        offset: u64,
        mut visit: impl FnMut(&DirectoryEntry<'_>) -> bool,
    ) -> Result<(), Error> {
        self.check_directory(directory)?;
        let block_bytes = self.superblock.block_bytes();
        let blocks = self.directory_blocks(directory);
        let mut logical = offset.checked_div(block_bytes).unwrap_or(0);
        let mut block = vec![0; self.block_len()];
        while logical < blocks {
            let number =
                u32::try_from(logical).map_err(|_| Error::corrupted("directory too large"))?;
            if let Some(skip) = self.read_directory_block(directory, number, &mut block)? {
                // A hole: no entries there.
                logical = logical.saturating_add(u64::from(skip));
                continue;
            }
            let base = logical.saturating_mul(block_bytes);
            let more =
                self.for_each_entry(directory, number, &block, |at, inode, name, kind| {
                    let start = base.saturating_add(at.start as u64);
                    if inode == 0 || start < offset {
                        return true;
                    }
                    visit(&DirectoryEntry {
                        inode,
                        name,
                        file_type: kind,
                        offset: start,
                        next: base.saturating_add(at.end as u64),
                    })
                })?;
            if !more {
                break;
            }
            logical = logical.saturating_add(1);
        }
        Ok(())
    }

    /// The inode number `name` refers to in `directory`, or `None`.
    ///
    /// An indexed directory is looked up through its index. If the index is broken, the
    /// problem goes to [`Device::report`] and the lookup scans every block instead, so a
    /// broken index never hides a file (as Linux falls back in `ext4_find_entry`).
    pub fn lookup(&self, directory: &Inode, name: &[u8]) -> Result<Option<u32>, Error> {
        self.check_directory(directory)?;
        if name.is_empty() || name.len() > MAX_NAME {
            return Ok(None);
        }
        if self.is_indexed(directory) {
            match self.lookup_in_index(directory, name) {
                Ok(found) => return Ok(found),
                Err(Error::Io) => return Err(Error::Io),
                Err(problem) => self.device.report(&problem.in_inode(directory.number)),
            }
        }
        self.lookup_by_scan(directory, name)
    }

    /// Like [`lookup`](Self::lookup), but only through the index, with no fallback: for
    /// tests that check the index itself. A directory without one is
    /// [`Error::Unsupported`].
    pub fn lookup_with_index(&self, directory: &Inode, name: &[u8]) -> Result<Option<u32>, Error> {
        self.check_directory(directory)?;
        if !self.is_indexed(directory) {
            return Err(Error::Unsupported("directory without an index"));
        }
        self.lookup_in_index(directory, name)
            .map_err(|error| error.in_inode(directory.number))
    }

    fn lookup_by_scan(&self, directory: &Inode, name: &[u8]) -> Result<Option<u32>, Error> {
        let blocks = self.directory_blocks(directory);
        let mut block = vec![0; self.block_len()];
        let mut logical: u64 = 0;
        while logical < blocks {
            let number =
                u32::try_from(logical).map_err(|_| Error::corrupted("directory too large"))?;
            if let Some(skip) = self.read_directory_block(directory, number, &mut block)? {
                logical = logical.saturating_add(u64::from(skip));
                continue;
            }
            if let Some(found) = self.search_block(directory, number, &block, name)? {
                return Ok(Some(found));
            }
            logical = logical.saturating_add(1);
        }
        Ok(None)
    }

    /// Linux's `dx_probe` and `ext4_htree_next_block`: from the root down to a leaf by the
    /// hash, then on to the next leaves while their hash says they continue it.
    fn lookup_in_index(&self, directory: &Inode, name: &[u8]) -> Result<Option<u32>, Error> {
        let mut root = vec![0; self.block_len()];
        self.read_index_block(directory, 0, &mut root)?;
        let info = |offset: usize| u8_at(&root, ROOT_INFO.saturating_add(offset));
        let version = info(4)?;
        let levels = info(6)?;
        if info(7)? & 1 != 0 {
            return Err(Error::corrupted("index with unknown flags"));
        }
        let max_levels = if self.superblock.has_incompat(incompat::LARGEDIR) {
            3
        } else {
            2
        };
        if levels >= max_levels {
            return Err(Error::corrupted("index too deep"));
        }
        let hash = hash::hash(
            name,
            version,
            self.superblock.unsigned_hash,
            &self.superblock.hash_seed,
        )
        .ok_or(Error::corrupted("index with an unknown hash"))?;
        let table = self.index_table(directory, &root, true)?;
        let mut path = Vec::new();
        // Each leaf can be read at most once; more reads mean the index loops.
        let mut budget = self.directory_blocks(directory);
        let step = self.search_index(
            directory,
            &root,
            &table,
            levels,
            hash,
            name,
            &mut path,
            &mut budget,
        )?;
        Ok(match step {
            Step::Found(inode) => Some(inode),
            Step::NotHere | Step::Stop => None,
        })
    }

    /// One level of the index. `levels` is how many levels of nodes are still below.
    #[allow(clippy::too_many_arguments)]
    fn search_index(
        &self,
        directory: &Inode,
        block: &[u8],
        table: &Table,
        levels: u8,
        hash: u32,
        name: &[u8],
        path: &mut Vec<u32>,
        budget: &mut u64,
    ) -> Result<Step, Error> {
        let first = table.search(block, hash)?;
        let mut child = vec![0; self.block_len()];
        for index in first..table.count {
            // Past the first pair, go on only while the hash continues (its lowest bit
            // marks the continuation of a run of equal hashes).
            if index > first && table.hash(block, index)? & !1 != hash {
                return Ok(Step::Stop);
            }
            let number = table.block(block, index)?;
            if number == 0 || path.contains(&number) {
                return Err(Error::corrupted("index points back up the tree"));
            }
            *budget = budget
                .checked_sub(1)
                .ok_or(Error::corrupted("index visits too many blocks"))?;
            if levels == 0 {
                self.read_leaf_block(directory, number, &mut child)?;
                if let Some(found) = self.search_block(directory, number, &child, name)? {
                    return Ok(Step::Found(found));
                }
                continue;
            }
            self.read_index_block(directory, number, &mut child)?;
            let below = self.index_table(directory, &child, false)?;
            path.push(number);
            let step = self.search_index(
                directory,
                &child,
                &below,
                levels.saturating_sub(1),
                hash,
                name,
                path,
                budget,
            )?;
            path.pop();
            match step {
                Step::NotHere => {}
                found_or_stop => return Ok(found_or_stop),
            }
        }
        Ok(Step::NotHere)
    }

    /// The table of an index block: its limit must be what the block has room for, its
    /// count within the limit and not zero, its hashes sorted (`dx_probe`), and, with
    /// `metadata_csum`, its tail checksum right (`ext4_dx_csum_verify`).
    fn index_table(&self, directory: &Inode, block: &[u8], is_root: bool) -> Result<Table, Error> {
        let block_size = self.block_len();
        let start = if is_root {
            if self.record_length(block, 0)? != MIN_ENTRY
                || self.record_length(block, MIN_ENTRY)? != block_size.saturating_sub(MIN_ENTRY)
                || u32_at(block, ROOT_INFO)? != 0
                || u8_at(block, ROOT_INFO.saturating_add(5))? != ROOT_INFO_LENGTH
            {
                return Err(Error::corrupted("wrong index root"));
            }
            ROOT_TABLE
        } else {
            if self.record_length(block, 0)? != block_size {
                return Err(Error::corrupted("wrong index node"));
            }
            NODE_TABLE
        };
        let csum = self.superblock.metadata_csum();
        let room = block_size.saturating_sub(start) / INDEX_ENTRY;
        let expected_limit = room.saturating_sub(usize::from(csum));
        let limit = usize::from(u16_at(block, start)?);
        let count = usize::from(u16_at(block, start.saturating_add(2))?);
        if limit != expected_limit {
            return Err(Error::corrupted("wrong index limit"));
        }
        if count == 0 || count > limit {
            return Err(Error::corrupted("wrong index count"));
        }
        let table = Table { start, count };
        let mut previous = 0;
        for index in 1..count {
            let hash = table.hash(block, index)?;
            if hash < previous {
                return Err(Error::corrupted("index hashes out of order"));
            }
            previous = hash;
        }
        if csum {
            // The tail (4 reserved bytes, then the checksum) follows the room for `limit`
            // pairs; the checksum covers the pairs in use and the reserved bytes.
            let tail = table.entry(limit)?;
            let used = table.entry(count)?;
            let stored = u32_at(block, tail.saturating_add(4))?;
            let crc = crc32c(directory.checksum_seed, slice(block, 0, used)?);
            let crc = crc32c(crc, slice(block, tail, 4)?);
            if crc32c(crc, &[0; 4]) != stored {
                return Err(Error::bad_checksum("directory index block"));
            }
        }
        Ok(table)
    }

    /// Searches one block for `name`.
    fn search_block(
        &self,
        directory: &Inode,
        number: u32,
        block: &[u8],
        name: &[u8],
    ) -> Result<Option<u32>, Error> {
        let mut found = None;
        self.for_each_entry(directory, number, block, |_, inode, entry_name, _| {
            if inode != 0 && entry_name == name {
                found = Some(inode);
                return false;
            }
            true
        })?;
        Ok(found)
    }

    /// Calls `visit` with each entry of block `number` of the directory (its byte range in
    /// the block, inode, name and type) until it returns `false`; returns whether it went
    /// to the end. Checks every entry as Linux's `__ext4_check_dir_entry`, and the block's
    /// checksum tail.
    pub(crate) fn for_each_entry<'a>(
        &self,
        directory: &Inode,
        number: u32,
        block: &'a [u8],
        mut visit: impl FnMut(core::ops::Range<usize>, u32, &'a [u8], Option<FileType>) -> bool,
    ) -> Result<bool, Error> {
        let block_size = self.block_len();
        let index_block = self.is_index_block(directory, number, block)?;
        // Index blocks have no tail (they are checked as index blocks when the index is
        // used); a leaf with `metadata_csum` must end with one.
        let end = if self.superblock.metadata_csum() && !index_block {
            self.verify_leaf_tail(directory, block)
                .map_err(|error| error.in_inode(directory.number))?;
            block_size.saturating_sub(TAIL_SIZE)
        } else {
            block_size
        };
        let with_types = self.superblock.has_incompat(incompat::FILETYPE);
        let mut at = 0;
        while at < end {
            let length = self.record_length(block, at)?;
            let inode = u32_at(block, at)?;
            let name_length = usize::from(u8_at(block, at.saturating_add(NAME_LENGTH))?);
            let next = at.saturating_add(length);
            let problem = if length < MIN_ENTRY {
                Some("directory entry shorter than the minimum")
            } else if length % 4 != 0 {
                Some("directory entry length not a multiple of 4")
            } else if length < entry_size(name_length) {
                Some("directory entry too short for its name")
            } else if next > end {
                Some("directory entry past the end of the block")
            } else if next != end && next > end.saturating_sub(MIN_ENTRY) {
                Some("directory entry too close to the end of the block")
            } else if inode > self.superblock.inodes_count {
                Some("directory entry with an inode out of range")
            } else {
                None
            };
            if let Some(what) = problem {
                return Err(Error::corrupted(what).in_inode(directory.number));
            }
            let name = slice(block, at.saturating_add(ENTRY_HEADER), name_length)?;
            let kind = if with_types {
                file_type(u8_at(block, at.saturating_add(TYPE))?)
            } else {
                None
            };
            if !visit(at..next, inode, name, kind) {
                return Ok(false);
            }
            at = next;
        }
        Ok(true)
    }

    /// The tail: an entry with inode 0, rec_len 12, no name and type 0xde, then
    /// crc32c from the directory's seed over everything before it
    /// (`ext4_dirblock_csum_verify`).
    fn verify_leaf_tail(&self, directory: &Inode, block: &[u8]) -> Result<(), Error> {
        let at = self.block_len().saturating_sub(TAIL_SIZE);
        let is_tail = u32_at(block, at)? == 0
            && self.record_length(block, at)? == TAIL_SIZE
            && u8_at(block, at.saturating_add(NAME_LENGTH))? == 0
            && u8_at(block, at.saturating_add(TYPE))? == TAIL_FILE_TYPE;
        if !is_tail {
            return Err(Error::bad_checksum(
                "directory block without a checksum tail",
            ));
        }
        let stored = u32_at(block, at.saturating_add(8))?;
        if crc32c(directory.checksum_seed, slice(block, 0, at)?) != stored {
            return Err(Error::bad_checksum("directory block"));
        }
        Ok(())
    }

    /// Whether block `number` of an indexed directory is an index block: block 0, or one
    /// that is a single empty entry spanning the block (Linux's `is_dx_internal_node`).
    pub(crate) fn is_index_block(
        &self,
        directory: &Inode,
        number: u32,
        block: &[u8],
    ) -> Result<bool, Error> {
        if !self.is_indexed(directory) {
            return Ok(false);
        }
        Ok(number == 0
            || (u32_at(block, 0)? == 0 && self.record_length(block, 0)? == self.block_len()))
    }

    /// An entry's `rec_len`. Blocks of 64 KiB cannot store their size in 16 bits, so there
    /// 0 and 65535 mean the whole block and the low two bits are bits 16–17
    /// (`ext4_rec_len_from_disk`).
    pub(crate) fn record_length(&self, block: &[u8], at: usize) -> Result<usize, Error> {
        let stored = usize::from(u16_at(block, at.saturating_add(RECORD_LENGTH))?);
        if self.block_len() < 65536 {
            return Ok(stored);
        }
        Ok(if stored == 0 || stored == 65535 {
            self.block_len()
        } else {
            (stored & 65532) | ((stored & 3) << 16)
        })
    }

    /// Reads block `number` of the directory into `block`; returns how many blocks to skip
    /// if it is a hole.
    pub(crate) fn read_directory_block(
        &self,
        directory: &Inode,
        number: u32,
        block: &mut [u8],
    ) -> Result<Option<u32>, Error> {
        match self.map(directory, number)? {
            Run::Data { start, .. } => {
                self.read_block(start, block)?;
                Ok(None)
            }
            Run::Zeros { length } | Run::Unwritten { length, .. } => Ok(Some(length.max(1))),
        }
    }

    /// Reads a block the index points to: it must be inside the directory and not a hole.
    fn read_index_block(
        &self,
        directory: &Inode,
        number: u32,
        block: &mut [u8],
    ) -> Result<(), Error> {
        self.read_leaf_block(directory, number, block)?;
        if !self.is_index_block(directory, number, block)? {
            return Err(Error::corrupted(
                "leaf block where the index expects an index block",
            ));
        }
        Ok(())
    }

    fn read_leaf_block(
        &self,
        directory: &Inode,
        number: u32,
        block: &mut [u8],
    ) -> Result<(), Error> {
        if u64::from(number) >= self.directory_blocks(directory) {
            return Err(Error::corrupted(
                "index points past the end of the directory",
            ));
        }
        match self.read_directory_block(directory, number, block)? {
            None => Ok(()),
            Some(_) => Err(Error::corrupted("index points to a hole")),
        }
    }

    /// Linux's `is_dx`: the index counts only if the filesystem has `dir_index`.
    pub(crate) fn is_indexed(&self, directory: &Inode) -> bool {
        directory.has_index() && self.superblock.has_compat(compat::DIR_INDEX)
    }

    pub(crate) fn directory_blocks(&self, directory: &Inode) -> u64 {
        directory.size.div_ceil(self.superblock.block_bytes())
    }

    pub(crate) fn check_directory(&self, directory: &Inode) -> Result<(), Error> {
        if directory.is_directory() {
            Ok(())
        } else {
            Err(Error::corrupted("not a directory").in_inode(directory.number))
        }
    }
}

/// The room an entry with a name of `name_length` bytes needs (`ext4_dir_rec_len`).
pub(crate) fn entry_size(name_length: usize) -> usize {
    name_length.saturating_add(ENTRY_HEADER).saturating_add(3) & !3
}

/// The type byte of an entry (`EXT4_FT_*`); an unknown one is no type, as in Linux.
fn file_type(byte: u8) -> Option<FileType> {
    Some(match byte {
        1 => FileType::Regular,
        2 => FileType::Directory,
        3 => FileType::CharacterDevice,
        4 => FileType::BlockDevice,
        5 => FileType::Fifo,
        6 => FileType::Socket,
        7 => FileType::Symlink,
        _ => return None,
    })
}
