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

/// `bytes` at `offset` of `target`; a field that does not fit is an error.
pub fn put(target: &mut [u8], offset: usize, bytes: &[u8]) -> Result<(), Error> {
    let end = offset
        .checked_add(bytes.len())
        .ok_or(Error::corrupted("field out of range"))?;
    target
        .get_mut(offset..end)
        .ok_or(Error::corrupted("field out of range"))?
        .copy_from_slice(bytes);
    Ok(())
}

pub fn put_u8(target: &mut [u8], offset: usize, value: u8) -> Result<(), Error> {
    put(target, offset, &[value])
}

pub fn put_u16(target: &mut [u8], offset: usize, value: u16) -> Result<(), Error> {
    put(target, offset, &value.to_le_bytes())
}

pub fn put_u32(target: &mut [u8], offset: usize, value: u32) -> Result<(), Error> {
    put(target, offset, &value.to_le_bytes())
}

/// The low and high 32-bit halves of `value`, for fields stored as two.
pub fn halves(value: u64) -> (u32, u32) {
    ((value & 0xffff_ffff) as u32, (value >> 32) as u32)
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

    #[test]
    fn fields_are_written_in_place() {
        let mut bytes = [0; 6];
        assert_eq!(put_u16(&mut bytes, 0, 0x0201), Ok(()));
        assert_eq!(put_u32(&mut bytes, 2, 0x0605_0403), Ok(()));
        assert_eq!(bytes, [1, 2, 3, 4, 5, 6]);
        assert!(put_u32(&mut bytes, 3, 0).is_err());
        assert!(put(&mut bytes, usize::MAX, &[1]).is_err());
        assert_eq!(halves(0x2_0000_0001), (1, 2));
    }
}
