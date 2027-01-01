// SPDX-License-Identifier: GPL-2.0-only

//! Open files and file descriptors, as in Unix:
//!
//! - a [`File`] is the thing itself (the console, one end of a pipe…);
//! - an [`OpenFile`] is one opening of it, with its own flags (`O_NONBLOCK`); `dup` and
//!   `fork` share it;
//! - a file descriptor is a small number in a process's [`FdTable`] that refers to an
//!   `OpenFile`, plus its own "close on exec" flag.
//!
//! A file is closed for real when the last descriptor referring to it, in any process, is
//! closed: then its `Arc` is dropped (a pipe end, for example, then tells the other end). The
//! epolls that watch it forget it then, too.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::RangeInclusive;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use ochra_frame::sync::IrqMutex;

use crate::epoll::{self, Epoll, Watch};
use crate::errno::{
    EBADF, EINVAL, EMFILE, ENODEV, ENOSPC, ENOTDIR, ENOTTY, EOPNOTSUPP, ESPIPE, Errno,
};
use crate::pipe::Pipe;
use crate::pressure;
use crate::process::number::Identity;
use crate::quota::Kept;
use crate::sched::WaitQueue;
use crate::socket::Socket;
use crate::timerfd::TimerFile;
use crate::vfs::{Credentials, InodeRef, Metadata, NewNode, Path, mode};

/// Open flags (`include/uapi/asm-generic/fcntl.h`), in octal as there.
pub mod flags {
    pub const O_RDONLY: u32 = 0;
    pub const O_WRONLY: u32 = 1;
    pub const O_RDWR: u32 = 2;
    /// The bits of the three above.
    pub const ACCESS_MODE: u32 = 3;
    pub const O_CREAT: u32 = 0o100;
    pub const O_EXCL: u32 = 0o200;
    pub const O_NOCTTY: u32 = 0o400;
    pub const O_TRUNC: u32 = 0o1000;
    pub const O_APPEND: u32 = 0o2000;
    pub const O_NONBLOCK: u32 = 0o4000;
    pub const O_DSYNC: u32 = 0o10000;
    /// Set by the kernel for every 64-bit program, and shown by `F_GETFL`.
    pub const O_LARGEFILE: u32 = 0o100_000;
    pub const O_DIRECTORY: u32 = 0o200_000;
    pub const O_NOFOLLOW: u32 = 0o400_000;
    pub const O_CLOEXEC: u32 = 0o2_000_000;
    pub const O_PATH: u32 = 0o10_000_000;
}

pub trait File: Send + Sync {
    /// Reads into `buffer`; 0 means end of file. Blocks until something can be read, unless
    /// `nonblocking` (then `EAGAIN`).
    fn read(&self, _buffer: &mut [u8], _nonblocking: bool) -> Result<usize, Errno> {
        Err(EBADF)
    }

    /// Writes from `data`; returns how much was taken.
    fn write(&self, _data: &[u8], _nonblocking: bool) -> Result<usize, Errno> {
        Err(EBADF)
    }

    /// `O_RDONLY`, `O_WRONLY` or `O_RDWR`.
    fn access_mode(&self) -> u32;

    /// An `ioctl` the syscall layer does not answer itself; `ENOTTY` ("not a terminal": the
    /// request does not apply to this kind of file) by default.
    fn ioctl(&self, _request: u64, _argument: u64) -> Result<u64, Errno> {
        Err(ENOTTY)
    }

    /// What `poll` would report now (`events::*`). Files that never block (regular files,
    /// `/dev/null`) are always readable and writable.
    fn poll(&self) -> u32 {
        events::READABLE | events::WRITABLE
    }

    /// Whether it makes sense to wait for this file, so that an epoll takes it.
    fn can_poll(&self) -> bool {
        false
    }

    /// The queues woken when [`poll`](Self::poll)'s answer may change: always the same ones.
    fn wait_queues<'a>(&'a self, _queues: &mut Vec<&'a WaitQueue>) {}

    /// Whether writes go to the end of the file (`O_APPEND`).
    fn append(&self) -> bool {
        false
    }

    /// What `fstat` reports.
    fn stat(&self) -> Metadata;

    /// Where the file is in the tree, if it was opened through a path (for `fchmod`,
    /// `fchown`, `futimens`, `fchdir`).
    fn path(&self) -> Option<Path> {
        None
    }

    /// For one end of a pipe or FIFO: the pipe.
    fn pipe(&self) -> Option<&Arc<Pipe>> {
        None
    }

    /// For a socket: that.
    fn socket(&self) -> Option<&Socket> {
        None
    }

    /// What it keeps in the kernel's memory for a user, if that is limited (`quota`).
    fn kept(&self) -> Option<Kept> {
        None
    }

    /// For an epoll: that.
    fn epoll(&self) -> Option<&Epoll> {
        None
    }

    /// For a timer (`timerfd_create`): that.
    fn timer(&self) -> Option<&TimerFile> {
        None
    }

    /// For a process (`pidfd_open`): who it is, or was.
    fn process(&self) -> Option<Identity> {
        None
    }

    /// What it is, for a file that is nowhere in the tree and has no number of its own
    /// (`anon_inode:[eventfd]` in `/proc/<pid>/fd`).
    fn label(&self) -> Option<&'static str> {
        None
    }

    /// Moves the file position (`lseek`); files without one (pipes, terminals) refuse.
    fn seek(&self, _offset: i64, _whence: u32) -> Result<u64, Errno> {
        Err(ESPIPE)
    }

    /// Reads at `offset` without moving the file position (`pread64`).
    fn read_at(&self, _buffer: &mut [u8], _offset: u64) -> Result<usize, Errno> {
        Err(ESPIPE)
    }

    /// Writes at `offset` without moving the file position (`pwrite64`).
    fn write_at(&self, _data: &[u8], _offset: u64) -> Result<usize, Errno> {
        Err(ESPIPE)
    }

    /// Writes at the end of the file if `append`, whatever it was opened with, else at `offset`
    /// (`None`: at the file position) even with `O_APPEND` (`pwritev2`). The end is that of a
    /// regular file: the others write as usual.
    fn write_placed(
        &self,
        data: &[u8],
        offset: Option<u64>,
        _append: bool,
        nonblocking: bool,
    ) -> Result<usize, Errno> {
        match offset {
            Some(offset) => self.write_at(data, offset),
            None => self.write(data, nonblocking),
        }
    }

    /// Sets room aside for `length` bytes at `offset` (`fallocate`): writing them later cannot
    /// fail for want of space. The file grows if it ends before.
    fn allocate(&self, _offset: u64, _length: u64) -> Result<(), Errno> {
        Err(EOPNOTSUPP)
    }

    /// Changes `O_APPEND` (`F_SETFL`); for files where it makes no difference, nothing.
    fn set_append(&self, _append: bool) {}

    /// For a directory: where it is (`openat` relative to it, `fchdir`).
    fn directory(&self) -> Option<Path> {
        None
    }

    /// For a directory: `linux_dirent64` records that fit in `size` bytes (`getdents64`).
    fn read_directory(&self, _size: usize) -> Result<Vec<u8>, Errno> {
        Err(ENOTDIR)
    }

    /// Sets the size of a regular file opened for writing (`ftruncate`).
    fn truncate(&self, _size: u64) -> Result<(), Errno> {
        Err(EINVAL)
    }

    /// What `mmap` of the file maps; `ENODEV` for files that cannot be mapped.
    fn mapping(&self) -> Result<Mapping, Errno> {
        Err(ENODEV)
    }

    /// Writes what was written to the file to its disk (`fsync`, `fdatasync`). As on
    /// Linux, files that have no such operation (pipes, terminals, `/dev/null`) give
    /// `EINVAL`; files that live only in memory and do have it simply return.
    fn sync(&self) -> Result<(), Errno> {
        Err(EINVAL)
    }
}

/// What a mapping of a file shows.
pub enum Mapping {
    /// The pages of this file.
    File(InodeRef),
    /// New memory: `/dev/zero`, the old way to ask for anonymous memory.
    Zeros,
}

/// `poll` events (`include/uapi/asm-generic/poll.h`).
pub mod events {
    pub const IN: u32 = 0x1;
    pub const PRI: u32 = 0x2;
    pub const OUT: u32 = 0x4;
    pub const ERR: u32 = 0x8;
    pub const HUP: u32 = 0x10;
    pub const NVAL: u32 = 0x20;
    pub const RDNORM: u32 = 0x40;
    pub const WRNORM: u32 = 0x100;
    pub const WRBAND: u32 = 0x200;
    /// The other end of a socket sends nothing more.
    pub const RDHUP: u32 = 0x2000;

    /// What a file says of itself when there is something to read, and when there is room to
    /// write.
    pub const READABLE: u32 = IN | RDNORM;
    pub const WRITABLE: u32 = OUT | WRNORM;
    /// All of them: anything may have changed.
    pub const ANY: u32 = u32::MAX;
}

/// The metadata of a file that is not in any filesystem (a pipe, the console before
/// `/dev` existed): only what is given, the rest zero.
pub fn anonymous_metadata(mode: u32, rdev: u64, device: u64, inode: u64) -> Metadata {
    Metadata {
        inode,
        device,
        mode,
        links: 1,
        rdev,
        ..Metadata::default()
    }
}

/// An inode number for a file that is in no filesystem but has to be told apart from others (a
/// pipe, a socket). Never its address: no address of the kernel is a name for something that a program can
/// see (`docs/security.md`). This tells in which order they were made, and nothing else.
pub fn nameless_number() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The metadata of a file that is not in the tree and has nothing of its own to tell (an epoll, an
/// eventfd…): they all show the same inode, as on Linux.
pub fn nameless_metadata() -> Metadata {
    /// The device number of the internal filesystem of them, as Linux's `anon_inodefs`.
    const DEVICE: u64 = 0x0e;
    const INODE: u64 = 1;
    anonymous_metadata(0o600, 0, DEVICE, INODE)
}

/// The device a character device node stands for, by its number (Linux's numbers,
/// `Documentation/admin-guide/devices.txt`), opened with `open_flags`; `ENXIO` for one that
/// does not exist.
pub fn open_device(rdev: u64, open_flags: u32) -> Result<Arc<dyn File>, Errno> {
    match major_minor(rdev) {
        (1, 3) => Ok(Arc::new(Null)),
        (1, 5) => Ok(Arc::new(Zero { full: false })),
        (1, 7) => Ok(Arc::new(Zero { full: true })),
        (1, minor @ (8 | 9)) => Ok(Arc::new(Random { random: minor == 8 })),
        (major, minor) => crate::tty::open_device(major, minor, open_flags),
    }
}

/// Creates the device nodes in the directory `dev`, with Linux's numbers and permissions.
pub fn create_device_nodes(dev: &Path) {
    let credentials = Credentials::root();
    let nodes = [
        ("null", device(1, 3), 0o666),
        ("zero", device(1, 5), 0o666),
        ("full", device(1, 7), 0o666),
        ("random", device(1, 8), 0o666),
        ("urandom", device(1, 9), 0o666),
        ("tty", device(5, 0), 0o666),
        ("console", device(5, 1), 0o600),
        ("ptmx", device(5, 2), 0o666),
        ("ttyS0", device(4, 64), 0o660),
    ];
    for (name, rdev, permissions) in nodes {
        if let Err(error) = dev.create(
            name,
            NewNode::CharacterDevice(rdev),
            permissions,
            &credentials,
        ) {
            log::error!("cannot create /dev/{name} (errno {error})");
        }
    }
}

/// A device number from its major and minor numbers, as glibc's `makedev` packs them: the
/// low 8 bits of the minor, 12 bits of the major, then the rest of the minor and the major.
pub const fn device(major: u64, minor: u64) -> u64 {
    (minor & 0xff) | (major & 0xfff) << 8 | (minor & !0xff) << 12 | (major & !0xfff) << 32
}

/// The major and minor numbers of a device number (`major()`, `minor()`).
pub const fn major_minor(device: u64) -> (u64, u64) {
    let major = (device >> 8) & 0xfff | (device >> 32) & !0xfff;
    let minor = device & 0xff | (device >> 12) & !0xff;
    (major, minor)
}

/// One opening of a file.
pub struct OpenFile {
    pub file: Arc<dyn File>,
    /// Status flags that `fcntl(F_SETFL)` may change (`O_NONBLOCK`; `O_APPEND` is the file's).
    status: AtomicU32,
    /// The other flags it was opened with, only to be shown (`F_GETFL`).
    opened_with: u32,
    /// The epolls' watches on it, by their addresses.
    pub watches: IrqMutex<BTreeMap<usize, Arc<Watch>>>,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        epoll::file_closed(self);
    }
}

/// A place in the tree and nothing more: a file opened with `O_PATH`.
struct PlaceOnly(Path);

impl File for PlaceOnly {
    fn access_mode(&self) -> u32 {
        flags::O_RDONLY
    }

    fn stat(&self) -> Metadata {
        self.0.metadata()
    }

    fn path(&self) -> Option<Path> {
        Some(self.0.clone())
    }

    fn directory(&self) -> Option<Path> {
        self.stat().is_directory().then(|| self.0.clone())
    }
}

impl OpenFile {
    /// `opened_with`: the flags of `open`; those that only matter while opening are forgotten,
    /// as on Linux.
    pub fn new(file: Arc<dyn File>, opened_with: u32) -> Arc<Self> {
        use flags::*;
        const FORGOTTEN: u32 = O_CREAT | O_EXCL | O_NOCTTY | O_TRUNC | O_CLOEXEC;
        const ELSEWHERE: u32 = ACCESS_MODE | O_APPEND | O_NONBLOCK;
        Arc::new(Self {
            file,
            status: AtomicU32::new(opened_with & O_NONBLOCK),
            opened_with: opened_with & !(FORGOTTEN | ELSEWHERE),
            watches: IrqMutex::new(BTreeMap::new()),
        })
    }

    /// Opened with `O_PATH`: only a place in the tree.
    pub fn place(path: Path, open_flags: u32) -> Arc<Self> {
        Self::new(Arc::new(PlaceOnly(path)), open_flags)
    }

    /// Whether what is written must be on the disk before `write` returns (`O_SYNC`, or
    /// `O_DSYNC`, whose bit both have).
    pub fn is_synchronous(&self) -> bool {
        self.opened_with & flags::O_DSYNC != 0
    }

    /// Whether it was opened with `O_PATH`: it says where a file is (for `fstat`, or as the
    /// start of a path), but the file itself is not open.
    pub fn is_place(&self) -> bool {
        self.opened_with & flags::O_PATH != 0
    }

    pub fn nonblocking(&self) -> bool {
        self.status.load(Ordering::Relaxed) & flags::O_NONBLOCK != 0
    }

    /// `fcntl(F_GETFL)`: access mode and status flags.
    pub fn status_flags(&self) -> u32 {
        let append = if self.file.append() {
            flags::O_APPEND
        } else {
            0
        };
        self.file.access_mode() | append | self.status.load(Ordering::Relaxed) | self.opened_with
    }

    pub fn set_nonblocking(&self, on: bool) {
        let status = if on { flags::O_NONBLOCK } else { 0 };
        self.status.store(status, Ordering::Relaxed);
    }

    /// `fcntl(F_SETFL)`: other bits are ignored, as Linux ignores the ones it cannot change.
    pub fn set_status_flags(&self, value: u32) {
        self.set_nonblocking(value & flags::O_NONBLOCK != 0);
        self.file.set_append(value & flags::O_APPEND != 0);
    }
}

#[derive(Clone)]
pub struct Descriptor {
    pub file: Arc<OpenFile>,
    pub close_on_exec: bool,
}

/// How far root can raise that (Linux's `/proc/sys/fs/nr_open` is 16 times as much): the
/// table is copied with interrupts off.
pub const MAX_DESCRIPTORS: usize = 65536;
/// How many descriptors a process may have at first (Linux's `RLIMIT_NOFILE` soft limit).
pub const DEFAULT_DESCRIPTORS: usize = 1024;

/// A process's file descriptors. `fork` copies the table (the open files are shared).
#[derive(Clone)]
pub struct FdTable {
    slots: Vec<Option<Descriptor>>,
    /// No new descriptor gets a number from here on (`RLIMIT_NOFILE`); those there stay.
    pub limit: usize,
}

impl Default for FdTable {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            limit: DEFAULT_DESCRIPTORS,
        }
    }
}

impl FdTable {
    pub fn get(&self, fd: u64) -> Result<&Descriptor, Errno> {
        usize::try_from(fd)
            .ok()
            .and_then(|fd| self.slots.get(fd))
            .and_then(Option::as_ref)
            .ok_or(EBADF)
    }

    pub fn get_mut(&mut self, fd: u64) -> Result<&mut Descriptor, Errno> {
        usize::try_from(fd)
            .ok()
            .and_then(|fd| self.slots.get_mut(fd))
            .and_then(Option::as_mut)
            .ok_or(EBADF)
    }

    /// The open file of `fd`, to do something with it: `EBADF` for one opened with `O_PATH`
    /// (Linux's `fdget`).
    pub fn file(&self, fd: u64) -> Result<Arc<OpenFile>, Errno> {
        self.file_or_place(fd).and_then(|file| {
            if file.is_place() {
                Err(EBADF)
            } else {
                Ok(file)
            }
        })
    }

    /// The same with those opened by `O_PATH`, for what works with them too (`fdget_raw`).
    pub fn file_or_place(&self, fd: u64) -> Result<Arc<OpenFile>, Errno> {
        self.get(fd).map(|descriptor| descriptor.file.clone())
    }

    /// Puts `descriptor` at the lowest free number that is at least `minimum`.
    pub fn insert(&mut self, descriptor: Descriptor, minimum: usize) -> Result<u64, Errno> {
        let free = (minimum..self.limit)
            .find(|&fd| self.slots.get(fd).is_none_or(Option::is_none))
            .ok_or(EMFILE)?;
        self.place(free, descriptor)?;
        Ok(free as u64)
    }

    /// Puts `descriptor` at `fd`, returning what was there (for the caller to drop outside
    /// the table's lock: closing a file may wake other tasks).
    pub fn insert_at(
        &mut self,
        fd: u64,
        descriptor: Descriptor,
    ) -> Result<Option<Descriptor>, Errno> {
        let fd = usize::try_from(fd)
            .ok()
            .filter(|&fd| fd < self.limit)
            .ok_or(EBADF)?;
        let old = self.slots.get_mut(fd).and_then(Option::take);
        self.place(fd, descriptor)?;
        Ok(old)
    }

    pub fn remove(&mut self, fd: u64) -> Result<Descriptor, Errno> {
        usize::try_from(fd)
            .ok()
            .and_then(|fd| self.slots.get_mut(fd))
            .and_then(Option::take)
            .ok_or(EBADF)
    }

    /// The open descriptors, by number.
    pub fn descriptors(&self) -> impl Iterator<Item = (u64, &Descriptor)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(fd, slot)| Some((fd as u64, slot.as_ref()?)))
    }

    /// Removes the descriptors marked close-on-exec (for `execve`) and returns them.
    pub fn take_close_on_exec(&mut self) -> Vec<Descriptor> {
        self.slots
            .iter_mut()
            .filter(|slot| slot.as_ref().is_some_and(|d| d.close_on_exec))
            .filter_map(Option::take)
            .collect()
    }

    /// Removes the descriptors `range` and returns them (`close_range`).
    pub fn take_range(&mut self, range: RangeInclusive<u64>) -> Vec<Descriptor> {
        self.range_mut(range).filter_map(Option::take).collect()
    }

    /// Marks the descriptors `range` close-on-exec.
    pub fn close_range_on_exec(&mut self, range: RangeInclusive<u64>) {
        for descriptor in self.range_mut(range).flatten() {
            descriptor.close_on_exec = true;
        }
    }

    fn range_mut(
        &mut self,
        range: RangeInclusive<u64>,
    ) -> impl Iterator<Item = &mut Option<Descriptor>> {
        self.slots
            .iter_mut()
            .enumerate()
            .filter(move |(fd, _)| range.contains(&(*fd as u64)))
            .map(|(_, slot)| slot)
    }

    fn place(&mut self, fd: usize, descriptor: Descriptor) -> Result<(), Errno> {
        if self.slots.len() <= fd {
            let more = fd + 1 - self.slots.len();
            // With a high limit the table can be large.
            pressure::reserve_room(&mut self.slots, more)?;
            self.slots.resize(fd + 1, None);
        }
        self.slots[fd] = Some(descriptor);
        Ok(())
    }
}

/// Reads nothing (end of file at once) and swallows writes: `/dev/null`.
pub struct Null;

impl File for Null {
    fn stat(&self) -> Metadata {
        anonymous_metadata(mode::CHARACTER_DEVICE | 0o666, device(1, 3), 0, 0)
    }

    fn read(&self, _buffer: &mut [u8], _nonblocking: bool) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, data: &[u8], _nonblocking: bool) -> Result<usize, Errno> {
        Ok(data.len())
    }

    /// Any position is fine and stays 0, as Linux's `/dev/null`.
    fn seek(&self, _offset: i64, _whence: u32) -> Result<u64, Errno> {
        Ok(0)
    }

    fn read_at(&self, buffer: &mut [u8], _offset: u64) -> Result<usize, Errno> {
        self.read(buffer, false)
    }

    fn write_at(&self, data: &[u8], _offset: u64) -> Result<usize, Errno> {
        self.write(data, false)
    }

    fn access_mode(&self) -> u32 {
        flags::O_RDWR
    }
}

/// `/dev/zero` reads zeros and swallows writes; `/dev/full` reads zeros and is always full.
struct Zero {
    full: bool,
}

impl File for Zero {
    fn stat(&self) -> Metadata {
        let minor = if self.full { 7 } else { 5 };
        anonymous_metadata(mode::CHARACTER_DEVICE | 0o666, device(1, minor), 0, 0)
    }

    fn read(&self, buffer: &mut [u8], _nonblocking: bool) -> Result<usize, Errno> {
        buffer.fill(0);
        Ok(buffer.len())
    }

    fn mapping(&self) -> Result<Mapping, Errno> {
        if self.full {
            return Err(ENODEV);
        }
        Ok(Mapping::Zeros)
    }

    fn write(&self, data: &[u8], _nonblocking: bool) -> Result<usize, Errno> {
        if self.full && !data.is_empty() {
            return Err(ENOSPC);
        }
        Ok(data.len())
    }

    fn seek(&self, _offset: i64, _whence: u32) -> Result<u64, Errno> {
        Ok(0)
    }

    fn read_at(&self, buffer: &mut [u8], _offset: u64) -> Result<usize, Errno> {
        self.read(buffer, false)
    }

    fn write_at(&self, data: &[u8], _offset: u64) -> Result<usize, Errno> {
        self.write(data, false)
    }

    fn access_mode(&self) -> u32 {
        flags::O_RDWR
    }
}

/// `/dev/random` and `/dev/urandom`: the kernel's random generator, as `getrandom` (since
/// Linux 5.6 both never block once the generator is seeded). Writes are taken and ignored:
/// Linux mixes them in without crediting entropy.
struct Random {
    /// `/dev/random`, not `/dev/urandom`.
    random: bool,
}

impl File for Random {
    /// The generator is ready before any program runs, so there is nothing to wait for; but
    /// `/dev/random` can be waited for, as on Linux.
    fn can_poll(&self) -> bool {
        self.random
    }

    fn stat(&self) -> Metadata {
        anonymous_metadata(mode::CHARACTER_DEVICE | 0o666, device(1, 9), 0, 0)
    }

    fn read(&self, buffer: &mut [u8], _nonblocking: bool) -> Result<usize, Errno> {
        ochra_frame::random::fill(buffer);
        Ok(buffer.len())
    }

    fn write(&self, data: &[u8], _nonblocking: bool) -> Result<usize, Errno> {
        Ok(data.len())
    }

    fn seek(&self, _offset: i64, _whence: u32) -> Result<u64, Errno> {
        Ok(0)
    }

    fn read_at(&self, buffer: &mut [u8], _offset: u64) -> Result<usize, Errno> {
        self.read(buffer, false)
    }

    fn write_at(&self, data: &[u8], _offset: u64) -> Result<usize, Errno> {
        self.write(data, false)
    }

    fn access_mode(&self) -> u32 {
        flags::O_RDWR
    }
}
