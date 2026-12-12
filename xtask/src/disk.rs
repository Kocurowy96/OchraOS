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

/// Partition 2, "ochra-scratch": the kernel's write test writes [`written`] here.
const SCRATCH_START: u64 = 34816;

/// The blocks of the scratch partition the kernel's write test writes, as (first block,
/// blocks); `kernel/src/selftest/storage.rs` has the same list.
const WRITES: [(u64, u64); 6] = [(0, 1), (8, 2), (20, 1), (100, 16), (1000, 1200), (16383, 1)];

/// The test disks.
pub struct Disks {
    /// The disk as `sfdisk` wrote it, never given to QEMU.
    template: PathBuf,
    /// A fresh, writable copy of the template for each boot ([`Disks::refresh`]).
    pub boot: PathBuf,
    /// The disk with a damaged primary GPT header, so the kernel must use the backup.
    /// Always read-only (see `qemu.rs`).
    pub damaged: PathBuf,
}

impl Disks {
    /// Replaces the boot disk with a fresh copy of the template, so boots do not depend on
    /// each other.
    pub fn refresh(&self) -> Result<()> {
        std::fs::copy(&self.template, &self.boot)?;
        Ok(())
    }

    /// Checks, after a boot whose write test ran, that the boot disk differs from the
    /// template in exactly the blocks the kernel wrote, and that those hold [`written`]: an
    /// independent check of what reached the disk, from the host.
    pub fn check_writes(&self) -> std::result::Result<(), String> {
        let mut expected = std::fs::read(&self.template).map_err(|error| error.to_string())?;
        for (lba, blocks) in WRITES {
            let start = (SCRATCH_START + lba) * SECTOR;
            for offset in (start..start + blocks * SECTOR).step_by(8) {
                let at = offset as usize;
                expected[at..at + 8].copy_from_slice(&written(offset).to_le_bytes());
            }
        }
        let actual = std::fs::read(&self.boot).map_err(|error| error.to_string())?;
        if actual.len() != expected.len() {
            return Err(format!(
                "the disk is {} bytes, not {}",
                actual.len(),
                expected.len()
            ));
        }
        match actual.iter().zip(&expected).position(|(a, b)| a != b) {
            None => Ok(()),
            Some(offset) => Err(format!(
                "byte {offset} (block {}) of the disk is {:#04x}, expected {:#04x}",
                offset as u64 / SECTOR,
                actual[offset],
                expected[offset]
            )),
        }
    }

    /// The SHA-256 of the pattern partition in the template, as hex, from the host's
    /// `sha256sum` (coreutils): what the kernel must give when the partition is read whole
    /// through `/dev` (`userspace/init.sh`).
    pub fn pattern_sha256(&self) -> Result<String> {
        let image = std::fs::read(&self.template)?;
        let start = (PATTERN_START * SECTOR) as usize;
        let partition = &image[start..start + (PATTERN_SECTORS * SECTOR) as usize];
        let mut sha256sum = Command::new("sha256sum")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        sha256sum
            .stdin
            .take()
            .ok_or("sha256sum has no input")?
            .write_all(partition)?;
        let output = sha256sum.wait_with_output()?;
        let text = String::from_utf8(output.stdout)?;
        match text.split_whitespace().next() {
            Some(sum) if output.status.success() && sum.len() == 64 => Ok(sum.to_string()),
            _ => Err(format!("sha256sum gave {text:?}").into()),
        }
    }
}

/// The 64-bit word at byte `offset` (a multiple of 8) of the pattern partition, stored
/// little-endian. Multiplying by an odd number is a bijection, so no two words of the disk
/// are equal: a read from the wrong place, or with bytes in the wrong order, is noticed.
pub fn pattern(offset: u64) -> u64 {
    (offset ^ 0x4f43_4852_4100_0000).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// What the kernel's write test puts at byte `offset` (a multiple of 8) of the scratch
/// partition: unlike [`pattern`], so a write that lands in the wrong partition is noticed.
pub fn written(offset: u64) -> u64 {
    pattern(offset) ^ 0x5343_5241_5443_4821
}

/// Builds the disks in `dir`.
pub fn build(dir: &Path) -> Result<Disks> {
    step("creating the test disks");
    let template = dir.join("disk.img");
    create(&template)?;

    let damaged = dir.join("disk-damaged-gpt.img");
    std::fs::copy(&template, &damaged)?;
    // Flip one byte of the disk GUID in the primary header (LBA 1, offset 56): its CRC32 no
    // longer matches. The backup header at the last LBA is untouched.
    let mut file = OpenOptions::new().read(true).write(true).open(&damaged)?;
    let offset = SECTOR + 56;
    let mut byte = [0];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut byte)?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(&[byte[0] ^ 0xff])?;

    let disks = Disks {
        template,
        boot: dir.join("disk-boot.img"),
        damaged,
    };
    disks.refresh()?;
    Ok(disks)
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
