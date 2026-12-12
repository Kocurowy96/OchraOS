// SPDX-License-Identifier: GPL-2.0-only

//! ext2, ext3 and ext4 on a block device, through the `ochra-ext4` crate (`docs/ext4.md`).
//! Read-only for now (P4a): every change is `EROFS`.
//!
//! The crate parses; this file connects it to the kernel. It reads through the disk's
//! block cache, keeps one [`Volume`] per mounted device (mounting it twice shares it, as
//! Linux shares the superblock), and one [`Ext4Inode`] per inode number that is in use, so
//! hard links to a file share its page cache.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;

use log::error;
use ochra_ext4::{Device, Error, FileType, Filesystem, Inode as DiskInode, Time};
use ochra_frame::mm::frames::Frame;
use ochra_frame::sync::IrqMutex;

use crate::block::Node;
use crate::errno::{
    EBADMSG, EEXIST, EFBIG, EINVAL, EIO, EISDIR, EMLINK, ENAMETOOLONG, ENOENT, ENOSPC, ENOTDIR,
    ENOTEMPTY, EROFS, ESTALE, EUCLEAN, Errno,
};
use crate::file;
use crate::vfs::{
    DirectoryEntry, Inode, InodeRef, Metadata, NewNode, PageCache, SuperBlock, Timestamp, mode,
};

/// Entries `read_directory` hands out per call: `getdents64` asks again for the rest, so a
/// huge directory is not listed whole for every call.
const ENTRIES_PER_CALL: usize = 1024;
/// The bytes `read_page` fills: one page of the page cache.
const PAGE: usize = 4096;

/// The device under a filesystem: a disk or partition, read through its disk's cache.
struct Disk {
    node: Arc<Node>,
    /// Its name in `/dev`, for the log.
    name: String,
}

impl Device for Disk {
    fn size(&self) -> u64 {
        self.node.device.size()
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.node
            .cache
            .read(self.node.start + offset, buffer)
            .map_err(|_| Error::Io)
    }

    /// A problem the crate worked around (a broken directory index): logged as Linux logs
    /// filesystem errors.
    fn report(&self, problem: &Error) {
        error!("ext4 ({}): {problem}, worked around", self.name);
    }
}

/// One mounted filesystem.
pub struct Volume {
    filesystem: Filesystem<Disk>,
    /// `st_dev` of its files: the block device's number.
    device: u64,
    /// The inodes in use, by number.
    inodes: IrqMutex<BTreeMap<u32, Weak<Ext4Inode>>>,
}

/// Every mounted volume, by device number.
static VOLUMES: IrqMutex<BTreeMap<u64, Weak<Volume>>> = IrqMutex::new(BTreeMap::new());

/// Mounts the filesystem on `node` (named `name` in `/dev`) as `kind` ("ext2", "ext3" or
/// "ext4"): returns its root directory and its superblock. A device already mounted gives
/// the same volume.
///
/// As Linux's ext4 driver, which also serves the two older types, it mounts as "ext2" or
/// "ext3" only a filesystem those could read; anything else only as "ext4" (`EINVAL`).
pub fn mount(
    node: Arc<Node>,
    name: &str,
    kind: &str,
) -> Result<(InodeRef, Arc<dyn SuperBlock>), Errno> {
    let device = file::device(u64::from(node.major), u64::from(node.minor));
    let existing = VOLUMES.lock().get(&device).and_then(Weak::upgrade);
    let volume = match existing {
        Some(volume) => volume,
        None => {
            let disk = Disk {
                node,
                name: String::from(name),
            };
            let filesystem = Filesystem::open(disk).map_err(|problem| errno(name, problem))?;
            if filesystem.superblock().needs_recovery() {
                log::warn!("ext4 ({name}): the journal needs recovery; reading as it is");
            }
            let volume = Arc::new(Volume {
                filesystem,
                device,
                inodes: IrqMutex::new(BTreeMap::new()),
            });
            let mut volumes = VOLUMES.lock();
            volumes.retain(|_, volume| volume.strong_count() > 0);
            volumes.insert(device, Arc::downgrade(&volume));
            volume
        }
    };
    let superblock = volume.filesystem.superblock();
    let fits = match kind {
        "ext2" => superblock.readable_as_ext2(),
        "ext3" => superblock.readable_as_ext3(),
        _ => true,
    };
    if !fits {
        log::info!("ext4 ({name}): cannot mount as {kind}: it has newer features");
        return Err(EINVAL);
    }
    let root: InodeRef = volume.inode(ochra_ext4::ROOT)?;
    Ok((root, volume))
}

impl Volume {
    /// Inode `number`: the one in use, or read from the disk.
    fn inode(self: &Arc<Self>, number: u32) -> Result<Arc<Ext4Inode>, Errno> {
        if let Some(inode) = self.inodes.lock().get(&number).and_then(Weak::upgrade) {
            return Ok(inode);
        }
        // Read without the lock (the disk may make us wait); if another task read the same
        // inode meanwhile, its copy wins.
        let disk = self
            .filesystem
            .read_inode(number)
            .map_err(|problem| self.errno(problem))?;
        let page_cache = (disk.file_type == FileType::Regular).then(PageCache::new);
        let fresh = Arc::new(Ext4Inode {
            volume: self.clone(),
            disk,
            page_cache,
        });
        let mut inodes = self.inodes.lock();
        if let Some(inode) = inodes.get(&number).and_then(Weak::upgrade) {
            return Ok(inode);
        }
        inodes.insert(number, Arc::downgrade(&fresh));
        Ok(fresh)
    }

    fn errno(&self, problem: Error) -> Errno {
        errno(&self.filesystem.device().name, problem)
    }
}

impl SuperBlock for Volume {
    /// Nothing is ever changed yet.
    fn sync(&self) -> Result<(), Errno> {
        Ok(())
    }
}

/// The errno Linux gives for `problem`; corruption is logged, as Linux logs it.
fn errno(name: &str, problem: Error) -> Errno {
    match problem {
        Error::NotExt4 | Error::Unsupported(_) => {
            log::info!("ext4 ({name}): cannot mount: {problem}");
            EINVAL
        }
        Error::Corrupted(_) => {
            error!("ext4 ({name}): {problem}");
            EUCLEAN
        }
        Error::BadChecksum(_) => {
            error!("ext4 ({name}): {problem}");
            EBADMSG
        }
        Error::Stale(_) => ESTALE,
        Error::Io => EIO,
        Error::ReadOnly(_) => EROFS,
        Error::NoSpace => ENOSPC,
        Error::Exists => EEXIST,
        Error::NotFound => ENOENT,
        Error::NotEmpty => ENOTEMPTY,
        Error::TooManyLinks => EMLINK,
        Error::FileTooLarge => EFBIG,
        Error::BadName => EINVAL,
        Error::NameTooLong => ENAMETOOLONG,
        Error::IsDirectory => EISDIR,
        Error::NotDirectory => ENOTDIR,
    }
}

/// One inode of a mounted volume.
pub struct Ext4Inode {
    volume: Arc<Volume>,
    disk: DiskInode,
    /// For a regular file: its pages, filled from the disk.
    page_cache: Option<PageCache>,
}

/// The last user of an inode lets go: its entry leaves the volume's table, unless the
/// number already belongs to a newer copy (read while this one was going away).
impl Drop for Ext4Inode {
    fn drop(&mut self) {
        let mut inodes = self.volume.inodes.lock();
        let number = self.disk.number;
        if inodes
            .get(&number)
            .is_some_and(|inode| inode.strong_count() == 0)
        {
            inodes.remove(&number);
        }
    }
}

/// A time from the disk; the VFS has no times before 1970, so those become 1970.
fn timestamp(time: Time) -> Timestamp {
    Timestamp {
        seconds: u64::try_from(time.seconds).unwrap_or(0),
        nanoseconds: time.nanoseconds,
    }
}

/// The `d_type` of a directory entry's type (`DT_*`); `DT_UNKNOWN` without one.
fn directory_type(kind: Option<FileType>) -> u8 {
    let bits = match kind {
        None => return 0,
        Some(FileType::Fifo) => mode::FIFO,
        Some(FileType::CharacterDevice) => mode::CHARACTER_DEVICE,
        Some(FileType::Directory) => mode::DIRECTORY,
        Some(FileType::BlockDevice) => mode::BLOCK_DEVICE,
        Some(FileType::Regular) => mode::REGULAR,
        Some(FileType::Symlink) => mode::SYMLINK,
        Some(FileType::Socket) => 0o140_000,
    };
    (bits >> 12) as u8
}

impl Inode for Ext4Inode {
    fn metadata(&self) -> Metadata {
        let disk = &self.disk;
        Metadata {
            inode: u64::from(disk.number),
            device: self.volume.device,
            mode: disk.mode(),
            user: disk.uid,
            group: disk.gid,
            links: u32::from(disk.links),
            size: disk.size,
            rdev: disk.device,
            accessed: timestamp(disk.accessed),
            modified: timestamp(disk.modified),
            changed: timestamp(disk.changed),
        }
    }

    fn set_metadata(&self, _change: &mut dyn FnMut(&mut Metadata)) -> Result<(), Errno> {
        Err(EROFS)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn lookup(&self, name: &str) -> Result<InodeRef, Errno> {
        let found = self
            .volume
            .filesystem
            .lookup(&self.disk, name.as_bytes())
            .map_err(|problem| self.volume.errno(problem))?;
        let number = found.ok_or(ENOENT)?;
        Ok(self.volume.inode(number)?)
    }

    fn create(
        &self,
        _name: &str,
        _node: NewNode,
        _permissions: u32,
        _owner: (u32, u32),
    ) -> Result<InodeRef, Errno> {
        Err(EROFS)
    }

    fn link(&self, _name: &str, _inode: &InodeRef) -> Result<(), Errno> {
        Err(EROFS)
    }

    fn unlink(&self, _name: &str) -> Result<(), Errno> {
        Err(EROFS)
    }

    fn rmdir(&self, _name: &str) -> Result<(), Errno> {
        Err(EROFS)
    }

    fn rename(&self, _old: &str, _new_parent: &InodeRef, _new: &str) -> Result<(), Errno> {
        Err(EROFS)
    }

    /// The entries from byte `after` of the directory on: an entry's cookie is where the
    /// next one starts, as Linux's (`docs/vfs.md`). Names that are not UTF-8 cannot be
    /// looked up in the VFS yet, so they are left out.
    fn read_directory(&self, after: u64) -> Result<Vec<DirectoryEntry>, Errno> {
        let mut entries = Vec::new();
        self.volume
            .filesystem
            .read_dir(&self.disk, after, |entry| {
                if entry.name == b"." || entry.name == b".." {
                    return true;
                }
                if let Ok(name) = core::str::from_utf8(entry.name) {
                    entries.push(DirectoryEntry {
                        cookie: entry.next,
                        inode: u64::from(entry.inode),
                        kind: directory_type(entry.file_type),
                        name: String::from(name),
                    });
                }
                entries.len() < ENTRIES_PER_CALL
            })
            .map_err(|problem| self.volume.errno(problem))?;
        Ok(entries)
    }

    /// The target; bytes that are not UTF-8 are replaced, as no path could hold them.
    fn readlink(&self) -> Result<String, Errno> {
        let target = self
            .volume
            .filesystem
            .read_link(&self.disk)
            .map_err(|problem| self.volume.errno(problem))?;
        Ok(String::from_utf8_lossy(&target).into_owned())
    }

    fn page_cache(&self) -> Option<&PageCache> {
        self.page_cache.as_ref()
    }

    fn read_page(&self, index: u64, frame: &mut Frame) -> Result<(), Errno> {
        let mut bytes = alloc::vec![0; PAGE];
        let offset = index * PAGE as u64;
        let count = self
            .volume
            .filesystem
            .read(&self.disk, offset, &mut bytes)
            .map_err(|problem| self.volume.errno(problem))?;
        frame.zero();
        frame.write_bytes(0, &bytes[..count]);
        Ok(())
    }

    /// Nothing to write back on a read-only filesystem.
    fn sync(&self) -> Result<(), Errno> {
        Ok(())
    }
}
