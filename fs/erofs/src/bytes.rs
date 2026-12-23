// SPDX-License-Identifier: GPL-2.0-only

//! Reading little-endian fields without indexing: a field that does not fit is an error,
//! never a panic.

use crate::Error;

/// The `N` bytes at `offset` of `bytes`.
pub fn array_at<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], Error> {
    bytes
        .get(offset..)
        .and_then(|rest| rest.first_chunk::<N>())
        .copied()
        .ok_or(Error::corrupted("field out of range"))
}

pub fn u8_at(bytes: &[u8], offset: usize) -> Result<u8, Error> {
    array_at::<1>(bytes, offset).map(u8::from_le_bytes)
}

pub fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, Error> {
    array_at(bytes, offset).map(u16::from_le_bytes)
}

pub fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, Error> {
    array_at(bytes, offset).map(u32::from_le_bytes)
}

pub fn u64_at(bytes: &[u8], offset: usize) -> Result<u64, Error> {
    array_at(bytes, offset).map(u64::from_le_bytes)
}
