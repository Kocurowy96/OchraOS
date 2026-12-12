// SPDX-License-Identifier: GPL-2.0-only

//! A mounted filesystem: the checked superblock, and reading inodes, files, symlinks and
//! the numbers `statfs` reports.

use alloc::vec;
use alloc::vec::Vec;

use crate::group::{Group, descriptor_blocks};
use crate::inode::{FileType, Inode};
use crate::map::Run;
use crate::superblock::{self, Superblock, compat, incompat};
use crate::{Device, Error};

/// The root directory's inode.
pub const ROOT: u32 = 2;
/// Linux's `EXT4_SUPER_MAGIC`, `statfs`'s `f_type`.
const MAGIC: u64 = 0xef53;
const MAX_NAME: u32 = 255;

/// What `statfs` reports, as Linux's `ext4_statfs` computes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Statfs {
    pub filesystem_type: u64,
    pub block_size: u32,
    /// Blocks for files: all of them but the fixed metadata and the journal.
    pub blocks: u64,
    pub free_blocks: u64,
    /// Free blocks an unprivileged user may take (minus those reserved for root).
    pub available_blocks: u64,
    pub files: u64,
    pub free_files: u64,
    pub name_length: u32,
    /// From the UUID, as Linux makes it.
    pub fsid: [u32; 2],
}

/// An ext2/ext3/ext4 filesystem on `D`.
pub struct Filesystem<D> {
    pub(crate) device: D,
    pub(crate) superblock: Superblock,
    statfs: Statfs,
}

impl<D: Device> Filesystem<D> {
    /// Checks the superblock, every group descriptor and the root directory (as Linux's
    /// `ext4_fill_super`).
    pub fn open(device: D) -> Result<Self, Error> {
        let superblock_end = superblock::OFFSET.saturating_add(superblock::SIZE as u64);
        if device.size() < superblock_end {
            return Err(Error::NotExt4);
        }
        let mut bytes = vec![0; superblock::SIZE];
        device.read(superblock::OFFSET, &mut bytes)?;
        let superblock = Superblock::parse(&bytes, device.size())?;
        let mut filesystem = Self {
            device,
            superblock,
            statfs: Statfs::default(),
        };
        let (free_blocks, free_inodes) = filesystem.check_groups()?;
        let root = filesystem.read_inode(ROOT)?;
        if !root.is_directory() || root.sectors == 0 || root.size == 0 {
            return Err(Error::corrupted("the root is not a directory").in_inode(ROOT));
        }
        filesystem.statfs = filesystem.compute_statfs(free_blocks, free_inodes)?;
        Ok(filesystem)
    }

    pub fn superblock(&self) -> &Superblock {
        &self.superblock
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    pub fn statfs(&self) -> Statfs {
        self.statfs
    }

    /// The root directory.
    pub fn root(&self) -> Result<Inode, Error> {
        self.read_inode(ROOT)
    }

    /// Inode `number`, as a directory entry may name it: the root, or one from the first
    /// ordinary inode on (the ones in between are the filesystem's own, such as the
    /// journal; Linux's `__ext4_iget`).
    pub fn read_inode(&self, number: u32) -> Result<Inode, Error> {
        if number != ROOT && number < self.superblock.first_inode {
            return Err(Error::corrupted("reserved inode number").in_inode(number));
        }
        let inode = self.read_any_inode(number)?;
        self.check_inode(&inode)
            .map_err(|error| error.in_inode(number))?;
        Ok(inode)
    }

    /// Reads up to `buffer.len()` bytes of `inode`'s data from byte `offset`; returns how
    /// many it read (0 at or past the end). Holes and unwritten extents read as zeros.
    pub fn read(&self, inode: &Inode, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        let available = inode.size.saturating_sub(offset);
        let length = usize::try_from(available)
            .map_or(buffer.len(), |available| available.min(buffer.len()));
        let block_bytes = self.superblock.block_bytes();
        let mut done = 0;
        while done < length {
            let position = offset.saturating_add(done as u64);
            let within = position.checked_rem(block_bytes).unwrap_or(0);
            let rest = buffer
                .get_mut(done..length)
                .ok_or(Error::corrupted("read out of range"))?;
            let run = match u32::try_from(position.checked_div(block_bytes).unwrap_or(0)) {
                Ok(logical) => self.map(inode, logical)?,
                // Beyond what any block map or extent can address: a hole.
                Err(_) => Run::Zeros { length: u32::MAX },
            };
            let (start, blocks) = match run {
                Run::Data { start, length } => (Some(start), length),
                Run::Zeros { length } => (None, length),
            };
            let run_bytes = u64::from(blocks)
                .saturating_mul(block_bytes)
                .saturating_sub(within);
            let count =
                usize::try_from(run_bytes).map_or(rest.len(), |bytes| bytes.min(rest.len()));
            let piece = rest
                .get_mut(..count)
                .ok_or(Error::corrupted("read out of range"))?;
            match start {
                Some(start) => {
                    let at = start.saturating_mul(block_bytes).saturating_add(within);
                    self.read_bytes(at, piece)?;
                }
                None => piece.fill(0),
            }
            done = done.saturating_add(count.max(1));
        }
        Ok(length)
    }

    /// Where a symlink points. A short target is kept in the inode itself ("fast"
    /// symlink); a longer one in the first data block, read up to its first zero byte, as
    /// Linux's `ext4_get_link` and `readlink` do.
    pub fn read_link(&self, inode: &Inode) -> Result<Vec<u8>, Error> {
        if inode.file_type != FileType::Symlink {
            return Err(Error::corrupted("not a symlink").in_inode(inode.number));
        }
        if self.is_fast_symlink(inode) {
            let length = usize::try_from(inode.size).unwrap_or(usize::MAX);
            return Ok(inode.block.get(..length).unwrap_or(&[]).to_vec());
        }
        let mut block = vec![0; self.block_len()];
        match self.map(inode, 0)? {
            Run::Data { start, .. } => self.read_block(start, &mut block)?,
            Run::Zeros { .. } => {
                return Err(Error::corrupted("symlink without a block").in_inode(inode.number));
            }
        }
        // Linux ends the target at the block's last byte at the latest.
        let limit = self.block_len().saturating_sub(1);
        let length = usize::try_from(inode.size).map_or(limit, |size| size.min(limit));
        let target = block.get(..length).unwrap_or(&[]);
        let end = target
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(target.len());
        Ok(target.get(..end).unwrap_or(&[]).to_vec())
    }

    /// Any inode, including the filesystem's own (`EXT4_IGET_SPECIAL`).
    fn read_any_inode(&self, number: u32) -> Result<Inode, Error> {
        if number == 0 || number > self.superblock.inodes_count {
            return Err(Error::corrupted("inode number out of range").in_inode(number));
        }
        let index = number.saturating_sub(1);
        // The superblock checks that there is at least one inode per group.
        let per_group = self.superblock.inodes_per_group;
        let group = self.group(index.checked_div(per_group).unwrap_or(0))?;
        let within = index.checked_rem(per_group).unwrap_or(0);
        let offset = group
            .inode_table
            .saturating_mul(self.superblock.block_bytes())
            .saturating_add(
                u64::from(within).saturating_mul(u64::from(self.superblock.inode_size)),
            );
        let mut bytes = vec![0; usize::try_from(self.superblock.inode_size).unwrap_or(0)];
        self.read_bytes(offset, &mut bytes)?;
        Inode::parse(&bytes, number, &self.superblock)
    }

    /// What `ext4_iget` checks beyond the inode itself: the xattr block inside the
    /// filesystem, the root of the extent tree or the block map, and a fast symlink's
    /// length.
    fn check_inode(&self, inode: &Inode) -> Result<(), Error> {
        if inode.xattr_block != 0 {
            self.check_data_blocks(inode.xattr_block, 1)?;
        }
        let fast_symlink = self.is_fast_symlink(inode);
        if fast_symlink {
            let length = usize::try_from(inode.size).unwrap_or(usize::MAX);
            // A length of 1–59 bytes, with no zero byte before the end and one right after.
            let fits = length > 0 && length < crate::inode::BLOCK_SIZE;
            let terminated = inode.block.iter().position(|byte| *byte == 0) == Some(length);
            if !fits || !terminated {
                return Err(Error::corrupted("wrong fast symlink length"));
            }
            return Ok(());
        }
        let has_blocks = matches!(
            inode.file_type,
            FileType::Regular | FileType::Directory | FileType::Symlink
        );
        if !has_blocks {
            return Ok(());
        }
        if inode.uses_extents() {
            self.check_extent_root(inode)
        } else {
            // Every block number in the map must be inside the filesystem.
            for word in inode.block.as_chunks::<4>().0 {
                let block = u64::from(u32::from_le_bytes(*word));
                if block != 0 {
                    self.check_data_blocks(block, 1)?;
                }
            }
            Ok(())
        }
    }

    /// Linux's `ext4_inode_is_fast_symlink`: a symlink with no blocks of its own (not
    /// counting its xattr block).
    fn is_fast_symlink(&self, inode: &Inode) -> bool {
        let xattr_sectors = if inode.xattr_block != 0 {
            self.superblock.block_bytes() / 512
        } else {
            0
        };
        inode.file_type == FileType::Symlink && inode.sectors.checked_sub(xattr_sectors) == Some(0)
    }

    /// Group descriptor `number`, checked.
    pub(crate) fn group(&self, number: u32) -> Result<Group, Error> {
        if number >= self.superblock.groups {
            return Err(Error::corrupted("group number out of range"));
        }
        let size = self.superblock.descriptor_size;
        let offset = self
            .descriptors_start()
            .saturating_add(u64::from(number).saturating_mul(u64::from(size)));
        let mut bytes = vec![0; usize::try_from(size).unwrap_or(0)];
        self.read_bytes(offset, &mut bytes)?;
        Group::parse(&bytes, number, &self.superblock)
    }

    /// Checks every group descriptor; returns the free blocks and inodes they count.
    fn check_groups(&self) -> Result<(u64, u64), Error> {
        let end = u64::from(self.superblock.first_data_block)
            .saturating_add(1)
            .saturating_add(descriptor_blocks(&self.superblock));
        if end > self.superblock.blocks_count {
            return Err(Error::corrupted("group descriptors past the end"));
        }
        let (mut free_blocks, mut free_inodes) = (0u64, 0u64);
        for number in 0..self.superblock.groups {
            let group = self.group(number)?;
            free_blocks = free_blocks.saturating_add(u64::from(group.free_blocks));
            free_inodes = free_inodes.saturating_add(u64::from(group.free_inodes));
        }
        Ok((free_blocks, free_inodes))
    }

    /// Linux's `ext4_statfs`, with the overhead from `ext4_calculate_overhead`: the blocks
    /// before the first group, in each group its superblock backup, descriptors, reserved
    /// descriptor blocks, bitmaps and inode table, and the journal.
    fn compute_statfs(&self, free_blocks: u64, free_inodes: u64) -> Result<Statfs, Error> {
        let sb = &self.superblock;
        let descriptors = descriptor_blocks(sb);
        let mut overhead = u64::from(sb.first_data_block);
        for group in 0..sb.groups {
            let mut blocks = u64::from(sb.inode_table_blocks()).saturating_add(2);
            if sb.group_has_superblock(group) {
                blocks = blocks
                    .saturating_add(1)
                    .saturating_add(descriptors)
                    .saturating_add(u64::from(sb.reserved_descriptor_blocks));
            }
            overhead = overhead.saturating_add(blocks);
        }
        if sb.has_compat(compat::HAS_JOURNAL) && sb.journal_inode != 0 {
            let journal = self.read_any_inode(sb.journal_inode)?;
            if journal.file_type != FileType::Regular {
                return Err(
                    Error::corrupted("the journal is not a file").in_inode(sb.journal_inode)
                );
            }
            let journal_blocks = journal.size.checked_div(sb.block_bytes()).unwrap_or(0);
            overhead = overhead.saturating_add(journal_blocks);
        }
        // Linux keeps 2% of the blocks, at most 4096, for its own use with extents
        // (`ext4_calculate_resv_clusters`).
        let reserved = if sb.has_incompat(incompat::EXTENTS) {
            (sb.blocks_count / 50).min(4096)
        } else {
            0
        };
        let kept = sb.reserved_blocks.saturating_add(reserved);
        let uuid_half = |offset: usize| {
            let mut bytes = [0; 8];
            bytes.copy_from_slice(
                sb.uuid
                    .get(offset..offset.saturating_add(8))
                    .unwrap_or(&[0; 8]),
            );
            u64::from_le_bytes(bytes)
        };
        let fsid = uuid_half(0) ^ uuid_half(8);
        Ok(Statfs {
            filesystem_type: MAGIC,
            block_size: sb.block_size,
            blocks: sb.blocks_count.saturating_sub(overhead),
            free_blocks,
            available_blocks: free_blocks.saturating_sub(kept),
            files: u64::from(sb.inodes_count),
            free_files: free_inodes,
            name_length: MAX_NAME,
            fsid: [(fsid & 0xffff_ffff) as u32, (fsid >> 32) as u32],
        })
    }

    /// The descriptors start in the block after the superblock's.
    fn descriptors_start(&self) -> u64 {
        u64::from(self.superblock.first_data_block)
            .saturating_add(1)
            .saturating_mul(self.superblock.block_bytes())
    }

    pub(crate) fn block_len(&self) -> usize {
        usize::try_from(self.superblock.block_size).unwrap_or(0)
    }

    /// Reads filesystem block `block` into `buffer` (one block long).
    pub(crate) fn read_block(&self, block: u64, buffer: &mut [u8]) -> Result<(), Error> {
        let offset = block.saturating_mul(self.superblock.block_bytes());
        self.read_bytes(offset, buffer)
            .map_err(|error| error.in_block(block))
    }

    /// Reads bytes of the filesystem; they must be inside its blocks.
    pub(crate) fn read_bytes(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        let end = offset.checked_add(buffer.len() as u64);
        let size = self
            .superblock
            .blocks_count
            .saturating_mul(self.superblock.block_bytes());
        if !end.is_some_and(|end| end <= size) {
            return Err(Error::corrupted("read past the end of the filesystem"));
        }
        self.device.read(offset, buffer)
    }
}
