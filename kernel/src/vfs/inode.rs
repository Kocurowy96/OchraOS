// SPDX-License-Identifier: GPL-2.0-only

//! Inodes: what every filesystem implements.
//!
//! The VFS checks permissions and arguments before it calls these methods (the target of a
//! `create` does not exist, a directory given to `rmdir` is a directory, the caller may
//! write…), so a filesystem only stores and fetches. Each method is atomic for its
//! filesystem: two `create`s of one name never both succeed.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;

use ochra_frame::mm::frames::Frame;

use super::mode;
use super::{PageCache, Path};
use crate::errno::{EINVAL, ENOTDIR, EOPNOTSUPP, EPERM, Errno};
use crate::file::File;

/// A point in time: seconds and nanoseconds since 1970 (UTC).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp {
    pub seconds: u64,
    pub nanoseconds: u32,
}

impl Timestamp {
    pub fn now() -> Self {
        Self::from_nanoseconds(crate::time::realtime())
    }

    pub fn from_nanoseconds(nanoseconds: u64) -> Self {
        let second = crate::time::NANOSECONDS_PER_SECOND;
        Self {
            seconds: nanoseconds / second,
            nanoseconds: (nanoseconds % second) as u32,
        }
    }
}

/// What `stat` reports about an inode (`struct stat`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Metadata {
    /// Inode number (`st_ino`), unique within the filesystem.
    pub inode: u64,
    /// The filesystem's device number (`st_dev`).
    pub device: u64,
    /// Type and permission bits.
    pub mode: u32,
    pub user: u32,
    pub group: u32,
    pub links: u32,
    pub size: u64,
    /// How much room the contents take, in 512-byte units (`st_blocks`): less than the size
    /// when there are holes.
    pub blocks: u64,
    /// For a device node: the device's number.
    pub rdev: u64,
    pub accessed: Timestamp,
    pub modified: Timestamp,
    /// Last change of the inode itself (metadata or contents).
    pub changed: Timestamp,
    /// When the file was made, for filesystems that keep it (`statx`).
    pub created: Option<Timestamp>,
}

/// The block size that `st_blksize` suggests for reading and writing.
pub const BLOCK_SIZE: u32 = 4096;

impl Metadata {
    pub fn file_type(&self) -> u32 {
        self.mode & mode::TYPE
    }

    pub fn is_directory(&self) -> bool {
        self.file_type() == mode::DIRECTORY
    }

    pub fn is_regular(&self) -> bool {
        self.file_type() == mode::REGULAR
    }

    pub fn is_symlink(&self) -> bool {
        self.file_type() == mode::SYMLINK
    }

    /// `struct stat` on x86-64: 144 bytes.
    pub fn to_stat(self) -> [u8; 144] {
        let mut bytes = [0; 144];
        let mut put = |offset: usize, value: u64| {
            bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        };
        put(0, self.device);
        put(8, self.inode);
        put(16, u64::from(self.links));
        put(40, self.rdev);
        put(48, self.size);
        put(56, u64::from(BLOCK_SIZE));
        put(64, self.blocks);
        for (offset, time) in [
            (72, self.accessed),
            (88, self.modified),
            (104, self.changed),
        ] {
            put(offset, time.seconds);
            put(offset + 8, u64::from(time.nanoseconds));
        }
        bytes[24..28].copy_from_slice(&self.mode.to_le_bytes());
        bytes[28..32].copy_from_slice(&self.user.to_le_bytes());
        bytes[32..36].copy_from_slice(&self.group.to_le_bytes());
        bytes
    }

    /// The `d_type` of a directory entry for this type (`DT_*`: the type bits shifted down).
    pub fn directory_type(&self) -> u8 {
        (self.file_type() >> 12) as u8
    }
}

/// What a directory operation creates.
#[derive(Clone, Debug)]
pub enum NewNode {
    Regular,
    Directory,
    Symlink(String),
    /// A character device node with this device number.
    CharacterDevice(u64),
    /// A block device node with this device number.
    BlockDevice(u64),
    /// A named pipe (`crate::pipe`).
    Fifo,
    /// A socket's name. Nothing can be connected to it yet.
    Socket,
}

/// One entry from [`Inode::read_directory`].
#[derive(Clone, Debug)]
pub struct DirectoryEntry {
    /// Where a listing continues after this entry (`d_off`); greater than every earlier
    /// entry's and never 0, 1 or 2 (those are the start, `.` and `..`).
    pub cookie: u64,
    pub inode: u64,
    /// `DT_*` type.
    pub kind: u8,
    pub name: String,
}

/// A file, directory, link or device node of some filesystem.
pub trait Inode: Send + Sync {
    fn metadata(&self) -> Metadata;

    /// Changes the metadata (permissions, owner, times, size after a write…). The filesystem
    /// keeps the change; it may refuse fields it cannot store.
    fn set_metadata(&self, change: &mut dyn FnMut(&mut Metadata)) -> Result<(), Errno>;

    /// For downcasting between inodes of one filesystem (`rename`, `link`).
    fn as_any(&self) -> &dyn Any;

    /// The inode named `name` in this directory.
    fn lookup(&self, _name: &str) -> Result<Arc<dyn Inode>, Errno> {
        Err(ENOTDIR)
    }

    /// Whether the VFS may keep this directory's entries in its dentry cache. A filesystem
    /// whose entries come and go by themselves (a process in `/proc`, a pty in `/dev/pts`)
    /// says no, and every walk asks it again (Linux's `d_revalidate`).
    fn caches_lookups(&self) -> bool {
        true
    }

    /// Creates `name` in this directory, with the given mode bits (permissions; the type comes
    /// from `node`) and owner.
    fn create(
        &self,
        _name: &str,
        _node: NewNode,
        _permissions: u32,
        _owner: (u32, u32),
    ) -> Result<Arc<dyn Inode>, Errno> {
        Err(ENOTDIR)
    }

    /// Adds `name` in this directory for the existing (non-directory) `inode`.
    fn link(&self, _name: &str, _inode: &Arc<dyn Inode>) -> Result<(), Errno> {
        Err(EPERM)
    }

    /// Removes the entry `name` (not a directory) from this directory.
    fn unlink(&self, _name: &str) -> Result<(), Errno> {
        Err(ENOTDIR)
    }

    /// Removes the empty directory `name` (`ENOTEMPTY` otherwise).
    fn rmdir(&self, _name: &str) -> Result<(), Errno> {
        Err(ENOTDIR)
    }

    /// Moves `old` in this directory to `new` in `new_parent` (a directory of the same
    /// filesystem), replacing what is there (the VFS has checked that may be replaced).
    fn rename(&self, _old: &str, _new_parent: &Arc<dyn Inode>, _new: &str) -> Result<(), Errno> {
        Err(ENOTDIR)
    }

    /// The entries after the one with cookie `after` (0: from the start), without `.` and
    /// `..`, in cookie order; at most `limit` of them (at least 1), as the caller has no room
    /// for more. No entries mean the end of the directory.
    fn read_directory(&self, _after: u64, _limit: usize) -> Result<Vec<DirectoryEntry>, Errno> {
        Err(ENOTDIR)
    }

    /// A symbolic link's target.
    fn readlink(&self) -> Result<String, Errno> {
        Err(EINVAL)
    }

    /// For a link in procfs that leads to a file itself rather than to a name (such as
    /// `/proc/<pid>/fd/3`, whose file may have been removed, or never had a name): the file's
    /// place. A walk that follows the link goes on from there (Linux's `nd_jump_link`).
    fn follow(&self) -> Option<Result<Path, Errno>> {
        None
    }

    /// For filesystems that make their own open files (procfs): the file for an `open` of
    /// this inode at `path`. `None` (the default) lets the VFS open it as usual.
    fn open(&self, _path: &Path, _access_mode: u32) -> Option<Result<Arc<dyn File>, Errno>> {
        None
    }

    /// Swaps `old` in this directory with `new` in `new_parent` (`RENAME_EXCHANGE`): both
    /// exist, and may be of any kind. `EINVAL` from a filesystem that cannot.
    fn exchange(&self, _old: &str, _new_parent: &Arc<dyn Inode>, _new: &str) -> Result<(), Errno> {
        Err(EINVAL)
    }

    /// The first byte from `offset` (inside the file) on that is data, or with `hole`, that is
    /// in a hole; `size` counts as a hole. A filesystem that does not know says that all is
    /// data (Linux's `generic_file_llseek`).
    fn seek_data(&self, offset: u64, size: u64, hole: bool) -> Result<u64, Errno> {
        Ok(if hole { size } else { offset })
    }

    /// A regular file's cached pages.
    fn page_cache(&self) -> Option<&Arc<PageCache>> {
        None
    }

    /// Called before `length` bytes at `offset` go into the page cache, with the cache's
    /// write lock held. A filesystem on a disk gives the bytes disk blocks now, so running
    /// out of space is the write's error (`ENOSPC`), not a page that cannot be written back
    /// later (Linux's delayed allocation reserves the blocks the same way). Returns how many
    /// of the bytes may be written: fewer when the space or the largest file size runs out
    /// part way, and the write is then short.
    fn reserve(&self, _offset: u64, length: u64) -> Result<u64, Errno> {
        Ok(length)
    }

    /// Sets room aside for `length` bytes at `offset`, where there is none yet (`fallocate`),
    /// or fails with `ENOSPC`. The caller holds the page cache's write lock and sets the size.
    fn allocate(&self, _offset: u64, _length: u64) -> Result<(), Errno> {
        Err(EOPNOTSUPP)
    }

    /// Fills `frame` with page `index` of the file, for the page cache. Without a backing
    /// store (tmpfs), a page that is not cached is a hole: zeros.
    fn read_page(&self, _index: u64, frame: &mut Frame) -> Result<(), Errno> {
        frame.zero();
        Ok(())
    }

    /// Writes the file's dirty pages to the disk, without waiting for the disk's own cache as
    /// `fsync` does: to make them clean. A page that fails is kept for the next `fsync` to
    /// report. Nothing to do for a file in memory.
    fn write_back(&self) -> Result<(), Errno> {
        Ok(())
    }

    /// `fsync` of an open file or directory: writes its changes to the disk. A filesystem
    /// that does not support it gives `EINVAL`, as Linux does for one without an `fsync`
    /// operation (procfs); one that lives only in memory has nothing to do.
    fn sync(&self) -> Result<(), Errno> {
        Err(EINVAL)
    }
}
