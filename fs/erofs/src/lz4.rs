// SPDX-License-Identifier: GPL-2.0-only

//! LZ4 decompression (the "block format", without the frame the `lz4` tool puts around it).
//!
//! LZ4 replaces bytes that already occurred by a reference to them. The data is a list of
//! sequences, each one:
//!
//! - a token byte: the upper four bits say how many literals follow, the lower four how long
//!   the match is. 15 means "and more": bytes to add follow, up to one that is not 255;
//! - the literals, copied as they are;
//! - the match: two bytes that say how far back in the output it starts, then its length
//!   goes on if the token said so. The shortest match is 4 bytes, so 4 is added to it.
//!
//! The last sequence ends after its literals. A match may reach into the bytes it is just
//! writing: "1 back, 100 long" repeats the last byte 100 times.

use crate::Error;

const BAD: Error = Error::corrupted("LZ4 data");

/// The shortest match; the token holds a length less this.
const MATCH_MIN: usize = 4;
/// The value of a token's half that says that the length goes on.
const LONGER: u8 = 15;

/// One byte of LZ4 data stands for at most this many (one that adds 255 to a length).
pub(crate) const MAX_RATIO: u64 = 255;

/// Fills `output` from `input` and returns what is left of `input`. Data that belongs to
/// exactly this output leaves nothing.
pub fn decompress<'a>(input: &'a [u8], output: &mut [u8]) -> Result<&'a [u8], Error> {
    let mut rest = input;
    let mut done = 0;
    while done < output.len() {
        let token = byte(&mut rest)?;
        let room = output.len().saturating_sub(done);
        let literals = length(token >> 4, &mut rest)?.min(room);
        let (run, after) = rest.split_at_checked(literals).ok_or(BAD)?;
        let end = done.saturating_add(literals);
        output.get_mut(done..end).ok_or(BAD)?.copy_from_slice(run);
        rest = after;
        done = end;
        if done == output.len() {
            break;
        }

        let (distance, after) = rest.split_first_chunk::<2>().ok_or(BAD)?;
        rest = after;
        let distance = usize::from(u16::from_le_bytes(*distance));
        let room = output.len().saturating_sub(done);
        let matched = length(token & 15, &mut rest)?
            .saturating_add(MATCH_MIN)
            .min(room);
        repeat(output, done, distance, matched)?;
        done = done.saturating_add(matched);
    }
    Ok(rest)
}

/// Takes the first byte off `rest`.
fn byte(rest: &mut &[u8]) -> Result<u8, Error> {
    let (first, after) = rest.split_first().ok_or(BAD)?;
    *rest = after;
    Ok(*first)
}

/// The length that starts with `half` a token and may go on in `rest`.
fn length(half: u8, rest: &mut &[u8]) -> Result<usize, Error> {
    let mut length = usize::from(half);
    if half == LONGER {
        loop {
            let more = byte(rest)?;
            length = length.saturating_add(usize::from(more));
            if more != u8::MAX {
                break;
            }
        }
    }
    Ok(length)
}

/// Writes `length` bytes at `at`, a copy of those that start `distance` bytes before.
fn repeat(output: &mut [u8], at: usize, distance: usize, length: usize) -> Result<(), Error> {
    if distance == 0 {
        return Err(BAD);
    }
    let from = at.checked_sub(distance).ok_or(BAD)?;
    let (before, after) = output.split_at_mut_checked(at).ok_or(BAD)?;
    let rest = after.get_mut(..length).ok_or(BAD)?;
    let source = before.get(from..).ok_or(BAD)?;
    if let Some(source) = source.get(..length) {
        rest.copy_from_slice(source);
        return Ok(());
    }
    // The match overlaps what it writes, so the output repeats every `distance` bytes. After
    // the first `distance` of them, what is there already is copied behind itself, and so
    // doubles each time.
    rest.get_mut(..distance).ok_or(BAD)?.copy_from_slice(source);
    let mut filled = distance;
    while filled < length {
        let (have, missing) = rest.split_at_mut_checked(filled).ok_or(BAD)?;
        let count = filled.min(missing.len());
        let (piece, copy) = (have.get(..count), missing.get_mut(..count));
        copy.ok_or(BAD)?.copy_from_slice(piece.ok_or(BAD)?);
        filled = filled.saturating_add(count);
    }
    Ok(())
}
