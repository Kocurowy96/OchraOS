// SPDX-License-Identifier: GPL-2.0-only

//! Finding the disks at boot: PCI devices, then a driver for each storage controller (see
//! `docs/storage.md`).

use log::{info, warn};

use crate::{ahci, nvme, pci};

/// Walks PCI and starts the disk drivers. The disks and their partitions are then in
/// `block::devices()`. Runs on the boot CPU after `acpi::init`, before the scheduler: until
/// tasks run, the drivers poll.
pub fn init() {
    if let Err(problem) = ochra_frame::pci::init() {
        warn!("pci: no configuration space ({problem:?})");
        return;
    }

    let devices = pci::scan();
    let (mut nvme_controllers, mut ahci_controllers) = (0, 0);
    for device in &devices {
        match device.class {
            (0x01, 0x08, 0x02) => {
                nvme::probe(device, nvme_controllers);
                nvme_controllers += 1;
            }
            (0x01, 0x06, 0x01) => {
                ahci::probe(device, ahci_controllers);
                ahci_controllers += 1;
            }
            _ => {}
        }
    }
    let disks = crate::block::devices();
    info!("storage: {} block devices", disks.len());
}
