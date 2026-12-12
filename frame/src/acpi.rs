// SPDX-License-Identifier: GPL-2.0-only

//! ACPI tables: found through the RSDP that Limine passes, checked, and copied to the heap.
//!
//! ACPI is how the firmware describes the parts of a PC that cannot be discovered by asking
//! them: where PCI configuration space is (MCFG), which interrupt controllers there are
//! (MADT), and much more. Every table starts with the same 36-byte header:
//!
//! ```text
//! offset 0  signature (4 ASCII bytes, e.g. "MCFG")   offset 10 OEM id (6)
//!        4  length of the whole table (u32)                 16 OEM table id (8)
//!        8  revision                                        24 OEM revision, creator id
//!        9  checksum: all bytes of the table add up to 0       and revision (u32 each)
//! ```
//!
//! The RSDP ("root system description pointer") points to the XSDT, a table whose body is a
//! list of 64-bit physical addresses of the other tables (or, on ACPI 1.0, to the RSDT with
//! 32-bit addresses). Only tables that are plain data are used; the AML byte code in the
//! DSDT and SSDTs is not interpreted.
//!
//! Each table is copied into the heap once, so the rest of the kernel reads ordinary
//! `&'static [u8]` slices and never touches firmware memory.

use alloc::vec::Vec;

use spin::Once;

use crate::boot::BootInfo;
use crate::mm::{FRAME_SIZE, PhysAddr, direct_map, paging};

/// Length of the common table header.
pub const HEADER_LENGTH: usize = 36;

/// Tables larger than this are not copied (the ones we read are a few hundred bytes; only
/// AML tables get large).
const MAX_TABLE_LENGTH: usize = 1024 * 1024;

/// One table from the XSDT (or RSDT).
pub struct Table {
    pub signature: [u8; 4],
    /// The whole table, header included.
    pub bytes: &'static [u8],
    /// Whether its bytes add up to 0. A table with a wrong checksum is never returned by
    /// [`table`].
    pub checksum_ok: bool,
}

/// What [`init`] found, for the log.
pub struct Report {
    /// ACPI revision from the RSDP: 0 for ACPI 1.0, 2 for every later version.
    pub revision: u8,
    /// The firmware vendor's id from the RSDP.
    pub oem_id: [u8; 6],
    /// `"XSDT"` or `"RSDT"`.
    pub root: [u8; 4],
}

/// Why there are no ACPI tables.
#[derive(Debug)]
pub enum Error {
    /// The bootloader found no RSDP.
    NoRsdp,
    /// The RSDP's signature or checksum is wrong.
    BadRsdp,
    /// The XSDT (or RSDT) is missing, too long, or its signature or checksum is wrong.
    BadRoot,
}

static TABLES: Once<Vec<Table>> = Once::new();

/// Reads the RSDP and the root table, and copies every table it lists. Call once, after the
/// heap is up (later calls read the tables again, but [`tables`] keeps the first copy).
pub fn init(boot: &BootInfo) -> Result<Report, Error> {
    let rsdp_address = boot.rsdp_address().ok_or(Error::NoRsdp)?;

    // The ACPI 1.0 part of the RSDP is 20 bytes; revision 2 adds a length, the XSDT's
    // address and a checksum over all 36 bytes.
    let rsdp = copy_physical(rsdp_address, 20).ok_or(Error::BadRsdp)?;
    if &rsdp[0..8] != b"RSD PTR " || checksum(&rsdp) != 0 {
        return Err(Error::BadRsdp);
    }
    let revision = rsdp[15];
    let mut oem_id = [0; 6];
    oem_id.copy_from_slice(&rsdp[9..15]);

    let mut root_address = u64::from(read_u32(&rsdp, 16));
    let mut entry_size = 4;
    let mut root = *b"RSDT";
    if revision >= 2 {
        let rsdp = copy_physical(rsdp_address, 36).ok_or(Error::BadRsdp)?;
        if checksum(&rsdp) != 0 {
            return Err(Error::BadRsdp);
        }
        let xsdt_address = read_u64(&rsdp, 24);
        if xsdt_address != 0 {
            root_address = xsdt_address;
            entry_size = 8;
            root = *b"XSDT";
        }
    }

    let root_table = copy_table(root_address).ok_or(Error::BadRoot)?;
    if root_table[0..4] != root || checksum(&root_table) != 0 {
        return Err(Error::BadRoot);
    }

    let tables = root_table[HEADER_LENGTH..]
        .chunks_exact(entry_size)
        .filter_map(|entry| {
            let address = match entry_size {
                8 => read_u64(entry, 0),
                _ => u64::from(read_u32(entry, 0)),
            };
            let bytes = copy_table(address)?;
            let mut signature = [0; 4];
            signature.copy_from_slice(&bytes[0..4]);
            Some(Table {
                signature,
                checksum_ok: checksum(&bytes) == 0,
                bytes: bytes.leak(),
            })
        })
        .collect();
    TABLES.call_once(|| tables);
    Ok(Report {
        revision,
        oem_id,
        root,
    })
}

/// Every table the root table lists (that could be read), in its order.
pub fn tables() -> &'static [Table] {
    TABLES.get().map(Vec::as_slice).unwrap_or(&[])
}

/// The first table with this signature and a right checksum, header included.
pub fn table(signature: &[u8; 4]) -> Option<&'static [u8]> {
    tables()
        .iter()
        .find(|table| &table.signature == signature && table.checksum_ok)
        .map(|table| table.bytes)
}

/// Copies the table at `address`, as long as its header says. `None` if the length is
/// smaller than a header or larger than [`MAX_TABLE_LENGTH`], or the memory cannot be read.
fn copy_table(address: u64) -> Option<Vec<u8>> {
    let header = copy_physical(address, HEADER_LENGTH)?;
    let length = read_u32(&header, 4) as usize;
    if !(HEADER_LENGTH..=MAX_TABLE_LENGTH).contains(&length) {
        return None;
    }
    copy_physical(address, length)
}

/// Copies `length` bytes of physical memory from `start`.
///
/// Tables are usually in ACPI memory, which the direct map covers. Firmware may also put
/// them in memory the memory map calls reserved (or does not list at all); such pages are
/// mapped as device memory for the copy, which is also how Linux reads them. Memory the
/// map calls bad is never read.
fn copy_physical(start: u64, length: usize) -> Option<Vec<u8>> {
    let end = start.checked_add(length as u64)?;
    let mut bytes = Vec::with_capacity(length);
    let mut address = start;
    while address < end {
        let page = address / FRAME_SIZE * FRAME_SIZE;
        let chunk_end = end.min(page + FRAME_SIZE);
        let in_page = (chunk_end - address) as usize;
        let source = if paging::overlaps_direct_map(page, page + FRAME_SIZE) {
            direct_map(PhysAddr(address))
        } else if is_bad_memory(page) {
            return None;
        } else {
            let virt = paging::map_device(PhysAddr(page), 1);
            (virt + (address - page)) as *mut u8
        };
        // SAFETY: `source` points to `in_page` bytes inside one page that is mapped: through
        // the direct map (RAM), or through the uncached mapping just made (other memory).
        // Firmware does not change its tables while the kernel runs, so the bytes stay the
        // same while the slice exists; they are copied at once.
        bytes.extend_from_slice(unsafe { core::slice::from_raw_parts(source, in_page) });
        address = chunk_end;
    }
    Some(bytes)
}

fn is_bad_memory(page: u64) -> bool {
    crate::boot::BOOT_INFO.memory_regions().any(|region| {
        region.kind == crate::boot::MemoryKind::Bad
            && region.start < page + FRAME_SIZE
            && page < region.end()
    })
}

/// The sum of all bytes, modulo 256: 0 for a valid table.
fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0, |sum, byte| sum.wrapping_add(*byte))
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
