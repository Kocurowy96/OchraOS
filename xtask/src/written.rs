// SPDX-License-Identifier: MIT OR Apache-2.0

//! The filesystems the kernel writes in the boot test, and the checks of what it left on
//! them (`docs/ext4.md`, "As built in P4b2").
//!
//! `/checks/write` (`userspace/checks/write.c`) mounts each of the two writable ones, changes
//! it in every way the kernel can, checks its own results, unmounts it, mounts it again and
//! checks that everything came back from the disk. It repeats the names and contents below;
//! the two must change together. After the boot, e2fsprogs, an implementation independent
//! of ours, judges the result: `e2fsck -fn` must find nothing wrong, `dumpe2fs` must call
//! the filesystem clean (it was unmounted), and `debugfs` must read back the tree the check
//! leaves: names, contents, link counts, owner, mode, times and the blocks a sparse file
//! uses.
//!
//! Each is a whole disk without a partition table, as `mkfs /dev/sde` makes one:
//! - [`EXT4`] on a third NVMe controller (`nvme2n1`): 4 KiB blocks and the root
//!   filesystem's features (extents, checksums, a journal, the orphan file);
//! - [`EXT2`] on SATA port 4 (`sde`): 1 KiB blocks, so one page of the page cache spans four
//!   blocks, block maps, and 128-byte inodes, which keep no nanoseconds;
//! - [`MARKED`], a small ext2 with the `read-only` feature, as the second namespace of the
//!   third NVMe controller (`nvme2n2`): the kernel must mount it read-only even when asked
//!   to write (`/checks/ext4`), and change nothing on it.
//!
//! A boot that does not run `/checks/write` must leave all three as they were.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::ext4::{CONFIG, check, debugfs, e2fsprogs, fix_owners_and_times, index_directories};
use crate::{Result, step};

/// One filesystem for the boot test.
pub struct Spec {
    /// The image's file name in `build/`.
    pub file: &'static str,
    /// `mke2fs -t`.
    kind: &'static str,
    block_size: u32,
    inode_size: u32,
    /// Every feature, explicitly (`none` first clears the defaults).
    features: &'static str,
    megabytes: u64,
    inodes: u32,
    uuid: &'static str,
    label: &'static str,
    /// What the check expects in `/sparse` (see [`check_written`]): its blocks, in 512-byte
    /// sectors as `debugfs stat` counts them.
    sparse_sectors: u64,
    /// The inodes are large enough for nanoseconds.
    nanoseconds: bool,
}

/// The ext4 filesystem `/checks/write` changes, on `nvme2n1`.
pub const EXT4: Spec = Spec {
    file: "write-ext4.img",
    kind: "ext4",
    block_size: 4096,
    inode_size: 256,
    features: crate::ext4::FEATURES,
    // Room for a file larger than what the kernel keeps cached (`/checks/lowmemory`).
    megabytes: 32,
    inodes: 4096,
    uuid: "4f434852-4100-4000-8000-0000000000e6",
    label: "ochra-write4",
    // Two data blocks ("end" and "tail"); both extents fit in the inode.
    sparse_sectors: 16,
    nanoseconds: true,
};

/// The ext2 filesystem `/checks/write` changes, on `sde`.
pub const EXT2: Spec = Spec {
    file: "write-ext2.img",
    kind: "ext2",
    block_size: 1024,
    inode_size: 128,
    features: "none,ext_attr,resize_inode,dir_index,filetype,sparse_super,large_file",
    megabytes: 16,
    inodes: 4096,
    uuid: "4f434852-4100-4000-8000-0000000000e7",
    label: "ochra-write2",
    // Two data blocks, the double indirect block and one indirect block for each (they
    // are 1024 blocks apart, an indirect block maps 256). Three more would mean that the
    // zeros of the page around "end" took blocks in the hole.
    sparse_sectors: 10,
    nanoseconds: false,
};

/// The filesystem marked read-only, on `nvme2n2`.
pub const MARKED: Spec = Spec {
    file: "read-only.img",
    kind: "ext2",
    block_size: 1024,
    inode_size: 128,
    features: "none,ext_attr,resize_inode,dir_index,filetype,sparse_super,large_file",
    megabytes: 4,
    inodes: 128,
    uuid: "4f434852-4100-4000-8000-0000000000e8",
    label: "ochra-marked",
    sparse_sectors: 0,
    nanoseconds: false,
};

/// The seed of the directory index hashes (random by default).
const HASH_SEED: &str = "4f434852-4100-4000-8000-0000000000e9";

/// The files in `indexed/` at the start, named [`entry_name`]; `e2fsck -D` indexes it.
pub const INDEXED: usize = 400;
/// `existing.txt`: [`EXISTING`] bytes of [`existing_byte`].
pub const EXISTING: u64 = 10_000;
/// What `hello.txt` on [`MARKED`] holds.
pub const MARKED_DATA: &[u8] = b"read only\n";

pub fn entry_name(index: usize) -> String {
    format!("entry-{index:03}")
}

pub fn existing_byte(offset: u64) -> u8 {
    b'a' + (offset % 26) as u8
}

/// Byte `offset` of `data.bin` and of the start of `truncated` (`write.c`'s `data_byte`).
fn data_byte(offset: u64) -> u8 {
    (offset.wrapping_mul(131).wrapping_add(offset >> 13)) as u8
}

/// Makes the filesystem `spec` in `dir` and checks it with `e2fsck`. Returns the image.
pub fn build(spec: &Spec, dir: &Path) -> Result<PathBuf> {
    step(&format!("creating {}", spec.file));
    let stem = spec.file.trim_end_matches(".img");
    let files = dir.join(format!("{stem}-files"));
    if files.exists() {
        std::fs::remove_dir_all(&files)?;
    }
    let paths = write_files(spec, &files)?;
    let config = dir.join("mke2fs.conf");
    std::fs::write(&config, CONFIG)?;

    let image = dir.join(spec.file);
    if image.exists() {
        std::fs::remove_file(&image)?;
    }
    File::create(&image)?.set_len(spec.megabytes << 20)?;
    let extended =
        format!("lazy_itable_init=0,lazy_journal_init=0,root_owner=0:0,hash_seed={HASH_SEED}");
    let mut mke2fs = e2fsprogs("mke2fs");
    mke2fs
        .env("MKE2FS_CONFIG", &config)
        .args(["-q", "-F", "-t", spec.kind])
        .args(["-b", &spec.block_size.to_string()])
        .args(["-I", &spec.inode_size.to_string()])
        .args(["-N", &spec.inodes.to_string(), "-m", "0"])
        .args(["-O", spec.features, "-E", &extended])
        .args(["-U", spec.uuid, "-L", spec.label]);
    if spec.features.contains("has_journal") {
        // The smallest journal e2fsprogs makes (1024 blocks), so the check has room to fill.
        mke2fs.args(["-J", "size=4"]);
    }
    mke2fs.arg("-d").arg(&files).arg(&image);
    crate::run(&mut mke2fs)?;

    index_directories(&image)?;
    let script = dir.join(format!("{stem}-fixups.debugfs"));
    let all = ["", "lost+found"]
        .into_iter()
        .chain(paths.iter().map(String::as_str));
    fix_owners_and_times(&image, &script, all)?;
    if spec.file == MARKED.file {
        debugfs(&image, &script, "feature read-only\n")?;
    }
    check(&image)?;
    Ok(image)
}

/// The files the filesystem starts with, in `files`. Returns their paths.
fn write_files(spec: &Spec, files: &Path) -> Result<Vec<String>> {
    use std::os::unix::fs::PermissionsExt;

    let mut paths = Vec::new();
    std::fs::create_dir_all(files)?;
    let mut file = |path: &str, data: &[u8]| -> Result<()> {
        std::fs::write(files.join(path), data)?;
        std::fs::set_permissions(files.join(path), std::fs::Permissions::from_mode(0o644))?;
        paths.push(String::from(path));
        Ok(())
    };
    if spec.file == MARKED.file {
        file("hello.txt", MARKED_DATA)?;
        return Ok(paths);
    }
    let existing: Vec<u8> = (0..EXISTING).map(existing_byte).collect();
    file("existing.txt", &existing)?;
    std::fs::create_dir(files.join("indexed"))?;
    std::fs::set_permissions(
        files.join("indexed"),
        std::fs::Permissions::from_mode(0o755),
    )?;
    for index in 0..INDEXED {
        file(&format!("indexed/{}", entry_name(index)), b"")?;
    }
    paths.push(String::from("indexed"));
    Ok(paths)
}

/// Checks, after a boot, what is on the copy `disk` of `spec`'s image `template`: if the
/// boot ran `/checks/write` on it (`written`), the tree that check leaves, judged by
/// e2fsprogs; otherwise that it did not change at all.
pub fn check_disk(
    spec: &Spec,
    template: &Path,
    disk: &Path,
    written: bool,
) -> std::result::Result<(), String> {
    let result = if written {
        check_written(spec, disk)
    } else {
        same_bytes(template, disk)
    };
    result.map_err(|problem| format!("{}: {problem}", spec.file))
}

/// What `/checks/write` leaves (its `check_final_tree` checks the same from the inside).
fn check_written(spec: &Spec, image: &Path) -> std::result::Result<(), String> {
    check(image).map_err(|error| error.to_string())?;
    let header = tool(e2fsprogs("dumpe2fs").arg("-h").arg(image))?;
    let state = header
        .lines()
        .find_map(|line| line.strip_prefix("Filesystem state:"))
        .map(str::trim);
    if state != Some("clean") {
        return Err(format!("dumpe2fs: the state is {state:?}, not clean"));
    }

    let root = listing(image, "/")?;
    expect_names(
        &root,
        &[
            "lost+found",
            "indexed",
            "existing.txt",
            "data.bin",
            "mapped",
            "sparse",
            "truncated",
            "renamed",
            "victim",
            "link-a",
            "link-b",
            "symlink",
            "modes",
            "dir",
            "null",
            "appended",
            "after-remount",
        ],
        "/",
    )?;
    let indexed: Vec<String> = (100..INDEXED)
        .map(entry_name)
        .chain((0..50).map(|index| format!("added-{index:03}")))
        .collect();
    expect_names(&listing(image, "/indexed")?, &indexed, "/indexed")?;
    expect_names(&listing(image, "/dir")?, &["sub", "many"], "/dir")?;
    expect_names(&listing(image, "/dir/sub")?, &["file"], "/dir/sub")?;
    let many: Vec<String> = (1..3000)
        .step_by(2)
        .map(|index| format!("file-{index:04}"))
        .collect();
    expect_names(&listing(image, "/dir/many")?, &many, "/dir/many")?;

    // Contents, compared piece by piece (CLAUDE.md: never a large file whole).
    let small: [(&str, &[u8]); 7] = [
        ("/renamed", b"moved\n"),
        ("/victim", b"replacer\n"),
        ("/link-a", b"linked\n"),
        ("/appended", b"one\ntwo\n"),
        ("/after-remount", b"second mount\n"),
        ("/dir/sub/file", b"nested\n"),
        ("/modes", b""),
    ];
    for (path, data) in small {
        compare_contents(image, path, data.len() as u64, |offset| {
            data[offset as usize]
        })?;
    }
    compare_contents(image, "/existing.txt", EXISTING, |offset| {
        if (5000..5100).contains(&offset) {
            b'X'
        } else {
            existing_byte(offset)
        }
    })?;
    compare_contents(image, "/data.bin", 3 << 20, data_byte)?;
    compare_contents(image, "/mapped", 100_000, data_byte)?;
    compare_contents(image, "/sparse", (6 << 20) + 4, |offset| {
        let end = offset.wrapping_sub(5 << 20);
        let tail = offset.wrapping_sub(6 << 20);
        match (end, tail) {
            (0..3, _) => b"end"[end as usize],
            (_, 0..4) => b"tail"[tail as usize],
            _ => 0,
        }
    })?;
    compare_contents(image, "/truncated", 8000, |offset| {
        if offset < 5000 { data_byte(offset) } else { 0 }
    })?;

    // Hard links: one inode, two links.
    let inode_of = |name: &str| {
        root.iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.inode)
    };
    if inode_of("link-a").is_none() || inode_of("link-a") != inode_of("link-b") {
        return Err(String::from("link-a and link-b are not one inode"));
    }
    expect_in(&stat(image, "/link-a")?, "Links: 2", "/link-a")?;
    expect_in(
        &stat(image, "/symlink")?,
        "Fast link dest: \"data.bin\"",
        "/symlink",
    )?;
    let null = stat(image, "/null")?;
    expect_in(&null, "Type: character special", "/null")?;
    expect_in(&null, "Device major/minor number: 01:03", "/null")?;
    expect_mode(&root, "null", 0o020_666, 0, 0)?;

    // chmod, chown and utimensat. 128-byte inodes have no room for nanoseconds.
    expect_mode(&root, "modes", 0o100_600, 1000, 1000)?;
    let modes = stat(image, "/modes")?;
    let (atime, mtime) = if spec.nanoseconds {
        // The extra field holds the nanoseconds shifted left by 2 (the low bits extend
        // the seconds past 2038).
        ("atime: 0x5f5e1000:1d6f3454", "mtime: 0x6553f100:77359400")
    } else {
        ("atime: 0x5f5e1000 --", "mtime: 0x6553f100 --")
    };
    expect_in(&modes, atime, "/modes")?;
    expect_in(&modes, mtime, "/modes")?;

    // The sparse file's holes stayed holes.
    let blocks = stat(image, "/sparse")?
        .split("Blockcount:")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.parse::<u64>().ok())
        .ok_or("no Blockcount for /sparse")?;
    if blocks != spec.sparse_sectors {
        return Err(format!(
            "/sparse uses {blocks} sectors, expected {}",
            spec.sparse_sectors
        ));
    }
    Ok(())
}

/// One line of `debugfs ls -p`: `/inode/mode/uid/gid/name/size/`.
struct Entry {
    inode: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    name: String,
}

/// The entries of the directory `path`, without `.` and `..`, and without the entries of
/// inode 0: a removed name that was first in its block stays there with inode 0 (as Linux
/// leaves it; nothing else may cover the start of a block), and `debugfs ls` shows it.
fn listing(image: &Path, path: &str) -> std::result::Result<Vec<Entry>, String> {
    let output = debugfs_read(image, &format!("ls -p {path}"))?;
    let mut entries = Vec::new();
    for line in output.lines().filter(|line| line.starts_with('/')) {
        let fields: Vec<&str> = line.split('/').collect();
        let [_, inode, mode, uid, gid, name, ..] = fields[..] else {
            return Err(format!("ls -p {path}: cannot read {line:?}"));
        };
        let number = |text: &str, radix| {
            u32::from_str_radix(text, radix).map_err(|_| format!("ls -p {path}: {line:?}"))
        };
        let inode = number(inode, 10)?;
        if name == "." || name == ".." || inode == 0 {
            continue;
        }
        entries.push(Entry {
            inode: u64::from(inode),
            mode: number(mode, 8)?,
            uid: number(uid, 10)?,
            gid: number(gid, 10)?,
            name: String::from(name),
        });
    }
    Ok(entries)
}

/// The names in `entries` must be exactly `expected` (in any order).
fn expect_names<S: AsRef<str>>(
    entries: &[Entry],
    expected: &[S],
    path: &str,
) -> std::result::Result<(), String> {
    let mut found: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    let mut wanted: Vec<&str> = expected.iter().map(AsRef::as_ref).collect();
    found.sort_unstable();
    wanted.sort_unstable();
    if found == wanted {
        return Ok(());
    }
    let missing: Vec<&&str> = wanted.iter().filter(|name| !found.contains(name)).collect();
    let extra: Vec<&&str> = found.iter().filter(|name| !wanted.contains(name)).collect();
    Err(format!(
        "{path}: missing {missing:?}, not expected {extra:?}"
    ))
}

/// `name` in `entries` has this mode (type and permissions) and owner.
fn expect_mode(
    entries: &[Entry],
    name: &str,
    mode: u32,
    uid: u32,
    gid: u32,
) -> std::result::Result<(), String> {
    let entry = entries
        .iter()
        .find(|entry| entry.name == name)
        .ok_or(format!("no /{name}"))?;
    if (entry.mode, entry.uid, entry.gid) == (mode, uid, gid) {
        Ok(())
    } else {
        Err(format!(
            "/{name}: mode {:o}, owner {}:{}, expected {mode:o}, {uid}:{gid}",
            entry.mode, entry.uid, entry.gid
        ))
    }
}

fn expect_in(text: &str, wanted: &str, path: &str) -> std::result::Result<(), String> {
    if text.contains(wanted) {
        Ok(())
    } else {
        Err(format!("{path}: debugfs stat does not show {wanted:?}"))
    }
}

fn stat(image: &Path, path: &str) -> std::result::Result<String, String> {
    debugfs_read(image, &format!("stat {path}"))
}

/// The file `path` holds `size` bytes, byte `n` being `expected(n)`: read with `debugfs
/// cat` and compared as it comes.
fn compare_contents(
    image: &Path,
    path: &str,
    size: u64,
    expected: impl Fn(u64) -> u8,
) -> std::result::Result<(), String> {
    let mut child = e2fsprogs("debugfs")
        .args(["-R", &format!("cat {path}")])
        .arg(image)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("debugfs: {error}"))?;
    let stdout = child.stdout.take().ok_or("debugfs has no output")?;
    let mut reader = BufReader::new(stdout);
    let mut buffer = vec![0; 1 << 16];
    let mut offset = 0u64;
    let mut problem = None;
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|error| format!("debugfs cat {path}: {error}"))?;
        if count == 0 {
            break;
        }
        if problem.is_none()
            && let Some(at) = (0..count).find(|&at| buffer[at] != expected(offset + at as u64))
        {
            problem = Some(format!("{path}: byte {} differs", offset + at as u64));
        }
        offset += count as u64;
    }
    child.wait().map_err(|error| error.to_string())?;
    if let Some(problem) = problem {
        return Err(problem);
    }
    if offset != size {
        return Err(format!("{path}: {offset} bytes, expected {size}"));
    }
    Ok(())
}

/// Runs one read-only `debugfs` request; its error output must be empty but for the
/// version line.
pub fn debugfs_read(image: &Path, request: &str) -> std::result::Result<String, String> {
    tool(e2fsprogs("debugfs").args(["-R", request]).arg(image)).and_then(|output| {
        if output.is_empty() {
            Err(format!("debugfs {request}: no output"))
        } else {
            Ok(output)
        }
    })
}

/// Runs an e2fsprogs tool; returns its output. It must succeed, and say nothing on its
/// error output but its version line (`debugfs 1.47.0 (…)`, `dumpe2fs 1.47.0 (…)`).
fn tool(command: &mut Command) -> std::result::Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("{command:?}: {error}"))?;
    let errors: Vec<&str> = std::str::from_utf8(&output.stderr)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.starts_with("debugfs ") && !line.starts_with("dumpe2fs "))
        .collect();
    if !output.status.success() || !errors.is_empty() {
        return Err(format!(
            "{command:?}: {} {}",
            output.status,
            errors.join("; ")
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The files `a` and `b` are the same, compared a megabyte at a time.
pub fn same_bytes(a: &Path, b: &Path) -> std::result::Result<(), String> {
    let open = |path: &Path| {
        File::open(path)
            .map(BufReader::new)
            .map_err(|error| format!("{}: {error}", path.display()))
    };
    let (mut a_file, mut b_file) = (open(a)?, open(b)?);
    let mut a_buffer = vec![0; 1 << 20];
    let mut b_buffer = vec![0; 1 << 20];
    let mut offset = 0u64;
    loop {
        let a_count = read_full(&mut a_file, &mut a_buffer)?;
        let b_count = read_full(&mut b_file, &mut b_buffer)?;
        if let Some(at) = (0..a_count.min(b_count)).find(|&at| a_buffer[at] != b_buffer[at]) {
            return Err(format!("byte {} changed", offset + at as u64));
        }
        if a_count != b_count {
            return Err(String::from("the size changed"));
        }
        if a_count == 0 {
            return Ok(());
        }
        offset += a_count as u64;
    }
}

/// Fills `buffer` as far as the file goes; returns how much.
fn read_full(file: &mut impl Read, buffer: &mut [u8]) -> std::result::Result<usize, String> {
    let mut done = 0;
    while done < buffer.len() {
        match file.read(&mut buffer[done..]) {
            Ok(0) => break,
            Ok(count) => done += count,
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `write.c` computes the same bytes; spot values keep the two from drifting apart.
    #[test]
    fn data_bytes() {
        assert_eq!(data_byte(0), 0);
        assert_eq!(data_byte(1), 131);
        assert_eq!(data_byte(2), 6);
        assert_eq!(data_byte(8192), 1);
        assert_eq!(existing_byte(27), b'b');
    }
}
