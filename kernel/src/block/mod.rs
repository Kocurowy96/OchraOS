// SPDX-License-Identifier: GPL-2.0-only

//! The block layer: disks and partitions as [`BlockDevice`]s (see `docs/storage.md`).
//!
//! A block device is read and written in whole blocks (512 or 4096 bytes), addressed by
//! block number ("logical block address", LBA). A disk driver provides one per disk; each
//! GPT partition is another one, a window onto its disk.

pub mod buffer;
pub mod crc32;
pub mod gpt;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use log::{info, warn};
use ochra_frame::sync::IrqMutex;

pub use buffer::DmaBuffer;

use crate::errno::{EINVAL, EIO, Errno};

pub trait BlockDevice: Send + Sync {
    /// The name in `/dev` (`nvme0n1`, `nvme0n1p1`…).
    fn name(&self) -> &str;

    /// Bytes per block.
    fn block_size(&self) -> u32;

    /// Number of blocks.
    fn blocks(&self) -> u64;

    /// Whether writing is allowed (only on virtual disks, see `docs/security.md`).
    #[cfg_attr(
        not(feature = "selftest"),
        expect(
            dead_code,
            reason = "only the self-tests ask until writing comes (P3b)"
        )
    )]
    fn writable(&self) -> bool;

    /// Reads `buffer.len() / block_size()` blocks, starting at block `lba`, into `buffer`.
    /// The length must be a multiple of the block size (else `EINVAL`), and every block must
    /// be on the device (else `EIO`, as Linux answers a request past the end of a disk).
    fn read(&self, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno>;

    /// Size in bytes.
    fn size(&self) -> u64 {
        self.blocks() * u64::from(self.block_size())
    }
}

/// Checks that `count` blocks starting at `lba` are on a device of `blocks` blocks.
///
/// `lba + count` is never computed: for an `lba` near `u64::MAX` it would wrap around to a
/// small number and pass a naive `lba + count <= blocks`. Instead `count <= blocks` is checked
/// first, so `blocks - count` cannot wrap below 0.
pub fn check_range(lba: u64, count: u64, blocks: u64) -> Result<(), Errno> {
    if count <= blocks && lba <= blocks - count {
        Ok(())
    } else {
        Err(EIO)
    }
}

/// The number of blocks in `buffer`, after checking that it holds whole blocks and that they
/// are on the device (see [`BlockDevice::read`]).
pub fn blocks_in(device: &dyn BlockDevice, lba: u64, buffer: &DmaBuffer) -> Result<u64, Errno> {
    let block_size = device.block_size() as usize;
    if !buffer.len().is_multiple_of(block_size) {
        return Err(EINVAL);
    }
    let count = (buffer.len() / block_size) as u64;
    check_range(lba, count, device.blocks())?;
    Ok(count)
}

/// A GPT partition: blocks `start..start + blocks` of its disk.
pub struct Partition {
    disk: Arc<dyn BlockDevice>,
    name: String,
    /// The partition's name in the GPT entry (not its name in `/dev`).
    label: String,
    start: u64,
    blocks: u64,
}

impl BlockDevice for Partition {
    fn name(&self) -> &str {
        &self.name
    }

    fn block_size(&self) -> u32 {
        self.disk.block_size()
    }

    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn writable(&self) -> bool {
        self.disk.writable()
    }

    fn read(&self, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno> {
        blocks_in(self, lba, buffer)?;
        // Cannot wrap: `lba + count <= blocks` was checked, and the GPT code checked that
        // the partition lies on the disk.
        self.disk.read(self.start + lba, buffer)
    }
}

/// Every disk and partition, in the order found.
static DEVICES: IrqMutex<Vec<Arc<dyn BlockDevice>>> = IrqMutex::new(Vec::new());

/// The device named `name` (as in `/dev`).
#[cfg_attr(
    not(feature = "selftest"),
    expect(
        dead_code,
        reason = "only the self-tests look devices up until /dev has them (P3b)"
    )
)]
pub fn find(name: &str) -> Option<Arc<dyn BlockDevice>> {
    DEVICES
        .lock()
        .iter()
        .find(|device| device.name() == name)
        .cloned()
}

/// Every device, disks before their partitions.
pub fn devices() -> Vec<Arc<dyn BlockDevice>> {
    DEVICES.lock().clone()
}

/// Adds a disk, reads its GPT, and adds its partitions.
pub fn add_disk(disk: Arc<dyn BlockDevice>) {
    DEVICES.lock().push(disk.clone());
    let table = match gpt::read(&*disk) {
        Ok(table) => table,
        Err(problem) => {
            info!("{}: no partitions ({problem})", disk.name());
            return;
        }
    };
    if let Some(problem) = &table.primary_problem {
        warn!(
            "{}: the primary GPT header is bad ({problem}); using the backup header",
            disk.name()
        );
    }
    let mut names = Vec::new();
    for entry in table.partitions {
        let partition = Partition {
            disk: disk.clone(),
            name: partition_name(disk.name(), entry.number),
            label: entry.name,
            start: entry.first_lba,
            blocks: entry.last_lba - entry.first_lba + 1,
        };
        names.push(alloc::format!(
            "{} \"{}\" {} KiB",
            partition.name,
            partition.label,
            partition.size() / 1024
        ));
        DEVICES.lock().push(Arc::new(partition));
    }
    info!(
        "{}: GPT ({} header), {} partitions: {}",
        disk.name(),
        if table.primary_problem.is_some() {
            "backup"
        } else {
            "primary"
        },
        names.len(),
        names.join(", ")
    );
}

/// Linux's partition names: a `p` goes between a disk name that ends in a digit and the
/// number (`nvme0n1p1`), none otherwise (`sda1`).
fn partition_name(disk: &str, number: u32) -> String {
    if disk.ends_with(|c: char| c.is_ascii_digit()) {
        alloc::format!("{disk}p{number}")
    } else {
        alloc::format!("{disk}{number}")
    }
}
