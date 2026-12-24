// SPDX-License-Identifier: GPL-2.0-only

//! ext2, ext3 and ext4 on a block device, through the `ochra-ext4` crate (`docs/ext4.md`).
//!
//! The crate parses and changes the filesystem; this file connects it to the kernel. It
//! reads and writes through the disk's block cache, keeps one [`Volume`] per mounted device
//! (mounting it twice shares it, as Linux shares the superblock), and one [`Ext4Inode`] per
//! inode number that is in use, so hard links to a file share its page cache.
//!
//! Locking: every operation on a volume, reads too, holds its one sleeping lock
//! (`docs/decisions.md`, 2026-12-12). Each inode keeps a copy of its on-disk inode for
//! `stat`; the copies change only under that lock, from the inodes the crate returns.
//!
//! Writing (`docs/vfs.md`, "Writeback"):
//! - `write()` asks [`Inode::reserve`] first: the crate gives the bytes blocks (unwritten
//!   extents) and grows the file, so a full filesystem fails the write with `ENOSPC`. The
//!   bytes themselves go into the page cache, and the inode joins the volume's dirty list,
//!   which keeps it alive until its pages are written back (the VFS forgets an inode as
//!   soon as no one uses it).
//! - Pages go to the disk on `fsync`, `syncfs`, `sync`, unmounting, and every 5 seconds
//!   from the `writeback` task ([`sync_all`]).
//! - A file whose last name goes while it is open keeps its blocks until its last user
//!   lets go: the inode's `Drop` puts its number on the volume's orphan list, and the next
//!   operation frees it (a `Drop` must not wait for the lock or the disk).
//! - Unmounting writes everything back; when the last user of the volume goes, the
//!   filesystem is marked clean again ([`finish_closed`]).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;

use log::{error, warn};
use ochra_ext4::{
    Context, Device, Error, FileType, Filesystem, Inode as DiskInode, NewInode, Time,
};
use ochra_frame::mm::frames::Frame;
use ochra_frame::sync::IrqMutex;

use super::Mounted;
use crate::block::Node;
use crate::errno::{
    EACCES, EBADMSG, EBUSY, EEXIST, EFBIG, EINVAL, EIO, EISDIR, EMLINK, ENAMETOOLONG, ENOENT,
    ENOSPC, ENOTDIR, ENOTEMPTY, EROFS, ESTALE, EUCLEAN, EXDEV, Errno,
};
use crate::file;
use crate::sched::{Mutex, MutexGuard};
use crate::vfs::{
    Backing, DirectoryEntry, Inode, InodeRef, Metadata, NewNode, PageCache, Space, SuperBlock,
    Timestamp, mode,
};

/// The most entries `read_directory` hands out per call, however large the caller's buffer:
/// `getdents64` asks again for the rest, so a huge directory is never listed whole at once.
const ENTRIES_PER_CALL: usize = 1024;
/// The bytes of one page of the page cache.
const PAGE: usize = 4096;

/// The device under a filesystem: a disk or partition, through its disk's cache.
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

    /// Into the cache: the pages go to the disk with the next writeback.
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.node
            .cache
            .write(self.node.start + offset, data)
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
    /// The volume's lock: held by every operation (see the module's description). Shared
    /// with [`CLOSING`], which finishes the filesystem after the volume is gone.
    filesystem: Arc<Mutex<Filesystem<Disk>>>,
    /// The device's name in `/dev`, for the log.
    name: String,
    /// `st_dev` of its files: the block device's number.
    device: u64,
    /// Mounted read-only: nothing is ever written.
    read_only: bool,
    /// The inodes in use, by number.
    inodes: IrqMutex<BTreeMap<u32, Weak<Ext4Inode>>>,
    /// The inodes with pages to write back, kept alive until they are written.
    dirty: IrqMutex<BTreeMap<u32, Arc<Ext4Inode>>>,
    /// Inodes with no links whose last user went: freed with the next operation.
    orphans: IrqMutex<Vec<u32>>,
}

/// Every mounted volume, by device number.
static VOLUMES: IrqMutex<BTreeMap<u64, Weak<Volume>>> = IrqMutex::new(BTreeMap::new());

/// Held while mounting, so two mounts of one device cannot both open it: two volumes
/// writing one filesystem would damage it.
static MOUNTING: Mutex<()> = Mutex::new(());

/// A writable volume whose last user went: its filesystem still has to be marked clean and
/// its orphans freed. A `Drop` cannot wait for the disk, so the volume leaves that here for
/// [`finish_closed`].
struct Closing {
    filesystem: Arc<Mutex<Filesystem<Disk>>>,
    orphans: Vec<u32>,
}

static CLOSING: IrqMutex<Vec<Closing>> = IrqMutex::new(Vec::new());

/// Mounts the filesystem on `node` (named `name` in `/dev`) as `kind` ("ext2", "ext3" or
/// "ext4"), read-only or for writing. A device already mounted gives the same volume, in
/// the same mode (`EBUSY` otherwise, as Linux's `get_tree_bdev`).
///
/// As Linux's ext4 driver, which also serves the two older types, it mounts as "ext2" or
/// "ext3" only a filesystem those could read, and for writing only one they could write;
/// anything else only as "ext4" (`EINVAL`).
/// Mounting for writing needs a device that may be written (`EACCES` otherwise, as Linux
/// answers for a read-only block device) and a filesystem the crate can write: `EROFS` for
/// a feature it only reads, `EINVAL` where Linux refuses too (a read-only feature Linux does
/// not know, a journal that needs recovery). A filesystem marked read-only (the `read-only`
/// feature) is mounted read-only instead, as Linux does.
pub fn mount(node: Arc<Node>, name: &str, kind: &str, read_only: bool) -> Result<Mounted, Errno> {
    let _mounting = MOUNTING.lock();
    // A volume unmounted a moment ago must be finished before the disk is read again.
    finish_closed();
    // Before anything else, also when the disk is mounted already: Linux opens the device
    // first (`get_tree_bdev`).
    if !read_only && !node.device.writable() {
        return Err(EACCES);
    }
    let device = file::device(u64::from(node.major), u64::from(node.minor));
    let existing = VOLUMES.lock().get(&device).and_then(Weak::upgrade);
    let (volume, fresh) = match existing {
        Some(volume) if volume.read_only != read_only => return Err(EBUSY),
        Some(volume) => (volume, false),
        None => {
            let disk = Disk {
                node,
                name: String::from(name),
            };
            let filesystem = Filesystem::open(disk).map_err(|problem| errno(name, problem))?;
            if filesystem.superblock().needs_recovery() {
                log::warn!("ext4 ({name}): the journal needs recovery; reading as it is");
            }
            let marked = filesystem.superblock().marked_read_only();
            if marked && !read_only {
                log::info!("ext4 ({name}): the filesystem is read-only");
            }
            let volume = Arc::new(Volume {
                filesystem: Arc::new(Mutex::new(filesystem)),
                name: String::from(name),
                device,
                read_only: read_only || marked,
                inodes: IrqMutex::new(BTreeMap::new()),
                dirty: IrqMutex::new(BTreeMap::new()),
                orphans: IrqMutex::new(Vec::new()),
            });
            (volume, true)
        }
    };
    let mut filesystem = volume.lock();
    let superblock = filesystem.superblock();
    // The mode asked for, not the one the volume got: Linux checks the old types before it
    // turns a writable mount of a filesystem marked read-only into a read-only one.
    let fits = match kind {
        "ext2" => {
            superblock.readable_as_ext2() && (read_only || superblock.writable_as_ext2_or_ext3())
        }
        "ext3" => {
            superblock.readable_as_ext3() && (read_only || superblock.writable_as_ext2_or_ext3())
        }
        _ => true,
    };
    if !fits {
        let mode = if read_only { "" } else { " for writing" };
        log::info!("ext4 ({name}): cannot mount as {kind}{mode}: it has newer features");
        return Err(EINVAL);
    }
    // Checked after reading the filesystem, as Linux refuses a writable mount of one with
    // features it cannot write. Only once: a volume that stopped writing after an error
    // stays stopped.
    if fresh && !volume.read_only {
        filesystem.enable_writes(now()).map_err(|problem| {
            // `errno` logs the other refusals.
            if let Error::ReadOnly(why) = problem {
                log::info!("ext4 ({name}): cannot mount for writing: {why}");
            }
            volume.errno(problem)
        })?;
    }
    let root: InodeRef = volume.inode(&filesystem, ochra_ext4::ROOT)?;
    drop(filesystem);
    if fresh {
        let mut volumes = VOLUMES.lock();
        volumes.retain(|_, volume| volume.strong_count() > 0);
        volumes.insert(device, Arc::downgrade(&volume));
    }
    Ok(Mounted {
        root,
        read_only: volume.read_only,
        superblock: volume,
    })
}

/// Writes back every mounted volume and finishes the closed ones (`sync`, and the
/// `writeback` task).
pub fn sync_all() {
    let volumes: Vec<Arc<Volume>> = VOLUMES.lock().values().filter_map(Weak::upgrade).collect();
    for volume in volumes {
        let _ = volume.sync();
    }
    finish_closed();
}

/// Finishes the writable volumes whose last user went: frees their orphans, marks the
/// filesystem clean (if it was when mounted) and writes the disk's cache back. Called
/// after `umount2`, by `sync` and the `writeback` task, and before a mount.
pub fn finish_closed() {
    let closing = core::mem::take(&mut *CLOSING.lock());
    for volume in closing {
        let mut filesystem = volume.filesystem.lock();
        release_orphans(&mut filesystem, volume.orphans);
        let name = filesystem.device().name.clone();
        if let Err(problem) = filesystem.finish_writes(now()) {
            error!("ext4 ({name}): finishing the writes failed: {problem}");
        }
        if let Err(errno) = filesystem.device().node.cache.write_back() {
            error!("ext4 ({name}): writing back after unmounting failed (errno {errno})");
        }
    }
}

/// Frees the inodes in `orphans`, which lost their last name and their last user.
fn release_orphans(filesystem: &mut Filesystem<Disk>, orphans: Vec<u32>) {
    for number in orphans {
        if let Err(problem) = filesystem.release(number, kernel_context()) {
            let name = &filesystem.device().name;
            error!("ext4 ({name}): freeing inode {number} failed: {problem}");
        }
    }
}

/// The time of a VFS timestamp.
fn time(timestamp: Timestamp) -> Time {
    Time {
        seconds: i64::try_from(timestamp.seconds).unwrap_or(i64::MAX),
        nanoseconds: timestamp.nanoseconds,
    }
}

/// The time to record in the filesystem.
fn now() -> Time {
    time(Timestamp::now())
}

/// Who changes the filesystem now: root may use the blocks kept for it (Linux checks
/// `CAP_SYS_RESOURCE`; root has it, nobody else).
fn context() -> Context {
    let privileged =
        crate::process::current().is_none_or(|process| process.credentials.lock().is_root());
    Context {
        now: now(),
        privileged,
    }
}

/// The kernel itself (writeback, freeing orphans): it may use every block.
fn kernel_context() -> Context {
    Context {
        now: now(),
        privileged: true,
    }
}

impl Volume {
    /// Takes the volume's lock, then frees the orphans left since the last operation.
    fn lock(&self) -> MutexGuard<'_, Filesystem<Disk>> {
        let mut filesystem = self.filesystem.lock();
        let orphans = core::mem::take(&mut *self.orphans.lock());
        release_orphans(&mut filesystem, orphans);
        filesystem
    }

    /// Inode `number`: the one in use, or read from the disk. The caller holds the lock.
    fn inode(
        self: &Arc<Self>,
        filesystem: &Filesystem<Disk>,
        number: u32,
    ) -> Result<Arc<Ext4Inode>, Errno> {
        if let Some(inode) = self.in_use(number) {
            return Ok(inode);
        }
        let disk = filesystem
            .read_inode(number)
            .map_err(|problem| self.errno(problem))?;
        Ok(self.adopt(disk))
    }

    /// The inode `number` if it is in use.
    fn in_use(&self, number: u32) -> Option<Arc<Ext4Inode>> {
        self.inodes.lock().get(&number).and_then(Weak::upgrade)
    }

    /// A new in-use inode for `disk`, just read or created. The caller holds the lock, so
    /// no other copy of it can appear meanwhile.
    fn adopt(self: &Arc<Self>, disk: DiskInode) -> Arc<Ext4Inode> {
        let page_cache =
            (disk.file_type == FileType::Regular).then(|| PageCache::new(Backing::Disk));
        let inode = Arc::new(Ext4Inode {
            volume: self.clone(),
            number: disk.number,
            disk: IrqMutex::new(Arc::new(disk)),
            page_cache,
            writeback_error: IrqMutex::new(None),
        });
        self.inodes
            .lock()
            .insert(inode.number, Arc::downgrade(&inode));
        inode
    }

    /// An operation changed `disk`: the copy of the inode in use takes it, and one that has
    /// no links left and no user is freed now. (One in use is freed when its last user
    /// goes.) The caller holds the lock.
    ///
    /// A file without links never needs its pages on the disk (its blocks are freed when its
    /// last user goes), so it leaves the dirty list: otherwise the list would keep it, and
    /// its space, until the next writeback, where Linux frees it at the last close.
    fn changed(&self, filesystem: &mut Filesystem<Disk>, disk: DiskInode) {
        let number = disk.number;
        let links = disk.links;
        match self.in_use(number) {
            Some(inode) => {
                *inode.disk.lock() = Arc::new(disk);
                if links == 0 {
                    // Dropped outside the spin lock; `inode` keeps it alive meanwhile.
                    let removed = self.dirty.lock().remove(&number);
                    drop(removed);
                }
            }
            None if links == 0 => release_orphans(filesystem, vec![number]),
            None => {}
        }
    }

    /// The errno for a failed change. A damaged filesystem is also marked as having errors,
    /// and nothing more is written to it (Linux's `ext4_error` with `errors=remount-ro`).
    fn failed(&self, filesystem: &mut Filesystem<Disk>, problem: Error) -> Errno {
        if matches!(problem, Error::Corrupted(_) | Error::BadChecksum(_)) {
            error!("ext4 ({}): no more writes after this error", self.name);
            let _ = filesystem.mark_error(now());
        }
        self.errno(problem)
    }

    fn errno(&self, problem: Error) -> Errno {
        errno(&self.name, problem)
    }

    /// Writes back every dirty inode's pages, frees the orphans, writes the superblock and
    /// the disk's cache (`syncfs`, `sync`, unmounting). Returns the first error.
    fn sync(&self) -> Result<(), Errno> {
        if self.read_only {
            return Ok(());
        }
        let dirty: Vec<Arc<Ext4Inode>> = self.dirty.lock().values().cloned().collect();
        let mut result = Ok(());
        for inode in dirty {
            result = result.and(inode.write_pages_back());
        }
        result.and(self.sync_filesystem())
    }

    /// The superblock (free counts), then the disk's cache.
    fn sync_filesystem(&self) -> Result<(), Errno> {
        let mut filesystem = self.lock();
        let written = filesystem.sync(now()).map_err(|problem| {
            error!(
                "ext4 ({}): writing the superblock failed: {problem}",
                self.name
            );
            self.errno(problem)
        });
        let cache = filesystem.device().node.cache.clone();
        drop(filesystem);
        written.and(cache.write_back())
    }
}

/// The last user of a writable volume went: the filesystem is finished later (see
/// [`Closing`]).
impl Drop for Volume {
    fn drop(&mut self) {
        if self.read_only {
            return;
        }
        let orphans = core::mem::take(&mut *self.orphans.lock());
        CLOSING.lock().push(Closing {
            filesystem: self.filesystem.clone(),
            orphans,
        });
    }
}

impl SuperBlock for Volume {
    fn sync(&self) -> Result<(), Errno> {
        Volume::sync(self)
    }

    fn space(&self) -> Space {
        let now = self.lock().statfs();
        Space {
            magic: now.filesystem_type,
            block_size: now.block_size,
            blocks: now.blocks,
            free_blocks: now.free_blocks,
            available_blocks: now.available_blocks,
            files: now.files,
            free_files: now.free_files,
            id: now.fsid,
        }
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
    number: u32,
    /// The inode as on the disk (shared, so an operation can use it without copying it
    /// under the spin lock). Replaced under the volume's lock.
    disk: IrqMutex<Arc<DiskInode>>,
    /// For a regular file: its pages, filled from the disk.
    page_cache: Option<Arc<PageCache>>,
    /// A page that could not be written back: the next `fsync` reports it, once (Linux
    /// keeps such errors for `fsync` too).
    writeback_error: IrqMutex<Option<Errno>>,
}

/// The last user of an inode lets go: its entry leaves the volume's table, unless the
/// number already belongs to a newer copy, and an inode without links is left to be freed.
impl Drop for Ext4Inode {
    fn drop(&mut self) {
        let number = self.number;
        {
            let mut inodes = self.volume.inodes.lock();
            if inodes
                .get(&number)
                .is_some_and(|inode| inode.strong_count() == 0)
            {
                inodes.remove(&number);
            }
        }
        if !self.volume.read_only && self.disk.lock().links == 0 {
            self.volume.orphans.lock().push(number);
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

impl Ext4Inode {
    /// The inode as on the disk.
    fn disk(&self) -> Arc<DiskInode> {
        self.disk.lock().clone()
    }

    /// The inode of `other`, a directory or file of the same volume (`EXDEV` otherwise; the
    /// VFS has checked that both are on one mount).
    fn same_volume<'a>(&self, other: &'a InodeRef) -> Result<&'a Ext4Inode, Errno> {
        other
            .as_any()
            .downcast_ref::<Ext4Inode>()
            .filter(|other| Arc::ptr_eq(&other.volume, &self.volume))
            .ok_or(EXDEV)
    }

    /// Writes the file's dirty pages to the disk; then it leaves the dirty list. The page
    /// cache holds its write lock meanwhile, which keeps `write` and `truncate` out, so a page
    /// copied here cannot land in blocks that a truncate freed and a write gave out again.
    fn write_pages_back(&self) -> Result<(), Errno> {
        let mut result = Ok(());
        let writes = self.page_cache.as_ref().map(|cache| {
            cache.write_back(self, &mut |index, bytes| {
                let offset = index * PAGE as u64;
                let mut filesystem = self.volume.lock();
                match filesystem.write_data(self.number, offset, bytes, kernel_context()) {
                    Ok(disk) => self.volume.changed(&mut filesystem, disk),
                    Err(problem) => {
                        // As Linux, the page is not tried again (it might never fit): its
                        // data is lost, and the next `fsync` says so.
                        warn!(
                            "ext4 ({}): writing back page {index} of inode {} failed: {problem}",
                            self.volume.name, self.number
                        );
                        let errno = self.volume.failed(&mut filesystem, problem);
                        *self.writeback_error.lock() = Some(errno);
                        result = Err(errno);
                    }
                }
            })
        });
        // Only now, so that another `sync` meanwhile still finds the file and waits; and with
        // the write lock, so that nobody has made a page dirty since. Dropped outside the
        // spin lock: it may be the last reference.
        let removed = self.volume.dirty.lock().remove(&self.number);
        drop(writes);
        drop(removed);
        result
    }

    /// Joins the volume's dirty list (pages are about to change).
    /// A file without links stays off the list (see [`Volume::changed`]): its pages stay in
    /// the cache for those who have it open, and never go to the disk.
    fn mark_dirty(&self) {
        if self.disk.lock().links == 0 {
            return;
        }
        let Some(this) = self.volume.in_use(self.number) else {
            return;
        };
        let replaced = self.volume.dirty.lock().insert(self.number, this);
        drop(replaced);
    }
}

impl Inode for Ext4Inode {
    fn metadata(&self) -> Metadata {
        let disk = self.disk.lock();
        Metadata {
            inode: u64::from(disk.number),
            device: self.volume.device,
            mode: disk.mode(),
            user: disk.uid,
            group: disk.gid,
            links: u32::from(disk.links),
            size: disk.size,
            blocks: disk.sectors,
            rdev: disk.device,
            accessed: timestamp(disk.accessed),
            modified: timestamp(disk.modified),
            changed: timestamp(disk.changed),
            created: disk.created.map(timestamp),
        }
    }

    /// A new size truncates (or extends) the file; permissions, owner and times are stored
    /// as they are. Nothing else can change.
    fn set_metadata(&self, change: &mut dyn FnMut(&mut Metadata)) -> Result<(), Errno> {
        let mut filesystem = self.volume.lock();
        let old = self.metadata();
        let mut new = old;
        change(&mut new);
        if new.size != old.size {
            let disk = filesystem
                .truncate(self.number, new.size, context())
                .map_err(|problem| self.volume.failed(&mut filesystem, problem))?;
            self.volume.changed(&mut filesystem, disk);
        }
        let attributes_changed = new.mode != old.mode
            || new.user != old.user
            || new.group != old.group
            || new.accessed != old.accessed
            || new.modified != old.modified
            || new.changed != old.changed;
        if attributes_changed {
            let mut disk = DiskInode::clone(&self.disk());
            disk.permissions = (new.mode & 0o7777) as u16;
            disk.uid = new.user;
            disk.gid = new.group;
            disk.accessed = time(new.accessed);
            disk.modified = time(new.modified);
            disk.changed = time(new.changed);
            let disk = filesystem
                .set_attributes(&disk)
                .map_err(|problem| self.volume.failed(&mut filesystem, problem))?;
            self.volume.changed(&mut filesystem, disk);
        }
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn lookup(&self, name: &str) -> Result<InodeRef, Errno> {
        let filesystem = self.volume.lock();
        let found = filesystem
            .lookup(&self.disk(), name.as_bytes())
            .map_err(|problem| self.volume.errno(problem))?;
        let number = found.ok_or(ENOENT)?;
        Ok(self.volume.inode(&filesystem, number)?)
    }

    fn create(
        &self,
        name: &str,
        node: NewNode,
        permissions: u32,
        owner: (u32, u32),
    ) -> Result<InodeRef, Errno> {
        let (file_type, target, device) = match node {
            NewNode::Regular => (FileType::Regular, String::new(), 0),
            NewNode::Directory => (FileType::Directory, String::new(), 0),
            NewNode::Symlink(target) => (FileType::Symlink, target, 0),
            NewNode::CharacterDevice(device) => (FileType::CharacterDevice, String::new(), device),
            NewNode::BlockDevice(device) => (FileType::BlockDevice, String::new(), device),
            NewNode::Fifo => (FileType::Fifo, String::new(), 0),
            NewNode::Socket => (FileType::Socket, String::new(), 0),
        };
        let new = NewInode {
            file_type,
            permissions: (permissions & 0o7777) as u16,
            uid: owner.0,
            gid: owner.1,
            device,
        };
        let mut filesystem = self.volume.lock();
        let created = filesystem
            .create(
                self.number,
                name.as_bytes(),
                new,
                target.as_bytes(),
                context(),
            )
            .map_err(|problem| self.volume.failed(&mut filesystem, problem))?;
        self.volume.changed(&mut filesystem, created.parent);
        Ok(self.volume.adopt(created.inode))
    }

    fn link(&self, name: &str, inode: &InodeRef) -> Result<(), Errno> {
        let target = self.same_volume(inode)?;
        let mut filesystem = self.volume.lock();
        let created = filesystem
            .link(target.number, self.number, name.as_bytes(), context())
            .map_err(|problem| self.volume.failed(&mut filesystem, problem))?;
        self.volume.changed(&mut filesystem, created.parent);
        self.volume.changed(&mut filesystem, created.inode);
        Ok(())
    }

    fn unlink(&self, name: &str) -> Result<(), Errno> {
        let mut filesystem = self.volume.lock();
        let removed = filesystem
            .unlink(self.number, name.as_bytes(), context())
            .map_err(|problem| self.volume.failed(&mut filesystem, problem))?;
        self.volume.changed(&mut filesystem, removed.parent);
        self.volume.changed(&mut filesystem, removed.inode);
        Ok(())
    }

    fn rmdir(&self, name: &str) -> Result<(), Errno> {
        let mut filesystem = self.volume.lock();
        let removed = filesystem
            .rmdir(self.number, name.as_bytes(), context())
            .map_err(|problem| self.volume.failed(&mut filesystem, problem))?;
        self.volume.changed(&mut filesystem, removed.parent);
        self.volume.changed(&mut filesystem, removed.inode);
        Ok(())
    }

    fn rename(&self, old: &str, new_parent: &InodeRef, new: &str) -> Result<(), Errno> {
        let new_parent = self.same_volume(new_parent)?;
        let mut filesystem = self.volume.lock();
        let renamed = filesystem
            .rename(
                self.number,
                old.as_bytes(),
                new_parent.number,
                new.as_bytes(),
                context(),
            )
            .map_err(|problem| self.volume.failed(&mut filesystem, problem))?;
        self.volume.changed(&mut filesystem, renamed.moved);
        self.volume.changed(&mut filesystem, renamed.old_parent);
        // After the old one: when the directory stayed the same, this is its newer state.
        self.volume.changed(&mut filesystem, renamed.new_parent);
        if let Some(replaced) = renamed.replaced {
            self.volume.changed(&mut filesystem, replaced);
        }
        Ok(())
    }

    /// The entries from byte `after` of the directory on: an entry's cookie is where the
    /// next one starts, as Linux's (`docs/vfs.md`). Names that are not UTF-8 cannot be
    /// looked up in the VFS yet, so they are left out.
    fn read_directory(&self, after: u64, limit: usize) -> Result<Vec<DirectoryEntry>, Errno> {
        let limit = limit.min(ENTRIES_PER_CALL);
        let mut entries = Vec::new();
        let filesystem = self.volume.lock();
        filesystem
            .read_dir(&self.disk(), after, |entry| {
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
                entries.len() < limit
            })
            .map_err(|problem| self.volume.errno(problem))?;
        Ok(entries)
    }

    /// The target; bytes that are not UTF-8 are replaced, as no path could hold them.
    fn readlink(&self) -> Result<String, Errno> {
        let filesystem = self.volume.lock();
        let target = filesystem
            .read_link(&self.disk())
            .map_err(|problem| self.volume.errno(problem))?;
        Ok(String::from_utf8_lossy(&target).into_owned())
    }

    fn page_cache(&self) -> Option<&Arc<PageCache>> {
        self.page_cache.as_ref()
    }

    /// Blocks for the bytes now (see the module's description); the file joins the dirty
    /// list. Past the largest size the file can have, the write is short, or `EFBIG` if
    /// nothing fits (Linux's `generic_write_check_limits`).
    fn reserve(&self, offset: u64, length: u64) -> Result<u64, Errno> {
        let mut filesystem = self.volume.lock();
        let largest = filesystem.max_file_size(&self.disk());
        if offset >= largest {
            return Err(EFBIG);
        }
        let length = length.min(largest - offset);
        let (disk, covered) = filesystem
            .reserve(self.number, offset, length, context())
            .map_err(|problem| self.volume.failed(&mut filesystem, problem))?;
        self.volume.changed(&mut filesystem, disk);
        drop(filesystem);
        self.mark_dirty();
        Ok(covered)
    }

    /// The same blocks that a write would get.
    fn allocate(&self, offset: u64, length: u64) -> Result<(), Errno> {
        if self.reserve(offset, length)? < length {
            return Err(ENOSPC);
        }
        Ok(())
    }

    fn read_page(&self, index: u64, frame: &mut Frame) -> Result<(), Errno> {
        let mut bytes = vec![0; PAGE];
        let offset = index * PAGE as u64;
        let filesystem = self.volume.lock();
        let count = filesystem
            .read(&self.disk(), offset, &mut bytes)
            .map_err(|problem| self.volume.errno(problem))?;
        drop(filesystem);
        frame.zero();
        frame.write_bytes(0, &bytes[..count]);
        Ok(())
    }

    fn write_back(&self) -> Result<(), Errno> {
        self.write_pages_back()
    }

    /// `fsync`: the file's pages, then the superblock and the disk's cache (which holds the
    /// inode and every block it uses). A page that failed to go back earlier is reported
    /// here, once.
    fn sync(&self) -> Result<(), Errno> {
        if self.volume.read_only {
            return Ok(());
        }
        let pages = self.write_pages_back();
        let earlier = self.writeback_error.lock().take();
        pages?;
        if let Some(errno) = earlier {
            return Err(errno);
        }
        self.volume.sync_filesystem()
    }
}
