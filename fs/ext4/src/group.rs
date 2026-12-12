// SPDX-License-Identifier: GPL-2.0-only

//! Group descriptors: where each block group keeps its bitmaps and inode table
//! (`struct ext4_group_desc`). They follow the superblock's block, one after another, 32
//! bytes each (64 or more with the `64bit` feature).

use crate::Error;
use crate::bytes::{join, slice, u16_at, u32_at};
use crate::checksum::{crc16, crc32c};
use crate::superblock::{Superblock, incompat, ro_compat};

/// Where the checksum is in a descriptor.
const CHECKSUM_OFFSET: usize = 30;

/// One group, checked.
#[derive(Clone, Copy, Debug)]
pub struct Group {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub free_blocks: u32,
    pub free_inodes: u32,
}

impl Group {
    /// Parses and checks descriptor `number` from its bytes.
    pub fn parse(bytes: &[u8], number: u32, superblock: &Superblock) -> Result<Self, Error> {
        let wide = superblock.has_incompat(incompat::BIT64) && superblock.descriptor_size >= 64;
        let high = |offset| if wide { u32_at(bytes, offset) } else { Ok(0) };
        let high16 = |offset| if wide { u16_at(bytes, offset) } else { Ok(0) };
        let count = |low, high: u16| u32::from(low) | (u32::from(high) << 16);
        let group = Self {
            block_bitmap: join(u32_at(bytes, 0)?, high(32)?),
            inode_bitmap: join(u32_at(bytes, 4)?, high(36)?),
            inode_table: join(u32_at(bytes, 8)?, high(40)?),
            free_blocks: count(u16_at(bytes, 12)?, high16(44)?),
            free_inodes: count(u16_at(bytes, 14)?, high16(46)?),
        };
        verify_checksum(bytes, number, superblock)?;
        group.check(number, superblock)?;
        Ok(group)
    }

    /// The bitmaps and the inode table must be inside the filesystem, past the superblock
    /// and the descriptors; without `flex_bg`, inside the group itself (Linux's
    /// `ext4_check_descriptors`).
    fn check(&self, number: u32, superblock: &Superblock) -> Result<(), Error> {
        let descriptor_blocks = descriptor_blocks(superblock);
        let reserved_end = u64::from(superblock.first_data_block)
            .saturating_add(1)
            .saturating_add(descriptor_blocks);
        let (first, last) = if superblock.has_incompat(incompat::FLEX_BG) {
            (reserved_end, superblock.blocks_count.saturating_sub(1))
        } else {
            let start = u64::from(number)
                .saturating_mul(u64::from(superblock.blocks_per_group))
                .saturating_add(u64::from(superblock.first_data_block));
            let end = start
                .saturating_add(u64::from(superblock.blocks_per_group))
                .min(superblock.blocks_count)
                .saturating_sub(1);
            (start.max(reserved_end), end)
        };
        let inside = |block: u64, count: u64| {
            count > 0
                && block >= first
                && block
                    .checked_add(count.saturating_sub(1))
                    .is_some_and(|end| end <= last)
        };
        if !inside(self.block_bitmap, 1) {
            return Err(Error::corrupted("block bitmap outside its group"));
        }
        if !inside(self.inode_bitmap, 1) {
            return Err(Error::corrupted("inode bitmap outside its group"));
        }
        if !inside(self.inode_table, u64::from(superblock.inode_table_blocks())) {
            return Err(Error::corrupted("inode table outside its group"));
        }
        Ok(())
    }
}

/// How many blocks the descriptors take.
pub fn descriptor_blocks(superblock: &Superblock) -> u64 {
    u64::from(superblock.groups)
        .saturating_mul(u64::from(superblock.descriptor_size))
        .div_ceil(superblock.block_bytes())
}

/// With `metadata_csum`: the low 16 bits of crc32c over the group number and the descriptor
/// (its checksum field as zeros). With the older `gdt_csum`: crc16 over the UUID, the group
/// number and the descriptor without its checksum field (Linux's `ext4_group_desc_csum`).
fn verify_checksum(bytes: &[u8], number: u32, superblock: &Superblock) -> Result<(), Error> {
    let size = usize::try_from(superblock.descriptor_size).unwrap_or(usize::MAX);
    let stored = u16_at(bytes, CHECKSUM_OFFSET)?;
    let before = slice(bytes, 0, CHECKSUM_OFFSET)?;
    let after_start = CHECKSUM_OFFSET.saturating_add(2);
    let after = slice(bytes, after_start, size.saturating_sub(after_start))?;
    let group = number.to_le_bytes();
    let computed = if superblock.metadata_csum() {
        let crc = crc32c(superblock.checksum_seed, &group);
        let crc = crc32c(crc, before);
        let crc = crc32c(crc, &[0, 0]);
        (crc32c(crc, after) & 0xffff) as u16
    } else if superblock.has_ro_compat(ro_compat::GDT_CSUM) {
        let crc = crc16(!0, &superblock.uuid);
        let crc = crc16(crc, &group);
        let crc = crc16(crc, before);
        // The older checksum covers the rest only of a 64-byte descriptor.
        if superblock.has_incompat(incompat::BIT64) {
            crc16(crc, after)
        } else {
            crc
        }
    } else {
        return Ok(());
    };
    if computed != stored {
        return Err(Error::bad_checksum("group descriptor"));
    }
    Ok(())
}
