// SPDX-License-Identifier: GPL-2.0-only

//! Changing a file's extent tree (see `map.rs` for its layout).
//!
//! Every change edits one leaf: the walk from the root finds it, the change rewrites its
//! list of extents, and [`store_node`](Filesystem::store_node) writes the list back. A list
//! that no longer fits splits the node in two, which adds an entry to the node above, which
//! may split in turn; when the root in the inode overflows, its entries move to a new block
//! and the tree grows one level. A node that ends up empty is freed and its entry leaves the
//! node above. An index entry always starts where its child's first entry starts, as
//! `e2fsck` checks; a change at the front of a node fixes the keys above it.

use alloc::vec;
use alloc::vec::Vec;

use crate::allocation::Reserve;
use crate::bytes::{halves, put, put_u16, put_u32, u16_at, u32_at};
use crate::checksum::crc32c;
use crate::filesystem::Filesystem;
use crate::inode::{BLOCK_SIZE, Inode};
use crate::map::{
    ENTRY_SIZE, EXTENT_MAGIC, Extent, HEADER_SIZE, Header, MAX_DEPTH, MAX_INITIALIZED_LENGTH,
    entry_offset, index_child, verify_extent_block,
};
use crate::{Device, Error};

/// The longest extent of each kind: an unwritten one stores its length plus 32768 in 16
/// bits.
pub(crate) const MAX_WRITTEN: u32 = MAX_INITIALIZED_LENGTH as u32;
pub(crate) const MAX_UNWRITTEN: u32 = MAX_WRITTEN - 1;

/// One 12-byte entry of a node, leaf or index; its first four bytes are the first logical
/// block it covers.
type Entry = [u8; ENTRY_SIZE];

/// One node on the walk from the root down to a leaf.
struct Level {
    node: Vec<u8>,
    /// Where the node is: `None` for the root, in the inode.
    block: Option<u64>,
    /// In an index node, the entry the walk went down.
    index: usize,
}

impl<D: Device> Filesystem<D> {
    /// Makes `inode`'s extent tree empty: a root leaf with no extents.
    pub(crate) fn init_extent_root(inode: &mut Inode) -> Result<(), Error> {
        let mut root = [0; BLOCK_SIZE];
        write_header(&mut root, 0, root_room(), 0)?;
        inode.block = root;
        Ok(())
    }

    /// Adds `extent` to `inode`'s tree, where the tree has a hole; joins it with the extent
    /// before or after it when they continue each other on the disk.
    pub(crate) fn insert_extent(&mut self, inode: &mut Inode, extent: Extent) -> Result<(), Error> {
        let mut path = self.extent_path(inode, extent.first)?;
        let mut extents = leaf_extents(path_leaf(&path)?)?;
        let at = extents
            .iter()
            .position(|other| other.first > extent.first)
            .unwrap_or(extents.len());
        let end = u64::from(extent.first).saturating_add(u64::from(extent.length));
        let overlaps_before = at
            .checked_sub(1)
            .and_then(|before| extents.get(before))
            .is_some_and(|before| extent_end(before) > u64::from(extent.first));
        let overlaps_after = extents
            .get(at)
            .is_some_and(|after| u64::from(after.first) < end);
        if overlaps_before || overlaps_after {
            return Err(Error::corrupted("new extent overlaps an extent").in_inode(inode.number));
        }
        let before = at.checked_sub(1);
        let joins_before = before
            .and_then(|index| extents.get(index))
            .is_some_and(|before| continues(before, &extent));
        let joins_after = extents
            .get(at)
            .is_some_and(|after| continues(&extent, after));
        match (joins_before, before) {
            (true, Some(index)) => {
                let merged = extents
                    .get_mut(index)
                    .ok_or(Error::corrupted("extent out of range"))?;
                merged.length = merged.length.saturating_add(extent.length);
                // The one after may now continue the joined extent too.
                let after = extents.get(at).copied();
                if let Some(after) = after
                    && let Some(merged) = extents.get(index).copied()
                    && continues(&merged, &after)
                {
                    let merged = extents
                        .get_mut(index)
                        .ok_or(Error::corrupted("extent out of range"))?;
                    merged.length = merged.length.saturating_add(after.length);
                    extents.remove(at);
                }
            }
            _ if joins_after => {
                let after = extents
                    .get_mut(at)
                    .ok_or(Error::corrupted("extent out of range"))?;
                after.first = extent.first;
                after.start = extent.start;
                after.length = after.length.saturating_add(extent.length);
            }
            _ => extents.insert(at, extent),
        }
        let level = path.len().saturating_sub(1);
        let entries = encode_extents(&extents)?;
        self.store_node(inode, &mut path, level, entries)
    }

    /// Marks blocks `first..first + count` written; they must lie in one unwritten extent,
    /// which splits into up to three (unwritten before, written, unwritten after). The
    /// written part joins a written extent right before or after it.
    pub(crate) fn mark_written(
        &mut self,
        inode: &mut Inode,
        first: u32,
        count: u32,
    ) -> Result<(), Error> {
        let mut path = self.extent_path(inode, first)?;
        let mut extents = leaf_extents(path_leaf(&path)?)?;
        let index = extents
            .iter()
            .position(|extent| extent.first <= first && u64::from(first) < extent_end(extent))
            .ok_or(Error::corrupted("marking a hole written").in_inode(inode.number))?;
        let old = *extents
            .get(index)
            .ok_or(Error::corrupted("extent out of range"))?;
        let end = u64::from(first).saturating_add(u64::from(count));
        if !old.unwritten || end > extent_end(&old) || count == 0 {
            return Err(
                Error::corrupted("marking blocks that are not unwritten").in_inode(inode.number)
            );
        }
        let skip = first.saturating_sub(old.first);
        let mut pieces = Vec::with_capacity(3);
        if skip > 0 {
            pieces.push(Extent {
                length: u16::try_from(skip).map_err(|_| Error::corrupted("extent too long"))?,
                ..old
            });
        }
        pieces.push(Extent {
            first,
            length: u16::try_from(count).map_err(|_| Error::corrupted("extent too long"))?,
            start: old.start.saturating_add(u64::from(skip)),
            unwritten: false,
        });
        let rest = extent_end(&old).saturating_sub(end);
        if rest > 0 {
            pieces.push(Extent {
                first: u32::try_from(end).map_err(|_| Error::corrupted("extent too long"))?,
                length: u16::try_from(rest).map_err(|_| Error::corrupted("extent too long"))?,
                start: old
                    .start
                    .saturating_add(u64::from(skip))
                    .saturating_add(u64::from(count)),
                unwritten: true,
            });
        }
        let written_at = index.saturating_add(usize::from(skip > 0));
        extents.splice(index..=index, pieces);
        // Join the written part with written neighbours that continue it.
        if rest == 0 {
            join_at(&mut extents, written_at);
        }
        if skip == 0
            && let Some(before) = written_at.checked_sub(1)
        {
            join_at(&mut extents, before);
        }
        let level = path.len().saturating_sub(1);
        let entries = encode_extents(&extents)?;
        self.store_node(inode, &mut path, level, entries)
    }

    /// Frees every block of `inode` from logical block `from` on, leaf by leaf from the
    /// last one backwards.
    pub(crate) fn truncate_extents(&mut self, inode: &mut Inode, from: u32) -> Result<(), Error> {
        // Each round removes at least one extent or node, or ends.
        loop {
            let mut path = self.extent_path(inode, u32::MAX)?;
            let mut extents = leaf_extents(path_leaf(&path)?)?;
            let mut changed = false;
            let mut done = false;
            while let Some(last) = extents.last().copied() {
                let end = extent_end(&last);
                if end <= u64::from(from) {
                    done = true;
                    break;
                }
                if last.first >= from {
                    self.free_file_blocks(inode, last.start, u64::from(last.length))?;
                    extents.pop();
                    changed = true;
                    continue;
                }
                let keep = from.saturating_sub(last.first);
                let cut = u64::from(last.length).saturating_sub(u64::from(keep));
                self.free_file_blocks(inode, last.start.saturating_add(u64::from(keep)), cut)?;
                if let Some(trimmed) = extents.last_mut() {
                    trimmed.length =
                        u16::try_from(keep).map_err(|_| Error::corrupted("extent too long"))?;
                }
                changed = true;
                done = true;
                break;
            }
            let is_root = path.len() == 1;
            if extents.is_empty() && is_root {
                done = true;
            }
            if changed || (extents.is_empty() && !is_root) {
                let level = path.len().saturating_sub(1);
                let entries = encode_extents(&extents)?;
                self.store_node(inode, &mut path, level, entries)?;
            }
            if done {
                return Ok(());
            }
        }
    }

    /// Frees `count` blocks of `inode`'s from `start` and takes them off its block count.
    pub(crate) fn free_file_blocks(
        &mut self,
        inode: &mut Inode,
        start: u64,
        count: u64,
    ) -> Result<(), Error> {
        self.free_blocks(start, count)?;
        let sectors = count.saturating_mul(self.superblock.block_bytes() / 512);
        inode.sectors = inode
            .sectors
            .checked_sub(sectors)
            .ok_or(Error::corrupted("block count below zero").in_inode(inode.number))?;
        Ok(())
    }

    /// Hands out blocks for `inode` and counts them in its block count.
    pub(crate) fn allocate_file_blocks(
        &mut self,
        inode: &mut Inode,
        goal: u64,
        wanted: u32,
        reserve: Reserve,
    ) -> Result<(u64, u32), Error> {
        let (start, count) = self.allocate_blocks(goal, wanted, reserve)?;
        let sectors = u64::from(count).saturating_mul(self.superblock.block_bytes() / 512);
        inode.sectors = inode.sectors.saturating_add(sectors);
        Ok((start, count))
    }

    /// The walk from the root to the leaf that holds `logical`, or would: in each index
    /// node the last entry starting at or before it (or the first entry).
    fn extent_path(&self, inode: &Inode, logical: u32) -> Result<Vec<Level>, Error> {
        let mut path = Vec::new();
        let mut node = inode.block.to_vec();
        let mut header = self
            .check_extent_node(&node, true, None)
            .map_err(|error| error.in_inode(inode.number))?;
        let mut block = None;
        for _ in 0..=MAX_DEPTH {
            if header.depth == 0 {
                path.push(Level {
                    node,
                    block,
                    index: 0,
                });
                return Ok(path);
            }
            let mut index: u16 = 0;
            for candidate in 1..header.entries {
                if u32_at(&node, entry_offset(candidate)?)? <= logical {
                    index = candidate;
                } else {
                    break;
                }
            }
            let child = index_child(&node, entry_offset(index)?)?;
            path.push(Level {
                node,
                block,
                index: usize::from(index),
            });
            let mut bytes = vec![0; self.block_len()];
            self.read_block(child, &mut bytes)?;
            header = self
                .check_extent_node(&bytes, false, Some(header.depth.saturating_sub(1)))
                .map_err(|error| error.in_block(child).in_inode(inode.number))?;
            if self.superblock.metadata_csum() {
                verify_extent_block(&bytes, inode.checksum_seed)
                    .map_err(|error| error.in_block(child).in_inode(inode.number))?;
            }
            node = bytes;
            block = Some(child);
        }
        Err(Error::corrupted("extent tree too deep").in_inode(inode.number))
    }

    /// Writes `entries` as the node at `level` of `path` (0 is the root), and fixes the
    /// levels above: an empty node is freed, a full one split, a full root grown, a changed
    /// first key copied up. `path` is used up: a caller walks again for the next change.
    fn store_node(
        &mut self,
        inode: &mut Inode,
        path: &mut Vec<Level>,
        level: usize,
        mut entries: Vec<Entry>,
    ) -> Result<(), Error> {
        let depth_below_root = path.len().saturating_sub(1);
        let tree_depth = u16::try_from(depth_below_root)
            .map_err(|_| Error::corrupted("extent tree too deep"))?;
        let depth = tree_depth.saturating_sub(u16::try_from(level).unwrap_or(u16::MAX));
        let block = path
            .get(level)
            .ok_or(Error::corrupted("extent path out of range"))?
            .block;

        if entries.is_empty() {
            let Some(block) = block else {
                // The tree is empty: the root becomes an empty leaf again.
                return Self::init_extent_root(inode);
            };
            self.free_file_blocks(inode, block, 1)?;
            let parent_level = level
                .checked_sub(1)
                .ok_or(Error::corrupted("extent path out of range"))?;
            let parent = path
                .get(parent_level)
                .ok_or(Error::corrupted("extent path out of range"))?;
            let mut above = node_entries(&parent.node)?;
            if parent.index < above.len() {
                above.remove(parent.index);
            }
            return self.store_node(inode, path, parent_level, above);
        }

        let room = match block {
            None => root_room(),
            Some(_) => self.block_room(),
        };
        if entries.len() <= usize::from(room) {
            self.write_node(inode, block, depth, room, &entries)?;
            return self.fix_key_above(inode, path, level, &entries);
        }

        let goal = block.unwrap_or_else(|| self.inode_goal(inode));
        let Some(block) = block else {
            // The root is full: its entries move to a new block below it.
            if tree_depth >= MAX_DEPTH {
                return Err(Error::FileTooLarge);
            }
            let (child, _) = self.allocate_file_blocks(inode, goal, 1, Reserve::Metadata)?;
            let child_room = self.block_room();
            if entries.len() > usize::from(child_room) {
                return Err(Error::corrupted("extent root larger than a block"));
            }
            self.write_node(inode, Some(child), depth, child_room, &entries)?;
            let first = entry_first(&entries)?;
            let root = vec![index_entry(first, child)?];
            return self.write_node(inode, None, depth.saturating_add(1), root_room(), &root);
        };

        // A full node below the root splits in two halves.
        let (right_block, _) = self.allocate_file_blocks(inode, goal, 1, Reserve::Metadata)?;
        let right = entries.split_off(entries.len() / 2);
        self.write_node(inode, Some(block), depth, room, &entries)?;
        self.write_node(inode, Some(right_block), depth, room, &right)?;
        let parent_level = level
            .checked_sub(1)
            .ok_or(Error::corrupted("extent path out of range"))?;
        let parent = path
            .get(parent_level)
            .ok_or(Error::corrupted("extent path out of range"))?;
        let mut above = node_entries(&parent.node)?;
        let index = parent.index;
        let left_key = index_entry(entry_first(&entries)?, block)?;
        let slot = above
            .get_mut(index)
            .ok_or(Error::corrupted("extent path out of range"))?;
        *slot = left_key;
        above.insert(
            index.saturating_add(1),
            index_entry(entry_first(&right)?, right_block)?,
        );
        self.store_node(inode, path, parent_level, above)
    }

    /// After node `level` was written with `entries`: if its first key changed, the entry
    /// pointing to it changes too, and so on up.
    fn fix_key_above(
        &mut self,
        inode: &mut Inode,
        path: &mut Vec<Level>,
        level: usize,
        entries: &[Entry],
    ) -> Result<(), Error> {
        let Some(parent_level) = level.checked_sub(1) else {
            return Ok(());
        };
        let parent = path
            .get(parent_level)
            .ok_or(Error::corrupted("extent path out of range"))?;
        let first = entry_first(entries)?;
        let at = entry_offset(
            u16::try_from(parent.index)
                .map_err(|_| Error::corrupted("extent path out of range"))?,
        )?;
        if u32_at(&parent.node, at)? == first {
            return Ok(());
        }
        let mut above = node_entries(&parent.node)?;
        let slot = above
            .get_mut(parent.index)
            .ok_or(Error::corrupted("extent path out of range"))?;
        put_u32(slot, 0, first)?;
        self.store_node(inode, path, parent_level, above)
    }

    /// Writes a node: into the inode's root (`block` is `None`; the caller writes the
    /// inode) or into a block, with its checksum.
    fn write_node(
        &mut self,
        inode: &mut Inode,
        block: Option<u64>,
        depth: u16,
        room: u16,
        entries: &[Entry],
    ) -> Result<(), Error> {
        let count =
            u16::try_from(entries.len()).map_err(|_| Error::corrupted("too many extents"))?;
        let size = match block {
            None => BLOCK_SIZE,
            Some(_) => self.block_len(),
        };
        let mut node = vec![0; size];
        write_header(&mut node, count, room, depth)?;
        for (index, entry) in (0..count).zip(entries) {
            put(&mut node, entry_offset(index)?, entry)?;
        }
        match block {
            None => {
                let root = node
                    .get(..BLOCK_SIZE)
                    .ok_or(Error::corrupted("extent root out of range"))?;
                inode.block.copy_from_slice(root);
                Ok(())
            }
            Some(block) => {
                if self.superblock.metadata_csum() {
                    let tail = entry_offset(room)?;
                    let covered = node
                        .get(..tail)
                        .ok_or(Error::corrupted("extent tail out of range"))?;
                    let crc = crc32c(inode.checksum_seed, covered);
                    put_u32(&mut node, tail, crc)?;
                }
                self.write_block(block, &node)
            }
        }
    }

    /// How many entries an extent block holds (its checksum takes less than one).
    fn block_room(&self) -> u16 {
        let room = self.block_len().saturating_sub(HEADER_SIZE) / ENTRY_SIZE;
        u16::try_from(room).unwrap_or(u16::MAX)
    }

    /// Where new blocks for `inode` start looking: its group's first block.
    pub(crate) fn inode_goal(&self, inode: &Inode) -> u64 {
        let group = inode
            .number
            .saturating_sub(1)
            .checked_div(self.superblock.inodes_per_group)
            .unwrap_or(0);
        self.group_first_block(group)
    }
}

fn root_room() -> u16 {
    ((BLOCK_SIZE - HEADER_SIZE) / ENTRY_SIZE) as u16
}

fn write_header(node: &mut [u8], entries: u16, room: u16, depth: u16) -> Result<(), Error> {
    put_u16(node, 0, EXTENT_MAGIC)?;
    put_u16(node, 2, entries)?;
    put_u16(node, 4, room)?;
    put_u16(node, 6, depth)?;
    // `eh_generation`, unused.
    put_u32(node, 8, 0)
}

fn path_leaf(path: &[Level]) -> Result<&[u8], Error> {
    path.last()
        .map(|level| level.node.as_slice())
        .ok_or(Error::corrupted("empty extent path"))
}

/// The entries of a checked node.
fn node_entries(node: &[u8]) -> Result<Vec<Entry>, Error> {
    let count = u16_at(node, 2)?;
    let mut entries = Vec::with_capacity(usize::from(count));
    for index in 0..count {
        let at = entry_offset(index)?;
        let mut entry = [0; ENTRY_SIZE];
        entry.copy_from_slice(
            node.get(at..at.saturating_add(ENTRY_SIZE))
                .ok_or(Error::corrupted("extent entry out of range"))?,
        );
        entries.push(entry);
    }
    Ok(entries)
}

/// The extents of a checked leaf.
fn leaf_extents(node: &[u8]) -> Result<Vec<Extent>, Error> {
    let header = Header::parse(
        node,
        node.len() == BLOCK_SIZE,
        u32::try_from(node.len()).unwrap_or(0),
    )?;
    (0..header.entries)
        .map(|index| Extent::parse(node, entry_offset(index)?))
        .collect()
}

fn encode_extents(extents: &[Extent]) -> Result<Vec<Entry>, Error> {
    extents.iter().map(encode_extent).collect()
}

/// A leaf entry: first logical block, length (plus 32768 if unwritten), start high 16
/// bits, start low 32 bits.
fn encode_extent(extent: &Extent) -> Result<Entry, Error> {
    let limit = if extent.unwritten {
        MAX_UNWRITTEN
    } else {
        MAX_WRITTEN
    };
    if extent.length == 0 || u32::from(extent.length) > limit {
        return Err(Error::corrupted("extent length out of range"));
    }
    let stored = if extent.unwritten {
        extent.length.saturating_add(MAX_INITIALIZED_LENGTH)
    } else {
        extent.length
    };
    let (low, high) = halves(extent.start);
    let high = u16::try_from(high).map_err(|_| Error::corrupted("block number too large"))?;
    let mut entry = [0; ENTRY_SIZE];
    put_u32(&mut entry, 0, extent.first)?;
    put_u16(&mut entry, 4, stored)?;
    put_u16(&mut entry, 6, high)?;
    put_u32(&mut entry, 8, low)?;
    Ok(entry)
}

/// An index entry: first logical block, child low 32 bits, child high 16 bits, unused.
fn index_entry(first: u32, child: u64) -> Result<Entry, Error> {
    let (low, high) = halves(child);
    let high = u16::try_from(high).map_err(|_| Error::corrupted("block number too large"))?;
    let mut entry = [0; ENTRY_SIZE];
    put_u32(&mut entry, 0, first)?;
    put_u32(&mut entry, 4, low)?;
    put_u16(&mut entry, 8, high)?;
    Ok(entry)
}

fn entry_first(entries: &[Entry]) -> Result<u32, Error> {
    let first = entries
        .first()
        .ok_or(Error::corrupted("empty extent node"))?;
    u32_at(first, 0)
}

/// The logical block after the extent.
fn extent_end(extent: &Extent) -> u64 {
    u64::from(extent.first).saturating_add(u64::from(extent.length))
}

/// Whether `next` continues `extent` in the file and on the disk, and both fit in one.
fn continues(extent: &Extent, next: &Extent) -> bool {
    let limit = if extent.unwritten {
        MAX_UNWRITTEN
    } else {
        MAX_WRITTEN
    };
    extent.unwritten == next.unwritten
        && extent_end(extent) == u64::from(next.first)
        && extent.start.saturating_add(u64::from(extent.length)) == next.start
        && u32::from(extent.length).saturating_add(u32::from(next.length)) <= limit
}

/// Joins the extent at `index` with the one after it, if that one continues it.
fn join_at(extents: &mut Vec<Extent>, index: usize) {
    let next = index.saturating_add(1);
    let (Some(first), Some(second)) = (extents.get(index).copied(), extents.get(next).copied())
    else {
        return;
    };
    if continues(&first, &second)
        && let Some(joined) = extents.get_mut(index)
    {
        joined.length = joined.length.saturating_add(second.length);
        extents.remove(next);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn extent(first: u32, length: u16, start: u64, unwritten: bool) -> Extent {
        Extent {
            first,
            length,
            start,
            unwritten,
        }
    }

    #[test]
    fn extents_round_trip() {
        for original in [
            extent(7, 1, 100, false),
            extent(0, 32768, 0x1234_5678_9abc, false),
            extent(u32::MAX - 5, 32767, 5, true),
        ] {
            let entry = encode_extent(&original).unwrap();
            let mut node = vec![0; HEADER_SIZE];
            node.extend_from_slice(&entry);
            assert_eq!(Extent::parse(&node, HEADER_SIZE).unwrap(), original);
        }
        assert!(encode_extent(&extent(0, 32768, 1, true)).is_err());
        assert!(encode_extent(&extent(0, 0, 1, false)).is_err());
    }

    #[test]
    fn neighbours_join_within_the_limits() {
        let mut list = vec![extent(0, 10, 100, false), extent(10, 5, 110, false)];
        join_at(&mut list, 0);
        assert_eq!(list, [extent(0, 15, 100, false)]);
        // Not on the disk after it, or not the same kind: they stay apart.
        let mut list = vec![extent(0, 10, 100, false), extent(10, 5, 111, false)];
        join_at(&mut list, 0);
        assert_eq!(list.len(), 2);
        let mut list = vec![extent(0, 10, 100, false), extent(10, 5, 110, true)];
        join_at(&mut list, 0);
        assert_eq!(list.len(), 2);
        let mut list = vec![extent(0, 32767, 100, true), extent(32767, 1, 32867, true)];
        join_at(&mut list, 0);
        assert_eq!(list.len(), 2);
    }
}
