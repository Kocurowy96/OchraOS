// SPDX-License-Identifier: GPL-2.0-only

//! Handing out and taking back blocks and inodes, through each group's bitmaps (one bit
//! per block, one per inode; 1 is "in use").
//!
//! Every change goes bitmap first, then the group descriptor (whose checksum covers the
//! bitmap's), then the free counts in memory; the superblock's counts are written when
//! the filesystem syncs, as Linux writes them.
//!
//! The bitmaps come from the disk and are not trusted: one whose checksum or free count
//! does not match its descriptor is corruption, freeing a block or inode that is already
//! free is corruption, and a block the bitmap calls free but that holds the filesystem's
//! own structures (a superblock, descriptors, bitmaps, an inode table) is never handed out.

use alloc::vec;
use alloc::vec::Vec;

use crate::filesystem::Filesystem;
use crate::group::{descriptor_blocks, flags, has_descriptor_checksum};
use crate::{Device, Error};

/// Which free blocks an allocation may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reserve {
    /// A file's data, for a user: not the blocks kept for root (`s_r_blocks_count`) nor
    /// those kept for metadata.
    User,
    /// A file's data, for a privileged caller: not the blocks kept for metadata.
    Privileged,
    /// Metadata (extent tree nodes, indirect blocks): any free block, so a change that got
    /// its data blocks can always finish.
    Metadata,
}

impl<D: Device> Filesystem<D> {
    /// The first block of group `group`.
    pub(crate) fn group_first_block(&self, group: u32) -> u64 {
        u64::from(group)
            .saturating_mul(u64::from(self.superblock.blocks_per_group))
            .saturating_add(u64::from(self.superblock.first_data_block))
    }

    /// How many blocks group `group` has (the last one may have fewer).
    fn blocks_in_group(&self, group: u32) -> u64 {
        let first = self.group_first_block(group);
        self.superblock
            .blocks_count
            .saturating_sub(first)
            .min(u64::from(self.superblock.blocks_per_group))
    }

    /// The group block `block` is in, and its place there.
    pub(crate) fn group_of_block(&self, block: u64) -> Result<(u32, u64), Error> {
        let first = u64::from(self.superblock.first_data_block);
        if block < first || block >= self.superblock.blocks_count {
            return Err(Error::corrupted("block number outside the filesystem").in_block(block));
        }
        let per_group = u64::from(self.superblock.blocks_per_group);
        let relative = block.saturating_sub(first);
        let group = u32::try_from(relative.checked_div(per_group).unwrap_or(0))
            .map_err(|_| Error::corrupted("block number outside the filesystem"))?;
        Ok((group, relative.checked_rem(per_group).unwrap_or(0)))
    }

    /// Hands out up to `wanted` consecutive free blocks, as near after `goal` as there are
    /// (in its group, then the next groups); returns the first and how many (at least 1).
    pub(crate) fn allocate_blocks(
        &mut self,
        goal: u64,
        wanted: u32,
        reserve: Reserve,
    ) -> Result<(u64, u32), Error> {
        let kept = match reserve {
            Reserve::User => self
                .metadata_reserve()
                .saturating_add(self.superblock.reserved_blocks),
            Reserve::Privileged => self.metadata_reserve(),
            Reserve::Metadata => 0,
        };
        let available = self.superblock.free_blocks.saturating_sub(kept);
        if available == 0 {
            return Err(Error::NoSpace);
        }
        let wanted = u64::from(wanted.max(1)).min(available);
        let goal = goal.clamp(
            u64::from(self.superblock.first_data_block),
            self.superblock.blocks_count.saturating_sub(1),
        );
        let (goal_group, goal_index) = self.group_of_block(goal)?;
        let groups = self.superblock.groups;
        // The goal's group from the goal on, every other group, then the goal's group again
        // from its start.
        for step in 0..=groups {
            let group = goal_group
                .checked_add(step)
                .and_then(|group| group.checked_rem(groups.max(1)))
                .unwrap_or(0);
            let start = if step == 0 { goal_index } else { 0 };
            if self.group(group)?.free_blocks == 0 {
                continue;
            }
            if let Some(found) = self.allocate_in_group(group, start, wanted)? {
                return Ok(found);
            }
        }
        // The counts said there were free blocks, but no bitmap has one.
        Err(Error::corrupted(
            "free block counts with no free block in the bitmaps",
        ))
    }

    /// The first run of free blocks from `start` in group `group`, up to `wanted` long.
    fn allocate_in_group(
        &mut self,
        group: u32,
        start: u64,
        wanted: u64,
    ) -> Result<Option<(u64, u32)>, Error> {
        let mut bitmap = self.block_bitmap(group)?;
        let blocks = self.blocks_in_group(group);
        let Some(first) = (start..blocks).find(|index| !bit(&bitmap, *index).unwrap_or(true))
        else {
            return Ok(None);
        };
        let mut length: u64 = 0;
        while length < wanted
            && first.saturating_add(length) < blocks
            && !bit(&bitmap, first.saturating_add(length))?
        {
            length = length.saturating_add(1);
        }
        let block = self.group_first_block(group).saturating_add(first);
        if self.is_fixed_metadata(block, length)? {
            return Err(
                Error::corrupted("block bitmap marks the filesystem's own blocks free")
                    .in_block(block),
            );
        }
        for index in first..first.saturating_add(length) {
            set_bit(&mut bitmap, index, true)?;
        }
        let count = u32::try_from(length).map_err(|_| Error::corrupted("run too long"))?;
        let descriptor = self.group_mut(group)?;
        descriptor.free_blocks = descriptor
            .free_blocks
            .checked_sub(count)
            .ok_or(Error::corrupted("group free block count too small"))?;
        self.superblock.free_blocks = self.superblock.free_blocks.saturating_sub(length);
        self.store_block_bitmap(group, &bitmap)?;
        Ok(Some((block, count)))
    }

    /// Takes back blocks `start..start + count` (they may span groups).
    pub(crate) fn free_blocks(&mut self, start: u64, count: u64) -> Result<(), Error> {
        if count == 0 {
            return Ok(());
        }
        let end = start
            .checked_add(count)
            .filter(|end| *end <= self.superblock.blocks_count)
            .ok_or(Error::corrupted("freeing blocks past the end").in_block(start))?;
        if self.is_fixed_metadata(start, count)? {
            return Err(Error::corrupted("freeing the filesystem's own blocks").in_block(start));
        }
        let mut block = start;
        while block < end {
            let (group, first) = self.group_of_block(block)?;
            let in_group = self
                .blocks_in_group(group)
                .saturating_sub(first)
                .min(end.saturating_sub(block));
            let mut bitmap = self.block_bitmap(group)?;
            for index in first..first.saturating_add(in_group) {
                if !bit(&bitmap, index)? {
                    return Err(Error::corrupted("freeing a free block")
                        .in_block(self.group_first_block(group).saturating_add(index)));
                }
                set_bit(&mut bitmap, index, false)?;
            }
            let freed = u32::try_from(in_group).map_err(|_| Error::corrupted("run too long"))?;
            let per_group = self.superblock.blocks_per_group;
            let descriptor = self.group_mut(group)?;
            descriptor.free_blocks = descriptor
                .free_blocks
                .checked_add(freed)
                .filter(|free| *free <= per_group)
                .ok_or(Error::corrupted("group free block count too large"))?;
            self.superblock.free_blocks = self.superblock.free_blocks.saturating_add(in_group);
            self.store_block_bitmap(group, &bitmap)?;
            block = block.saturating_add(in_group.max(1));
        }
        Ok(())
    }

    /// Hands out a free inode for a new file in directory `parent`: for a directory, in the
    /// group with the most free blocks among those with at least the average number of
    /// free inodes (spreading directories, as Linux's Orlov allocator does); for anything
    /// else, in the parent's group or the next one with a free inode.
    pub(crate) fn allocate_inode(&mut self, parent: u32, directory: bool) -> Result<u32, Error> {
        if self.superblock.free_inodes == 0 {
            return Err(Error::NoSpace);
        }
        let per_group = self.superblock.inodes_per_group;
        let groups = self.superblock.groups.max(1);
        let parent_group = parent
            .saturating_sub(1)
            .checked_div(per_group)
            .unwrap_or(0)
            .min(groups.saturating_sub(1));
        let mut order: Vec<u32> = (0..groups)
            .map(|step| {
                parent_group
                    .saturating_add(step)
                    .checked_rem(groups)
                    .unwrap_or(0)
            })
            .collect();
        if directory {
            let average = self.superblock.free_inodes.checked_div(groups).unwrap_or(0);
            let best = order
                .iter()
                .copied()
                .filter(|group| {
                    self.group(*group)
                        .is_ok_and(|g| g.free_inodes > 0 && g.free_inodes >= average)
                })
                .max_by_key(|group| self.group(*group).map_or(0, |g| g.free_blocks));
            if let Some(best) = best {
                order.retain(|group| *group != best);
                order.insert(0, best);
            }
        }
        for group in order {
            if self.group(group)?.free_inodes == 0 {
                continue;
            }
            if let Some(number) = self.allocate_inode_in_group(group, directory)? {
                return Ok(number);
            }
        }
        Err(Error::corrupted(
            "free inode counts with no free inode in the bitmaps",
        ))
    }

    fn allocate_inode_in_group(
        &mut self,
        group: u32,
        directory: bool,
    ) -> Result<Option<u32>, Error> {
        let mut bitmap = self.inode_bitmap(group)?;
        let per_group = self.superblock.inodes_per_group;
        let base = group.saturating_mul(per_group);
        // Inodes below the first ordinary one are the filesystem's own.
        let first_free = (0..per_group).find(|index| {
            let number = base.saturating_add(*index).saturating_add(1);
            number >= self.superblock.first_inode
                && number != crate::filesystem::ROOT
                && !bit(&bitmap, u64::from(*index)).unwrap_or(true)
        });
        let Some(index) = first_free else {
            return Ok(None);
        };
        let number = base.saturating_add(index).saturating_add(1);
        // The bitmap says free: the inode itself must say so too, unless it is in the part
        // of the table that was never used (and maybe never written).
        let descriptor = self.group(group)?;
        let used_part = per_group.saturating_sub(descriptor.unused_inodes);
        let never_used = descriptor.has_flag(flags::INODE_UNINIT, &self.superblock)
            || (has_descriptor_checksum(&self.superblock) && index >= used_part);
        if !never_used && !self.inode_is_free(number)? {
            return Err(Error::corrupted("inode bitmap marks a used inode free").in_inode(number));
        }
        set_bit(&mut bitmap, u64::from(index), true)?;
        let block_uninit = self
            .group(group)?
            .has_flag(flags::BLOCK_UNINIT, &self.superblock);
        let descriptor = self.group_mut(group)?;
        descriptor.free_inodes = descriptor
            .free_inodes
            .checked_sub(1)
            .ok_or(Error::corrupted("group free inode count too small"))?;
        if directory {
            descriptor.used_directories = descriptor.used_directories.saturating_add(1);
        }
        if index >= used_part {
            descriptor.unused_inodes = per_group.saturating_sub(index).saturating_sub(1);
        }
        self.superblock.free_inodes = self.superblock.free_inodes.saturating_sub(1);
        self.store_inode_bitmap(group, &bitmap)?;
        // Linux also gives such a group its block bitmap now (`__ext4_new_inode`).
        if block_uninit {
            let blocks = self.block_bitmap(group)?;
            self.store_block_bitmap(group, &blocks)?;
        }
        Ok(Some(number))
    }

    /// Takes back inode `number` (a directory if `directory`).
    pub(crate) fn free_inode(&mut self, number: u32, directory: bool) -> Result<(), Error> {
        if number < self.superblock.first_inode || number > self.superblock.inodes_count {
            return Err(Error::corrupted("freeing a reserved inode").in_inode(number));
        }
        let index = number.saturating_sub(1);
        let per_group = self.superblock.inodes_per_group;
        let group = index.checked_div(per_group).unwrap_or(0);
        let within = u64::from(index.checked_rem(per_group).unwrap_or(0));
        let mut bitmap = self.inode_bitmap(group)?;
        if !bit(&bitmap, within)? {
            return Err(Error::corrupted("freeing a free inode").in_inode(number));
        }
        set_bit(&mut bitmap, within, false)?;
        let descriptor = self.group_mut(group)?;
        descriptor.free_inodes = descriptor
            .free_inodes
            .checked_add(1)
            .filter(|free| *free <= per_group)
            .ok_or(Error::corrupted("group free inode count too large"))?;
        if directory {
            descriptor.used_directories = descriptor
                .used_directories
                .checked_sub(1)
                .ok_or(Error::corrupted("group directory count too small"))?;
        }
        self.superblock.free_inodes = self.superblock.free_inodes.saturating_add(1);
        self.store_inode_bitmap(group, &bitmap)
    }

    /// The block bitmap of `group`, checked against its descriptor; for a group whose
    /// bitmap was never written, the one Linux's `ext4_init_block_bitmap` makes.
    fn block_bitmap(&mut self, group: u32) -> Result<Vec<u8>, Error> {
        let descriptor = self.group(group)?.clone();
        let blocks = self.blocks_in_group(group);
        let mut bitmap = vec![0; self.block_len()];
        if descriptor.has_flag(flags::BLOCK_UNINIT, &self.superblock) {
            // Every block of fixed metadata in the group is in use: its superblock backup
            // and descriptors, and the bitmaps and inode tables (its own, and with
            // `flex_bg` other groups') that lie in it. Linux's `ext4_init_block_bitmap`
            // marks only its own, but mke2fs never leaves a group uninitialised when it
            // holds others'; a count that disagrees is caught below.
            let first = self.group_first_block(group);
            let end = first.saturating_add(blocks);
            for (start, count) in self.fixed_runs() {
                let run_end = start.saturating_add(count);
                for block in start.max(first)..run_end.min(end) {
                    set_bit(&mut bitmap, block.saturating_sub(first), true)?;
                }
            }
        } else {
            self.read_block(descriptor.block_bitmap, &mut bitmap)?;
            let covered = self.bitmap_bytes(self.superblock.blocks_per_group)?;
            if !descriptor
                .block_bitmap_matches(covered_part(&bitmap, covered)?, &self.superblock)?
            {
                return Err(Error::bad_checksum("block bitmap").in_block(descriptor.block_bitmap));
            }
        }
        // Past the group's last block, every bit is set (`ext4_mark_bitmap_end`).
        let bits = (bitmap.len() as u64).saturating_mul(8);
        for index in blocks..bits {
            set_bit(&mut bitmap, index, true)?;
        }
        let free = count_free(&bitmap, blocks)?;
        if free != u64::from(descriptor.free_blocks) {
            return Err(
                Error::corrupted("block bitmap and free block count disagree")
                    .in_block(descriptor.block_bitmap),
            );
        }
        Ok(bitmap)
    }

    /// Writes `group`'s block bitmap and its descriptor (with the bitmap's checksum, and no
    /// longer uninitialised).
    fn store_block_bitmap(&mut self, group: u32, bitmap: &[u8]) -> Result<(), Error> {
        let covered = self.bitmap_bytes(self.superblock.blocks_per_group)?;
        let superblock = self.superblock.clone();
        let descriptor = self.group_mut(group)?;
        descriptor.set_block_bitmap_checksum(covered_part(bitmap, covered)?, &superblock)?;
        descriptor.flags &= !flags::BLOCK_UNINIT;
        let location = descriptor.block_bitmap;
        self.write_block(location, bitmap)?;
        self.write_group(group)
    }

    /// The inode bitmap of `group`, checked; all free for a group whose bitmap was never
    /// written.
    fn inode_bitmap(&mut self, group: u32) -> Result<Vec<u8>, Error> {
        let descriptor = self.group(group)?.clone();
        let per_group = u64::from(self.superblock.inodes_per_group);
        let mut bitmap = vec![0; self.block_len()];
        if !descriptor.has_flag(flags::INODE_UNINIT, &self.superblock) {
            self.read_block(descriptor.inode_bitmap, &mut bitmap)?;
            let covered = self.bitmap_bytes(self.superblock.inodes_per_group)?;
            if !descriptor
                .inode_bitmap_matches(covered_part(&bitmap, covered)?, &self.superblock)?
            {
                return Err(Error::bad_checksum("inode bitmap").in_block(descriptor.inode_bitmap));
            }
        }
        let bits = (bitmap.len() as u64).saturating_mul(8);
        for index in per_group..bits {
            set_bit(&mut bitmap, index, true)?;
        }
        if count_free(&bitmap, per_group)? != u64::from(descriptor.free_inodes) {
            return Err(
                Error::corrupted("inode bitmap and free inode count disagree")
                    .in_block(descriptor.inode_bitmap),
            );
        }
        Ok(bitmap)
    }

    fn store_inode_bitmap(&mut self, group: u32, bitmap: &[u8]) -> Result<(), Error> {
        let covered = self.bitmap_bytes(self.superblock.inodes_per_group)?;
        let superblock = self.superblock.clone();
        let descriptor = self.group_mut(group)?;
        descriptor.set_inode_bitmap_checksum(covered_part(bitmap, covered)?, &superblock)?;
        descriptor.flags &= !flags::INODE_UNINIT;
        let location = descriptor.inode_bitmap;
        self.write_block(location, bitmap)?;
        self.write_group(group)
    }

    /// The bytes of a bitmap that a checksum covers: one bit per block (or inode) of a
    /// full group.
    fn bitmap_bytes(&self, per_group: u32) -> Result<usize, Error> {
        usize::try_from(per_group / 8).map_err(|_| Error::corrupted("bitmap too large"))
    }

    fn group_mut(&mut self, number: u32) -> Result<&mut crate::group::Group, Error> {
        usize::try_from(number)
            .ok()
            .and_then(|index| self.groups.get_mut(index))
            .ok_or(Error::corrupted("group number out of range"))
    }

    /// Every block of fixed metadata, as sorted runs (worked out once).
    fn fixed_runs(&mut self) -> Vec<(u64, u64)> {
        if self.fixed_metadata.is_none() {
            self.fixed_metadata = Some(self.find_fixed_metadata());
        }
        self.fixed_metadata.clone().unwrap_or_default()
    }

    /// Whether blocks `start..start + count` overlap the filesystem's own structures.
    pub(crate) fn is_fixed_metadata(&mut self, start: u64, count: u64) -> Result<bool, Error> {
        if self.fixed_metadata.is_none() {
            self.fixed_metadata = Some(self.find_fixed_metadata());
        }
        let runs = self.fixed_metadata.as_deref().unwrap_or(&[]);
        let end = start.saturating_add(count);
        // The runs are sorted and do not overlap: the last one starting before `end` is
        // the only one that can reach into the range.
        let before = runs.partition_point(|(run_start, _)| *run_start < end);
        Ok(before
            .checked_sub(1)
            .and_then(|index| runs.get(index))
            .is_some_and(|(run_start, run_count)| run_start.saturating_add(*run_count) > start))
    }

    /// Every block of fixed metadata, as sorted runs: what comes before the first group,
    /// each group's superblock backup with the descriptors and the blocks reserved for
    /// them, and each group's bitmaps and inode table.
    fn find_fixed_metadata(&self) -> Vec<(u64, u64)> {
        let mut runs = Vec::new();
        let first_data = u64::from(self.superblock.first_data_block);
        if first_data > 0 {
            runs.push((0, first_data));
        }
        let base = 1u64
            .saturating_add(descriptor_blocks(&self.superblock))
            .saturating_add(u64::from(self.superblock.reserved_descriptor_blocks));
        let table = u64::from(self.superblock.inode_table_blocks());
        for (number, group) in (0..self.superblock.groups).zip(&self.groups) {
            if self.superblock.group_has_superblock(number) {
                runs.push((self.group_first_block(number), base));
            }
            runs.push((group.block_bitmap, 1));
            runs.push((group.inode_bitmap, 1));
            runs.push((group.inode_table, table));
        }
        runs.sort_unstable();
        // Merge runs that touch or overlap.
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(runs.len());
        for (start, count) in runs {
            match merged.last_mut() {
                Some((last_start, last_count))
                    if last_start.saturating_add(*last_count) >= start =>
                {
                    let end = start
                        .saturating_add(count)
                        .max(last_start.saturating_add(*last_count));
                    *last_count = end.saturating_sub(*last_start);
                }
                _ => merged.push((start, count)),
            }
        }
        merged
    }
}

/// The first `bytes` of a bitmap.
fn covered_part(bitmap: &[u8], bytes: usize) -> Result<&[u8], Error> {
    bitmap
        .get(..bytes)
        .ok_or(Error::corrupted("bitmap shorter than a group"))
}

/// How many of the first `bits` bits are 0: whole bytes at once, then the bits left.
fn count_free(bitmap: &[u8], bits: u64) -> Result<u64, Error> {
    let whole = usize::try_from(bits / 8).map_err(|_| Error::corrupted("bitmap too large"))?;
    let bytes = bitmap
        .get(..whole)
        .ok_or(Error::corrupted("bit outside the bitmap"))?;
    let mut free: u64 = bytes.iter().map(|byte| u64::from(byte.count_zeros())).sum();
    for index in bits.saturating_sub(bits % 8)..bits {
        if !bit(bitmap, index)? {
            free = free.saturating_add(1);
        }
    }
    Ok(free)
}

fn bit(bitmap: &[u8], index: u64) -> Result<bool, Error> {
    let byte = usize::try_from(index / 8)
        .ok()
        .and_then(|at| bitmap.get(at))
        .ok_or(Error::corrupted("bit outside the bitmap"))?;
    Ok(byte & (1 << (index % 8)) != 0)
}

fn set_bit(bitmap: &mut [u8], index: u64, value: bool) -> Result<(), Error> {
    let byte = usize::try_from(index / 8)
        .ok()
        .and_then(|at| bitmap.get_mut(at))
        .ok_or(Error::corrupted("bit outside the bitmap"))?;
    let mask = 1u8 << (index % 8);
    if value {
        *byte |= mask;
    } else {
        *byte &= !mask;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn bits_are_lowest_first() {
        let mut bitmap = [0u8; 2];
        set_bit(&mut bitmap, 0, true).unwrap();
        set_bit(&mut bitmap, 9, true).unwrap();
        assert_eq!(bitmap, [0b1, 0b10]);
        assert!(bit(&bitmap, 9).unwrap());
        assert!(!bit(&bitmap, 8).unwrap());
        assert_eq!(count_free(&bitmap, 16).unwrap(), 14);
        assert!(bit(&bitmap, 16).is_err());
        set_bit(&mut bitmap, 9, false).unwrap();
        assert_eq!(bitmap, [0b1, 0]);
    }
}
