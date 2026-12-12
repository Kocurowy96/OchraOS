// SPDX-License-Identifier: GPL-2.0-only

//! Memory for one transfer between a disk and the kernel.

use alloc::vec::Vec;

use ochra_frame::mm::dma::DmaFrame;
use ochra_frame::mm::{FRAME_SIZE, PhysAddr};

use crate::errno::{EINVAL, ENOMEM, Errno};

const PAGE: usize = FRAME_SIZE as usize;

/// `length` bytes in whole frames, starting at `offset` in the first one. The frames need not
/// be next to each other in physical memory; a driver describes each page to the device
/// (NVMe: a PRP list, AHCI: a PRDT).
///
/// The buffer owns its frames. A driver that gives up on a command the device may still be
/// working on calls [`leak`](Self::leak): the frames are lost, never reused.
pub struct DmaBuffer {
    frames: Vec<DmaFrame>,
    offset: usize,
    length: usize,
}

impl DmaBuffer {
    /// A zeroed buffer. `offset` must be below a page and a multiple of 4 (devices address
    /// memory in 32-bit words), `length` must not be 0.
    pub fn new(offset: usize, length: usize) -> Result<Self, Errno> {
        if offset >= PAGE || !offset.is_multiple_of(4) || length == 0 {
            return Err(EINVAL);
        }
        let pages = (offset + length).div_ceil(PAGE);
        let frames = (0..pages)
            .map(|_| DmaFrame::allocate())
            .collect::<Option<Vec<_>>>()
            .ok_or(ENOMEM)?;
        Ok(Self {
            frames,
            offset,
            length,
        })
    }

    pub fn len(&self) -> usize {
        self.length
    }

    /// The physical address and length of each piece of bytes `start..start + length` of the
    /// buffer that lies in one page: the first piece may start inside its page, every other
    /// one starts at a page boundary. Panics if the range is outside the buffer.
    pub fn pieces(&self, start: usize, length: usize) -> impl Iterator<Item = (PhysAddr, usize)> {
        self.locate(start, length).map(|(frame, in_page, piece)| {
            let address = PhysAddr(self.frames[frame].address().0 + in_page as u64);
            (address, piece)
        })
    }

    /// Copies bytes `at..at + out.len()` of the buffer into `out`. Panics if they are
    /// outside it.
    pub fn read(&self, at: usize, out: &mut [u8]) {
        let mut done = 0;
        for (frame, in_page, piece) in self.locate(at, out.len()) {
            self.frames[frame].read_bytes(in_page, &mut out[done..done + piece]);
            done += piece;
        }
    }

    /// Copies `data` into the buffer at `at`. Panics if it does not fit.
    #[cfg_attr(
        not(feature = "selftest"),
        expect(
            dead_code,
            reason = "only the self-tests write buffers until disks are written (P3b)"
        )
    )]
    pub fn write(&mut self, at: usize, data: &[u8]) {
        let mut done = 0;
        for (frame, in_page, piece) in self.locate(at, data.len()) {
            self.frames[frame].write_bytes(in_page, &data[done..done + piece]);
            done += piece;
        }
    }

    /// Gives up the frames for good, because a device may still write into them (see the
    /// type's documentation). The buffer is empty afterwards.
    pub fn leak(&mut self) {
        for frame in self.frames.drain(..) {
            frame.leak();
        }
        self.length = 0;
    }

    /// Splits bytes `at..at + length` of the buffer at page boundaries: `(frame index, offset
    /// in the frame, length)` of each piece. Panics if the range is outside the buffer.
    fn locate(
        &self,
        at: usize,
        length: usize,
    ) -> impl Iterator<Item = (usize, usize, usize)> + use<> {
        assert!(
            at.checked_add(length).is_some_and(|end| end <= self.length),
            "bytes {at}..+{length} are outside the {}-byte buffer",
            self.length
        );
        let mut position = self.offset + at;
        let end = position + length;
        core::iter::from_fn(move || {
            if position >= end {
                return None;
            }
            let in_page = position % PAGE;
            let piece = (PAGE - in_page).min(end - position);
            let frame = position / PAGE;
            position += piece;
            Some((frame, in_page, piece))
        })
    }
}
