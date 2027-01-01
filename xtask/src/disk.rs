// SPDX-License-Identifier: MIT OR Apache-2.0

//! The test disks QEMU gives the kernel as NVMe and SATA drives (see `docs/storage.md`).
//!
//! The partition table is written by `sfdisk` (util-linux), not by our own code: the kernel's
//! GPT reader is then checked against an independent implementation, and a misreading of
//! the format cannot hide behind the same misreading in the image builder. Everything is
//! given explicitly (GUIDs, every start and size), so the image is the same on every host.
//!
//! Partition 3 holds the ext4 filesystem from `ext4.rs`.
//!
//! The four copies of the test disk (on `nvme0`, `nvme1`, SATA ports 1 and 2) hold the same
//! bytes but for their GUIDs: each has GUIDs of its own ([`layout`]), so `root=PARTUUID=`
//! names exactly one partition, as on a real machine.
//!
//! The kernel's self-tests (`kernel/src/selftest.rs`) know this layout and [`pattern`]; the
//! two must change together.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::tree::Tree;
use crate::{Result, erofs, ext4, step, written};

/// Disk size: 64 MiB in 512-byte sectors.
const SECTOR: u64 = 512;
const SECTORS: u64 = 64 * 1024 * 1024 / SECTOR;

/// Partition 1, "ochra-pattern": every 8-byte word holds [`pattern`] of its byte offset on
/// the disk.
pub const PATTERN_START: u64 = 2048;
pub const PATTERN_SECTORS: u64 = 32768;

/// The partition table of test disk `disk` (0 to 3), as an `sfdisk` script. Partition 2
/// ("ochra-scratch") is for the kernel's write tests (P3b), partition 3 ("ochra-root") for
/// ext4 (P3c). The disk's GUID ends in `{disk}0`, its partitions' in `{disk}{number}`; the
/// kernel's self-test (`kernel/src/selftest/storage.rs`) expects the same.
fn layout(disk: u32) -> String {
    let guid = |number: u32| format!("4F434852-4100-4000-8000-0000000000{disk}{number}");
    let partition = |start: u64, size: u64, number: u32, name: &str| {
        format!(
            "start={start}, size={size}, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, \
             uuid={}, name=\"{name}\"\n",
            guid(number)
        )
    };
    format!(
        "label: gpt\nlabel-id: {}\nunit: sectors\nsector-size: 512\nfirst-lba: 2048\n\
         last-lba: 131038\n{}{}{}",
        guid(0),
        partition(PATTERN_START, PATTERN_SECTORS, 1, "ochra-pattern"),
        partition(SCRATCH_START, SCRATCH_SECTORS, 2, "ochra-scratch"),
        partition(ROOT_START, ROOT_SECTORS, 3, "ochra-root"),
    )
}

/// Partition 2, "ochra-scratch": the kernel's write test writes [`written`] here.
const SCRATCH_START: u64 = 34816;
const SCRATCH_SECTORS: u64 = 16384;

/// Partition 3, "ochra-root": the ext4 filesystem.
const ROOT_START: u64 = 51200;
const ROOT_SECTORS: u64 = 77824;

/// The blocks of the scratch partition the kernel's write test writes, as (first block,
/// blocks); `kernel/src/selftest/storage.rs` has the same list.
const WRITES: [(u64, u64); 6] = [(0, 1), (8, 2), (20, 1), (100, 16), (1000, 1200), (16383, 1)];

/// The large disk: 2 TiB and 16 GiB, so block numbers above 2^32 exist (bytes 3 and 4 of a
/// 48-bit ATA block number, the upper half of NVMe's 64-bit one). The file is sparse: only
/// [`BIG_MARKERS`] are written, everything else reads as zeros.
pub const BIG_SECTORS: u64 = (1 << 32) + (1 << 25);

/// The blocks of the large disk that hold [`pattern`] of their byte offset, each with a
/// different byte of its number set: a block number that loses one of its bytes on the way
/// to the disk reads zeros instead. The kernel's self-test has the same list.
const BIG_MARKERS: [u64; 4] = [
    5,
    (1 << 24) + 3,
    (1 << 32) + (1 << 24) + (1 << 16) + (1 << 8) + 7,
    BIG_SECTORS - 1,
];

/// The test disks.
pub struct Disks {
    /// The test disk on NVMe (disk 0), a fresh copy of its template for each boot
    /// ([`Disks::refresh`]): writable, and the root disk of the boots from ext4.
    pub boot: DiskCopy,
    /// The same on SATA (disk 2), as a disk QEMU's model name says is virtual: writable.
    pub sata: DiskCopy,
    /// The same on SATA (disk 3), as a disk with another model name: the kernel must treat
    /// it as a real disk and never write to it (`docs/security.md`). QEMU's SATA disks
    /// cannot be read-only, so [`Disks::check_writes`] checks it after the boot.
    pub sata_foreign: DiskCopy,
    /// The test disk (disk 1) with a damaged primary GPT header, so the kernel must use the
    /// backup. Always read-only (see `qemu.rs`).
    pub damaged: PathBuf,
    /// The large disk ([`BIG_SECTORS`]), twice: as an NVMe namespace (read-only) and on
    /// SATA, with a model other than QEMU's (so the kernel must not write it either; QEMU
    /// cannot open one file for both). Made once per run.
    pub big_nvme: PathBuf,
    pub big_sata: PathBuf,
    /// The filesystems the kernel writes in the boot test (`written.rs`), each a fresh copy
    /// of its template for every boot: ext4 on `nvme2n1`, ext2 on `sde`, and the one marked
    /// read-only on `nvme2n2`.
    pub write_ext4: DiskCopy,
    pub write_ext2: DiskCopy,
    pub marked: DiskCopy,
    /// The EROFS filesystem (`erofs.rs`), on `nvme2n3`: a disk the kernel may write, but
    /// never has a reason to.
    pub erofs: DiskCopy,
}

/// A disk image QEMU gets, and the template every boot starts from.
pub struct DiskCopy {
    template: PathBuf,
    pub disk: PathBuf,
}

impl DiskCopy {
    fn new(template: PathBuf) -> Self {
        let name = template
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let disk = template.with_file_name(format!("disk-{name}"));
        Self { template, disk }
    }

    fn refresh(&self) -> Result<()> {
        std::fs::copy(&self.template, &self.disk)?;
        Ok(())
    }
}

impl Disks {
    /// Replaces the boot disk with a fresh copy of the template, so boots do not depend on
    /// each other.
    pub fn refresh(&self) -> Result<()> {
        for copy in self.copies() {
            copy.refresh()?;
        }
        Ok(())
    }

    fn copies(&self) -> [&DiskCopy; 7] {
        [
            &self.boot,
            &self.sata,
            &self.sata_foreign,
            &self.write_ext4,
            &self.write_ext2,
            &self.marked,
            &self.erofs,
        ]
    }

    /// Removes the copies that the last boot used. [`Disks::refresh`] makes them anew.
    pub fn remove_copies(&self) -> Result<()> {
        let build = crate::build_dir()?;
        for copy in self.copies() {
            if !copy.disk.starts_with(&build) {
                return Err(format!("{} is not in build/", copy.disk.display()).into());
            }
            std::fs::remove_file(&copy.disk)?;
        }
        Ok(())
    }

    /// Checks the filesystems of the boot test after a boot (`written.rs`): what
    /// `/checks/write` left on the two writable ones if it ran (`written`), or that they
    /// did not change; and that the one marked read-only and the EROFS one never change.
    pub fn check_filesystems(&self, written: bool) -> std::result::Result<(), String> {
        written::check_disk(
            &written::EXT4,
            &self.write_ext4.template,
            &self.write_ext4.disk,
            written,
        )?;
        written::check_disk(
            &written::EXT2,
            &self.write_ext2.template,
            &self.write_ext2.disk,
            written,
        )?;
        written::check_disk(
            &written::MARKED,
            &self.marked.template,
            &self.marked.disk,
            false,
        )?;
        compare(&self.erofs.disk, &self.erofs.template, false, None)
    }

    /// Checks, after a boot whose write tests ran, that the writable disks differ from the
    /// template in exactly the blocks the kernel wrote, and that those hold [`written`]: an
    /// independent check of what reached the disks, from the host. The foreign SATA disk
    /// must not have changed at all.
    ///
    /// After a boot from partition 3 of the NVMe disk mounted for writing (`root_written`),
    /// that partition is checked on its own instead ([`check_root`]).
    pub fn check_writes(&self, root_written: bool) -> std::result::Result<(), String> {
        let root = (ROOT_START * SECTOR, (ROOT_START + ROOT_SECTORS) * SECTOR);
        compare(
            &self.boot.disk,
            &self.boot.template,
            true,
            root_written.then_some(root),
        )?;
        if root_written {
            check_root(&self.boot.disk)?;
        }
        compare(&self.sata.disk, &self.sata.template, true, None)?;
        compare(
            &self.sata_foreign.disk,
            &self.sata_foreign.template,
            false,
            None,
        )?;
        check_big(&self.big_sata)
    }

    /// The SHA-256 of the pattern partition in the template, as hex, from the host's
    /// `sha256sum` (coreutils): what the kernel must give when the partition is read whole
    /// through `/dev` (`userspace/init.sh`).
    pub fn pattern_sha256(&self) -> Result<String> {
        let image = std::fs::read(&self.boot.template)?;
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

/// Makes the large disk in `path`: a sparse file with [`BIG_MARKERS`].
fn create_big(path: &Path) -> Result<()> {
    let mut file = File::create(path)?;
    file.set_len(BIG_SECTORS * SECTOR)?;
    for lba in BIG_MARKERS {
        file.seek(SeekFrom::Start(lba * SECTOR))?;
        file.write_all(&marker(lba))?;
    }
    Ok(())
}

/// Block `lba` of the large disk when it is a marker: [`pattern`] of its byte offsets.
fn marker(lba: u64) -> Vec<u8> {
    (lba * SECTOR..(lba + 1) * SECTOR)
        .step_by(8)
        .flat_map(|offset| pattern(offset).to_le_bytes())
        .collect()
}

/// Checks that the large disk in `path` still has its size and markers. (That the kernel
/// writes nothing to a disk that is not QEMU's is checked in full on the foreign SATA
/// disk; this one is too large to compare.)
fn check_big(path: &Path) -> std::result::Result<(), String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut file = File::open(path).map_err(|error| format!("{name}: {error}"))?;
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    if length != BIG_SECTORS * SECTOR {
        return Err(format!("{name} is {length} bytes"));
    }
    for lba in BIG_MARKERS {
        let mut block = vec![0; SECTOR as usize];
        file.seek(SeekFrom::Start(lba * SECTOR))
            .and_then(|_| file.read_exact(&mut block))
            .map_err(|error| format!("{name}: {error}"))?;
        if block != marker(lba) {
            return Err(format!("block {lba} of {name} changed"));
        }
    }
    Ok(())
}

/// What `/init` writes to the root disk when it boots from it mounted for writing
/// (`userspace/init.sh`).
pub const ROOT_MARKER: &str = "written by init from the root disk\n";

/// Partition 3 of the disk image `disk` after a boot from it, mounted for writing:
/// `e2fsck -fn` finds no problem, and `/written-at-boot` holds [`ROOT_MARKER`]. The
/// partition is copied out to `build/` first, a megabyte at a time.
fn check_root(disk: &Path) -> std::result::Result<(), String> {
    let copy = disk.with_file_name("root-after-boot.img");
    let extract = || -> std::io::Result<()> {
        let mut from = File::open(disk)?;
        from.seek(SeekFrom::Start(ROOT_START * SECTOR))?;
        let mut to = File::create(&copy)?;
        std::io::copy(&mut from.take(ROOT_SECTORS * SECTOR), &mut to)?;
        Ok(())
    };
    extract().map_err(|error| format!("copying partition 3 out: {error}"))?;
    ext4::check(&copy).map_err(|error| format!("the root partition: {error}"))?;
    let marker = written::debugfs_read(&copy, "cat /written-at-boot")?;
    if marker != ROOT_MARKER {
        return Err(format!(
            "/written-at-boot on the root partition holds {marker:?}"
        ));
    }
    Ok(())
}

/// Compares the disk image `path` with the template, with the kernel's writes put in if
/// `with_writes` ([`WRITES`] of [`written`]) and the bytes in `skip` (a range) left out,
/// naming the first byte that differs. A megabyte at a time, never the whole image
/// (CLAUDE.md).
fn compare(
    path: &Path,
    template: &Path,
    with_writes: bool,
    skip: Option<(u64, u64)>,
) -> std::result::Result<(), String> {
    const CHUNK: usize = 1 << 20;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let open = |path: &Path| File::open(path).map_err(|error| format!("{name}: {error}"));
    let (mut actual_file, mut template_file) = (open(path)?, open(template)?);
    let length = |file: &File| file.metadata().map(|metadata| metadata.len());
    let (actual_length, expected_length) = (
        length(&actual_file).map_err(|error| error.to_string())?,
        length(&template_file).map_err(|error| error.to_string())?,
    );
    if actual_length != expected_length {
        return Err(format!(
            "{name} is {actual_length} bytes, not {expected_length}"
        ));
    }
    let mut actual = vec![0; CHUNK];
    let mut expected = vec![0; CHUNK];
    let mut start = 0u64;
    while start < expected_length {
        let count = CHUNK.min((expected_length - start) as usize);
        actual_file
            .read_exact(&mut actual[..count])
            .and_then(|()| template_file.read_exact(&mut expected[..count]))
            .map_err(|error| format!("{name}: {error}"))?;
        if with_writes {
            put_writes(start, &mut expected[..count]);
        }
        let skipped = |at: usize| {
            skip.is_some_and(|(first, end)| (first..end).contains(&(start + at as u64)))
        };
        if let Some(at) = (0..count).find(|&at| actual[at] != expected[at] && !skipped(at)) {
            let offset = start + at as u64;
            return Err(format!(
                "byte {offset} (block {}) of {name} is {:#04x}, expected {:#04x}",
                offset / SECTOR,
                actual[at],
                expected[at]
            ));
        }
        start += count as u64;
    }
    Ok(())
}

/// Puts what the kernel's write test wrote ([`WRITES`]) into `bytes`, the part of the disk
/// that starts at byte `start` (a multiple of 8).
fn put_writes(start: u64, bytes: &mut [u8]) {
    let end = start + bytes.len() as u64;
    for (lba, blocks) in WRITES {
        let first = (SCRATCH_START + lba) * SECTOR;
        let last = first + blocks * SECTOR;
        for offset in (first.max(start)..last.min(end)).step_by(8) {
            let at = (offset - start) as usize;
            bytes[at..at + 8].copy_from_slice(&written(offset).to_le_bytes());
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

/// Builds the disks in `dir`, with the files of `tree` in the ext4 partition.
pub fn build(dir: &Path, tree: &Tree) -> Result<Disks> {
    let root = ext4::build(tree, dir)?;
    step("creating the test disks");
    let disks = Disks::at(dir);
    create(&disks.boot.template, 0, &root)?;
    create(&disks.damaged, 1, &root)?;
    create(&disks.sata.template, 2, &root)?;
    create(&disks.sata_foreign.template, 3, &root)?;
    // Flip one byte of the disk GUID in the primary header (LBA 1, offset 56): its CRC32 no
    // longer matches. The backup header at the last LBA is untouched.
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disks.damaged)?;
    let offset = SECTOR + 56;
    let mut byte = [0];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut byte)?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(&[byte[0] ^ 0xff])?;

    create_big(&disks.big_nvme)?;
    create_big(&disks.big_sata)?;
    for spec in [&written::EXT4, &written::EXT2, &written::MARKED] {
        written::build(spec, dir)?;
    }
    erofs::build(dir)?;
    disks.refresh()?;
    Ok(disks)
}

impl Disks {
    /// Where [`build`] puts the disks in `dir` (nothing is made here).
    pub fn at(dir: &Path) -> Self {
        let copy = |name: &str| DiskCopy {
            template: dir.join(format!("template-{name}.img")),
            disk: dir.join(format!("disk-{name}.img")),
        };
        Self {
            boot: copy("boot"),
            sata: copy("sata"),
            sata_foreign: copy("sata-foreign"),
            damaged: dir.join("disk-damaged-gpt.img"),
            big_nvme: dir.join("disk-big-nvme.img"),
            big_sata: dir.join("disk-big-sata.img"),
            write_ext4: DiskCopy::new(dir.join(written::EXT4.file)),
            write_ext2: DiskCopy::new(dir.join(written::EXT2.file)),
            marked: DiskCopy::new(dir.join(written::MARKED.file)),
            erofs: DiskCopy::new(dir.join("erofs.img")),
        }
    }
}

/// Makes test disk `disk` ([`layout`]) in `path`, with the ext4 filesystem `root` in
/// partition 3.
fn create(path: &Path, disk: u32, root: &Path) -> Result<()> {
    let file = File::create(path)?;
    file.set_len(SECTORS * SECTOR)?;
    drop(file);

    // `--no-reread --no-tell-kernel`: it is a file, not a disk the host kernel knows.
    partition(path, &layout(disk))?;

    let mut file = OpenOptions::new().write(true).open(path)?;
    let start = PATTERN_START * SECTOR;
    let length = PATTERN_SECTORS * SECTOR;
    let bytes: Vec<u8> = (start..start + length)
        .step_by(8)
        .flat_map(|offset| pattern(offset).to_le_bytes())
        .collect();
    file.seek(SeekFrom::Start(start))?;
    file.write_all(&bytes)?;

    let filesystem = std::fs::read(root)?;
    if filesystem.len() as u64 != ROOT_SECTORS * SECTOR {
        return Err(format!(
            "the ext4 filesystem is {} bytes, partition 3 is {}",
            filesystem.len(),
            ROOT_SECTORS * SECTOR
        )
        .into());
    }
    file.seek(SeekFrom::Start(ROOT_START * SECTOR))?;
    file.write_all(&filesystem)?;
    Ok(())
}

/// Writes the partition table that `script` describes into the disk image `path`.
pub fn partition(path: &Path, script: &str) -> Result<()> {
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
        .write_all(script.as_bytes())?;
    let status = sfdisk.wait()?;
    if !status.success() {
        return Err(format!("sfdisk failed ({status})").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pattern is written where the partition table says partition 1 is.
    #[test]
    fn pattern_partition_matches_the_layout() {
        let layout = layout(0);
        let line = layout
            .lines()
            .find(|line| line.contains("name=\"ochra-pattern\""))
            .expect("partition 1 is in the layout");
        assert!(line.starts_with(&format!("start={PATTERN_START}, size={PATTERN_SECTORS},")));
    }

    /// The ext4 filesystem fills partition 3 exactly.
    #[test]
    fn root_partition_matches_the_layout() {
        let layout = layout(0);
        let line = layout
            .lines()
            .find(|line| line.contains("name=\"ochra-root\""))
            .expect("partition 3 is in the layout");
        assert!(line.starts_with(&format!("start={ROOT_START}, size={ROOT_SECTORS},")));
        assert_eq!(ROOT_SECTORS * SECTOR, ext4::BYTES);
    }

    /// Every disk has GUIDs of its own, and each layout names each GUID once.
    #[test]
    fn guids_differ_between_disks() {
        let guids: Vec<String> = (0..4)
            .flat_map(|disk| {
                layout(disk)
                    .replace("label-id: ", "uuid=")
                    .split([' ', '\n', ','])
                    .filter_map(|word| word.strip_prefix("uuid="))
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut unique = guids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(guids.len(), 16);
        assert_eq!(unique.len(), 16);
    }

    /// The markers are on the large disk, and between them every byte of a block number up
    /// to byte 4 is set somewhere (a byte lost on the way to the disk reads zeros).
    #[test]
    fn big_markers_cover_the_block_number_bytes() {
        assert!(BIG_MARKERS.iter().all(|lba| *lba < BIG_SECTORS));
        const { assert!(BIG_SECTORS > 1 << 32) };
        for byte in 0..5 {
            assert!(
                BIG_MARKERS
                    .iter()
                    .any(|lba| (lba >> (8 * byte)) & 0xff != 0),
                "no marker sets byte {byte}"
            );
        }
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
