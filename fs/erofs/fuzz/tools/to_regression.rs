// SPDX-License-Identifier: GPL-2.0-only

//! `to-regression <target> <crash file> <output>`: writes the image a crash input stands for
//! (for `patches`, the base image with the patches applied; for `lz4`, the input itself) in
//! the text form of `fuzz/regressions/`, so the ordinary `cargo test` replays it.

#[path = "../../tests/walk/mod.rs"]
mod walk;

use std::process::ExitCode;

static BASE: &[u8] = include_bytes!(env!("OCHRA_FUZZ_BASE"));

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [target, crash, output] = arguments.as_slice() else {
        eprintln!("usage: to-regression <image|patches|lz4> <crash file> <output>");
        return ExitCode::FAILURE;
    };
    let data = match std::fs::read(crash) {
        Ok(data) => data,
        Err(error) => {
            eprintln!("to-regression: {crash}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let image = match target.as_str() {
        "image" | "lz4" => data,
        "patches" => walk::apply_patches(BASE, &data),
        _ => {
            eprintln!("to-regression: unknown target {target}");
            return ExitCode::FAILURE;
        }
    };
    let name = std::path::Path::new(crash)
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let comment = format!("Found by the `{target}` fuzz target ({name}).");
    if let Err(error) = std::fs::write(output, walk::to_text(&image, &comment)) {
        eprintln!("to-regression: {output}: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
