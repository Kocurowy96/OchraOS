// SPDX-License-Identifier: GPL-2.0-only

//! Group descriptors: where each block group keeps its bitmaps and inode table
//! (`struct ext4_group_desc`). They follow the superblock's block, one after another, 32
//! bytes each (64 or more with the `64bit` feature).

use alloc::vec::Vec;

use crate::Error;
use crate::bytes::{join, put_u16, slice, u16_at, u32_at};
use crate::checksum::{crc16, crc32c};
use crate::superblock::{Superblock, incompat, ro_compat};

/// Where the fields are in a descriptor; the `HIGH` ones only in descriptors of 64 bytes
/// or more (`64bit`).
mod field {
    pub const FREE_BLOCKS: usize = 12;
    pub const FREE_INODES: usize = 14;
    pub const USED_DIRECTORIES: usize = 16;
    pub const FLAGS: usize = 18;
    pub const BLOCK_BITMAP_CHECKSUM: usize = 24;
    pub const INODE_BITMAP_CHECKSUM: usize = 26;
    pub const UNUSED_INODES: usize = 28;
    pub const CHECKSUM: usize = 30;
    pub const FREE_BLOCKS_HIGH: usize = 44;
    pub const FREE_INODES_HIGH: usize = 46;
    pub const USED_DIRECTORIES_HIGH: usize = 48;
    pub const UNUSED_INODES_HIGH: usize = 50;
    pub const BLOCK_BITMAP_CHECKSUM_HIGH: usize = 56;
    pub const INODE_BITMAP_CHECKSUM_HIGH: usize = 58;
}

/// `bg_flags`, which only count with a descriptor checksum (`metadata_csum` or
/// `gdt_csum`): parts of a new group that mke2fs left for later.
pub mod flags {
    /// The inode bitmap was never written: every inode is free.
    pub const INODE_UNINIT: u16 = 0x1;
    /// The block bitmap was never written: only the group's metadata is in use.
    pub const BLOCK_UNINIT: u16 = 0x2;
}

/// One group, checked.
#[derive(Clone, Debug)]
pub struct Group {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub free_blocks: u32,
    pub free_inodes: u32,
    pub used_directories: u32,
    pub flags: u16,
    /// Inodes at the end of the table never used, so never written (with a descriptor
    /// checksum).
    pub unused_inodes: u32,
    /// The descriptor as read, so fields the driver does not know are written back.
    raw: Vec<u8>,
}

impl Group {
    /// Parses and checks descriptor `number` from its bytes.
    pub fn parse(bytes: &[u8], number: u32, superblock: &Superblock) -> Result<Self, Error> {
        let wide = superblock.has_incompat(incompat::BIT64) && superblock.descriptor_size >= 64;
        let high = |offset| if wide { u32_at(bytes, offset) } else { Ok(0) };
        let high16 = |offset| if wide { u16_at(bytes, offset) } else { Ok(0) };
        let count = |low, high: u16| u32::from(low) | (u32::from(high) << 16);
        let size = usize::try_from(superblock.descriptor_size).unwrap_or(usize::MAX);
        let group = Self {
            block_bitmap: join(u32_at(bytes, 0)?, high(32)?),
            inode_bitmap: join(u32_at(bytes, 4)?, high(36)?),
            inode_table: join(u32_at(bytes, 8)?, high(40)?),
            free_blocks: count(
                u16_at(bytes, field::FREE_BLOCKS)?,
                high16(field::FREE_BLOCKS_HIGH)?,
            ),
            free_inodes: count(
                u16_at(bytes, field::FREE_INODES)?,
                high16(field::FREE_INODES_HIGH)?,
            ),
            used_directories: count(
                u16_at(bytes, field::USED_DIRECTORIES)?,
                high16(field::USED_DIRECTORIES_HIGH)?,
            ),
            flags: u16_at(bytes, field::FLAGS)?,
            unused_inodes: count(
                u16_at(bytes, field::UNUSED_INODES)?,
                high16(field::UNUSED_INODES_HIGH)?,
            ),
            raw: slice(bytes, 0, size)?.to_vec(),
        };
        verify_checksum(bytes, number, superblock)?;
        group.check(number, superblock)?;
        if group.free_blocks > superblock.blocks_per_group
            || group.free_inodes > superblock.inodes_per_group
            || group.unused_inodes > superblock.inodes_per_group
        {
            return Err(Error::corrupted("group counts out of range"));
        }
        Ok(group)
    }

    /// Whether a flag of [`flags`] counts: only with a descriptor checksum, as in Linux.
    pub fn has_flag(&self, flag: u16, superblock: &Superblock) -> bool {
        has_descriptor_checksum(superblock) && self.flags & flag != 0
    }

    /// The descriptor's bytes with the fields the driver changes, and its checksum.
    pub fn encode(&self, number: u32, superblock: &Superblock) -> Result<Vec<u8>, Error> {
        let mut bytes = self.raw.clone();
        let wide = superblock.has_incompat(incompat::BIT64) && superblock.descriptor_size >= 64;
        let mut put = |low: usize, high: usize, value: u32| -> Result<(), Error> {
            put_u16(&mut bytes, low, (value & 0xffff) as u16)?;
            if wide {
                put_u16(&mut bytes, high, (value >> 16) as u16)?;
            }
            Ok(())
        };
        put(
            field::FREE_BLOCKS,
            field::FREE_BLOCKS_HIGH,
            self.free_blocks,
        )?;
        put(
            field::FREE_INODES,
            field::FREE_INODES_HIGH,
            self.free_inodes,
        )?;
        put(
            field::USED_DIRECTORIES,
            field::USED_DIRECTORIES_HIGH,
            self.used_directories,
        )?;
        put(
            field::UNUSED_INODES,
            field::UNUSED_INODES_HIGH,
            self.unused_inodes,
        )?;
        put_u16(&mut bytes, field::FLAGS, self.flags)?;
        if let Some(checksum) = compute_checksum(&bytes, number, superblock)? {
            put_u16(&mut bytes, field::CHECKSUM, checksum)?;
        }
        Ok(bytes)
    }

    /// With `metadata_csum`: whether `bitmap` (the part of a block bitmap a group covers)
    /// has the checksum this descriptor keeps for it.
    pub fn block_bitmap_matches(
        &self,
        bitmap: &[u8],
        superblock: &Superblock,
    ) -> Result<bool, Error> {
        self.bitmap_matches(
            bitmap,
            superblock,
            field::BLOCK_BITMAP_CHECKSUM,
            field::BLOCK_BITMAP_CHECKSUM_HIGH,
        )
    }

    pub fn inode_bitmap_matches(
        &self,
        bitmap: &[u8],
        superblock: &Superblock,
    ) -> Result<bool, Error> {
        self.bitmap_matches(
            bitmap,
            superblock,
            field::INODE_BITMAP_CHECKSUM,
            field::INODE_BITMAP_CHECKSUM_HIGH,
        )
    }

    /// Stores the checksum of a block bitmap (`ext4_block_bitmap_csum_set`).
    pub fn set_block_bitmap_checksum(
        &mut self,
        bitmap: &[u8],
        superblock: &Superblock,
    ) -> Result<(), Error> {
        self.set_bitmap_checksum(
            bitmap,
            superblock,
            field::BLOCK_BITMAP_CHECKSUM,
            field::BLOCK_BITMAP_CHECKSUM_HIGH,
        )
    }

    pub fn set_inode_bitmap_checksum(
        &mut self,
        bitmap: &[u8],
        superblock: &Superblock,
    ) -> Result<(), Error> {
        self.set_bitmap_checksum(
            bitmap,
            superblock,
            field::INODE_BITMAP_CHECKSUM,
            field::INODE_BITMAP_CHECKSUM_HIGH,
        )
    }

    /// A bitmap's checksum: crc32c from the filesystem's seed; its low 16 bits at `low`,
    /// the high ones at `high` if the descriptor is large enough to hold them.
    fn bitmap_matches(
        &self,
        bitmap: &[u8],
        superblock: &Superblock,
        low: usize,
        high: usize,
    ) -> Result<bool, Error> {
        if !superblock.metadata_csum() {
            return Ok(true);
        }
        let crc = crc32c(superblock.checksum_seed, bitmap);
        let mut stored = u32::from(u16_at(&self.raw, low)?);
        let mut computed = crc & 0xffff;
        if has_field(superblock, high) {
            stored |= u32::from(u16_at(&self.raw, high)?) << 16;
            computed = crc;
        }
        Ok(stored == computed)
    }

    fn set_bitmap_checksum(
        &mut self,
        bitmap: &[u8],
        superblock: &Superblock,
        low: usize,
        high: usize,
    ) -> Result<(), Error> {
        if !superblock.metadata_csum() {
            return Ok(());
        }
        let crc = crc32c(superblock.checksum_seed, bitmap);
        put_u16(&mut self.raw, low, (crc & 0xffff) as u16)?;
        if has_field(superblock, high) {
            put_u16(&mut self.raw, high, (crc >> 16) as u16)?;
        }
        Ok(())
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
/// Whether descriptors are large enough to hold the 16-bit field at `offset` (Linux's
/// `EXT4_BG_*_CSUM_HI_END` checks).
fn has_field(superblock: &Superblock, offset: usize) -> bool {
    usize::try_from(superblock.descriptor_size).is_ok_and(|size| size >= offset.saturating_add(2))
}

pub fn descriptor_blocks(superblock: &Superblock) -> u64 {
    u64::from(superblock.groups)
        .saturating_mul(u64::from(superblock.descriptor_size))
        .div_ceil(superblock.block_bytes())
}

/// Whether descriptors have a checksum (Linux's `ext4_has_group_desc_csum`), which is
/// also what makes the `*_UNINIT` flags count.
pub fn has_descriptor_checksum(superblock: &Superblock) -> bool {
    superblock.metadata_csum() || superblock.has_ro_compat(ro_compat::GDT_CSUM)
}

fn verify_checksum(bytes: &[u8], number: u32, superblock: &Superblock) -> Result<(), Error> {
    if let Some(computed) = compute_checksum(bytes, number, superblock)?
        && computed != u16_at(bytes, field::CHECKSUM)?
    {
        return Err(Error::bad_checksum("group descriptor"));
    }
    Ok(())
}

/// With `metadata_csum`: the low 16 bits of crc32c over the group number and the descriptor
/// (its checksum field as zeros). With the older `gdt_csum`: crc16 over the UUID, the group
/// number and the descriptor without its checksum field (Linux's `ext4_group_desc_csum`).
/// Without either, none.
fn compute_checksum(
    bytes: &[u8],
    number: u32,
    superblock: &Superblock,
) -> Result<Option<u16>, Error> {
    let size = usize::try_from(superblock.descriptor_size).unwrap_or(usize::MAX);
    let before = slice(bytes, 0, field::CHECKSUM)?;
    let after_start = field::CHECKSUM.saturating_add(2);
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
        return Ok(None);
    };
    Ok(Some(computed))
}
