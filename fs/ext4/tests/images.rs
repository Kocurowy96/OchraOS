// SPDX-License-Identifier: GPL-2.0-only

//! Reads filesystems that e2fsprogs made and compares them with the files they were made
//! from, so an independent implementation checks ours (`docs/ext4.md`).
//!
//! Each variant covers part of the format: ext2's block maps up to triple-indirect blocks,
//! extent trees two levels deep, indexed directories with every hash (signed and unsigned)
//! and two levels of index, block sizes from 1 to 64 KiB, both kinds of group descriptor
//! checksum, xattrs in the inode and in a block, fast and slow symlinks, device nodes.
//!
//! The tests need `mke2fs`, `e2fsck`, `debugfs` and `dumpe2fs` on the `PATH`: a missing tool
//! fails them, they are never skipped.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use ochra_ext4::{Device, Error, FileType, Filesystem, Inode};

/// A filesystem image, read in place from its file (some are large and sparse) or from
/// memory (to corrupt it).
struct Image {
    bytes: Storage,
    /// Problems the crate worked around; a good image has none.
    reports: RefCell<Vec<Error>>,
}

enum Storage {
    File(File, u64),
    Memory(Vec<u8>),
}

impl Image {
    fn open(path: &Path) -> Self {
        let file = File::open(path).unwrap();
        let size = file.metadata().unwrap().len();
        Self {
            bytes: Storage::File(file, size),
            reports: RefCell::new(Vec::new()),
        }
    }

    fn in_memory(path: &Path) -> Self {
        Self {
            bytes: Storage::Memory(fs::read(path).unwrap()),
            reports: RefCell::new(Vec::new()),
        }
    }

    fn bytes_mut(&mut self) -> &mut Vec<u8> {
        match &mut self.bytes {
            Storage::Memory(bytes) => bytes,
            Storage::File(..) => panic!("only an image in memory can be changed"),
        }
    }
}

impl Device for Image {
    fn size(&self) -> u64 {
        match &self.bytes {
            Storage::File(_, size) => *size,
            Storage::Memory(bytes) => bytes.len() as u64,
        }
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        match &self.bytes {
            Storage::File(file, _) => file.read_exact_at(buffer, offset).map_err(|_| Error::Io),
            Storage::Memory(bytes) => bytes.as_slice().read(offset, buffer),
        }
    }

    fn report(&self, problem: &Error) {
        self.reports.borrow_mut().push(*problem);
    }
}

/// One filesystem to build and check.
struct Variant {
    name: &'static str,
    block_size: u32,
    inode_size: u32,
    /// Every feature, explicitly (`none` first clears the defaults).
    features: &'static str,
    megabytes: u64,
    inodes: u32,
    /// The directory hash (`hash_alg` in `mke2fs.conf`).
    hash: &'static str,
    /// The hash seed; all zeros makes the hashes use the default seed.
    hash_seed: &'static str,
    /// Sets the superblock's "unsigned hash" flag before the directories are indexed.
    unsigned_hash: bool,
    /// Files in `many/`, which `e2fsck -D` indexes.
    many: usize,
    /// Hard links with 200-byte names in `long/`: enough for two levels of index.
    long: usize,
    /// One-block pieces of `fragmented.bin`, each after a hole: that many extents.
    fragments: usize,
    /// A sparse file with data in triple-indirect blocks (for block maps).
    triple_indirect: bool,
}

const UUID: &str = "4f434852-4100-4000-8000-00000000e4e4";

impl Variant {
    fn has(&self, feature: &str) -> bool {
        self.features.split(',').any(|name| name == feature)
    }
}

const EXT2: Variant = Variant {
    name: "ext2-1k",
    block_size: 1024,
    inode_size: 128,
    features: "none,ext_attr,resize_inode,dir_index,filetype,sparse_super,large_file",
    megabytes: 16,
    inodes: 2048,
    hash: "legacy",
    hash_seed: "4f434852-4100-4000-8000-000000000001",
    unsigned_hash: false,
    many: 600,
    long: 0,
    fragments: 0,
    triple_indirect: true,
};

const EXT3: Variant = Variant {
    name: "ext3-4k",
    block_size: 4096,
    inode_size: 256,
    features: "none,has_journal,ext_attr,resize_inode,dir_index,filetype,sparse_super,\
large_file",
    megabytes: 32,
    inodes: 4096,
    hash: "tea",
    hash_seed: "00000000-0000-0000-0000-000000000000",
    unsigned_hash: false,
    many: 2000,
    long: 0,
    fragments: 0,
    triple_indirect: true,
};

/// What a current distribution makes (e2fsprogs 1.47's defaults).
const EXT4: Variant = Variant {
    name: "ext4-4k",
    block_size: 4096,
    inode_size: 256,
    features: "none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,64bit,\
flex_bg,sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum,orphan_file",
    megabytes: 64,
    inodes: 16384,
    hash: "half_md4",
    hash_seed: "4f434852-4100-4000-8000-000000000002",
    unsigned_hash: false,
    many: 5000,
    long: 10000,
    fragments: 400,
    triple_indirect: false,
};

/// 1 KiB blocks make the extent tree two levels deep; 32-bit, with its own checksum seed,
/// unsigned TEA hashes.
const EXT4_SMALL: Variant = Variant {
    name: "ext4-1k",
    block_size: 1024,
    inode_size: 256,
    features: "none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,flex_bg,\
sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum,metadata_csum_seed",
    megabytes: 32,
    inodes: 4096,
    hash: "tea",
    hash_seed: "4f434852-4100-4000-8000-000000000003",
    unsigned_hash: true,
    many: 3000,
    long: 0,
    fragments: 400,
    triple_indirect: false,
};

/// The older group descriptor checksum (crc16), with 64-byte descriptors and 64 KiB
/// blocks, unsigned half-MD4.
const EXT4_LARGE: Variant = Variant {
    name: "ext4-64k",
    block_size: 65536,
    inode_size: 256,
    features: "none,ext_attr,dir_index,filetype,extent,64bit,flex_bg,sparse_super,\
large_file,huge_file,dir_nlink,extra_isize,uninit_bg",
    megabytes: 128,
    inodes: 8192,
    hash: "half_md4",
    hash_seed: "4f434852-4100-4000-8000-000000000004",
    unsigned_hash: true,
    many: 5000,
    long: 0,
    fragments: 20,
    triple_indirect: false,
};

/// crc16 with 32-byte descriptors, 2 KiB blocks, signed legacy hashes.
const EXT4_GDT: Variant = Variant {
    name: "ext4-2k",
    block_size: 2048,
    inode_size: 256,
    features: "none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,flex_bg,\
sparse_super,large_file,huge_file,dir_nlink,extra_isize,uninit_bg",
    megabytes: 32,
    inodes: 4096,
    hash: "legacy",
    hash_seed: "4f434852-4100-4000-8000-000000000005",
    unsigned_hash: false,
    many: 3000,
    long: 0,
    fragments: 100,
    triple_indirect: false,
};

#[test]
fn ext2_with_block_maps() {
    check_variant(&EXT2);
}

#[test]
fn ext3_with_a_journal() {
    check_variant(&EXT3);
}

#[test]
fn ext4_as_distributions_make_it() {
    check_variant(&EXT4);
}

#[test]
fn ext4_with_small_blocks() {
    check_variant(&EXT4_SMALL);
}

#[test]
fn ext4_with_large_blocks() {
    check_variant(&EXT4_LARGE);
}

#[test]
fn ext4_with_crc16_descriptors() {
    check_variant(&EXT4_GDT);
}

fn check_variant(variant: &Variant) {
    let built = build(variant);
    let image = Image::open(&built.image);
    let filesystem = Filesystem::open(&image).unwrap();
    // What Linux would mount as ext2 or ext3 besides ext4: no feature newer than those.
    let newer = [
        "extent",
        "64bit",
        "flex_bg",
        "metadata_csum_seed",
        "large_dir",
    ];
    let old = !newer.iter().any(|feature| variant.has(feature));
    let superblock = filesystem.superblock();
    assert_eq!(superblock.readable_as_ext2(), old, "as ext2");
    assert_eq!(
        superblock.readable_as_ext3(),
        old && variant.has("has_journal"),
        "as ext3"
    );
    // And for writing: no read-only feature they do not know.
    let newer_read_only = [
        "huge_file",
        "gdt_csum",
        "uninit_bg",
        "dir_nlink",
        "extra_isize",
        "metadata_csum",
        "quota",
        "bigalloc",
        "project",
    ];
    assert_eq!(
        superblock.writable_as_ext2_or_ext3(),
        !newer_read_only.iter().any(|feature| variant.has(feature)),
        "writable as ext2 or ext3"
    );
    let root = filesystem.root().unwrap();
    let mut checked = 0;
    check_directory(&filesystem, &root, &root, &built.source, true, &mut checked);
    assert!(
        checked > variant.many + variant.long,
        "only {checked} files checked"
    );
    check_extras(&filesystem, &root, variant);
    check_indexes(&filesystem, &root, variant);
    check_statfs(&filesystem, &built.image, variant);
    assert!(
        image.reports.borrow().is_empty(),
        "{:?}",
        image.reports.borrow()
    );
}

struct Built {
    source: PathBuf,
    image: PathBuf,
}

/// Makes the files, the filesystem from them, and checks it with `e2fsck`.
fn build(variant: &Variant) -> Built {
    let work = work_root().join(variant.name);
    if work.exists() {
        fs::remove_dir_all(&work).unwrap();
    }
    let source = work.join("files");
    populate(&source, variant);

    // Our own configuration instead of the host's; every type mke2fs may pick must exist.
    let stanza = format!(
        "\t\tinode_size = {}\n\t\thash_alg = {}\n",
        variant.inode_size, variant.hash
    );
    let config: String = ["ext2", "ext3", "ext4", "small", "floppy", "default"]
        .iter()
        .map(|kind| format!("\t{kind} = {{\n{stanza}\t}}\n"))
        .collect();
    let config_path = work.join("mke2fs.conf");
    fs::write(&config_path, format!("[fs_types]\n{config}")).unwrap();

    let image = work.join("image");
    File::create(&image)
        .unwrap()
        .set_len(variant.megabytes << 20)
        .unwrap();
    let extended = format!(
        "lazy_itable_init=0,lazy_journal_init=0,hash_seed={}",
        variant.hash_seed
    );
    let block_size = variant.block_size.to_string();
    let inode_size = variant.inode_size.to_string();
    let inodes = variant.inodes.to_string();
    run(
        e2fsprogs("mke2fs")
            .env("MKE2FS_CONFIG", &config_path)
            .args([
                "-q",
                "-F",
                "-t",
                "ext4",
                "-b",
                &block_size,
                "-I",
                &inode_size,
            ])
            .args([
                "-N",
                &inodes,
                "-O",
                variant.features,
                "-E",
                &extended,
                "-U",
                UUID,
            ])
            .arg("-d")
            .arg(&source)
            .arg(&image),
        &[0],
    );

    let mut commands = String::from("mknod chr c 1 3\nmknod blk b 8 1\n");
    if variant.has("ext_attr") {
        let big = work.join("big-value");
        fs::write(&big, pattern(7, big_value_size(variant))).unwrap();
        commands.push_str("ea_set /hello.txt user.color red\n");
        commands.push_str("ea_set /hello.txt trusted.level 7\n");
        commands.push_str("ea_set /dir security.label secret\n");
        commands.push_str(&format!(
            "ea_set -f {} /medium.bin user.big\n",
            big.display()
        ));
    }
    if variant.inode_size > 128 {
        // Bits 0–1 of the extra field extend the seconds past 2038, the rest are
        // nanoseconds: 21 is 1 << 32 seconds more and 5 ns.
        commands.push_str("sif /hello.txt mtime_extra 21\n");
    }
    if variant.unsigned_hash {
        commands.push_str("ssv flags 2\n");
    }
    debugfs(&work, &image, &commands);

    // Index every directory larger than a block (exit status 1: it changed something).
    run(
        e2fsprogs("e2fsck").args(["-f", "-y", "-D"]).arg(&image),
        &[0, 1],
    );
    run(e2fsprogs("e2fsck").args(["-f", "-n"]).arg(&image), &[0]);
    Built { source, image }
}

/// The files the filesystem is made from.
fn populate(source: &Path, variant: &Variant) {
    let block = variant.block_size as usize;
    fs::create_dir_all(source.join("dir/nested")).unwrap();
    fs::write(source.join("hello.txt"), "Hello, ext4!\n").unwrap();
    fs::write(source.join("empty"), "").unwrap();
    fs::write(source.join("medium.bin"), pattern(1, 300_000)).unwrap();
    fs::write(source.join("block.bin"), pattern(2, block)).unwrap();
    fs::write(source.join("dir/nested/deep.txt"), "deep\n").unwrap();
    symlink("hello.txt", source.join("link-fast")).unwrap();
    let long_target = format!("dir/{}/nested/deep.txt", "x".repeat(140));
    symlink(long_target, source.join("link-slow")).unwrap();
    run(Command::new("mkfifo").arg(source.join("fifo")), &[0]);

    let many = source.join("many");
    fs::create_dir(&many).unwrap();
    for index in 0..variant.many {
        // Non-ASCII names, so signed and unsigned hashes differ.
        let name = if index % 3 == 0 {
            format!("zażółć-{index:05}")
        } else {
            format!("file-{index:05}")
        };
        fs::write(many.join(name), "").unwrap();
    }

    if variant.long > 0 {
        let long = source.join("long");
        fs::create_dir(&long).unwrap();
        let target = long.join("target");
        fs::write(&target, "linked\n").unwrap();
        for index in 0..variant.long {
            fs::hard_link(&target, long.join(long_name(index))).unwrap();
        }
    }

    if variant.fragments > 0 {
        let file = File::create(source.join("fragmented.bin")).unwrap();
        for index in 0..variant.fragments {
            let offset = (2 * index * block) as u64;
            file.write_all_at(&pattern(index as u64 + 10, block), offset)
                .unwrap();
        }
    }

    if variant.triple_indirect {
        // Blocks on both sides of each boundary: direct, single, double, triple indirect.
        let per_block = block / 4;
        let single = 12;
        let double = single + per_block;
        let triple = double + per_block * per_block;
        let file = File::create(source.join("sparse.bin")).unwrap();
        for logical in [
            0,
            single - 1,
            single,
            double - 1,
            double,
            triple - 1,
            triple,
            triple + 5,
        ] {
            file.write_all_at(&pattern(logical as u64, block), (logical * block) as u64)
                .unwrap();
        }
    }
}

/// An xattr value too large for the inode, but not for the block.
fn big_value_size(variant: &Variant) -> usize {
    (variant.block_size as usize / 2).min(2000)
}

fn long_name(index: usize) -> String {
    format!("{index:05}-{}", "n".repeat(194))
}

/// Deterministic bytes that are never a block of zeros (mke2fs -d skips those).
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

/// Compares directory `directory` with `source`, and everything under it.
fn check_directory(
    filesystem: &Filesystem<&Image>,
    directory: &Inode,
    parent: &Inode,
    source: &Path,
    is_root: bool,
    checked: &mut usize,
) {
    let entries = list(filesystem, directory, 0);
    let mut names: Vec<Vec<u8>> = fs::read_dir(source)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().as_bytes().to_vec())
        .collect();
    names.extend([b".".to_vec(), b"..".to_vec()]);
    if is_root {
        names.extend([b"lost+found".to_vec(), b"chr".to_vec(), b"blk".to_vec()]);
    }
    names.sort();
    let found: Vec<Vec<u8>> = entries.keys().cloned().collect();
    assert_eq!(found, names, "{}", source.display());
    assert_eq!(entries[&b".".to_vec()].0, directory.number);
    assert_eq!(entries[&b"..".to_vec()].0, parent.number);

    // Reading on from the middle gives the rest.
    let ordered = list_ordered(filesystem, directory, 0);
    if ordered.len() > 3 {
        let rest = list_ordered(filesystem, directory, ordered[1].2);
        assert_eq!(rest, ordered[2..], "{}", source.display());
    }

    let mut subdirectories = 0;
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().as_bytes().to_vec();
        let path = entry.path();
        let (number, kind) = entries[&name];
        assert_eq!(filesystem.lookup(directory, &name).unwrap(), Some(number));
        let inode = filesystem.read_inode(number).unwrap();
        assert_eq!(kind, Some(inode.file_type), "{}", path.display());
        check_metadata(&inode, &fs::symlink_metadata(&path).unwrap(), &path);
        match inode.file_type {
            FileType::Directory => {
                subdirectories += 1;
                check_directory(filesystem, &inode, directory, &path, false, checked);
            }
            FileType::Regular => check_contents(filesystem, &inode, &path),
            FileType::Symlink => {
                let target = fs::read_link(&path).unwrap();
                assert_eq!(
                    filesystem.read_link(&inode).unwrap(),
                    target.as_os_str().as_bytes()
                );
            }
            _ => {}
        }
        *checked += 1;
    }
    if is_root {
        subdirectories += 1; // lost+found
    }
    assert_eq!(
        usize::from(directory.links),
        2 + subdirectories,
        "{}",
        source.display()
    );
    assert_eq!(filesystem.lookup(directory, b"no such name").unwrap(), None);
}

/// The entries of a directory from `offset` on, by name: inode and type.
fn list(
    filesystem: &Filesystem<&Image>,
    directory: &Inode,
    offset: u64,
) -> BTreeMap<Vec<u8>, (u32, Option<FileType>)> {
    let mut entries = BTreeMap::new();
    filesystem
        .read_dir(directory, offset, |entry| {
            let previous = entries.insert(entry.name.to_vec(), (entry.inode, entry.file_type));
            assert!(previous.is_none(), "{:?} twice", entry.name);
            true
        })
        .unwrap();
    entries
}

/// The entries in order: name, offset, next.
fn list_ordered(
    filesystem: &Filesystem<&Image>,
    directory: &Inode,
    offset: u64,
) -> Vec<(Vec<u8>, u64, u64)> {
    let mut entries: Vec<(Vec<u8>, u64, u64)> = Vec::new();
    filesystem
        .read_dir(directory, offset, |entry| {
            assert!(entry.offset >= offset && entry.next > entry.offset);
            if let Some(last) = entries.last() {
                assert!(entry.offset >= last.2);
            }
            entries.push((entry.name.to_vec(), entry.offset, entry.next));
            true
        })
        .unwrap();
    entries
}

fn check_metadata(inode: &Inode, metadata: &fs::Metadata, path: &Path) {
    let kind = metadata.file_type();
    let expected = if kind.is_dir() {
        FileType::Directory
    } else if kind.is_file() {
        FileType::Regular
    } else if kind.is_symlink() {
        FileType::Symlink
    } else if kind.is_fifo() {
        FileType::Fifo
    } else {
        panic!("unexpected file type at {}", path.display())
    };
    assert_eq!(inode.file_type, expected, "{}", path.display());
    assert_eq!(
        u32::from(inode.permissions),
        metadata.mode() & 0o7777,
        "{}",
        path.display()
    );
    assert_eq!(inode.mode(), metadata.mode(), "{}", path.display());
    assert_eq!((inode.uid, inode.gid), (metadata.uid(), metadata.gid()));
    if !kind.is_dir() {
        assert_eq!(inode.size, metadata.size(), "{}", path.display());
        assert_eq!(
            u64::from(inode.links),
            metadata.nlink(),
            "{}",
            path.display()
        );
    }
    if path.file_name().is_some_and(|name| name != "hello.txt") {
        assert_eq!(
            inode.modified.seconds,
            metadata.mtime(),
            "{}",
            path.display()
        );
    }
}

/// Reads the file in pieces of several sizes and compares each with the same bytes of the
/// source. Piece by piece, never the whole file: `sparse.bin` is over 4 GiB (mostly a hole),
/// and two copies of it in memory once took the whole machine's memory and swap.
fn check_contents(filesystem: &Filesystem<&Image>, inode: &Inode, path: &Path) {
    let source = File::open(path).unwrap();
    let size = source.metadata().unwrap().len();
    assert_eq!(inode.size, size, "{}", path.display());
    for piece in [7000, 65536] {
        let mut buffer = vec![0xaa; piece];
        let mut expected = vec![0; piece];
        let mut offset = 0u64;
        loop {
            let count = filesystem.read(inode, offset, &mut buffer).unwrap();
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
        assert_eq!(offset, size, "{} ends early", path.display());
    }
}

/// What debugfs added: xattrs, device nodes, a time past 2038.
fn check_extras(filesystem: &Filesystem<&Image>, root: &Inode, variant: &Variant) {
    let get = |name: &[u8]| {
        let number = filesystem.lookup(root, name).unwrap().unwrap();
        filesystem.read_inode(number).unwrap()
    };
    let character = get(b"chr");
    assert_eq!(character.file_type, FileType::CharacterDevice);
    assert_eq!(character.device, (1 << 8) | 3);
    let block = get(b"blk");
    assert_eq!(block.file_type, FileType::BlockDevice);
    assert_eq!(block.device, (8 << 8) | 1);

    let hello = get(b"hello.txt");
    if variant.inode_size > 128 {
        assert_eq!(hello.modified.nanoseconds, 5);
        let source_seconds = hello.changed.seconds;
        assert!(hello.modified.seconds - source_seconds > (1 << 32) - 1_000_000);
        assert!(hello.created.is_some());
    } else {
        assert!(hello.created.is_none());
    }

    if variant.has("ext_attr") {
        let names = |inode: &Inode| -> Vec<(String, Vec<u8>)> {
            let mut list: Vec<(String, Vec<u8>)> = filesystem
                .xattrs(inode)
                .unwrap()
                .into_iter()
                .map(|xattr| {
                    let name = format!(
                        "{}{}",
                        xattr.prefix().unwrap(),
                        String::from_utf8(xattr.name.clone()).unwrap()
                    );
                    (name, xattr.value)
                })
                .collect();
            list.sort();
            list
        };
        assert_eq!(
            names(&hello),
            [
                (String::from("trusted.level"), b"7".to_vec()),
                (String::from("user.color"), b"red".to_vec())
            ]
        );
        let dir = get(b"dir");
        assert_eq!(
            names(&dir),
            [(String::from("security.label"), b"secret".to_vec())]
        );
        let medium = get(b"medium.bin");
        // Too large for the inode: in the xattr block.
        assert_ne!(medium.xattr_block, 0);
        let big = pattern(7, big_value_size(variant));
        assert_eq!(names(&medium), [(String::from("user.big"), big)]);
    }
}

/// The large directories are indexed, and the index finds every name by itself.
fn check_indexes(filesystem: &Filesystem<&Image>, root: &Inode, variant: &Variant) {
    let mut directories = vec![(b"many".as_slice(), variant.many, 0)];
    if variant.long > 0 {
        directories.push((b"long".as_slice(), variant.long + 1, 1));
    }
    for (name, count, levels) in directories {
        let number = filesystem.lookup(root, name).unwrap().unwrap();
        let directory = filesystem.read_inode(number).unwrap();
        assert!(
            directory.has_index(),
            "{} has no index",
            String::from_utf8_lossy(name)
        );
        // The root's info: byte 30 of block 0 is the number of levels below it.
        let mut block = vec![0; 64];
        filesystem.read(&directory, 0, &mut block).unwrap();
        assert_eq!(block[30], levels, "{}", String::from_utf8_lossy(name));
        let entries = list(filesystem, &directory, 0);
        assert_eq!(entries.len(), count + 2);
        for (entry, (inode, _)) in &entries {
            if entry == b"." || entry == b".." {
                continue;
            }
            let found = filesystem.lookup_with_index(&directory, entry).unwrap();
            assert_eq!(found, Some(*inode), "{}", String::from_utf8_lossy(entry));
        }
        assert_eq!(
            filesystem
                .lookup_with_index(&directory, b"missing")
                .unwrap(),
            None
        );
    }
}

/// `statfs` against what `dumpe2fs` says about the layout: Linux's numbers are the blocks
/// minus the fixed metadata of every group and the journal.
fn check_statfs(filesystem: &Filesystem<&Image>, image: &Path, variant: &Variant) {
    let output = run(e2fsprogs("dumpe2fs").arg(image), &[0]);
    let header = |key: &str| -> u64 {
        output
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map_or(0, |value| value.trim().parse().unwrap())
    };
    let mut metadata = 0;
    for line in output.lines().filter(|line| line.starts_with("  ")) {
        for key in [
            "superblock at ",
            "Group descriptors at ",
            "Reserved GDT blocks at ",
            "Block bitmap at ",
            "Inode bitmap at ",
            "Inode table at ",
        ] {
            if let Some((_, rest)) = line.split_once(key) {
                let range: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '-')
                    .collect();
                let (first, last) = range.split_once('-').unwrap_or((&range, &range));
                metadata += last.parse::<u64>().unwrap() - first.parse::<u64>().unwrap() + 1;
            }
        }
    }
    let blocks = header("Block count:");
    let free = header("Free blocks:");
    let reserved = header("Reserved block count:");
    let kept = if variant.has("extent") {
        (blocks / 50).min(4096)
    } else {
        0
    };
    let statfs = filesystem.statfs();
    assert_eq!(statfs.filesystem_type, 0xef53);
    assert_eq!(statfs.block_size, variant.block_size);
    assert_eq!(
        statfs.blocks,
        blocks - header("First block:") - metadata - header("Total journal blocks:")
    );
    assert_eq!(statfs.free_blocks, free);
    assert_eq!(
        statfs.available_blocks,
        free.saturating_sub(reserved + kept)
    );
    assert_eq!(statfs.files, header("Inode count:"));
    assert_eq!(statfs.free_files, header("Free inodes:"));
    assert_eq!(statfs.name_length, 255);
    let uuid: Vec<u8> = (0..16)
        .map(|index| {
            let hex: String = UUID.chars().filter(|c| *c != '-').collect();
            u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).unwrap()
        })
        .collect();
    let half = |at: usize| u64::from_le_bytes(uuid[at..at + 8].try_into().unwrap());
    let fsid = half(0) ^ half(8);
    assert_eq!(statfs.fsid, [fsid as u32, (fsid >> 32) as u32]);
}

/// A small ext4 image for the corruption tests.
const DAMAGE: Variant = Variant {
    name: "ext4-damage",
    many: 300,
    long: 0,
    fragments: 10,
    megabytes: 16,
    inodes: 2048,
    ..EXT4
};

/// Damaged images give the errors Linux gives: a bad checksum (EBADMSG), a corrupted
/// structure (EUCLEAN), an inode no longer in use (ESTALE); a bad index is worked around.
#[test]
fn damage_is_found() {
    let built = build(&DAMAGE);
    let work = built.image.parent().unwrap().to_path_buf();
    let fresh = || Image::in_memory(&built.image);
    let numbers = {
        let image = fresh();
        let filesystem = Filesystem::open(&image).unwrap();
        let root = filesystem.root().unwrap();
        let get = |name: &[u8]| filesystem.lookup(&root, name).unwrap().unwrap();
        [
            get(b"hello.txt"),
            get(b"dir"),
            get(b"many"),
            get(b"fragmented.bin"),
        ]
    };
    let [hello, dir, many, fragmented] = numbers;
    let block_size = DAMAGE.block_size as usize;

    // The superblock: its checksum, and its magic.
    let mut image = fresh();
    image.bytes_mut()[1024 + 120] ^= 1;
    assert!(matches!(
        Filesystem::open(&image),
        Err(Error::BadChecksum(_))
    ));
    let mut image = fresh();
    image.bytes_mut()[1024 + 56] = 0;
    assert!(matches!(Filesystem::open(&image), Err(Error::NotExt4)));

    // An inode's checksum.
    let mut image = fresh();
    let at = inode_offset(&built.image, "/hello.txt");
    image.bytes_mut()[at + 16] ^= 1;
    let filesystem = Filesystem::open(&image).unwrap();
    assert!(matches!(
        filesystem.read_inode(hello),
        Err(Error::BadChecksum(_))
    ));

    // A directory block's checksum: reading and looking up fail.
    let mut image = fresh();
    let at = block_of(&built.image, "/dir", 0) * block_size;
    let name = find(&image.bytes_mut()[at..at + block_size], b"nested");
    image.bytes_mut()[at + name] ^= 1;
    let filesystem = Filesystem::open(&image).unwrap();
    let directory = filesystem.read_inode(dir).unwrap();
    assert!(matches!(
        filesystem.read_dir(&directory, 0, |_| true),
        Err(Error::BadChecksum(_))
    ));
    assert!(matches!(
        filesystem.lookup(&directory, b"nested"),
        Err(Error::BadChecksum(_))
    ));

    // A bad index: the lookup reports it and still finds the name by scanning.
    let mut image = fresh();
    let expected = {
        let filesystem = Filesystem::open(&image).unwrap();
        let directory = filesystem.read_inode(many).unwrap();
        filesystem.lookup(&directory, b"file-00100").unwrap()
    };
    assert!(expected.is_some());
    let at = block_of(&built.image, "/many", 0) * block_size;
    image.bytes_mut()[at + 32 + 8] ^= 1;
    {
        let filesystem = Filesystem::open(&image).unwrap();
        let directory = filesystem.read_inode(many).unwrap();
        assert_eq!(
            filesystem.lookup(&directory, b"file-00100").unwrap(),
            expected
        );
        assert!(matches!(
            filesystem.lookup_with_index(&directory, b"file-00100"),
            Err(Error::BadChecksum(_))
        ));
    }
    assert!(matches!(
        image.reports.borrow()[..],
        [Error::BadChecksum(_)]
    ));

    // An extent block's checksum (the tree has a level of index: more than 4 extents).
    let mut image = fresh();
    let at = inode_offset(&built.image, "/fragmented.bin");
    let leaf = {
        let bytes = image.bytes_mut();
        let field = |offset: usize| {
            u32::from_le_bytes(bytes[at + offset..at + offset + 4].try_into().unwrap())
        };
        assert_eq!(
            field(40 + 6) & 0xffff,
            1,
            "the extent tree has no index level"
        );
        field(40 + 16) as usize
    };
    image.bytes_mut()[leaf * block_size + 20] ^= 1;
    let filesystem = Filesystem::open(&image).unwrap();
    let inode = filesystem.read_inode(fragmented).unwrap();
    assert!(matches!(
        filesystem.read(&inode, 0, &mut [0; 16]),
        Err(Error::BadChecksum(_))
    ));

    // Changes made by debugfs, which keeps the checksums right: an inode no longer in
    // use, and an extent tree without its header.
    let changed = work.join("changed");
    fs::copy(&built.image, &changed).unwrap();
    debugfs(
        &work,
        &changed,
        "sif /hello.txt links_count 0\nsif /fragmented.bin block[0] 0\n",
    );
    let image = Image::open(&changed);
    let filesystem = Filesystem::open(&image).unwrap();
    assert_eq!(
        filesystem.read_inode(hello).err(),
        Some(Error::Stale(hello))
    );
    assert!(matches!(
        filesystem.read_inode(fragmented),
        Err(Error::Corrupted(_))
    ));
}

/// Where an inode is in the image, from `debugfs`'s `imap`.
fn inode_offset(image: &Path, path: &str) -> usize {
    let output = run(
        e2fsprogs("debugfs")
            .arg("-R")
            .arg(format!("imap {path}"))
            .arg(image),
        &[0],
    );
    let line = output
        .lines()
        .find(|line| line.contains("located at block"))
        .unwrap();
    let block: usize = line
        .split("block ")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let offset = usize::from_str_radix(line.split("0x").nth(1).unwrap().trim(), 16).unwrap();
    block * DAMAGE.block_size as usize + offset
}

/// The disk block that holds block `logical` of a file, from `debugfs`'s `bmap`.
fn block_of(image: &Path, path: &str, logical: u32) -> usize {
    let output = run(
        e2fsprogs("debugfs")
            .arg("-R")
            .arg(format!("bmap {path} {logical}"))
            .arg(image),
        &[0],
    );
    output.trim().parse().unwrap()
}

fn find(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
        .unwrap()
}

/// Runs debugfs commands that change the image; a failed command is reported only on the
/// error output (debugfs echoes the commands there too, as lines starting "debugfs ").
fn debugfs(work: &Path, image: &Path, commands: &str) {
    let script = work.join("commands.debugfs");
    fs::write(&script, commands).unwrap();
    let output = e2fsprogs("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&script)
        .arg(image)
        .output()
        .expect("debugfs must be installed (e2fsprogs)");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let errors: Vec<&str> = stderr
        .lines()
        .filter(|line| !line.starts_with("debugfs "))
        .collect();
    assert!(
        output.status.success() && errors.is_empty(),
        "debugfs: {errors:?}"
    );
}

/// Where the tests make their files and images: `build/ext4-tests/` in the repository, as
/// every image the project makes (CLAUDE.md: never in /tmp, which is memory).
fn work_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/ext4-tests");
    fs::create_dir_all(&root).unwrap();
    root
}

fn e2fsprogs(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env("LC_ALL", "C");
    command
}

/// Runs a command; its exit status must be one of `allowed`. Returns its output.
fn run(command: &mut Command, allowed: &[i32]) -> String {
    let output = command.output().unwrap_or_else(|error| {
        panic!("cannot run {command:?} (is e2fsprogs installed?): {error}")
    });
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output
            .status
            .code()
            .is_some_and(|code| allowed.contains(&code)),
        "{command:?}: {}\n{stdout}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}
