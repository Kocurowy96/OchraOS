// SPDX-License-Identifier: GPL-2.0-only

//! Memory that devices read and write by themselves ("direct memory access").
//!
//! A driver gives a device the physical address of a frame (a command queue, a buffer for
//! data); the device then reads or writes it at any time until the command is done, without
//! the CPU. On x86 the CPU caches see these accesses, so no cache flushing is needed; but the
//! compiler does not, so the driver reads what a device wrote only after it saw (with a
//! volatile read) that the device finished, followed by an acquire fence.
//!
//! The one rule a [`DmaFrame`] adds to a [`Frame`]: it must not go back to the allocator while
//! a device may still write into it, or the device would overwrite whatever the frame is used
//! for next. A driver drops it only when the command that used it is complete; if the device
//! never answers, the driver calls [`DmaFrame::leak`] instead, and the frame is lost for good.
//! There is no IOMMU yet that could take the device's access away (`docs/security.md`).

use core::ops::{Deref, DerefMut};

use super::frames::{self, Frame, Reserve};

/// One 4 KiB frame for a device to read or write. Read and write it through [`Frame`]'s
/// methods; [`address`](Frame::address) is what the device gets.
pub struct DmaFrame {
    frame: Frame,
}

impl DmaFrame {
    /// A zeroed frame, or `None` when physical memory is exhausted. It may take the last of
    /// the reserve: writing data back to a disk is what frees memory, so it must not wait
    /// for memory itself.
    pub fn allocate() -> Option<Self> {
        let mut frame = frames::allocate_from(Reserve::All)?;
        frame.zero();
        Some(Self { frame })
    }

    /// Gives the frame up for good, because a device may still write into it.
    pub fn leak(self) {
        let _ = self.frame.into_address();
    }
}

impl Deref for DmaFrame {
    type Target = Frame;

    fn deref(&self) -> &Frame {
        &self.frame
    }
}

impl DerefMut for DmaFrame {
    fn deref_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }
}

impl core::fmt::Debug for DmaFrame {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "Dma{:?}", self.frame)
    }
}
