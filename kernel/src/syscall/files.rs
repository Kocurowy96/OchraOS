// SPDX-License-Identifier: GPL-2.0-only

//! File descriptor syscalls: seeking, directory listings, closing, duplicating, pipes, and
//! what else is done to an open file. Reading and writing are in `transfer.rs`.

use alloc::sync::Arc;

use log::debug;

use super::transfer::{MAX_TRANSFER, with_signal};
use super::{SyscallResult, current, current_thread, read_user, write_user};
use crate::errno::{EBADF, EINVAL, EISDIR, ENODEV, ENOTTY, EOPNOTSUPP, ESPIPE, Errno};
use crate::file::{Descriptor, File, OpenFile, flags};
use crate::limits::{self, Resource};
use crate::{pipe, pressure};

/// The open file of descriptor `fd`; `EBADF` for one opened with `O_PATH`.
pub(super) fn open_file(fd: u64) -> Result<Arc<OpenFile>, Errno> {
    match current() {
        Ok(process) => process.files.lock().file(fd),
        // The built-in ring 3 self-tests have no process; they write to the console.
        Err(_) if fd == 1 || fd == 2 => Ok(OpenFile::new(crate::tty::console_file(), 0)),
        Err(_) => Err(EBADF),
    }
}

/// `lseek(fd, offset, whence)`.
pub fn lseek(fd: u64, offset: u64, whence: u64) -> SyscallResult {
    let file = open_file(fd)?;
    let whence = u32::try_from(whence).map_err(|_| EINVAL)?;
    file.file.seek(offset as i64, whence)
}

/// `ftruncate(fd, length)`: the file must be open for writing.
pub fn ftruncate(fd: u64, length: u64) -> SyscallResult {
    if (length as i64) < 0 {
        return Err(EINVAL);
    }
    let file = open_file(fd)?;
    with_signal(file.file.truncate(length).map(|()| 0))
}

/// `fallocate(fd, mode, offset, len)`: sets room aside for a part of a file, which grows if it
/// ends before. The other modes (not to grow, to make holes…) are not there yet.
pub fn fallocate(fd: u64, mode: u64, offset: u64, length: u64) -> SyscallResult {
    let file = open_file(fd)?;
    if (offset as i64) < 0 || length as i64 <= 0 {
        return Err(EINVAL);
    }
    if mode != 0 {
        return Err(EOPNOTSUPP);
    }
    if file.file.access_mode() == flags::O_RDONLY {
        return Err(EBADF);
    }
    let metadata = file.file.stat();
    if file.file.pipe().is_some() {
        return Err(ESPIPE);
    }
    if metadata.is_directory() {
        return Err(EISDIR);
    }
    if !metadata.is_regular() {
        return Err(ENODEV);
    }
    with_signal(file.file.allocate(offset, length).map(|()| 0))
}

/// `fadvise64(fd, offset, len, advice)`: how the program is going to read the file. The
/// advice is checked and not used.
pub fn fadvise64(fd: u64, _offset: u64, length: u64, advice: u64) -> SyscallResult {
    /// The largest of the `POSIX_FADV_…` numbers.
    const POSIX_FADV_NOREUSE: u64 = 5;
    let file = open_file(fd)?;
    if file.file.pipe().is_some() {
        return Err(ESPIPE);
    }
    if (length as i64) < 0 || advice > POSIX_FADV_NOREUSE {
        return Err(EINVAL);
    }
    Ok(0)
}

/// `fsync(fd)` and `fdatasync(fd)`: the file writes back what was written to it (a block
/// device its disk's cache; files in memory have nothing to do).
pub fn fsync(fd: u64) -> SyscallResult {
    open_file(fd)?.file.sync()?;
    Ok(0)
}

/// `syncfs(fd)`: writes back the filesystem the file is on. Those in memory have nothing to
/// write (block device nodes live in the `/dev` tmpfs, whose `syncfs` does not touch the
/// disks, as on Linux).
pub fn syncfs(fd: u64) -> SyscallResult {
    let file = open_file(fd)?;
    if let Some(path) = file.file.path()
        && let Some(superblock) = &path.mount.superblock
    {
        superblock.sync()?;
    }
    Ok(0)
}

/// `sync()`: every filesystem and every disk's cache is written back. It cannot fail (as
/// on Linux, errors are only logged).
pub fn sync() -> SyscallResult {
    crate::fs::sync_all();
    Ok(0)
}

/// `getdents64(fd, dirp, count)`: directory entries as `linux_dirent64` records; 0 at the
/// end of the directory.
pub fn getdents64(fd: u64, buffer: u64, count: u64) -> SyscallResult {
    let file = open_file(fd)?;
    let size = (count.min(u64::from(u32::MAX))) as usize;
    let records = file.file.read_directory(size.min(MAX_TRANSFER))?;
    write_user(buffer, &records)?;
    Ok(records.len() as u64)
}

/// `close(fd)`.
pub fn close(fd: u64) -> SyscallResult {
    let process = current()?;
    let descriptor = process.files.lock().remove(fd)?;
    // Dropped outside the table's lock: closing a pipe end wakes the other side.
    drop(descriptor);
    Ok(0)
}

/// `close_range(first, last, flags)`: closes every descriptor from `first` to `last`, or with
/// `CLOSE_RANGE_CLOEXEC` marks them close-on-exec.
pub fn close_range(first: u64, last: u64, range_flags: u64) -> SyscallResult {
    /// Stop sharing the table with other threads first. It is never shared yet.
    const CLOSE_RANGE_UNSHARE: u64 = 2;
    const CLOSE_RANGE_CLOEXEC: u64 = 4;
    // The numbers are `unsigned int`s.
    let (first, last) = (u64::from(first as u32), u64::from(last as u32));
    if range_flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 || first > last {
        return Err(EINVAL);
    }
    let process = current()?;
    if range_flags & CLOSE_RANGE_CLOEXEC != 0 {
        process.files.lock().close_range_on_exec(first..=last);
        return Ok(0);
    }
    let closed = process.files.lock().take_range(first..=last);
    // Outside the table's lock, as in `close`.
    drop(closed);
    Ok(0)
}

/// `ioctl(fd, request, argp)`: the requests about any descriptor here, the rest by the
/// file (terminals answer most).
pub fn ioctl(fd: u64, request: u64, argument: u64) -> SyscallResult {
    // The request is an `unsigned int`: C libraries pass it as an `int`, so one with the top
    // bit set (`TIOCGPTN`, 0x80045430) arrives sign-extended.
    let request = u64::from(request as u32);
    /// Set or clear `O_NONBLOCK` (`int *argp`).
    const FIONBIO: u64 = 0x5421;
    /// Clear or set close-on-exec.
    const FIONCLEX: u64 = 0x5450;
    const FIOCLEX: u64 = 0x5451;
    /// Make the file a copy of another that shares its blocks (`cp --reflink`).
    const FICLONE: u64 = 0x4004_9409;
    match request {
        FIOCLEX | FIONCLEX => {
            let process = current()?;
            process.files.lock().get_mut(fd)?.close_on_exec = request == FIOCLEX;
            Ok(0)
        }
        FIONBIO => {
            let file = open_file(fd)?;
            let mut bytes = [0; 4];
            read_user(&mut bytes, argument)?;
            let on = i32::from_le_bytes(bytes) != 0;
            file.set_nonblocking(on);
            Ok(0)
        }
        FICLONE => {
            // Sharing blocks between files: no filesystem here can.
            let (target, source) = (open_file(fd)?, open_file(argument)?);
            let regular = [target, source]
                .iter()
                .all(|file| file.file.stat().is_regular());
            Err(if regular { EOPNOTSUPP } else { EINVAL })
        }
        _ => {
            let file = open_file(fd)?;
            let result = file.file.ioctl(request, argument);
            if result == Err(ENOTTY) {
                debug!("ioctl {request:#x} on fd {fd}: not for this file");
            }
            result
        }
    }
}

/// `pipe2(pipefd, flags)` (and `pipe`, with no flags): writes the read end's and the write
/// end's descriptor numbers as two `int`s.
pub fn pipe2(descriptors: u64, pipe_flags: u64) -> SyscallResult {
    let allowed = u64::from(flags::O_CLOEXEC | flags::O_NONBLOCK);
    if pipe_flags & !allowed != 0 {
        return Err(EINVAL);
    }
    pressure::check()?;
    let [reader, writer] = pipe::pipe()?;
    insert_two(reader, writer, pipe_flags as u32, descriptors)
}

/// Gives the program two files that belong together (a pipe, a pair of sockets), opened with the
/// flags `status`, and writes their numbers as two `int`s. Both or none.
pub(super) fn insert_two(
    first: Arc<dyn File>,
    second: Arc<dyn File>,
    status: u32,
    descriptors: u64,
) -> SyscallResult {
    let close_on_exec = status & flags::O_CLOEXEC != 0;
    let process = current()?;
    let (first_fd, second_fd) = {
        let mut table = process.files.lock();
        let first_fd = table.insert(
            Descriptor {
                file: OpenFile::new(first, status),
                close_on_exec,
            },
            0,
        )?;
        let second_fd = match table.insert(
            Descriptor {
                file: OpenFile::new(second, status),
                close_on_exec,
            },
            0,
        ) {
            Ok(fd) => fd,
            Err(error) => {
                let _ = table.remove(first_fd);
                return Err(error);
            }
        };
        (first_fd, second_fd)
    };
    let mut numbers = [0; 8];
    numbers[..4].copy_from_slice(&(first_fd as u32).to_le_bytes());
    numbers[4..].copy_from_slice(&(second_fd as u32).to_le_bytes());
    if let Err(error) = write_user(descriptors, &numbers) {
        // Linux leaves no descriptors behind when it cannot report them.
        let mut table = process.files.lock();
        let ends = (table.remove(first_fd), table.remove(second_fd));
        drop(table);
        drop(ends);
        return Err(error);
    }
    Ok(0)
}

/// Duplicates `fd` to the lowest free number at least `minimum`.
fn duplicate(fd: u64, minimum: usize, close_on_exec: bool) -> SyscallResult {
    let process = current()?;
    let mut table = process.files.lock();
    let file = table.file_or_place(fd)?;
    table.insert(
        Descriptor {
            file,
            close_on_exec,
        },
        minimum,
    )
}

/// `dup(oldfd)`.
pub fn dup(fd: u64) -> SyscallResult {
    duplicate(fd, 0, false)
}

/// `dup2(oldfd, newfd)`: like `dup3` without flags, but `oldfd == newfd` is fine.
pub fn dup2(old: u64, new: u64) -> SyscallResult {
    if old == new {
        current()?.files.lock().get(old)?;
        return Ok(new);
    }
    dup3(old, new, 0)
}

/// `dup3(oldfd, newfd, flags)`: makes `newfd` refer to `oldfd`'s file, closing what
/// `newfd` referred to.
pub fn dup3(old: u64, new: u64, dup_flags: u64) -> SyscallResult {
    if old == new || dup_flags & !u64::from(flags::O_CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    let process = current()?;
    let replaced = {
        let mut table = process.files.lock();
        let file = table.file_or_place(old)?;
        let descriptor = Descriptor {
            file,
            close_on_exec: dup_flags != 0,
        };
        table.insert_at(new, descriptor)?
    };
    // Closed outside the lock, as in `close`.
    drop(replaced);
    Ok(new)
}

/// `fcntl(fd, cmd, arg)`: duplicating, the close-on-exec flag, the status flags and the size
/// of a pipe.
pub fn fcntl(fd: u64, command: u64, argument: u64) -> SyscallResult {
    const F_DUPFD: u64 = 0;
    const F_GETFD: u64 = 1;
    const F_SETFD: u64 = 2;
    const F_GETFL: u64 = 3;
    const F_SETFL: u64 = 4;
    const F_DUPFD_CLOEXEC: u64 = 1030;
    const F_SETPIPE_SZ: u64 = 1031;
    const F_GETPIPE_SZ: u64 = 1032;
    /// The only descriptor flag: close on exec.
    const FD_CLOEXEC: u64 = 1;
    let process = current()?;
    match command {
        F_DUPFD | F_DUPFD_CLOEXEC => {
            let minimum = usize::try_from(argument)
                .ok()
                .filter(|&minimum| (minimum as u64) < limits::own(Resource::Descriptors))
                .ok_or(EINVAL)?;
            drop(process);
            duplicate(fd, minimum, command == F_DUPFD_CLOEXEC)
        }
        F_GETFD => {
            let table = process.files.lock();
            Ok(u64::from(table.get(fd)?.close_on_exec))
        }
        F_SETFD => {
            let mut table = process.files.lock();
            table.get_mut(fd)?.close_on_exec = argument & FD_CLOEXEC != 0;
            Ok(0)
        }
        F_GETFL => {
            let file = process.files.lock().file_or_place(fd)?;
            Ok(u64::from(file.status_flags()))
        }
        F_SETFL => {
            let file = process.files.lock().file(fd)?;
            file.set_status_flags(argument as u32);
            Ok(0)
        }
        F_GETPIPE_SZ | F_SETPIPE_SZ => {
            let file = process.files.lock().file(fd)?;
            let pipe = file.file.pipe().ok_or(EBADF)?;
            if command == F_GETPIPE_SZ {
                return Ok(pipe.capacity() as u64);
            }
            let is_root = current_thread()?.credentials.lock().is_root();
            // An `unsigned int`.
            let capacity = pipe.set_capacity(argument as u32 as usize, is_root)?;
            Ok(capacity as u64)
        }
        _ => {
            process.files.lock().file(fd)?;
            debug!("fcntl command {command} is not implemented");
            Err(EINVAL)
        }
    }
}
