// SPDX-License-Identifier: GPL-2.0-only

//! Where the bytes of a file are, and reading them (Linux: `erofs_map_blocks`).

use crate::bytes::u32_at;
use crate::inode::{HOLE, Layout};
use crate::{Device, Error, FileType, Filesystem, Inode};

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
            let extent = self
                .map(inode, position)
                .map_err(|error| error.in_inode(inode.nid))?;
            let count =
                usize::try_from(extent.length).map_or(rest.len(), |length| length.min(rest.len()));
            let (piece, after) = rest
                .split_at_mut_checked(count)
                .ok_or(Error::corrupted("extent length"))?;
            match extent.start {
                Some(start) => self.read_at(start, piece)?,
                None => piece.fill(0),
            }
            rest = after;
            position = position.saturating_add(count as u64);
        }
        Ok(wanted)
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
