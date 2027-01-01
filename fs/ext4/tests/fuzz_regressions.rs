// SPDX-License-Identifier: GPL-2.0-only

//! Every crash the fuzzer found, kept as text in `fuzz/regressions/` and replayed by the
//! ordinary `cargo test` (on stable, without the fuzzer). `cargo xtask fuzz --regression`
//! adds them.

#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

mod walk;

use std::path::Path;

#[test]
fn crashes_found_by_the_fuzzer_stay_fixed() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/regressions");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "txt"))
        .collect();
    files.sort();
    // As long as nothing was found there are no files. An empty image makes sure that the
    // replay itself works, and that this test never passes without having tried anything.
    let mut texts = vec![(String::from("zeros"), String::from("size 65536\n"))];
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        texts.push((file.display().to_string(), text));
    }
    for (name, text) in texts {
        let image = walk::from_text(&text);
        eprintln!("replaying {name}");
        walk::exercise(&image);
        // Every image also goes through the changes: a crash found by reading can hide
        // one in writing.
        walk::exercise_writes(&image);
    }
}

#[test]
fn the_text_form_keeps_every_byte() {
    let mut image = vec![0; 300];
    image[0] = 1;
    image[5..70].fill(0xab);
    image[299] = 0xff;
    let text = walk::to_text(&image, "a test\nof two lines");
    assert!(text.starts_with("# a test\n# of two lines\nsize 300\n"));
    assert_eq!(walk::from_text(&text), image);
}

#[test]
fn patches_wrap_and_stop_at_the_end() {
    let base = [0u8; 16];
    // At 14: three bytes, cut to two at the end. At 16 + 1 (wraps to 1): one byte.
    let data = [14, 0, 0, 0, 3, 1, 2, 3, 17, 0, 0, 0, 1, 9, 0xff];
    let image = walk::apply_patches(&base, &data);
    let mut expected = [0u8; 16];
    expected[14] = 1;
    expected[15] = 2;
    expected[1] = 9;
    assert_eq!(image, expected);
}
