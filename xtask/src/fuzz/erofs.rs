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
    Layout {
        name: "4k-lz4",
        block_size: 4096,
        options: &["-zlz4"],
        many: 20,
    },
    Layout {
        name: "4k-lz4-large",
        block_size: 4096,
        options: &["-zlz4hc", "-C16384"],
        many: 20,
    },
    Layout {
        name: "512-lz4-full",
        block_size: 512,
        options: &["-zlz4hc", "-C2048", "-Elegacy-compress"],
        many: 20,
    },
];

/// The base image of the `patches` target: no checksum, so patches to the superblock get
/// past it, a directory of several blocks, and compressed files beside plain ones. (Blocks of
/// 4 KiB: with smaller ones, `mkfs.erofs` 1.7 writes broken compact indexes.)
const BASE: Layout = Layout {
    name: "base",
    block_size: 4096,
    options: &["-Enosbcrc", "-zlz4hc", "-C16384"],
    many: 250,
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
    std::fs::write(files.join("numbers.txt"), numbers())?;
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

/// 30 KB or so for the layouts with LZ4: text, which it makes smaller, around bytes that it
/// cannot, which stay as they are.
fn numbers() -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut random = 1u32;
    for number in 0..900u32 {
        bytes.extend(format!("{number} squared is {}\n", number * number).bytes());
        if (300..450).contains(&number) {
            for _ in 0..25 {
                // A linear congruential generator: its upper bits look random to LZ4.
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                bytes.extend(&random.to_be_bytes()[..2]);
            }
        }
    }
    bytes
}
