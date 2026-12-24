// SPDX-License-Identifier: MIT OR Apache-2.0

//! The root filesystem of the Arch Linux tests: first a directory on the host, which the
//! container for the comparison uses as it is ([`container`]), and from it an ext4 filesystem
//! on a disk for OchraOS ([`disk`]).
//!
//! pacman is not needed: its packages are archives of files that begin at `/`. What pacman
//! would do besides unpacking is left out (the `.INSTALL` scripts add `/usr/bin/bash` to
//! `/etc/shells`, hooks fill caches of certificates and the like), except for `ldconfig`.
//!
//! Nothing here runs as root. That all files belong to root in the image is the work of a user
//! namespace: inside one, our own user can have the number 0 (user_namespaces(7)).

use std::path::{Path, PathBuf};
use std::process::Command;

use super::{directory, packages};
use crate::{Result, disk, ext4, root, run, step};

/// The disk: 1 GiB, with a single partition from its second MiB up to its last one.
const DISK_BYTES: u64 = 1 << 30;
const PARTITION_START: u64 = 1 << 20;
const PARTITION_BYTES: u64 = DISK_BYTES - 2 * PARTITION_START;

/// The partition's GUID, for `root=PARTUUID=`.
pub const PARTITION_ID: &str = "4f434852-4100-4000-8000-0000000000a1";
const DISK_ID: &str = "4f434852-4100-4000-8000-0000000000a0";
const FILESYSTEM_ID: &str = "4f434852-4100-4000-8000-0000000000e6";

/// What is in the packages besides files to install.
const METADATA: [&str; 5] = [".PKGINFO", ".BUILDINFO", ".MTREE", ".INSTALL", ".CHANGELOG"];

/// The packages unpacked, with our tests in `/tests` and an empty `/results`. Unpacks only when
/// the list of packages has changed.
pub fn files() -> Result<PathBuf> {
    let packages = packages::packages()?;
    let files = directory()?.join("root");
    // Written last, so a directory without it is not complete.
    let made_from = directory()?.join("root.made-from");
    let list = std::fs::read_to_string(packages::list_file())?;
    if std::fs::read_to_string(&made_from).ok().as_ref() != Some(&list) {
        step("unpacking the Arch packages");
        for old in [&files, &made_from] {
            if old.is_dir() {
                std::fs::remove_dir_all(old)?;
            } else if old.exists() {
                std::fs::remove_file(old)?;
            }
        }
        std::fs::create_dir_all(&files)?;
        for package in &packages {
            unpack(package, &files)?;
        }
        for mount_point in ["results", "tests"] {
            std::fs::create_dir(files.join(mount_point))?;
        }
        run(container(&files, true)?.arg("/usr/bin/ldconfig"))?;
        std::fs::write(&made_from, list)?;
    }
    copy_tests(&files.join("tests"))?;
    Ok(files)
}

fn unpack(package: &Path, files: &Path) -> Result<()> {
    let mut tar = Command::new("tar");
    tar.args(["--extract", "--zstd", "--preserve-permissions"])
        // A colon in the name (`zlib-1:1.3…`, the 1 is pacman's "epoch") is no remote host.
        .arg("--force-local")
        .arg("--file")
        .arg(package)
        .arg("--directory")
        .arg(files);
    for name in METADATA {
        tar.arg(format!("--exclude={name}"));
    }
    run(&mut tar)
}

/// Replaces `/tests` with `userspace/arch/`.
fn copy_tests(tests: &Path) -> Result<()> {
    std::fs::remove_dir_all(tests)?;
    run(Command::new("cp")
        .args(["--recursive", "--preserve=mode,timestamps"])
        .arg(root().join("userspace/arch"))
        .arg(tests))
}

/// A command that runs what is added to it on the host's Linux, but with `files` as the root
/// directory, as root there, with an empty environment and no network: bubblewrap.
pub fn container(files: &Path, writable: bool) -> Result<Command> {
    let mut bwrap = Command::new("bwrap");
    bwrap
        .args(["--unshare-all", "--die-with-parent", "--new-session"])
        .args(["--uid", "0", "--gid", "0", "--hostname", "ochraos"])
        // All the rights of root inside the container (chroot, chown); none outside.
        .args(["--cap-add", "ALL"])
        .arg(if writable { "--bind" } else { "--ro-bind" })
        .arg(files)
        .arg("/")
        .args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"])
        .args(["--clearenv", "--chdir", "/"]);
    Ok(bwrap)
}

/// Makes the disk image `disk` with the files in `files`.
pub fn disk(files: &Path, disk: &Path) -> Result<()> {
    step("creating the Arch disk");
    if disk.exists() {
        std::fs::remove_file(disk)?;
    }
    std::fs::File::create(disk)?.set_len(DISK_BYTES)?;
    disk::partition(
        disk,
        &format!(
            "label: gpt\nlabel-id: {DISK_ID}\nunit: sectors\nsector-size: 512\n\
             start={}, size={}, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, \
             uuid={PARTITION_ID}, name=\"ochra-arch\"\n",
            PARTITION_START / 512,
            PARTITION_BYTES / 512
        ),
    )?;

    let config = directory()?.join("mke2fs.conf");
    std::fs::write(&config, ext4::CONFIG)?;
    // The whole host as it is, but we are root: so the files are root's in the image too.
    let mut mkfs = Command::new("bwrap");
    mkfs.args(["--unshare-user", "--uid", "0", "--gid", "0"])
        .args(["--dev-bind", "/", "/", "mkfs.ext4"])
        .env("LC_ALL", "C")
        .env("MKE2FS_CONFIG", &config)
        .args(["-q", "-F", "-b", "4096", "-I", "256", "-m", "0"])
        .args(["-N", "65536", "-J", "size=16"])
        .args([
            "-O",
            ext4::FEATURES,
            "-U",
            FILESYSTEM_ID,
            "-L",
            "ochra-arch",
        ])
        .arg("-E")
        .arg(format!(
            "lazy_itable_init=0,lazy_journal_init=0,root_owner=0:0,offset={PARTITION_START}"
        ))
        .arg("-d")
        .arg(files)
        .arg(disk)
        .arg(format!("{}k", PARTITION_BYTES / 1024));
    run(&mut mkfs)
}

/// The filesystem on the disk image, as e2fsprogs take it.
pub fn filesystem(disk: &Path) -> PathBuf {
    let mut name = disk.as_os_str().to_owned();
    name.push(format!("?offset={PARTITION_START}"));
    PathBuf::from(name)
}
