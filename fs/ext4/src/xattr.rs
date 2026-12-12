// SPDX-License-Identifier: GPL-2.0-only

//! Extended attributes (Linux's `fs/ext4/xattr.c`): name–value pairs beside a file's data,
//! such as `security.selinux` or ACLs.
//!
//! They live in two places: the space after the inode's extra part, and one block that the
//! inode points to (which identical files can share). Both hold a list of entries (name, and
//! where the value is) growing from the start, and the values growing from the end. The
//! name is stored without its prefix: a number says which prefix ("user.", "trusted.", …).

use alloc::vec;
use alloc::vec::Vec;

use crate::bytes::{put_u32, slice, u8_at, u16_at, u32_at};
use crate::checksum::crc32c;
use crate::filesystem::Filesystem;
use crate::inode::Inode;
use crate::{Device, Error};

const MAGIC: u32 = 0xea02_0000;
/// The block's header: magic, reference count, blocks (always 1), hash, checksum, reserved.
const BLOCK_HEADER_SIZE: usize = 32;
const BLOCK_CHECKSUM_OFFSET: usize = 16;
/// An entry without its name: name length, prefix, value offset, value inode, value size,
/// hash.
const ENTRY_SIZE: usize = 16;
/// Linux's `EXT4_XATTR_SIZE_MAX`.
const MAX_VALUE_SIZE: u32 = 1 << 24;

/// One extended attribute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xattr {
    /// Which prefix the name has (see [`Xattr::prefix`]).
    pub index: u8,
    /// The name without its prefix.
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}

impl Xattr {
    /// The prefix of the name, for the indexes Linux has (`ext4_xattr_handler_map`); the
    /// ACLs' names are the prefix alone.
    pub fn prefix(&self) -> Option<&'static str> {
        Some(match self.index {
            1 => "user.",
            2 => "system.posix_acl_access",
            3 => "system.posix_acl_default",
            4 => "trusted.",
            6 => "security.",
            7 => "system.",
            _ => return None,
        })
    }
}

impl<D: Device> Filesystem<D> {
    /// All of `inode`'s extended attributes: first those in the inode, then those in its
    /// block, each in the order of the list (as Linux lists them).
    pub fn xattrs(&self, inode: &Inode) -> Result<Vec<Xattr>, Error> {
        let mut found = Vec::new();
        parse_inode_space(&inode.xattr_space, &mut found)
            .map_err(|error| error.in_inode(inode.number))?;
        if inode.xattr_block != 0 {
            let mut block = vec![0; self.block_len()];
            self.read_block(inode.xattr_block, &mut block)?;
            self.parse_block(&block, inode.xattr_block, &mut found)
                .map_err(|error| error.in_inode(inode.number).in_block(inode.xattr_block))?;
        }
        Ok(found)
    }

    fn parse_block(&self, block: &[u8], number: u64, found: &mut Vec<Xattr>) -> Result<(), Error> {
        self.check_block(block, number)?;
        // Value offsets count from the start of the block.
        parse_entries(block, BLOCK_HEADER_SIZE, 0, found)
    }

    /// The header, and with `metadata_csum` the checksum: crc32c from the filesystem's
    /// seed over the block number, then the block with its checksum field as zeros
    /// (Linux's `ext4_xattr_block_csum`).
    fn check_block(&self, block: &[u8], number: u64) -> Result<(), Error> {
        if u32_at(block, 0)? != MAGIC || u32_at(block, 8)? != 1 {
            return Err(Error::corrupted("no xattr block header"));
        }
        if self.superblock.metadata_csum()
            && block_checksum(block, number, self.superblock.checksum_seed)?
                != u32_at(block, BLOCK_CHECKSUM_OFFSET)?
        {
            return Err(Error::bad_checksum("xattr block"));
        }
        Ok(())
    }

    /// Lets go of `inode`'s xattr block, which identical files may share: one reference
    /// fewer, and the block is freed with the last (Linux's `ext4_xattr_release_block`).
    pub(crate) fn release_xattr_block(&mut self, inode: &mut Inode) -> Result<(), Error> {
        let number = inode.xattr_block;
        let mut block = vec![0; self.block_len()];
        self.read_block(number, &mut block)?;
        self.check_block(&block, number)
            .map_err(|error| error.in_inode(inode.number).in_block(number))?;
        let references = u32_at(&block, 4)?;
        if references <= 1 {
            self.free_file_blocks(inode, number, 1)?;
        } else {
            put_u32(&mut block, 4, references.saturating_sub(1))?;
            if self.superblock.metadata_csum() {
                let crc = block_checksum(&block, number, self.superblock.checksum_seed)?;
                put_u32(&mut block, BLOCK_CHECKSUM_OFFSET, crc)?;
            }
            self.write_block(number, &block)?;
            // The block counts in each sharer's blocks.
            let sectors = self.superblock.block_bytes() / 512;
            inode.sectors = inode.sectors.saturating_sub(sectors);
        }
        inode.xattr_block = 0;
        Ok(())
    }
}

fn block_checksum(block: &[u8], number: u64, seed: u32) -> Result<u32, Error> {
    let crc = crc32c(seed, &number.to_le_bytes());
    let crc = crc32c(crc, slice(block, 0, BLOCK_CHECKSUM_OFFSET)?);
    let crc = crc32c(crc, &[0; 4]);
    let after = BLOCK_CHECKSUM_OFFSET.saturating_add(4);
    Ok(crc32c(crc, block.get(after..).unwrap_or(&[])))
}

/// The space after the inode's extra part: if it starts with the magic, a list of entries
/// whose value offsets count from the first entry.
fn parse_inode_space(space: &[u8], found: &mut Vec<Xattr>) -> Result<(), Error> {
    match u32_at(space, 0) {
        Ok(MAGIC) => parse_entries(space, 4, 4, found),
        // No magic (or no room for one): no attributes here.
        _ => Ok(()),
    }
}

/// Parses the entries starting at `first` in `area`; values are at `value_start` plus
/// their offset. Checks as Linux's `check_xattrs`: every name inside the area, and every
/// value inside it and past the end of the list.
fn parse_entries(
    area: &[u8],
    first: usize,
    value_start: usize,
    found: &mut Vec<Xattr>,
) -> Result<(), Error> {
    // First the names, up to the zero word that ends the list.
    let mut end_of_list = first;
    while u32_at(area, end_of_list)? != 0 {
        let name_length = usize::from(u8_at(area, end_of_list)?);
        let next = end_of_list
            .checked_add(entry_length(name_length))
            .ok_or(Error::corrupted("xattr name out of bounds"))?;
        if next >= area.len() {
            return Err(Error::corrupted("xattr name out of bounds"));
        }
        let name = slice(area, end_of_list.saturating_add(ENTRY_SIZE), name_length)?;
        if name.contains(&0) {
            return Err(Error::corrupted("xattr name with a zero byte"));
        }
        end_of_list = next;
    }
    let values_from = end_of_list.saturating_add(4);

    // Then the values.
    let mut entry = first;
    while entry < end_of_list {
        let name_length = usize::from(u8_at(area, entry)?);
        let index = u8_at(area, entry.saturating_add(1))?;
        let offset = usize::from(u16_at(area, entry.saturating_add(2))?);
        let value_inode = u32_at(area, entry.saturating_add(4))?;
        let size = u32_at(area, entry.saturating_add(8))?;
        if value_inode != 0 {
            return Err(Error::corrupted(
                "xattr value in an inode, which is not enabled",
            ));
        }
        if size > MAX_VALUE_SIZE {
            return Err(Error::corrupted("xattr value too large"));
        }
        let size = usize::try_from(size).map_err(|_| Error::corrupted("xattr value too large"))?;
        let value = if size == 0 {
            Vec::new()
        } else {
            let at = value_start
                .checked_add(offset)
                .ok_or(Error::corrupted("xattr value out of bounds"))?;
            // The value, padded to 4 bytes, must fit after the list and inside the area.
            let padded_end = size
                .checked_next_multiple_of(4)
                .and_then(|padded| at.checked_add(padded))
                .ok_or(Error::corrupted("xattr value out of bounds"))?;
            if at < values_from || padded_end > area.len() {
                return Err(Error::corrupted("xattr value overlaps the names"));
            }
            slice(area, at, size)?.to_vec()
        };
        let name = slice(area, entry.saturating_add(ENTRY_SIZE), name_length)?.to_vec();
        found.push(Xattr { index, name, value });
        entry = entry.saturating_add(entry_length(name_length));
    }
    Ok(())
}

/// An entry with its name, padded to 4 bytes (`EXT4_XATTR_LEN`).
fn entry_length(name_length: usize) -> usize {
    ENTRY_SIZE.saturating_add(name_length).saturating_add(3) & !3
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    /// An inode's xattr space with one entry: "user.a" = "xyz".
    fn space() -> Vec<u8> {
        let mut space = vec![0; 64];
        space[..4].copy_from_slice(&MAGIC.to_le_bytes());
        // The entry at 4: name length 1, index 1, value at 40 (from the entry), size 3.
        space[4] = 1;
        space[5] = 1;
        space[6..8].copy_from_slice(&40u16.to_le_bytes());
        space[12..16].copy_from_slice(&3u32.to_le_bytes());
        space[20] = b'a';
        space[44..47].copy_from_slice(b"xyz");
        space
    }

    #[test]
    fn inode_space_is_parsed() {
        let mut found = Vec::new();
        assert_eq!(parse_inode_space(&space(), &mut found), Ok(()));
        let expected = Xattr {
            index: 1,
            name: b"a".to_vec(),
            value: b"xyz".to_vec(),
        };
        assert_eq!(found, [expected]);
        assert_eq!(found[0].prefix(), Some("user."));
    }

    #[test]
    fn values_out_of_bounds_are_refused() {
        // Past the end of the space.
        let mut bad = space();
        bad[6..8].copy_from_slice(&60u16.to_le_bytes());
        assert!(parse_inode_space(&bad, &mut Vec::new()).is_err());
        // On top of the list of names.
        let mut bad = space();
        bad[6..8].copy_from_slice(&0u16.to_le_bytes());
        assert!(parse_inode_space(&bad, &mut Vec::new()).is_err());
        // A list that never ends.
        let mut bad = space();
        bad[4] = 200;
        assert!(parse_inode_space(&bad, &mut Vec::new()).is_err());
    }

    #[test]
    fn no_magic_means_no_attributes() {
        let mut found = Vec::new();
        assert_eq!(parse_inode_space(&[0; 8], &mut found), Ok(()));
        assert_eq!(parse_inode_space(&[], &mut found), Ok(()));
        assert!(found.is_empty());
    }
}
