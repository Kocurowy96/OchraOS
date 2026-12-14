// SPDX-License-Identifier: GPL-2.0-only

//! A file's data: writing it, giving it blocks ahead of the data, cutting it short.
//!
//! A block the file gets is never readable before it holds what the file says: data goes
//! to new blocks before they are mapped, the rest of a new block is zeros, and blocks
//! handed out ahead of their data are unwritten extents (read as zeros until the data is
//! written and they are marked written). Block maps cannot say "unwritten", so there the
//! blocks are zeroed on the disk before they are mapped.

use alloc::vec;
use alloc::vec::Vec;

use crate::allocation::Reserve;
use crate::extent_tree::{MAX_UNWRITTEN, MAX_WRITTEN};
use crate::filesystem::Filesystem;
use crate::inode::{FileType, Inode};
use crate::map::{Extent, Run};
use crate::superblock::ro_compat;
use crate::{Device, Error};

/// At most this many blocks go to the disk in one write (a buffer of up to 16 MiB with
/// 64 KiB blocks).
const CHUNK_BLOCKS: u32 = 256;

/// What a write does with a block of a hole that would get only zeros.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ZerosInHoles {
    /// Gives it a block, as `write()` does.
    Allocate,
    /// Leaves it a hole: the page cache writes back whole pages, and the zeros of a page
    /// around the bytes written are not data (they must not use space, or fail for want
    /// of it).
    Skip,
}

impl<D: Device> Filesystem<D> {
    /// The largest size `inode` may have: its map's reach, the 32-bit block count without
    /// `huge_file`, 2 GiB without `large_file`.
    pub fn max_file_size(&self, inode: &Inode) -> u64 {
        let block_bytes = self.superblock.block_bytes();
        let blocks = if inode.uses_extents() {
            // Logical blocks 0 to 2^32 - 2 (Linux's `EXT_MAX_BLOCKS` is 2^32 - 1).
            u64::from(u32::MAX)
        } else {
            self.mapped_block_limit()
        };
        let mut limit = blocks.saturating_mul(block_bytes);
        if !self.superblock.has_ro_compat(ro_compat::HUGE_FILE) {
            limit = limit.min(u64::from(u32::MAX).saturating_mul(512));
        }
        if !self.superblock.has_ro_compat(ro_compat::LARGE_FILE) {
            limit = limit.min(i32::MAX as u64);
        }
        limit
    }

    /// Writes `data` at byte `offset` of `inode`'s data: into its blocks, into unwritten
    /// blocks (which become written), and into new blocks in holes. Leaves the size alone;
    /// the caller writes the inode. `done` counts the bytes written, also when a failure
    /// (no space left) stops it part way. With [`ZerosInHoles::Skip`], a block of a hole that
    /// would get only zeros stays a hole.
    pub(crate) fn write_into(
        &mut self,
        inode: &mut Inode,
        offset: u64,
        data: &[u8],
        reserve: Reserve,
        zeros: ZerosInHoles,
        done: &mut usize,
    ) -> Result<(), Error> {
        *done = 0;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::FileTooLarge)?;
        if end > self.max_file_size(inode) {
            return Err(Error::FileTooLarge);
        }
        let block_bytes = self.superblock.block_bytes();
        while let Some(rest) = data.get(*done..).filter(|rest| !rest.is_empty()) {
            let position = offset.saturating_add(*done as u64);
            let logical = u32::try_from(position.checked_div(block_bytes).unwrap_or(0))
                .map_err(|_| Error::FileTooLarge)?;
            let within = position.checked_rem(block_bytes).unwrap_or(0);
            let needed = within
                .saturating_add(rest.len() as u64)
                .div_ceil(block_bytes)
                .min(u64::from(CHUNK_BLOCKS)) as u32;
            let written = match self.map(inode, logical)? {
                Run::Data { start, length } => {
                    let blocks = length.min(needed);
                    let room = u64::from(blocks)
                        .saturating_mul(block_bytes)
                        .saturating_sub(within);
                    let count =
                        usize::try_from(room).map_or(rest.len(), |room| room.min(rest.len()));
                    let piece = rest
                        .get(..count)
                        .ok_or(Error::corrupted("write out of range"))?;
                    let at = start.saturating_mul(block_bytes).saturating_add(within);
                    self.write_bytes(at, piece)?;
                    count
                }
                Run::Unwritten { start, length } => {
                    let blocks = length.min(needed);
                    let (buffer, count) = self.fill_blocks(blocks, within, rest);
                    self.write_bytes(start.saturating_mul(block_bytes), &buffer)?;
                    self.mark_written(inode, logical, blocks)?;
                    count
                }
                Run::Zeros { .. }
                    if zeros == ZerosInHoles::Skip
                        && Self::zero_block(rest, within, block_bytes) =>
                {
                    // The rest of this block: a hole reads as zeros already.
                    usize::try_from(block_bytes.saturating_sub(within))
                        .map_or(rest.len(), |room| room.min(rest.len()))
                }
                Run::Zeros { length } => {
                    let wanted = length.min(needed).min(MAX_WRITTEN);
                    let goal = self.block_goal(inode, logical)?;
                    let (start, blocks) =
                        self.allocate_file_blocks(inode, goal, wanted, reserve)?;
                    let (buffer, count) = self.fill_blocks(blocks, within, rest);
                    if let Err(error) = self.write_bytes(start.saturating_mul(block_bytes), &buffer)
                    {
                        self.forget_new_blocks(inode, start, blocks);
                        return Err(error);
                    }
                    self.map_new_blocks(inode, logical, start, blocks, false)?;
                    count
                }
            };
            *done = done.saturating_add(written.max(1));
        }
        Ok(())
    }

    /// Whether the bytes of `rest` that go into the block they start in (at `within`) are
    /// all zeros.
    fn zero_block(rest: &[u8], within: u64, block_bytes: u64) -> bool {
        let room = usize::try_from(block_bytes.saturating_sub(within)).unwrap_or(usize::MAX);
        rest.iter().take(room).all(|&byte| byte == 0)
    }

    /// Gives blocks `first..first + count` of `inode` disk blocks where it has holes:
    /// unwritten extents, or zeroed blocks with a block map. The caller writes the inode.
    /// `done` counts the blocks from `first` on that have disk blocks, also when a failure
    /// (no space left) stops it part way.
    pub(crate) fn reserve_blocks(
        &mut self,
        inode: &mut Inode,
        first: u32,
        count: u32,
        reserve: Reserve,
        done: &mut u64,
    ) -> Result<(), Error> {
        *done = 0;
        let end = u64::from(first).saturating_add(u64::from(count));
        let block_bytes = self.superblock.block_bytes();
        let mut logical = u64::from(first);
        while logical < end {
            *done = logical.saturating_sub(u64::from(first));
            let here = u32::try_from(logical).map_err(|_| Error::FileTooLarge)?;
            let left = u32::try_from(end.saturating_sub(logical)).unwrap_or(u32::MAX);
            match self.map(inode, here)? {
                Run::Data { length, .. } | Run::Unwritten { length, .. } => {
                    logical = logical.saturating_add(u64::from(length.min(left).max(1)));
                }
                Run::Zeros { length } => {
                    let extents = inode.uses_extents();
                    let limit = if extents { MAX_UNWRITTEN } else { CHUNK_BLOCKS };
                    let wanted = length.min(left).min(limit);
                    let goal = self.block_goal(inode, here)?;
                    let (start, blocks) =
                        self.allocate_file_blocks(inode, goal, wanted, reserve)?;
                    if !extents {
                        let size = u64::from(blocks).saturating_mul(block_bytes);
                        let zeros = vec![0; usize::try_from(size).unwrap_or(0)];
                        if let Err(error) =
                            self.write_bytes(start.saturating_mul(block_bytes), &zeros)
                        {
                            self.forget_new_blocks(inode, start, blocks);
                            return Err(error);
                        }
                    }
                    self.map_new_blocks(inode, here, start, blocks, extents)?;
                    logical = logical.saturating_add(u64::from(blocks.max(1)));
                }
            }
        }
        *done = u64::from(count);
        Ok(())
    }

    /// Adds one new block holding `data` (a whole block) at file block `logical` of
    /// `inode`, which must be a hole.
    pub(crate) fn put_new_block(
        &mut self,
        inode: &mut Inode,
        logical: u32,
        data: &[u8],
        reserve: Reserve,
    ) -> Result<(), Error> {
        let goal = self.block_goal(inode, logical)?;
        let (start, _) = self.allocate_file_blocks(inode, goal, 1, reserve)?;
        if let Err(error) = self.write_block(start, data) {
            self.forget_new_blocks(inode, start, 1);
            return Err(error);
        }
        self.map_new_blocks(inode, logical, start, 1, false)
    }

    /// Makes `inode` `size` bytes long: blocks past the new end are freed, and the part of
    /// the last block past the end becomes zeros, so a later growth reads zeros there.
    /// The caller writes the inode.
    pub(crate) fn set_size(&mut self, inode: &mut Inode, size: u64) -> Result<(), Error> {
        if size > self.max_file_size(inode) {
            return Err(Error::FileTooLarge);
        }
        self.zero_tail(inode, inode.size.min(size))?;
        if size < inode.size {
            let keep = size.div_ceil(self.superblock.block_bytes());
            let from = u32::try_from(keep).map_err(|_| Error::FileTooLarge)?;
            self.free_from(inode, from)?;
        }
        inode.size = size;
        Ok(())
    }

    /// Frees every block of `inode` from file block `from` on.
    pub(crate) fn free_from(&mut self, inode: &mut Inode, from: u32) -> Result<(), Error> {
        if !self.has_blocks(inode) {
            return Ok(());
        }
        if inode.uses_extents() {
            self.truncate_extents(inode, from)
        } else {
            self.truncate_mapped(inode, from)
        }
    }

    /// Whether `i_block` maps blocks: not for a fast symlink or a device, whose `i_block`
    /// holds the target or the device number.
    pub(crate) fn has_blocks(&self, inode: &Inode) -> bool {
        match inode.file_type {
            FileType::Regular | FileType::Directory => true,
            FileType::Symlink => !self.symlink_is_fast(inode),
            _ => false,
        }
    }

    /// Zeros the part of the block holding byte `from` that comes after it, if that block
    /// is written.
    pub(crate) fn zero_tail(&mut self, inode: &Inode, from: u64) -> Result<(), Error> {
        let block_bytes = self.superblock.block_bytes();
        let within = from.checked_rem(block_bytes).unwrap_or(0);
        if within == 0 || !self.has_blocks(inode) {
            return Ok(());
        }
        let Ok(logical) = u32::try_from(from.checked_div(block_bytes).unwrap_or(0)) else {
            return Ok(());
        };
        if let Run::Data { start, .. } = self.map(inode, logical)? {
            let zeros = vec![0; usize::try_from(block_bytes.saturating_sub(within)).unwrap_or(0)];
            self.write_bytes(
                start.saturating_mul(block_bytes).saturating_add(within),
                &zeros,
            )?;
        }
        Ok(())
    }

    /// Maps new blocks `start..start + count` at file block `logical`. On failure, frees
    /// the blocks that did not get mapped (with a block map, those before the failure are
    /// mapped and stay with the file).
    fn map_new_blocks(
        &mut self,
        inode: &mut Inode,
        logical: u32,
        start: u64,
        count: u32,
        unwritten: bool,
    ) -> Result<(), Error> {
        if inode.uses_extents() {
            let length = u16::try_from(count).map_err(|_| Error::corrupted("extent too long"))?;
            let extent = Extent {
                first: logical,
                length,
                start,
                unwritten,
            };
            let result = self.insert_extent(inode, extent);
            if result.is_err() {
                self.forget_new_blocks(inode, start, count);
            }
            return result;
        }
        for index in 0..count {
            let result = logical
                .checked_add(index)
                .ok_or(Error::FileTooLarge)
                .and_then(|here| {
                    self.set_mapped_block(inode, here, start.saturating_add(u64::from(index)))
                });
            if let Err(error) = result {
                let rest = start.saturating_add(u64::from(index));
                self.forget_new_blocks(inode, rest, count.saturating_sub(index));
                return Err(error);
            }
        }
        Ok(())
    }

    /// Frees new blocks that nothing maps after a failed change. A failure here is
    /// already reported by the one that got us here, so it is dropped.
    fn forget_new_blocks(&mut self, inode: &mut Inode, start: u64, count: u32) {
        let _ = self.free_file_blocks(inode, start, u64::from(count));
    }

    /// Where to look for a block for file block `logical`: right after the block before it,
    /// or in the inode's group.
    fn block_goal(&self, inode: &Inode, logical: u32) -> Result<u64, Error> {
        if let Some(before) = logical.checked_sub(1)
            && let Run::Data { start, .. } | Run::Unwritten { start, .. } =
                self.map(inode, before)?
        {
            return Ok(start.saturating_add(1));
        }
        Ok(self.inode_goal(inode))
    }

    /// `blocks` blocks of zeros with `data` copied in from byte `within`; returns them and
    /// how much of `data` went in.
    fn fill_blocks(&self, blocks: u32, within: u64, data: &[u8]) -> (Vec<u8>, usize) {
        let size = usize::try_from(u64::from(blocks).saturating_mul(self.superblock.block_bytes()))
            .unwrap_or(0);
        let mut buffer = vec![0; size];
        let within = usize::try_from(within).unwrap_or(usize::MAX);
        let count = size.saturating_sub(within).min(data.len());
        if let (Some(target), Some(source)) = (
            buffer.get_mut(within..within.saturating_add(count)),
            data.get(..count),
        ) {
            target.copy_from_slice(source);
        }
        (buffer, count)
    }
}
