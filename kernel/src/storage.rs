// SPDX-License-Identifier: GPL-2.0-only

//! Finding the disks at boot: ACPI tables, then PCI devices, then a driver for each storage
//! controller (see `docs/storage.md`).

use alloc::vec::Vec;

use log::{info, warn};
use ochra_frame::BootInfo;

use crate::{nvme, pci};

/// Reads the ACPI tables, walks PCI, and starts the disk drivers. The disks and their
/// partitions are then in `block::devices()`. Runs on the boot CPU, before the scheduler:
/// the drivers poll, so nothing here waits for an interrupt.
pub fn init(boot: &BootInfo) {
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
                core::str::from_utf8(&report.oem_id)
                    .unwrap_or("?")
                    .trim_end(),
                core::str::from_utf8(&report.root).unwrap_or("?"),
                tables.len(),
                names.join(" ")
            );
            for table in tables.iter().filter(|table| !table.checksum_ok) {
                warn!(
                    "acpi: table {} has a wrong checksum; ignored",
                    core::str::from_utf8(&table.signature).unwrap_or("????")
                );
            }
        }
        Err(problem) => {
            warn!("acpi: no usable tables ({problem:?}); no PCI devices");
            return;
        }
    }
    if let Err(problem) = ochra_frame::pci::init() {
        warn!("pci: no configuration space ({problem:?})");
        return;
    }

    let devices = pci::scan();
    let mut controllers = 0;
    for device in &devices {
        if device.class == (0x01, 0x08, 0x02) {
            nvme::probe(device, controllers);
            controllers += 1;
        }
    }
    let disks = crate::block::devices();
    info!("storage: {} block devices", disks.len());
}
