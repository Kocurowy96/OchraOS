// SPDX-License-Identifier: GPL-2.0-only

//! The hashes of names in indexed directories (Linux's `fs/ext4/hash.c`).
//!
//! An indexed directory sorts its names by a 32-bit hash; the index says which leaf block
//! holds which range of hashes. Three hash functions exist (an old ad-hoc one, half of MD4,
//! and TEA), each in two variants: the bytes of the name taken as signed or as unsigned
//! `char`s, depending on the machine that made the filesystem (the superblock says which).
//! They are not meant to be secure, only to spread names evenly; the seed in the
//! superblock makes the order differ between filesystems.
//!
//! All arithmetic here wraps on purpose, as C's `__u32` does.

/// The hash versions in the index root (`DX_HASH_*`); the unsigned variants are the
/// signed ones plus 3, and only the signed numbers are stored on the disk.
pub const LEGACY: u8 = 0;
pub const HALF_MD4: u8 = 1;
pub const TEA: u8 = 2;

/// MD4's initial state, used when the superblock's seed is all zeros.
const DEFAULT_SEED: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];

/// The end-of-directory marker for 32-bit hashes, which a real name must not hash to.
const EOF_HASH: u32 = 0x7fff_ffff << 1;
/// What a name that hashes to the marker gets instead.
const BEFORE_EOF_HASH: u32 = 0x7fff_fffe << 1;

/// The (major) hash of `name` with hash `version` (`LEGACY`, `HALF_MD4` or `TEA`), or
/// `None` for a version this driver does not know.
pub fn hash(name: &[u8], version: u8, unsigned: bool, seed: &[u32; 4]) -> Option<u32> {
    let mut buffer = if seed.iter().any(|word| *word != 0) {
        *seed
    } else {
        DEFAULT_SEED
    };
    let hash = match version {
        LEGACY => legacy(name, unsigned),
        HALF_MD4 => {
            let mut rest = name;
            while !rest.is_empty() {
                let input: [u32; 8] = words(rest, unsigned);
                half_md4_transform(&mut buffer, &input);
                rest = rest.get(32..).unwrap_or(&[]);
            }
            buffer[1]
        }
        TEA => {
            let mut rest = name;
            while !rest.is_empty() {
                let input: [u32; 4] = words(rest, unsigned);
                tea_transform(&mut buffer, &input);
                rest = rest.get(16..).unwrap_or(&[]);
            }
            buffer[0]
        }
        _ => return None,
    };
    // The lowest bit marks a continuation in the index, so names never have it.
    let hash = hash & !1;
    Some(if hash == EOF_HASH {
        BEFORE_EOF_HASH
    } else {
        hash
    })
}

/// The bytes of a name as the hash sees them: sign-extended or not.
fn byte_value(byte: u8, unsigned: bool) -> u32 {
    if unsigned {
        u32::from(byte)
    } else {
        i32::from(byte as i8) as u32
    }
}

/// The old hash from ext3's first indexed directories (`dx_hack_hash`).
fn legacy(name: &[u8], unsigned: bool) -> u32 {
    let (mut hash0, mut hash1): (u32, u32) = (0x12a3_fe2d, 0x37ab_e8f9);
    for byte in name {
        let mixed = byte_value(*byte, unsigned).wrapping_mul(7_152_373);
        let mut hash = hash1.wrapping_add(hash0 ^ mixed);
        if hash & 0x8000_0000 != 0 {
            hash = hash.wrapping_sub(0x7fff_ffff);
        }
        hash1 = hash0;
        hash0 = hash;
    }
    hash0 << 1
}

/// Packs (up to) the first `4 * N` bytes of what is left of a name into words, the first
/// byte highest, and pads with a pattern of how many bytes are left (`str2hashbuf`).
fn words<const N: usize>(rest: &[u8], unsigned: bool) -> [u32; N] {
    // Names are at most 255 bytes, so the length fits in a byte, as in C.
    let length = (rest.len() & 0xff) as u32;
    let mut pad = length | (length << 8);
    pad |= pad << 16;
    let mut output = [pad; N];
    let mut value = pad;
    let mut slots = output.iter_mut();
    let mut index = 0usize;
    for byte in rest.iter().take(N.saturating_mul(4)) {
        value = byte_value(*byte, unsigned).wrapping_add(value << 8);
        index = index.wrapping_add(1);
        if index.is_multiple_of(4) {
            if let Some(slot) = slots.next() {
                *slot = value;
            }
            value = pad;
        }
    }
    if !index.is_multiple_of(4)
        && let Some(slot) = slots.next()
    {
        *slot = value;
    }
    output
}

/// 16 rounds of TEA, the Tiny Encryption Algorithm, over the first two words.
fn tea_transform(buffer: &mut [u32; 4], input: &[u32; 4]) {
    const DELTA: u32 = 0x9e37_79b9;
    let [a, b, c, d] = *input;
    let (mut b0, mut b1) = (buffer[0], buffer[1]);
    let mut sum: u32 = 0;
    for _ in 0..16 {
        sum = sum.wrapping_add(DELTA);
        b0 = b0.wrapping_add(
            (b1 << 4).wrapping_add(a) ^ b1.wrapping_add(sum) ^ (b1 >> 5).wrapping_add(b),
        );
        b1 = b1.wrapping_add(
            (b0 << 4).wrapping_add(c) ^ b0.wrapping_add(sum) ^ (b0 >> 5).wrapping_add(d),
        );
    }
    buffer[0] = buffer[0].wrapping_add(b0);
    buffer[1] = buffer[1].wrapping_add(b1);
}

/// MD4's three rounds, cut down to eight steps each (`half_md4_transform`).
fn half_md4_transform(buffer: &mut [u32; 4], input: &[u32; 8]) {
    const K2: u32 = 0x5a82_7999;
    const K3: u32 = 0x6ed9_eba1;
    let f = |x: u32, y: u32, z: u32| z ^ (x & (y ^ z));
    let g = |x: u32, y: u32, z: u32| (x & y).wrapping_add((x ^ y) & z);
    let h = |x: u32, y: u32, z: u32| x ^ y ^ z;
    let step = |function: &dyn Fn(u32, u32, u32) -> u32,
                a: &mut u32,
                b: u32,
                c: u32,
                d: u32,
                x: u32,
                shift: u32| {
        *a = a
            .wrapping_add(function(b, c, d))
            .wrapping_add(x)
            .rotate_left(shift);
    };
    let [mut a, mut b, mut c, mut d] = *buffer;
    let [i0, i1, i2, i3, i4, i5, i6, i7] = *input;

    step(&f, &mut a, b, c, d, i0, 3);
    step(&f, &mut d, a, b, c, i1, 7);
    step(&f, &mut c, d, a, b, i2, 11);
    step(&f, &mut b, c, d, a, i3, 19);
    step(&f, &mut a, b, c, d, i4, 3);
    step(&f, &mut d, a, b, c, i5, 7);
    step(&f, &mut c, d, a, b, i6, 11);
    step(&f, &mut b, c, d, a, i7, 19);

    step(&g, &mut a, b, c, d, i1.wrapping_add(K2), 3);
    step(&g, &mut d, a, b, c, i3.wrapping_add(K2), 5);
    step(&g, &mut c, d, a, b, i5.wrapping_add(K2), 9);
    step(&g, &mut b, c, d, a, i7.wrapping_add(K2), 13);
    step(&g, &mut a, b, c, d, i0.wrapping_add(K2), 3);
    step(&g, &mut d, a, b, c, i2.wrapping_add(K2), 5);
    step(&g, &mut c, d, a, b, i4.wrapping_add(K2), 9);
    step(&g, &mut b, c, d, a, i6.wrapping_add(K2), 13);

    step(&h, &mut a, b, c, d, i3.wrapping_add(K3), 3);
    step(&h, &mut d, a, b, c, i7.wrapping_add(K3), 9);
    step(&h, &mut c, d, a, b, i2.wrapping_add(K3), 11);
    step(&h, &mut b, c, d, a, i6.wrapping_add(K3), 15);
    step(&h, &mut a, b, c, d, i1.wrapping_add(K3), 3);
    step(&h, &mut d, a, b, c, i5.wrapping_add(K3), 9);
    step(&h, &mut c, d, a, b, i0.wrapping_add(K3), 11);
    step(&h, &mut b, c, d, a, i4.wrapping_add(K3), 15);

    buffer[0] = buffer[0].wrapping_add(a);
    buffer[1] = buffer[1].wrapping_add(b);
    buffer[2] = buffer[2].wrapping_add(c);
    buffer[3] = buffer[3].wrapping_add(d);
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    /// A name's bytes packed for the hash: four to a word, the first highest, the rest
    /// padded with the length.
    #[test]
    fn words_pack_and_pad() {
        let packed: [u32; 4] = words(b"abcde", true);
        let pad = 0x0505_0505;
        assert_eq!(packed, [0x6162_6364, (pad << 8) | 0x65, pad, pad]);
        // Signed: a byte of 0x80 or more is negative and borrows from the higher bytes.
        let packed: [u32; 4] = words(&[0xff], false);
        assert_eq!(packed[0], (0x0101_0101u32 << 8).wrapping_sub(1));
    }

    #[test]
    fn unknown_versions_are_refused() {
        assert_eq!(hash(b"a", 3, false, &[0; 4]), None);
    }

    #[test]
    fn hashes_are_even_and_never_the_end_marker() {
        for version in [LEGACY, HALF_MD4, TEA] {
            for name in [&b"a"[..], b"lost+found", &[0xc5; 255]] {
                let value = hash(name, version, false, &[1, 2, 3, 4]);
                assert!(value.is_some_and(|value| value & 1 == 0 && value != EOF_HASH));
            }
        }
    }
}
