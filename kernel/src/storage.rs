// SPDX-License-Identifier: GPL-2.0-only

//! Finding the disks at boot: PCI devices, then a driver for each storage controller (see
//! `docs/storage.md`).

use log::{info, warn};

use crate::{nvme, pci};

/// Walks PCI and starts the disk drivers. The disks and their partitions are then in
/// `block::devices()`. Runs on the boot CPU after `acpi::init`, before the scheduler: until
/// tasks run, the drivers poll.
pub fn init() {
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
