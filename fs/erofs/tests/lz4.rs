// SPDX-License-Identifier: GPL-2.0-only

//! The LZ4 decompressor against a second, simple one (`walk/lz4.rs`), on data made here. The
//! images of `images.rs` have data from the real compressor.

#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used
)]

#[path = "walk/lz4.rs"]
mod lz4;

/// Adds a sequence: `literals`, then a match `length` long, `distance` back (or none, at the
/// end of the data).
fn sequence(data: &mut Vec<u8>, literals: &[u8], matched: Option<(u16, usize)>) {
    let half = |length: usize| length.min(15) as u8;
    let extra = |data: &mut Vec<u8>, length: usize| {
        if let Some(mut rest) = length.checked_sub(15) {
            while rest >= 255 {
                data.push(255);
                rest -= 255;
            }
            data.push(rest as u8);
        }
    };
    let longer = matched.map_or(0, |(_, length)| length - 4);
    data.push(half(literals.len()) << 4 | half(longer));
    extra(data, literals.len());
    data.extend_from_slice(literals);
    if let Some((distance, _)) = matched {
        data.extend_from_slice(&distance.to_le_bytes());
        extra(data, longer);
    }
}

#[test]
fn literals_and_matches() {
    let mut data = Vec::new();
    sequence(&mut data, b"abcdef", Some((3, 10)));
    sequence(&mut data, b"", Some((16, 4)));
    sequence(&mut data, b"end", None);
    let expected = b"abcdefdefdefdefdabcdend";
    let (output, rest) = lz4::check(&data, expected.len()).unwrap();
    assert_eq!(output, expected);
    assert!(rest.is_empty());
    // One byte more than there is, and every shorter output.
    assert_eq!(lz4::check(&data, expected.len() + 1), None);
    for length in 0..expected.len() {
        let (output, _) = lz4::check(&data, length).unwrap();
        assert_eq!(output, expected[..length]);
    }
}

/// Lengths around those where the token's half and the bytes after it are full, with
/// distances shorter than the match, as long and longer.
#[test]
fn every_length_and_distance() {
    let literals: Vec<u8> = (0..=255).cycle().take(600).collect();
    for length in (0..40).chain([269, 270, 271, 524, 525, 526, 600]) {
        for distance in [1, 2, 3, 7, 8, 15, 16, 17, 64, 255, 600] {
            for matched in [4, 5, 18, 19, 20, 273, 274, 275, 1000] {
                let mut data = Vec::new();
                sequence(&mut data, &literals[..length], Some((distance, matched)));
                sequence(&mut data, b"12345", None);
                let whole = length + matched + 5;
                let found = lz4::check(&data, whole);
                assert_eq!(found.is_some(), usize::from(distance) <= length);
                assert!(found.is_none_or(|(_, rest)| rest.is_empty()));
            }
        }
    }
}

#[test]
fn damaged_data_never_panics() {
    let mut data = Vec::new();
    sequence(&mut data, b"some words, some more words", Some((12, 30)));
    sequence(&mut data, b"and", Some((1, 300)));
    sequence(&mut data, &[7; 300], Some((299, 20)));
    sequence(&mut data, b"the end", None);
    let length = 27 + 30 + 3 + 300 + 300 + 20 + 7;
    assert!(lz4::check(&data, length).is_some());
    for cut in 0..data.len() {
        lz4::check(&data[..cut], length);
    }
    for offset in 0..data.len() {
        let mut damaged = data.clone();
        for value in 0..=255 {
            damaged[offset] = value;
            lz4::check(&damaged, length);
        }
    }
    // Nothing to copy from.
    assert_eq!(lz4::check(&[0x00, 0x01, 0x00], 4), None);
    assert_eq!(lz4::check(&[0x10, b'a', 0x00, 0x00], 5), None);
    assert_eq!(lz4::check(&[], 1), None);
}
