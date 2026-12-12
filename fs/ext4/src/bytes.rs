// SPDX-License-Identifier: GPL-2.0-only

//! Reading little-endian fields out of a block without indexing: a field that does not fit
//! is an error, never a panic.

use crate::Error;

/// `length` bytes at `offset` of `bytes`.
pub fn slice(bytes: &[u8], offset: usize, length: usize) -> Result<&[u8], Error> {
    let end = offset
        .checked_add(length)
        .ok_or(Error::corrupted("field out of range"))?;
    bytes
        .get(offset..end)
        .ok_or(Error::corrupted("field out of range"))
}

pub fn u8_at(bytes: &[u8], offset: usize) -> Result<u8, Error> {
    bytes
        .get(offset)
        .copied()
        .ok_or(Error::corrupted("field out of range"))
}

pub fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, Error> {
    let field = slice(bytes, offset, 2)?;
    let mut value = [0; 2];
    value.copy_from_slice(field);
    Ok(u16::from_le_bytes(value))
}

pub fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, Error> {
    let field = slice(bytes, offset, 4)?;
    let mut value = [0; 4];
    value.copy_from_slice(field);
    Ok(u32::from_le_bytes(value))
}

/// A 64-bit number stored as two 32-bit halves at different places (`*_lo`, `*_hi`).
pub fn join(low: u32, high: u32) -> u64 {
    u64::from(low) | (u64::from(high) << 32)
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    #[test]
    fn fields_out_of_range_are_errors() {
        let bytes = [1, 2, 3, 4, 5];
        assert_eq!(u16_at(&bytes, 0), Ok(0x0201));
        assert_eq!(u32_at(&bytes, 1), Ok(0x0504_0302));
        assert!(u32_at(&bytes, 2).is_err());
        assert!(u8_at(&bytes, 5).is_err());
        assert!(slice(&bytes, usize::MAX, 2).is_err());
        assert_eq!(join(1, 2), 0x2_0000_0001);
    }
}
