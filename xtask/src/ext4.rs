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
//!
//! Besides the tree, the filesystem holds `htree/`: directories too large for a single
//! block, which `e2fsck -D` gives a directory index (an "htree", `docs/ext4.md`), so the
//! kernel looks names up through one. `htree/many` holds [`MANY_FILES`] empty files;
//! `htree/links` holds [`LINKS`] hard links to `htree/target`, with names of 200 bytes, so
//! many that its index needs a second level.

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
pub const TIME: u64 = 1_764_547_200;

/// The inodes: the tree, [`MANY_FILES`] and some room. The kernel's self-test checks it.
pub const INODES: u32 = 8192;

/// The empty files in `htree/many`, named by [`many_name`].
pub const MANY_FILES: usize = 5000;

/// The hard links to `htree/target` in `htree/links`, named by [`link_name`].
pub const LINKS: usize = 10_000;

/// What `htree/target` holds.
pub const TARGET_DATA: &[u8] = b"one inode, many names\n";

/// The name of file `index` in `htree/many`: `file-00042`.
pub fn many_name(index: usize) -> String {
    format!("file-{index:05}")
}

/// The name of link `index` in `htree/links`: `link-00042-` filled up with `x` to 200 bytes.
pub fn link_name(index: usize) -> String {
    format!("{:x<200}", format!("link-{index:05}-"))
}

/// The features, all of them explicit (`none` first clears the defaults). They are the
/// ones e2fsprogs 1.47 turns on for ext4 by default, so the kernel meets what a current
/// distribution makes, including checksums (`metadata_csum`) and the orphan file.
pub const FEATURES: &str = "none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,\
64bit,flex_bg,sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum,orphan_file";

/// Our `mke2fs.conf` instead of the host's. The `ext4`, `ext2` (`written.rs`) and `small`
/// types must exist, or `mke2fs` warns; what they set would otherwise come from defaults built into
/// e2fsprogs.
pub const CONFIG: &str = "\
[fs_types]
\text4 = {
\t\tinode_size = 256
\t\thash_alg = half_md4
\t\tdefault_mntopts = acl,user_xattr
\t}
\tsmall = {
\t\tinode_size = 256
\t}
\text2 = {
\t\tinode_size = 128
\t}
";

/// Builds the filesystem with the files of `tree` in `dir` and checks it. Returns the path
/// of the image file.
pub fn build(tree: &Tree, dir: &Path) -> Result<PathBuf> {
    step("creating the ext4 filesystem");
    let files = files(dir);
    if files.exists() {
        std::fs::remove_dir_all(&files)?;
    }
    tree.write_to(&files)?;
    let extra = write_htree(&files)?;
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
        // Quiet; overwrite without asking; 4 KiB blocks, 256-byte inodes, [`INODES`]
        // inodes, no blocks reserved for root, 16 groups per flex group, a 4 MiB journal.
        .args(["-q", "-F", "-b", "4096", "-I", "256", "-m", "0"])
        .args(["-N", &INODES.to_string()])
        .args(["-G", "16", "-J", "size=4", "-e", "continue"])
        .args(["-O", FEATURES, "-E", &extended, "-U", UUID, "-L", LABEL])
        .arg("-d")
        .arg(&files)
        .arg(&image);
    crate::run(&mut mkfs)?;

    index_directories(&image)?;
    let paths = ["", "lost+found"]
        .into_iter()
        .chain(tree.entries.iter().map(|(path, _)| path.as_str()))
        .chain(extra.iter().map(String::as_str));
    fix_owners_and_times(&image, &dir.join("ext4-fixups.debugfs"), paths)?;

    check(&image)?;
    Ok(image)
}

/// Where [`build`] leaves the files it makes the filesystem from; the EROFS test disk is
/// made from the same ones (`erofs.rs`).
pub fn files(dir: &Path) -> PathBuf {
    dir.join("ext4-files")
}

/// Gives a directory index to every directory longer than a block: `mkfs -d` writes them
/// all as lists, and `e2fsck -D` indexes them (`-y` lets it; exit status 1 means "changed
/// it", as asked).
pub fn index_directories(image: &Path) -> Result<()> {
    let mut e2fsck = e2fsprogs("e2fsck");
    e2fsck.args(["-f", "-y", "-D"]).arg(image);
    let output = e2fsck.output()?;
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(format!(
            "e2fsck -D failed on {} ({}):\n{}{}",
            image.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

/// `mkfs -d` copies owners and times from the host's files: every inode at `paths` (no
/// leading slash; "" is the root) becomes root's, with [`TIME`]. Through `debugfs` and the
/// script file `script`, one `sif` (set inode field) per field.
pub fn fix_owners_and_times<'a>(
    image: &Path,
    script: &Path,
    paths: impl Iterator<Item = &'a str>,
) -> Result<()> {
    let mut commands = String::new();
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
    debugfs(image, script, &commands)
}

/// Writes `htree/` into `files` (see the module's description). Returns the paths whose
/// inodes need their owner and times set: each inode once, so not the links.
fn write_htree(files: &Path) -> Result<Vec<String>> {
    use std::os::unix::fs::PermissionsExt;

    let mut paths = Vec::new();
    for directory in ["htree", "htree/many", "htree/links"] {
        let at = files.join(directory);
        std::fs::create_dir(&at)?;
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755))?;
        paths.push(String::from(directory));
    }
    for index in 0..MANY_FILES {
        let path = format!("htree/many/{}", many_name(index));
        std::fs::write(files.join(&path), b"")?;
        std::fs::set_permissions(files.join(&path), std::fs::Permissions::from_mode(0o644))?;
        paths.push(path);
    }
    let target = files.join("htree/target");
    std::fs::write(&target, TARGET_DATA)?;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))?;
    paths.push(String::from("htree/target"));
    for index in 0..LINKS {
        std::fs::hard_link(&target, files.join("htree/links").join(link_name(index)))?;
    }
    Ok(paths)
}

/// Runs `debugfs` commands that change `image`, through the script file `script`.
pub fn debugfs(image: &Path, script: &Path, commands: &str) -> Result<()> {
    std::fs::write(script, commands)?;
    let mut debugfs = e2fsprogs("debugfs");
    debugfs.arg("-w").arg("-f").arg(script).arg(image);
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
    Ok(())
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
pub fn e2fsprogs(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env("LC_ALL", "C")
        .env("E2FSPROGS_FAKE_TIME", TIME.to_string());
    command
}
