// SPDX-License-Identifier: GPL-2.0-only

//! A mounted filesystem: the checked superblock and group descriptors, reading inodes,
//! files, symlinks and the numbers `statfs` reports, and the plumbing of writing: turning
//! writes on and off and writing the superblock, descriptors and inodes back.

use alloc::vec;
use alloc::vec::Vec;

use crate::group::{Group, descriptor_blocks};
use crate::inode::{FileType, Inode, Time};
use crate::map::Run;
use crate::superblock::{self, Superblock, compat, incompat, state};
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
    /// Every group descriptor, checked at open and kept up to date by every change (as
    /// Linux keeps them in memory).
    pub(crate) groups: Vec<Group>,
    /// Blocks `statfs` leaves out (metadata and journal), and those kept back from users.
    overhead: u64,
    kept: u64,
    /// Whether [`enable_writes`](Self::enable_writes) succeeded; nothing is written before.
    writable: bool,
    /// `s_state` as it was at the start of writing, restored by a clean finish.
    state_at_start: u16,
    /// Every block of fixed metadata (superblocks, descriptors, bitmaps, inode tables), as
    /// sorted (start, count) runs: allocation never hands one out, whatever a bitmap says.
    /// Made at the first allocation.
    pub(crate) fixed_metadata: Option<Vec<(u64, u64)>>,
    /// The last generation number handed out (see `ops.rs`).
    pub(crate) generation: u32,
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
        let state_at_start = superblock.state;
        let mut filesystem = Self {
            device,
            superblock,
            groups: Vec::new(),
            overhead: 0,
            kept: 0,
            writable: false,
            state_at_start,
            fixed_metadata: None,
            generation: 0,
        };
        // A different start on every filesystem and every write.
        filesystem.generation = crate::crc32c(!0, &filesystem.superblock.uuid)
            ^ (filesystem.superblock.write_time as u32);
        filesystem.groups = filesystem.read_groups()?;
        let root = filesystem.read_inode(ROOT)?;
        if !root.is_directory() || root.sectors == 0 || root.size == 0 {
            return Err(Error::corrupted("the root is not a directory").in_inode(ROOT));
        }
        (filesystem.overhead, filesystem.kept) = filesystem.compute_overhead()?;
        // The free counts are the groups', as Linux sums them at mount; the superblock's
        // may be behind after a crash.
        let (free_blocks, free_inodes) =
            filesystem.groups.iter().fold((0u64, 0u32), |sum, group| {
                (
                    sum.0.saturating_add(u64::from(group.free_blocks)),
                    sum.1.saturating_add(group.free_inodes),
                )
            });
        filesystem.superblock.free_blocks = free_blocks.min(filesystem.superblock.blocks_count);
        filesystem.superblock.free_inodes = free_inodes.min(filesystem.superblock.inodes_count);
        Ok(filesystem)
    }

    /// Starts writing: checks that the driver can write every feature the filesystem has,
    /// marks it "not clean" (there is no journal to replay, so until a clean
    /// [`finish_writes`](Self::finish_writes) `e2fsck` must check it, as Linux does without
    /// a journal), counts the mount and records its time.
    pub fn enable_writes(&mut self, now: Time) -> Result<(), Error> {
        self.superblock.check_writable()?;
        if self.writable {
            return Ok(());
        }
        self.state_at_start = self.superblock.state;
        self.superblock.state &= !state::VALID;
        self.superblock.mount_count = self.superblock.mount_count.saturating_add(1);
        self.superblock.mount_time = seconds(now);
        self.writable = true;
        self.write_superblock(now)
    }

    /// Whether writes are on.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Writes the superblock with the current free counts (Linux writes them when it
    /// commits, not with every change).
    pub fn sync(&mut self, now: Time) -> Result<(), Error> {
        if !self.writable {
            return Ok(());
        }
        self.write_superblock(now)
    }

    /// Ends writing: the filesystem is clean again if it was when writing started (a
    /// clean unmount), and nothing more is written.
    pub fn finish_writes(&mut self, now: Time) -> Result<(), Error> {
        if !self.writable {
            return Ok(());
        }
        self.superblock.state = self.state_at_start;
        self.write_superblock(now)?;
        self.writable = false;
        Ok(())
    }

    /// Records that the filesystem has errors, so `e2fsck` checks it (Linux's
    /// `ext4_handle_error`), and stops writing anything else.
    pub fn mark_error(&mut self, now: Time) -> Result<(), Error> {
        if !self.writable {
            return Ok(());
        }
        self.superblock.state |= state::ERROR;
        self.state_at_start |= state::ERROR;
        self.write_superblock(now)?;
        self.writable = false;
        Ok(())
    }

    pub fn superblock(&self) -> &Superblock {
        &self.superblock
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    /// What `statfs` reports now.
    pub fn statfs(&self) -> Statfs {
        let sb = &self.superblock;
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
        Statfs {
            filesystem_type: MAGIC,
            block_size: sb.block_size,
            blocks: sb.blocks_count.saturating_sub(self.overhead),
            free_blocks: sb.free_blocks,
            available_blocks: sb.free_blocks.saturating_sub(self.kept),
            files: u64::from(sb.inodes_count),
            free_files: u64::from(sb.free_inodes),
            name_length: MAX_NAME,
            fsid: [(fsid & 0xffff_ffff) as u32, (fsid >> 32) as u32],
        }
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
                Run::Zeros { length } | Run::Unwritten { length, .. } => (None, length),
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
            Run::Zeros { .. } | Run::Unwritten { .. } => {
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

    /// Inode `number` for a change: like [`read_inode`](Self::read_inode), but it may have
    /// no links left (a file still open after its last name went).
    pub fn read_inode_for_change(&self, number: u32) -> Result<Inode, Error> {
        if number != ROOT && number < self.superblock.first_inode {
            return Err(Error::corrupted("reserved inode number").in_inode(number));
        }
        let offset = self.inode_offset(number)?;
        let mut bytes = vec![0; usize::try_from(self.superblock.inode_size).unwrap_or(0)];
        self.read_bytes(offset, &mut bytes)?;
        let inode = Inode::parse_unlinked(&bytes, number, &self.superblock)?;
        self.check_inode(&inode)
            .map_err(|error| error.in_inode(number))?;
        Ok(inode)
    }

    /// Any inode, including the filesystem's own (`EXT4_IGET_SPECIAL`).
    fn read_any_inode(&self, number: u32) -> Result<Inode, Error> {
        let offset = self.inode_offset(number)?;
        let mut bytes = vec![0; usize::try_from(self.superblock.inode_size).unwrap_or(0)];
        self.read_bytes(offset, &mut bytes)?;
        Inode::parse(&bytes, number, &self.superblock)
    }

    /// Whether inode `number`'s bytes in the table are those of a free inode (no links), as
    /// they must be before the number is handed out again.
    pub(crate) fn inode_is_free(&self, number: u32) -> Result<bool, Error> {
        // An inode table that was zeroed and never used since: free (e2fsprogs, too,
        // takes an inode of zeros as valid, whatever its checksum).
        let offset = self.inode_offset(number)?;
        let mut bytes = vec![0; usize::try_from(self.superblock.inode_size).unwrap_or(0)];
        self.read_bytes(offset, &mut bytes)?;
        if bytes.iter().all(|byte| *byte == 0) {
            return Ok(true);
        }
        match Inode::parse(&bytes, number, &self.superblock) {
            Ok(_) => Ok(false),
            Err(Error::Stale(_)) => Ok(true),
            Err(other) => Err(other),
        }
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

    /// Group descriptor `number`.
    pub(crate) fn group(&self, number: u32) -> Result<&Group, Error> {
        usize::try_from(number)
            .ok()
            .and_then(|index| self.groups.get(index))
            .ok_or(Error::corrupted("group number out of range"))
    }

    /// Reads and checks every group descriptor.
    fn read_groups(&self) -> Result<Vec<Group>, Error> {
        let end = u64::from(self.superblock.first_data_block)
            .saturating_add(1)
            .saturating_add(descriptor_blocks(&self.superblock));
        if end > self.superblock.blocks_count {
            return Err(Error::corrupted("group descriptors past the end"));
        }
        // Their bytes, all at once: they are consecutive. The superblock check bounds the
        // count by the device size.
        let size = usize::try_from(self.superblock.descriptor_size).unwrap_or(0);
        let all = usize::try_from(self.superblock.groups)
            .ok()
            .and_then(|groups| groups.checked_mul(size))
            .ok_or(Error::corrupted("too many groups"))?;
        let mut bytes = vec![0; all];
        self.read_bytes(self.descriptors_start(), &mut bytes)?;
        let mut groups = Vec::new();
        for (number, descriptor) in (0..self.superblock.groups).zip(bytes.chunks_exact(size.max(1)))
        {
            groups.push(Group::parse(descriptor, number, &self.superblock)?);
        }
        Ok(groups)
    }

    /// Linux's `ext4_statfs` overhead (`ext4_calculate_overhead`): the blocks before the
    /// first group, in each group its superblock backup, descriptors, reserved descriptor
    /// blocks, bitmaps and inode table, and the journal. Also the blocks kept back from
    /// users. Returns (overhead, kept).
    fn compute_overhead(&self) -> Result<(u64, u64), Error> {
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
        Ok((overhead, sb.reserved_blocks.saturating_add(reserved)))
    }

    /// The blocks Linux keeps for metadata with extents (`s_resv_clusters`: 2%, at most
    /// 4096): data allocations leave them.
    pub(crate) fn metadata_reserve(&self) -> u64 {
        if self.superblock.has_incompat(incompat::EXTENTS) {
            (self.superblock.blocks_count / 50).min(4096)
        } else {
            0
        }
    }

    /// Writes the superblock (with `now` as the time of the last write).
    fn write_superblock(&mut self, now: Time) -> Result<(), Error> {
        self.check_writing()?;
        self.superblock.write_time = seconds(now);
        let bytes = self.superblock.encode()?;
        self.superblock.raw.clone_from(&bytes);
        self.device.write(superblock::OFFSET, &bytes)
    }

    /// Writes group descriptor `number` (with its checksum) to the primary table. Linux,
    /// too, leaves the backups as they were made.
    pub(crate) fn write_group(&mut self, number: u32) -> Result<(), Error> {
        let bytes = self.group(number)?.encode(number, &self.superblock)?;
        let offset = self.descriptors_start().saturating_add(
            u64::from(number).saturating_mul(u64::from(self.superblock.descriptor_size)),
        );
        self.write_bytes(offset, &bytes)
    }

    /// Writes `inode` (with its checksum) to the inode table.
    pub fn write_inode(&mut self, inode: &Inode) -> Result<(), Error> {
        let bytes = inode.encode(&self.superblock)?;
        let offset = self.inode_offset(inode.number)?;
        self.write_bytes(offset, &bytes)
    }

    /// Where inode `number` is in the inode table.
    fn inode_offset(&self, number: u32) -> Result<u64, Error> {
        if number == 0 || number > self.superblock.inodes_count {
            return Err(Error::corrupted("inode number out of range").in_inode(number));
        }
        let index = number.saturating_sub(1);
        // The superblock checks that there is at least one inode per group.
        let per_group = self.superblock.inodes_per_group;
        let group = self.group(index.checked_div(per_group).unwrap_or(0))?;
        let within = index.checked_rem(per_group).unwrap_or(0);
        Ok(group
            .inode_table
            .saturating_mul(self.superblock.block_bytes())
            .saturating_add(
                u64::from(within).saturating_mul(u64::from(self.superblock.inode_size)),
            ))
    }

    /// Writes filesystem block `block` (one block of `data`).
    pub(crate) fn write_block(&mut self, block: u64, data: &[u8]) -> Result<(), Error> {
        let offset = block.saturating_mul(self.superblock.block_bytes());
        self.write_bytes(offset, data)
            .map_err(|error| error.in_block(block))
    }

    /// Writes bytes of the filesystem; they must be inside its blocks, past the superblock's
    /// block (which only [`write_superblock`](Self::write_superblock) writes).
    pub(crate) fn write_bytes(&mut self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.check_writing()?;
        let end = offset.checked_add(data.len() as u64);
        let size = self
            .superblock
            .blocks_count
            .saturating_mul(self.superblock.block_bytes());
        let first = u64::from(self.superblock.first_data_block)
            .saturating_add(1)
            .saturating_mul(self.superblock.block_bytes());
        if offset < first || !end.is_some_and(|end| end <= size) {
            return Err(Error::corrupted("write outside the filesystem's blocks"));
        }
        self.device.write(offset, data)
    }

    fn check_writing(&self) -> Result<(), Error> {
        if self.writable {
            Ok(())
        } else {
            Err(Error::ReadOnly("writes are not enabled"))
        }
    }

    /// Whether `inode` is a fast symlink: its target in `i_block`.
    pub(crate) fn symlink_is_fast(&self, inode: &Inode) -> bool {
        self.is_fast_symlink(inode)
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

/// A time as the superblock's unsigned seconds (times before 1970 become 0).
fn seconds(time: Time) -> u64 {
    u64::try_from(time.seconds).unwrap_or(0)
}
