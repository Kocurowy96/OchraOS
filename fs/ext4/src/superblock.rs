// SPDX-License-Identifier: GPL-2.0-only

//! The superblock: 1024 bytes at byte 1024 of the filesystem, describing all of it
//! (`struct ext4_super_block` in Linux's `fs/ext4/ext4.h`).
//!
//! Feature flags come in three sets. A filesystem with a `compat` feature the driver does
//! not know can still be read and written; one with an unknown `ro_compat` feature only
//! read; one with an unknown `incompat` feature not even read.

use alloc::vec::Vec;

use crate::Error;
use crate::bytes::{halves, join, put_u8, put_u16, put_u32, slice, u8_at, u16_at, u32_at};
use crate::checksum::crc32c;

pub const OFFSET: u64 = 1024;
pub const SIZE: usize = 1024;
const MAGIC: u16 = 0xef53;

/// `compat` features.
pub mod compat {
    pub const HAS_JOURNAL: u32 = 0x4;
    pub const DIR_INDEX: u32 = 0x20;
    /// Backups of the superblock in at most two groups, named in `s_backup_bgs`.
    pub const SPARSE_SUPER2: u32 = 0x200;
}

/// `s_state`.
pub mod state {
    /// Unmounted cleanly: nothing was being changed.
    pub const VALID: u16 = 0x1;
    /// Errors were found; `e2fsck` should check it.
    pub const ERROR: u16 = 0x2;
}

/// `incompat` features.
pub mod incompat {
    pub const COMPRESSION: u32 = 0x1;
    pub const FILETYPE: u32 = 0x2;
    /// The journal must be replayed before the filesystem is consistent.
    pub const RECOVER: u32 = 0x4;
    pub const JOURNAL_DEV: u32 = 0x8;
    pub const META_BG: u32 = 0x10;
    pub const EXTENTS: u32 = 0x40;
    pub const BIT64: u32 = 0x80;
    pub const MMP: u32 = 0x100;
    pub const FLEX_BG: u32 = 0x200;
    pub const EA_INODE: u32 = 0x400;
    pub const DIRDATA: u32 = 0x1000;
    pub const CSUM_SEED: u32 = 0x2000;
    pub const LARGEDIR: u32 = 0x4000;
    pub const INLINE_DATA: u32 = 0x8000;
    pub const ENCRYPT: u32 = 0x10000;
    pub const CASEFOLD: u32 = 0x20000;

    /// What this driver reads.
    pub const KNOWN: u32 = FILETYPE | RECOVER | EXTENTS | BIT64 | FLEX_BG | CSUM_SEED | LARGEDIR;
}

/// `ro_compat` features.
pub mod ro_compat {
    /// Backups of the superblock only in groups 0, 1 and powers of 3, 5 and 7.
    pub const SPARSE_SUPER: u32 = 0x1;
    pub const LARGE_FILE: u32 = 0x2;
    pub const BTREE_DIR: u32 = 0x4;
    pub const HUGE_FILE: u32 = 0x8;
    pub const GDT_CSUM: u32 = 0x10;
    /// A directory may have more than 65 000 subdirectories (its link count is then 1).
    pub const DIR_NLINK: u32 = 0x20;
    pub const EXTRA_ISIZE: u32 = 0x40;
    pub const QUOTA: u32 = 0x100;
    pub const BIGALLOC: u32 = 0x200;
    pub const METADATA_CSUM: u32 = 0x400;
    /// Only to be mounted read-only.
    pub const READONLY: u32 = 0x1000;
    pub const PROJECT: u32 = 0x2000;
    pub const VERITY: u32 = 0x8000;
    /// The orphan file holds inodes to be freed (after a crash).
    pub const ORPHAN_PRESENT: u32 = 0x1_0000;

    /// What this driver writes.
    pub const WRITABLE: u32 = SPARSE_SUPER
        | LARGE_FILE
        | BTREE_DIR
        | HUGE_FILE
        | GDT_CSUM
        | DIR_NLINK
        | EXTRA_ISIZE
        | METADATA_CSUM;
    /// What Linux knows (`EXT4_FEATURE_RO_COMPAT_SUPP`), with `readonly`: a filesystem with
    /// one of these is still read; one with any other cannot be mounted for writing.
    pub const KNOWN: u32 =
        WRITABLE | QUOTA | BIGALLOC | READONLY | PROJECT | VERITY | ORPHAN_PRESENT;
}

/// Where fields the driver changes are (`struct ext4_super_block`).
mod field {
    pub const FREE_BLOCKS: usize = 12;
    pub const FREE_INODES: usize = 16;
    pub const MOUNT_TIME: usize = 44;
    pub const WRITE_TIME: usize = 48;
    pub const MOUNT_COUNT: usize = 52;
    pub const STATE: usize = 58;
    pub const FREE_BLOCKS_HIGH: usize = 344;
    pub const WRITE_TIME_HIGH: usize = 0x274;
    pub const MOUNT_TIME_HIGH: usize = 0x275;
    pub const CHECKSUM: usize = 1020;
}

/// `s_flags`: which variant of the directory hashes is in use (`char` signed or not on the
/// machine that made the filesystem).
const FLAG_UNSIGNED_HASH: u32 = 0x2;

/// What the superblock says, checked.
#[derive(Clone, Debug)]
pub struct Superblock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub reserved_blocks: u64,
    pub free_blocks: u64,
    pub free_inodes: u32,
    pub first_data_block: u32,
    pub block_size: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub groups: u32,
    pub inode_size: u32,
    pub first_inode: u32,
    pub descriptor_size: u32,
    pub revision: u32,
    pub state: u16,
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    pub uuid: [u8; 16],
    pub label: [u8; 16],
    /// The seed of the directory hashes.
    pub hash_seed: [u32; 4],
    /// The default hash of new directory indexes; unsigned variants have 3 added.
    pub default_hash: u8,
    pub unsigned_hash: bool,
    /// Where every checksum with `metadata_csum` starts.
    pub checksum_seed: u32,
    /// Blocks kept after the descriptors (in groups with a superblock) for growing them.
    pub reserved_descriptor_blocks: u16,
    /// The journal's inode, if the filesystem has one.
    pub journal_inode: u32,
    /// With `sparse_super2`: the groups with a backup superblock.
    pub backup_groups: [u32; 2],
    pub mount_count: u16,
    /// Seconds since 1970 of the last mount and the last write.
    pub mount_time: u64,
    pub write_time: u64,
    /// The bytes as read, so fields the driver does not know are written back unchanged.
    pub(crate) raw: Vec<u8>,
}

impl Superblock {
    /// Parses and checks the superblock from its 1024 bytes; `device_size` is the size of
    /// what holds the filesystem, in bytes.
    pub fn parse(bytes: &[u8], device_size: u64) -> Result<Self, Error> {
        if u16_at(bytes, 56)? != MAGIC {
            return Err(Error::NotExt4);
        }
        let incompat = u32_at(bytes, 96)?;
        let ro_compat = u32_at(bytes, 100)?;
        let compat = u32_at(bytes, 92)?;
        let unknown = incompat & !incompat::KNOWN;
        if unknown != 0 {
            return Err(Error::Unsupported(incompat_name(unknown)));
        }
        if ro_compat & ro_compat::BIGALLOC != 0 {
            return Err(Error::Unsupported("bigalloc"));
        }
        let metadata_csum = ro_compat & ro_compat::METADATA_CSUM != 0;
        if metadata_csum {
            // The checksum type: only 1, crc32c, exists.
            if u8_at(bytes, 373)? != 1 {
                return Err(Error::corrupted("unknown superblock checksum type"));
            }
            let stored = u32_at(bytes, 1020)?;
            if crc32c(!0, slice(bytes, 0, 1020)?) != stored {
                return Err(Error::bad_checksum("superblock"));
            }
        }

        let log_block_size = u32_at(bytes, 24)?;
        // 1 KiB to 64 KiB, as Linux allows.
        if log_block_size > 6 {
            return Err(Error::corrupted("block size too large"));
        }
        let block_size = 1024u32 << log_block_size;
        if u32_at(bytes, 28)? != log_block_size {
            return Err(Error::corrupted("cluster size differs from the block size"));
        }

        let wide = incompat & incompat::BIT64 != 0;
        let high = |offset| if wide { u32_at(bytes, offset) } else { Ok(0) };
        let blocks_count = join(u32_at(bytes, 4)?, high(336)?);
        let reserved_blocks = join(u32_at(bytes, 8)?, high(340)?);
        let free_blocks = join(u32_at(bytes, 12)?, high(344)?);
        let inodes_count = u32_at(bytes, 0)?;
        let free_inodes = u32_at(bytes, 16)?;
        let first_data_block = u32_at(bytes, 20)?;
        let blocks_per_group = u32_at(bytes, 32)?;
        let inodes_per_group = u32_at(bytes, 40)?;
        let revision = u32_at(bytes, 76)?;

        let device_blocks = device_size.checked_div(u64::from(block_size)).unwrap_or(0);
        if blocks_count > device_blocks {
            return Err(Error::corrupted("more blocks than the device has"));
        }
        // mke2fs puts the superblock in block 1 with 1 KiB blocks, in block 0 otherwise.
        let expected_first = u32::from(block_size == 1024);
        if first_data_block != expected_first || u64::from(first_data_block) >= blocks_count {
            return Err(Error::corrupted("wrong first data block"));
        }
        let bits_per_block = block_size.saturating_mul(8);
        if blocks_per_group == 0 || blocks_per_group > bits_per_block || blocks_per_group % 8 != 0 {
            return Err(Error::corrupted("wrong number of blocks per group"));
        }
        if reserved_blocks > blocks_count || free_blocks > blocks_count {
            return Err(Error::corrupted("free or reserved blocks out of range"));
        }

        let (inode_size, first_inode) = if revision == 0 {
            (128, 11)
        } else {
            (u32::from(u16_at(bytes, 88)?), u32_at(bytes, 84)?)
        };
        if inode_size < 128 || !inode_size.is_power_of_two() || inode_size > block_size {
            return Err(Error::corrupted("wrong inode size"));
        }
        // The inode size is at least 128 here.
        let inodes_per_block = block_size.checked_div(inode_size).unwrap_or(0);
        if inodes_per_group < inodes_per_block || inodes_per_group > bits_per_block {
            return Err(Error::corrupted("wrong number of inodes per group"));
        }
        if first_inode < 11 || first_inode > inodes_count {
            return Err(Error::corrupted("wrong first inode"));
        }
        if free_inodes > inodes_count {
            return Err(Error::corrupted("more free inodes than inodes"));
        }

        // Every group but the last is full; the count must match the inodes.
        let data_blocks = blocks_count.saturating_sub(u64::from(first_data_block));
        let groups = data_blocks.div_ceil(u64::from(blocks_per_group));
        let groups = u32::try_from(groups).map_err(|_| Error::corrupted("too many groups"))?;
        if u64::from(groups).checked_mul(u64::from(inodes_per_group))
            != Some(u64::from(inodes_count))
        {
            return Err(Error::corrupted("inode count does not match the groups"));
        }

        let descriptor_size = if wide {
            let size = u32::from(u16_at(bytes, 254)?);
            if !(64..=1024).contains(&size) || !size.is_power_of_two() {
                return Err(Error::corrupted("wrong group descriptor size"));
            }
            size
        } else {
            32
        };

        let mut uuid = [0; 16];
        uuid.copy_from_slice(slice(bytes, 104, 16)?);
        let mut label = [0; 16];
        label.copy_from_slice(slice(bytes, 120, 16)?);
        let mut hash_seed = [0; 4];
        for (index, word) in hash_seed.iter_mut().enumerate() {
            *word = u32_at(bytes, 236usize.saturating_add(index.saturating_mul(4)))?;
        }
        let checksum_seed = if incompat & incompat::CSUM_SEED != 0 {
            u32_at(bytes, 0x270)?
        } else {
            crc32c(!0, &uuid)
        };

        Ok(Self {
            inodes_count,
            blocks_count,
            reserved_blocks,
            free_blocks,
            free_inodes,
            first_data_block,
            block_size,
            blocks_per_group,
            inodes_per_group,
            groups,
            inode_size,
            first_inode,
            descriptor_size,
            revision,
            state: u16_at(bytes, 58)?,
            compat,
            incompat,
            ro_compat,
            uuid,
            label,
            hash_seed,
            default_hash: u8_at(bytes, 252)?,
            unsigned_hash: u32_at(bytes, 352)? & FLAG_UNSIGNED_HASH != 0,
            checksum_seed,
            reserved_descriptor_blocks: u16_at(bytes, 206)?,
            journal_inode: u32_at(bytes, 224)?,
            backup_groups: [u32_at(bytes, 0x24c)?, u32_at(bytes, 0x250)?],
            mount_count: u16_at(bytes, field::MOUNT_COUNT)?,
            mount_time: join(
                u32_at(bytes, field::MOUNT_TIME)?,
                u32::from(u8_at(bytes, field::MOUNT_TIME_HIGH)?),
            ),
            write_time: join(
                u32_at(bytes, field::WRITE_TIME)?,
                u32::from(u8_at(bytes, field::WRITE_TIME_HIGH)?),
            ),
            raw: slice(bytes, 0, SIZE)?.to_vec(),
        })
    }

    /// The superblock's bytes with the fields the driver changes, and its checksum.
    pub(crate) fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut bytes = self.raw.clone();
        let (blocks_low, blocks_high) = halves(self.free_blocks);
        put_u32(&mut bytes, field::FREE_BLOCKS, blocks_low)?;
        if self.has_incompat(incompat::BIT64) {
            put_u32(&mut bytes, field::FREE_BLOCKS_HIGH, blocks_high)?;
        }
        put_u32(&mut bytes, field::FREE_INODES, self.free_inodes)?;
        put_u16(&mut bytes, field::STATE, self.state)?;
        put_u16(&mut bytes, field::MOUNT_COUNT, self.mount_count)?;
        // Times: the low 32 bits, and the next 8 in a byte of their own.
        let (low, high) = halves(self.mount_time);
        put_u32(&mut bytes, field::MOUNT_TIME, low)?;
        put_u8(&mut bytes, field::MOUNT_TIME_HIGH, (high & 0xff) as u8)?;
        let (low, high) = halves(self.write_time);
        put_u32(&mut bytes, field::WRITE_TIME, low)?;
        put_u8(&mut bytes, field::WRITE_TIME_HIGH, (high & 0xff) as u8)?;
        if self.metadata_csum() {
            let checksum = crc32c(!0, slice(&bytes, 0, field::CHECKSUM)?);
            put_u32(&mut bytes, field::CHECKSUM, checksum)?;
        }
        Ok(bytes)
    }

    /// Whether this driver may write the filesystem. A feature it can only read gives
    /// [`Error::ReadOnly`] (the kernel answers `EROFS`, so `mount` tries read-only). Two
    /// cases give [`Error::Unsupported`] (`EINVAL`), as on Linux: a read-only compatible
    /// feature Linux does not know either (`ext4_feature_set_ok` refuses to write it), and a
    /// journal that needs recovery (this driver reads such a filesystem as Linux's
    /// `norecovery` does, and Linux refuses `norecovery` for writing).
    pub fn check_writable(&self) -> Result<(), Error> {
        let incompat_writable = incompat::FILETYPE
            | incompat::EXTENTS
            | incompat::BIT64
            | incompat::FLEX_BG
            | incompat::CSUM_SEED;
        if self.needs_recovery() {
            return Err(Error::Unsupported(
                "writing before the journal is recovered",
            ));
        }
        if self.incompat & !incompat_writable != 0 {
            return Err(Error::ReadOnly(
                "a feature this driver only reads (largedir)",
            ));
        }
        if self.ro_compat & !ro_compat::KNOWN != 0 {
            return Err(Error::Unsupported("an unknown read-only feature"));
        }
        if self.ro_compat & !ro_compat::WRITABLE != 0 {
            return Err(Error::ReadOnly(
                "a feature this driver only reads (quota, project, verity, orphans…)",
            ));
        }
        Ok(())
    }

    pub fn has_incompat(&self, feature: u32) -> bool {
        self.incompat & feature != 0
    }

    pub fn has_ro_compat(&self, feature: u32) -> bool {
        self.ro_compat & feature != 0
    }

    pub fn has_compat(&self, feature: u32) -> bool {
        self.compat & feature != 0
    }

    /// Whether Linux's ext2 driver could read this filesystem (`ext2_feature_set_ok` for a
    /// read-only mount): no `incompat` feature but file types in directory entries and
    /// `meta_bg`. Linux mounts a filesystem as "ext2" only then.
    pub fn readable_as_ext2(&self) -> bool {
        self.incompat & !(incompat::FILETYPE | incompat::META_BG) == 0
    }

    /// The same for ext3 (`ext3_feature_set_ok`): it also needs a journal, and knows that
    /// one may need recovery.
    pub fn readable_as_ext3(&self) -> bool {
        let known = incompat::FILETYPE | incompat::META_BG | incompat::RECOVER;
        self.has_compat(compat::HAS_JOURNAL) && self.incompat & !known == 0
    }

    /// Whether Linux would also mount it as "ext2" or "ext3" for writing
    /// (`ext2_feature_set_ok` and `ext3_feature_set_ok` for a writable mount): the old types
    /// write only beside the read-only features they know, so not beside `huge_file`,
    /// `dir_nlink`, `read-only` or any other.
    pub fn writable_as_ext2_or_ext3(&self) -> bool {
        let known = ro_compat::SPARSE_SUPER | ro_compat::LARGE_FILE | ro_compat::BTREE_DIR;
        self.ro_compat & !known == 0
    }

    /// Whether the journal must be replayed first (`needs_recovery`): OchraOS cannot yet,
    /// so such a filesystem is mounted read-only.
    pub fn needs_recovery(&self) -> bool {
        self.has_incompat(incompat::RECOVER)
    }

    /// Whether the filesystem is marked read-only (the `read-only` feature): Linux then
    /// mounts it read-only even when asked to write, and so does the kernel.
    pub fn marked_read_only(&self) -> bool {
        self.has_ro_compat(ro_compat::READONLY)
    }

    /// Whether group `group` has a backup of the superblock (Linux's `ext4_bg_has_super`).
    pub fn group_has_superblock(&self, group: u32) -> bool {
        if group == 0 {
            return true;
        }
        if self.has_compat(compat::SPARSE_SUPER2) {
            return self.backup_groups.contains(&group);
        }
        if group <= 1 || !self.has_ro_compat(ro_compat::SPARSE_SUPER) {
            return true;
        }
        group & 1 == 1 && [3, 5, 7].into_iter().any(|base| is_power_of(group, base))
    }

    pub fn metadata_csum(&self) -> bool {
        self.has_ro_compat(ro_compat::METADATA_CSUM)
    }

    /// The block size as a `u64`, for offsets.
    pub fn block_bytes(&self) -> u64 {
        u64::from(self.block_size)
    }

    /// Blocks of the inode table of each group.
    pub fn inode_table_blocks(&self) -> u32 {
        let per_block = self.block_size.checked_div(self.inode_size).unwrap_or(1);
        self.inodes_per_group.div_ceil(per_block.max(1))
    }

    /// The label, without the padding.
    pub fn label(&self) -> &[u8] {
        let end = self
            .label
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(self.label.len());
        self.label.get(..end).unwrap_or(&[])
    }
}

/// Whether `number` is a power of `base` (`test_root`).
fn is_power_of(number: u32, base: u32) -> bool {
    let mut power: u32 = 1;
    while power < number {
        match power.checked_mul(base) {
            Some(next) => power = next,
            None => return false,
        }
    }
    power == number
}

/// A name for the first unknown `incompat` feature in `features`.
fn incompat_name(features: u32) -> &'static str {
    let names = [
        (incompat::COMPRESSION, "compression"),
        (incompat::JOURNAL_DEV, "external journal device"),
        (incompat::META_BG, "meta_bg"),
        (incompat::MMP, "mmp"),
        (incompat::EA_INODE, "ea_inode"),
        (incompat::DIRDATA, "dirdata"),
        (incompat::INLINE_DATA, "inline_data"),
        (incompat::ENCRYPT, "encrypt"),
        (incompat::CASEFOLD, "casefold"),
    ];
    names
        .iter()
        .find(|(feature, _)| features & feature != 0)
        .map_or("an unknown incompatible feature", |(_, name)| name)
}
