// SPDX-License-Identifier: GPL-2.0-only

//! A second LZ4 decoder, to check the crate's against (`tests/lz4.rs`, the `lz4` fuzz
//! target). It moves one byte at a time, straight from the description of the format, so it
//! is slow and hard to get wrong.

#![allow(
    dead_code,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

struct Input<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Input<'_> {
    fn next(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.at)?;
        self.at += 1;
        Some(byte)
    }

    fn length(&mut self, half: u8) -> Option<usize> {
        let mut length = usize::from(half);
        if half == 15 {
            loop {
                let more = self.next()?;
                length += usize::from(more);
                if more != 255 {
                    break;
                }
            }
        }
        Some(length)
    }
}

/// Decodes `length` bytes; returns them and how much of `input` they took.
fn model(input: &[u8], length: usize) -> Option<(Vec<u8>, usize)> {
    let mut input = Input {
        bytes: input,
        at: 0,
    };
    let mut output = Vec::new();
    while output.len() < length {
        let token = input.next()?;
        for _ in 0..input.length(token >> 4)? {
            if output.len() == length {
                break;
            }
            output.push(input.next()?);
        }
        if output.len() == length {
            break;
        }
        let distance = usize::from(input.next()?) | usize::from(input.next()?) << 8;
        let matched = input.length(token & 15)? + 4;
        if distance == 0 || distance > output.len() {
            return None;
        }
        for _ in 0..matched {
            if output.len() == length {
                break;
            }
            output.push(output[output.len() - distance]);
        }
    }
    Some((output, input.at))
}

/// Decodes `length` bytes from `input` both ways and compares. Returns the bytes, if `input`
/// has them, and what is left of it.
pub fn check(input: &[u8], length: usize) -> Option<(Vec<u8>, &[u8])> {
    let mut output = vec![0xaa; length];
    let result = ochra_erofs::lz4::decompress(input, &mut output);
    match (result, model(input, length)) {
        (Ok(rest), Some((expected, used))) => {
            assert!(output == expected, "the bytes differ");
            assert_eq!(rest.len(), input.len() - used, "the input used differs");
            Some((output, rest))
        }
        (Err(_), None) => None,
        (ours, model) => panic!(
            "ours: {:?}, the model: {:?}",
            ours.map(<[u8]>::len),
            model.map(|(_, used)| used)
        ),
    }
}

/// What the `lz4` fuzz target does with its bytes: the first two are the output's length, the
/// rest is LZ4 data.
pub fn exercise(data: &[u8]) {
    if let Some((length, input)) = data.split_first_chunk::<2>() {
        let length = usize::from(u16::from_le_bytes(*length));
        check(input, length);
    }
}
