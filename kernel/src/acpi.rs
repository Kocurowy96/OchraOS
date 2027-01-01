// SPDX-License-Identifier: GPL-2.0-only

//! The firmware's ACPI tables (read by `ochra_frame::acpi`): logged at boot; the MCFG is used
//! by PCI, the MADT by the I/O APIC.

use alloc::vec::Vec;

use log::{info, warn};
use ochra_frame::BootInfo;

use crate::logger::Foreign;

/// Reads the tables and logs them. Returns whether there are any.
pub fn init(boot: &BootInfo) -> bool {
    match ochra_frame::acpi::init(boot) {
        Ok(report) => {
            let tables = ochra_frame::acpi::tables();
            let names: Vec<&str> = tables
                .iter()
                .map(|table| core::str::from_utf8(&table.signature).unwrap_or("????"))
                .collect();
            info!(
                "acpi: revision {}, OEM \"{}\", {} lists {} tables: {}",
                report.revision,
                Foreign(
                    core::str::from_utf8(&report.oem_id)
                        .unwrap_or("?")
                        .trim_end()
                ),
                core::str::from_utf8(&report.root).unwrap_or("?"),
                tables.len(),
                Foreign(&names.join(" "))
            );
            for table in tables.iter().filter(|table| !table.checksum_ok) {
                warn!(
                    "acpi: table {} has a wrong checksum; ignored",
                    core::str::from_utf8(&table.signature).unwrap_or("????")
                );
            }
            true
        }
        Err(problem) => {
            warn!("acpi: no usable tables ({problem:?}); no PCI devices, no I/O APIC");
            false
        }
    }
}
