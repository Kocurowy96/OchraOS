// SPDX-License-Identifier: GPL-2.0-only

//! The superblock: 128 bytes at byte 1024 (Linux: `struct erofs_super_block` in
//! `fs/erofs/erofs_fs.h`). The first 1024 bytes are left free for a boot sector.

use alloc::vec;
use core::num::NonZeroU64;

use crate::bytes::{array_at, u8_at, u16_at, u32_at, u64_at};
use crate::checksum::crc32c;
use crate::{Device, Error};

const OFFSET: u64 = 1024;
const SIZE: usize = 128;
const MAGIC: u32 = 0xe0f5_e1e2;

/// Compatible features: a driver that does not know one may still read the filesystem.
const COMPAT_CHECKSUM: u32 = 1 << 0;

/// Incompatible features: a driver that does not know one must not mount the filesystem.
///
/// This one is about where LZ4 data stands in its blocks. `mkfs.erofs` before 1.8 sets it on
/// every image, compressed or not, so it does not mean that any file is compressed: the
/// inodes say that, each for itself.
const LZ4_ZERO_PADDING: u32 = 1 << 0;
/// Compression settings, and clusters larger than a block (one bit for both).
const COMPRESSION_CONFIGS: u32 = 1 << 1;
const CHUNKED_FILES: u32 = 1 << 2;
/// More devices, or a second compression head (one bit for both).
const DEVICE_TABLE: u32 = 1 << 3;
const TAIL_PACKING: u32 = 1 << 4;
/// Tails of several files packed together, or shared data (one bit for both).
const FRAGMENTS: u32 = 1 << 5;
/// Long prefixes of xattr names. Only a reader of xattrs meets them, and this crate steps
/// over xattrs without reading them.
const XATTR_PREFIXES: u32 = 1 << 6;
/// Block numbers of 48 bits, and the metadata itself in a (compressed) file: Linux 6.15 on.
const WIDE_ADDRESSES: u32 = 1 << 7;
const METADATA_BOX: u32 = 1 << 8;

/// The features this crate reads.
const SUPPORTED: u32 = LZ4_ZERO_PADDING | CHUNKED_FILES | XATTR_PREFIXES;

/// The features Linux reads and this crate does not, with what to say about them.
const REFUSED: [(u32, &str); 6] = [
    (COMPRESSION_CONFIGS, "compressed files"),
    (DEVICE_TABLE, "more than one device"),
    (TAIL_PACKING, "compressed tails beside the inode"),
    (FRAGMENTS, "packed fragments or shared data"),
    (WIDE_ADDRESSES, "48-bit block numbers"),
    (METADATA_BOX, "a metadata box"),
];

/// A time as EROFS stores it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Time {
    /// Since 1970; may be negative.
    pub seconds: i64,
    pub nanoseconds: u32,
}

/// What the rest of the crate needs from the superblock.
#[derive(Clone, Debug)]
pub struct Superblock {
    /// 512, 1024, 2048 or 4096.
    pub block_size: NonZeroU64,
    /// The size of the filesystem in blocks, and its inodes: what `statfs` reports.
    pub blocks: u32,
    pub inodes: u64,
    /// The nid of the root directory.
    pub root: u64,
    pub uuid: [u8; 16],
    /// The volume label, filled up with zero bytes.
    pub label: [u8; 16],
    /// The time of every inode in the compact form, which has no room for its own.
    pub time: Time,
    /// The first block of the metadata area, which nids count from.
    pub(crate) metadata: u32,
}

impl Superblock {
    /// Reads and checks the superblock, in the order Linux checks it.
    pub(crate) fn read(device: &impl Device) -> Result<Self, Error> {
        if device.size() < OFFSET.saturating_add(SIZE as u64) {
            return Err(Error::NotErofs);
        }
        let mut bytes = [0; SIZE];
        device.read(OFFSET, &mut bytes)?;
        if u32_at(&bytes, 0)? != MAGIC {
            return Err(Error::NotErofs);
        }
        // Linux reads block sizes from 512 bytes to a page.
        let block_size = match u8_at(&bytes, 12)? {
            bits @ 9..=12 => 1u64 << bits,
            _ => return Err(Error::Invalid("a block size other than 512 to 4096 bytes")),
        };
        let block_size = NonZeroU64::new(block_size).ok_or(Error::corrupted("block size"))?;
        if u8_at(&bytes, 90)? != 0 {
            return Err(Error::Invalid("directory blocks larger than a block"));
        }
        if u32_at(&bytes, 8)? & COMPAT_CHECKSUM != 0 {
            verify_checksum(device, block_size.get(), u32_at(&bytes, 4)?)?;
        }

        let features = u32_at(&bytes, 80)?;
        let known = REFUSED.iter().fold(SUPPORTED, |all, (bit, _)| all | bit);
        if features & !known != 0 {
            return Err(Error::UnknownFeatures(features & !known));
        }
        if let Some((_, what)) = REFUSED.iter().find(|(bit, _)| features & bit != 0) {
            return Err(Error::Unsupported(what));
        }
        // The superblock can be longer, in 16-byte steps; Linux wants all of it in the page
        // it starts in.
        let extra = u64::from(u8_at(&bytes, 13)?).saturating_mul(16);
        if extra.saturating_add(SIZE as u64) > 4096 - OFFSET {
            return Err(Error::Invalid("a superblock longer than a page"));
        }

        Ok(Self {
            block_size,
            blocks: u32_at(&bytes, 36)?,
            inodes: u64_at(&bytes, 16)?,
            root: u64::from(u16_at(&bytes, 14)?),
            uuid: array_at(&bytes, 48)?,
            label: array_at(&bytes, 64)?,
            time: Time {
                seconds: u64_at(&bytes, 24)?.cast_signed(),
                nanoseconds: u32_at(&bytes, 32)?,
            },
            metadata: u32_at(&bytes, 40)?,
        })
    }

    /// The byte where block `number` starts. Cannot overflow: a 32-bit block number and
    /// blocks of at most 4096 bytes.
    pub(crate) fn block_start(&self, number: u32) -> u64 {
        u64::from(number).saturating_mul(self.block_size.get())
    }

    /// How many blocks `size` bytes take.
    pub(crate) fn blocks_for(&self, size: u64) -> u64 {
        let whole = size / self.block_size;
        whole.saturating_add(u64::from(size % self.block_size != 0))
    }
}

/// The checksum covers the superblock's block from byte 1024 on (with 512-byte and 1 KiB
/// blocks, the whole block that starts there), with the checksum's own field as zero.
fn verify_checksum(device: &impl Device, block_size: u64, expected: u32) -> Result<(), Error> {
    let length = if block_size > OFFSET {
        block_size.saturating_sub(OFFSET)
    } else {
        block_size
    };
    if device.size() < OFFSET.saturating_add(length) {
        return Err(Error::PastTheEnd(device.size()));
    }
    let mut bytes = vec![0; usize::try_from(length).map_err(|_| Error::BadChecksum)?];
    device.read(OFFSET, &mut bytes)?;
    if let Some(field) = bytes.get_mut(4..8) {
        field.fill(0);
    }
    if crc32c(!0, &bytes) == expected {
        Ok(())
    } else {
        Err(Error::BadChecksum)
    }
}
