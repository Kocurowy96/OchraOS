// SPDX-License-Identifier: MIT OR Apache-2.0

//! The images the EROFS fuzzer starts from: small filesystems from `mkfs.erofs`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::Result;
use crate::erofs::TIME_OPTION;

const UUID: &str = "4f434852-4100-4000-8000-0000000f0e05";

/// One filesystem made by mkfs.
struct Layout {
    name: &'static str,
    block_size: u32,
    options: &'static [&'static str],
    /// Files in `many/`.
    many: usize,
}

/// The seeds: one per kind of data layout, over the block sizes, small enough for
/// `-max_len`.
const SEEDS: &[Layout] = &[
    Layout {
        name: "512",
        block_size: 512,
        options: &[],
        many: 60,
    },
    Layout {
        name: "1k-extended",
        block_size: 1024,
        options: &["-Eforce-inode-extended,noinline_data"],
        many: 60,
    },
    Layout {
        name: "2k-chunks",
        block_size: 2048,
        options: &["--chunksize=2048", "-Eforce-inode-blockmap"],
        many: 40,
    },
    Layout {
        name: "4k-chunk-indexes",
        block_size: 4096,
        options: &["--chunksize=8192", "-Eforce-chunk-indexes"],
        many: 20,
    },
    Layout {
        name: "4k",
        block_size: 4096,
        options: &[],
        many: 20,
    },
];

/// The base image of the `patches` target: no checksum, so patches to the superblock get
/// past it, and a directory of several blocks.
const BASE: Layout = Layout {
    name: "base",
    block_size: 1024,
    options: &["-Enosbcrc"],
    many: 300,
};

/// The seeds: each one's name and image.
pub fn seeds(work: &Path) -> Result<Vec<(&'static str, PathBuf)>> {
    SEEDS
        .iter()
        .map(|layout| Ok((layout.name, make(work, layout)?)))
        .collect()
}

pub fn base_image(work: &Path) -> Result<PathBuf> {
    make(work, &BASE)
}

/// Makes the filesystem `layout` describes, with a fixed set of files; returns its path.
fn make(work: &Path, layout: &Layout) -> Result<PathBuf> {
    let dir = work.join("make").join(layout.name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    let files = dir.join("files");
    write_files(&files, layout)?;
    let image = dir.join("image");
    crate::run(
        Command::new("mkfs.erofs")
            .args(["--quiet", TIME_OPTION, "--all-root", "-x-1", "-U", UUID])
            .arg(format!("-b{}", layout.block_size))
            .args(layout.options)
            .arg(&image)
            .arg(&files),
    )?;
    Ok(image)
}

fn write_files(files: &Path, layout: &Layout) -> Result<()> {
    std::fs::create_dir_all(files.join("dir/nested"))?;
    std::fs::write(files.join("hello.txt"), "Hello, EROFS!\n")?;
    std::fs::write(files.join("empty"), "")?;
    std::fs::write(files.join("medium.bin"), vec![b'm'; 20_000])?;
    std::fs::write(files.join("dir/nested/deep.txt"), "deep\n")?;
    std::os::unix::fs::symlink("hello.txt", files.join("link-short"))?;
    std::os::unix::fs::symlink("x/".repeat(400), files.join("link-long"))?;
    std::fs::create_dir(files.join("many"))?;
    for index in 0..layout.many {
        std::fs::write(files.join(format!("many/file-{index:04}")), "x")?;
    }
    // Holes between pieces, for the layouts with chunks.
    let mut sparse = vec![0; 40_000];
    sparse[..100].fill(b's');
    sparse[30_000..30_100].fill(b's');
    std::fs::write(files.join("sparse.bin"), sparse)?;
    Ok(())
}
