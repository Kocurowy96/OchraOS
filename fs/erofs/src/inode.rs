// SPDX-License-Identifier: GPL-2.0-only

//! Inodes (Linux: `struct erofs_inode_compact` and `struct erofs_inode_extended`).
//!
//! An inode comes in two forms. The compact one takes 32 bytes: 16-bit owners and link
//! count, a 32-bit size, and the filesystem's time instead of its own. `mkfs.erofs` uses the
//! extended one, 64 bytes, for a file that does not fit in that. Extended attributes follow
//! the inode, and after them comes what its data layout needs: the file's last bytes, or the
//! list of its chunks.

use core::num::NonZeroU64;

use crate::bytes::{u16_at, u32_at, u64_at};
use crate::{Error, Superblock, Time};

/// The slots nids count, and the size of a compact inode.
pub(crate) const SLOT: u64 = 32;
pub(crate) const COMPACT: usize = 32;
pub(crate) const EXTENDED: usize = 64;

/// `i_format`: bit 0 is the form, bits 1 to 3 the data layout, and the rest must be zero.
/// (Linux 6.15 gave bit 4 a meaning, for filesystems with 48-bit block numbers.)
const FORMAT_EXTENDED: u16 = 1;
const FORMAT_KNOWN: u16 = 0xf;

/// The chunk format: the low bits are how many times larger than a block a chunk is (as a
/// power of two), then a flag for 8-byte entries instead of 4-byte ones.
const CHUNK_BITS: u32 = 0x1f;
const CHUNK_INDEXES: u32 = 0x20;

/// A block number that stands for a hole (`EROFS_NULL_ADDR`).
pub(crate) const HOLE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    Fifo,
    CharacterDevice,
    Directory,
    BlockDevice,
    Regular,
    Symlink,
    Socket,
}

impl FileType {
    /// The type in the high bits of `st_mode`.
    fn from_mode(mode: u16) -> Option<Self> {
        Some(match mode >> 12 {
            0o01 => Self::Fifo,
            0o02 => Self::CharacterDevice,
            0o04 => Self::Directory,
            0o06 => Self::BlockDevice,
            0o10 => Self::Regular,
            0o12 => Self::Symlink,
            0o14 => Self::Socket,
            _ => return None,
        })
    }

    /// The type in a directory entry (Linux's `FT_*`).
    pub(crate) fn from_entry(kind: u8) -> Option<Self> {
        Some(match kind {
            1 => Self::Regular,
            2 => Self::Directory,
            3 => Self::CharacterDevice,
            4 => Self::BlockDevice,
            5 => Self::Fifo,
            6 => Self::Socket,
            7 => Self::Symlink,
            _ => return None,
        })
    }
}

/// Where a file's data is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// In consecutive blocks from `start` on ([`HOLE`]: nowhere, the file is all zeros).
    Plain { start: u32 },
    /// The same, but the last block's bytes are behind the inode instead.
    Inline { start: u32 },
    /// In chunks of `size` bytes, each with an entry behind the inode that says where it is.
    Chunks {
        size: NonZeroU64,
        /// 8 bytes an entry instead of 4.
        indexes: bool,
    },
    /// Compressed, with an index behind the inode that says where (`compressed.rs`).
    Compressed {
        /// Entries packed into 2 or 4 bytes instead of 8.
        compact: bool,
    },
}

/// One file, directory, link or device node.
#[derive(Clone, Debug)]
pub struct Inode {
    /// Its number: its place in the metadata area.
    pub nid: u64,
    pub file_type: FileType,
    /// Permission bits, with set-user-ID, set-group-ID and sticky.
    pub permissions: u16,
    pub uid: u32,
    pub gid: u32,
    pub links: u32,
    pub size: u64,
    /// The room its data takes, in units of 512 bytes (`st_blocks`): for a compressed file,
    /// what is on the disk.
    pub sectors: u64,
    /// The only time EROFS stores.
    pub modified: Time,
    /// For a device node: its number, encoded as in `st_rdev`.
    pub device: u64,
    pub(crate) layout: Layout,
    /// The byte behind the inode and its extended attributes.
    pub(crate) end: u64,
}

/// Whether the inode that starts with `bytes` has the extended form.
pub(crate) fn is_extended(bytes: &[u8]) -> Result<bool, Error> {
    Ok(u16_at(bytes, 0)? & FORMAT_EXTENDED != 0)
}

impl Inode {
    /// Whether its data is compressed, so that reading a part of it means decompressing more
    /// (see [`Cache`](crate::Cache)).
    pub fn is_compressed(&self) -> bool {
        matches!(self.layout, Layout::Compressed { .. })
    }

    /// The file type and permissions as `st_mode` has them.
    pub fn mode(&self) -> u32 {
        let kind = match self.file_type {
            FileType::Fifo => 0o010_000,
            FileType::CharacterDevice => 0o020_000,
            FileType::Directory => 0o040_000,
            FileType::BlockDevice => 0o060_000,
            FileType::Regular => 0o100_000,
            FileType::Symlink => 0o120_000,
            FileType::Socket => 0o140_000,
        };
        kind | u32::from(self.permissions)
    }

    /// Inode `nid`, whose [`COMPACT`] or [`EXTENDED`] bytes `bytes` are at byte `start`.
    pub(crate) fn parse(
        superblock: &Superblock,
        nid: u64,
        start: u64,
        bytes: &[u8],
    ) -> Result<Self, Error> {
        let format = u16_at(bytes, 0)?;
        if format & !FORMAT_KNOWN != 0 {
            return Err(Error::Unsupported("an unknown inode format"));
        }
        let mode = u16_at(bytes, 4)?;
        let file_type = FileType::from_mode(mode).ok_or(Error::corrupted("file type"))?;
        // Where the data is, or a device's number, depending on the type and layout.
        let place = u32_at(bytes, 16)?;

        let extended = is_extended(bytes)?;
        let (size, uid, gid, links, modified) = if extended {
            let modified = Time {
                seconds: u64_at(bytes, 32)?.cast_signed(),
                nanoseconds: u32_at(bytes, 40)?,
            };
            (
                u64_at(bytes, 8)?,
                u32_at(bytes, 24)?,
                u32_at(bytes, 28)?,
                u32_at(bytes, 44)?,
                modified,
            )
        } else {
            // Seconds after the filesystem's time (Linux 6.15 on); zero before that.
            let later = i64::from(u32_at(bytes, 12)?);
            let modified = Time {
                seconds: superblock.time.seconds.saturating_add(later),
                ..superblock.time
            };
            (
                u64::from(u32_at(bytes, 8)?),
                u32::from(u16_at(bytes, 24)?),
                u32::from(u16_at(bytes, 26)?),
                u32::from(u16_at(bytes, 6)?),
                modified,
            )
        };
        // `i_size` is signed in Linux.
        if i64::try_from(size).is_err() {
            return Err(Error::corrupted("file size"));
        }

        // Extended attributes: none, or a 12-byte header and 4 bytes for each count above 1.
        let attributes = match u16_at(bytes, 2)? {
            0 => 0,
            count => u64::from(count).saturating_mul(4).saturating_add(8),
        };
        let own = if extended { EXTENDED } else { COMPACT } as u64;
        let end = start
            .checked_add(own)
            .and_then(|end| end.checked_add(attributes))
            .ok_or(Error::corrupted("inode number"))?;

        let has_data = matches!(
            file_type,
            FileType::Regular | FileType::Directory | FileType::Symlink
        );
        let layout = match (format >> 1) & 7 {
            // Device nodes, FIFOs and sockets have no data, whatever their layout says.
            0..=4 if !has_data => Layout::Plain { start: HOLE },
            0 => Layout::Plain { start: place },
            2 => Layout::Inline { start: place },
            4 => chunks(superblock, place)?,
            1 => Layout::Compressed { compact: false },
            3 => Layout::Compressed { compact: true },
            _ => return Err(Error::Unsupported("an unknown data layout")),
        };
        let blocks = match layout {
            // For these the field counts the blocks of compressed data.
            Layout::Compressed { .. } => u64::from(place),
            _ => size.div_ceil(superblock.block_size.get()),
        };
        let sectors = blocks.saturating_mul(superblock.block_size.get() / 512);
        let is_device = matches!(file_type, FileType::CharacterDevice | FileType::BlockDevice);
        Ok(Self {
            nid,
            file_type,
            permissions: mode & 0o7777,
            uid,
            gid,
            links,
            size,
            sectors,
            modified,
            device: if is_device { u64::from(place) } else { 0 },
            layout,
            end,
        })
    }
}

/// The layout of a file in chunks, from its chunk format (the upper half is reserved).
fn chunks(superblock: &Superblock, format: u32) -> Result<Layout, Error> {
    let format = format & 0xffff;
    if format & !(CHUNK_BITS | CHUNK_INDEXES) != 0 {
        return Err(Error::Unsupported("an unknown chunk format"));
    }
    // At most 4096 << 31: far from overflowing.
    let size = superblock
        .block_size
        .get()
        .checked_shl(format & CHUNK_BITS)
        .and_then(NonZeroU64::new)
        .ok_or(Error::corrupted("chunk size"))?;
    Ok(Layout::Chunks {
        size,
        indexes: format & CHUNK_INDEXES != 0,
    })
}
