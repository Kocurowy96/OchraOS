// SPDX-License-Identifier: GPL-2.0-only

//! The checksums ext4 uses: crc32c for `metadata_csum`, crc16 for the older group descriptor
//! checksum (`gdt_csum`).
//!
//! Both are CRCs in the "reflected" form (bits taken lowest first), computed a byte at a time
//! from a table, like the CRC32 of GPT (`kernel/src/block/crc32.rs`). They differ in the
//! polynomial: crc32c uses Castagnoli's (0x1EDC6F41, reversed 0x82F63B78), which finds more
//! errors in short blocks. ext4 uses the raw form: it passes in a starting value and takes the
//! result as it is, with no inversion at either end (Linux's `crc32c()`), so a checksum can
//! be continued over several pieces.

const CRC32C_POLYNOMIAL: u32 = 0x82f6_3b78;
const CRC16_POLYNOMIAL: u16 = 0xa001;

// Built at compile time: an index out of range would fail the build, not panic.
#[allow(clippy::indexing_slicing)]
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ CRC32C_POLYNOMIAL
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
};

#[allow(clippy::indexing_slicing)]
const CRC16_TABLE: [u16; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u16;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ CRC16_POLYNOMIAL
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
};

/// Continues the crc32c `crc` over `data` (raw: no inversion, as ext4 uses it).
pub fn crc32c(crc: u32, data: &[u8]) -> u32 {
    data.iter().fold(crc, |crc, byte| {
        let index = (crc ^ u32::from(*byte)) & 0xff;
        // The index is below 256, so the table always has it.
        let entry = CRC32C_TABLE.get(index as usize).copied().unwrap_or(0);
        entry ^ (crc >> 8)
    })
}

/// Continues the crc16 `crc` over `data` (Linux's `crc16()`).
pub fn crc16(crc: u16, data: &[u8]) -> u16 {
    data.iter().fold(crc, |crc, byte| {
        let index = (crc ^ u16::from(*byte)) & 0xff;
        let entry = CRC16_TABLE.get(index as usize).copied().unwrap_or(0);
        entry ^ (crc >> 8)
    })
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    /// The standard check values (CRC-32C/ISCSI and CRC-16/ARC) for "123456789", which
    /// invert at both ends (crc32c) or start at 0 (crc16).
    #[test]
    fn check_values() {
        assert_eq!(!crc32c(!0, b"123456789"), 0xe306_9283);
        assert_eq!(crc16(0, b"123456789"), 0xbb3d);
        // Continuing over pieces is the same as over the whole.
        assert_eq!(
            crc32c(crc32c(!0, b"1234"), b"56789"),
            crc32c(!0, b"123456789")
        );
    }
}
