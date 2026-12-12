// SPDX-License-Identifier: GPL-2.0-only

//! Self-tests of ACPI, PCI, the block layer, GPT and the NVMe driver, against the machine
//! `cargo xtask test` starts: QEMU's q35 with two NVMe test disks (`xtask/src/disk.rs`, whose
//! layout and pattern these tests repeat; the two must change together).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::block::gpt;
use crate::block::{self, BlockDevice, DmaBuffer, crc32::crc32};
use crate::errno::{EINVAL, EIO};
use crate::pci::{self, BarKind};

/// The test disks' layout (`xtask/src/disk.rs`).
const DISK_BLOCKS: u64 = 131_072;
const PATTERN_START: u64 = 2048;
const PATTERN_BLOCKS: u64 = 32_768;
const LINUX_FILESYSTEM: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
const DISK_GUID: &str = "4F434852-4100-4000-8000-000000000000";
const PARTITIONS: [(&str, u64, u64); 3] = [
    ("ochra-pattern", 2048, 34_815),
    ("ochra-scratch", 34_816, 51_199),
    ("ochra-root", 51_200, 129_023),
];

/// The word at byte `offset` of the pattern partition (`disk::pattern` in xtask).
fn pattern(offset: u64) -> u64 {
    (offset ^ 0x4f43_4852_4100_0000).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// ACPI: the tables QEMU always has, every checksum right.
pub fn check_acpi() {
    let tables = ochra_frame::acpi::tables();
    for signature in [b"FACP", b"APIC", b"MCFG"] {
        assert!(
            ochra_frame::acpi::table(signature).is_some(),
            "self-test acpi: no {} table",
            core::str::from_utf8(signature).unwrap_or("?")
        );
    }
    assert!(
        tables.iter().all(|table| table.checksum_ok),
        "self-test acpi: a table has a wrong checksum"
    );
    log::info!("self-test acpi: ok ({} tables)", tables.len());
}

/// PCI: exactly the functions of q35 with the test disks, with the BARs and capabilities
/// the drivers rely on.
pub fn check_pci() {
    /// Device, function, vendor, device ID, class.
    type Function = (u8, u8, u16, u16, (u8, u8, u8));
    let expected: [Function; 8] = [
        (0x00, 0, 0x8086, 0x29c0, (0x06, 0x00, 0x00)),
        (0x01, 0, 0x1234, 0x1111, (0x03, 0x00, 0x00)),
        (0x02, 0, 0x8086, 0x10d3, (0x02, 0x00, 0x00)),
        (0x03, 0, 0x1b36, 0x0010, (0x01, 0x08, 0x02)),
        (0x04, 0, 0x1b36, 0x0010, (0x01, 0x08, 0x02)),
        (0x1f, 0, 0x8086, 0x2918, (0x06, 0x01, 0x00)),
        (0x1f, 2, 0x8086, 0x2922, (0x01, 0x06, 0x01)),
        (0x1f, 3, 0x8086, 0x2930, (0x0c, 0x05, 0x00)),
    ];
    let devices = pci::devices();
    let found: Vec<_> = devices
        .iter()
        .map(|device| {
            let address = device.address();
            (
                address.device,
                address.function,
                device.vendor,
                device.device,
                device.class,
            )
        })
        .collect();
    assert_eq!(
        found, expected,
        "self-test pci: other functions than q35 has"
    );
    assert!(devices.iter().all(|device| device.address().bus == 0));

    for nvme in devices.iter().filter(|device| device.class == (1, 8, 2)) {
        let bar = nvme.bars[0].expect("self-test pci: NVMe without BAR 0");
        assert_eq!(bar.kind, BarKind::Memory64, "self-test pci: NVMe BAR 0");
        assert!(bar.size.is_power_of_two() && bar.size >= 0x2000);
        assert!(nvme.capability(pci::CAPABILITY_MSIX).is_some());
    }
    let ahci = &devices[6];
    let abar = ahci.bars[5].expect("self-test pci: AHCI without BAR 5");
    assert_eq!((abar.kind, abar.size), (BarKind::Memory32, 0x1000));
    let io = ahci.bars[4].expect("self-test pci: AHCI without BAR 4");
    assert_eq!((io.kind, io.size), (BarKind::Io, 0x20));
    assert!(ahci.capability(pci::CAPABILITY_MSI).is_some());
    log::info!("self-test pci: ok ({} functions)", devices.len());
}

/// The block layer on its own: CRC32, bounds checks that must not overflow, and buffers.
pub fn check_block_layer() {
    // The standard check value of this CRC32.
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926, "self-test block: CRC32");
    assert_eq!(crc32(b""), 0);

    // (lba, count, blocks, allowed). The overflow cases would pass a naive
    // `lba + count <= blocks`, because the sum wraps around to a small number.
    let cases = [
        (0, 0, 0, true),
        (99, 1, 100, true),
        (0, 100, 100, true),
        (100, 0, 100, true),
        (99, 2, 100, false),
        (0, 101, 100, false),
        (u64::MAX, 1, 100, false),
        (u64::MAX, 2, 100, false),
        (2, u64::MAX, 100, false),
        (1, u64::MAX, u64::MAX, false),
        (0, u64::MAX, u64::MAX, true),
        (u64::MAX - 1, 2, u64::MAX, false),
    ];
    for (lba, count, blocks, allowed) in cases {
        let result = block::check_range(lba, count, blocks);
        assert_eq!(
            result.is_ok(),
            allowed,
            "self-test block: {count} blocks at {lba} of {blocks}"
        );
        if !allowed {
            assert_eq!(result, Err(EIO));
        }
    }

    // A buffer that starts 8 bytes before the end of its first page.
    let mut buffer = DmaBuffer::new(4088, 24).expect("out of memory");
    let data: Vec<u8> = (1..=24).collect();
    buffer.write(0, &data);
    let mut back = [0; 24];
    buffer.read(0, &mut back);
    assert_eq!(&back[..], &data[..], "self-test block: buffer across pages");
    let pieces: Vec<(u64, usize)> = buffer
        .pieces(0, 24)
        .map(|(address, length)| (address.0 % 4096, length))
        .collect();
    assert_eq!(pieces, [(4088, 8), (0, 16)]);
    assert_eq!(DmaBuffer::new(2, 512).err(), Some(EINVAL));
    assert_eq!(DmaBuffer::new(4096, 512).err(), Some(EINVAL));
    log::info!("self-test block layer: ok");
}

/// The disks: what the NVMe driver and the GPT reader found, reads of the pattern in every
/// shape the driver handles, and requests outside a disk or partition.
pub fn check_disks() {
    let names: Vec<String> = block::devices()
        .iter()
        .map(|device| String::from(device.name()))
        .collect();
    assert_eq!(
        names,
        [
            "nvme0n1",
            "nvme0n1p1",
            "nvme0n1p2",
            "nvme0n1p3",
            "nvme1n1",
            "nvme1n1p1",
            "nvme1n1p2",
            "nvme1n1p3"
        ],
        "self-test disks: other block devices than expected"
    );

    for (disk_name, from_backup) in [("nvme0n1", false), ("nvme1n1", true)] {
        let disk = device(disk_name);
        assert_eq!((disk.blocks(), disk.block_size()), (DISK_BLOCKS, 512));
        assert!(
            disk.writable(),
            "self-test disks: {disk_name} is a QEMU disk"
        );
        let table = gpt::read(&*disk).expect("self-test disks: no GPT");
        assert_eq!(table.primary_problem.is_some(), from_backup, "{disk_name}");
        assert_eq!(guid(&table.disk_guid), DISK_GUID);
        assert_eq!(table.partitions.len(), 3);
        for (index, (entry, (label, first, last))) in
            table.partitions.iter().zip(PARTITIONS).enumerate()
        {
            let number = index as u32 + 1;
            assert_eq!(entry.number, number);
            assert_eq!(
                (entry.name.as_str(), entry.first_lba, entry.last_lba),
                (label, first, last)
            );
            assert_eq!(guid(&entry.type_guid), LINUX_FILESYSTEM);
            assert_eq!(
                guid(&entry.unique_guid),
                format!("4F434852-4100-4000-8000-00000000000{number}")
            );
            let partition = device(&format!("{disk_name}p{number}"));
            assert_eq!(partition.blocks(), last - first + 1);
        }
    }

    for name in ["nvme0n1", "nvme1n1"] {
        check_reads(name);
        check_bounds(name);
    }
    // Reading allocates frames for buffers and PRP lists; all of them must come back.
    let free = ochra_frame::mm::frames::stats().free;
    check_reads("nvme1n1");
    assert_eq!(
        ochra_frame::mm::frames::stats().free,
        free,
        "self-test disks: reading leaked frames"
    );
    log::info!("self-test disks: ok");
}

/// Reads of the pattern partition at many offsets and sizes: within a page, across a page
/// boundary (PRP2 is the second page), over three or more pages (a PRP list), larger than
/// nvme0's limit per command (512 KiB) and many times larger than nvme1's (16 KiB), so they
/// are split; and through the whole disk, across the partition's start.
fn check_reads(disk: &str) {
    let partition = device(&format!("{disk}p1"));
    // (offset of the data in the buffer's first page, first block, blocks)
    let reads = [
        (0, 0, 1),
        (3584, 5, 2),
        (4092, 3, 1),
        (512, 17, 16),
        (0, 100, 128),
        (1024, 1000, 1200),
        (0, PATTERN_BLOCKS - 4, 4),
    ];
    for (offset, lba, blocks) in reads {
        let bytes = read(&*partition, offset, lba, blocks);
        check_pattern(&bytes, (PATTERN_START + lba) * 512, disk);
    }

    // Two blocks before the partition (zeros), two of its first.
    let whole = device(disk);
    let bytes = read(&*whole, 0, PATTERN_START - 2, 4);
    assert!(bytes[..1024].iter().all(|byte| *byte == 0));
    check_pattern(&bytes[1024..], PATTERN_START * 512, disk);
}

/// Requests that reach past the end of a partition or disk are refused, also when
/// `lba + count` overflows, and a length that is not whole blocks too.
fn check_bounds(disk: &str) {
    let partition = device(&format!("{disk}p1"));
    let whole = device(disk);
    let one = |device: &dyn BlockDevice, lba: u64, blocks: usize| {
        let mut buffer = DmaBuffer::new(0, blocks * 512).expect("out of memory");
        device.read(lba, &mut buffer)
    };
    for (device, blocks) in [(&*partition, PATTERN_BLOCKS), (&*whole, DISK_BLOCKS)] {
        assert_eq!(one(device, blocks - 1, 1), Ok(()));
        assert_eq!(one(device, blocks - 1, 2), Err(EIO));
        assert_eq!(one(device, blocks, 1), Err(EIO));
        assert_eq!(one(device, u64::MAX, 1), Err(EIO));
        // `u64::MAX + 2` wraps to 1: a naive check would read block 1.
        assert_eq!(one(device, u64::MAX, 2), Err(EIO));
    }
    // On the disk, the partition's start plus this block wraps around to block 0: the
    // partition must refuse it before adding its start.
    assert_eq!(
        one(&*partition, u64::MAX - (PATTERN_START - 1), 1),
        Err(EIO)
    );
    let mut odd = DmaBuffer::new(0, 100).expect("out of memory");
    assert_eq!(whole.read(0, &mut odd), Err(EINVAL));
}

/// How many of the reader tasks are done; see [`spawn_readers`].
static READERS_DONE: AtomicU32 = AtomicU32::new(0);
pub const READERS: u32 = 3;

/// Several tasks read both disks at once, at offsets that differ per task and round: they
/// share each controller's I/O queue, and every one must get its own data.
pub fn spawn_readers() {
    fn reader(number: u64) -> ! {
        const ROUNDS: u64 = 40;
        for round in 0..ROUNDS {
            let disk = if round % 2 == 0 { "nvme0n1" } else { "nvme1n1" };
            let partition = device(&format!("{disk}p1"));
            // A spread of places and sizes, different for every task.
            let mix = (number * 7919 + round * 104_729) % (PATTERN_BLOCKS - 64);
            let blocks = 1 + mix % 48;
            let offset = (mix as usize * 4) % 4096;
            let bytes = read(&*partition, offset, mix, blocks);
            check_pattern(&bytes, (PATTERN_START + mix) * 512, disk);
        }
        log::info!("self-test disk reader {number}: {ROUNDS} reads checked");
        READERS_DONE.fetch_add(1, Ordering::Release);
        crate::sched::exit_current()
    }
    fn reader_1() -> ! {
        reader(1)
    }
    fn reader_2() -> ! {
        reader(2)
    }
    fn reader_3() -> ! {
        reader(3)
    }
    crate::sched::spawn("reader 1", reader_1);
    crate::sched::spawn("reader 2", reader_2);
    crate::sched::spawn("reader 3", reader_3);
}

pub fn readers_finished() -> bool {
    READERS_DONE.load(Ordering::Acquire) == READERS
}

fn device(name: &str) -> Arc<dyn BlockDevice> {
    block::find(name).unwrap_or_else(|| panic!("self-test disks: no {name}"))
}

/// Reads `blocks` blocks at `lba` into a buffer whose data starts at `offset` in its first
/// page, and returns the bytes.
fn read(device: &dyn BlockDevice, offset: usize, lba: u64, blocks: u64) -> Vec<u8> {
    let length = blocks as usize * 512;
    let mut buffer = DmaBuffer::new(offset, length).expect("out of memory");
    device.read(lba, &mut buffer).unwrap_or_else(|errno| {
        panic!(
            "self-test disks: {} blocks at {lba} of {} failed (errno {errno})",
            blocks,
            device.name()
        )
    });
    let mut bytes = alloc::vec![0; length];
    buffer.read(0, &mut bytes);
    bytes
}

/// Checks that `bytes`, read from byte `start` of the disk, are the pattern.
fn check_pattern(bytes: &[u8], start: u64, disk: &str) {
    for (index, word) in bytes.as_chunks::<8>().0.iter().enumerate() {
        let offset = start + 8 * index as u64;
        assert_eq!(
            u64::from_le_bytes(*word),
            pattern(offset),
            "self-test disks: wrong data at byte {offset} of {disk}"
        );
    }
}

/// A GUID as text. GPT stores the first three fields little-endian, the rest as bytes.
fn guid(bytes: &[u8; 16]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        u16::from_le_bytes([bytes[4], bytes[5]]),
        u16::from_le_bytes([bytes[6], bytes[7]]),
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}
