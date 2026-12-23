// SPDX-License-Identifier: GPL-2.0-only

//! The fuzzer's bytes are LZ4 data and the length of the output. The result is compared with
//! a second, simple decoder (`tests/walk/lz4.rs`): the same bytes, or an error from both.

#![no_main]

#[path = "../../tests/walk/lz4.rs"]
mod lz4;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    lz4::exercise(data);
});
