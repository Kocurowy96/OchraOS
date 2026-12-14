// SPDX-License-Identifier: GPL-2.0-only

//! The GUID partition table (UEFI specification 2.10, chapter 5).
//!
//! ```text
//! LBA 0        protective MBR: one partition of type 0xEE over the whole disk, so tools
//!              that know only MBR see the disk as full
//! LBA 1        primary header: where the entries are, the usable blocks, CRC32s
//! LBA 2…       partition entries (usually 128 of 128 bytes)
//! …            partitions
//! last LBAs    a copy of the entries, then the backup header in the very last block
//! ```
//!
//! Each header carries a CRC32 of itself and one of the entry array, so a damaged copy is
//! noticed; the backup is then used instead.

use alloc::string::String;
use alloc::vec::Vec;

use log::warn;

use super::crc32::crc32;
use super::{BlockDevice, DmaBuffer};

/// Header fields, at these byte offsets in its block.
const SIGNATURE: &[u8; 8] = b"EFI PART";
const REVISION_1: u32 = 0x0001_0000;
/// The smallest header (the fields up to the entries' CRC32).
const MIN_HEADER_SIZE: u32 = 92;
const MIN_ENTRY_SIZE: u32 = 128;
/// Entry arrays larger than this are refused (the usual one is 16 KiB).
const MAX_ENTRIES_BYTES: u64 = 1024 * 1024;

/// One used partition entry.
#[cfg_attr(
    not(feature = "selftest"),
    expect(dead_code, reason = "only the self-tests check the GUIDs for now")
)]
pub struct Entry {
    /// Linux's partition number: the entry's index in the array, plus 1.
    pub number: u32,
    pub type_guid: [u8; 16],
    pub unique_guid: [u8; 16],
    pub first_lba: u64,
    /// Inclusive.
    pub last_lba: u64,
    pub name: String,
}

#[cfg_attr(
    not(feature = "selftest"),
    expect(dead_code, reason = "only the self-tests check the GUIDs for now")
)]
pub struct Table {
    pub disk_guid: [u8; 16],
    /// Why the primary header or its entries were not used, if the backup was.
    pub primary_problem: Option<&'static str>,
    pub partitions: Vec<Entry>,
}

/// The fields of a header that passed its checks.
struct Header {
    disk_guid: [u8; 16],
    first_usable: u64,
    last_usable: u64,
    entries_lba: u64,
    entry_count: u32,
    entry_size: u32,
    entries_crc: u32,
}

/// A GUID as Linux writes it (`%pUl`): lowercase, the first three fields stored
/// little-endian, the other two as bytes (`0fc63daf-8483-4772-8e79-3d69d8477de4`).
pub fn guid_text(bytes: &[u8; 16]) -> String {
    let [a0, a1, a2, a3, b0, b1, c0, c1, rest @ ..] = *bytes;
    let mut text = alloc::format!(
        "{:08x}-{:04x}-{:04x}-",
        u32::from_le_bytes([a0, a1, a2, a3]),
        u16::from_le_bytes([b0, b1]),
        u16::from_le_bytes([c0, c1])
    );
    for (index, byte) in rest.iter().enumerate() {
        if index == 2 {
            text.push('-');
        }
        text.push_str(&alloc::format!("{byte:02x}"));
    }
    text
}

/// Reads the GPT of `disk`, or says why it has none.
pub fn read(disk: &dyn BlockDevice) -> Result<Table, &'static str> {
    let mbr = read_blocks(disk, 0, 1)?;
    if !is_protective_mbr(&mbr) {
        return Err("no protective MBR");
    }

    let primary = read_header(disk, 1).and_then(|header| {
        let entries = read_entries(disk, &header)?;
        Ok((header, entries))
    });
    let (header, entries, primary_problem) = match primary {
        Ok((header, entries)) => (header, entries, None),
        Err(problem) => {
            let last = disk.blocks().checked_sub(1).ok_or("the disk is empty")?;
            let header = read_header(disk, last)
                .map_err(|_| "both GPT headers (or their entries) are bad")?;
            let entries = read_entries(disk, &header)
                .map_err(|_| "both GPT headers (or their entries) are bad")?;
            (header, entries, Some(problem))
        }
    };

    let mut partitions: Vec<Entry> = Vec::new();
    for (index, bytes) in entries.chunks_exact(header.entry_size as usize).enumerate() {
        let Some(entry) = parse_entry(index as u32 + 1, bytes) else {
            continue;
        };
        let inside = header.first_usable <= entry.first_lba && entry.last_lba <= header.last_usable;
        let overlapping = partitions
            .iter()
            .find(|other| entry.first_lba <= other.last_lba && other.first_lba <= entry.last_lba);
        if entry.first_lba > entry.last_lba || !inside {
            warn!(
                "{}: GPT entry {} (blocks {}..={}) is outside the usable blocks; skipped",
                disk.name(),
                entry.number,
                entry.first_lba,
                entry.last_lba
            );
        } else if let Some(other) = overlapping {
            warn!(
                "{}: GPT entry {} overlaps entry {}; skipped",
                disk.name(),
                entry.number,
                other.number
            );
        } else {
            partitions.push(entry);
        }
    }
    Ok(Table {
        disk_guid: header.disk_guid,
        primary_problem,
        partitions,
    })
}

/// LBA 0 must hold an MBR (signature 0x55AA) with a partition of type 0xEE.
fn is_protective_mbr(block: &[u8]) -> bool {
    let signature = block.get(510..512) == Some(&[0x55, 0xaa]);
    let protective = (0..4).any(|slot| block[446 + 16 * slot + 4] == 0xee);
    signature && protective
}

/// Reads the header at `lba` and checks it against the disk.
fn read_header(disk: &dyn BlockDevice, lba: u64) -> Result<Header, &'static str> {
    let block = read_blocks(disk, lba, 1)?;
    if &block[0..8] != SIGNATURE {
        return Err("no GPT signature");
    }
    if read_u32(&block, 8) >> 16 != REVISION_1 >> 16 {
        return Err("unknown GPT revision");
    }
    let size = read_u32(&block, 12);
    if size < MIN_HEADER_SIZE || size > disk.block_size() {
        return Err("bad GPT header size");
    }
    // The CRC is computed with its own field set to 0.
    let mut copy = block[..size as usize].to_vec();
    copy[16..20].fill(0);
    if crc32(&copy) != read_u32(&block, 16) {
        return Err("the header CRC32 does not match");
    }
    if read_u64(&block, 24) != lba {
        return Err("the header is not where it says it is");
    }

    let mut disk_guid = [0; 16];
    disk_guid.copy_from_slice(&block[56..72]);
    let header = Header {
        disk_guid,
        first_usable: read_u64(&block, 40),
        last_usable: read_u64(&block, 48),
        entries_lba: read_u64(&block, 72),
        entry_count: read_u32(&block, 80),
        entry_size: read_u32(&block, 84),
        entries_crc: read_u32(&block, 88),
    };
    if header.first_usable > header.last_usable || header.last_usable >= disk.blocks() {
        return Err("the usable blocks are not on the disk");
    }
    if header.entry_size < MIN_ENTRY_SIZE || !header.entry_size.is_power_of_two() {
        return Err("bad GPT entry size");
    }
    let bytes = u64::from(header.entry_count) * u64::from(header.entry_size);
    if bytes > MAX_ENTRIES_BYTES {
        return Err("too many GPT entries");
    }
    let entry_blocks = bytes.div_ceil(u64::from(disk.block_size()));
    if super::check_range(header.entries_lba, entry_blocks, disk.blocks()).is_err() {
        return Err("the GPT entries are not on the disk");
    }
    Ok(header)
}

/// Reads the entry array of `header` and checks its CRC32.
fn read_entries(disk: &dyn BlockDevice, header: &Header) -> Result<Vec<u8>, &'static str> {
    let bytes = u64::from(header.entry_count) * u64::from(header.entry_size);
    if bytes == 0 {
        return Ok(Vec::new());
    }
    let blocks = bytes.div_ceil(u64::from(disk.block_size()));
    let mut entries = read_blocks(disk, header.entries_lba, blocks)?;
    entries.truncate(bytes as usize);
    if crc32(&entries) != header.entries_crc {
        return Err("the partition entries' CRC32 does not match");
    }
    Ok(entries)
}

/// An entry, or `None` if it is unused (type GUID all zeros).
fn parse_entry(number: u32, bytes: &[u8]) -> Option<Entry> {
    let mut type_guid = [0; 16];
    type_guid.copy_from_slice(&bytes[0..16]);
    if type_guid == [0; 16] {
        return None;
    }
    let mut unique_guid = [0; 16];
    unique_guid.copy_from_slice(&bytes[16..32]);
    // The name: up to 36 UTF-16LE code units, ended early by a 0.
    let units = bytes[56..128]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|unit| u16::from_le_bytes(*unit))
        .take_while(|unit| *unit != 0);
    let name = char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    Some(Entry {
        number,
        type_guid,
        unique_guid,
        first_lba: read_u64(bytes, 32),
        last_lba: read_u64(bytes, 40),
        name,
    })
}

/// Reads `count` blocks from `lba` into a vector.
fn read_blocks(disk: &dyn BlockDevice, lba: u64, count: u64) -> Result<Vec<u8>, &'static str> {
    let length = count * u64::from(disk.block_size());
    let mut buffer = DmaBuffer::new(0, length as usize).map_err(|_| "out of memory")?;
    disk.read(lba, &mut buffer)
        .map_err(|_| "cannot read the partition table")?;
    let mut bytes = alloc::vec![0; length as usize];
    buffer.read(0, &mut bytes);
    Ok(bytes)
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[offset..offset + 4]);
    u32::from_le_bytes(word)
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(word)
}
