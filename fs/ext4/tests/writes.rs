// SPDX-License-Identifier: GPL-2.0-only

//! Changes filesystems that e2fsprogs made, and lets e2fsprogs judge the result
//! (`docs/ext4.md`, "As built in P4b1").
//!
//! Each variant runs a long sequence of random operations (create, write, reserve and write
//! back, truncate, link, unlink, rmdir, rename, release of open unlinked files) against
//! the crate and against a model in memory. After every step the crate's view must equal
//! the model's, and `e2fsck -fn` must find nothing wrong (whenever no file without a name
//! is open: e2fsck takes those for damage); at the end the filesystem is
//! finished cleanly and `debugfs rdump`, a reader independent of ours, must give back the
//! model's tree.
//!
//! The tests need `mke2fs`, `e2fsck` and `debugfs` on the `PATH`: a missing tool fails them,
//! they are never skipped.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use ochra_ext4::{Context, Device, Error, FileType, Filesystem, Inode, NewInode, Time};

/// The image, read and written in place.
struct Disk {
    file: File,
    size: u64,
}

impl Device for Disk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.file
            .read_exact_at(buffer, offset)
            .map_err(|_| Error::Io)
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        assert!(
            offset + data.len() as u64 <= self.size,
            "write past the end"
        );
        self.file.write_all_at(data, offset).map_err(|_| Error::Io)
    }

    fn report(&self, problem: &Error) {
        panic!("the crate worked around a problem in a good image: {problem}");
    }
}

/// One filesystem to change.
struct Variant {
    name: &'static str,
    block_size: u32,
    inode_size: u32,
    /// Every feature, explicitly (`none` first clears the defaults).
    features: &'static str,
    megabytes: u64,
    inodes: u32,
    /// `lazy_itable_init`: inode tables left as they are, groups marked uninitialised.
    lazy: bool,
    steps: usize,
    seed: u64,
}

const VARIANTS: &[Variant] = &[
    Variant {
        name: "ext2-1k",
        block_size: 1024,
        inode_size: 128,
        features: "none,ext_attr,resize_inode,dir_index,filetype,sparse_super,large_file",
        megabytes: 16,
        inodes: 2048,
        lazy: false,
        steps: 300,
        seed: 1,
    },
    Variant {
        name: "ext3-4k",
        block_size: 4096,
        inode_size: 256,
        features: "none,has_journal,ext_attr,resize_inode,dir_index,filetype,sparse_super,large_file",
        megabytes: 32,
        inodes: 4096,
        lazy: false,
        steps: 300,
        seed: 2,
    },
    Variant {
        name: "ext4-4k",
        block_size: 4096,
        inode_size: 256,
        features: "none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,64bit,\
flex_bg,sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum,orphan_file",
        megabytes: 64,
        inodes: 16384,
        lazy: true,
        steps: 300,
        seed: 3,
    },
    Variant {
        name: "ext4-1k",
        block_size: 1024,
        inode_size: 256,
        features: "none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,flex_bg,\
sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum,metadata_csum_seed",
        megabytes: 32,
        inodes: 4096,
        lazy: true,
        steps: 300,
        seed: 4,
    },
    Variant {
        name: "ext4-2k-uninit",
        block_size: 2048,
        inode_size: 128,
        features: "none,ext_attr,dir_index,filetype,extent,flex_bg,sparse_super,large_file,\
huge_file,dir_nlink,uninit_bg",
        megabytes: 32,
        inodes: 4096,
        lazy: true,
        steps: 300,
        seed: 5,
    },
];

const UUID: &str = "4f434852-4100-4000-8000-00000000e4e5";
/// Files in `many/`, which `e2fsck -D` indexes.
const MANY: usize = 400;

#[test]
fn ext2_with_block_maps() {
    random_changes(&VARIANTS[0]);
}

#[test]
fn ext3_with_a_journal() {
    random_changes(&VARIANTS[1]);
}

#[test]
fn ext4_with_metadata_checksums() {
    random_changes(&VARIANTS[2]);
}

#[test]
fn ext4_with_small_blocks() {
    random_changes(&VARIANTS[3]);
}

#[test]
fn ext4_with_crc16_descriptors() {
    random_changes(&VARIANTS[4]);
}

/// What a name in the model is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    /// A regular file; names of one inode share the id.
    File(usize),
    Directory,
    Symlink(Vec<u8>),
    Special(FileType, u64),
}

/// The expected tree: full paths ("" is the root, "a/b" below it) and file contents.
#[derive(Default)]
struct Model {
    tree: BTreeMap<String, Node>,
    data: BTreeMap<usize, Vec<u8>>,
    next_id: usize,
    /// Files with no name left that are still "open": inode number and id.
    open: Vec<(u32, usize)>,
}

impl Model {
    fn children(&self, directory: &str) -> Vec<String> {
        self.tree
            .keys()
            .filter(|path| parent_of(path) == Some(directory) && !path.is_empty())
            .cloned()
            .collect()
    }

    fn directories(&self) -> Vec<String> {
        self.tree
            .iter()
            .filter(|(_, node)| **node == Node::Directory)
            .map(|(path, _)| path.clone())
            .collect()
    }

    fn files(&self) -> Vec<String> {
        self.tree
            .iter()
            .filter(|(_, node)| matches!(node, Node::File(_)))
            .map(|(path, _)| path.clone())
            .collect()
    }

    fn names_of(&self, id: usize) -> usize {
        self.tree
            .values()
            .filter(|node| **node == Node::File(id))
            .count()
    }
}

fn parent_of(path: &str) -> Option<&str> {
    if path.is_empty() {
        return None;
    }
    Some(path.rsplit_once('/').map_or("", |(parent, _)| parent))
}

fn name_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn join(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    }
}

/// xorshift64*: the same sequence on every machine.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit.max(1)
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> Option<T> {
        if items.is_empty() {
            None
        } else {
            Some(items[self.below(items.len() as u64) as usize].clone())
        }
    }

    fn bytes(&mut self, length: usize) -> Vec<u8> {
        (0..length).map(|_| (self.next() >> 56) as u8).collect()
    }
}

struct Run<'a> {
    variant: &'a Variant,
    work: PathBuf,
    image: PathBuf,
    filesystem: Filesystem<Disk>,
    model: Model,
    random: Random,
    step: usize,
    /// How often each kind of change was really made: many steps find nothing to change, or no
    /// room for it.
    done: BTreeMap<&'static str, u32>,
    /// The owner new files get: whoever runs the test, so `debugfs rdump` may give them
    /// to them.
    owner: (u32, u32),
}

fn random_changes(variant: &Variant) {
    let (work, image) = build(variant);
    let metadata = fs::metadata(&work).unwrap();
    let owner = (metadata.uid(), metadata.gid());
    let mut filesystem = open(&image);
    assert!(!filesystem.is_writable());
    filesystem.enable_writes(time(0)).unwrap();
    let mut model = Model::default();
    load_model(&filesystem, &mut model);
    let mut run = Run {
        variant,
        work,
        image,
        filesystem,
        model,
        random: Random(0x9e37_79b9_7f4a_7c15 ^ variant.seed),
        step: 0,
        done: BTreeMap::new(),
        owner,
    };
    run.check();
    for step in 1..=variant.steps {
        run.step = step;
        run.one_step();
        run.check();
    }
    // The files still open are closed.
    for (number, _) in std::mem::take(&mut run.model.open) {
        run.filesystem.release(number, run.context()).unwrap();
    }
    run.check();
    for kind in KINDS {
        assert!(run.done.contains_key(kind), "no step did this: {kind}");
    }
    run.finish();
}

/// What the random steps change, as they count it in `Run::done`.
const KINDS: [&str; 14] = [
    "create",
    "mkdir",
    "symlink",
    "special file",
    "write",
    "write back",
    "truncate",
    "link",
    "unlink",
    "rmdir",
    "rename",
    "change an open file",
    "change an indexed directory",
    "release an open file",
];

impl Run<'_> {
    fn did(&mut self, kind: &'static str) {
        *self.done.entry(kind).or_default() += 1;
    }

    fn context(&self) -> Context {
        Context {
            now: time(self.step),
            privileged: true,
        }
    }

    fn one_step(&mut self) {
        let choice = self.random.below(100);
        match choice {
            0..=11 => self.create_file(),
            12..=17 => self.make_directory(),
            18..=21 => self.make_symlink(),
            22..=24 => self.make_special(),
            25..=41 => self.write_file(),
            42..=49 => self.reserve_and_write_back(),
            50..=56 => self.truncate_file(),
            57..=61 => self.link_file(),
            62..=70 => self.unlink_file(),
            71..=75 => self.remove_directory(),
            76..=87 => self.rename(),
            88..=91 => self.change_open_file(),
            92..=95 => self.change_indexed_directory(),
            _ => self.release_open_file(),
        }
    }

    /// A name in a random directory (not lost+found, which e2fsck wants left to it): from
    /// a small set, so names collide, or a long one.
    fn new_path(&mut self) -> String {
        let directories: Vec<String> = self
            .model
            .directories()
            .into_iter()
            .filter(|path| path != "lost+found")
            .collect();
        let directory = self.random.pick(&directories).unwrap();
        let name = match self.random.below(10) {
            0 => format!("{}-{}", "long".repeat(50), self.random.below(4)),
            1 => format!("zażółć-{}", self.random.below(8)),
            _ => format!("n{}", self.random.below(24)),
        };
        join(&directory, &name)
    }

    fn create_file(&mut self) {
        let path = self.new_path();
        let result = self.create(&path, FileType::Regular, b"");
        if self.expect_create(&path, result.map(|_| ())) {
            self.did("create");
            let id = self.model.next_id;
            self.model.next_id += 1;
            self.model.data.insert(id, Vec::new());
            self.model.tree.insert(path.clone(), Node::File(id));
            if self.random.below(2) == 0 {
                let length = self.random.below(3 * u64::from(self.variant.block_size)) as usize;
                let data = self.random.bytes(length);
                self.write_at(&path, 0, &data);
            }
        }
    }

    fn make_directory(&mut self) {
        let path = self.new_path();
        let result = self.create(&path, FileType::Directory, b"");
        if self.expect_create(&path, result.map(|_| ())) {
            self.did("mkdir");
            self.model.tree.insert(path, Node::Directory);
        }
    }

    fn make_symlink(&mut self) {
        let path = self.new_path();
        let length = if self.random.below(2) == 0 {
            1 + self.random.below(59)
        } else {
            60 + self.random.below(u64::from(self.variant.block_size) - 61)
        };
        let target: Vec<u8> = (0..length).map(|index| b'a' + (index % 26) as u8).collect();
        let result = self.create(&path, FileType::Symlink, &target);
        if self.expect_create(&path, result.map(|_| ())) {
            self.did("symlink");
            self.model.tree.insert(path, Node::Symlink(target));
        }
    }

    fn make_special(&mut self) {
        let path = self.new_path();
        let (kind, device) = match self.random.below(4) {
            0 => (FileType::Fifo, 0),
            1 => (FileType::Socket, 0),
            2 => (FileType::CharacterDevice, 0x0103),
            // Major 300, minor 70000: a number that needs the newer encoding.
            _ => (FileType::BlockDevice, 0x1111_2c70),
        };
        let parent = self.number(parent_of(&path).unwrap());
        let result = self.filesystem.create(
            parent,
            name_of(&path).as_bytes(),
            NewInode {
                file_type: kind,
                permissions: 0o640,
                uid: self.owner.0,
                gid: self.owner.1,
                device,
            },
            b"",
            self.context(),
        );
        if self.expect_create(&path, result.map(|_| ())) {
            self.did("special file");
            self.model.tree.insert(path, Node::Special(kind, device));
        }
    }

    fn create(&mut self, path: &str, kind: FileType, target: &[u8]) -> Result<Inode, Error> {
        let parent = self.number(parent_of(path).unwrap());
        self.filesystem
            .create(
                parent,
                name_of(path).as_bytes(),
                NewInode {
                    file_type: kind,
                    permissions: 0o754,
                    uid: self.owner.0,
                    gid: self.owner.1,
                    device: 0,
                },
                target,
                self.context(),
            )
            .map(|created| created.inode)
    }

    /// Whether a create succeeded as the model says it must.
    fn expect_create(&self, path: &str, result: Result<(), Error>) -> bool {
        if self.model.tree.contains_key(path) {
            assert_eq!(result, Err(Error::Exists), "create {path}");
            false
        } else {
            result.unwrap_or_else(|error| panic!("create {path}: {error}"));
            true
        }
    }

    /// Somewhere in a file, or past its end, sometimes far past it (a hole).
    fn write_file(&mut self) {
        let Some(path) = self.random.pick(&self.model.files()) else {
            return;
        };
        let size = self.size_of(&path);
        let block = u64::from(self.variant.block_size);
        let offset = match self.random.below(6) {
            0 => size,
            1 => size + self.random.below(40 * block),
            _ => self.random.below(size + 1),
        };
        let length = self.random.below(8 * block) as usize;
        if !self.room_for(offset + length as u64) {
            return;
        }
        let data = self.random.bytes(length);
        self.did("write");
        self.write_at(&path, offset, &data);
    }

    fn write_at(&mut self, path: &str, offset: u64, data: &[u8]) {
        let number = self.number(path);
        let (inode, count) = self
            .filesystem
            .write(number, offset, data, self.context())
            .unwrap_or_else(|error| panic!("write {path} at {offset}: {error}"));
        assert_eq!(count, data.len(), "{path}: a short write");
        let Node::File(id) = self.model.tree[path] else {
            panic!("{path} is not a file");
        };
        model_write(self.model.data.get_mut(&id).unwrap(), offset, data);
        assert_eq!(inode.size, self.model.data[&id].len() as u64, "{path}");
    }

    /// What the page cache does: blocks reserved at `write()`, the data written back
    /// later, block by block in any order.
    fn reserve_and_write_back(&mut self) {
        let Some(path) = self.random.pick(&self.model.files()) else {
            return;
        };
        let Node::File(id) = self.model.tree[&path] else {
            return;
        };
        let size = self.size_of(&path);
        let block = u64::from(self.variant.block_size);
        let offset = if self.random.below(2) == 0 {
            size
        } else {
            self.random.below(size + 4 * block)
        };
        let length = 1 + self.random.below(12 * block);
        if !self.room_for(offset + length) {
            return;
        }
        let number = self.number(&path);
        let (inode, reserved) = self
            .filesystem
            .reserve(number, offset, length, self.context())
            .unwrap_or_else(|error| panic!("reserve {path}: {error}"));
        assert_eq!(reserved, length, "{path}: a short reservation");
        self.did("write back");
        let data = self.random.bytes(length as usize);
        {
            let content = self.model.data.get_mut(&id).unwrap();
            let end = (offset + length) as usize;
            if content.len() < end {
                content.resize(end, 0);
            }
        }
        assert_eq!(inode.size, self.model.data[&id].len() as u64);
        // Before the write-back, the reserved range reads as zeros (or the old data).
        self.compare_file(number, id, &path);

        let mut pieces: Vec<(u64, u64)> = Vec::new();
        let mut start = offset;
        while start < offset + length {
            let end = ((start / block + 1) * block).min(offset + length);
            pieces.push((start, end));
            start = end;
        }
        // Back to front and shuffled a bit: the cache's order is not the file's.
        for index in (1..pieces.len()).rev() {
            let other = self.random.below(index as u64 + 1) as usize;
            pieces.swap(index, other);
        }
        for (start, end) in pieces {
            let piece = &data[(start - offset) as usize..(end - offset) as usize];
            self.filesystem
                .write_data(number, start, piece, self.context())
                .unwrap_or_else(|error| panic!("write back {path}: {error}"));
            model_write(self.model.data.get_mut(&id).unwrap(), start, piece);
        }
        // Past the end, write-back writes nothing.
        let after = self.model.data[&id].len() as u64;
        let inode = self
            .filesystem
            .write_data(number, after, &[0xff; 100], self.context())
            .unwrap();
        assert_eq!(inode.size, after);
    }

    fn truncate_file(&mut self) {
        let Some(path) = self.random.pick(&self.model.files()) else {
            return;
        };
        let size = self.size_of(&path);
        let block = u64::from(self.variant.block_size);
        let new_size = match self.random.below(4) {
            0 => 0,
            1 => size + self.random.below(30 * block),
            _ => self.random.below(size + 1),
        };
        let number = self.number(&path);
        let inode = self
            .filesystem
            .truncate(number, new_size, self.context())
            .unwrap();
        assert_eq!(inode.size, new_size);
        self.did("truncate");
        let Node::File(id) = self.model.tree[&path] else {
            return;
        };
        self.model
            .data
            .get_mut(&id)
            .unwrap()
            .resize(new_size as usize, 0);
    }

    fn link_file(&mut self) {
        let Some(source) = self.random.pick(&self.model.files()) else {
            return;
        };
        let path = self.new_path();
        let number = self.number(&source);
        let parent = self.number(parent_of(&path).unwrap());
        let result =
            self.filesystem
                .link(number, parent, name_of(&path).as_bytes(), self.context());
        if self.expect_create(&path, result.map(|_| ())) {
            self.did("link");
            let node = self.model.tree[&source].clone();
            self.model.tree.insert(path, node);
        }
    }

    fn unlink_file(&mut self) {
        let candidates: Vec<String> = self
            .model
            .tree
            .iter()
            .filter(|(path, node)| **node != Node::Directory && !path.starts_with("many/"))
            .map(|(path, _)| path.clone())
            .collect();
        let Some(path) = self.random.pick(&candidates) else {
            return;
        };
        self.did("unlink");
        self.unlink(&path);
    }

    fn unlink(&mut self, path: &str) {
        let parent = self.number(parent_of(path).unwrap());
        let removed = self
            .filesystem
            .unlink(parent, name_of(path).as_bytes(), self.context())
            .unwrap_or_else(|error| panic!("unlink {path}: {error}"));
        let node = self.model.tree.remove(path).unwrap();
        let number = removed.inode.number;
        match node {
            Node::File(id) if self.model.names_of(id) == 0 => {
                assert_eq!(removed.inode.links, 0);
                // Half the files stay open a while.
                if self.random.below(2) == 0 {
                    self.model.open.push((number, id));
                } else {
                    self.filesystem.release(number, self.context()).unwrap();
                    self.model.data.remove(&id);
                }
            }
            Node::File(id) => {
                assert_eq!(usize::from(removed.inode.links), self.model.names_of(id));
                // Still linked: release does nothing.
                self.filesystem.release(number, self.context()).unwrap();
            }
            _ => {
                assert_eq!(removed.inode.links, 0);
                self.filesystem.release(number, self.context()).unwrap();
            }
        }
    }

    fn remove_directory(&mut self) {
        let candidates: Vec<String> = self
            .model
            .directories()
            .into_iter()
            .filter(|path| !path.is_empty() && path != "lost+found")
            .collect();
        // Most directories have something in them, which is refused. So half of the time one of
        // the empty ones, if there are any.
        let empty: Vec<String> = candidates
            .iter()
            .filter(|path| self.model.children(path).is_empty())
            .cloned()
            .collect();
        let choose_empty = self.random.below(2) == 0 && !empty.is_empty();
        let candidates = if choose_empty { empty } else { candidates };
        let Some(path) = self.random.pick(&candidates) else {
            return;
        };
        let parent = self.number(parent_of(&path).unwrap());
        let result = self
            .filesystem
            .rmdir(parent, name_of(&path).as_bytes(), self.context());
        if !self.model.children(&path).is_empty() {
            assert_eq!(result.map(|_| ()), Err(Error::NotEmpty), "rmdir {path}");
            return;
        }
        let removed = result.unwrap_or_else(|error| panic!("rmdir {path}: {error}"));
        assert_eq!(removed.inode.links, 0);
        self.did("rmdir");
        self.filesystem
            .release(removed.inode.number, self.context())
            .unwrap();
        self.model.tree.remove(&path);
    }

    fn rename(&mut self) {
        let candidates: Vec<String> = self
            .model
            .tree
            .keys()
            .filter(|path| !path.is_empty() && *path != "lost+found")
            .cloned()
            .collect();
        let Some(old) = self.random.pick(&candidates) else {
            return;
        };
        // Often onto an existing name, to replace it.
        let new = if self.random.below(3) == 0 {
            self.random.pick(&candidates).unwrap()
        } else {
            self.new_path()
        };
        let expected = self.model_rename_check(&old, &new);
        let old_parent = self.number(parent_of(&old).unwrap());
        let new_parent = self.number(parent_of(&new).unwrap());
        let result = self.filesystem.rename(
            old_parent,
            name_of(&old).as_bytes(),
            new_parent,
            name_of(&new).as_bytes(),
            self.context(),
        );
        match expected {
            Err(error) => {
                assert_eq!(result.map(|_| ()), Err(error), "rename {old} → {new}");
            }
            Ok(false) => {
                let renamed = result.unwrap();
                assert!(renamed.replaced.is_none());
            }
            Ok(true) => {
                self.did("rename");
                let renamed =
                    result.unwrap_or_else(|error| panic!("rename {old} → {new}: {error}"));
                let replaced = self.model.tree.remove(&new);
                match (replaced, renamed.replaced) {
                    (None, None) => {}
                    (Some(Node::File(id)), Some(inode)) => {
                        assert_eq!(usize::from(inode.links), self.model.names_of(id));
                        if inode.links == 0 {
                            self.model.data.remove(&id);
                        }
                        self.filesystem
                            .release(inode.number, self.context())
                            .unwrap();
                    }
                    (Some(_), Some(inode)) => {
                        assert_eq!(inode.links, 0);
                        self.filesystem
                            .release(inode.number, self.context())
                            .unwrap();
                    }
                    (model, crate_view) => panic!("rename {old} → {new}: {model:?} {crate_view:?}"),
                }
                // The name and everything below it move.
                let moved: Vec<(String, Node)> = self
                    .model
                    .tree
                    .iter()
                    .filter(|(path, _)| **path == old || path.starts_with(&format!("{old}/")))
                    .map(|(path, node)| (path.clone(), node.clone()))
                    .collect();
                for (path, node) in moved {
                    self.model.tree.remove(&path);
                    let renamed = format!("{new}{}", &path[old.len()..]);
                    self.model.tree.insert(renamed, node);
                }
            }
        }
    }

    /// What rename must do, in the crate's order of checks: `Ok(true)` it moves, `Ok(false)`
    /// nothing happens, or the error.
    fn model_rename_check(&self, old: &str, new: &str) -> Result<bool, Error> {
        let source = &self.model.tree[old];
        if old == new {
            return Ok(false);
        }
        if let Some(target) = self.model.tree.get(new) {
            if let (Node::File(a), Node::File(b)) = (source, target)
                && a == b
            {
                return Ok(false);
            }
            match (*source == Node::Directory, *target == Node::Directory) {
                (true, false) => return Err(Error::NotDirectory),
                (false, true) => return Err(Error::IsDirectory),
                (true, true) if !self.model.children(new).is_empty() => {
                    return Err(Error::NotEmpty);
                }
                _ => {}
            }
        }
        if *source == Node::Directory
            && parent_of(old) != parent_of(new)
            && new.starts_with(&format!("{old}/"))
        {
            return Err(Error::BadName);
        }
        Ok(true)
    }

    /// Writes to or truncates a file that has no name left but is open.
    fn change_open_file(&mut self) {
        let Some((number, id)) = self.random.pick(&self.model.open) else {
            return;
        };
        let block = u64::from(self.variant.block_size);
        if self.random.below(3) == 0 {
            let size = self.random.below(5 * block);
            self.filesystem
                .truncate(number, size, self.context())
                .unwrap();
            self.model
                .data
                .get_mut(&id)
                .unwrap()
                .resize(size as usize, 0);
        } else {
            let offset = self.random.below(6 * block);
            let length = self.random.below(3 * block) as usize;
            let data = self.random.bytes(length);
            if !self.room_for(offset + data.len() as u64) {
                return;
            }
            self.filesystem
                .write(number, offset, &data, self.context())
                .unwrap();
            model_write(self.model.data.get_mut(&id).unwrap(), offset, &data);
        }
        let inode = self.read_any(number);
        assert_eq!(inode.links, 0);
        self.did("change an open file");
        assert_eq!(inode.size, self.model.data[&id].len() as u64);
    }

    fn release_open_file(&mut self) {
        if self.model.open.is_empty() {
            return;
        }
        let index = self.random.below(self.model.open.len() as u64) as usize;
        let (number, id) = self.model.open.remove(index);
        self.filesystem.release(number, self.context()).unwrap();
        self.model.data.remove(&id);
        self.did("release an open file");
    }

    /// Adds to or removes from `many/`, which mke2fs and e2fsck indexed: an addition drops
    /// the index, a removal keeps it.
    fn change_indexed_directory(&mut self) {
        if !self.model.tree.contains_key("many") {
            return;
        }
        self.did("change an indexed directory");
        let children = self.model.children("many");
        if self.random.below(2) == 0
            && let Some(path) = self.random.pick(&children)
            && matches!(self.model.tree[&path], Node::File(_))
        {
            let directory = self.read_any(self.number("many"));
            let indexed = directory.has_index();
            self.unlink(&path);
            assert_eq!(self.read_any(self.number("many")).has_index(), indexed);
            if indexed {
                let directory = self.read_any(self.number("many"));
                for other in self.model.children("many").iter().take(20) {
                    let found = self
                        .filesystem
                        .lookup_with_index(&directory, name_of(other).as_bytes())
                        .unwrap();
                    assert_eq!(found, Some(self.number(other)), "{other} through the index");
                }
                let gone = self
                    .filesystem
                    .lookup_with_index(&directory, name_of(&path).as_bytes())
                    .unwrap();
                assert_eq!(gone, None);
            }
        } else {
            let path = format!("many/added-{}", self.step);
            let result = self.create(&path, FileType::Regular, b"");
            assert!(self.expect_create(&path, result.map(|_| ())));
            let id = self.model.next_id;
            self.model.next_id += 1;
            self.model.data.insert(id, Vec::new());
            self.model.tree.insert(path, Node::File(id));
            assert!(!self.read_any(self.number("many")).has_index());
        }
    }

    /// Whether the filesystem has room for a file to grow to `end` bytes, with a margin
    /// (the tests never mean to run out of space).
    fn room_for(&self, end: u64) -> bool {
        let statfs = self.filesystem.statfs();
        let needed = end / u64::from(statfs.block_size) + 64;
        statfs.available_blocks > needed * 2 && statfs.available_blocks > statfs.blocks / 4
    }

    fn size_of(&self, path: &str) -> u64 {
        match self.model.tree[path] {
            Node::File(id) => self.model.data[&id].len() as u64,
            _ => 0,
        }
    }

    /// The inode number of `path`, through the crate's lookups.
    fn number(&self, path: &str) -> u32 {
        let mut current = self.filesystem.root().unwrap();
        if path.is_empty() {
            return current.number;
        }
        for name in path.split('/') {
            let number = self
                .filesystem
                .lookup(&current, name.as_bytes())
                .unwrap()
                .unwrap_or_else(|| panic!("{path}: no {name}"));
            current = self.read_any(number);
        }
        current.number
    }

    /// Inode `number`, which may have no links left (an open file).
    fn read_any(&self, number: u32) -> Inode {
        self.filesystem
            .read_inode_for_change(number)
            .unwrap_or_else(|error| panic!("inode {number}: {error}"))
    }

    fn compare_file(&self, number: u32, id: usize, path: &str) {
        let inode = self.read_any(number);
        let expected = &self.model.data[&id];
        assert_eq!(inode.size, expected.len() as u64, "{path}");
        let mut content = vec![0; expected.len()];
        let read = self.filesystem.read(&inode, 0, &mut content).unwrap();
        assert_eq!(read, expected.len(), "{path}");
        assert!(content == *expected, "{path}: contents differ");
        // The blocks it has: at least its data, at most data and map with some room.
        let block = u64::from(self.variant.block_size);
        let sectors_per_block = block / 512;
        assert_eq!(inode.sectors % sectors_per_block, 0, "{path}");
    }

    /// The crate's whole tree must be the model's, and e2fsck must be happy.
    fn check(&mut self) {
        let mut seen = BTreeMap::new();
        let root = self.filesystem.root().unwrap();
        self.walk(&root, root.number, String::new(), &mut seen);
        let expected: BTreeSet<&String> = self.model.tree.keys().collect();
        let found: BTreeSet<&String> = seen.keys().collect();
        assert_eq!(found, expected, "step {}: names differ", self.step);
        // Link counts: a file has one per name, a directory 2 and one per subdirectory.
        for (path, number) in &seen {
            let inode = self.read_any(*number);
            match &self.model.tree[path] {
                Node::File(id) => {
                    assert_eq!(usize::from(inode.links), self.model.names_of(*id), "{path}");
                    self.compare_file(*number, *id, path);
                }
                Node::Directory => {
                    let subdirectories = self
                        .model
                        .children(path)
                        .iter()
                        .filter(|child| self.model.tree[*child] == Node::Directory)
                        .count();
                    assert_eq!(usize::from(inode.links), 2 + subdirectories, "{path}");
                }
                Node::Symlink(target) => {
                    assert_eq!(
                        self.filesystem.read_link(&inode).unwrap(),
                        *target,
                        "{path}"
                    );
                    assert_eq!(inode.links, 1);
                }
                Node::Special(kind, device) => {
                    assert_eq!(inode.file_type, *kind, "{path}");
                    assert_eq!(inode.device, *device, "{path}");
                }
            }
        }
        for (number, id) in &self.model.open {
            self.compare_file(*number, *id, "(open file)");
        }
        self.filesystem.sync(time(self.step)).unwrap();
        // An open file with no name is an inode in use with no links, which e2fsck takes
        // for a deletion gone wrong (as on Linux without a journal, where there is no
        // orphan list): the check waits until no such file is open.
        if self.model.open.is_empty() {
            e2fsck(
                &self.image,
                &format!("{} step {}", self.variant.name, self.step),
            );
        }
    }

    fn walk(&self, directory: &Inode, parent: u32, path: String, seen: &mut BTreeMap<String, u32>) {
        let mut entries = Vec::new();
        self.filesystem
            .read_dir(directory, 0, |entry| {
                entries.push((entry.name.to_vec(), entry.inode, entry.file_type));
                true
            })
            .unwrap();
        seen.insert(path.clone(), directory.number);
        for (name, number, kind) in entries {
            if name == b"." {
                assert_eq!(number, directory.number);
                continue;
            }
            if name == b".." {
                assert_eq!(number, parent, "\"..\" of {path}");
                continue;
            }
            let child = join(&path, std::str::from_utf8(&name).unwrap());
            let inode = self.filesystem.read_inode(number).unwrap();
            assert_eq!(kind, Some(inode.file_type), "{child}");
            assert_eq!(
                self.filesystem.lookup(directory, &name).unwrap(),
                Some(number)
            );
            if inode.is_directory() {
                self.walk(&inode, directory.number, child, seen);
            } else {
                seen.insert(child, number);
            }
        }
    }

    /// Ends writing cleanly; the filesystem must be clean for e2fsck, read the same after
    /// reopening, and `debugfs rdump` must give back the model.
    fn finish(mut self) {
        let end = time(self.step + 1);
        self.filesystem.finish_writes(end).unwrap();
        assert!(!self.filesystem.is_writable());
        if let Some(path) = self.model.files().first() {
            let number = self.number(path);
            assert_eq!(
                self.filesystem
                    .write(number, 0, b"x", self.context())
                    .map(|_| ()),
                Err(Error::ReadOnly("writes are not enabled"))
            );
        }
        e2fsck(&self.image, &format!("{} finished", self.variant.name));
        let output = run(Command::new("dumpe2fs").arg("-h").arg(&self.image), &[0]);
        assert!(
            output
                .lines()
                .any(|line| line.starts_with("Filesystem state:") && line.ends_with(" clean")),
            "not clean: {output}"
        );

        // A fresh look from the disk.
        self.filesystem = open(&self.image);
        self.check_without_fsck();

        let dump = self.work.join("dump");
        if dump.exists() {
            fs::remove_dir_all(&dump).unwrap();
        }
        fs::create_dir(&dump).unwrap();
        // lost+found belongs to root (mke2fs makes it), which rdump cannot give it to; the
        // steps leave it empty, and the crate's own walk checks it.
        let commands: String = self
            .model
            .children("")
            .iter()
            .filter(|name| *name != "lost+found")
            .map(|name| format!("rdump \"/{name}\" {}\n", dump.display()))
            .collect();
        debugfs_read(&self.work, &self.image, &commands);
        self.compare_dump(&dump);
    }

    fn check_without_fsck(&self) {
        let mut seen = BTreeMap::new();
        let root = self.filesystem.root().unwrap();
        self.walk(&root, root.number, String::new(), &mut seen);
        let found: BTreeSet<&String> = seen.keys().collect();
        let expected: BTreeSet<&String> = self.model.tree.keys().collect();
        assert_eq!(found, expected);
        for (path, number) in &seen {
            if let Node::File(id) = self.model.tree[path] {
                self.compare_file(*number, id, path);
            }
        }
    }

    /// What debugfs wrote out must be the model (files, directories, symlinks; it leaves
    /// out device nodes, FIFOs and sockets).
    fn compare_dump(&self, dump: &Path) {
        for (path, node) in &self.model.tree {
            if path.is_empty() || path == "lost+found" {
                continue;
            }
            let on_host = dump.join(path);
            match node {
                Node::File(id) => {
                    let content =
                        fs::read(&on_host).unwrap_or_else(|error| panic!("{path}: {error}"));
                    assert!(
                        content == self.model.data[id],
                        "{path}: debugfs reads other data"
                    );
                }
                Node::Directory => assert!(on_host.is_dir(), "{path}"),
                Node::Symlink(target) => {
                    let found = fs::read_link(&on_host).unwrap();
                    assert_eq!(found.as_os_str().as_bytes(), target.as_slice(), "{path}");
                }
                Node::Special(..) => {}
            }
        }
    }
}

/// `data` written at `offset` of `content`, with zeros in any gap.
fn model_write(content: &mut Vec<u8>, offset: u64, data: &[u8]) {
    let end = offset as usize + data.len();
    if content.len() < end {
        content.resize(end, 0);
    }
    content[offset as usize..end].copy_from_slice(data);
}

/// Fills the model from the filesystem as mke2fs made it.
fn load_model(filesystem: &Filesystem<Disk>, model: &mut Model) {
    let mut ids: BTreeMap<u32, usize> = BTreeMap::new();
    let root = filesystem.root().unwrap();
    model.tree.insert(String::new(), Node::Directory);
    load_directory(filesystem, &root, "", model, &mut ids);
}

fn load_directory(
    filesystem: &Filesystem<Disk>,
    directory: &Inode,
    path: &str,
    model: &mut Model,
    ids: &mut BTreeMap<u32, usize>,
) {
    let mut entries = Vec::new();
    filesystem
        .read_dir(directory, 0, |entry| {
            if entry.name != b"." && entry.name != b".." {
                entries.push((String::from_utf8(entry.name.to_vec()).unwrap(), entry.inode));
            }
            true
        })
        .unwrap();
    for (name, number) in entries {
        let child = join(path, &name);
        let inode = filesystem.read_inode(number).unwrap();
        let node = match inode.file_type {
            FileType::Directory => {
                model.tree.insert(child.clone(), Node::Directory);
                load_directory(filesystem, &inode, &child, model, ids);
                continue;
            }
            FileType::Regular => {
                let id = *ids.entry(number).or_insert_with(|| {
                    let id = model.next_id;
                    model.next_id += 1;
                    let mut content = vec![0; inode.size as usize];
                    filesystem.read(&inode, 0, &mut content).unwrap();
                    model.data.insert(id, content);
                    id
                });
                Node::File(id)
            }
            FileType::Symlink => Node::Symlink(filesystem.read_link(&inode).unwrap()),
            kind => Node::Special(kind, inode.device),
        };
        model.tree.insert(child, node);
    }
}

fn time(step: usize) -> Time {
    Time {
        seconds: 1_700_000_000 + step as i64,
        nanoseconds: (step as u32 * 7919) % 1_000_000_000,
    }
}

fn open(image: &Path) -> Filesystem<Disk> {
    let file = File::options().read(true).write(true).open(image).unwrap();
    let size = file.metadata().unwrap().len();
    Filesystem::open(Disk { file, size }).unwrap()
}

/// Makes the starting files, the filesystem from them, and checks it.
fn build(variant: &Variant) -> (PathBuf, PathBuf) {
    let work = work_root().join(format!("writes-{}", variant.name));
    if work.exists() {
        fs::remove_dir_all(&work).unwrap();
    }
    let source = work.join("files");
    fs::create_dir_all(source.join("dir/nested")).unwrap();
    fs::write(source.join("hello.txt"), "Hello, ext4!\n").unwrap();
    fs::write(source.join("empty"), "").unwrap();
    let medium: Vec<u8> = (0..300_000u32)
        .map(|index| (index * 7 + index / 251) as u8)
        .collect();
    fs::write(source.join("medium.bin"), medium).unwrap();
    fs::write(source.join("dir/nested/deep.txt"), "deep\n").unwrap();
    std::os::unix::fs::symlink("hello.txt", source.join("link-fast")).unwrap();
    std::os::unix::fs::symlink(format!("dir/{}", "x".repeat(140)), source.join("link-slow"))
        .unwrap();
    fs::create_dir(source.join("many")).unwrap();
    for index in 0..MANY {
        fs::write(source.join("many").join(format!("file-{index:05}")), "").unwrap();
    }

    let stanza = format!(
        "\t\tinode_size = {}\n\t\thash_alg = half_md4\n",
        variant.inode_size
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
    let lazy = u8::from(variant.lazy);
    let extended = format!("lazy_itable_init={lazy},lazy_journal_init=0");
    run(
        e2fsprogs("mke2fs")
            .env("MKE2FS_CONFIG", &config_path)
            .args(["-q", "-F", "-t", "ext4"])
            .args(["-b", &variant.block_size.to_string()])
            .args(["-I", &variant.inode_size.to_string()])
            .args(["-N", &variant.inodes.to_string()])
            .args(["-O", variant.features, "-E", &extended, "-U", UUID])
            .arg("-d")
            .arg(&source)
            .arg(&image),
        &[0],
    );
    let mut commands = String::from("mknod chr c 1 3\n");
    if variant.features.contains("ext_attr") {
        // A value too large for the inode: it goes to a block, which release frees.
        let big = work.join("big-value");
        fs::write(
            &big,
            vec![b'v'; (variant.block_size as usize / 2).min(2000)],
        )
        .unwrap();
        commands.push_str(&format!(
            "ea_set -f {} /hello.txt user.big\n",
            big.display()
        ));
    }
    debugfs_write(&work, &image, &commands);
    // Index every directory larger than a block (exit status 1: it changed something).
    run(
        e2fsprogs("e2fsck").args(["-f", "-y", "-D"]).arg(&image),
        &[0, 1],
    );
    e2fsck(&image, "as made");
    (work, image)
}

fn e2fsck(image: &Path, when: &str) {
    let output = e2fsprogs("e2fsck")
        .args(["-f", "-n"])
        .arg(image)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "e2fsck after {when}: {}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Runs debugfs commands that change the image; a failed command is reported only on the
/// error output (debugfs echoes the commands there too, as lines starting "debugfs ").
fn debugfs_write(work: &Path, image: &Path, commands: &str) {
    debugfs(work, image, commands, true);
}

fn debugfs_read(work: &Path, image: &Path, commands: &str) {
    debugfs(work, image, commands, false);
}

fn debugfs(work: &Path, image: &Path, commands: &str, write: bool) {
    let script = work.join("commands.debugfs");
    fs::write(&script, commands).unwrap();
    let mut command = e2fsprogs("debugfs");
    if write {
        command.arg("-w");
    }
    let output = command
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

/// A small filesystem for the targeted tests: `megabytes`, 1 KiB blocks, `features`.
fn small_image(name: &str, features: &str, megabytes: u64, inodes: u32) -> (PathBuf, PathBuf) {
    let work = work_root().join(format!("writes-{name}"));
    if work.exists() {
        fs::remove_dir_all(&work).unwrap();
    }
    fs::create_dir_all(&work).unwrap();
    let config_path = work.join("mke2fs.conf");
    let stanza = "\t\tinode_size = 256\n\t\thash_alg = half_md4\n";
    let config: String = ["ext2", "ext3", "ext4", "small", "floppy", "default"]
        .iter()
        .map(|kind| format!("\t{kind} = {{\n{stanza}\t}}\n"))
        .collect();
    fs::write(&config_path, format!("[fs_types]\n{config}")).unwrap();
    let image = work.join("image");
    File::create(&image)
        .unwrap()
        .set_len(megabytes << 20)
        .unwrap();
    run(
        e2fsprogs("mke2fs")
            .env("MKE2FS_CONFIG", &config_path)
            .args([
                "-q",
                "-F",
                "-t",
                "ext4",
                "-b",
                "1024",
                "-N",
                &inodes.to_string(),
            ])
            .args(["-O", features, "-E", "lazy_itable_init=1", "-U", UUID])
            .arg(&image),
        &[0],
    );
    e2fsck(&image, "as made");
    (work, image)
}

const EXT2_FEATURES: &str = "none,ext_attr,resize_inode,dir_index,filetype,sparse_super,large_file";
const EXT4_FEATURES: &str = "none,ext_attr,dir_index,filetype,extent,flex_bg,sparse_super,\
large_file,huge_file,dir_nlink,extra_isize,metadata_csum";

fn context(step: usize) -> Context {
    Context {
        now: time(step),
        privileged: true,
    }
}

fn new_file(kind: FileType) -> NewInode {
    let metadata = fs::metadata(work_root()).unwrap();
    NewInode {
        file_type: kind,
        permissions: 0o644,
        uid: metadata.uid(),
        gid: metadata.gid(),
        device: 0,
    }
}

fn read_all(filesystem: &Filesystem<Disk>, number: u32) -> Vec<u8> {
    let inode = filesystem.read_inode_for_change(number).unwrap();
    let mut content = vec![0; inode.size as usize];
    assert_eq!(
        filesystem.read(&inode, 0, &mut content).unwrap(),
        content.len()
    );
    content
}

/// The deepest level of a file's extent tree, as debugfs sees it: its lines start with
/// "level/ deepest", as " 0/ 2".
fn extent_depth(image: &Path, path: &str) -> Option<u32> {
    let output = run(
        e2fsprogs("debugfs")
            .arg("-R")
            .arg(format!("ex {path}"))
            .arg(image),
        &[0],
    );
    let line = output.lines().find(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|field| field.ends_with('/') && field.len() > 1)
    })?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// One block in every other: an extent per block, enough for two levels of index nodes
/// with 1 KiB blocks; then unwritten extents split in three, then the tree cut back down
/// leaf by leaf, with e2fsck after each change.
#[test]
fn deep_extent_trees() {
    let (_work, image) = small_image("deep-extents", EXT4_FEATURES, 16, 1024);
    let mut filesystem = open(&image);
    filesystem.enable_writes(time(0)).unwrap();
    let root = filesystem.root().unwrap().number;
    let file = filesystem
        .create(
            root,
            b"fragmented",
            new_file(FileType::Regular),
            b"",
            context(1),
        )
        .unwrap()
        .inode
        .number;
    let block = 1024u64;
    let mut model = Vec::new();
    // Back to front, so every extent goes in at the front of a leaf and the keys above it
    // change; then the gaps between, so neighbours join.
    let count = 1200u64;
    for index in (0..count).rev() {
        let data = vec![(index % 251) as u8 + 1; block as usize];
        filesystem
            .write(file, 2 * index * block, &data, context(2))
            .unwrap();
        model_write(&mut model, 2 * index * block, &data);
    }
    filesystem.sync(time(2)).unwrap();
    e2fsck(&image, "1200 extents");
    assert_eq!(read_all(&filesystem, file), model);
    assert_eq!(extent_depth(&image, "/fragmented"), Some(2));

    // Reserved blocks in the holes, written back in the middle of each: unwritten,
    // written, unwritten.
    for index in (0..count).step_by(7) {
        let hole = (2 * index + 1) * block;
        filesystem.reserve(file, hole, block, context(3)).unwrap();
        filesystem
            .write_data(file, hole + 100, &[0xee; 200], context(3))
            .unwrap();
        model_write(&mut model, hole + 100, &[0xee; 200]);
    }
    let end = model.len() as u64;
    filesystem
        .reserve(file, end, 40 * block, context(4))
        .unwrap();
    model.resize((end + 40 * block) as usize, 0);
    filesystem
        .write_data(file, end + 10 * block, &[0x55; 3000], context(4))
        .unwrap();
    model_write(&mut model, end + 10 * block, &[0x55; 3000]);
    filesystem.sync(time(4)).unwrap();
    e2fsck(&image, "unwritten extents split");
    assert_eq!(read_all(&filesystem, file), model);

    // Joined back: writing the holes between makes runs that merge.
    for index in 0..200u64 {
        let data = vec![0x77; block as usize];
        filesystem
            .write(file, (2 * index + 1) * block, &data, context(5))
            .unwrap();
        model_write(&mut model, (2 * index + 1) * block, &data);
    }
    filesystem.sync(time(5)).unwrap();
    e2fsck(&image, "holes filled");
    assert_eq!(read_all(&filesystem, file), model);

    let mut size = model.len() as u64;
    while size > 0 {
        size = size.saturating_sub(97 * block + 13);
        filesystem.truncate(file, size, context(6)).unwrap();
        model.truncate(size as usize);
        filesystem.sync(time(6)).unwrap();
        e2fsck(&image, &format!("truncated to {size}"));
        assert_eq!(read_all(&filesystem, file), model);
    }
    let inode = filesystem.read_inode(file).unwrap();
    assert_eq!(inode.sectors, 0, "an empty file keeps no blocks");
    assert_eq!(extent_depth(&image, "/fragmented"), None);
    filesystem.finish_writes(time(7)).unwrap();
    e2fsck(&image, "finished");
}

/// Blocks on both sides of each boundary of a block map (direct, single, double and
/// triple indirect), then cut back across each boundary.
#[test]
fn block_maps_to_triple_indirect() {
    let (_work, image) = small_image("block-maps", EXT2_FEATURES, 16, 1024);
    let mut filesystem = open(&image);
    filesystem.enable_writes(time(0)).unwrap();
    let root = filesystem.root().unwrap().number;
    let file = filesystem
        .create(
            root,
            b"sparse",
            new_file(FileType::Regular),
            b"",
            context(1),
        )
        .unwrap()
        .inode
        .number;
    let block = 1024u64;
    let per_block = block / 4;
    let single = 12;
    let double = single + per_block;
    let triple = double + per_block * per_block;
    let mut model = Vec::new();
    let logicals = [
        0,
        single - 1,
        single,
        double - 1,
        double,
        triple - 1,
        triple,
        triple + per_block * per_block + 3,
    ];
    for (step, logical) in logicals.iter().enumerate() {
        let data = vec![step as u8 + 1; block as usize + 10];
        filesystem
            .write(file, logical * block, &data, context(2))
            .unwrap();
        model_write(&mut model, logical * block, &data);
        filesystem.sync(time(2)).unwrap();
        e2fsck(&image, &format!("block {logical}"));
    }
    // Reads past what was written are zeros; compare a window around each block.
    let inode = filesystem.read_inode(file).unwrap();
    assert_eq!(inode.size, model.len() as u64);
    for logical in logicals {
        let start = (logical * block).saturating_sub(block) as usize;
        let end = (start + 4 * block as usize).min(model.len());
        let mut window = vec![0; end - start];
        filesystem.read(&inode, start as u64, &mut window).unwrap();
        assert!(window == model[start..end], "around block {logical}");
    }
    // A write past what block maps reach is refused, and changes nothing.
    let limit = filesystem.max_file_size(&inode);
    assert_eq!(
        filesystem.write(file, limit, b"x", context(3)).map(|_| ()),
        Err(Error::FileTooLarge)
    );
    for logical in logicals.iter().rev() {
        let size = logical * block + 1;
        filesystem.truncate(file, size, context(4)).unwrap();
        model.truncate(size as usize);
        filesystem.sync(time(4)).unwrap();
        e2fsck(&image, &format!("cut to block {logical}"));
        let inode = filesystem.read_inode(file).unwrap();
        let tail = model.len().saturating_sub(3000);
        let mut window = vec![0; model.len() - tail];
        filesystem.read(&inode, tail as u64, &mut window).unwrap();
        assert!(window == model[tail..]);
    }
    filesystem.truncate(file, 0, context(5)).unwrap();
    assert_eq!(filesystem.read_inode(file).unwrap().sectors, 0);
    filesystem.finish_writes(time(6)).unwrap();
    e2fsck(&image, "finished");
}

/// Writes until the space runs out: first for a user (who must leave root's share and
/// the metadata reserve), then for root; then creates files until the inodes run out.
/// Everything removed, the counts are back where they started.
#[test]
fn running_out_of_space() {
    for (name, features) in [("full-ext2", EXT2_FEATURES), ("full-ext4", EXT4_FEATURES)] {
        let (_work, image) = small_image(name, features, 4, 128);
        let mut filesystem = open(&image);
        filesystem.enable_writes(time(0)).unwrap();
        let start = filesystem.statfs();
        let root = filesystem.root().unwrap().number;
        let user = Context {
            now: time(1),
            privileged: false,
        };
        let file = filesystem
            .create(root, b"big", new_file(FileType::Regular), b"", user)
            .unwrap()
            .inode
            .number;
        let chunk = vec![0xab; 64 * 1024];
        let mut size = 0u64;
        loop {
            match filesystem.write(file, size, &chunk, user) {
                Ok((inode, count)) => {
                    assert!(count > 0 && count <= chunk.len());
                    size = inode.size;
                }
                Err(Error::NoSpace) => break,
                Err(error) => panic!("{name}: {error}"),
            }
        }
        let after_user = filesystem.statfs();
        assert!(
            after_user.available_blocks == 0 || after_user.available_blocks < 70,
            "{name}: {after_user:?}"
        );
        filesystem.sync(time(1)).unwrap();
        e2fsck(&image, &format!("{name}: full for a user"));
        // The size covers what got written before the space ran out.
        let content = read_all(&filesystem, file);
        assert!(content.iter().all(|byte| *byte == 0xab), "{name}");
        size = content.len() as u64;

        let root_context = context(2);
        loop {
            match filesystem.write(file, size, &chunk[..4096], root_context) {
                Ok((inode, count)) => {
                    assert!(count > 0 && count <= 4096);
                    size = inode.size;
                }
                Err(Error::NoSpace) => break,
                Err(error) => panic!("{name}: {error}"),
            }
        }
        assert!(size > after_user.blocks.min(1), "{name}");
        filesystem.sync(time(2)).unwrap();
        e2fsck(&image, &format!("{name}: full for root"));
        assert!(read_all(&filesystem, file).iter().all(|byte| *byte == 0xab));

        // Room for inodes again, then no inodes.
        filesystem.truncate(file, 0, root_context).unwrap();
        let mut made = Vec::new();
        loop {
            let entry = format!("f{}", made.len());
            match filesystem.create(
                root,
                entry.as_bytes(),
                new_file(FileType::Regular),
                b"",
                root_context,
            ) {
                Ok(_) => made.push(entry),
                Err(Error::NoSpace) => break,
                Err(error) => panic!("{name}: {error}"),
            }
        }
        assert_eq!(filesystem.statfs().free_files, 0, "{name}");
        filesystem.sync(time(3)).unwrap();
        e2fsck(&image, &format!("{name}: no inodes left"));
        for entry in &made {
            let removed = filesystem
                .unlink(root, entry.as_bytes(), root_context)
                .unwrap();
            filesystem
                .release(removed.inode.number, root_context)
                .unwrap();
        }
        let removed = filesystem.unlink(root, b"big", root_context).unwrap();
        filesystem
            .release(removed.inode.number, root_context)
            .unwrap();
        let end = filesystem.statfs();
        assert_eq!(end.free_files, start.free_files, "{name}");
        // The root directory grew by the blocks the names needed; nothing else is kept.
        let grown = filesystem.root().unwrap().size / 1024 - 1;
        assert_eq!(end.free_blocks + grown, start.free_blocks, "{name}");
        filesystem.finish_writes(time(4)).unwrap();
        e2fsck(&image, &format!("{name}: emptied"));
    }
}

/// Two files sharing one xattr block (as Linux shares identical ones): releasing the
/// first lowers the block's count, releasing the second frees it.
#[test]
fn shared_xattr_blocks() {
    let (work, image) = small_image("shared-xattr", EXT2_FEATURES, 8, 256);
    let big = work.join("value");
    fs::write(&big, vec![b'v'; 600]).unwrap();
    debugfs_write(
        &work,
        &image,
        &format!(
            "write /dev/null a\nwrite /dev/null b\nea_set -f {} /a user.big\n",
            big.display()
        ),
    );
    let script = work.join("stat.debugfs");
    fs::write(&script, "stat /a\n").unwrap();
    let stat = run(
        e2fsprogs("debugfs").arg("-f").arg(&script).arg(&image),
        &[0],
    );
    let block: u64 = stat
        .split("File ACL: ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(block, 0);
    // b gets the same block: its pointer, its block count, and a reference count of 2
    // (byte 4 of the block header).
    debugfs_write(
        &work,
        &image,
        &format!("sif /b file_acl {block}\nsif /b blocks 2\nzap_block -o 4 -l 1 -p 2 {block}\n"),
    );
    e2fsck(&image, "shared");

    let mut filesystem = open(&image);
    filesystem.enable_writes(time(0)).unwrap();
    let root = filesystem.root().unwrap().number;
    let before = filesystem.statfs().free_blocks;
    let a = filesystem.unlink(root, b"a", context(1)).unwrap();
    filesystem.release(a.inode.number, context(1)).unwrap();
    filesystem.sync(time(1)).unwrap();
    e2fsck(&image, "first sharer gone");
    assert_eq!(
        filesystem.statfs().free_blocks,
        before,
        "the block is still used"
    );
    let b = filesystem.unlink(root, b"b", context(2)).unwrap();
    filesystem.release(b.inode.number, context(2)).unwrap();
    filesystem.sync(time(2)).unwrap();
    e2fsck(&image, "both gone");
    assert_eq!(
        filesystem.statfs().free_blocks,
        before + 1,
        "the block is free"
    );
    filesystem.finish_writes(time(3)).unwrap();
}

/// `chmod`, `chown` and `utimes`: what changes is kept, everything else stays.
#[test]
fn attributes_change() {
    let (_work, image) = small_image("attributes", EXT4_FEATURES, 8, 256);
    let mut filesystem = open(&image);
    filesystem.enable_writes(time(0)).unwrap();
    let root = filesystem.root().unwrap().number;
    let created = filesystem
        .create(root, b"file", new_file(FileType::Regular), b"", context(1))
        .unwrap()
        .inode;
    filesystem
        .write(created.number, 0, b"contents", context(2))
        .unwrap();
    let before = filesystem.read_inode(created.number).unwrap();
    let mut changed = before.clone();
    changed.permissions = 0o4751;
    changed.uid = 70_000;
    changed.gid = 80_000;
    changed.accessed = Time {
        seconds: 1_600_000_000,
        nanoseconds: 123_456_789,
    };
    changed.modified = Time {
        seconds: 1_500_000_000,
        nanoseconds: 5,
    };
    changed.changed = time(3);
    // Fields set_attributes does not take: they must not change.
    changed.size = 1;
    changed.links = 9;
    filesystem.set_attributes(&changed).unwrap();
    filesystem.sync(time(3)).unwrap();
    e2fsck(&image, "attributes changed");
    let after = open(&image).read_inode(created.number).unwrap();
    assert_eq!(after.permissions, 0o4751);
    assert_eq!((after.uid, after.gid), (70_000, 80_000));
    assert_eq!(after.accessed, changed.accessed);
    assert_eq!(after.modified, changed.modified);
    assert_eq!(after.changed, time(3));
    assert_eq!(after.size, before.size);
    assert_eq!(after.links, before.links);
    assert_eq!(read_all(&filesystem, created.number), b"contents");
    filesystem.finish_writes(time(4)).unwrap();
}

/// Writing is refused where Linux refuses it, the filesystem can still be read, and
/// nothing is written: a journal that needs recovery and a read-only compatible feature
/// Linux does not know are `Unsupported` (the kernel answers `EINVAL`, as Linux); the
/// `read-only` feature is `ReadOnly` (the kernel mounts such a filesystem read-only
/// instead, as Linux).
#[test]
fn writes_refused_as_on_linux() {
    type Expected = fn(&Error) -> bool;
    let cases: [(&str, &str, Expected); 3] = [
        ("refused-recovery", "needs_recovery", |error| {
            matches!(error, Error::Unsupported(_))
        }),
        // e2fsprogs names a bit it does not know by its number: bit 20 of the read-only
        // compatible features, which neither Linux nor e2fsprogs uses.
        ("refused-unknown", "FEATURE_R20", |error| {
            matches!(error, Error::Unsupported(_))
        }),
        ("refused-marked", "read-only", |error| {
            matches!(error, Error::ReadOnly(_))
        }),
    ];
    let features = format!("{EXT4_FEATURES},has_journal");
    for (name, feature, expected) in cases {
        let (work, image) = small_image(name, &features, 4, 128);
        debugfs_write(&work, &image, &format!("feature {feature}\n"));
        let before = fs::read(&image).unwrap();

        let mut filesystem = open(&image);
        let superblock = filesystem.superblock();
        assert_eq!(superblock.needs_recovery(), feature == "needs_recovery");
        assert_eq!(superblock.marked_read_only(), feature == "read-only");
        assert!(!superblock.writable_as_ext2_or_ext3());
        let root = filesystem.root().unwrap();
        assert!(
            filesystem.lookup(&root, b"lost+found").unwrap().is_some(),
            "{name}: cannot be read"
        );
        let refused = filesystem.enable_writes(time(1)).unwrap_err();
        assert!(expected(&refused), "{name}: enable_writes gave {refused:?}");
        assert!(!filesystem.is_writable(), "{name}: writable after all");
        assert!(matches!(
            filesystem.create(
                root.number,
                b"new",
                new_file(FileType::Regular),
                b"",
                Context {
                    now: time(2),
                    privileged: true,
                }
            ),
            Err(Error::ReadOnly(_))
        ));
        drop(filesystem);
        assert!(
            fs::read(&image).unwrap() == before,
            "{name}: the image changed"
        );
    }
}
