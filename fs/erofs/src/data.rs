// SPDX-License-Identifier: GPL-2.0-only

//! Where the bytes of a file are, and reading them (Linux: `erofs_map_blocks`).

use crate::bytes::u32_at;
use crate::inode::{HOLE, Layout};
use crate::{Cache, Device, Error, FileType, Filesystem, Inode, NoCache};

/// Consecutive bytes of a file.
struct Extent {
    /// Where they are on the device; `None` for a hole, which reads as zeros.
    start: Option<u64>,
    /// How many there are; never 0.
    length: u64,
}

impl<D: Device> Filesystem<D> {
    /// Reads from byte `offset` of `inode` into `buffer`; returns how many bytes there were,
    /// fewer than asked for only at the end of the file.
    pub fn read(&self, inode: &Inode, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        self.read_cached(inode, offset, buffer, &NoCache)
    }

    /// [`read`](Self::read) for a caller that reads a file in small pieces: `cache` keeps what
    /// a piece of a compressed file made the crate decompress.
    pub fn read_cached(
        &self,
        inode: &Inode,
        offset: u64,
        buffer: &mut [u8],
        cache: &impl Cache,
    ) -> Result<usize, Error> {
        if !matches!(
            inode.file_type,
            FileType::Regular | FileType::Directory | FileType::Symlink
        ) {
            return Ok(0);
        }
        let left = inode.size.saturating_sub(offset);
        let wanted = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
        let mut rest = buffer.get_mut(..wanted).unwrap_or_default();
        let mut position = offset;
        while !rest.is_empty() {
            let count = if inode.is_compressed() {
                self.read_compressed(inode, position, rest, cache)
            } else {
                self.read_extent(inode, position, rest)
            }
            .map_err(|error| error.in_inode(inode.nid))?;
            // Never 0: an extent has at least one byte.
            rest = rest.get_mut(count..).unwrap_or_default();
            position = position.saturating_add(count as u64);
        }
        Ok(wanted)
    }

    /// Reads from byte `offset` of a compressed file to the end of its extent, or as much as
    /// `buffer` takes; returns how much that was.
    fn read_compressed(
        &self,
        inode: &Inode,
        offset: u64,
        buffer: &mut [u8],
        cache: &impl Cache,
    ) -> Result<usize, Error> {
        let extent = cache.get(inode.nid, offset, &mut || self.decompress(inode, offset))?;
        let bytes = extent
            .bytes_from(inode.nid, offset)
            .ok_or(Error::corrupted("extent length"))?;
        let count = bytes.len().min(buffer.len());
        if let (Some(to), Some(from)) = (buffer.get_mut(..count), bytes.get(..count)) {
            to.copy_from_slice(from);
        }
        Ok(count)
    }

    /// The same for a file that is not compressed.
    fn read_extent(&self, inode: &Inode, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        let extent = self.map(inode, offset)?;
        let count =
            usize::try_from(extent.length).map_or(buffer.len(), |length| length.min(buffer.len()));
        let piece = buffer.get_mut(..count).unwrap_or_default();
        match extent.start {
            Some(start) => self.read_at(start, piece)?,
            None => piece.fill(0),
        }
        Ok(count)
    }

    /// The extent of `inode` that byte `offset` (inside the file) is in, from that byte on.
    fn map(&self, inode: &Inode, offset: u64) -> Result<Extent, Error> {
        let left = inode
            .size
            .checked_sub(offset)
            .filter(|left| *left > 0)
            .ok_or(Error::corrupted("read past the end of a file"))?;
        match inode.layout {
            Layout::Plain { start: HOLE } => Ok(Extent {
                start: None,
                length: left,
            }),
            Layout::Plain { start } => self.consecutive(start, offset, left),
            Layout::Inline { start } => {
                // The file's last block, whole or not, is the one behind the inode.
                let block = self.superblock().block_size;
                let blocks = self.superblock().blocks_for(inode.size);
                let tail = blocks.saturating_sub(1).saturating_mul(block.get());
                match tail.checked_sub(offset) {
                    Some(before) if before > 0 => self.consecutive(start, offset, before),
                    _ => {
                        let length = inode.size.saturating_sub(tail);
                        // It must not cross into the next block (Linux reads it with one).
                        if (inode.end % block).saturating_add(length) > block.get() {
                            return Err(Error::corrupted("inline data across blocks"));
                        }
                        let start = inode.end.checked_add(offset.saturating_sub(tail));
                        Ok(Extent {
                            start: Some(start.ok_or(Error::corrupted("inline data"))?),
                            length: left,
                        })
                    }
                }
            }
            Layout::Chunks { size, indexes } => {
                let inside = offset % size;
                let start = self.chunk(inode, offset / size, indexes)?;
                let length = size.get().saturating_sub(inside).min(left);
                match start {
                    HOLE => Ok(Extent {
                        start: None,
                        length,
                    }),
                    start => self.consecutive(start, inside, length),
                }
            }
            // Its bytes are nowhere on the device as they are (`compressed.rs`).
            Layout::Compressed { .. } => Err(Error::corrupted("a compressed file")),
        }
    }

    /// `length` bytes at `offset` from the start of block `block`.
    fn consecutive(&self, block: u32, offset: u64, length: u64) -> Result<Extent, Error> {
        let start = self.superblock().block_start(block).checked_add(offset);
        Ok(Extent {
            start: Some(start.ok_or(Error::corrupted("block number"))?),
            length,
        })
    }

    /// The first block of chunk `index`, from the list behind the inode, which is aligned to
    /// its entries: a block number each, or 8 bytes with the block number in the upper half
    /// (the lower half names the device, and there is only one here).
    fn chunk(&self, inode: &Inode, index: u64, indexes: bool) -> Result<u32, Error> {
        let (entry, field): (u64, u64) = if indexes { (8, 4) } else { (4, 0) };
        let mask = entry.saturating_sub(1);
        let position = inode
            .end
            .checked_add(mask)
            .map(|end| end & !mask)
            .and_then(|list| list.checked_add(index.checked_mul(entry)?))
            .and_then(|position| position.checked_add(field))
            .ok_or(Error::corrupted("chunk list"))?;
        let mut bytes = [0; 4];
        self.read_at(position, &mut bytes)?;
        u32_at(&bytes, 0)
    }
}
