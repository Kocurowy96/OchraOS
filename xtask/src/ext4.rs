// SPDX-License-Identifier: MIT OR Apache-2.0

//! The ext4 filesystem on the test disks' partition 3 ("ochra-root"), made by e2fsprogs from
//! the same files as the initramfs ([`Tree`]), so the kernel can boot from it in P4.
//!
//! Like the partition table (`disk.rs`), it comes from an independent implementation, not
//! our own code: the kernel's ext4 reader is checked against what `mkfs.ext4` writes, and
//! `e2fsck` checks the result. Nothing is left to defaults that change between e2fsprogs
//! versions or hosts: every feature is listed with `-O`, the configuration file
//! (`/etc/mke2fs.conf`) is replaced by our own, and UUID, hash seed and time are fixed.
//! `mkfs.ext4 -d` copies owners and times from the host's files, so `debugfs` sets them
//! afterwards: everything belongs to root and carries [`TIME`].

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::tree::Tree;
use crate::{Result, step};

/// The filesystem's size: partition 3 of the test disks (`disk.rs` checks it fits).
pub const BYTES: u64 = 77824 * 512;

/// The filesystem UUID; the kernel's self-test looks for it.
pub const UUID: &str = "4f434852-4100-4000-8000-0000000000e4";

/// The volume label; the kernel's self-test looks for it too.
pub const LABEL: &str = "ochra-root";

/// The seed of the directory index hashes; random by default.
const HASH_SEED: &str = "4f434852-4100-4000-8000-0000000000e5";

/// Every timestamp in the filesystem: 2025-12-01 00:00:00 UTC.
const TIME: u64 = 1_764_547_200;

/// The features, all of them explicit (`none` first clears the defaults). They are the
/// ones e2fsprogs 1.47 turns on for ext4 by default, so the kernel meets what a current
/// distribution makes, including checksums (`metadata_csum`) and the orphan file.
const FEATURES: &str = "none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,\
64bit,flex_bg,sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum,orphan_file";

/// Our `mke2fs.conf` instead of the host's. The `ext4` and `small` types must exist, or
/// `mkfs.ext4` warns; what they set would otherwise come from defaults built into
/// e2fsprogs.
const CONFIG: &str = "\
[fs_types]
\text4 = {
\t\tinode_size = 256
\t\thash_alg = half_md4
\t\tdefault_mntopts = acl,user_xattr
\t}
\tsmall = {
\t\tinode_size = 256
\t}
";

/// Builds the filesystem with the files of `tree` in `dir` and checks it. Returns the path
/// of the image file.
pub fn build(tree: &Tree, dir: &Path) -> Result<PathBuf> {
    step("creating the ext4 filesystem");
    let files = dir.join("ext4-files");
    if files.exists() {
        std::fs::remove_dir_all(&files)?;
    }
    tree.write_to(&files)?;
    let config = dir.join("mke2fs.conf");
    std::fs::write(&config, CONFIG)?;

    let image = dir.join("ext4.img");
    if image.exists() {
        std::fs::remove_file(&image)?;
    }
    std::fs::File::create(&image)?.set_len(BYTES)?;

    let extended =
        format!("lazy_itable_init=0,lazy_journal_init=0,root_owner=0:0,hash_seed={HASH_SEED}");
    let mut mkfs = e2fsprogs("mkfs.ext4");
    mkfs.env("MKE2FS_CONFIG", &config)
        // Quiet; overwrite without asking; 4 KiB blocks, 256-byte inodes, 2048 inodes, no
        // blocks reserved for root, 16 groups per flex group, a 4 MiB journal.
        .args([
            "-q", "-F", "-b", "4096", "-I", "256", "-N", "2048", "-m", "0",
        ])
        .args(["-G", "16", "-J", "size=4", "-e", "continue"])
        .args(["-O", FEATURES, "-E", &extended, "-U", UUID, "-L", LABEL])
        .arg("-d")
        .arg(&files)
        .arg(&image);
    crate::run(&mut mkfs)?;

    // `-f`: commands from a file, one `sif` (set inode field) per field. `debugfs` names
    // the root `/`; the tree's paths have no leading slash.
    let mut commands = String::new();
    let paths = ["", "lost+found"]
        .into_iter()
        .chain(tree.entries.iter().map(|(path, _)| path.as_str()));
    for path in paths {
        for (field, value) in [
            ("uid", String::from("0")),
            ("gid", String::from("0")),
            ("atime", format!("@{TIME}")),
            ("mtime", format!("@{TIME}")),
            ("crtime", format!("@{TIME}")),
            ("ctime", format!("@{TIME}")),
        ] {
            commands.push_str(&format!("sif /{path} {field} {value}\n"));
        }
    }
    let script = dir.join("ext4-fixups.debugfs");
    std::fs::write(&script, commands)?;
    let mut debugfs = e2fsprogs("debugfs");
    debugfs.arg("-w").arg("-f").arg(&script).arg(&image);
    let output = debugfs.output()?;
    // `debugfs` reports a failed command on its error output but still exits with 0; it
    // echoes each command there too (lines starting with "debugfs ").
    let errors: Vec<&str> = std::str::from_utf8(&output.stderr)?
        .lines()
        .filter(|line| !line.starts_with("debugfs "))
        .collect();
    if !output.status.success() || !errors.is_empty() {
        return Err(format!("debugfs failed: {}", errors.join("; ")).into());
    }

    check(&image)?;
    Ok(image)
}

/// Checks the filesystem in `image` with `e2fsck`, without changing it (`-n`), even if it
/// looks clean (`-f`).
pub fn check(image: &Path) -> Result<()> {
    let mut e2fsck = e2fsprogs("e2fsck");
    e2fsck.args(["-f", "-n"]).arg(image);
    let output = e2fsck.output()?;
    if !output.status.success() {
        return Err(format!(
            "e2fsck found problems in {} ({}):\n{}{}",
            image.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

/// A command from e2fsprogs, with messages in English and the clock stopped at [`TIME`]
/// (`E2FSPROGS_FAKE_TIME`), which ends up in the superblock and the new inodes.
fn e2fsprogs(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env("LC_ALL", "C")
        .env("E2FSPROGS_FAKE_TIME", TIME.to_string());
    command
}
