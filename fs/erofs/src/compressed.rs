// SPDX-License-Identifier: GPL-2.0-only

//! Compressed files: where the compressed data of a byte is (Linux: `zmap.c`), and
//! decompressing it.
//!
//! `mkfs.erofs` cuts a file into *extents*. It fits as much of the file as it can into a fixed
//! number of blocks on the disk (one, or more with `-C`), and the next extent starts where
//! that ended. So the compressed data is aligned to blocks and the extents are not: they
//! start at any byte of the file, and an index behind the inode says where. It has an entry
//! for each *cluster*, a piece of the file as long as a block:
//!
//! - *head*: an extent starts in this cluster, at this byte of it, and its data is at that
//!   block. At most one does: only the last extent of a file may be shorter than a block.
//! - *inside*: no extent starts here. The entry says how many clusters back the head is. Where
//!   compressed data can take more than one block, the first entry behind a head says how
//!   many instead (the head is one back, clearly).
//!
//! An extent ends where the next one starts, or with the file. One that LZ4 cannot make
//! smaller is stored as it is, a block of the file in a block on the disk.
//!
//! The index has two forms: a *full* one of 8 bytes an entry, and a *compact* one, whose
//! entries share a block number between 2 (4 bytes each) or 16 (2 bytes each).

use alloc::vec::Vec;

use crate::bytes::{u8_at, u16_at, u32_at};
use crate::inode::Layout;
use crate::superblock::MAX_COMPRESSED;
use crate::{Device, Error, Filesystem, Inode, lz4};

/// The longest extent, decompressed (`Z_EROFS_PCLUSTER_MAX_DSIZE`). With
/// [`MAX_COMPRESSED`], it limits the memory a read takes, whatever the image says.
const MAX_EXTENT: u64 = 12 << 20;

/// The options in the header of an index (`Z_EROFS_ADVISE_*`).
///
/// Some entries of a compact index take 2 bytes. (In a full one, Linux 6.15 gave the bit
/// another meaning, for filesystems with 48-bit block numbers.)
const TWO_BYTE_ENTRIES: u16 = 1 << 0;
/// The data of an extent may take more than one block: for the first algorithm, and for the
/// second, which a file here never has.
const LARGE: u16 = 1 << 1;
const LARGE_SECOND: u16 = 1 << 2;
const TAIL_PACKING: u16 = 1 << 3;
/// Uncompressed blocks rotated so that fragments can share them, and a tail among fragments.
const INTERLACED: u16 = 1 << 4;
const FRAGMENT: u16 = 1 << 5;

/// The kinds of entries (`Z_EROFS_LCLUSTER_TYPE_*`): the head of an extent stored as it is, of
/// a compressed one, and a cluster inside an extent.
const PLAIN: u32 = 0;
const HEAD: u32 = 1;
const INSIDE: u32 = 2;

/// In an entry behind a head: the rest is the number of blocks, not a distance.
const BLOCK_COUNT: u32 = 1 << 11;
/// In a full entry: the extent uses only a part of what its data decompresses to.
const SHARED: u16 = 1 << 15;

/// The index of one file.
struct Index {
    compact: bool,
    /// The byte of the device its first entry is at.
    start: u64,
    /// How many entries it has.
    clusters: u64,
    /// See [`TWO_BYTE_ENTRIES`].
    two_byte_entries: bool,
    /// See [`LARGE`].
    large: bool,
}

/// What the index says about one cluster.
enum Entry {
    /// An extent starts at byte `offset` of the cluster; its data starts at block `block`.
    Head {
        offset: u64,
        block: u32,
        /// Stored as it is.
        plain: bool,
    },
    /// The extent started `back` clusters before.
    Inside {
        back: u64,
        /// How many blocks its data takes, in the first entry behind a head.
        blocks: Option<u64>,
    },
}

/// Bytes of a file that were compressed together.
struct Extent {
    /// Where they are in the file.
    start: u64,
    length: u64,
    /// Where their data is on the device.
    data: u64,
    data_length: u64,
    plain: bool,
}

/// An extent of a file, decompressed.
pub struct Decompressed {
    nid: u64,
    /// The byte of the file it starts at.
    start: u64,
    bytes: Vec<u8>,
}

impl Decompressed {
    /// Its bytes from byte `offset` of inode `nid` on, if it has that one.
    pub fn bytes_from(&self, nid: u64, offset: u64) -> Option<&[u8]> {
        if nid != self.nid {
            return None;
        }
        let skip = usize::try_from(offset.checked_sub(self.start)?).ok()?;
        self.bytes.get(skip..).filter(|bytes| !bytes.is_empty())
    }

    /// The memory it takes.
    pub fn size(&self) -> usize {
        self.bytes.len()
    }
}

impl<D: Device> Filesystem<D> {
    /// Decompresses the extent of `inode`, a compressed file, that byte `offset` is in.
    pub(crate) fn decompress(&self, inode: &Inode, offset: u64) -> Result<Decompressed, Error> {
        let extent = self.extent(inode, offset)?;
        // Checked before there is memory for it: a small image cannot ask for much.
        let ratio = if extent.plain { 1 } else { lz4::MAX_RATIO };
        if extent.length > extent.data_length.saturating_mul(ratio) {
            return Err(Error::corrupted("an extent longer than its data can be"));
        }
        let mut data = zeroed(extent.data_length)?;
        self.read_at(extent.data, &mut data)?;
        let bytes = if extent.plain {
            // Shorter than the block only at the end of the file.
            data.truncate(usize::try_from(extent.length).map_err(|_| Error::NoMemory)?);
            data
        } else {
            let mut bytes = zeroed(extent.length)?;
            self.decompress_lz4(&data, &mut bytes)?;
            bytes
        };
        Ok(Decompressed {
            nid: inode.nid,
            start: extent.start,
            bytes,
        })
    }

    /// Fills `output` from `data`, whole blocks that LZ4 data does not fill up.
    fn decompress_lz4(&self, data: &[u8], output: &mut [u8]) -> Result<(), Error> {
        if !self.superblock().zeros_first {
            // The old form does not say where the data ends: with the output.
            return lz4::decompress(data, output).map(|_| ());
        }
        // LZ4 data never starts with a zero byte, so the first other one is its start. It is
        // in the first block: `mkfs.erofs` would have used fewer blocks otherwise.
        let block = self.superblock().block_size.get();
        let zeros = data.iter().take_while(|byte| **byte == 0).count();
        if zeros as u64 >= block {
            return Err(Error::corrupted("LZ4 data that is all zeros"));
        }
        let left = lz4::decompress(data.get(zeros..).unwrap_or_default(), output)?;
        if left.is_empty() {
            Ok(())
        } else {
            Err(Error::corrupted("LZ4 data longer than its extent"))
        }
    }

    /// The extent of `inode` that byte `offset` (inside the file) is in.
    fn extent(&self, inode: &Inode, offset: u64) -> Result<Extent, Error> {
        let index = self.index(inode)?;
        let block_size = self.superblock().block_size;
        let bytes = |clusters: u64| clusters.saturating_mul(block_size.get());
        let too_long = Error::Unsupported("a compressed extent larger than 12 MiB");

        // Back to the head. In the cluster of `offset` itself, an extent may start behind
        // `offset`: then it is the one before.
        let wanted = offset / block_size;
        let mut cluster = wanted;
        let (head, block, plain) = loop {
            let back = match self.entry(&index, cluster)? {
                Entry::Head {
                    offset: head,
                    block,
                    plain,
                } if cluster < wanted || head <= offset % block_size => break (head, block, plain),
                Entry::Head { .. } => 1,
                Entry::Inside { back, .. } => back,
            };
            cluster = cluster
                .checked_sub(back)
                .filter(|_| back > 0)
                .ok_or(Error::corrupted("the distance to the head of an extent"))?;
            if bytes(wanted.saturating_sub(cluster)) > MAX_EXTENT {
                return Err(too_long);
            }
        };
        let start = bytes(cluster).saturating_add(head);

        // On to the next head. The first entry on the way has the number of blocks.
        let first = cluster.saturating_add(1);
        let mut blocks = 1;
        let mut next = first;
        let end = loop {
            if next >= index.clusters {
                break inode.size;
            }
            match self.entry(&index, next)? {
                Entry::Head { offset, .. } => break bytes(next).saturating_add(offset),
                Entry::Inside { blocks: count, .. } if next == first && index.large && !plain => {
                    blocks = count
                        .filter(|count| *count > 0)
                        .ok_or(Error::corrupted("no block count behind a head"))?;
                }
                Entry::Inside { .. } => {}
            }
            next = next.saturating_add(1);
            if bytes(next).saturating_sub(start) > MAX_EXTENT.saturating_add(block_size.get()) {
                return Err(too_long);
            }
        };
        let length = end.saturating_sub(start);
        if length > MAX_EXTENT {
            return Err(too_long);
        }
        let data_length = bytes(blocks);
        if data_length > MAX_COMPRESSED {
            return Err(Error::Unsupported("compressed data of more than 1 MiB"));
        }
        Ok(Extent {
            start,
            length,
            data: self.superblock().block_start(block),
            data_length,
            plain,
        })
    }

    /// Reads the header of the index of `inode`: 8 bytes behind the inode, aligned to 8.
    fn index(&self, inode: &Inode) -> Result<Index, Error> {
        let Layout::Compressed { compact } = inode.layout else {
            return Err(Error::corrupted("no index: the file is not compressed"));
        };
        // Saturating here and below: a position that overflows is past the end of any device,
        // which reading it finds out.
        let header_start = inode.end.saturating_add(7) & !7;
        let mut header = [0; 8];
        self.read_at(header_start, &mut header)?;
        let options = u16_at(&header, 4)?;
        // The first algorithm's number, then the second's.
        let algorithms = u8_at(&header, 6)?;
        // How many times larger than a block a cluster is, as a power of two; and a bit for a
        // file that is a fragment as a whole.
        let cluster_bits = u8_at(&header, 7)?;

        if options & (FRAGMENT | INTERLACED) != 0 || cluster_bits & 0x80 != 0 {
            return Err(Error::Unsupported("packed fragments"));
        }
        if options & TAIL_PACKING != 0 {
            return Err(Error::Unsupported("a compressed tail beside the inode"));
        }
        let two_byte_entries = options & TWO_BYTE_ENTRIES != 0;
        if options & !(TWO_BYTE_ENTRIES | LARGE | LARGE_SECOND) != 0
            || (two_byte_entries && !compact)
        {
            return Err(Error::Unsupported("an unknown compression option"));
        }
        if cluster_bits != 0 {
            return Err(Error::Unsupported("clusters larger than a block"));
        }
        match algorithms & 0xf {
            0 => {}
            // The superblock lists only LZ4, or the filesystem would not be open.
            1..=3 => return Err(Error::corrupted("a compression algorithm not in use")),
            _ => return Err(Error::Unsupported("an unknown compression algorithm")),
        }
        let large = options & LARGE != 0;
        let large_second = options & LARGE_SECOND != 0;
        if (large || large_second) && !self.superblock().large_clusters {
            return Err(Error::corrupted(
                "data of several blocks without the feature",
            ));
        }
        if compact && large != large_second {
            return Err(Error::corrupted("compression options that contradict"));
        }
        // 8 unused bytes follow the header of a full index.
        let header_length = if compact { 8 } else { 16 };
        Ok(Index {
            compact,
            start: header_start.saturating_add(header_length),
            clusters: self.superblock().blocks_for(inode.size),
            two_byte_entries,
            large,
        })
    }

    /// The entry for `cluster`.
    fn entry(&self, index: &Index, cluster: u64) -> Result<Entry, Error> {
        if cluster >= index.clusters {
            return Err(Error::corrupted("a cluster past the end of the index"));
        }
        let entry = if index.compact {
            self.compact_entry(index, cluster)?
        } else {
            self.full_entry(index, cluster)?
        };
        match entry {
            Entry::Head { offset, .. } if offset >= self.superblock().block_size.get() => {
                Err(Error::corrupted("the start of an extent in its cluster"))
            }
            Entry::Inside {
                blocks: Some(_), ..
            } if !index.large => Err(Error::corrupted("a block count where all are one block")),
            entry => Ok(entry),
        }
    }

    /// A full entry: its kind, the byte an extent starts at, and either the block or the
    /// distances to the heads on both sides (the one ahead is not needed).
    fn full_entry(&self, index: &Index, cluster: u64) -> Result<Entry, Error> {
        let mut bytes = [0; 8];
        let position = index.start.saturating_add(cluster.saturating_mul(8));
        self.read_at(position, &mut bytes)?;
        let options = u16_at(&bytes, 0)?;
        let kind = u32::from(options & 3);
        if kind == INSIDE {
            return Ok(inside(u32::from(u16_at(&bytes, 4)?)));
        }
        if options & SHARED != 0 {
            return Err(Error::Unsupported("shared compressed data"));
        }
        head(kind, u32::from(u16_at(&bytes, 2)?), u32_at(&bytes, 4)?)
    }

    /// A compact entry, from its pack.
    fn compact_entry(&self, index: &Index, cluster: u64) -> Result<Entry, Error> {
        // Packs of 16 entries of 2 bytes are aligned to their 32 bytes. Those before the first
        // such place, and those left at the end, are in packs of 2 entries of 4 bytes.
        let to_boundary = index.start.wrapping_neg() % 32;
        let before = to_boundary / 4;
        let two_byte_entries = match index.clusters.checked_sub(before) {
            Some(rest) if index.two_byte_entries => rest & !15,
            _ => 0,
        };
        // Where the run of equal packs starts that has the entry, and its number in there.
        let (start, number, wide) = match cluster.checked_sub(before) {
            Some(number) if number < two_byte_entries => (to_boundary, number, true),
            Some(number) if two_byte_entries > 0 => {
                let run = two_byte_entries.saturating_mul(2);
                let number = number.saturating_sub(two_byte_entries);
                (to_boundary.saturating_add(run), number, false)
            }
            _ => (0, cluster, false),
        };
        let (pack, slot) = if wide {
            ((number / 16).saturating_mul(32), number % 16)
        } else {
            ((number / 2).saturating_mul(8), number % 2)
        };
        let position = index.start.saturating_add(start).saturating_add(pack);
        let mut pack = Pack {
            bytes: [0; 32],
            wide,
        };
        let bytes = pack.bytes.get_mut(..if wide { 32 } else { 8 });
        self.read_at(position, bytes.unwrap_or_default())?;
        pack.entry(slot as usize, index.large)
    }
}

/// The entry of a head of `kind`.
fn head(kind: u32, offset: u32, block: u32) -> Result<Entry, Error> {
    let plain = match kind {
        PLAIN => true,
        HEAD => false,
        // The head of an extent compressed with the file's second algorithm.
        _ => return Err(Error::Unsupported("a second compression algorithm")),
    };
    Ok(Entry::Head {
        offset: u64::from(offset),
        block,
        plain,
    })
}

/// The entry of a cluster inside an extent, from the distance back or the block count.
fn inside(value: u32) -> Entry {
    if value & BLOCK_COUNT != 0 {
        Entry::Inside {
            back: 1,
            blocks: Some(u64::from(value & !BLOCK_COUNT)),
        }
    } else {
        Entry::Inside {
            back: u64::from(value),
            blocks: None,
        }
    }
}

/// Compact entries that share a block number. Each has 12 bits for a value (the byte an extent
/// starts at, a distance back or a block count) and 2 for its kind, in 16 bits (2 entries in
/// 8 bytes) or 14 (16 entries in 32 bytes). The last 4 bytes are the block number.
///
/// There is no room for the block of each head. But a file's data is in consecutive blocks,
/// so it follows from the shared number and the blocks of the extents before it in the pack.
struct Pack {
    /// 32 bytes, or 8.
    bytes: [u8; 32],
    /// 16 entries in 32 bytes, not 2 in 8.
    wide: bool,
}

impl Pack {
    /// The kind and the value in `slot`.
    fn slot(&self, slot: usize) -> Result<(u32, u32), Error> {
        let width: usize = if self.wide { 14 } else { 16 };
        let bit = slot.saturating_mul(width);
        let bits = u32_at(&self.bytes, bit / 8)? >> (bit % 8);
        Ok(((bits >> 12) & 3, bits & 0xfff))
    }

    fn entry(&self, slot: usize, large: bool) -> Result<Entry, Error> {
        let (kind, value) = self.slot(slot)?;
        if kind != INSIDE {
            return head(kind, value, self.block(slot, large)?);
        }
        let is_last = slot == if self.wide { 15 } else { 1 };
        if !is_last || value & BLOCK_COUNT != 0 {
            return Ok(inside(value));
        }
        // The last entry of a pack has the distance ahead instead. The one before it knows the
        // way back.
        let back = match self.slot(slot.saturating_sub(1))? {
            (INSIDE, value) if value & BLOCK_COUNT != 0 => 2,
            (INSIDE, value) => value.saturating_add(1),
            _ => 1,
        };
        Ok(Entry::Inside {
            back: u64::from(back),
            blocks: None,
        })
    }

    /// The block of the head in `slot`: the shared number, plus the blocks of the extents whose
    /// data comes before it and is counted in this pack.
    fn block(&self, slot: usize, large: bool) -> Result<u32, Error> {
        // From the time when all data took one block: the shared number is one less.
        let mut blocks: u32 = if large { 0 } else { 1 };
        let mut at = slot;
        while let Some(before) = at.checked_sub(1) {
            let (kind, value) = self.slot(before)?;
            // How many slots before `before` to go on, and the blocks passed.
            let (skip, passed) = if kind != INSIDE {
                (0, 1)
            } else if !large {
                // To the head, which counts if it is in this pack.
                (value, 1)
            } else if value & BLOCK_COUNT != 0 {
                // Over the head: its blocks are counted here.
                (1, value & !BLOCK_COUNT)
            } else {
                // To just behind the entry with the count, which is right behind the head.
                let skip = value.checked_sub(2);
                (
                    skip.ok_or(Error::corrupted("no block count behind a head"))?,
                    0,
                )
            };
            let next = before.checked_sub(skip as usize);
            if next.is_some() || (large && passed > 0) {
                blocks = blocks.wrapping_add(passed);
            }
            let Some(next) = next else { break };
            at = next;
        }
        // Wrapping, as in Linux: the number of an entry that is never read may be anything.
        let shared = u32_at(&self.bytes, if self.wide { 28 } else { 4 })?;
        Ok(shared.wrapping_add(blocks))
    }
}

/// `length` zero bytes, or an error if there is no memory for them.
fn zeroed(length: u64) -> Result<Vec<u8>, Error> {
    let length = usize::try_from(length).map_err(|_| Error::NoMemory)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| Error::NoMemory)?;
    bytes.resize(length, 0);
    Ok(bytes)
}
