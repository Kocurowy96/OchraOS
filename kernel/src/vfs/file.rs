// SPDX-License-Identifier: GPL-2.0-only

//! Open files of the VFS: [`VfsFile`] (a regular file or a directory, with its own position)
//! and [`DeviceNode`] (a device opened through its node in the tree).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use super::{InodeRef, Metadata, Path, Timestamp, WriteAccess, too_much_dirty};
use crate::errno::{
    EBADF, EFBIG, EINVAL, EISDIR, ENODEV, ENOMEM, ENOTTY, ENXIO, EOPNOTSUPP, Errno,
};
use crate::file::{File, Mapping, flags};
use crate::limits::{self, Resource};
use crate::pressure;
use crate::sched::Mutex;
use crate::syscall::write_user;

/// The largest file size (Linux's `MAX_LFS_FILESIZE` on 64-bit).
const MAX_FILE_SIZE: u64 = i64::MAX as u64;

/// `lseek`'s `whence`.
pub const SEEK_SET: u32 = 0;
pub const SEEK_CUR: u32 = 1;
const SEEK_END: u32 = 2;
/// The next data, or the next hole, from the offset on.
const SEEK_DATA: u32 = 3;
const SEEK_HOLE: u32 = 4;

/// A regular file or a directory, opened. Each `open` makes a new one with its own position;
/// `dup` and `fork` share it (through the `OpenFile`).
pub struct VfsFile {
    path: Path,
    access_mode: u32,
    append: AtomicBool,
    /// Keeps the file from being run as a program while it is open for writing.
    _write_access: Option<WriteAccess>,
    /// For a regular file, the byte offset; for a directory, the cookie where a listing
    /// continues (0 at the start, 1 after `.`, 2 after `..`).
    position: Mutex<u64>,
}

impl VfsFile {
    /// `ETXTBSY` if it is opened for writing and runs as a program.
    pub fn new(path: Path, access_mode: u32, append: bool) -> Result<Self, Errno> {
        let write_access = match path.inode().page_cache() {
            Some(cache) if access_mode != flags::O_RDONLY => Some(cache.write_access()?),
            _ => None,
        };
        Ok(Self {
            path,
            access_mode,
            append: AtomicBool::new(append),
            _write_access: write_access,
            position: Mutex::new(0),
        })
    }

    fn readable(&self) -> bool {
        self.access_mode != flags::O_WRONLY
    }

    fn writable(&self) -> bool {
        self.access_mode != flags::O_RDONLY
    }

    /// Reads at `offset`, for `read` and `pread64`.
    fn read_from(&self, buffer: &mut [u8], offset: u64) -> Result<usize, Errno> {
        if !self.readable() {
            return Err(EBADF);
        }
        let metadata = self.path.metadata();
        if metadata.is_directory() {
            return Err(EISDIR);
        }
        let inode = self.path.inode();
        let cache = inode.page_cache().ok_or(EINVAL)?;
        let count = cache.read(inode.as_ref(), offset, buffer, metadata.size)?;
        touch_accessed(&self.path);
        Ok(count)
    }

    /// Writes at `offset`, or if `append`, at the end; returns the count and where the write
    /// ended.
    fn write_to(&self, data: &[u8], offset: u64, append: bool) -> Result<(usize, u64), Errno> {
        if !self.writable() {
            return Err(EBADF);
        }
        let inode = self.path.inode();
        let mut attempts = 0;
        let written = loop {
            match self.write_locked(inode, data, offset, append) {
                // Dirty pages may be what fills the memory. Not for ever: others may take what
                // is freed here.
                Err(ENOMEM) if attempts < 10 && pressure::reclaim_dirty() > 0 => attempts += 1,
                result => break result?,
            }
        };
        // Without the lock, which writing back takes.
        if too_much_dirty() {
            // An error is kept for `fsync`.
            let _ = inode.write_back();
        }
        Ok(written)
    }

    /// The part of `write_to` that holds the file's write lock.
    fn write_locked(
        &self,
        inode: &InodeRef,
        data: &[u8],
        offset: u64,
        append: bool,
    ) -> Result<(usize, u64), Errno> {
        let cache = inode.page_cache().ok_or(EINVAL)?;
        let _writes = cache.lock_writes();
        let offset = if append {
            inode.metadata().size
        } else {
            offset
        };
        let largest = MAX_FILE_SIZE.min(limits::own(Resource::FileSize));
        let room = largest.saturating_sub(offset);
        if room == 0 && !data.is_empty() {
            return Err(EFBIG);
        }
        let mut data = &data[..data.len().min(room as usize)];
        let size_before = inode.metadata().size;
        if offset > size_before && !data.is_empty() {
            // A program that maps the last page may have written past the end.
            cache.zero_after(size_before);
        }
        if !data.is_empty() {
            let reserved = inode.reserve(offset, data.len() as u64)?;
            data = &data[..data.len().min(reserved as usize)];
        }
        let count = match cache.write(inode.as_ref(), offset, data) {
            Ok(count) => count,
            Err(error) => {
                // Nothing went in: what `reserve` grew goes again.
                if inode.metadata().size != size_before {
                    let _ = inode.set_metadata(&mut |metadata| metadata.size = size_before);
                }
                return Err(error);
            }
        };
        let end = offset + count as u64;
        let now = Timestamp::now();
        inode.set_metadata(&mut |metadata| {
            // Not `metadata.size`: `reserve` may have grown the file for bytes that then did
            // not fit in memory, and those go again.
            metadata.size = size_before.max(end);
            metadata.modified = now;
            metadata.changed = now;
        })?;
        Ok((count, end))
    }
}

/// Updates the access time as Linux's `relatime` does: only if it is not newer than the last
/// modification or change, or is a day old. That keeps "was this read since it changed?"
/// working (mail readers ask it) without a write for every read.
pub fn touch_accessed(path: &Path) {
    const DAY: u64 = 24 * 60 * 60;
    // Nothing changes on a read-only filesystem, access times neither (Linux's
    // `atime_needs_update`).
    if path.mount.read_only {
        return;
    }
    let metadata = path.metadata();
    let now = Timestamp::now();
    let stale = metadata.accessed <= metadata.modified
        || metadata.accessed <= metadata.changed
        || metadata.accessed.seconds + DAY <= now.seconds;
    if stale {
        let _ = path
            .inode()
            .set_metadata(&mut |metadata| metadata.accessed = now);
    }
}

/// Size of a `linux_dirent64` record with a name of `length` bytes: the fixed fields (19
/// bytes), the name and its NUL, rounded up to 8.
fn record_size(length: usize) -> usize {
    (19 + length + 1).next_multiple_of(8)
}

/// Appends one `linux_dirent64` record (`man 2 getdents64`): `d_ino`, `d_off` (the cookie
/// where the next call continues), `d_reclen`, `d_type`, the name with a NUL.
fn put_record(records: &mut Vec<u8>, inode: u64, cookie: u64, kind: u8, name: &str) {
    let size = record_size(name.len());
    let start = records.len();
    records.extend_from_slice(&inode.to_le_bytes());
    records.extend_from_slice(&cookie.to_le_bytes());
    records.extend_from_slice(&(size as u16).to_le_bytes());
    records.push(kind);
    records.extend_from_slice(name.as_bytes());
    records.resize(start + size, 0);
}

/// `DT_DIR`.
const DIRECTORY_TYPE: u8 = 4;

impl File for VfsFile {
    fn read(&self, buffer: &mut [u8], _nonblocking: bool) -> Result<usize, Errno> {
        let mut position = self.position.lock();
        let count = self.read_from(buffer, *position)?;
        *position += count as u64;
        Ok(count)
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> Result<usize, Errno> {
        self.read_from(buffer, offset)
    }

    fn write(&self, data: &[u8], _nonblocking: bool) -> Result<usize, Errno> {
        let mut position = self.position.lock();
        let (count, end) = self.write_to(data, *position, self.append())?;
        *position = end;
        Ok(count)
    }

    fn write_at(&self, data: &[u8], offset: u64) -> Result<usize, Errno> {
        // With `O_APPEND`, Linux appends even here (`man 2 pwrite`, BUGS).
        self.write_to(data, offset, self.append())
            .map(|(count, _)| count)
    }

    fn write_placed(
        &self,
        data: &[u8],
        offset: Option<u64>,
        append: bool,
        _nonblocking: bool,
    ) -> Result<usize, Errno> {
        if let Some(offset) = offset {
            return self.write_to(data, offset, append).map(|(count, _)| count);
        }
        let mut position = self.position.lock();
        let (count, end) = self.write_to(data, *position, append)?;
        *position = end;
        Ok(count)
    }

    fn access_mode(&self) -> u32 {
        self.access_mode
    }

    fn append(&self) -> bool {
        self.append.load(Ordering::Relaxed)
    }

    fn set_append(&self, append: bool) {
        self.append.store(append, Ordering::Relaxed);
    }

    fn ioctl(&self, request: u64, argument: u64) -> Result<u64, Errno> {
        /// How many bytes there are from the position to the end (`int *argp`).
        const FIONREAD: u64 = 0x541b;
        let metadata = self.path.metadata();
        if request != FIONREAD || !metadata.is_regular() {
            return Err(ENOTTY);
        }
        let left = metadata.size.wrapping_sub(*self.position.lock());
        write_user(argument, &(left as u32).to_le_bytes())?;
        Ok(0)
    }

    fn stat(&self) -> Metadata {
        self.path.metadata()
    }

    fn path(&self) -> Option<Path> {
        Some(self.path.clone())
    }

    /// The position may go past the end of a file (reads there give nothing), not below 0.
    /// In a directory it is a cookie: only `SEEK_SET` and `SEEK_CUR` make sense, as tmpfs.
    fn seek(&self, offset: i64, whence: u32) -> Result<u64, Errno> {
        let mut position = self.position.lock();
        let directory = self.path.metadata().is_directory();
        let base = match whence {
            SEEK_SET => 0,
            SEEK_CUR => *position,
            SEEK_DATA | SEEK_HOLE if !directory => {
                let size = self.path.metadata().size;
                let from = u64::try_from(offset).ok().filter(|&from| from < size);
                let inode = self.path.inode();
                *position = inode.seek_data(from.ok_or(ENXIO)?, size, whence == SEEK_HOLE)?;
                return Ok(*position);
            }
            SEEK_END if !directory => self.path.metadata().size,
            _ => return Err(EINVAL),
        };
        let new = base
            .checked_add_signed(offset)
            .filter(|&new| new <= MAX_FILE_SIZE)
            .ok_or(EINVAL)?;
        *position = new;
        Ok(new)
    }

    fn directory(&self) -> Option<Path> {
        self.path
            .metadata()
            .is_directory()
            .then(|| self.path.clone())
    }

    /// `getdents64`: as many records as fit in `size` bytes, from the position on; `.` and
    /// `..` first. `EINVAL` if not even one fits.
    fn read_directory(&self, size: usize) -> Result<Vec<u8>, Errno> {
        let metadata = self.path.metadata();
        if !metadata.is_directory() {
            return Err(crate::errno::ENOTDIR);
        }
        let mut position = self.position.lock();
        let mut records = Vec::new();
        let fits = |records: &Vec<u8>, name: &str| {
            let room = records.len() + record_size(name.len()) <= size;
            if !room && records.is_empty() {
                Err(EINVAL)
            } else {
                Ok(room)
            }
        };
        if *position == 0 {
            if !fits(&records, ".")? {
                return Ok(records);
            }
            put_record(&mut records, metadata.inode, 1, DIRECTORY_TYPE, ".");
            *position = 1;
        }
        if *position == 1 {
            if !fits(&records, "..")? {
                return Ok(records);
            }
            let parent = self.path.parent().metadata().inode;
            put_record(&mut records, parent, 2, DIRECTORY_TYPE, "..");
            *position = 2;
        }
        // No more than could fit if every name had one byte: programs read a directory in
        // pieces (musl 2 KiB at a time), and entries past the buffer would be made for nothing.
        let limit = (size / record_size(1)).max(1);
        for entry in self.path.inode().read_directory(*position, limit)? {
            if !fits(&records, &entry.name)? {
                break;
            }
            put_record(
                &mut records,
                entry.inode,
                entry.cookie,
                entry.kind,
                &entry.name,
            );
            *position = entry.cookie;
        }
        drop(position);
        touch_accessed(&self.path);
        Ok(records)
    }

    fn truncate(&self, size: u64) -> Result<(), Errno> {
        if !self.writable() {
            return Err(EINVAL);
        }
        truncate(&self.path, size)
    }

    fn allocate(&self, offset: u64, length: u64) -> Result<(), Errno> {
        let inode = self.path.inode();
        let cache = inode.page_cache().ok_or(EOPNOTSUPP)?;
        let _writes = cache.lock_writes();
        let old_size = inode.metadata().size;
        let end = offset.checked_add(length).ok_or(EFBIG)?;
        let largest = MAX_FILE_SIZE.min(limits::own(Resource::FileSize));
        if end > old_size && end > largest {
            return Err(EFBIG);
        }
        // As a write that starts past the end (see `write_locked`).
        cache.zero_after(old_size);
        inode.allocate(offset, length)?;
        let now = Timestamp::now();
        inode.set_metadata(&mut |metadata| {
            metadata.size = old_size.max(end);
            metadata.modified = now;
            metadata.changed = now;
        })
    }

    fn mapping(&self) -> Result<Mapping, Errno> {
        let inode = self.path.inode();
        inode.page_cache().ok_or(ENODEV)?;
        Ok(Mapping::File(inode.clone()))
    }

    fn sync(&self) -> Result<(), Errno> {
        self.path.inode().sync()
    }
}

/// Sets the size of the regular file at `path` (`truncate`, `ftruncate`, `O_TRUNC`); the
/// caller has checked the permission.
pub fn truncate(path: &Path, size: u64) -> Result<(), Errno> {
    let metadata = path.metadata();
    if metadata.is_directory() {
        return Err(EISDIR);
    }
    path.check_not_read_only()?;
    let inode = path.inode();
    let cache = inode.page_cache().ok_or(EINVAL)?;
    if size > MAX_FILE_SIZE {
        return Err(EFBIG);
    }
    // `ETXTBSY` while it runs as a program.
    let _access = cache.write_access()?;
    let _writes = cache.lock_writes();
    let old_size = path.metadata().size;
    if size > old_size && size > limits::own(Resource::FileSize) {
        return Err(EFBIG);
    }
    let now = Timestamp::now();
    // The size first: a read that comes between the two then stops at the new end, and so
    // cannot bring a page past it back from the disk after the cache dropped it.
    inode.set_metadata(&mut |metadata| {
        metadata.size = size;
        metadata.modified = now;
        metadata.changed = now;
    })?;
    cache.truncate(old_size, size);
    Ok(())
}

/// A device opened through its node: reads and writes go to the device, `fstat` and
/// `fchmod` to the node.
pub struct DeviceNode {
    path: Path,
    device: Arc<dyn File>,
    access_mode: u32,
}

impl DeviceNode {
    pub fn new(path: Path, device: Arc<dyn File>, access_mode: u32) -> Self {
        Self {
            path,
            device,
            access_mode,
        }
    }
}

impl File for DeviceNode {
    fn read(&self, buffer: &mut [u8], nonblocking: bool) -> Result<usize, Errno> {
        if self.access_mode == flags::O_WRONLY {
            return Err(EBADF);
        }
        self.device.read(buffer, nonblocking)
    }

    fn write(&self, data: &[u8], nonblocking: bool) -> Result<usize, Errno> {
        if self.access_mode == flags::O_RDONLY {
            return Err(EBADF);
        }
        self.device.write(data, nonblocking)
    }

    fn access_mode(&self) -> u32 {
        self.access_mode
    }

    fn ioctl(&self, request: u64, argument: u64) -> Result<u64, Errno> {
        self.device.ioctl(request, argument)
    }

    fn can_poll(&self) -> bool {
        self.device.can_poll()
    }

    fn poll(&self) -> u32 {
        self.device.poll()
    }

    fn wait_queues<'a>(&'a self, queues: &mut Vec<&'a crate::sched::WaitQueue>) {
        self.device.wait_queues(queues);
    }

    fn stat(&self) -> Metadata {
        self.path.metadata()
    }

    fn path(&self) -> Option<Path> {
        Some(self.path.clone())
    }

    fn seek(&self, offset: i64, whence: u32) -> Result<u64, Errno> {
        self.device.seek(offset, whence)
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> Result<usize, Errno> {
        if self.access_mode == flags::O_WRONLY {
            return Err(EBADF);
        }
        self.device.read_at(buffer, offset)
    }

    fn write_at(&self, data: &[u8], offset: u64) -> Result<usize, Errno> {
        if self.access_mode == flags::O_RDONLY {
            return Err(EBADF);
        }
        self.device.write_at(data, offset)
    }

    fn mapping(&self) -> Result<Mapping, Errno> {
        self.device.mapping()
    }

    fn sync(&self) -> Result<(), Errno> {
        self.device.sync()
    }
}
