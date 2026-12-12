// SPDX-License-Identifier: MIT OR Apache-2.0

//! The test disks QEMU gives the kernel as NVMe drives (see `docs/storage.md`).
//!
//! The partition table is written by `sfdisk` (util-linux), not by our own code: the kernel's
//! GPT reader is then checked against an independent implementation, and a misreading of
//! the format cannot hide behind the same misreading in the image builder. Everything is
//! given explicitly (GUIDs, every start and size), so the image is the same on every host.
//!
//! The kernel's self-tests (`kernel/src/selftest.rs`) know this layout and [`pattern`]; the
//! two must change together.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Result, step};

/// Disk size: 64 MiB in 512-byte sectors.
const SECTOR: u64 = 512;
const SECTORS: u64 = 64 * 1024 * 1024 / SECTOR;

/// Partition 1, "ochra-pattern": every 8-byte word holds [`pattern`] of its byte offset on
/// the disk.
pub const PATTERN_START: u64 = 2048;
pub const PATTERN_SECTORS: u64 = 32768;

/// The partition table, as an `sfdisk` script. Partition 2 ("ochra-scratch") is for the
/// kernel's write tests (P3b), partition 3 ("ochra-root") for ext4 (P3c).
const LAYOUT: &str = "\
label: gpt
label-id: 4F434852-4100-4000-8000-000000000000
unit: sectors
sector-size: 512
first-lba: 2048
last-lba: 131038
start=2048, size=32768, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, uuid=4F434852-4100-4000-8000-000000000001, name=\"ochra-pattern\"
start=34816, size=16384, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, uuid=4F434852-4100-4000-8000-000000000002, name=\"ochra-scratch\"
start=51200, size=77824, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, uuid=4F434852-4100-4000-8000-000000000003, name=\"ochra-root\"
";

/// The two test disks.
pub struct Disks {
    /// The disk as `sfdisk` wrote it.
    pub good: PathBuf,
    /// The same disk with a damaged primary GPT header, so the kernel must use the backup.
    pub damaged: PathBuf,
}

/// The 64-bit word at byte `offset` (a multiple of 8) of the pattern partition, stored
/// little-endian. Multiplying by an odd number is a bijection, so no two words of the disk
/// are equal: a read from the wrong place, or with bytes in the wrong order, is noticed.
pub fn pattern(offset: u64) -> u64 {
    (offset ^ 0x4f43_4852_4100_0000).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Builds both disks in `dir`.
pub fn build(dir: &Path) -> Result<Disks> {
    step("creating the test disks");
    let good = dir.join("disk.img");
    create(&good)?;

    let damaged = dir.join("disk-damaged-gpt.img");
    std::fs::copy(&good, &damaged)?;
    // Flip one byte of the disk GUID in the primary header (LBA 1, offset 56): its CRC32 no
    // longer matches. The backup header at the last LBA is untouched.
    let mut file = OpenOptions::new().read(true).write(true).open(&damaged)?;
    let offset = SECTOR + 56;
    let mut byte = [0];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut byte)?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(&[byte[0] ^ 0xff])?;
    Ok(Disks { good, damaged })
}

fn create(path: &Path) -> Result<()> {
    let file = File::create(path)?;
    file.set_len(SECTORS * SECTOR)?;
    drop(file);

    // `--no-reread --no-tell-kernel`: it is a file, not a disk the host kernel knows.
    let mut sfdisk = Command::new("sfdisk")
        .args(["--quiet", "--no-reread", "--no-tell-kernel"])
        .arg(path)
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start sfdisk (util-linux): {error}"))?;
    sfdisk
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(LAYOUT.as_bytes())?;
    let status = sfdisk.wait()?;
    if !status.success() {
        return Err(format!("sfdisk failed ({status})").into());
    }

    let mut file = OpenOptions::new().write(true).open(path)?;
    let start = PATTERN_START * SECTOR;
    let length = PATTERN_SECTORS * SECTOR;
    let bytes: Vec<u8> = (start..start + length)
        .step_by(8)
        .flat_map(|offset| pattern(offset).to_le_bytes())
        .collect();
    file.seek(SeekFrom::Start(start))?;
    file.write_all(&bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pattern is written where the partition table says partition 1 is.
    #[test]
    fn pattern_partition_matches_the_layout() {
        let line = LAYOUT
            .lines()
            .find(|line| line.contains("name=\"ochra-pattern\""))
            .expect("partition 1 is in the layout");
        assert!(line.starts_with(&format!("start={PATTERN_START}, size={PATTERN_SECTORS},")));
    }

    /// No two words of the disk are the same (the multiplier is odd, so this holds for all
    /// of them; checked here for the first megabyte of the partition).
    #[test]
    fn pattern_words_differ() {
        let start = PATTERN_START * SECTOR;
        let mut words: Vec<u64> = (start..start + 1024 * 1024)
            .step_by(8)
            .map(pattern)
            .collect();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), 1024 * 1024 / 8);
    }
}
