// SPDX-License-Identifier: GPL-2.0-only

//! The block layer: disks and partitions as [`BlockDevice`]s (see `docs/storage.md`).
//!
//! A block device is read and written in whole blocks (512 or 4096 bytes), addressed by
//! block number ("logical block address", LBA). A disk driver provides one per disk; each
//! GPT partition is another one, a window onto its disk.

pub mod buffer;
pub mod cache;
pub mod crc32;
pub mod file;
pub mod gpt;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use log::{info, warn};
use ochra_frame::sync::IrqMutex;

pub use buffer::DmaBuffer;
use cache::Cache;

use crate::errno::{EINVAL, EIO, Errno};
use crate::logger::Foreign;

pub trait BlockDevice: Send + Sync {
    /// The name in `/dev` (`nvme0n1`, `nvme0n1p1`…).
    fn name(&self) -> &str;

    /// Bytes per block.
    fn block_size(&self) -> u32;

    /// Number of blocks.
    fn blocks(&self) -> u64;

    /// Whether writing is allowed (only on virtual disks, see `docs/security.md`).
    fn writable(&self) -> bool;

    /// Reads `buffer.len() / block_size()` blocks, starting at block `lba`, into `buffer`.
    /// The length must be a multiple of the block size (else `EINVAL`), and every block must
    /// be on the device (else `EIO`, as Linux answers a request past the end of a disk).
    fn read(&self, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno>;

    /// Writes `buffer.len() / block_size()` blocks from `buffer`, starting at block `lba`.
    /// Checked as [`read`](Self::read); on a device that is not [`writable`](Self::writable)
    /// it fails with `EPERM`, as Linux's writes to a read-only block device. The data may
    /// stay in the device's volatile cache until [`flush`](Self::flush).
    fn write(&self, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno>;

    /// Makes every completed write durable. Does nothing on a read-only device.
    fn flush(&self) -> Result<(), Errno>;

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

    fn write(&self, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno> {
        blocks_in(self, lba, buffer)?;
        // Cannot wrap, as in `read`.
        self.disk.write(self.start + lba, buffer)
    }

    fn flush(&self) -> Result<(), Errno> {
        self.disk.flush()
    }
}

/// A disk or partition as the rest of the kernel sees it: the device, its device number,
/// and its disk's cache with where the device starts in it.
pub struct Node {
    pub device: Arc<dyn BlockDevice>,
    pub cache: Arc<Cache>,
    /// Byte offset of the device's first byte on its disk (0 for a whole disk).
    pub start: u64,
    pub major: u32,
    pub minor: u32,
    /// For a partition, what its GPT entry says (`None` for a whole disk).
    pub partition: Option<PartitionInfo>,
}

/// What a partition's GPT entry says, for `root=` (Linux's `bd_meta_info`).
pub struct PartitionInfo {
    /// Its disk's name in `/dev`.
    pub disk: String,
    /// Linux's partition number (the entry's index plus 1).
    pub number: u32,
    /// The entry's unique partition GUID as Linux writes it ([`gpt::guid_text`]):
    /// `root=PARTUUID=`.
    pub uuid: String,
    /// The partition's name in the entry: `root=PARTLABEL=`.
    pub label: String,
}

/// Linux's major number for block devices numbered as they are found (NVMe disks and
/// their partitions: `nvme0n1` 259:0, `nvme0n1p1` 259:1…; partitions of a SATA disk past
/// the 15th).
const EXTENDED_MAJOR: u32 = 259;

/// Linux's major numbers for SCSI disks (SATA disks are SCSI disks to Linux, `sd`), 16 disks
/// each: `sda` is 8:0, `sdb` 8:16, … `sdp` 8:240, `sdq` 65:0, and so on.
const SCSI_MAJORS: [u32; 16] = [
    8, 65, 66, 67, 68, 69, 70, 71, 128, 129, 130, 131, 132, 133, 134, 135,
];

/// How a disk and its partitions get their device numbers.
#[derive(Clone, Copy)]
pub enum Numbering {
    /// In the order found, under [`EXTENDED_MAJOR`] (NVMe).
    Extended,
    /// The `index`-th SCSI disk (`sda` is 0): a range of 16 numbers of its own, the disk's
    /// and its first 15 partitions'; further partitions go under [`EXTENDED_MAJOR`], as
    /// on Linux.
    Scsi { index: u32 },
}

impl Numbering {
    /// The number of the disk (`partition` 0) or of one of its partitions; `None` when
    /// it comes from the extended range.
    fn fixed(self, partition: u32) -> Option<(u32, u32)> {
        match self {
            Numbering::Extended => None,
            Numbering::Scsi { index } => {
                let major = *SCSI_MAJORS.get((index / 16) as usize)?;
                (partition < 16).then_some((major, index % 16 * 16 + partition))
            }
        }
    }
}

/// Linux's name of the `index`-th SCSI disk: `sda`… `sdz`, `sdaa`… `sdzz`, `sdaaa`…
pub fn scsi_disk_name(index: u32) -> String {
    let mut letters = Vec::new();
    let mut rest = index + 1;
    while rest > 0 {
        rest -= 1;
        letters.push(b'a' + (rest % 26) as u8);
        rest /= 26;
    }
    letters.reverse();
    alloc::format!("sd{}", String::from_utf8_lossy(&letters))
}

/// Every disk and partition, in the order found.
static NODES: IrqMutex<Vec<Arc<Node>>> = IrqMutex::new(Vec::new());

/// The device named `name` (as in `/dev`).
#[cfg_attr(
    not(feature = "selftest"),
    expect(
        dead_code,
        reason = "only the self-tests look devices up by name for now"
    )
)]
pub fn find(name: &str) -> Option<Arc<dyn BlockDevice>> {
    find_node(name).map(|node| node.device.clone())
}

/// The node of the device named `name`.
#[cfg_attr(
    not(feature = "selftest"),
    expect(
        dead_code,
        reason = "only the self-tests look devices up by name for now"
    )
)]
pub fn find_node(name: &str) -> Option<Arc<Node>> {
    NODES
        .lock()
        .iter()
        .find(|node| node.device.name() == name)
        .cloned()
}

/// The node with this device number.
pub fn find_number(major: u32, minor: u32) -> Option<Arc<Node>> {
    NODES
        .lock()
        .iter()
        .find(|node| (node.major, node.minor) == (major, minor))
        .cloned()
}

/// Every device, disks before their partitions.
pub fn devices() -> Vec<Arc<dyn BlockDevice>> {
    nodes().iter().map(|node| node.device.clone()).collect()
}

/// Every node, disks before their partitions.
pub fn nodes() -> Vec<Arc<Node>> {
    NODES.lock().clone()
}

/// Adds a node with the number `fixed`, or else the next one under [`EXTENDED_MAJOR`].
fn add_node(
    device: Arc<dyn BlockDevice>,
    cache: Arc<Cache>,
    start: u64,
    fixed: Option<(u32, u32)>,
    partition: Option<PartitionInfo>,
) {
    let mut nodes = NODES.lock();
    let (major, minor) = fixed.unwrap_or_else(|| {
        let minor = nodes
            .iter()
            .filter(|node| node.major == EXTENDED_MAJOR)
            .count() as u32;
        (EXTENDED_MAJOR, minor)
    });
    nodes.push(Arc::new(Node {
        device,
        cache,
        start,
        major,
        minor,
        partition,
    }));
}

/// Adds a disk, reads its GPT, and adds its partitions.
pub fn add_disk(disk: Arc<dyn BlockDevice>, numbering: Numbering) {
    let cache = Cache::new(disk.clone());
    add_node(disk.clone(), cache.clone(), 0, numbering.fixed(0), None);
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
            Foreign(&partition.label),
            partition.size() / 1024
        ));
        let start = partition.start * u64::from(disk.block_size());
        let info = PartitionInfo {
            disk: String::from(disk.name()),
            number: entry.number,
            uuid: gpt::guid_text(&entry.unique_guid),
            label: partition.label.clone(),
        };
        add_node(
            Arc::new(partition),
            cache.clone(),
            start,
            numbering.fixed(entry.number),
            Some(info),
        );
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

/// Writes back every disk's cache (`sync`). Returns the first error.
pub fn sync_all() -> Result<(), Errno> {
    let mut caches: Vec<Arc<Cache>> = Vec::new();
    for node in nodes() {
        if !caches.iter().any(|cache| Arc::ptr_eq(cache, &node.cache)) {
            caches.push(node.cache.clone());
        }
    }
    caches
        .iter()
        .map(|cache| cache.write_back())
        .fold(Ok(()), Result::and)
}

/// Drops up to `most` clean pages from the disks' caches; returns how many went. Does not wait
/// for a lock that is held for long.
pub fn evict(most: u64) -> u64 {
    let mut dropped = 0;
    let mut next = 0;
    while dropped < most {
        // One at a time: a list of them would need memory, and dropping pages takes a while.
        let found = NODES.lock().get(next).map(|node| node.cache.clone());
        let Some(cache) = found else {
            break;
        };
        // (A partition's cache is its disk's: a second look finds nothing.)
        dropped += cache.evict(most - dropped);
        next += 1;
    }
    dropped
}

/// The frames of the disks' caches: how many there are, and how many [`evict`] could free.
pub fn cached() -> (u64, u64) {
    let disks = NODES
        .lock()
        .iter()
        .filter(|node| node.partition.is_none())
        .count();
    (cache::loaded(), cache::evictable(disks as u64))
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
