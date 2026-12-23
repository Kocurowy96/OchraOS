// SPDX-License-Identifier: GPL-2.0-only

//! crc32c, the superblock's checksum: the only one in the format. The same function as in
//! `ochra-ext4` (`fs/ext4/src/checksum.rs`, which explains it); the crates in `fs/` have no
//! dependencies, not even on each other.

const POLYNOMIAL: u32 = 0x82f6_3b78;

// Built at compile time: an index out of range would fail the build, not panic.
#[allow(clippy::indexing_slicing)]
const TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ POLYNOMIAL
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

/// Continues the crc32c `crc` over `data` (raw: no inversion at either end, as Linux's
/// `crc32c()`).
pub fn crc32c(crc: u32, data: &[u8]) -> u32 {
    data.iter().fold(crc, |crc, byte| {
        let index = (crc ^ u32::from(*byte)) & 0xff;
        // The index is below 256, so the table always has it.
        let entry = TABLE.get(index as usize).copied().unwrap_or(0);
        entry ^ (crc >> 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The standard check value (CRC-32C/ISCSI) for "123456789", which inverts at both ends.
    #[test]
    fn check_value() {
        assert_eq!(!crc32c(!0, b"123456789"), 0xe306_9283);
    }
}
