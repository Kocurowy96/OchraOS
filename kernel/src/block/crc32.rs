// SPDX-License-Identifier: GPL-2.0-only

//! CRC32 as GPT uses it (the IEEE 802.3 one, as in zlib and Ethernet).
//!
//! A CRC is the remainder of dividing the data, seen as one long binary number, by a fixed
//! polynomial; any change of a few bits changes it. This is the "reflected" form: bits are
//! taken lowest first, so the polynomial 0x04C11DB7 appears bit-reversed as 0xEDB88320. The
//! table holds the remainder for every byte value, so the data is processed a byte at a time.

const POLYNOMIAL: u32 = 0xedb8_8320;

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

pub fn crc32(data: &[u8]) -> u32 {
    let crc = data.iter().fold(u32::MAX, |crc, byte| {
        TABLE[((crc ^ u32::from(*byte)) & 0xff) as usize] ^ (crc >> 8)
    });
    !crc
}
