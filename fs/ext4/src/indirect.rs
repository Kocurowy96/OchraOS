// SPDX-License-Identifier: GPL-2.0-only

//! Changing a file's block map (ext2 and ext3; see `map.rs` for its layout).
//!
//! A new map block is zeroed before anything points to it. Truncating walks the map from
//! the first block to go: a map block whose whole range goes is freed with everything
//! below it; one that keeps a part is written back with the rest zeroed.

use alloc::vec;
use alloc::vec::Vec;

use crate::allocation::Reserve;
use crate::bytes::{put_u32, u32_at};
use crate::filesystem::Filesystem;
use crate::inode::Inode;
use crate::{Device, Error};

/// `i_block` holds 12 direct pointers, then one pointer for each level of map blocks.
const DIRECT: u64 = 12;

impl<D: Device> Filesystem<D> {
    /// How many file blocks a block map can address: 12, then one, two and three levels
    /// of map blocks (but never past what a 32-bit logical block number reaches).
    pub(crate) fn mapped_block_limit(&self) -> u64 {
        let per_block = self.pointers_per_block();
        let single = per_block;
        let double = per_block.saturating_mul(per_block);
        let triple = double.saturating_mul(per_block);
        DIRECT
            .saturating_add(single)
            .saturating_add(double)
            .saturating_add(triple)
            .min(u64::from(u32::MAX))
    }

    /// Points file block `logical` of block-mapped `inode` at disk block `physical`,
    /// adding the map blocks on the way that are not there yet.
    pub(crate) fn set_mapped_block(
        &mut self,
        inode: &mut Inode,
        logical: u32,
        physical: u64,
    ) -> Result<(), Error> {
        let physical = u32::try_from(physical).map_err(|_| Error::NoSpace)?;
        let per_block = self.pointers_per_block();
        let mut rest = u64::from(logical);
        if rest < DIRECT {
            let slot = usize::try_from(rest)
                .unwrap_or(usize::MAX)
                .saturating_mul(4);
            return put_u32(&mut inode.block, slot, physical);
        }
        rest = rest.saturating_sub(DIRECT);
        let mut level_span = per_block;
        for level in 1..=3usize {
            if rest >= level_span {
                rest = rest.saturating_sub(level_span);
                level_span = level_span.saturating_mul(per_block);
                continue;
            }
            let slot = 11usize.saturating_add(level).saturating_mul(4);
            let mut block = u64::from(u32_at(&inode.block, slot)?);
            if block == 0 {
                block = self.new_map_block(inode)?;
                put_u32(
                    &mut inode.block,
                    slot,
                    u32::try_from(block).map_err(|_| Error::NoSpace)?,
                )?;
            }
            let mut span = level_span;
            for depth in 0..level {
                self.check_data_blocks(block, 1)?;
                span = span.checked_div(per_block).unwrap_or(1);
                let index = rest.checked_div(span).unwrap_or(0);
                rest = rest.checked_rem(span).unwrap_or(0);
                let offset = block
                    .saturating_mul(self.superblock.block_bytes())
                    .saturating_add(index.saturating_mul(4));
                if depth.saturating_add(1) == level {
                    return self.write_bytes(offset, &physical.to_le_bytes());
                }
                let mut word = [0; 4];
                self.read_bytes(offset, &mut word)?;
                let mut child = u64::from(u32::from_le_bytes(word));
                if child == 0 {
                    child = self.new_map_block(inode)?;
                    let pointer = u32::try_from(child).map_err(|_| Error::NoSpace)?;
                    self.write_bytes(offset, &pointer.to_le_bytes())?;
                }
                block = child;
            }
        }
        Err(Error::FileTooLarge)
    }

    /// Frees every block of block-mapped `inode` from file block `from` on, and the map
    /// blocks that no longer map anything.
    pub(crate) fn truncate_mapped(&mut self, inode: &mut Inode, from: u32) -> Result<(), Error> {
        let from = u64::from(from);
        let mut freed = Vec::new();
        for index in from.min(DIRECT)..DIRECT {
            let slot = usize::try_from(index)
                .unwrap_or(usize::MAX)
                .saturating_mul(4);
            let block = u32_at(&inode.block, slot)?;
            if block != 0 {
                push_run(&mut freed, u64::from(block));
                put_u32(&mut inode.block, slot, 0)?;
            }
        }
        let per_block = self.pointers_per_block();
        let mut base = DIRECT;
        let mut span = per_block;
        for level in 1..=3usize {
            let slot = 11usize.saturating_add(level).saturating_mul(4);
            let block = u64::from(u32_at(&inode.block, slot)?);
            let relative = from.saturating_sub(base);
            if block != 0
                && relative < span
                && self.truncate_map_block(block, level, relative, span, &mut freed)?
            {
                put_u32(&mut inode.block, slot, 0)?;
            }
            base = base.saturating_add(span);
            span = span.saturating_mul(per_block);
        }
        for (start, count) in freed {
            self.free_file_blocks(inode, start, count)?;
        }
        Ok(())
    }

    /// In map block `block` (`level` 1 points at data, 2 and 3 at map blocks), covering
    /// `span` file blocks: collects in `freed` everything from `from` (relative to its
    /// range) on. Returns whether the map block itself goes (when `from` is 0).
    fn truncate_map_block(
        &mut self,
        block: u64,
        level: usize,
        from: u64,
        span: u64,
        freed: &mut Vec<(u64, u64)>,
    ) -> Result<bool, Error> {
        self.check_data_blocks(block, 1)?;
        let mut bytes = vec![0; self.block_len()];
        self.read_block(block, &mut bytes)?;
        let per_block = self.pointers_per_block();
        let child_span = span.checked_div(per_block).unwrap_or(1).max(1);
        let mut changed = false;
        for index in 0..per_block {
            let child_start = index.saturating_mul(child_span);
            if child_start.saturating_add(child_span) <= from {
                continue;
            }
            let at = usize::try_from(index)
                .unwrap_or(usize::MAX)
                .saturating_mul(4);
            let child = u64::from(u32_at(&bytes, at)?);
            if child == 0 {
                continue;
            }
            let goes = if level == 1 {
                self.check_data_blocks(child, 1)?;
                push_run(freed, child);
                true
            } else {
                let child_from = from.saturating_sub(child_start);
                self.truncate_map_block(
                    child,
                    level.saturating_sub(1),
                    child_from,
                    child_span,
                    freed,
                )?
            };
            if goes {
                put_u32(&mut bytes, at, 0)?;
                changed = true;
            }
        }
        if from == 0 {
            push_run(freed, block);
            return Ok(true);
        }
        if changed {
            self.write_block(block, &bytes)?;
        }
        Ok(false)
    }

    /// A zeroed block for the map, counted in `inode`'s blocks.
    fn new_map_block(&mut self, inode: &mut Inode) -> Result<u64, Error> {
        let goal = self.inode_goal(inode);
        let (block, _) = self.allocate_file_blocks(inode, goal, 1, Reserve::Metadata)?;
        let zeros = vec![0; self.block_len()];
        self.write_block(block, &zeros)?;
        Ok(block)
    }

    fn pointers_per_block(&self) -> u64 {
        u64::from(self.superblock.block_size / 4)
    }
}

/// Adds `block` to the runs to free, joining it to the last run when it follows it.
fn push_run(runs: &mut Vec<(u64, u64)>, block: u64) {
    if let Some((start, count)) = runs.last_mut()
        && start.saturating_add(*count) == block
    {
        *count = count.saturating_add(1);
        return;
    }
    runs.push((block, 1));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_join_when_they_follow() {
        let mut runs = Vec::new();
        for block in [5, 6, 7, 9, 10, 3] {
            push_run(&mut runs, block);
        }
        assert_eq!(runs, [(5, 3), (9, 2), (3, 1)]);
    }
}
