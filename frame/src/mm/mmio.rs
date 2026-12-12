// SPDX-License-Identifier: GPL-2.0-only

//! Device registers in memory ("memory-mapped I/O"), e.g. an NVMe controller's BAR 0.
//!
//! A device's registers look like memory at a physical address, but every read and write is
//! a message to the device: a read may return something new each time, a write may start a
//! command. So they are mapped uncached and accessed with volatile reads and writes of
//! exactly the right size, which the compiler never merges, splits or leaves out.

use super::{FRAME_SIZE, PhysAddr, paging};

/// A mapped range of device registers. Mappings are never removed (devices stay for the
/// kernel's lifetime), so this is only a view and can be shared between CPUs.
pub struct Mmio {
    /// Virtual address of the first byte.
    base: u64,
    length: u64,
    physical: PhysAddr,
}

/// Why [`Mmio::map`] refused.
#[derive(Debug, PartialEq, Eq)]
pub enum MapError {
    /// The range is empty or goes past the end of the address space.
    BadRange,
    /// The range covers RAM. Device registers are never in RAM, so the address is wrong (a
    /// broken BAR, say); mapping RAM as device memory would break the kernel's own use of it.
    Ram,
}

impl Mmio {
    /// Maps `length` bytes of device registers at `physical`.
    pub fn map(physical: PhysAddr, length: u64) -> Result<Self, MapError> {
        let end = physical
            .0
            .checked_add(length)
            .filter(|_| length > 0)
            .ok_or(MapError::BadRange)?;
        if paging::overlaps_direct_map(physical.0, end) {
            return Err(MapError::Ram);
        }
        let first_page = physical.0 / FRAME_SIZE * FRAME_SIZE;
        let pages = end.div_ceil(FRAME_SIZE) - first_page / FRAME_SIZE;
        let virt = paging::map_device(PhysAddr(first_page), pages);
        Ok(Self {
            base: virt + (physical.0 - first_page),
            length,
            physical,
        })
    }

    pub fn physical(&self) -> PhysAddr {
        self.physical
    }

    pub fn length(&self) -> u64 {
        self.length
    }

    /// Reads the 32-bit register at byte `offset`. Panics if it is outside the range or not
    /// aligned to 4 bytes.
    pub fn read_u32(&self, offset: u64) -> u32 {
        let pointer = self.register::<u32>(offset);
        // SAFETY: `register` checked that the 4 bytes are inside the mapped range and
        // aligned; the mapping is uncached device memory that stays mapped for ever.
        unsafe { pointer.read_volatile() }
    }

    /// Writes the 32-bit register at byte `offset`. Panics as [`read_u32`](Self::read_u32).
    pub fn write_u32(&self, offset: u64, value: u32) {
        let pointer = self.register::<u32>(offset);
        // SAFETY: as in `read_u32`. The bytes are device registers, not memory Rust knows
        // about, so `&self` is enough: what a write does is up to the device.
        unsafe { pointer.write_volatile(value) }
    }

    /// Reads the 64-bit register at byte `offset`. Panics if it is outside the range or not
    /// aligned to 8 bytes.
    pub fn read_u64(&self, offset: u64) -> u64 {
        let pointer = self.register::<u64>(offset);
        // SAFETY: as in `read_u32`.
        unsafe { pointer.read_volatile() }
    }

    /// Writes the 64-bit register at byte `offset`. Panics as [`read_u64`](Self::read_u64).
    pub fn write_u64(&self, offset: u64, value: u64) {
        let pointer = self.register::<u64>(offset);
        // SAFETY: as in `write_u32`.
        unsafe { pointer.write_volatile(value) }
    }

    fn register<T>(&self, offset: u64) -> *mut T {
        let size = size_of::<T>() as u64;
        assert!(
            offset.is_multiple_of(size)
                && offset
                    .checked_add(size)
                    .is_some_and(|end| end <= self.length),
            "register at {offset:#x} ({size} bytes) is outside the {:#x} mapped bytes or unaligned",
            self.length
        );
        (self.base + offset) as *mut T
    }
}
