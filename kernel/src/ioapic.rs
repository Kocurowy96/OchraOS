// SPDX-License-Identifier: GPL-2.0-only

//! The I/O APIC: routes the interrupt lines of legacy devices (the serial port…) to CPUs.
//!
//! Its inputs are numbered system-wide as "global system interrupts" (GSIs); the ACPI MADT
//! says where each I/O APIC is and which GSIs it has. An ISA interrupt (IRQ 0–15, as the old
//! PIC numbered them) arrives on the GSI of the same number, unless the MADT has an
//! "interrupt source override" for it, which also gives its polarity and trigger mode.
//!
//! Each input has a 64-bit redirection entry: the vector, how it is delivered and to which
//! local APIC, polarity, trigger mode, and a mask bit. The registers are reached through two
//! memory-mapped ones: write a register number to IOREGSEL, then read or write IOWIN.

use alloc::vec::Vec;

use log::{info, warn};
use ochra_frame::mm::PhysAddr;
use ochra_frame::mm::mmio::Mmio;
use ochra_frame::sync::IrqMutex;

const IOREGSEL: u64 = 0x00;
const IOWIN: u64 = 0x10;
const VERSION: u32 = 0x01;
const REDIRECTION: u32 = 0x10;

/// Redirection entry bits.
const ACTIVE_LOW: u64 = 1 << 13;
const LEVEL_TRIGGERED: u64 = 1 << 15;
const MASKED: u64 = 1 << 16;

/// MADT entry types.
const MADT_IO_APIC: u8 = 1;
const MADT_OVERRIDE: u8 = 2;

struct IoApic {
    /// The two registers; the lock keeps a select and its access together.
    registers: IrqMutex<Mmio>,
    first_gsi: u32,
    inputs: u32,
}

/// Where an ISA IRQ arrives, from the MADT's overrides.
#[derive(Clone, Copy)]
struct Override {
    irq: u8,
    gsi: u32,
    active_low: bool,
    level: bool,
}

static IO_APICS: IrqMutex<Vec<IoApic>> = IrqMutex::new(Vec::new());
static OVERRIDES: IrqMutex<Vec<Override>> = IrqMutex::new(Vec::new());

/// Reads the MADT, maps every I/O APIC and masks all their inputs. Returns how many there
/// are (0 if the MADT is missing: legacy devices are then polled).
pub fn init() -> usize {
    let Some(madt) = ochra_frame::acpi::table(b"APIC") else {
        warn!("ioapic: no MADT");
        return 0;
    };
    // After the header: the local APIC address (u32) and flags (u32), then entries of
    // (type, length, …).
    let mut entries = &madt[ochra_frame::acpi::HEADER_LENGTH + 8..];
    let mut io_apics = Vec::new();
    let mut overrides = Vec::new();
    while let [kind, length, ..] = *entries {
        let length = usize::from(length);
        if length < 2 || length > entries.len() {
            break;
        }
        let entry = &entries[..length];
        match (kind, length) {
            (MADT_IO_APIC, 12) => {
                let address = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
                let first_gsi = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
                match Mmio::map(PhysAddr(u64::from(address)), 0x20) {
                    Ok(registers) => {
                        let io_apic = IoApic {
                            registers: IrqMutex::new(registers),
                            first_gsi,
                            inputs: 0,
                        };
                        let inputs = (io_apic.read(VERSION) >> 16 & 0xff) + 1;
                        io_apics.push(IoApic { inputs, ..io_apic });
                    }
                    Err(problem) => warn!("ioapic at {address:#x}: cannot map ({problem:?})"),
                }
            }
            (MADT_OVERRIDE, 10) => {
                let flags = u16::from_le_bytes([entry[8], entry[9]]);
                overrides.push(Override {
                    irq: entry[3],
                    gsi: u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]),
                    // Polarity bits 0–1 and trigger bits 2–3; 0 means "as the bus says",
                    // which for ISA is active high and edge-triggered.
                    active_low: flags & 0b11 == 0b11,
                    level: (flags >> 2) & 0b11 == 0b11,
                });
            }
            _ => {}
        }
        entries = &entries[length..];
    }

    for io_apic in &io_apics {
        for input in 0..io_apic.inputs {
            io_apic.write_entry(input, MASKED);
        }
        info!(
            "ioapic: GSIs {}..={} masked, {} interrupt source overrides",
            io_apic.first_gsi,
            io_apic.first_gsi + io_apic.inputs - 1,
            overrides.len()
        );
    }
    let count = io_apics.len();
    *IO_APICS.lock() = io_apics;
    *OVERRIDES.lock() = overrides;
    count
}

/// Routes ISA interrupt `irq` to `vector` on the CPU with local APIC ID `apic_id`, and
/// unmasks it. Returns the GSI, or `None` if no I/O APIC has it.
pub fn route_isa(irq: u8, vector: u8, apic_id: u32) -> Option<u32> {
    let routing = OVERRIDES
        .lock()
        .iter()
        .find(|routing| routing.irq == irq)
        .copied()
        .unwrap_or(Override {
            irq,
            gsi: u32::from(irq),
            active_low: false,
            level: false,
        });
    let io_apics = IO_APICS.lock();
    let io_apic = io_apics.iter().find(|io_apic| {
        (io_apic.first_gsi..io_apic.first_gsi + io_apic.inputs).contains(&routing.gsi)
    })?;
    // Fixed delivery, physical destination: the APIC ID goes into bits 56–63.
    let mut entry = u64::from(vector) | u64::from(apic_id) << 56;
    if routing.active_low {
        entry |= ACTIVE_LOW;
    }
    if routing.level {
        entry |= LEVEL_TRIGGERED;
    }
    io_apic.write_entry(routing.gsi - io_apic.first_gsi, entry);
    Some(routing.gsi)
}

impl IoApic {
    fn read(&self, register: u32) -> u32 {
        let registers = self.registers.lock();
        registers.write_u32(IOREGSEL, register);
        registers.read_u32(IOWIN)
    }

    fn write(&self, register: u32, value: u32) {
        let registers = self.registers.lock();
        registers.write_u32(IOREGSEL, register);
        registers.write_u32(IOWIN, value);
    }

    /// Writes the redirection entry of `input`: the high half (destination) first, so the
    /// entry never points at a wrong CPU while unmasked.
    fn write_entry(&self, input: u32, entry: u64) {
        self.write(REDIRECTION + 2 * input, MASKED as u32);
        self.write(REDIRECTION + 2 * input + 1, (entry >> 32) as u32);
        self.write(REDIRECTION + 2 * input, entry as u32);
    }
}
