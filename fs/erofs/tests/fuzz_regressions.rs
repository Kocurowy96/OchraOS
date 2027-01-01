// SPDX-License-Identifier: GPL-2.0-only

//! Every crash the fuzzer found, kept as text in `fuzz/regressions/` and replayed by the
//! ordinary `cargo test` (on stable, without the fuzzer). `cargo xtask fuzz --regression`
//! adds them.

#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

#[path = "walk/lz4.rs"]
mod lz4;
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
    // As long as nothing was found there are no files. Empty images make sure that the replay
    // itself works, and that this test never passes without having tried anything.
    let mut texts: Vec<_> = ["image-zeros", "lz4-zeros"]
        .map(|name| (String::from(name), String::from("size 65536\n")))
        .into();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        // The file's name starts with that of the target.
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        texts.push((name, text));
    }
    for (name, text) in texts {
        let image = walk::from_text(&text);
        eprintln!("replaying {name}");
        if name.starts_with("lz4-") {
            lz4::exercise(&image);
        } else {
            walk::exercise(&image);
        }
    }
}
