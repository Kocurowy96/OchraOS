// SPDX-License-Identifier: GPL-2.0-only

//! Self-tests of ACPI, PCI, the block layer, GPT and the NVMe and AHCI drivers, against the
//! machine `cargo xtask test` starts: QEMU's q35 with two NVMe test disks, the boot image on
//! SATA port 0 and two SATA test disks (`xtask/src/disk.rs` and `qemu.rs`, whose layout,
//! pattern and filesystem these tests repeat; they must change together).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::block::gpt;
use crate::block::{self, BlockDevice, DmaBuffer, crc32::crc32};
use crate::errno::{EINVAL, EIO, EPERM};
use crate::pci::{self, BarKind};

/// The test disks' layout (`xtask/src/disk.rs`).
const DISK_BLOCKS: u64 = 131_072;
const PATTERN_START: u64 = 2048;
const PATTERN_BLOCKS: u64 = 32_768;
const LINUX_FILESYSTEM: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
/// The GUIDs of test disk `disk` (its index in [`TEST_DISKS`]): the disk's own (`number`
/// 0) and its partitions' (`xtask/src/disk.rs`, `layout`).
fn test_guid(disk: usize, number: u32) -> String {
    format!("4F434852-4100-4000-8000-0000000000{disk}{number}")
}
const PARTITIONS: [(&str, u64, u64); 3] = [
    ("ochra-pattern", 2048, 34_815),
    ("ochra-scratch", 34_816, 51_199),
    ("ochra-root", 51_200, 129_023),
];

/// The word at byte `offset` of the pattern partition (`disk::pattern` in xtask).
fn pattern(offset: u64) -> u64 {
    (offset ^ 0x4f43_4852_4100_0000).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// What the write test puts at byte `offset` of the scratch partition (`disk::written` in
/// xtask): unlike the pattern, so a write that lands in the wrong partition is noticed.
fn written(offset: u64) -> u64 {
    pattern(offset) ^ 0x5343_5241_5443_4821
}

/// Partition 2, "ochra-scratch".
const SCRATCH_START: u64 = 34_816;
const SCRATCH_BLOCKS: u64 = 16_384;

/// The ext4 filesystem on partition 3 (`xtask/src/ext4.rs`): its UUID, label, inodes, and
/// blocks of 4 KiB.
const EXT4_UUID: [u8; 16] = [
    0x4f, 0x43, 0x48, 0x52, 0x41, 0x00, 0x40, 0x00, 0x80, 0x00, 0, 0, 0, 0, 0, 0xe4,
];
const EXT4_LABEL: &[u8] = b"ochra-root";
const EXT4_INODES: u32 = 8192;
const EXT4_BLOCKS: u32 = 77_824 * 512 / 4096;

/// The large disk (`disk::BIG_SECTORS` in xtask): block numbers above 2^32. It is zeros
/// but for these blocks, which hold the pattern of their byte offsets (`disk::BIG_MARKERS`),
/// each with another byte of its number set.
const BIG_BLOCKS: u64 = (1 << 32) + (1 << 25);
const BIG_MARKERS: [u64; 4] = [
    5,
    (1 << 24) + 3,
    (1 << 32) + (1 << 24) + (1 << 16) + (1 << 8) + 7,
    BIG_BLOCKS - 1,
];

/// The test disks 0 to 3: name, whether it may be written, whether its primary GPT
/// header is damaged. nvme1 claims to be Intel's and sdc has a model other than QEMU's: real disks
/// as far as the kernel knows, so never written.
const TEST_DISKS: [(&str, bool, bool); 4] = [
    ("nvme0n1", true, false),
    ("nvme1n1", false, true),
    ("sdb", true, false),
    ("sdc", false, false),
];

/// The writes, as (offset of the data in the buffer's first page, first block of the
/// partition, blocks): inside a page, across a page boundary, ending 4 bytes past one, a PRP
/// list, larger than nvme0's and the AHCI driver's limits per command, the partition's last
/// block. `xtask` checks
/// afterwards, in the image file, that exactly these blocks changed (`disk::WRITES`).
const WRITES: [(usize, u64, u64); 6] = [
    (0, 0, 1),
    (3584, 8, 2),
    (4092, 20, 1),
    (512, 100, 16),
    (1024, 1000, 1200),
    (0, SCRATCH_BLOCKS - 1, 1),
];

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
    let expected: [Function; 9] = [
        (0x00, 0, 0x8086, 0x29c0, (0x06, 0x00, 0x00)),
        (0x01, 0, 0x1234, 0x1111, (0x03, 0x00, 0x00)),
        (0x02, 0, 0x8086, 0x10d3, (0x02, 0x00, 0x00)),
        (0x03, 0, 0x1b36, 0x0010, (0x01, 0x08, 0x02)),
        // QEMU's NVMe with `use-intel-id`: a disk the kernel must not write.
        (0x04, 0, 0x8086, 0x5845, (0x01, 0x08, 0x02)),
        // The filesystems `/checks/write` changes (`xtask/src/written.rs`).
        (0x05, 0, 0x1b36, 0x0010, (0x01, 0x08, 0x02)),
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
    let ahci = devices
        .iter()
        .find(|device| device.class == (1, 6, 1))
        .expect("self-test pci: no AHCI controller");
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

/// The disks: what the NVMe and AHCI drivers and the GPT reader found, reads of the pattern
/// in every shape the drivers handle, requests outside a disk or partition, writes, the ext4
/// superblock, and recovery from an error the device reports.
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
            "nvme1n1p3",
            "nvme1n2",
            "nvme2n1",
            "nvme2n2",
            "nvme2n3",
            "sda",
            "sdb",
            "sdb1",
            "sdb2",
            "sdb3",
            "sdc",
            "sdc1",
            "sdc2",
            "sdc3",
            "sdd",
            "sde"
        ],
        "self-test disks: other block devices than expected"
    );
    let numbers: Vec<(String, u32, u32)> = block::nodes()
        .iter()
        .map(|node| (String::from(node.device.name()), node.major, node.minor))
        .filter(|(name, _, _)| name.starts_with("sd"))
        .collect();
    let expected: Vec<(String, u32, u32)> = [
        ("sda", 0),
        ("sdb", 16),
        ("sdb1", 17),
        ("sdb2", 18),
        ("sdb3", 19),
        ("sdc", 32),
        ("sdc1", 33),
        ("sdc2", 34),
        ("sdc3", 35),
        ("sdd", 48),
        ("sde", 64),
    ]
    .iter()
    .map(|(name, minor)| (String::from(*name), 8, *minor))
    .collect();
    assert_eq!(numbers, expected, "self-test disks: SATA device numbers");
    for (index, name) in [
        (0, "sda"),
        (25, "sdz"),
        (26, "sdaa"),
        (701, "sdzz"),
        (702, "sdaaa"),
    ] {
        assert_eq!(block::scsi_disk_name(index), name);
    }

    // The boot image on SATA port 0: a FAT32 filesystem without a partition table.
    let boot = read(&*device("sda"), 0, 0, 1);
    assert_eq!(
        &boot[510..512],
        &[0x55, 0xaa],
        "self-test disks: sda boot sector"
    );
    assert_eq!(
        &boot[82..90],
        b"FAT32   ",
        "self-test disks: sda is not FAT32"
    );

    for (index, (disk_name, writable, from_backup)) in TEST_DISKS.into_iter().enumerate() {
        let disk = device(disk_name);
        assert_eq!((disk.blocks(), disk.block_size()), (DISK_BLOCKS, 512));
        assert_eq!(
            disk.writable(),
            writable,
            "self-test disks: {disk_name} writable"
        );
        let table = gpt::read(&*disk).expect("self-test disks: no GPT");
        assert_eq!(table.primary_problem.is_some(), from_backup, "{disk_name}");
        assert_eq!(guid(&table.disk_guid), test_guid(index, 0));
        assert_eq!(table.partitions.len(), 3);
        for (position, (entry, (label, first, last))) in
            table.partitions.iter().zip(PARTITIONS).enumerate()
        {
            let number = position as u32 + 1;
            assert_eq!(entry.number, number);
            assert_eq!(
                (entry.name.as_str(), entry.first_lba, entry.last_lba),
                (label, first, last)
            );
            assert_eq!(guid(&entry.type_guid), LINUX_FILESYSTEM);
            assert_eq!(guid(&entry.unique_guid), test_guid(index, number));
            let partition = device(&partition_name(disk_name, number));
            assert_eq!(partition.blocks(), last - first + 1);
        }
    }

    for (name, writable, _) in TEST_DISKS {
        check_reads(name);
        check_bounds(name);
        check_ext4(name);
        if writable {
            check_writes(name);
        }
    }
    // Disks that are not QEMU's refuse before anything reaches the controller.
    let write = |device: &dyn BlockDevice| {
        let mut buffer = DmaBuffer::new(0, 512).expect("out of memory");
        device.write(0, &mut buffer)
    };
    for name in ["nvme1n1", "sdc"] {
        assert_eq!(write(&*device(&partition_name(name, 2))), Err(EPERM));
        assert_eq!(write(&*device(name)), Err(EPERM));
        assert_eq!(device(name).flush(), Ok(()));
    }
    check_recovery("sdb");
    for name in ["nvme1n2", "sdd"] {
        check_big(name);
    }
    // Reading allocates frames for buffers, PRP lists and the like; all of them must come
    // back.
    for name in ["nvme1n1", "sdc"] {
        let free = ochra_frame::mm::frames::stats().free;
        check_reads(name);
        assert_eq!(
            ochra_frame::mm::frames::stats().free,
            free,
            "self-test disks: reading {name} leaked frames"
        );
    }
    check_cache();
    log::info!("self-test disks: ok");
}

/// Linux's partition names: `nvme0n1p1`, but `sdb1`.
fn partition_name(disk: &str, number: u32) -> String {
    if disk.ends_with(|c: char| c.is_ascii_digit()) {
        format!("{disk}p{number}")
    } else {
        format!("{disk}{number}")
    }
}

/// The superblock of the ext4 filesystem `xtask` made on partition 3 with `mkfs.ext4`:
/// 1024 bytes at byte 1024 of the partition.
fn check_ext4(disk: &str) {
    let bytes = read(&*device(&partition_name(disk, 3)), 0, 2, 2);
    let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let u32_at =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    assert_eq!(
        u16_at(56),
        0xef53,
        "self-test ext4: no ext4 magic on {disk}"
    );
    assert_eq!(u32_at(0), EXT4_INODES, "self-test ext4: inodes on {disk}");
    assert_eq!(u32_at(4), EXT4_BLOCKS, "self-test ext4: blocks on {disk}");
    // The block size is 1024 << this.
    assert_eq!(u32_at(24), 2, "self-test ext4: block size on {disk}");
    assert_eq!(bytes[104..120], EXT4_UUID, "self-test ext4: UUID on {disk}");
    let label = &bytes[120..136];
    let length = label.iter().position(|byte| *byte == 0).unwrap_or(16);
    assert_eq!(
        &label[..length],
        EXT4_LABEL,
        "self-test ext4: label on {disk}"
    );
}

/// The large disk: its size, the markers (a block number that lost a byte on the way would
/// read zeros), a read across a marker, and its end.
fn check_big(name: &str) {
    let disk = device(name);
    assert_eq!(
        (disk.blocks(), disk.block_size(), disk.writable()),
        (BIG_BLOCKS, 512, false),
        "self-test disks: {name}"
    );
    assert!(gpt::read(&*disk).is_err(), "self-test disks: GPT on {name}");
    for lba in BIG_MARKERS {
        check_pattern(&read(&*disk, 0, lba, 1), lba * 512, name);
    }
    // Two zero blocks, the marker, one zero block.
    let around = BIG_MARKERS[2] - 2;
    let bytes = read(&*disk, 1024, around, 4);
    assert!(
        bytes[..1024]
            .iter()
            .chain(&bytes[1536..])
            .all(|byte| *byte == 0)
    );
    check_pattern(&bytes[1024..1536], BIG_MARKERS[2] * 512, name);
    let mut buffer = DmaBuffer::new(0, 512).expect("out of memory");
    assert_eq!(disk.read(BIG_BLOCKS, &mut buffer), Err(EIO));
}

/// An error the disk itself reports: a read past its end, sent straight to the driver,
/// fails with `EIO`; the port is recovered (stopped, its errors cleared, started) and reads
/// work again. (QEMU's HBA keeps going after an error where a real one stops the port, so
/// this shows that recovery runs and works, not that it is needed.)
fn check_recovery(disk: &str) {
    let (_, before) = crate::ahci::port_state(disk).expect("self-test disks: no SATA disk");
    assert_eq!(crate::ahci::read_past_the_end(disk), Err(EIO));
    assert_eq!(
        crate::ahci::port_state(disk),
        Some((false, before + 1)),
        "self-test disks: {disk} not recovered once"
    );
    check_reads(disk);
    log::info!("self-test ahci error recovery: ok ({disk})");
}

/// Reads of the pattern partition at many offsets and sizes: within a page, across a page
/// boundary (PRP2 is the second page), over three or more pages (a PRP list, many PRDT
/// entries), larger than nvme0's limit per command (512 KiB) and the AHCI driver's (256
/// KiB), and many times larger than nvme1's (16 KiB), so they are split; and through the
/// whole disk, across the partition's start.
fn check_reads(disk: &str) {
    let partition = device(&partition_name(disk, 1));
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
    let partition = device(&partition_name(disk, 1));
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

/// Writes to the scratch partition of `disk` in every shape the driver handles, flushes, and
/// reads it all back; writes outside the partition or disk are refused.
fn check_writes(disk: &str) {
    let scratch = device(&partition_name(disk, 2));
    assert_eq!(scratch.blocks(), SCRATCH_BLOCKS);
    for (offset, lba, blocks) in WRITES {
        let length = blocks as usize * 512;
        let mut buffer = DmaBuffer::new(offset, length).expect("out of memory");
        let start = (SCRATCH_START + lba) * 512;
        let data: Vec<u8> = (start..start + length as u64)
            .step_by(8)
            .flat_map(|offset| written(offset).to_le_bytes())
            .collect();
        buffer.write(0, &data);
        scratch.write(lba, &mut buffer).unwrap_or_else(|errno| {
            panic!("self-test disks: writing {blocks} blocks at {lba} failed (errno {errno})")
        });
    }
    assert_eq!(scratch.flush(), Ok(()));
    for (offset, lba, blocks) in WRITES {
        let bytes = read(&*scratch, offset, lba, blocks);
        for (index, word) in bytes.as_chunks::<8>().0.iter().enumerate() {
            let at = (SCRATCH_START + lba) * 512 + 8 * index as u64;
            assert_eq!(
                u64::from_le_bytes(*word),
                written(at),
                "self-test disks: wrong data read back at byte {at}"
            );
        }
    }

    let write = |device: &dyn BlockDevice, lba: u64, blocks: usize| {
        let mut buffer = DmaBuffer::new(0, blocks * 512).expect("out of memory");
        device.write(lba, &mut buffer)
    };
    // Past the end of the partition (into partition 3 on the disk), and overflowing.
    assert_eq!(write(&*scratch, SCRATCH_BLOCKS - 1, 2), Err(EIO));
    assert_eq!(write(&*scratch, u64::MAX, 2), Err(EIO));
    assert_eq!(write(&*device(disk), DISK_BLOCKS, 1), Err(EIO));
}

/// The block cache, through the nodes `/dev` uses: reads at any byte offset, a read larger
/// than the cache, and a write that reaches the disk only on `write_back`. Runs before the
/// scheduler, so the `writeback` task cannot write anything back in between.
fn check_cache() {
    let pattern_node = block::find_node("nvme0n1p1").expect("self-test cache: no nvme0n1p1");
    let cache = &pattern_node.cache;
    let free = ochra_frame::mm::frames::stats().free;
    assert_eq!(cache.pages(), 0, "self-test cache: pages before any use");

    // Within a page, ending exactly at a page boundary, across one, across several, and
    // one byte (each relative to the partition's start, which is not page-aligned on the
    // disk: 2048 blocks of 512 bytes is 256 pages).
    for (offset, length) in [(5, 3), (4090, 6), (4093, 10), (12_345, 20_000), (1, 1)] {
        let mut bytes = alloc::vec![0; length];
        cache
            .read(pattern_node.start + offset, &mut bytes)
            .expect("self-test cache: read failed");
        check_pattern_bytes(&bytes, PATTERN_START * 512 + offset, "nvme0n1p1");
    }

    // The whole partition, 16 MiB, in 64 KiB pieces: twice what the cache keeps.
    let mut piece = alloc::vec![0; 65_536];
    for at in (0..PATTERN_BLOCKS * 512).step_by(piece.len()) {
        cache
            .read(pattern_node.start + at, &mut piece)
            .expect("self-test cache: read failed");
        check_pattern_bytes(&piece, PATTERN_START * 512 + at, "nvme0n1p1");
    }
    assert!(
        cache.pages() <= block::cache::MAX_PAGES,
        "self-test cache: {} pages kept",
        cache.pages()
    );

    // A write goes to the cache only. Inside the fifth of `WRITES`, so the bytes it leaves
    // there in the end are `written` again (xtask checks the image afterwards).
    let scratch_node = block::find_node("nvme0n1p2").expect("self-test cache: no nvme0n1p2");
    assert!(
        Arc::ptr_eq(&scratch_node.cache, cache),
        "one cache per disk"
    );
    let (offset, length) = (1500 * 512 + 100, 9000);
    let at = (SCRATCH_START * 512) + offset;
    let words = |change: u64| -> Vec<u8> {
        (at & !7..at + length + 8)
            .step_by(8)
            .flat_map(|word| (written(word) ^ change).to_le_bytes())
            .skip((at % 8) as usize)
            .take(length as usize)
            .collect()
    };
    let (old, new) = (words(0), words(u64::MAX));
    let on_disk = || {
        let first = offset / 512;
        let blocks = (offset + length).div_ceil(512) - first;
        let bytes = read(&*device("nvme0n1p2"), 0, first, blocks);
        let skip = (offset - first * 512) as usize;
        bytes[skip..skip + length as usize].to_vec()
    };
    cache
        .write(scratch_node.start + offset, &new)
        .expect("self-test cache: write failed");
    let mut back = alloc::vec![0; length as usize];
    cache
        .read(scratch_node.start + offset, &mut back)
        .expect("self-test cache: read failed");
    assert!(
        back == new,
        "self-test cache: the written bytes are not read back"
    );
    assert!(
        on_disk() == old,
        "self-test cache: the write reached the disk at once"
    );

    // When memory is short, clean pages that were not used lately go, up to the number asked
    // for. The dirty ones stay, although 200 others were used since.
    let mut read_pages = || {
        for at in (0..200 * 4096).step_by(piece.len()) {
            cache
                .read(pattern_node.start + at, &mut piece)
                .expect("self-test cache: read failed");
            check_pattern_bytes(&piece, PATTERN_START * 512 + at, "nvme0n1p1");
        }
    };
    read_pages();
    let (loaded, _) = block::cached();
    assert_eq!(cache.evict(10), 10, "self-test cache: evicted");
    let evicted = 10 + cache.evict(u64::MAX);
    assert!(evicted > 1000, "self-test cache: only {evicted} evicted");
    assert_eq!(block::cached().0, loaded - evicted);
    cache
        .read(scratch_node.start + offset, &mut back)
        .expect("self-test cache: read failed");
    assert!(back == new, "self-test cache: a dirty page was evicted");
    assert!(on_disk() == old, "self-test cache: evict wrote to the disk");
    read_pages();
    assert_eq!(cache.write_back(), Ok(()));
    assert!(
        on_disk() == new,
        "self-test cache: write_back did not write"
    );
    // And back to what xtask expects in the image.
    cache
        .write(scratch_node.start + offset, &old)
        .expect("self-test cache: write failed");
    assert_eq!(cache.write_back(), Ok(()));
    assert!(
        on_disk() == old,
        "self-test cache: write_back did not write"
    );

    // `BLKFLSBUF`: nothing is in use, so every page goes, with its frame.
    assert_eq!(cache.drop_pages(), Ok(()));
    assert_eq!(
        cache.pages(),
        0,
        "self-test cache: pages left after drop_pages"
    );
    assert_eq!(
        ochra_frame::mm::frames::stats().free,
        free,
        "self-test cache: dropped pages kept their frames"
    );
    log::info!("self-test block cache: ok");
}

/// How many of the reader tasks are done; see [`spawn_readers`].
static READERS_DONE: AtomicU32 = AtomicU32::new(0);
/// Set once every reader is done and the interrupts are checked.
static READERS_CHECKED: AtomicBool = AtomicBool::new(false);
const READERS: u32 = 3;

/// Several tasks read the four test disks at once, at offsets that differ per task and
/// round: they share each NVMe controller's I/O queue and each SATA port, and every one
/// must get its own data.
pub fn spawn_readers() {
    fn reader(number: u64) -> ! {
        const ROUNDS: u64 = 40;
        for round in 0..ROUNDS {
            let disk = TEST_DISKS[(round % 4) as usize].0;
            let partition = device(&partition_name(disk, 1));
            // A spread of places and sizes, different for every task.
            let mix = (number * 7919 + round * 104_729) % (PATTERN_BLOCKS - 64);
            let blocks = 1 + mix % 48;
            let offset = (mix as usize * 4) % 4096;
            let bytes = read(&*partition, offset, mix, blocks);
            check_pattern(&bytes, (PATTERN_START + mix) * 512, disk);
        }
        log::info!("self-test disk reader {number}: {ROUNDS} reads checked");
        // The last reader checks the interrupts, then reports all of them done.
        if READERS_DONE.fetch_add(1, Ordering::AcqRel) + 1 == READERS {
            check_interrupts();
            READERS_CHECKED.store(true, Ordering::Release);
        }
        super::end_background_task()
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
    super::start_in_background("reader 1", reader_1);
    super::start_in_background("reader 2", reader_2);
    super::start_in_background("reader 3", reader_3);
}

/// The readers ran as tasks, so their commands completed by MSI-X or MSI interrupt, not by
/// polling (a lost interrupt would only show as slowness: the tick wakes the waiting task
/// too).
fn check_interrupts() {
    let sources = crate::irq::sources();
    let mut counts = Vec::new();
    for name in ["nvme0q1", "nvme1q1", "ahci0"] {
        let count = sources
            .iter()
            .find(|(_, source, _)| source == name)
            .map(|(_, _, count)| *count)
            .unwrap_or_else(|| panic!("self-test disks: no interrupt vector for {name}"));
        assert!(count > 0, "self-test disks: no interrupts from {name}");
        counts.push(format!("{name} {count}"));
    }
    log::info!("self-test disk interrupts: ok ({})", counts.join(", "));
}

pub fn readers_finished() -> bool {
    READERS_CHECKED.load(Ordering::Acquire)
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

/// Checks that `bytes`, read from byte `start` of the disk (any byte, not only a word's
/// first), are the pattern.
fn check_pattern_bytes(bytes: &[u8], start: u64, disk: &str) {
    for (index, byte) in bytes.iter().enumerate() {
        let offset = start + index as u64;
        let word = pattern(offset & !7).to_le_bytes();
        assert_eq!(
            *byte,
            word[(offset % 8) as usize],
            "self-test cache: wrong byte at {offset} of {disk}"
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
