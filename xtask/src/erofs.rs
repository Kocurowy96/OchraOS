// SPDX-License-Identifier: MIT OR Apache-2.0

//! The EROFS test disk (`nvme2n3`), made by `mkfs.erofs` from the same files as the ext4
//! partition (`ext4.rs`, with `htree/` and its large directories), so `/checks/erofs` can
//! compare it with the initramfs, and the kernel can boot from it (`docs/erofs.md`). The
//! larger files are compressed as they will be in a release: LZ4HC, in 64 KiB on the disk.
//!
//! As with ext4, nothing is left to the host or to defaults that change between versions:
//! the UUID, block size, time and owner are given, and the host's extended attributes stay
//! out. The disk has a fixed size, larger than any version's image.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Result, ext4, step};

/// The size of the disk: 8 MiB.
pub const BYTES: u64 = 8 << 20;

const UUID: &str = "4f434852-4100-4000-8000-0000000000ef";

/// `mkfs.erofs`'s option for the time of every file: [`ext4::TIME`].
pub const TIME_OPTION: &str = "-T1764547200";

/// LZ4HC at its highest level (the image is made once and read often; decompressing takes as
/// long at any level), with up to 64 KiB of compressed data in one piece.
const COMPRESSION: [&str; 2] = ["-zlz4hc,12", "-C65536"];

/// Builds the image in `dir` from the files [`ext4::build`] left there, and has
/// `fsck.erofs` read all of it. Returns its path.
pub fn build(dir: &Path) -> Result<PathBuf> {
    step("creating the EROFS filesystem");
    debug_assert_eq!(TIME_OPTION, format!("-T{}", ext4::TIME));
    let image = dir.join("erofs.img");
    if image.exists() {
        std::fs::remove_file(&image)?;
    }
    crate::run(
        Command::new("mkfs.erofs")
            .args(["--quiet", "-b4096", TIME_OPTION, "--all-root", "-x-1"])
            .args(["-U", UUID, "-L", "ochra-erofs"])
            .args(COMPRESSION)
            .arg(&image)
            .arg(ext4::files(dir)),
    )?;
    let size = std::fs::metadata(&image)?.len();
    if size > BYTES {
        return Err(format!("the EROFS image is {size} bytes, its disk only {BYTES}").into());
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&image)?
        .set_len(BYTES)?;
    crate::run(
        Command::new("fsck.erofs")
            .arg("--extract")
            .arg(&image)
            .stdout(std::process::Stdio::null()),
    )?;
    Ok(image)
}
