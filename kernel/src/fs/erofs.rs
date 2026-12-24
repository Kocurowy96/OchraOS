// SPDX-License-Identifier: GPL-2.0-only

//! EROFS on a block device, through the `ochra-erofs` crate (`docs/erofs.md`).
//!
//! The crate reads the format; this file connects it to the kernel: it reads through the
//! disk's block cache, keeps one [`Volume`] per mounted device (mounting it twice shares it,
//! as Linux shares the superblock), and one [`ErofsInode`] per inode in use, so hard links
//! to a file share its page cache.
//!
//! Nothing on the disk ever changes, so unlike ext4 there is no volume lock: any number of
//! tasks read at once. Only the table of inodes in use has one, and decompressing: one extent
//! at a time per volume ([`Extents`]).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;

use log::{error, info};
use ochra_erofs::{
    Cache, Decompressed, Device, Error, FileType, Filesystem, Inode as DiskInode, Recent,
};
use ochra_frame::mm::frames::Frame;
use ochra_frame::sync::IrqMutex;

use super::Mounted;
use crate::block::Node;
use crate::errno::{
    EACCES, EBADMSG, EBUSY, EINVAL, EIO, ENOENT, ENOMEM, ENOTDIR, EOPNOTSUPP, EROFS, EUCLEAN, Errno,
};
use crate::file;
use crate::sched::Mutex;
use crate::vfs::{
    Backing, DirectoryEntry, Inode, InodeRef, Metadata, PageCache, Space, SuperBlock, Timestamp,
    mode,
};

/// The most entries `read_directory` hands out per call (as ext4's).
const ENTRIES_PER_CALL: usize = 1024;
/// The bytes of one page of the page cache.
const PAGE: usize = 4096;
/// How much of its compressed files a volume keeps decompressed: dozens of extents of a usual
/// image, whose 64 KiB on the disk are 100 to 200 KiB of a program.
const KEPT_BYTES: usize = 4 << 20;

/// The device under a filesystem: a disk or partition, through its disk's cache.
struct Disk(Arc<Node>);

impl Device for Disk {
    fn size(&self) -> u64 {
        self.0.device.size()
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.0
            .cache
            .read(self.0.start + offset, buffer)
            .map_err(|_| Error::Io)
    }
}

/// The extents of compressed files that were decompressed last.
///
/// A program is read page by page, as it runs into them, and an extent has dozens of pages:
/// without this, each page would decompress all of them again. (Linux puts the whole extent
/// into the page cache instead. Here a page gets there only when someone reads it.)
///
/// It also limits the memory a volume takes, whatever its image says. The crate decompresses
/// at most 12 MiB at a time, and only one task does so at once. So there are never more than
/// the extent in work, those kept ([`KEPT_BYTES`], or a single larger one), and those a task
/// is still copying a page from.
struct Extents {
    recent: IrqMutex<Recent>,
    /// Held while decompressing. The next task may want the same extent: it waits, and then
    /// finds it.
    decompressing: Mutex<()>,
}

impl Extents {
    const fn new() -> Self {
        Self {
            recent: IrqMutex::new(Recent::new(KEPT_BYTES)),
            decompressing: Mutex::new(()),
        }
    }

    fn find(&self, nid: u64, offset: u64) -> Option<Arc<Decompressed>> {
        self.recent.lock().find(nid, offset)
    }
}

impl Cache for Extents {
    fn get(
        &self,
        nid: u64,
        offset: u64,
        decompress: &mut dyn FnMut() -> Result<Decompressed, Error>,
    ) -> Result<Arc<Decompressed>, Error> {
        if let Some(extent) = self.find(nid, offset) {
            return Ok(extent);
        }
        let _decompressing = self.decompressing.lock();
        if let Some(extent) = self.find(nid, offset) {
            return Ok(extent);
        }
        let extent = Arc::new(decompress()?);
        // Old extents are freed after the lock, which has interrupts off.
        let old = self.recent.lock().keep(extent.clone());
        drop(old);
        Ok(extent)
    }
}

/// One mounted filesystem.
struct Volume {
    filesystem: Filesystem<Disk>,
    /// The device's name in `/dev`, for the log.
    name: String,
    /// `st_dev` of its files: the block device's number.
    device: u64,
    /// The inodes in use, by nid.
    inodes: IrqMutex<BTreeMap<u64, Weak<ErofsInode>>>,
    extents: Extents,
}

/// Every mounted volume, by device number.
static VOLUMES: IrqMutex<BTreeMap<u64, Weak<Volume>>> = IrqMutex::new(BTreeMap::new());

/// Held while mounting, so two mounts of one device at once share a volume too.
static MOUNTING: Mutex<()> = Mutex::new(());

/// Mounts the filesystem on `node` (named `name` in `/dev`).
///
/// The mount is always read-only, also when asked for writing: Linux succeeds then too, but
/// opens the device for writing first, so a disk that may not be written is `EACCES`. And a
/// device already mounted (read-only, as it always is) cannot be mounted for writing as
/// well (`EBUSY`, Linux's `get_tree_bdev`).
pub fn mount(node: Arc<Node>, name: &str, read_only: bool) -> Result<Mounted, Errno> {
    let _mounting = MOUNTING.lock();
    if !read_only && !node.device.writable() {
        return Err(EACCES);
    }
    let device = file::device(u64::from(node.major), u64::from(node.minor));
    let existing = VOLUMES.lock().get(&device).and_then(Weak::upgrade);
    let volume = match existing {
        Some(_) if !read_only => return Err(EBUSY),
        Some(volume) => volume,
        None => {
            let filesystem =
                Filesystem::open(Disk(node)).map_err(|problem| errno(name, problem))?;
            let volume = Arc::new(Volume {
                filesystem,
                name: String::from(name),
                device,
                inodes: IrqMutex::new(BTreeMap::new()),
                extents: Extents::new(),
            });
            let mut volumes = VOLUMES.lock();
            volumes.retain(|_, volume| volume.strong_count() > 0);
            volumes.insert(device, Arc::downgrade(&volume));
            volume
        }
    };
    let root = volume.inode(volume.filesystem.superblock().root)?;
    Ok(Mounted {
        root,
        read_only: true,
        superblock: volume,
    })
}

/// The errno Linux gives for `problem`; damage is logged, as Linux logs it.
fn errno(name: &str, problem: Error) -> Errno {
    match problem {
        Error::NotErofs | Error::Invalid(_) | Error::UnknownFeatures(_) => {
            info!("erofs ({name}): cannot mount: {problem}");
            EINVAL
        }
        Error::Unsupported(_) => {
            info!("erofs ({name}): {problem}");
            EOPNOTSUPP
        }
        Error::Corrupted(_) => {
            error!("erofs ({name}): {problem}");
            EUCLEAN
        }
        Error::BadChecksum => {
            error!("erofs ({name}): {problem}");
            EBADMSG
        }
        Error::PastTheEnd(_) => {
            error!("erofs ({name}): {problem}");
            EIO
        }
        Error::Io => EIO,
        Error::NoMemory => ENOMEM,
        Error::NotDirectory => ENOTDIR,
        Error::NotSymlink => EINVAL,
    }
}

impl Volume {
    fn errno(&self, problem: Error) -> Errno {
        errno(&self.name, problem)
    }

    /// Inode `nid`: the one in use, or read from the disk.
    fn inode(self: &Arc<Self>, nid: u64) -> Result<Arc<ErofsInode>, Errno> {
        let in_use = self.inodes.lock().get(&nid).and_then(Weak::upgrade);
        if let Some(inode) = in_use {
            return Ok(inode);
        }
        let disk = self
            .filesystem
            .read_inode(nid)
            .map_err(|problem| self.errno(problem))?;
        let page_cache =
            (disk.file_type == FileType::Regular).then(|| PageCache::new(Backing::Disk));
        let new = Arc::new(ErofsInode {
            volume: self.clone(),
            disk,
            page_cache,
        });
        // Another task may have read the same inode meanwhile: the first one in the table
        // wins, and `new` is dropped, after the table's lock.
        let mut inodes = self.inodes.lock();
        if let Some(first) = inodes.get(&nid).and_then(Weak::upgrade) {
            drop(inodes);
            return Ok(first);
        }
        inodes.insert(nid, Arc::downgrade(&new));
        drop(inodes);
        Ok(new)
    }
}

/// There is never anything to write.
impl SuperBlock for Volume {
    fn sync(&self) -> Result<(), Errno> {
        Ok(())
    }

    /// Always full, as a filesystem that is never written.
    fn space(&self) -> Space {
        let superblock = self.filesystem.superblock();
        Space {
            magic: 0xe0f5_e1e2,
            // At most a page (checked when it was mounted).
            block_size: superblock.block_size.get() as u32,
            blocks: u64::from(superblock.blocks),
            files: superblock.inodes,
            ..Space::default()
        }
    }
}

/// One inode of a mounted volume.
struct ErofsInode {
    volume: Arc<Volume>,
    disk: DiskInode,
    /// For a regular file: its pages, filled from the disk.
    page_cache: Option<Arc<PageCache>>,
}

/// The last user of an inode lets go: its entry leaves the volume's table, unless the nid
/// already belongs to a newer copy.
impl Drop for ErofsInode {
    fn drop(&mut self) {
        let mut inodes = self.volume.inodes.lock();
        if inodes
            .get(&self.disk.nid)
            .is_some_and(|inode| inode.strong_count() == 0)
        {
            inodes.remove(&self.disk.nid);
        }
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

impl Inode for ErofsInode {
    /// The format has one time per file, which stands for all three, as on Linux.
    fn metadata(&self) -> Metadata {
        let time = Timestamp {
            // The VFS has no times before 1970: those become 1970.
            seconds: u64::try_from(self.disk.modified.seconds).unwrap_or(0),
            nanoseconds: self.disk.modified.nanoseconds,
        };
        Metadata {
            inode: self.disk.nid,
            device: self.volume.device,
            mode: self.disk.mode(),
            user: self.disk.uid,
            group: self.disk.gid,
            links: self.disk.links,
            size: self.disk.size,
            blocks: self.disk.sectors,
            rdev: self.disk.device,
            accessed: time,
            modified: time,
            changed: time,
            created: None,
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
        Ok(self.volume.inode(found.ok_or(ENOENT)?)?)
    }

    /// An entry's cookie is where the next one starts, as Linux's (`docs/vfs.md`). Names
    /// that are not UTF-8 cannot be looked up in the VFS yet, so they are left out.
    fn read_directory(&self, after: u64, limit: usize) -> Result<Vec<DirectoryEntry>, Errno> {
        let limit = limit.min(ENTRIES_PER_CALL);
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
                        inode: entry.nid,
                        kind: directory_type(entry.file_type),
                        name: String::from(name),
                    });
                }
                entries.len() < limit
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

    fn page_cache(&self) -> Option<&Arc<PageCache>> {
        self.page_cache.as_ref()
    }

    fn read_page(&self, index: u64, frame: &mut Frame) -> Result<(), Errno> {
        let mut bytes = vec![0; PAGE];
        let count = self
            .volume
            .filesystem
            .read_cached(
                &self.disk,
                index * PAGE as u64,
                &mut bytes,
                &self.volume.extents,
            )
            .map_err(|problem| self.volume.errno(problem))?;
        frame.zero();
        frame.write_bytes(0, &bytes[..count]);
        Ok(())
    }

    // `sync` stays `EINVAL`: Linux's EROFS has no `fsync` operation either.
}
