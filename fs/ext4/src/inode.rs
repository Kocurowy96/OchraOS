// SPDX-License-Identifier: GPL-2.0-only

//! Inodes (`struct ext4_inode`): 128 bytes from ext2, plus an "extra" part in larger inodes
//! (ext4: 256 bytes by default) with nanoseconds, the creation time and the upper half of
//! the checksum. Whatever space is left after the extra part holds extended attributes.

use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::bytes::{halves, join, put, put_u16, put_u32, slice, u16_at, u32_at};
use crate::checksum::crc32c;
use crate::superblock::{Superblock, incompat, ro_compat};

/// The size of an ext2 inode, and where the extra part starts.
pub const BASE_SIZE: usize = 128;
/// `i_block`: 60 bytes holding the extent tree's root, the block map, or a short symlink.
pub const BLOCK_OFFSET: usize = 40;
pub const BLOCK_SIZE: usize = 60;
/// The extra part new inodes get: everything Linux's `struct ext4_inode` has past the
/// first 128 bytes, up to and including the project ID.
const NEW_EXTRA_SIZE: usize = 32;

/// Where the fields are (`struct ext4_inode`).
mod field {
    pub const MODE: usize = 0;
    pub const UID: usize = 2;
    pub const SIZE: usize = 4;
    pub const ACCESSED: usize = 8;
    pub const CHANGED: usize = 12;
    pub const MODIFIED: usize = 16;
    pub const DELETED: usize = 20;
    pub const GID: usize = 24;
    pub const LINKS: usize = 26;
    pub const BLOCKS: usize = 28;
    pub const FLAGS: usize = 32;
    pub const GENERATION: usize = 100;
    pub const XATTR_BLOCK: usize = 104;
    pub const SIZE_HIGH: usize = 108;
    pub const BLOCKS_HIGH: usize = 116;
    pub const XATTR_BLOCK_HIGH: usize = 118;
    pub const UID_HIGH: usize = 120;
    pub const GID_HIGH: usize = 122;
    pub const CHECKSUM_LO: usize = 0x7c;
    pub const EXTRA_SIZE: usize = 128;
    pub const CHECKSUM_HI: usize = 0x82;
    pub const CHANGED_EXTRA: usize = 132;
    pub const MODIFIED_EXTRA: usize = 136;
    pub const ACCESSED_EXTRA: usize = 140;
    pub const CREATED: usize = 144;
    pub const CREATED_EXTRA: usize = 148;
}

/// `i_flags`.
pub mod flags {
    /// A directory with a hash index (htree).
    pub const INDEX: u32 = 0x1000;
    pub const ENCRYPT: u32 = 0x800;
    /// `i_blocks` counts filesystem blocks, not 512-byte sectors.
    pub const HUGE_FILE: u32 = 0x4_0000;
    pub const EXTENTS: u32 = 0x8_0000;
    pub const EA_INODE: u32 = 0x20_0000;
    pub const INLINE_DATA: u32 = 0x1000_0000;
    /// The flags a new file takes over from its directory (Linux's `EXT4_FL_INHERITED`):
    /// secure deletion, undelete, compression, synchronous updates, no dump, no atime,
    /// journalled data, no tail merging, synchronous directories, top of a directory
    /// hierarchy, project inheritance, case folding.
    pub const INHERITED: u32 = 0x0000_0001
        | 0x0000_0002
        | 0x0000_0004
        | 0x0000_0008
        | 0x0000_0040
        | 0x0000_0080
        | 0x0000_0400
        | 0x0000_4000
        | 0x0000_8000
        | 0x0001_0000
        | 0x2000_0000
        | 0x4000_0000;
}

/// What kind of file an inode is (the type bits of `i_mode`).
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
    fn from_mode(mode: u16) -> Option<Self> {
        Some(match mode & 0o170_000 {
            0o010_000 => Self::Fifo,
            0o020_000 => Self::CharacterDevice,
            0o040_000 => Self::Directory,
            0o060_000 => Self::BlockDevice,
            0o100_000 => Self::Regular,
            0o120_000 => Self::Symlink,
            0o140_000 => Self::Socket,
            _ => return None,
        })
    }

    /// The type bits of `i_mode`.
    pub fn mode_bits(self) -> u16 {
        match self {
            Self::Fifo => 0o010_000,
            Self::CharacterDevice => 0o020_000,
            Self::Directory => 0o040_000,
            Self::BlockDevice => 0o060_000,
            Self::Regular => 0o100_000,
            Self::Symlink => 0o120_000,
            Self::Socket => 0o140_000,
        }
    }
}

/// A timestamp: seconds since 1970 (negative before) and nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Time {
    pub seconds: i64,
    pub nanoseconds: u32,
}

impl Time {
    /// The earliest and latest second an inode with an extra part can hold: 32 signed
    /// bits, extended by two more (up to the year 2446).
    const EARLIEST: i64 = i32::MIN as i64;
    const LATEST: i64 = i32::MAX as i64 + (3 << 32);

    /// A 32-bit signed seconds field, extended by an "extra" field if there is one: its
    /// lowest two bits extend the seconds past 2038, the other 30 are nanoseconds.
    fn decode(seconds: u32, extra: Option<u32>) -> Self {
        let base = i64::from(seconds as i32);
        match extra {
            None => Self {
                seconds: base,
                nanoseconds: 0,
            },
            Some(extra) => Self {
                seconds: base.saturating_add(i64::from(extra & 3) << 32),
                // 30 bits hold up to 2^30 - 1. Linux passes values from 10^9 up through
                // unchanged; OchraOS clamps them so `stat` never returns an invalid time.
                nanoseconds: (extra >> 2).min(999_999_999),
            },
        }
    }

    /// The seconds field and, if the inode has room, the extra field (Linux's
    /// `ext4_encode_extra_time`). Times out of range are clamped, as Linux clamps them to
    /// what the filesystem holds.
    fn encode(self, with_extra: bool) -> (u32, Option<u32>) {
        if !with_extra {
            let seconds = self.seconds.clamp(Self::EARLIEST, i64::from(i32::MAX));
            return ((seconds & 0xffff_ffff) as u32, None);
        }
        let seconds = self.seconds.clamp(Self::EARLIEST, Self::LATEST);
        let low = (seconds & 0xffff_ffff) as u32;
        // What the two extra bits add to the signed low 32 bits.
        let epoch = (seconds.saturating_sub(i64::from(low as i32)) >> 32) & 3;
        let extra = (epoch as u32) | (self.nanoseconds.min(999_999_999) << 2);
        (low, Some(extra))
    }
}

/// One inode, checked.
#[derive(Clone, Debug)]
pub struct Inode {
    pub number: u32,
    pub file_type: FileType,
    /// The permission bits and the set-user-ID, set-group-ID and sticky bits.
    pub permissions: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub links: u16,
    pub accessed: Time,
    pub modified: Time,
    pub changed: Time,
    pub created: Option<Time>,
    pub flags: u32,
    pub generation: u32,
    /// `i_blocks` in 512-byte sectors.
    pub sectors: u64,
    /// The block holding further extended attributes, or 0.
    pub xattr_block: u64,
    /// For a device node: its number, as Linux encodes it in `st_rdev`.
    pub device: u64,
    pub(crate) block: [u8; BLOCK_SIZE],
    /// The bytes after the extra part, where extended attributes can be.
    pub(crate) xattr_space: Vec<u8>,
    /// Where this inode's checksums (its own, its extent blocks', its directory blocks')
    /// start: crc32c of the filesystem's seed, the inode number and the generation.
    pub(crate) checksum_seed: u32,
    /// `i_dtime`: when it was deleted (only set on a free inode).
    pub(crate) deleted: u32,
    /// The inode as read, so fields the driver does not know are written back unchanged.
    raw: Vec<u8>,
}

impl Inode {
    /// Parses and checks inode `number` from its bytes (`superblock.inode_size` of them).
    pub fn parse(bytes: &[u8], number: u32, superblock: &Superblock) -> Result<Self, Error> {
        Self::parse_inner(bytes, number, superblock, false).map_err(|error| error.in_inode(number))
    }

    /// Like [`parse`](Self::parse), but an inode with no links is fine too: a file that is
    /// still open after its last name went.
    pub(crate) fn parse_unlinked(
        bytes: &[u8],
        number: u32,
        superblock: &Superblock,
    ) -> Result<Self, Error> {
        Self::parse_inner(bytes, number, superblock, true).map_err(|error| error.in_inode(number))
    }

    fn parse_inner(
        bytes: &[u8],
        number: u32,
        superblock: &Superblock,
        allow_unlinked: bool,
    ) -> Result<Self, Error> {
        let size = usize::try_from(superblock.inode_size).unwrap_or(usize::MAX);
        let bytes = slice(bytes, 0, size)?;
        let extra_size = extra_size(bytes)?;
        // A field of the extra part is there if the extra part reaches past its end.
        let has_extra = |offset: usize, length: usize| {
            offset.saturating_add(length) <= BASE_SIZE.saturating_add(extra_size)
        };
        let generation = u32_at(bytes, field::GENERATION)?;
        let checksum_seed = seed(superblock, number, generation);
        if superblock.metadata_csum()
            && checksum(bytes, checksum_seed, has_extra(field::CHECKSUM_HI, 2))?
                != stored_checksum(bytes, has_extra(field::CHECKSUM_HI, 2))?
        {
            return Err(Error::bad_checksum("inode"));
        }

        let mode = u16_at(bytes, field::MODE)?;
        let links = u16_at(bytes, field::LINKS)?;
        if links == 0 && !allow_unlinked {
            return Err(Error::Stale(number));
        }
        let file_type = FileType::from_mode(mode).ok_or(Error::corrupted("unknown file type"))?;
        let flags = u32_at(bytes, field::FLAGS)?;
        if flags & flags::INLINE_DATA != 0 {
            return Err(Error::corrupted("inline data, which is not enabled"));
        }
        if flags & (flags::ENCRYPT | flags::EA_INODE) != 0 {
            return Err(Error::corrupted(
                "encrypted or xattr inode, which is not enabled",
            ));
        }
        if flags & flags::EXTENTS != 0 && !superblock.has_incompat(incompat::EXTENTS) {
            return Err(Error::corrupted("extents, which are not enabled"));
        }
        // The high half of the size counts for regular files, and for the others only with
        // `largedir`; before, it held something else in directories (Linux's `ext4_isize`).
        let size_high =
            if file_type == FileType::Regular || superblock.has_incompat(incompat::LARGEDIR) {
                u32_at(bytes, field::SIZE_HIGH)?
            } else {
                0
            };
        let size_value = join(u32_at(bytes, field::SIZE)?, size_high);
        if size_value > i64::MAX as u64 {
            return Err(Error::corrupted("negative size"));
        }
        // Likewise `i_blocks`: its high bits, and counting in blocks instead of sectors,
        // need `huge_file` (`ext4_inode_blocks`).
        let mut sectors = u64::from(u32_at(bytes, field::BLOCKS)?);
        if superblock.has_ro_compat(ro_compat::HUGE_FILE) {
            sectors = join(
                u32_at(bytes, field::BLOCKS)?,
                u32::from(u16_at(bytes, field::BLOCKS_HIGH)?),
            );
            if flags & flags::HUGE_FILE != 0 {
                sectors = sectors.saturating_mul(superblock.block_bytes() / 512);
            }
        }

        let extra_time = |offset: usize| -> Result<Option<u32>, Error> {
            if has_extra(offset, 4) {
                Ok(Some(u32_at(bytes, offset)?))
            } else {
                Ok(None)
            }
        };
        let created = if has_extra(field::CREATED, 4) {
            Some(Time::decode(
                u32_at(bytes, field::CREATED)?,
                extra_time(field::CREATED_EXTRA)?,
            ))
        } else {
            None
        };
        let mut block = [0; BLOCK_SIZE];
        block.copy_from_slice(slice(bytes, BLOCK_OFFSET, BLOCK_SIZE)?);
        let device = match file_type {
            FileType::CharacterDevice | FileType::BlockDevice => device_number(&block)?,
            _ => 0,
        };
        let xattr_start = BASE_SIZE.saturating_add(extra_size);
        let xattr_space = bytes.get(xattr_start..).unwrap_or(&[]).to_vec();
        let half = |low: usize, high: usize| -> Result<u32, Error> {
            Ok(u32::from(u16_at(bytes, low)?) | (u32::from(u16_at(bytes, high)?) << 16))
        };

        Ok(Self {
            number,
            file_type,
            permissions: mode & 0o7777,
            uid: half(field::UID, field::UID_HIGH)?,
            gid: half(field::GID, field::GID_HIGH)?,
            size: size_value,
            links,
            accessed: Time::decode(
                u32_at(bytes, field::ACCESSED)?,
                extra_time(field::ACCESSED_EXTRA)?,
            ),
            changed: Time::decode(
                u32_at(bytes, field::CHANGED)?,
                extra_time(field::CHANGED_EXTRA)?,
            ),
            modified: Time::decode(
                u32_at(bytes, field::MODIFIED)?,
                extra_time(field::MODIFIED_EXTRA)?,
            ),
            created,
            flags,
            generation,
            sectors,
            xattr_block: join(
                u32_at(bytes, field::XATTR_BLOCK)?,
                u32::from(u16_at(bytes, field::XATTR_BLOCK_HIGH)?),
            ),
            device,
            block,
            xattr_space,
            checksum_seed,
            deleted: u32_at(bytes, field::DELETED)?,
            raw: bytes.to_vec(),
        })
    }

    /// A new inode of `file_type`, all zeros but what is given: no blocks, no links yet.
    /// With room for it, it gets an extra part of 32 bytes (nanoseconds, creation time,
    /// the checksum's high half), as Linux's new inodes do.
    pub(crate) fn new(
        number: u32,
        file_type: FileType,
        generation: u32,
        time: Time,
        superblock: &Superblock,
    ) -> Result<Self, Error> {
        let size = usize::try_from(superblock.inode_size).unwrap_or(usize::MAX);
        let mut raw = vec![0; size];
        let extra = size >= BASE_SIZE.saturating_add(NEW_EXTRA_SIZE);
        if extra {
            put_u16(&mut raw, field::EXTRA_SIZE, NEW_EXTRA_SIZE as u16)?;
        }
        let xattr_start = if extra {
            BASE_SIZE.saturating_add(NEW_EXTRA_SIZE)
        } else {
            BASE_SIZE.min(size)
        };
        Ok(Self {
            number,
            file_type,
            permissions: 0,
            uid: 0,
            gid: 0,
            size: 0,
            links: 0,
            accessed: time,
            modified: time,
            changed: time,
            created: extra.then_some(time),
            flags: 0,
            generation,
            sectors: 0,
            xattr_block: 0,
            device: 0,
            block: [0; BLOCK_SIZE],
            xattr_space: raw.get(xattr_start..).unwrap_or(&[]).to_vec(),
            checksum_seed: seed(superblock, number, generation),
            deleted: 0,
            raw,
        })
    }

    /// The inode's bytes with every field the driver keeps, and its checksum.
    pub(crate) fn encode(&self, superblock: &Superblock) -> Result<Vec<u8>, Error> {
        let mut bytes = self.raw.clone();
        let extra_size = extra_size(&bytes)?;
        let has_extra = |offset: usize, length: usize| {
            offset.saturating_add(length) <= BASE_SIZE.saturating_add(extra_size)
        };
        let mode = self.file_type.mode_bits() | (self.permissions & 0o7777);
        put_u16(&mut bytes, field::MODE, mode)?;
        put_u16(&mut bytes, field::UID, (self.uid & 0xffff) as u16)?;
        put_u16(&mut bytes, field::UID_HIGH, (self.uid >> 16) as u16)?;
        put_u16(&mut bytes, field::GID, (self.gid & 0xffff) as u16)?;
        put_u16(&mut bytes, field::GID_HIGH, (self.gid >> 16) as u16)?;
        // Linux writes both halves of the size for every file (`ext4_isize_set`).
        let (low, high) = halves(self.size);
        put_u32(&mut bytes, field::SIZE, low)?;
        put_u32(&mut bytes, field::SIZE_HIGH, high)?;
        put_u16(&mut bytes, field::LINKS, self.links)?;
        put_u32(&mut bytes, field::DELETED, self.deleted)?;
        put_u32(&mut bytes, field::GENERATION, self.generation)?;
        let (low, high) = halves(self.xattr_block);
        put_u32(&mut bytes, field::XATTR_BLOCK, low)?;
        put_u16(&mut bytes, field::XATTR_BLOCK_HIGH, (high & 0xffff) as u16)?;
        put(&mut bytes, BLOCK_OFFSET, &self.block)?;

        let flags = self.encode_blocks(&mut bytes, superblock)?;
        put_u32(&mut bytes, field::FLAGS, flags)?;

        let times = [
            (field::ACCESSED, field::ACCESSED_EXTRA, self.accessed),
            (field::CHANGED, field::CHANGED_EXTRA, self.changed),
            (field::MODIFIED, field::MODIFIED_EXTRA, self.modified),
        ];
        for (at, extra_at, time) in times {
            let (seconds, extra) = time.encode(has_extra(extra_at, 4));
            put_u32(&mut bytes, at, seconds)?;
            if let Some(extra) = extra {
                put_u32(&mut bytes, extra_at, extra)?;
            }
        }
        if let Some(created) = self.created
            && has_extra(field::CREATED, 4)
        {
            let (seconds, extra) = created.encode(has_extra(field::CREATED_EXTRA, 4));
            put_u32(&mut bytes, field::CREATED, seconds)?;
            if let Some(extra) = extra {
                put_u32(&mut bytes, field::CREATED_EXTRA, extra)?;
            }
        }

        if superblock.metadata_csum() {
            let has_high = has_extra(field::CHECKSUM_HI, 2);
            let crc = checksum(&bytes, self.checksum_seed, has_high)?;
            put_u16(&mut bytes, field::CHECKSUM_LO, (crc & 0xffff) as u16)?;
            if has_high {
                put_u16(&mut bytes, field::CHECKSUM_HI, (crc >> 16) as u16)?;
            }
        }
        Ok(bytes)
    }

    /// Writes `i_blocks` as Linux's `ext4_inode_blocks_set`: sectors while they fit in 32
    /// bits (or 48 with `huge_file`), filesystem blocks beyond that (with the `HUGE_FILE`
    /// flag). Returns the flags to store.
    fn encode_blocks(&self, bytes: &mut [u8], superblock: &Superblock) -> Result<u32, Error> {
        let mut flags = self.flags & !flags::HUGE_FILE;
        let huge_file = superblock.has_ro_compat(ro_compat::HUGE_FILE);
        let value = if self.sectors <= u64::from(u32::MAX) {
            self.sectors
        } else if !huge_file {
            return Err(Error::FileTooLarge);
        } else if self.sectors <= 0xffff_ffff_ffff {
            self.sectors
        } else {
            flags |= flags::HUGE_FILE;
            self.sectors
                .checked_div(superblock.block_bytes() / 512)
                .unwrap_or(self.sectors)
        };
        let (low, high) = halves(value);
        if high > 0xffff {
            return Err(Error::FileTooLarge);
        }
        put_u32(bytes, field::BLOCKS, low)?;
        // Without `huge_file` the high bits are 0 here: the value fits in 32.
        put_u16(bytes, field::BLOCKS_HIGH, high as u16)?;
        Ok(flags)
    }

    pub fn is_directory(&self) -> bool {
        self.file_type == FileType::Directory
    }

    pub fn uses_extents(&self) -> bool {
        self.flags & flags::EXTENTS != 0
    }

    pub fn has_index(&self) -> bool {
        self.flags & flags::INDEX != 0
    }

    /// The full `st_mode`: type and permission bits.
    pub fn mode(&self) -> u32 {
        u32::from(self.file_type.mode_bits()) | u32::from(self.permissions)
    }

    /// Stores a device node's number (as `st_rdev` encodes it) in `i_block`.
    pub(crate) fn set_device(&mut self, device: u64) {
        self.block = device_block(device);
        self.device = device;
    }
}

/// `i_block` of a device node, as Linux's `ext4_write_inode` fills it: the old 16-bit
/// form in the first word if the numbers fit, the newer form in the second otherwise.
fn device_block(device: u64) -> [u8; BLOCK_SIZE] {
    let major = ((device >> 8) & 0xfff) | ((device >> 32) & !0xfff);
    let minor = (device & 0xff) | ((device >> 12) & !0xff);
    let words: [u32; 2] = if major < 256 && minor < 256 {
        [((major << 8) | minor) as u32, 0]
    } else {
        let new = (minor & 0xff) | ((major & 0xfff) << 8) | ((minor & !0xff) << 12);
        [0, (new & 0xffff_ffff) as u32]
    };
    let mut block = [0; BLOCK_SIZE];
    for (chunk, word) in block.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    block
}

/// The size of the extra part, checked.
fn extra_size(bytes: &[u8]) -> Result<usize, Error> {
    if bytes.len() <= BASE_SIZE {
        return Ok(0);
    }
    let extra = usize::from(u16_at(bytes, field::EXTRA_SIZE)?);
    if extra % 4 != 0 || BASE_SIZE.saturating_add(extra) > bytes.len() {
        return Err(Error::corrupted("wrong extra inode size"));
    }
    Ok(extra)
}

/// crc32c of the filesystem's seed, the inode number and the generation.
fn seed(superblock: &Superblock, number: u32, generation: u32) -> u32 {
    let seed = crc32c(superblock.checksum_seed, &number.to_le_bytes());
    crc32c(seed, &generation.to_le_bytes())
}

/// The checksum stored in the inode: 16 bits, or 32 if the extra part holds the high half.
fn stored_checksum(bytes: &[u8], has_high: bool) -> Result<u32, Error> {
    let mut stored = u32::from(u16_at(bytes, field::CHECKSUM_LO)?);
    if has_high {
        stored |= u32::from(u16_at(bytes, field::CHECKSUM_HI)?) << 16;
    }
    Ok(stored)
}

/// The checksum: crc32c from the inode's seed over the whole inode, with the checksum fields
/// as zeros; 32 bits if the extra part has room for the high half, else its low 16 (Linux's
/// `ext4_inode_csum`).
fn checksum(bytes: &[u8], seed: u32, has_high: bool) -> Result<u32, Error> {
    let low_end = field::CHECKSUM_LO.saturating_add(2);
    let crc = crc32c(seed, slice(bytes, 0, field::CHECKSUM_LO)?);
    let crc = crc32c(crc, &[0, 0]);
    let crc = crc32c(crc, bytes.get(low_end..BASE_SIZE).unwrap_or(&[]));
    let computed = if bytes.len() > BASE_SIZE {
        let crc = crc32c(crc, bytes.get(BASE_SIZE..field::CHECKSUM_HI).unwrap_or(&[]));
        if has_high {
            let crc = crc32c(crc, &[0, 0]);
            crc32c(
                crc,
                bytes
                    .get(field::CHECKSUM_HI.saturating_add(2)..)
                    .unwrap_or(&[]),
            )
        } else {
            crc32c(crc, bytes.get(field::CHECKSUM_HI..).unwrap_or(&[]))
        }
    } else {
        crc
    };
    Ok(if has_high {
        computed
    } else {
        computed & 0xffff
    })
}

/// A device node's number from `i_block`: the old 16-bit form in the first word (major in the
/// high byte), or Linux's newer form in the second (`new_decode_dev`), returned as
/// `st_rdev` encodes it (`makedev`).
fn device_number(block: &[u8; BLOCK_SIZE]) -> Result<u64, Error> {
    let old = u32_at(block, 0)?;
    let (major, minor) = if old != 0 {
        ((old >> 8) & 0xff, old & 0xff)
    } else {
        let new = u32_at(block, 4)?;
        ((new & 0xfff00) >> 8, (new & 0xff) | ((new >> 12) & 0xfff00))
    };
    let (major, minor) = (u64::from(major), u64::from(minor));
    Ok(
        ((major & 0xfff) << 8)
            | ((major & !0xfff) << 32)
            | (minor & 0xff)
            | ((minor & !0xff) << 12),
    )
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    #[test]
    fn times_round_trip() {
        for seconds in [0, -1, 1_764_547_200, i64::from(i32::MAX) + 1, 1 << 33] {
            let time = Time {
                seconds,
                nanoseconds: 123_456_789,
            };
            let (low, extra) = time.encode(true);
            assert_eq!(Time::decode(low, extra), time, "{seconds}");
        }
        // Without an extra part: 32 signed bits, clamped.
        let late = Time {
            seconds: 1 << 33,
            nanoseconds: 5,
        };
        let (low, extra) = late.encode(false);
        assert_eq!(extra, None);
        assert_eq!(Time::decode(low, None).seconds, i64::from(i32::MAX));
    }

    #[test]
    fn device_numbers_round_trip() {
        // makedev(8, 17) (the old form) and makedev(259, 300) (the new one).
        let large = (259 << 8) | (300 & 0xff) | ((300 & !0xff) << 12);
        for device in [(8 << 8) | 17, large] {
            assert_eq!(device_number(&device_block(device)), Ok(device));
        }
        assert_eq!(&device_block(large)[..4], &[0; 4]);
    }
}
