// SPDX-License-Identifier: GPL-2.0-only

//! Inodes (`struct ext4_inode`): 128 bytes from ext2, plus an "extra" part in larger inodes
//! (ext4: 256 bytes by default) with nanoseconds, the creation time and the upper half of
//! the checksum. Whatever space is left after the extra part holds extended attributes.

use alloc::vec::Vec;

use crate::Error;
use crate::bytes::{join, slice, u16_at, u32_at};
use crate::checksum::crc32c;
use crate::superblock::{Superblock, incompat, ro_compat};

/// The size of an ext2 inode, and where the extra part starts.
pub const BASE_SIZE: usize = 128;
/// `i_block`: 60 bytes holding the extent tree's root, the block map, or a short symlink.
pub const BLOCK_OFFSET: usize = 40;
pub const BLOCK_SIZE: usize = 60;
const CHECKSUM_LO: usize = 0x7c;
const CHECKSUM_HI: usize = 0x82;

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
}

/// A timestamp: seconds since 1970 (negative before) and nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Time {
    pub seconds: i64,
    pub nanoseconds: u32,
}

impl Time {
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
}

impl Inode {
    /// Parses and checks inode `number` from its bytes (`superblock.inode_size` of them).
    pub fn parse(bytes: &[u8], number: u32, superblock: &Superblock) -> Result<Self, Error> {
        Self::parse_inner(bytes, number, superblock).map_err(|error| error.in_inode(number))
    }

    fn parse_inner(bytes: &[u8], number: u32, superblock: &Superblock) -> Result<Self, Error> {
        let size = usize::try_from(superblock.inode_size).unwrap_or(usize::MAX);
        let bytes = slice(bytes, 0, size)?;
        let extra_size = if size > BASE_SIZE {
            let extra = usize::from(u16_at(bytes, BASE_SIZE)?);
            if extra % 4 != 0 || BASE_SIZE.saturating_add(extra) > size {
                return Err(Error::corrupted("wrong extra inode size"));
            }
            extra
        } else {
            0
        };
        // A field of the extra part is there if the extra part reaches past its end.
        let has_extra = |offset: usize, length: usize| {
            offset.saturating_add(length) <= BASE_SIZE.saturating_add(extra_size)
        };
        let generation = u32_at(bytes, 100)?;
        let seed = crc32c(superblock.checksum_seed, &number.to_le_bytes());
        let checksum_seed = crc32c(seed, &generation.to_le_bytes());
        if superblock.metadata_csum() {
            verify_checksum(bytes, checksum_seed, has_extra(CHECKSUM_HI, 2))?;
        }

        let mode = u16_at(bytes, 0)?;
        let links = u16_at(bytes, 26)?;
        if links == 0 {
            return Err(Error::Stale(number));
        }
        let file_type = FileType::from_mode(mode).ok_or(Error::corrupted("unknown file type"))?;
        let flags = u32_at(bytes, 32)?;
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
                u32_at(bytes, 108)?
            } else {
                0
            };
        let size_value = join(u32_at(bytes, 4)?, size_high);
        if size_value > i64::MAX as u64 {
            return Err(Error::corrupted("negative size"));
        }
        // Likewise `i_blocks`: its high bits, and counting in blocks instead of sectors,
        // need `huge_file` (`ext4_inode_blocks`).
        let mut sectors = u64::from(u32_at(bytes, 28)?);
        if superblock.has_ro_compat(ro_compat::HUGE_FILE) {
            sectors = join(u32_at(bytes, 28)?, u32::from(u16_at(bytes, 116)?));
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
        let created = if has_extra(144, 4) {
            Some(Time::decode(u32_at(bytes, 144)?, extra_time(148)?))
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

        Ok(Self {
            number,
            file_type,
            permissions: mode & 0o7777,
            uid: u32::from(u16_at(bytes, 2)?) | (u32::from(u16_at(bytes, 120)?) << 16),
            gid: u32::from(u16_at(bytes, 24)?) | (u32::from(u16_at(bytes, 122)?) << 16),
            size: size_value,
            links,
            accessed: Time::decode(u32_at(bytes, 8)?, extra_time(140)?),
            changed: Time::decode(u32_at(bytes, 12)?, extra_time(132)?),
            modified: Time::decode(u32_at(bytes, 16)?, extra_time(136)?),
            created,
            flags,
            generation,
            sectors,
            xattr_block: join(u32_at(bytes, 104)?, u32::from(u16_at(bytes, 118)?)),
            device,
            block,
            xattr_space,
            checksum_seed,
        })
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
        let kind: u32 = match self.file_type {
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
}

/// The checksum: crc32c from the inode's seed over the whole inode, with the checksum fields
/// as zeros; its low 16 bits in `i_checksum_lo`, the high ones in `i_checksum_hi` if the
/// extra part has room for it (Linux's `ext4_inode_csum`).
fn verify_checksum(bytes: &[u8], seed: u32, has_high: bool) -> Result<(), Error> {
    let low_end = CHECKSUM_LO.saturating_add(2);
    let crc = crc32c(seed, slice(bytes, 0, CHECKSUM_LO)?);
    let crc = crc32c(crc, &[0, 0]);
    let crc = crc32c(crc, bytes.get(low_end..BASE_SIZE).unwrap_or(&[]));
    let mut stored = u32::from(u16_at(bytes, CHECKSUM_LO)?);
    let computed = if bytes.len() > BASE_SIZE {
        let crc = crc32c(crc, bytes.get(BASE_SIZE..CHECKSUM_HI).unwrap_or(&[]));
        if has_high {
            stored |= u32::from(u16_at(bytes, CHECKSUM_HI)?) << 16;
            let crc = crc32c(crc, &[0, 0]);
            crc32c(
                crc,
                bytes.get(CHECKSUM_HI.saturating_add(2)..).unwrap_or(&[]),
            )
        } else {
            crc32c(crc, bytes.get(CHECKSUM_HI..).unwrap_or(&[]))
        }
    } else {
        crc
    };
    let computed = if has_high {
        computed
    } else {
        computed & 0xffff
    };
    if computed != stored {
        return Err(Error::bad_checksum("inode"));
    }
    Ok(())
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
