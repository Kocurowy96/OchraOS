// SPDX-License-Identifier: GPL-2.0-only

//! Where a file's blocks are on the disk: "logical" block N of the file is "physical"
//! block M of the filesystem.
//!
//! ext4 files describe this with a tree of extents. Each node starts with a 12-byte header
//! (magic, entries in use, room for entries, depth). A leaf entry says "file blocks L to
//! L + n - 1 are disk blocks P to P + n - 1"; an index entry says "for file blocks from L
//! on, look in the node in disk block P". The root sits in the inode's `i_block` (room for
//! four entries); deeper nodes take a block each and end with a checksum.
//!
//! ext2 and ext3 files use block maps instead: `i_block` holds 12 block numbers, then one of
//! a block full of block numbers, then one of a block of such blocks, then one more level.

use alloc::vec;
use alloc::vec::Vec;

use crate::bytes::{join, u16_at, u32_at};
use crate::checksum::crc32c;
use crate::filesystem::Filesystem;
use crate::inode::Inode;
use crate::{Device, Error};

pub(crate) const EXTENT_MAGIC: u16 = 0xf30a;
pub(crate) const HEADER_SIZE: usize = 12;
pub(crate) const ENTRY_SIZE: usize = 12;
/// Linux's `EXT4_MAX_EXTENT_DEPTH`.
pub(crate) const MAX_DEPTH: u16 = 5;
/// An extent longer than this is "unwritten": allocated, but reads as zeros.
pub(crate) const MAX_INITIALIZED_LENGTH: u16 = 32768;

/// What a run of a file's blocks is, from the block asked for on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
    /// `length` blocks at disk block `start`.
    Data { start: u64, length: u32 },
    /// `length` blocks that read as zeros: a hole.
    Zeros { length: u32 },
    /// `length` blocks at disk block `start` that are allocated but read as zeros (an
    /// unwritten extent).
    Unwritten { start: u64, length: u32 },
}

impl<D: Device> Filesystem<D> {
    /// The run of `inode`'s blocks that starts at its logical block `logical`.
    pub(crate) fn map(&self, inode: &Inode, logical: u32) -> Result<Run, Error> {
        let result = if inode.uses_extents() {
            self.map_extents(inode, logical)
        } else {
            self.map_blocks(inode, logical)
        };
        result.map_err(|error| error.in_inode(inode.number))
    }

    /// Checks the root of the extent tree in the inode, as Linux does when it reads an
    /// inode (`ext4_ext_check_inode`); the nodes below are checked as they are read.
    pub(crate) fn check_extent_root(&self, inode: &Inode) -> Result<(), Error> {
        self.check_extent_node(&inode.block, true, None).map(|_| ())
    }

    fn map_extents(&self, inode: &Inode, logical: u32) -> Result<Run, Error> {
        let mut node: Vec<u8> = inode.block.to_vec();
        let mut header = self.check_extent_node(&node, true, None)?;
        // Where the subtree being searched ends: the next index entry's first block. A
        // hole after a leaf's last extent ends there, not at the end of the file.
        let mut end = None;
        // Each step goes one level down; the depth falls by one each time, from at most 5.
        for _ in 0..=MAX_DEPTH {
            if header.depth == 0 {
                return search_leaf(&node, &header, logical, end);
            }
            let (child, next) = match search_index(&node, &header, logical)? {
                Ok(found) => found,
                Err(hole) => return Ok(Run::Zeros { length: hole }),
            };
            end = match (end, next) {
                (Some(end), Some(next)) => Some(next.min(end)),
                (end, next) => end.or(next),
            };
            let mut block = vec![0; self.block_len()];
            self.read_block(child, &mut block)?;
            let below = Some(header.depth.saturating_sub(1));
            header = self
                .check_extent_node(&block, false, below)
                .map_err(|error| error.in_block(child))?;
            if self.superblock.metadata_csum() {
                verify_extent_block(&block, inode.checksum_seed)
                    .map_err(|error| error.in_block(child))?;
            }
            node = block;
        }
        Err(Error::corrupted("extent tree too deep"))
    }

    /// Linux's `__ext4_ext_check`: the header, then every entry: extents of at least one
    /// block, inside the filesystem, sorted and not overlapping; index entries sorted and
    /// pointing inside the filesystem. `depth` is what the level above expects. (The
    /// checksum comes after this, as in Linux: a node that is malformed is corrupted,
    /// whatever its checksum.)
    pub(crate) fn check_extent_node(
        &self,
        node: &[u8],
        is_root: bool,
        depth: Option<u16>,
    ) -> Result<Header, Error> {
        let header = Header::parse(node, is_root, self.superblock.block_size)?;
        if depth.is_some_and(|depth| depth != header.depth) {
            return Err(Error::corrupted("extent tree depth does not fall by one"));
        }
        if header.entries == 0 && header.depth > 0 {
            return Err(Error::corrupted("empty extent index"));
        }
        // Leaves: the last logical block the extents so far cover. Index nodes: the first
        // logical block of the entry before.
        let mut previous: Option<u32> = None;
        for index in 0..header.entries {
            let at = entry_offset(index)?;
            let first = u32_at(node, at)?;
            if previous.is_some_and(|previous| previous >= first) {
                return Err(Error::corrupted("extents out of order"));
            }
            if header.depth == 0 {
                let extent = Extent::parse(node, at)?;
                self.check_data_blocks(extent.start, u64::from(extent.length))?;
                let last = u64::from(first)
                    .saturating_add(u64::from(extent.length))
                    .saturating_sub(1);
                let last = u32::try_from(last)
                    .map_err(|_| Error::corrupted("extent past the largest file"))?;
                previous = Some(last);
            } else {
                self.check_data_blocks(index_child(node, at)?, 1)?;
                previous = Some(first);
            }
        }
        Ok(header)
    }

    /// ext2's block maps: twelve direct blocks, then one, two and three levels of blocks
    /// of block numbers. A hole in a map block covers everything below it.
    fn map_blocks(&self, inode: &Inode, logical: u32) -> Result<Run, Error> {
        let per_block = u64::from(self.superblock.block_size / 4);
        let mut rest = u64::from(logical);
        if rest < 12 {
            let index = usize::try_from(rest).unwrap_or(usize::MAX);
            let block = u32_at(&inode.block, index.saturating_mul(4))?;
            return self.block_run(u64::from(block));
        }
        rest = rest.saturating_sub(12);
        let mut level_span = per_block;
        for level in 1..=3usize {
            if rest < level_span {
                let slot = 11usize.saturating_add(level);
                let mut block = u64::from(u32_at(&inode.block, slot.saturating_mul(4))?);
                // `span` is how many file blocks the current pointer covers, `rest` the
                // position in them.
                let mut span = level_span;
                for _ in 0..level {
                    if block == 0 {
                        let hole = span.saturating_sub(rest);
                        return Ok(Run::Zeros {
                            length: u32::try_from(hole).unwrap_or(u32::MAX),
                        });
                    }
                    self.check_data_blocks(block, 1)?;
                    span = span.checked_div(per_block).unwrap_or(1);
                    let index = rest.checked_div(span).unwrap_or(0);
                    rest = rest.checked_rem(span).unwrap_or(0);
                    let mut word = [0; 4];
                    let offset = block
                        .saturating_mul(self.superblock.block_bytes())
                        .saturating_add(index.saturating_mul(4));
                    self.read_bytes(offset, &mut word)?;
                    block = u64::from(u32::from_le_bytes(word));
                }
                return self.block_run(block);
            }
            rest = rest.saturating_sub(level_span);
            level_span = level_span.saturating_mul(per_block);
        }
        // Beyond what block maps can address.
        Ok(Run::Zeros {
            length: u32::MAX.saturating_sub(logical).max(1),
        })
    }

    fn block_run(&self, block: u64) -> Result<Run, Error> {
        if block == 0 {
            return Ok(Run::Zeros { length: 1 });
        }
        self.check_data_blocks(block, 1)?;
        Ok(Run::Data {
            start: block,
            length: 1,
        })
    }

    /// Blocks `start..start + count` must be inside the filesystem, past the superblock.
    pub(crate) fn check_data_blocks(&self, start: u64, count: u64) -> Result<(), Error> {
        let first = u64::from(self.superblock.first_data_block).saturating_add(1);
        let inside = start >= first
            && start
                .checked_add(count)
                .is_some_and(|end| end <= self.superblock.blocks_count);
        if inside {
            Ok(())
        } else {
            Err(Error::corrupted("block number outside the filesystem").in_block(start))
        }
    }
}

/// An extent node's header, checked.
pub(crate) struct Header {
    pub(crate) entries: u16,
    pub(crate) depth: u16,
}

impl Header {
    /// The magic, entries within the room the node has, the room what a node of this size
    /// can hold, and a depth within the limit.
    pub(crate) fn parse(node: &[u8], is_root: bool, block_size: u32) -> Result<Self, Error> {
        if u16_at(node, 0)? != EXTENT_MAGIC {
            return Err(Error::corrupted("no extent header"));
        }
        let entries = u16_at(node, 2)?;
        let room = u16_at(node, 4)?;
        let depth = u16_at(node, 6)?;
        let size = if is_root {
            crate::inode::BLOCK_SIZE
        } else {
            usize::try_from(block_size).unwrap_or(usize::MAX)
        };
        // A block also keeps room for its checksum (4 bytes, less than an entry).
        let fits = size.saturating_sub(HEADER_SIZE) / ENTRY_SIZE;
        if room == 0 || usize::from(room) > fits || entries > room {
            return Err(Error::corrupted("wrong extent header counts"));
        }
        if depth > MAX_DEPTH {
            return Err(Error::corrupted("extent tree too deep"));
        }
        Ok(Self { entries, depth })
    }
}

pub(crate) fn entry_offset(index: u16) -> Result<usize, Error> {
    usize::from(index)
        .checked_mul(ENTRY_SIZE)
        .and_then(|offset| offset.checked_add(HEADER_SIZE))
        .ok_or(Error::corrupted("extent entry out of range"))
}

/// A leaf entry: the file's blocks from `first` on are at `start`; an unwritten extent
/// reads as zeros.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Extent {
    pub(crate) first: u32,
    pub(crate) length: u16,
    pub(crate) start: u64,
    pub(crate) unwritten: bool,
}

impl Extent {
    pub(crate) fn parse(node: &[u8], at: usize) -> Result<Self, Error> {
        let stored = u16_at(node, at.saturating_add(4))?;
        let unwritten = stored > MAX_INITIALIZED_LENGTH;
        let length = if unwritten {
            stored.saturating_sub(MAX_INITIALIZED_LENGTH)
        } else {
            stored
        };
        if length == 0 {
            return Err(Error::corrupted("empty extent"));
        }
        Ok(Self {
            first: u32_at(node, at)?,
            length,
            start: join(
                u32_at(node, at.saturating_add(8))?,
                u32::from(u16_at(node, at.saturating_add(6))?),
            ),
            unwritten,
        })
    }
}

/// The block an index entry points to.
pub(crate) fn index_child(node: &[u8], at: usize) -> Result<u64, Error> {
    Ok(join(
        u32_at(node, at.saturating_add(4))?,
        u32::from(u16_at(node, at.saturating_add(8))?),
    ))
}

/// The run at `logical` in a checked leaf: inside an extent, or the hole before the next
/// one or after the last (up to `end`, where the next leaf starts, if there is one).
fn search_leaf(node: &[u8], header: &Header, logical: u32, end: Option<u32>) -> Result<Run, Error> {
    for index in 0..header.entries {
        let extent = Extent::parse(node, entry_offset(index)?)?;
        if logical < extent.first {
            return Ok(Run::Zeros {
                length: extent.first.saturating_sub(logical),
            });
        }
        let offset = logical.saturating_sub(extent.first);
        if offset < u32::from(extent.length) {
            let length = u32::from(extent.length).saturating_sub(offset);
            let start = extent.start.saturating_add(u64::from(offset));
            return Ok(if extent.unwritten {
                Run::Unwritten { start, length }
            } else {
                Run::Data { start, length }
            });
        }
    }
    // Past the last extent: a hole up to the next leaf, or to the end of what a file can
    // have.
    let end = end.unwrap_or(u32::MAX);
    Ok(Run::Zeros {
        length: end.saturating_sub(logical).max(1),
    })
}

/// In a checked index node: the child that covers `logical` (the last entry starting at
/// or before it) and where the next entry starts; or, as the error, the length of the hole
/// before the first entry.
fn search_index(
    node: &[u8],
    header: &Header,
    logical: u32,
) -> Result<Result<(u64, Option<u32>), u32>, Error> {
    let mut found = None;
    let mut next = None;
    for index in 0..header.entries {
        let at = entry_offset(index)?;
        let first = u32_at(node, at)?;
        if first > logical {
            next = Some(first);
            break;
        }
        found = Some(index_child(node, at)?);
    }
    match found {
        Some(child) => Ok(Ok((child, next))),
        None => {
            let first = u32_at(node, HEADER_SIZE)?;
            Ok(Err(first.saturating_sub(logical)))
        }
    }
}

/// An extent block ends with crc32c from the inode's seed over the header and all the room
/// for entries (Linux's `ext4_extent_block_csum`).
pub(crate) fn verify_extent_block(block: &[u8], seed: u32) -> Result<(), Error> {
    let room = usize::from(u16_at(block, 4)?);
    let tail = room
        .checked_mul(ENTRY_SIZE)
        .and_then(|bytes| bytes.checked_add(HEADER_SIZE))
        .ok_or(Error::corrupted("extent tail out of range"))?;
    let stored = u32_at(block, tail)?;
    let covered = block
        .get(..tail)
        .ok_or(Error::corrupted("extent tail out of range"))?;
    if crc32c(seed, covered) != stored {
        return Err(Error::bad_checksum("extent block"));
    }
    Ok(())
}
