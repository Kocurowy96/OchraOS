// SPDX-License-Identifier: GPL-2.0-only

//! PCI configuration space, through ECAM.
//!
//! Every PCI function (a device has up to 8) has 4 KiB of configuration registers: who made
//! it, what it is, where its own registers are (the BARs), whether it may start DMA, and more.
//! With ECAM ("enhanced configuration access mechanism") all of them are in one range of
//! physical memory, which the ACPI MCFG table gives per PCI segment:
//!
//! ```text
//! address = base + bus << 20 | device << 15 | function << 12 | register offset
//! ```
//!
//! Each bus a driver looks at is mapped once, uncached (1 MiB: 32 devices × 8 functions ×
//! 4 KiB), and stays mapped. Walking the buses and understanding the registers is up to the
//! kernel; this module only gives checked access to them.
//!
//! What configuration writes do is up to the device: a driver can let a device start DMA
//! (bus mastering) or move its registers. Without an IOMMU a device that does DMA can reach
//! all memory (`docs/security.md`); only drivers enable it, for devices they drive.

use alloc::vec::Vec;

use spin::Once;

use crate::mm::{PhysAddr, paging};
use crate::sync::IrqMutex;

/// Bytes of configuration space per function.
pub const CONFIG_SIZE: u16 = 4096;

/// Where a function is: PCI segment (group), bus, device (0–31), function (0–7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address {
    pub segment: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl core::fmt::Display for Address {
    /// As Linux writes it: `0000:00:1f.2`.
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(
            f,
            "{:04x}:{:02x}:{:02x}.{}",
            self.segment, self.bus, self.device, self.function
        )
    }
}

/// One segment's ECAM range, from the MCFG.
pub struct Segment {
    pub group: u16,
    /// Physical address of bus 0's configuration space (even if `start_bus` is higher).
    base: u64,
    pub start_bus: u8,
    pub end_bus: u8,
    /// Virtual address of each bus's mapped configuration space; 0 = not mapped yet.
    mapped: IrqMutex<Vec<u64>>,
}

/// Why there is no PCI configuration access.
#[derive(Debug)]
pub enum Error {
    /// No valid MCFG table (no PCI Express, or the firmware does not describe it).
    NoMcfg,
}

static SEGMENTS: Once<Vec<Segment>> = Once::new();

/// Reads the segments from the ACPI MCFG table. Call once, after `acpi::init`.
pub fn init() -> Result<&'static [Segment], Error> {
    let mcfg = crate::acpi::table(b"MCFG").ok_or(Error::NoMcfg)?;
    // After the header: 8 reserved bytes, then 16 bytes per segment.
    let entries = mcfg
        .get(crate::acpi::HEADER_LENGTH + 8..)
        .ok_or(Error::NoMcfg)?;
    let segments = entries
        .as_chunks::<16>()
        .0
        .iter()
        .map(|entry| {
            let mut base = [0; 8];
            base.copy_from_slice(&entry[0..8]);
            Segment {
                base: u64::from_le_bytes(base),
                group: u16::from_le_bytes([entry[8], entry[9]]),
                start_bus: entry[10],
                end_bus: entry[11],
                mapped: IrqMutex::new(alloc::vec![0; 256]),
            }
        })
        .filter(|segment| segment.start_bus <= segment.end_bus)
        .collect();
    Ok(SEGMENTS.call_once(|| segments))
}

/// The segments [`init`] found.
pub fn segments() -> &'static [Segment] {
    SEGMENTS.get().map(Vec::as_slice).unwrap_or(&[])
}

/// Access to one function's configuration space, or `None` if no segment covers its bus,
/// the device or function number is too large, or the range the MCFG gives is RAM (a broken
/// table). The function itself may not exist: then its vendor ID reads as `0xffff`.
pub fn function(address: Address) -> Option<Function> {
    if address.device > 31 || address.function > 7 {
        return None;
    }
    let segment = segments().iter().find(|segment| {
        segment.group == address.segment
            && (segment.start_bus..=segment.end_bus).contains(&address.bus)
    })?;
    let bus = segment.map_bus(address.bus)?;
    let offset = u64::from(address.device) << 15 | u64::from(address.function) << 12;
    Some(Function {
        address,
        config: bus + offset,
    })
}

impl Segment {
    /// Maps the configuration space of `bus` (once), and returns its virtual address.
    fn map_bus(&self, bus: u8) -> Option<u64> {
        const BUS_SIZE: u64 = 1 << 20;
        let mut mapped = self.mapped.lock();
        let slot = &mut mapped[usize::from(bus)];
        if *slot == 0 {
            let start = self
                .base
                .checked_add(u64::from(bus) * BUS_SIZE)
                .filter(|start| start.checked_add(BUS_SIZE).is_some())?;
            if paging::overlaps_direct_map(start, start + BUS_SIZE) {
                return None;
            }
            *slot = paging::map_device(PhysAddr(start), BUS_SIZE / crate::mm::FRAME_SIZE);
        }
        Some(*slot)
    }
}

/// One function's configuration space (mapped, never unmapped).
#[derive(Clone, Copy, Debug)]
pub struct Function {
    address: Address,
    /// Virtual address of its 4 KiB.
    config: u64,
}

impl Function {
    pub fn address(&self) -> Address {
        self.address
    }

    pub fn read_u8(&self, offset: u16) -> u8 {
        let pointer = self.register::<u8>(offset);
        // SAFETY: `register` checked that the register is inside this function's 4 KiB, all of
        // which is mapped uncached (`map_bus`) for ever.
        unsafe { pointer.read_volatile() }
    }

    pub fn read_u16(&self, offset: u16) -> u16 {
        let pointer = self.register::<u16>(offset);
        // SAFETY: as in `read_u8`; `register` also checked the alignment.
        unsafe { pointer.read_volatile() }
    }

    pub fn read_u32(&self, offset: u16) -> u32 {
        let pointer = self.register::<u32>(offset);
        // SAFETY: as in `read_u16`.
        unsafe { pointer.read_volatile() }
    }

    pub fn write_u8(&self, offset: u16, value: u8) {
        let pointer = self.register::<u8>(offset);
        // SAFETY: as in `read_u8`. Configuration registers are not memory Rust knows about;
        // what a write does is up to the device (see the module documentation).
        unsafe { pointer.write_volatile(value) }
    }

    pub fn write_u16(&self, offset: u16, value: u16) {
        let pointer = self.register::<u16>(offset);
        // SAFETY: as in `write_u8`; `register` also checked the alignment.
        unsafe { pointer.write_volatile(value) }
    }

    pub fn write_u32(&self, offset: u16, value: u32) {
        let pointer = self.register::<u32>(offset);
        // SAFETY: as in `write_u16`.
        unsafe { pointer.write_volatile(value) }
    }

    /// Pointer to the register at `offset`. Panics if it is not inside the 4 KiB or not
    /// aligned to its size.
    fn register<T>(&self, offset: u16) -> *mut T {
        let size = size_of::<T>() as u16;
        assert!(
            offset.is_multiple_of(size) && offset < CONFIG_SIZE,
            "configuration register {offset:#x} ({size} bytes) is outside the 4 KiB or unaligned"
        );
        (self.config + u64::from(offset)) as *mut T
    }
}
