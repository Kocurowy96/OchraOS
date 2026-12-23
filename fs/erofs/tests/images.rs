// SPDX-License-Identifier: GPL-2.0-only

//! Reads images that `mkfs.erofs` made and compares them with the files they were made
//! from, so an independent implementation checks ours (`docs/erofs.md`).
//!
//! Each variant covers part of the format: compact and extended inodes, the last block
//! behind the inode or not, files in chunks with both kinds of entries and with holes,
//! blocks of 512 bytes to 4 KiB, no checksum, LZ4 with both kinds of indexes and data of one
//! block to 1 MiB. An image from a tar archive adds what only
//! root could create on the host: device nodes and large owners.
//!
//! The tests need `mkfs.erofs` and `fsck.erofs` (erofs-utils 1.7 or later) and `setfattr`
//! on the `PATH`: a missing tool fails them, they are never skipped.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod walk;

use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use ochra_erofs::{Device, Error, FileType, Filesystem, Inode};

/// An image read in place from its file.
struct Image {
    file: File,
    size: u64,
}

impl Image {
    fn open(path: &Path) -> Self {
        let file = File::open(path).unwrap();
        let size = file.metadata().unwrap().len();
        Self { file, size }
    }
}

impl Device for Image {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.file
            .read_exact_at(buffer, offset)
            .map_err(|_| Error::Io)
    }
}

/// The time of the images whose files share one (2025-12-01 00:00:00 UTC).
const TIME: i64 = 1_764_547_200;
const TIME_OPTION: &str = "-T1764547200";
const UUID: &str = "4f434852-4100-4000-8000-0000000000ef";

/// Which times of the files the image keeps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Times {
    /// [`TIME`] for every file.
    One,
    /// Whole seconds at least: `mkfs.erofs` drops the nanoseconds of a file it gives a
    /// compact inode (`dump.erofs` shows the same).
    Seconds,
    /// Extended inodes keep them all.
    Exact,
}

/// One image to build and check.
struct Variant {
    name: &'static str,
    block_size: u64,
    options: &'static [&'static str],
    times: Times,
    /// Files in `many/`.
    many: usize,
}

impl Variant {
    fn is_compressed(&self) -> bool {
        self.options.iter().any(|option| option.starts_with("-z"))
    }
}

#[test]
fn as_mkfs_makes_it() {
    check_variant(&Variant {
        name: "default",
        block_size: 4096,
        options: &[],
        times: Times::Seconds,
        many: 5000,
    });
}

#[test]
fn compact_inodes() {
    check_variant(&Variant {
        name: "compact",
        block_size: 4096,
        options: &["-T1764547200", "-Eforce-inode-compact"],
        times: Times::One,
        many: 300,
    });
}

#[test]
fn extended_inodes_without_inline_data() {
    check_variant(&Variant {
        name: "extended",
        block_size: 4096,
        options: &["-Eforce-inode-extended,noinline_data"],
        times: Times::Exact,
        many: 300,
    });
}

#[test]
fn chunks_with_block_numbers() {
    check_variant(&Variant {
        name: "chunks",
        block_size: 4096,
        options: &["--chunksize=4096", "-Eforce-inode-blockmap"],
        times: Times::Seconds,
        many: 300,
    });
}

#[test]
fn large_chunks_with_indexes() {
    check_variant(&Variant {
        name: "chunk-indexes",
        block_size: 4096,
        options: &["--chunksize=65536", "-Eforce-chunk-indexes"],
        times: Times::Seconds,
        many: 300,
    });
}

#[test]
fn blocks_of_512_bytes() {
    check_variant(&Variant {
        name: "512",
        block_size: 512,
        options: &[],
        times: Times::Seconds,
        many: 2000,
    });
}

#[test]
fn blocks_of_1_kib_in_chunks() {
    check_variant(&Variant {
        name: "1k",
        block_size: 1024,
        options: &["--chunksize=2048"],
        times: Times::Seconds,
        many: 1000,
    });
}

#[test]
fn without_a_checksum() {
    check_variant(&Variant {
        name: "no-checksum",
        block_size: 2048,
        options: &["-Enosbcrc"],
        times: Times::Seconds,
        many: 300,
    });
}

#[test]
fn lz4_in_single_blocks() {
    check_variant(&Variant {
        name: "lz4",
        block_size: 4096,
        options: &["-zlz4"],
        times: Times::Seconds,
        many: 300,
    });
}

/// As the boot test's image (`xtask/src/erofs.rs`).
#[test]
fn lz4_in_64_kib() {
    check_variant(&Variant {
        name: "lz4-64k",
        block_size: 4096,
        options: &["-zlz4hc,12", "-C65536"],
        times: Times::Seconds,
        many: 300,
    });
}

/// The most compressed data an extent may have.
#[test]
fn lz4_in_1_mib() {
    check_variant(&Variant {
        name: "lz4-1m",
        block_size: 4096,
        options: &["-zlz4hc", "-C1048576", "-Eforce-inode-extended"],
        times: Times::Exact,
        many: 300,
    });
}

/// `legacy-compress` asks for the full index. In 1.7 it also means LZ4 data as it was before
/// Linux 5.4, with the zeros behind it; later versions no longer write that.
#[test]
fn lz4_with_a_full_index() {
    check_variant(&Variant {
        name: "lz4-full",
        block_size: 4096,
        options: &["-zlz4", "-Elegacy-compress"],
        times: Times::Seconds,
        many: 300,
    });
}

#[test]
fn lz4_with_a_full_index_and_blocks_of_512_bytes() {
    check_variant(&Variant {
        name: "lz4-full-512",
        block_size: 512,
        options: &["-zlz4hc", "-C4096", "-Elegacy-compress"],
        times: Times::Seconds,
        many: 300,
    });
}

#[test]
fn lz4_with_blocks_of_1_kib() {
    if mkfs_is_1_7() {
        // It gives up on a compact index with blocks under 4 KiB, but ignores its own error
        // and writes the image (`z_erofs_convert_to_compacted_format`).
        eprintln!("not checked: mkfs.erofs 1.7 makes broken images of this kind");
        return;
    }
    check_variant(&Variant {
        name: "lz4-1k",
        block_size: 1024,
        options: &["-zlz4hc", "-C8192"],
        times: Times::Seconds,
        many: 300,
    });
}

fn mkfs_is_1_7() -> bool {
    let output = Command::new("mkfs.erofs").arg("-V").output().unwrap();
    String::from_utf8_lossy(&output.stdout).contains(" 1.7")
}

/// Test files go under `build/`, never `/tmp`, which is memory (CLAUDE.md).
fn work(name: &str) -> PathBuf {
    let work = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/erofs-tests")
        .join(name);
    if work.exists() {
        fs::remove_dir_all(&work).unwrap();
    }
    fs::create_dir_all(&work).unwrap();
    work
}

fn run(command: &mut Command) {
    let output = command
        .env("LC_ALL", "C")
        .output()
        .unwrap_or_else(|error| panic!("{command:?}: {error}"));
    assert!(
        output.status.success(),
        "{command:?}: {}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Makes an image from `source` (a directory, or a tar archive with `--tar=f`) and lets
/// `fsck.erofs` read all of it.
fn make(image: &Path, source: &Path, block_size: u64, options: &[&str]) {
    run(Command::new("mkfs.erofs")
        .args(["--quiet", "-U", UUID, "-L", "ochra-test"])
        .arg(format!("-b{block_size}"))
        .args(options)
        .arg(image)
        .arg(source));
    run(Command::new("fsck.erofs").arg("--extract").arg(image));
}

fn check_variant(variant: &Variant) {
    let work = work(variant.name);
    let source = work.join("files");
    populate(&source, variant);
    let path = work.join("image");
    make(&path, &source, variant.block_size, variant.options);

    let image = Image::open(&path);
    let filesystem = Filesystem::open(&image).unwrap();
    let superblock = filesystem.superblock();
    assert_eq!(superblock.block_size.get(), variant.block_size);
    assert_eq!(
        u64::from(superblock.blocks) * variant.block_size,
        image.size,
        "the size in the superblock"
    );
    assert_eq!(&superblock.uuid[14..], [0, 0xef]);
    assert_eq!(&superblock.label, b"ochra-test\0\0\0\0\0\0");
    let root = filesystem.root().unwrap();
    let mut checked = 0;
    check_directory(&filesystem, &root, &root, &source, variant, &mut checked);
    assert!(checked > variant.many, "only {checked} files checked");

    // The files that LZ4 makes smaller, and no others.
    for (name, compressed) in [
        ("text-2000000", true),
        ("mixed", true),
        ("same", true),
        ("size-300000", false),
    ] {
        let nid = filesystem.lookup(&root, name.as_bytes()).unwrap().unwrap();
        let inode = filesystem.read_inode(nid).unwrap();
        let compressed = compressed && variant.is_compressed();
        assert_eq!(inode.is_compressed(), compressed, "{name}");
        if compressed {
            check_extents(&filesystem, &inode, &path, name);
        }
    }
}

/// Compares the extents of the file `name` with those `dump.erofs` finds.
fn check_extents(filesystem: &Filesystem<&Image>, inode: &Inode, image: &Path, name: &str) {
    let cache = walk::Extents::new(0);
    let mut buffer = vec![0; 65536];
    let mut offset = 0;
    while offset < inode.size {
        let count = filesystem.read_cached(inode, offset, &mut buffer, &cache);
        offset += count.unwrap() as u64;
    }
    let output = Command::new("dump.erofs")
        .args([&format!("--path=/{name}"), "-e"])
        .arg(image)
        .output()
        .unwrap();
    // A line for each: `number: start.. end | length : start.. end | length`.
    let text = String::from_utf8(output.stdout).unwrap();
    let expected: Vec<usize> = text
        .lines()
        .filter(|line| line.contains(".."))
        .map(|line| {
            let length = line.split('|').nth(1).unwrap().split(':').next().unwrap();
            length.trim().parse().unwrap()
        })
        .collect();
    assert!(!expected.is_empty(), "{name}: {text}");
    assert_eq!(*cache.sizes.borrow(), expected, "{name}");
}

/// The files the image is made from.
fn populate(source: &Path, variant: &Variant) {
    let block = variant.block_size as usize;
    fs::create_dir_all(source.join("dir/nested")).unwrap();
    fs::create_dir(source.join("empty-dir")).unwrap();
    fs::write(source.join("hello.txt"), "Hello, EROFS!\n").unwrap();
    fs::write(source.join("empty"), "").unwrap();
    // Around the ends of blocks and chunks: where the last bytes go depends on them.
    for size in [
        1,
        block - 64,
        block - 1,
        block,
        block + 1,
        2 * block,
        3 * block + 100,
        65536,
        65537,
        300_000,
    ] {
        fs::write(
            source.join(format!("size-{size}")),
            pattern(size as u64, size),
        )
        .unwrap();
    }
    // What LZ4 makes smaller, around the ends of blocks; a mix with what it does not, so
    // extents of all lengths and uncompressed ones; and what it makes extents of megabytes of.
    for size in [
        block + 1,
        2 * block,
        5 * block - 1,
        65536,
        65537,
        300_000,
        2_000_000,
    ] {
        let words = text(size as u64, size);
        fs::write(source.join(format!("text-{size}")), words).unwrap();
    }
    fs::write(source.join("mixed"), mixed(3_000_000)).unwrap();
    fs::write(source.join("same"), vec![b'='; 9_000_000]).unwrap();
    fs::write(source.join("dir/nested/deep.txt"), "deep\n").unwrap();
    fs::hard_link(source.join("hello.txt"), source.join("dir/hard-link")).unwrap();
    symlink("hello.txt", source.join("link-short")).unwrap();
    // Longer than the smallest block, so not behind the inode there.
    let target = format!("dir/{}/nested/deep.txt", "x".repeat(200)).repeat(4);
    symlink(target, source.join("link-long")).unwrap();
    run(Command::new("mkfifo").arg(source.join("fifo")));
    // On both sides of `.` and `..` in the sorted order.
    for name in ["!bang", "-dash", "..x", ".hidden", "zażółć", "~tilde"] {
        fs::write(source.join(name), name).unwrap();
    }
    // One byte short of the longest: `mkfs.erofs` 1.7 cuts names of 255 bytes off and then
    // does not find the file. `the_longest_name` has one of 255.
    fs::write(source.join("n".repeat(254)), "a long name").unwrap();

    // Mostly a hole, which chunks leave out. It starts with equal chunks, stored once: they
    // keep `mkfs.erofs` 1.7 from joining chunks into larger ones, which loses the holes
    // between them (the file in the image is then wrong, as its own `fsck.erofs` shows).
    let sparse = File::create(source.join("sparse.bin")).unwrap();
    sparse.write_all_at(&vec![b's'; 128 << 10], 0).unwrap();
    for offset in [1 << 20, (3 << 20) + 5000] {
        sparse.write_all_at(&pattern(offset, 5000), offset).unwrap();
    }

    // Extended attributes stand between the inode and what follows it.
    for (file, value) in [("hello.txt", "red"), ("size-1", "x"), ("sparse.bin", "yz")] {
        run(Command::new("setfattr")
            .args(["-n", "user.color", "-v", value])
            .arg(source.join(file)));
    }
    for (file, mode) in [("size-1", 0o4755), ("empty", 0o600), ("empty-dir", 0o1777)] {
        fs::set_permissions(source.join(file), fs::Permissions::from_mode(mode)).unwrap();
    }

    let many = source.join("many");
    fs::create_dir(&many).unwrap();
    for index in 0..variant.many {
        fs::write(many.join(many_name(index)), index.to_string()).unwrap();
    }
}

fn many_name(index: usize) -> String {
    if index.is_multiple_of(3) {
        format!("zażółć-{index:05}")
    } else {
        format!("file-{index:05}{}", "-long".repeat(index % 7))
    }
}

/// Deterministic bytes, never a zero (so a block of them is never taken for a hole).
fn pattern(seed: u64, length: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..length)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u8 | 1
        })
        .collect()
}

/// Deterministic words, which LZ4 makes about half as long.
fn text(seed: u64, length: usize) -> Vec<u8> {
    let mut words = Vec::with_capacity(length + 16);
    for number in pattern(seed, length / 2 + 1) {
        // Two of the letters are random, so words repeat, but not too often.
        words.extend_from_slice(&[b'a' + number % 26, b'e', b'r', b'o', b'f', b's', b' ']);
        if number % 32 < 8 {
            words.extend_from_slice(&[b'0' + number / 32, b'\n']);
        }
        if words.len() >= length {
            break;
        }
    }
    words.truncate(length);
    words
}

/// Pieces of text, of random bytes and of one repeated byte, 100 bytes to 60 KB each.
fn mixed(length: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(length + 65536);
    for (index, size) in pattern(5, length).chunks(2).enumerate() {
        let size = 100 + usize::from(size[0]) * usize::from(size[1]);
        match index % 3 {
            0 => bytes.extend(text(index as u64, size)),
            1 => bytes.extend(pattern(index as u64, size)),
            _ => bytes.resize(bytes.len() + size, index as u8),
        }
        if bytes.len() >= length {
            break;
        }
    }
    bytes.truncate(length);
    bytes
}

/// An entry, owned: its name, nid, type and `next`.
type Entry = (Vec<u8>, u64, Option<FileType>, u64);

fn list(filesystem: &Filesystem<&Image>, directory: &Inode, from: u64) -> Vec<Entry> {
    let mut entries = Vec::new();
    filesystem
        .read_dir(directory, from, |entry| {
            entries.push((entry.name.to_vec(), entry.nid, entry.file_type, entry.next));
            true
        })
        .unwrap();
    entries
}

/// Compares `directory` with `source`, and everything under it.
fn check_directory(
    filesystem: &Filesystem<&Image>,
    directory: &Inode,
    parent: &Inode,
    source: &Path,
    variant: &Variant,
    checked: &mut usize,
) {
    let entries = list(filesystem, directory, 0);
    let mut names: Vec<Vec<u8>> = fs::read_dir(source)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().as_bytes().to_vec())
        .collect();
    names.extend([b".".to_vec(), b"..".to_vec()]);
    names.sort();
    let found: Vec<Vec<u8>> = entries.iter().map(|entry| entry.0.clone()).collect();
    assert_eq!(found, names, "{}", source.display());
    assert!(entries.is_sorted_by(|a, b| a.3 < b.3));

    // Going on after any entry gives the rest.
    for index in [0, entries.len() / 2, entries.len() - 1] {
        let rest = list(filesystem, directory, entries[index].3);
        assert_eq!(rest, entries[index + 1..], "{}", source.display());
    }

    let mut subdirectories = 0;
    for (name, nid, kind, _) in &entries {
        assert_eq!(filesystem.lookup(directory, name), Ok(Some(*nid)));
        match name.as_slice() {
            b"." => assert_eq!(*nid, directory.nid),
            b".." => assert_eq!(*nid, parent.nid),
            name => {
                let path = source.join(std::ffi::OsStr::from_bytes(name));
                let inode = filesystem.read_inode(*nid).unwrap();
                assert_eq!(*kind, Some(inode.file_type), "{}", path.display());
                check_metadata(&inode, &path, variant);
                match inode.file_type {
                    FileType::Directory => {
                        subdirectories += 1;
                        check_directory(filesystem, &inode, directory, &path, variant, checked);
                    }
                    FileType::Regular => check_contents(filesystem, &inode, &path),
                    FileType::Symlink => assert_eq!(
                        filesystem.read_link(&inode).unwrap(),
                        fs::read_link(&path).unwrap().as_os_str().as_bytes()
                    ),
                    _ => {}
                }
                *checked += 1;
            }
        }
    }
    assert_eq!(directory.links, 2 + subdirectories, "{}", source.display());

    // Names that are not there: before the first, after the last, and beside each.
    for name in [
        &b"\x01"[..],
        b"\xff",
        b"file-00001x",
        b"file-0000",
        b"many\0",
        b"",
    ] {
        assert_eq!(filesystem.lookup(directory, name), Ok(None), "{name:?}");
    }
}

fn check_metadata(inode: &Inode, path: &Path, variant: &Variant) {
    let metadata = fs::symlink_metadata(path).unwrap();
    assert_eq!(inode.mode(), metadata.mode(), "{}", path.display());
    assert_eq!((inode.uid, inode.gid), (metadata.uid(), metadata.gid()));
    if !metadata.is_dir() {
        assert_eq!(inode.size, metadata.size(), "{}", path.display());
        assert_eq!(u64::from(inode.links), metadata.nlink());
    }
    let (seconds, nanoseconds) = match variant.times {
        Times::One => (TIME, 0),
        _ => (metadata.mtime(), metadata.mtime_nsec()),
    };
    assert_eq!(inode.modified.seconds, seconds, "{}", path.display());
    let found = i64::from(inode.modified.nanoseconds);
    assert!(
        found == nanoseconds || (found == 0 && variant.times == Times::Seconds),
        "{}: {found} ns instead of {nanoseconds}",
        path.display()
    );
}

/// Reads the file in pieces of several sizes and compares each with the source, never the
/// whole file at once.
fn check_contents(filesystem: &Filesystem<&Image>, inode: &Inode, path: &Path) {
    let source = File::open(path).unwrap();
    let cache = walk::Extents::new(0);
    for piece in [1000, 4096, 100_000] {
        let mut buffer = vec![0xaa; piece];
        let mut expected = vec![0; piece];
        let mut offset = 0;
        loop {
            // Both ways to read, but small pieces only with a cache: without one, each piece
            // decompresses the whole extent again.
            let count = if piece == 100_000 {
                filesystem.read(inode, offset, &mut buffer)
            } else {
                filesystem.read_cached(inode, offset, &mut buffer, &cache)
            }
            .unwrap_or_else(|error| panic!("{} at {offset}: {error}", path.display()));
            if count == 0 {
                break;
            }
            source
                .read_exact_at(&mut expected[..count], offset)
                .unwrap();
            assert!(
                buffer[..count] == expected[..count],
                "{} differs at {offset}",
                path.display()
            );
            offset += count as u64;
        }
        assert_eq!(offset, inode.size, "{} ends early", path.display());
    }
}

/// One member of a tar archive (the `ustar` format): a header block, then the data.
fn tar_member(
    name: &str,
    kind: u8,
    mode: u32,
    owner: u32,
    device: (u32, u32),
    data: &[u8],
) -> Vec<u8> {
    let mut header = [0u8; 512];
    let mut put = |offset: usize, text: &str| {
        header[offset..offset + text.len()].copy_from_slice(text.as_bytes());
    };
    put(0, name);
    put(100, &format!("{mode:07o}"));
    put(108, &format!("{owner:07o}"));
    put(116, &format!("{:07o}", owner + 1));
    put(124, &format!("{:011o}", data.len()));
    put(136, &format!("{:011o}", TIME + 7));
    put(148, "        ");
    put(257, "ustar\x0000");
    put(329, &format!("{:07o}", device.0));
    put(337, &format!("{:07o}", device.1));
    header[156] = kind;
    let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let mut member = header.to_vec();
    member.extend_from_slice(data);
    member.resize(member.len().next_multiple_of(512), 0);
    member
}

/// Device nodes and owners above 65535, which make an inode extended.
#[test]
fn device_nodes_and_large_owners() {
    let work = work("tar");
    let archive = work.join("files.tar");
    let mut bytes = Vec::new();
    bytes.extend(tar_member("null", b'3', 0o666, 0, (1, 3), b""));
    // A minor number above 255 goes into the upper bits.
    bytes.extend(tar_member("disk", b'4', 0o660, 0, (259, 300), b""));
    bytes.extend(tar_member("pipe", b'6', 0o600, 0, (0, 0), b""));
    bytes.extend(tar_member("large", b'0', 0o640, 70_000, (0, 0), b"owned\n"));
    bytes.extend([0; 1024]);
    fs::write(&archive, bytes).unwrap();
    let path = work.join("image");
    make(&path, &archive, 4096, &["--tar=f"]);

    let image = Image::open(&path);
    let filesystem = Filesystem::open(&image).unwrap();
    let root = filesystem.root().unwrap();
    let get = |name: &[u8]| {
        let nid = filesystem.lookup(&root, name).unwrap().unwrap();
        filesystem.read_inode(nid).unwrap()
    };
    let null = get(b"null");
    assert_eq!((null.mode(), null.device), (0o020_666, (1 << 8) | 3));
    let disk = get(b"disk");
    assert_eq!(disk.mode(), 0o060_660);
    assert_eq!(
        disk.device,
        (300 & 0xff) | (259 << 8) | ((300 & !0xff) << 12)
    );
    let pipe = get(b"pipe");
    assert_eq!((pipe.mode(), pipe.device, pipe.size), (0o010_600, 0, 0));
    let large = get(b"large");
    assert_eq!((large.uid, large.gid), (70_000, 70_001));
    assert_eq!(large.modified.seconds, TIME + 7);
    let mut data = [0; 16];
    assert_eq!(filesystem.read(&large, 0, &mut data), Ok(6));
    assert_eq!(&data[..6], b"owned\n");
    assert_eq!(filesystem.read_link(&large), Err(Error::NotSymlink));
    assert_eq!(filesystem.lookup(&large, b"x"), Err(Error::NotDirectory));
}

/// A small image in memory, to damage, with blocks of 1 KiB.
fn small(name: &str, options: &[&str]) -> Vec<u8> {
    small_with_blocks(name, 1024, options)
}

fn small_with_blocks(name: &str, block_size: u64, options: &[&str]) -> Vec<u8> {
    let work = work(name);
    let source = work.join("files");
    fs::create_dir_all(source.join("dir")).unwrap();
    fs::write(source.join("hello.txt"), "Hello, EROFS!\n").unwrap();
    fs::write(source.join("two-blocks"), pattern(1, 1500)).unwrap();
    fs::write(source.join("dir/file"), "x").unwrap();
    symlink("hello.txt", source.join("link")).unwrap();
    let path = work.join("image");
    make(&path, &source, block_size, options);
    fs::read(path).unwrap()
}

/// The error of opening `image` with `bytes` at `offset`.
fn open_changed(image: &[u8], offset: usize, bytes: &[u8]) -> Option<Error> {
    let mut image = image.to_vec();
    image[offset..offset + bytes.len()].copy_from_slice(bytes);
    Filesystem::open(image.as_slice()).err()
}

const SUPERBLOCK: usize = 1024;
/// Where the incompatible features are.
const FEATURES: usize = SUPERBLOCK + 80;

#[test]
fn bad_superblocks_are_refused_as_linux_refuses_them() {
    let image = small("bad-superblock", &["-Enosbcrc"]);
    assert_eq!(open_changed(&image, 0, &[]), None);
    let invalid = |error| matches!(error, Some(Error::Invalid(_)));
    assert_eq!(
        open_changed(&image, SUPERBLOCK, &[0]),
        Some(Error::NotErofs)
    );
    for bits in [8, 13, 16, 255] {
        assert!(invalid(open_changed(&image, SUPERBLOCK + 12, &[bits])));
    }
    assert!(invalid(open_changed(&image, SUPERBLOCK + 90, &[1])));
    assert!(invalid(open_changed(&image, SUPERBLOCK + 13, &[255])));
    // Every feature: read, refused, or unknown to Linux too.
    for bit in 0..32 {
        let features = 1u32 << bit;
        let error = open_changed(&image, FEATURES, &features.to_le_bytes());
        match bit {
            0..=2 | 6 => assert_eq!(error, None, "feature {bit}"),
            3..=8 => assert!(
                matches!(error, Some(Error::Unsupported(_))),
                "feature {bit}: {error:?}"
            ),
            _ => assert_eq!(error, Some(Error::UnknownFeatures(features))),
        }
    }
    // A root that is a file: the nid of `hello.txt`.
    let filesystem = Filesystem::open(image.as_slice()).unwrap();
    let root = filesystem.root().unwrap();
    let file = filesystem.lookup(&root, b"hello.txt").unwrap().unwrap();
    let nid = (file as u16).to_le_bytes();
    assert!(invalid(open_changed(&image, SUPERBLOCK + 14, &nid)));
    // Too short for a superblock, and cut off behind it.
    for size in [0, 1024, 1024 + 127] {
        assert_eq!(
            Filesystem::open(&image[..size]).err(),
            Some(Error::NotErofs)
        );
    }
    assert!(matches!(
        Filesystem::open(&image[..1024 + 128]).err(),
        Some(Error::PastTheEnd(_))
    ));
}

/// `mkfs.erofs` 1.7 sets the LZ4 padding feature on every image; one without compressed
/// files is read all the same.
#[test]
fn the_lz4_feature_alone_changes_nothing() {
    let mut image = small("lz4-feature", &["-Enosbcrc"]);
    image[FEATURES] |= 1;
    assert_eq!(walk::exercise(&image), 6);
    let filesystem = Filesystem::open(image.as_slice()).unwrap();
    let root = filesystem.root().unwrap();
    let nid = filesystem.lookup(&root, b"hello.txt").unwrap().unwrap();
    let file = filesystem.read_inode(nid).unwrap();
    let mut data = [0; 20];
    assert_eq!(filesystem.read(&file, 0, &mut data), Ok(14));
    assert_eq!(&data[..14], b"Hello, EROFS!\n");
}

/// An image with one compressed file (`text`, of `length` bytes), and where the header of its
/// index is.
fn small_compressed(name: &str, options: &[&str], length: usize) -> (Vec<u8>, usize) {
    let work = work(name);
    let source = work.join("files");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("text"), text(1, length)).unwrap();
    fs::write(source.join("small"), "small").unwrap();
    let path = work.join("image");
    let mut all = vec!["-Enosbcrc,force-inode-compact", TIME_OPTION];
    all.extend(options);
    make(&path, &source, 4096, &all);
    let image = fs::read(path).unwrap();
    let filesystem = Filesystem::open(image.as_slice()).unwrap();
    let nid = filesystem.lookup(&filesystem.root().unwrap(), b"text");
    let metadata = u32::from_le_bytes(image[SUPERBLOCK + 40..][..4].try_into().unwrap());
    let inode = metadata as usize * 4096 + nid.unwrap().unwrap() as usize * 32;
    // Behind a compact inode without extended attributes.
    (image, inode + 32)
}

/// Enough clusters for a pack of 16 entries in a compact index.
const MANY_CLUSTERS: usize = 100_000;

/// The error of reading `text` in `image` with `bytes` at `offset`. The other file must not
/// notice.
fn read_changed(image: &[u8], offset: usize, bytes: &[u8]) -> Option<Error> {
    let mut image = image.to_vec();
    image[offset..offset + bytes.len()].copy_from_slice(bytes);
    let filesystem = Filesystem::open(image.as_slice()).unwrap();
    let root = filesystem.root().unwrap();
    let read = |name: &[u8]| {
        let nid = filesystem.lookup(&root, name).unwrap().unwrap();
        let mut buffer = vec![0; MANY_CLUSTERS];
        let inode = filesystem.read_inode(nid)?;
        let count = filesystem.read(&inode, 0, &mut buffer)?;
        buffer.truncate(count);
        Ok(buffer)
    };
    assert_eq!(read(b"small").unwrap(), b"small");
    let result = read(b"text");
    if let Ok(found) = &result {
        assert!(*found == text(1, MANY_CLUSTERS), "wrong bytes, no error");
    }
    result.err()
}

/// What this crate does not read of the compressed layouts is an error for that file.
#[test]
fn other_ways_to_compress_are_refused() {
    for (name, options, compact) in [
        ("options-small", &["-zlz4"][..], true),
        ("options-large", &["-zlz4hc", "-C16384"], true),
        ("options-full", &["-zlz4", "-Elegacy-compress"], false),
    ] {
        let (image, header) = small_compressed(name, options, MANY_CLUSTERS);
        assert_eq!(read_changed(&image, 0, &[]), None);
        let large = image[FEATURES] & 2 != 0;
        let unsupported = |error| matches!(error, Some(Error::Unsupported(_)));
        let corrupted = |error| matches!(error, Some(Error::Corrupted(_)));

        let options = u16::from_le_bytes([image[header + 4], image[header + 5]]);
        for bit in 0..16 {
            let changed = options ^ (1 << bit);
            let error = read_changed(&image, header + 4, &changed.to_le_bytes());
            match bit {
                // The two sizes of entries, taken for each other: wrong, never unnoticed.
                0 if compact => assert!(error.is_some(), "{name}"),
                // Large data for the first algorithm and the second: only both, in a compact
                // index, and only if the superblock says so.
                1 | 2 if compact || !large => assert!(corrupted(error), "{name}: {bit}"),
                _ => assert!(unsupported(error), "{name}: option {bit}: {error:?}"),
            }
        }
        for algorithm in 1..16 {
            let error = read_changed(&image, header + 6, &[algorithm]);
            assert!(if algorithm < 4 {
                corrupted(error)
            } else {
                unsupported(error)
            });
        }
        for bits in [1, 2, 7, 8, 0x80] {
            assert!(unsupported(read_changed(&image, header + 7, &[bits])));
        }
    }
}

/// Extents are decompressed once while they are kept, and the ones used last are kept, up to
/// the limit.
#[test]
fn the_cache_keeps_what_was_used_last() {
    let (image, _) = small_compressed("cache", &["-zlz4"], MANY_CLUSTERS);
    let filesystem = Filesystem::open(image.as_slice()).unwrap();
    let nid = filesystem.lookup(&filesystem.root().unwrap(), b"text");
    let inode = filesystem.read_inode(nid.unwrap().unwrap()).unwrap();
    let source = text(1, MANY_CLUSTERS);
    let read = |cache: &walk::Extents, offset: usize| {
        let mut byte = [0];
        let count = filesystem.read_cached(&inode, offset as u64, &mut byte, cache);
        assert_eq!((count, byte[0]), (Ok(1), source[offset]), "{offset}");
        cache.sizes.borrow().len()
    };

    // Everything fits: each extent once, however often it is read.
    let all = walk::Extents::new(usize::MAX);
    for _ in 0..2 {
        for offset in (0..MANY_CLUSTERS).step_by(100) {
            read(&all, offset);
        }
    }
    let sizes = all.sizes.borrow().clone();
    assert_eq!(sizes.iter().sum::<usize>(), MANY_CLUSTERS);
    assert_eq!(all.kept(), MANY_CLUSTERS);
    assert!(sizes.len() >= 4, "{sizes:?}");
    let starts: Vec<usize> = (0..4).map(|index| sizes[..index].iter().sum()).collect();

    // Room for the first three. The first is used again, so the second makes room for the
    // fourth.
    let three = walk::Extents::new(
        sizes[..3]
            .iter()
            .sum::<usize>()
            .max(sizes[0] + sizes[2] + sizes[3]),
    );
    for (offset, decompressed) in [
        (starts[0], 1),
        (starts[1], 2),
        (starts[2], 3),
        (starts[0], 3),
        (starts[3], 4),
        (starts[0], 4),
        (starts[2], 4),
        (starts[1] - 1, 4),
        (starts[1], 5),
    ] {
        assert_eq!(read(&three, offset), decompressed, "{offset}");
    }

    // No room at all: still the last one.
    let one = walk::Extents::new(0);
    for (offset, decompressed) in [(starts[0], 1), (starts[1] - 1, 1), (starts[1], 2), (0, 3)] {
        assert_eq!(read(&one, offset), decompressed, "{offset}");
    }
    assert_eq!(one.kept(), sizes[0]);
}

/// The compression settings behind the superblock.
#[test]
fn compression_settings_are_checked_as_linux_does() {
    let (image, _) = small_compressed("settings", &["-zlz4hc", "-C16384"], 30_000);
    let algorithms = SUPERBLOCK + 84;
    assert_eq!(image[algorithms..][..2], [1, 0]);
    let settings = SUPERBLOCK + 128;
    assert_eq!(image[settings..][..2], [14, 0]);
    for algorithm in 1..16 {
        let error = open_changed(&image, algorithms, &(1u16 << algorithm).to_le_bytes());
        assert!(matches!(error, Some(Error::Unsupported(_))), "{algorithm}");
    }
    assert!(matches!(
        open_changed(&image, settings, &[13]),
        Some(Error::Invalid(_))
    ));
    // 256 blocks of 4 KiB are 1 MiB.
    assert_eq!(open_changed(&image, settings + 4, &[0, 1]), None);
    assert!(matches!(
        open_changed(&image, settings + 4, &[1, 1]),
        Some(Error::Invalid(_))
    ));
}

#[test]
fn every_bit_of_the_superblock_is_covered_by_its_checksum() {
    for block_size in [1024, 4096] {
        let image = small_with_blocks(&format!("checksum-{block_size}"), block_size, &[]);
        assert_eq!(open_changed(&image, 0, &[]), None);
        // `mkfs.erofs` 1.7 writes the checksum into block 0 whatever the block size, so its
        // images with blocks of 1 KiB, whose superblock is in block 1, have none.
        let has_checksum = image[SUPERBLOCK + 8] & 1 != 0;
        if block_size == 1024 && !has_checksum {
            continue;
        }
        assert!(has_checksum);
        for offset in SUPERBLOCK..SUPERBLOCK + 128 {
            for bit in 0..8 {
                let changed = image[offset] ^ (1 << bit);
                let error = open_changed(&image, offset, &[changed]);
                // The bit that says there is a checksum turns the check off: Linux's too.
                if (offset, bit) == (SUPERBLOCK + 8, 0) {
                    assert_eq!(error, None);
                } else {
                    assert!(error.is_some(), "byte {offset}, bit {bit}");
                }
            }
        }
    }
}

/// A name of 255 bytes is read, one of 256 is not. No version of `mkfs.erofs` makes the
/// second, and 1.7 not even the first, so a name of 254 grows here in the image: it is the
/// last thing in its directory, whose size grows with it.
#[test]
fn the_longest_name() {
    let work = work("longest-name");
    let source = work.join("files");
    fs::create_dir_all(source.join("dir")).unwrap();
    fs::write(source.join("dir").join("n".repeat(254)), "found").unwrap();
    let path = work.join("image");
    make(&path, &source, 4096, &["-Enosbcrc"]);
    let mut image = fs::read(path).unwrap();
    let metadata = u32::from_le_bytes(image[SUPERBLOCK + 40..][..4].try_into().unwrap());

    for length in 254..=256 {
        let filesystem = Filesystem::open(image.as_slice()).unwrap();
        let root = filesystem.root().unwrap();
        let nid = filesystem.lookup(&root, b"dir").unwrap().unwrap();
        let directory = filesystem.read_inode(nid).unwrap();
        let name = "n".repeat(length);
        let found = filesystem.lookup(&directory, name.as_bytes());
        let mut listed = Vec::new();
        let result = filesystem.read_dir(&directory, 0, |entry| {
            listed.push(entry.name.to_vec());
            true
        });
        if length == 256 {
            let corrupted = |error| matches!(error, Some(Error::Corrupted(_)));
            assert!(corrupted(result.err()), "{result:?}");
            break;
        }
        assert_eq!(result.map(|_| ()), Ok(()));
        assert_eq!(listed, [&b"."[..], b"..", name.as_bytes()]);
        let file = filesystem.read_inode(found.unwrap().unwrap()).unwrap();
        let mut data = [0; 8];
        assert_eq!(filesystem.read(&file, 0, &mut data), Ok(5));
        assert_eq!(&data[..5], b"found");

        // One more `n` behind the name, and one byte more in the directory's inode.
        let size = u32::try_from(directory.size).unwrap();
        let inode = metadata as usize * 4096 + nid as usize * 32;
        let end = image
            .windows(length)
            .position(|bytes| bytes == name.as_bytes())
            .unwrap()
            + length;
        assert_eq!(image[end], 0, "no room behind the name");
        image[end] = b'n';
        image[inode + 8..][..4].copy_from_slice(&(size + 1).to_le_bytes());
    }
}

/// Every byte of a small image damaged in turn, and the image cut off at every length:
/// errors, never a panic. (The fuzzer goes further; this runs in every `cargo test`.)
#[test]
fn damaged_images_never_panic() {
    for (name, options) in [
        ("damaged", &["-Enosbcrc"][..]),
        ("damaged-chunks", &["-Enosbcrc", "--chunksize=1024"]),
        ("damaged-extended", &["-Enosbcrc,force-inode-extended"]),
    ] {
        damage(name, &small(name, options), 6);
    }
}

#[test]
fn damaged_compressed_images_never_panic() {
    for (name, options) in [
        ("damaged-lz4", &["-zlz4"][..]),
        ("damaged-lz4-large", &["-zlz4hc", "-C16384"]),
        ("damaged-lz4-full", &["-zlz4", "-Elegacy-compress"]),
    ] {
        damage(name, &small_compressed(name, options, 30_000).0, 3);
    }
}

/// `files` is how many inodes the walk reads in the whole image. All cores share the work.
fn damage(name: &str, image: &[u8], files: usize) {
    assert_eq!(walk::exercise(image), files, "{name}");
    let threads = thread::available_parallelism().map_or(1, usize::from);
    let damage_every = |first: usize| {
        let mut damaged = image.to_vec();
        for offset in (first..image.len()).step_by(threads) {
            for value in [0, 0xff, image[offset] ^ 1, image[offset] ^ 0x80] {
                damaged[offset] = value;
                walk::exercise(&damaged);
            }
            damaged[offset] = image[offset];
            walk::exercise(&image[..offset]);
        }
    };
    thread::scope(|scope| {
        for first in 0..threads {
            scope.spawn(move || damage_every(first));
        }
    });
}

/// An error names the inode it is about.
#[test]
fn problems_name_the_inode() {
    let mut image = small("problems", &["-Enosbcrc", "-Enoinline_data"]);
    let filesystem = Filesystem::open(image.as_slice()).unwrap();
    let root = filesystem.root().unwrap();
    let nid = filesystem.lookup(&root, b"two-blocks").unwrap().unwrap();
    let metadata = u32::from_le_bytes(image[SUPERBLOCK + 40..][..4].try_into().unwrap());
    let inode = metadata as usize * 1024 + nid as usize * 32;
    // Data past the end of the device.
    image[inode + 16..][..4].copy_from_slice(&0x7fff_ffffu32.to_le_bytes());
    let filesystem = Filesystem::open(image.as_slice()).unwrap();
    let file = filesystem.read_inode(nid).unwrap();
    assert_eq!(
        filesystem.read(&file, 0, &mut [0; 10]),
        Err(Error::PastTheEnd(0x7fff_ffff * 1024))
    );
    // A mode without a file type.
    image[inode + 4..][..2].copy_from_slice(&0o644u16.to_le_bytes());
    let filesystem = Filesystem::open(image.as_slice()).unwrap();
    let error = filesystem.read_inode(nid).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("corrupted: inode {nid}: file type")
    );
}
