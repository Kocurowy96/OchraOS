// SPDX-License-Identifier: GPL-2.0-only

//! Finding PCI devices: walking the buses, reading what each function is, sizing its BARs
//! and listing its capabilities. Register access is `ochra_frame::pci`'s.
//!
//! The walk starts at each segment's first bus and follows PCI-to-PCI bridges to the buses
//! behind them (the firmware has numbered them), as Linux does, so only buses that exist are
//! read and mapped.
//!
//! The first 64 bytes of every function's configuration space have the same layout ("type 0"
//! header for devices, "type 1" for bridges):
//!
//! ```text
//! 0x00 vendor ID, device ID     0x0c cache line, latency, header type (bit 7: more functions)
//! 0x04 command, status          0x10 BAR 0–5 (bridges: BAR 0–1, then bus numbers at 0x18)
//! 0x08 revision, class code     0x34 first capability
//! ```

use alloc::vec::Vec;

use alloc::format;
use alloc::string::String;

use log::{debug, info};
use ochra_frame::mm::PhysAddr;
use ochra_frame::mm::mmio::Mmio;
use ochra_frame::pci::{self, Address, Function};
use ochra_frame::sync::IrqMutex;

const VENDOR_ID: u16 = 0x00;
const DEVICE_ID: u16 = 0x02;
const COMMAND: u16 = 0x04;
const STATUS: u16 = 0x06;
const REVISION: u16 = 0x08;
const HEADER_TYPE: u16 = 0x0e;
const FIRST_BAR: u16 = 0x10;
const SECONDARY_BUS: u16 = 0x19;
const CAPABILITIES: u16 = 0x34;

/// Command register bits.
const COMMAND_IO: u16 = 1 << 0;
const COMMAND_MEMORY: u16 = 1 << 1;
const COMMAND_BUS_MASTER: u16 = 1 << 2;
const COMMAND_INTX_DISABLE: u16 = 1 << 10;
/// Status register bit: the function has a capability list.
const STATUS_CAPABILITIES: u16 = 1 << 4;

/// Capability IDs.
pub const CAPABILITY_MSI: u8 = 0x05;
pub const CAPABILITY_MSIX: u8 = 0x11;

/// One PCI function.
#[derive(Clone, Debug)]
pub struct Device {
    pub function: Function,
    pub vendor: u16,
    pub device: u16,
    /// Base class, subclass and programming interface: what kind of device it is.
    pub class: (u8, u8, u8),
    pub revision: u8,
    pub bars: [Option<Bar>; 6],
    /// `(ID, offset)` of every capability, in list order.
    pub capabilities: Vec<(u8, u8)>,
}

/// One base address register: where some of the device's own registers are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub address: u64,
    pub size: u64,
    pub kind: BarKind,
    pub prefetchable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarKind {
    Memory32,
    Memory64,
    /// I/O ports (`in`/`out`), not memory.
    Io,
}

impl Device {
    pub fn address(&self) -> Address {
        self.function.address()
    }

    /// Lets the device answer memory accesses to its BARs and do DMA, and turns its legacy
    /// interrupt line off (OchraOS uses MSI/MSI-X or polling, never INTx).
    pub fn enable_memory_and_dma(&self) {
        let command = self.function.read_u16(COMMAND);
        self.function.write_u16(
            COMMAND,
            command | COMMAND_MEMORY | COMMAND_BUS_MASTER | COMMAND_INTX_DISABLE,
        );
    }

    pub fn capability(&self, id: u8) -> Option<u8> {
        self.capabilities
            .iter()
            .find(|(capability, _)| *capability == id)
            .map(|(_, offset)| *offset)
    }

    /// The function's MSI-X table, mapped; `None` if it has no MSI-X capability.
    pub fn msix(&self) -> Option<Result<Msix, String>> {
        let capability = self.capability(CAPABILITY_MSIX)?;
        let control = self.function.read_u16(u16::from(capability) + 2);
        let entries = (control & 0x7ff) + 1;
        let location = self.function.read_u32(u16::from(capability) + 4);
        let bar = (location & 0b111) as usize;
        let offset = u64::from(location & !0b111);
        let table = self
            .bars
            .get(bar)
            .copied()
            .flatten()
            .filter(|bar| bar.kind != BarKind::Io)
            .ok_or_else(|| format!("the MSI-X table is in BAR {bar}, which is not memory"))
            .and_then(|bar| {
                let length = u64::from(entries) * 16;
                if offset.checked_add(length).is_none_or(|end| end > bar.size) {
                    return Err(String::from("the MSI-X table is outside its BAR"));
                }
                Mmio::map(PhysAddr(bar.address + offset), length)
                    .map_err(|problem| format!("cannot map the MSI-X table: {problem:?}"))
            });
        Some(table.map(|table| Msix {
            function: self.function,
            capability,
            table,
            entries,
        }))
    }

    /// Makes the function send its interrupts as MSI with one message: `vector` to the CPU
    /// with local APIC ID `apic_id`. Returns `false` if it has no MSI capability.
    ///
    /// ```text
    /// capability + 2   message control: enable (bit 0), messages wanted (1–3) and granted
    ///                  (4–6) as powers of two, 64-bit address (7), per-message masking (8)
    /// capability + 4   address (low 32 bits)
    /// capability + 8   address (high 32 bits) if 64-bit, else data (16 bits)
    /// capability + 12  data if 64-bit, else the mask bits if masking
    /// capability + 16  the mask bits if 64-bit and masking
    /// ```
    pub fn enable_msi(&self, apic_id: u32, vector: u8) -> bool {
        let Some(capability) = self.capability(CAPABILITY_MSI) else {
            return false;
        };
        let at = |offset: u16| u16::from(capability) + offset;
        let control = self.function.read_u16(at(2));
        let wide = control & MSI_64BIT != 0;
        // Off while it changes, so the device never sends half an update.
        self.function.write_u16(at(2), control & !MSI_ENABLE);
        let (address, data) = ochra_frame::arch::apic::msi_message(apic_id, vector);
        self.function.write_u32(at(4), address as u32);
        let data_at = if wide {
            self.function.write_u32(at(8), (address >> 32) as u32);
            at(12)
        } else {
            at(8)
        };
        self.function.write_u16(data_at, data as u16);
        if control & MSI_MASKING != 0 {
            // Unmask message 0, the only one.
            let mask_at = data_at + 4;
            let mask = self.function.read_u32(mask_at);
            self.function.write_u32(mask_at, mask & !1);
        }
        // One message (granted: 2^0), enabled.
        self.function
            .write_u16(at(2), (control & !MSI_MESSAGES_GRANTED) | MSI_ENABLE);
        true
    }

    /// What the class code means, for the log (only classes we meet so far).
    pub fn kind(&self) -> &'static str {
        match self.class {
            (0x01, 0x06, 0x01) => "SATA controller (AHCI)",
            (0x01, 0x08, 0x02) => "NVMe controller",
            (0x01, _, _) => "storage controller",
            (0x02, _, _) => "network controller",
            (0x03, _, _) => "display controller",
            (0x06, 0x00, _) => "host bridge",
            (0x06, 0x01, _) => "ISA bridge",
            (0x06, 0x04, _) => "PCI bridge",
            (0x06, _, _) => "bridge",
            (0x0c, 0x03, _) => "USB controller",
            (0x0c, 0x05, _) => "SMBus controller",
            _ => "device",
        }
    }
}

/// Every function [`scan`] found.
static DEVICES: IrqMutex<Vec<Device>> = IrqMutex::new(Vec::new());

/// Every function found at boot, in the order found.
#[cfg_attr(
    not(feature = "selftest"),
    expect(
        dead_code,
        reason = "only the self-tests list devices until /sys has them"
    )
)]
pub fn devices() -> Vec<Device> {
    DEVICES.lock().clone()
}

/// Walks every segment and returns every function found, in the order found. Call once, at
/// boot, before drivers use the devices (sizing a BAR turns its decoding off for a moment).
pub fn scan() -> Vec<Device> {
    let mut devices = Vec::new();
    for segment in pci::segments() {
        let mut visited = [false; 256];
        scan_bus(segment.group, segment.start_bus, &mut visited, &mut devices);
        // A multi-function host bridge at the first bus's device 0 means several host
        // bridges: function N is the one for bus N.
        let host = Address {
            segment: segment.group,
            bus: segment.start_bus,
            device: 0,
            function: 0,
        };
        if let Some(host) = pci::function(host)
            && host.read_u16(VENDOR_ID) != 0xffff
            && host.read_u8(HEADER_TYPE) & 0x80 != 0
        {
            for function in 1..8u8 {
                let bus = segment.start_bus.saturating_add(function);
                scan_bus(segment.group, bus, &mut visited, &mut devices);
            }
        }
    }
    let mut buses: Vec<(u16, u8)> = devices
        .iter()
        .map(|device| (device.address().segment, device.address().bus))
        .collect();
    buses.sort_unstable();
    buses.dedup();
    info!(
        "pci: {} functions on {} buses ({} segments in the MCFG)",
        devices.len(),
        buses.len(),
        pci::segments().len()
    );
    DEVICES.lock().clone_from(&devices);
    devices
}

fn scan_bus(segment: u16, bus: u8, visited: &mut [bool; 256], devices: &mut Vec<Device>) {
    if core::mem::replace(&mut visited[usize::from(bus)], true) {
        return;
    }
    for device in 0..32 {
        let first = Address {
            segment,
            bus,
            device,
            function: 0,
        };
        let Some(function_0) = pci::function(first) else {
            // The bus is outside the segment (or its ECAM range is broken): nothing here.
            return;
        };
        if function_0.read_u16(VENDOR_ID) == 0xffff {
            continue;
        }
        let functions = if function_0.read_u8(HEADER_TYPE) & 0x80 != 0 {
            8
        } else {
            1
        };
        for number in 0..functions {
            let address = Address {
                function: number,
                ..first
            };
            let Some(function) = pci::function(address) else {
                continue;
            };
            if function.read_u16(VENDOR_ID) == 0xffff {
                continue;
            }
            let device = read_device(function);
            let capabilities: Vec<alloc::string::String> = device
                .capabilities
                .iter()
                .map(|(id, _)| alloc::format!("{id:02x}"))
                .collect();
            debug!(
                "pci {}: {:04x}:{:04x} rev {:02x} class {:02x}:{:02x}:{:02x} {}, capabilities [{}]",
                address,
                device.vendor,
                device.device,
                device.revision,
                device.class.0,
                device.class.1,
                device.class.2,
                device.kind(),
                capabilities.join(" ")
            );
            let bridge = function.read_u8(HEADER_TYPE) & 0x7f == 1;
            devices.push(device);
            if bridge {
                // Buses behind a bridge have higher numbers; anything else is broken and
                // could make the walk go round in circles.
                let secondary = function.read_u8(SECONDARY_BUS);
                if secondary > bus {
                    scan_bus(segment, secondary, visited, devices);
                }
            }
        }
    }
}

fn read_device(function: Function) -> Device {
    let class = function.read_u32(REVISION);
    let header_type = function.read_u8(HEADER_TYPE) & 0x7f;
    let bar_count = match header_type {
        0 => 6,
        1 => 2,
        _ => 0,
    };
    Device {
        function,
        vendor: function.read_u16(VENDOR_ID),
        device: function.read_u16(DEVICE_ID),
        class: ((class >> 24) as u8, (class >> 16) as u8, (class >> 8) as u8),
        revision: class as u8,
        bars: read_bars(function, bar_count),
        capabilities: read_capabilities(function),
    }
}

/// Decodes and sizes the BARs.
///
/// The size of a BAR is found by writing all ones to it: the bits the device keeps at 0 are
/// the ones that address inside its range, so the value read back, with the flag bits
/// cleared, is `!(size - 1)`. The old value is written back afterwards, and memory and I/O
/// decoding are off meanwhile, so the device never answers at the all-ones address.
fn read_bars(function: Function, count: usize) -> [Option<Bar>; 6] {
    let mut bars = [None; 6];
    let command = function.read_u16(COMMAND);
    function.write_u16(COMMAND, command & !(COMMAND_IO | COMMAND_MEMORY));

    let mut index = 0;
    while index < count {
        let offset = FIRST_BAR + 4 * index as u16;
        let low = function.read_u32(offset);
        let io = low & 1 != 0;
        let wide = !io && (low >> 1) & 0b11 == 0b10;
        if wide && index + 1 >= count {
            // A 64-bit BAR needs the next slot too; there is none.
            break;
        }

        function.write_u32(offset, u32::MAX);
        let low_mask = function.read_u32(offset);
        function.write_u32(offset, low);
        let (address, mask) = if wide {
            let high = function.read_u32(offset + 4);
            function.write_u32(offset + 4, u32::MAX);
            let high_mask = function.read_u32(offset + 4);
            function.write_u32(offset + 4, high);
            (
                u64::from(high) << 32 | u64::from(low & !0xf),
                u64::from(high_mask) << 32 | u64::from(low_mask & !0xf),
            )
        } else if io {
            // x86 has 16-bit I/O addresses; a BAR may hardwire the upper 16 bits to 0.
            let low_mask = if low_mask != 0 && low_mask >> 16 == 0 {
                low_mask | 0xffff_0000
            } else {
                low_mask
            };
            (
                u64::from(low & !0x3),
                u64::from(low_mask & !0x3) | 0xffff_ffff_0000_0000,
            )
        } else {
            (
                u64::from(low & !0xf),
                u64::from(low_mask & !0xf) | 0xffff_ffff_0000_0000,
            )
        };
        let size = (!mask).wrapping_add(1);
        // A mask of 0 means the BAR is not implemented.
        if mask != 0xffff_ffff_0000_0000 && mask != 0 && size != 0 {
            bars[index] = Some(Bar {
                address,
                size,
                kind: if io {
                    BarKind::Io
                } else if wide {
                    BarKind::Memory64
                } else {
                    BarKind::Memory32
                },
                prefetchable: !io && low & (1 << 3) != 0,
            });
        }
        index += if wide { 2 } else { 1 };
    }

    function.write_u16(COMMAND, command);
    bars
}

/// The capability list: each entry has its ID and the offset of the next one. At most 48
/// entries fit after the header (each takes at least 4 bytes), so a longer list loops, and
/// the walk stops there.
fn read_capabilities(function: Function) -> Vec<(u8, u8)> {
    let mut capabilities = Vec::new();
    if function.read_u16(STATUS) & STATUS_CAPABILITIES == 0 {
        return capabilities;
    }
    let mut offset = function.read_u8(CAPABILITIES) & 0xfc;
    while offset >= 0x40 && capabilities.len() < 48 {
        let id = function.read_u8(u16::from(offset));
        capabilities.push((id, offset));
        offset = function.read_u8(u16::from(offset) + 1) & 0xfc;
    }
    capabilities
}

/// A function's MSI-X table: one entry per interrupt the device can send, each with the
/// message (address and data) to write for it and a mask bit.
///
/// ```text
/// capability + 2   message control: table size - 1 (bits 0–10), function mask (14), enable (15)
/// capability + 4   table offset in its BAR (bits 3–31) and BAR number (bits 0–2)
/// table entry      address low, address high, data, vector control (bit 0: masked)
/// ```
pub struct Msix {
    function: Function,
    capability: u8,
    table: Mmio,
    entries: u16,
}

/// MSI message control bits.
const MSI_ENABLE: u16 = 1 << 0;
const MSI_MESSAGES_GRANTED: u16 = 0b111 << 4;
const MSI_64BIT: u16 = 1 << 7;
const MSI_MASKING: u16 = 1 << 8;

const MSIX_ENABLE: u16 = 1 << 15;
const MSIX_FUNCTION_MASK: u16 = 1 << 14;

impl Msix {
    pub fn entries(&self) -> u16 {
        self.entries
    }

    /// Makes entry `index` send `vector` to the CPU with local APIC ID `apic_id`, and
    /// unmasks it. Panics if the table has no such entry.
    pub fn set(&self, index: u16, apic_id: u32, vector: u8) {
        assert!(
            index < self.entries,
            "MSI-X entry {index} is not in the table"
        );
        let (address, data) = ochra_frame::arch::apic::msi_message(apic_id, vector);
        let entry = u64::from(index) * 16;
        // Masked while it changes, so the device never sends half an update.
        self.table.write_u32(entry + 12, 1);
        self.table.write_u32(entry, address as u32);
        self.table.write_u32(entry + 4, (address >> 32) as u32);
        self.table.write_u32(entry + 8, data);
        self.table.write_u32(entry + 12, 0);
    }

    /// Turns MSI-X on: the device sends its interrupts through the table from now on.
    pub fn enable(&self) {
        let control = u16::from(self.capability) + 2;
        let value = self.function.read_u16(control);
        self.function
            .write_u16(control, (value | MSIX_ENABLE) & !MSIX_FUNCTION_MASK);
    }
}
