// SPDX-License-Identifier: GPL-2.0-only

//! The local APIC (Advanced Programmable Interrupt Controller).
//!
//! Every CPU core has its own local APIC. It receives interrupts (from devices through the
//! I/O APIC, from other cores as IPIs, from its own timer) and hands them to its core. After
//! handling one, the kernel must send an "end of interrupt" (EOI) so the APIC delivers the
//! next one of the same or lower priority.
//!
//! There are two ways to talk to it:
//! - **xAPIC**: its registers are memory-mapped at a physical address (normally 0xFEE00000);
//! - **x2APIC**: the same registers as MSRs (`rdmsr`/`wrmsr`), faster and needed for more than
//!   255 cores. Register at offset `o` in xAPIC is MSR `0x800 + o / 16` in x2APIC.
//!
//! We use x2APIC when CPUID reports it and fall back to xAPIC otherwise.

use core::arch::x86_64::__cpuid;
use core::fmt;

use spin::Once;

use super::cpu::{read_msr, write_msr};
use super::{interrupts, pit};
use crate::mm::PhysAddr;
use crate::mm::paging;

/// Vector for spurious interrupts (no handler, no EOI). The low 4 bits must be all ones on
/// older CPUs, so 0xFF is the traditional choice.
pub const SPURIOUS_VECTOR: u8 = 0xFF;

/// MSR holding the APIC base address and its enable bits.
const IA32_APIC_BASE: u32 = 0x1B;
const BASE_ENABLE: u64 = 1 << 11;
const BASE_X2APIC: u64 = 1 << 10;

// Register offsets (xAPIC layout).
const ID: u32 = 0x20;
const TASK_PRIORITY: u32 = 0x80;
const EOI: u32 = 0xB0;
const SPURIOUS: u32 = 0xF0;
const INTERRUPT_COMMAND: u32 = 0x300;
/// xAPIC only: the destination half of the interrupt command register (x2APIC has one
/// 64-bit register).
const INTERRUPT_COMMAND_HIGH: u32 = 0x310;
const LVT_TIMER: u32 = 0x320;
const TIMER_INITIAL_COUNT: u32 = 0x380;
const TIMER_CURRENT_COUNT: u32 = 0x390;
const TIMER_DIVIDE: u32 = 0x3E0;
/// x2APIC only: send an interrupt to this core.
const X2APIC_SELF_IPI_MSR: u32 = 0x83F;

const SPURIOUS_ENABLE: u32 = 1 << 8;
/// In an LVT register: the interrupt is masked.
const LVT_MASKED: u32 = 1 << 16;
/// In the timer LVT register: restart automatically ("periodic mode").
const TIMER_PERIODIC: u32 = 1 << 17;
/// Divide configuration value for "divide by 16".
const DIVIDE_BY_16: u32 = 0b0011;

/// Vector of the local APIC timer interrupt.
pub const TIMER_VECTOR: u8 = 0x30;

/// The message a device sends for an MSI or MSI-X interrupt: `vector` to the CPU whose
/// local APIC has ID `apic_id`, fixed delivery, edge-triggered. The device writes `data` to
/// `address`; that write never reaches memory, the local APICs pick it up.
///
/// The destination field has 8 bits, so `apic_id` must be below 256 (more needs interrupt
/// remapping, which comes with the IOMMU).
pub fn msi_message(apic_id: u32, vector: u8) -> (u64, u32) {
    assert!(
        apic_id < 256,
        "MSI destinations above APIC ID 255 need interrupt remapping"
    );
    (0xFEE0_0000 | u64::from(apic_id) << 12, u32::from(vector))
}

/// How this core's local APIC is reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    X2Apic,
    XApic,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::X2Apic => "x2APIC",
            Self::XApic => "xAPIC",
        })
    }
}

struct LocalApic {
    kind: Kind,
    /// Virtual address of the register page (xAPIC only).
    registers: u64,
}

static APIC: Once<LocalApic> = Once::new();

/// What [`init`] found.
#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub kind: Kind,
    pub id: u32,
}

/// Enables this core's local APIC. Call once on every CPU, the boot CPU first, after paging
/// is set up (xAPIC needs a mapping). The mode is chosen once, on the boot CPU; the mode bit
/// itself is per core, so every CPU sets it.
pub fn init() -> Info {
    let features = __cpuid(1);
    assert!(features.edx & (1 << 9) != 0, "this CPU has no local APIC");
    let has_x2apic = features.ecx & (1 << 21) != 0;

    let base = read_msr(IA32_APIC_BASE);
    // Every core's xAPIC registers appear at the same physical address (each core sees its
    // own APIC there), so one mapping serves all of them.
    let apic = APIC.call_once(|| {
        if has_x2apic {
            LocalApic {
                kind: Kind::X2Apic,
                registers: 0,
            }
        } else {
            let physical = PhysAddr(base & 0x000F_FFFF_FFFF_F000);
            LocalApic {
                kind: Kind::XApic,
                registers: paging::map_device(physical, 1),
            }
        }
    });
    match apic.kind {
        // SAFETY: CPUID reports x2APIC support (checked on the boot CPU; all cores of a
        // machine are the same model); switching the enabled APIC to x2APIC mode only changes
        // how its registers are reached (MSRs instead of memory).
        Kind::X2Apic => unsafe { write_msr(IA32_APIC_BASE, base | BASE_ENABLE | BASE_X2APIC) },
        // SAFETY: setting the global enable bit keeps the default base address.
        Kind::XApic => unsafe { write_msr(IA32_APIC_BASE, base | BASE_ENABLE) },
    }

    // Accept interrupts of every priority, and enable the APIC with our spurious vector.
    apic.write(TASK_PRIORITY, 0);
    apic.write(SPURIOUS, SPURIOUS_ENABLE | u32::from(SPURIOUS_VECTOR));
    // The timer stays masked until the kernel starts it.
    apic.write(LVT_TIMER, LVT_MASKED);

    let id = match apic.kind {
        Kind::X2Apic => apic.read(ID),
        Kind::XApic => apic.read(ID) >> 24,
    };
    Info {
        kind: apic.kind,
        id,
    }
}

/// Tells the local APIC that the current interrupt has been handled.
pub fn end_of_interrupt() {
    if let Some(apic) = APIC.get() {
        apic.write(EOI, 0);
    }
}

/// Sends interrupt `vector` to this core (an inter-processor interrupt to itself).
pub fn send_self_ipi(vector: u8) {
    let apic = local();
    match apic.kind {
        // SAFETY: the self-IPI MSR exists in x2APIC mode and only raises `vector`.
        Kind::X2Apic => unsafe { write_msr(X2APIC_SELF_IPI_MSR, u64::from(vector)) },
        Kind::XApic => {
            // Destination shorthand 01 = "self", fixed delivery.
            apic.write(INTERRUPT_COMMAND, (1 << 18) | u32::from(vector));
            // Wait until the APIC has sent it (delivery status bit 12 clears).
            while apic.read(INTERRUPT_COMMAND) & (1 << 12) != 0 {
                core::hint::spin_loop();
            }
        }
    }
}

/// Result of [`start_timer`].
#[derive(Clone, Copy, Debug)]
pub struct TimerInfo {
    /// Timer counts per millisecond (after dividing by 16), as measured with the PIT.
    pub counts_per_ms: u32,
    pub hz: u32,
}

/// Timer counts per millisecond, measured once on the boot CPU. All cores share the same
/// timer clock, and there is only one PIT to measure with.
static COUNTS_PER_MS: Once<u32> = Once::new();

/// Starts this core's local APIC timer in periodic mode: it raises [`TIMER_VECTOR`] `hz` times
/// per second. The first call (on the boot CPU) calibrates it against the PIT. Register a
/// handler for the vector first.
pub fn start_timer(hz: u32) -> TimerInfo {
    let apic = local();
    apic.write(TIMER_DIVIDE, DIVIDE_BY_16);
    let counts_per_ms = *COUNTS_PER_MS.call_once(|| {
        let counted = pit::measure(
            10,
            || apic.write(TIMER_INITIAL_COUNT, u32::MAX),
            || u32::MAX - apic.read(TIMER_CURRENT_COUNT),
        );
        apic.write(TIMER_INITIAL_COUNT, 0);
        (counted / 10).max(1)
    });

    apic.write(LVT_TIMER, TIMER_PERIODIC | u32::from(TIMER_VECTOR));
    apic.write(TIMER_INITIAL_COUNT, (counts_per_ms * 1000 / hz).max(1));
    TimerInfo { counts_per_ms, hz }
}

/// Sends interrupt `vector` to the core whose local APIC ID is `apic_id`.
pub fn send_to(apic_id: u32, vector: u8) {
    let apic = local();
    // Off, so that no handler on this core sends an IPI between the two xAPIC writes.
    let were_enabled = interrupts::disable();
    match apic.kind {
        // SAFETY: MSR 0x830 is the x2APIC interrupt command register; destination in the
        // high half, fixed delivery of `vector` in the low half. It only raises `vector` on
        // that core.
        Kind::X2Apic => unsafe {
            write_msr(
                0x800 + INTERRUPT_COMMAND / 16,
                (u64::from(apic_id) << 32) | u64::from(vector),
            )
        },
        Kind::XApic => {
            // The destination first: writing the low half sends the interrupt.
            apic.write(INTERRUPT_COMMAND_HIGH, apic_id << 24);
            apic.write(INTERRUPT_COMMAND, u32::from(vector));
            while apic.read(INTERRUPT_COMMAND) & (1 << 12) != 0 {
                core::hint::spin_loop();
            }
        }
    }
    if were_enabled {
        interrupts::enable();
    }
}

/// Sends interrupt `vector` to every other core.
pub(crate) fn send_to_others(vector: u8) {
    let apic = local();
    // Destination shorthand 11 = "all excluding self", fixed delivery.
    apic.write(INTERRUPT_COMMAND, (0b11 << 18) | u32::from(vector));
    if apic.kind == Kind::XApic {
        while apic.read(INTERRUPT_COMMAND) & (1 << 12) != 0 {
            core::hint::spin_loop();
        }
    }
}

/// Sends a non-maskable interrupt to every other core. Returns `false` if the local APIC is
/// not set up yet (then nothing is sent).
pub(crate) fn send_nmi_to_others() -> bool {
    let Some(apic) = APIC.get() else {
        return false;
    };
    // Destination shorthand 11 = "all excluding self", delivery mode 100 = NMI.
    apic.write(INTERRUPT_COMMAND, (0b11 << 18) | (0b100 << 8));
    if apic.kind == Kind::XApic {
        while apic.read(INTERRUPT_COMMAND) & (1 << 12) != 0 {
            core::hint::spin_loop();
        }
    }
    true
}

fn local() -> &'static LocalApic {
    APIC.get().expect("apic::init has run")
}

impl LocalApic {
    fn read(&self, register: u32) -> u32 {
        match self.kind {
            Kind::X2Apic => read_msr(0x800 + register / 16) as u32,
            Kind::XApic => {
                let pointer = (self.registers + u64::from(register)) as *const u32;
                // SAFETY: `registers` maps the APIC's register page uncached, and every
                // register used here is a 32-bit register inside that page.
                unsafe { pointer.read_volatile() }
            }
        }
    }

    fn write(&self, register: u32, value: u32) {
        match self.kind {
            // SAFETY: the MSRs 0x800 + register / 16 are the x2APIC registers; writing them
            // affects only interrupt delivery to this core, which is what the caller asks.
            Kind::X2Apic => unsafe { write_msr(0x800 + register / 16, u64::from(value)) },
            Kind::XApic => {
                let pointer = (self.registers + u64::from(register)) as *mut u32;
                // SAFETY: as in `read`.
                unsafe { pointer.write_volatile(value) }
            }
        }
    }
}
