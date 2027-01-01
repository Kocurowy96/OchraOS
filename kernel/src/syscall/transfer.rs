// SPDX-License-Identifier: GPL-2.0-only

//! Syscalls that move data: `read` and `write` in all their forms, and copying from one file
//! to another inside the kernel (`sendfile`, `copy_file_range`).
//!
//! All forms of `read` are one function here ([`read_into`]), and so are those of `write`
//! ([`write_from`]). The forms differ in two ways: the program gives one buffer or several,
//! and the data is at the file position or at an offset.

use alloc::vec::Vec;
use core::ops::Range;

use super::files::open_file;
use super::{SyscallResult, current, current_thread, read_u64, read_user, sockets, write_user};
use crate::errno::{EBADF, EFBIG, EINVAL, EISDIR, EOPNOTSUPP, EPIPE, EXDEV, Errno};
use crate::file::{OpenFile, flags};
use crate::limits::{self, Resource};
use crate::pressure;
use crate::signal::{self, SIGPIPE, SIGXFSZ};
use crate::socket::{Kind, Socket};
use crate::vfs::{SEEK_CUR, SEEK_SET};

/// Most bytes copied through the kernel at once. A larger `read` or `write` goes on in more
/// pieces of this size, so the caller gets all of it, as on Linux.
pub const MAX_TRANSFER: usize = 64 * 1024;
/// Linux's `MAX_RW_COUNT`: one `read` or `write` moves at most this (2 GiB less a page).
const MAX_RW_COUNT: u64 = 0x7fff_f000;
/// Linux's `UIO_MAXIOV`: most buffers in one `readv` or `writev`.
pub(super) const MAX_BUFFERS: u64 = 1024;

/// A buffer in the program's memory: its address and length.
type Buffer = (u64, u64);

/// The program's buffers, one after the other, and how far the transfer has come.
pub(super) struct Buffers {
    /// Each is cut from the front as it is used.
    list: Vec<Buffer>,
    /// The first that is not used up.
    next: usize,
}

impl Buffers {
    pub(super) fn one(address: u64, length: u64) -> Self {
        Self {
            list: alloc::vec![(address, length)],
            next: 0,
        }
    }

    /// Those in an array of `count` `struct iovec`s: `(address, length)` pairs.
    pub(super) fn vector(array: u64, count: u64) -> Result<Self, Errno> {
        if count > MAX_BUFFERS {
            return Err(EINVAL);
        }
        let mut table = pressure::buffer(count as usize * 16)?;
        read_user(&mut table, array)?;
        let word = |bytes: &[u8]| u64::from_le_bytes(bytes.try_into().expect("8 bytes"));
        let list: Vec<Buffer> = table
            .as_chunks::<16>()
            .0
            .iter()
            .map(|entry| (word(&entry[..8]), word(&entry[8..])))
            .collect();
        if list.iter().any(|&(_, length)| length > i64::MAX as u64) {
            return Err(EINVAL);
        }
        Ok(Self { list, next: 0 })
    }

    /// How much is left in all of them, at most what one call may move.
    pub(super) fn left(&self) -> u64 {
        self.list[self.next..]
            .iter()
            .fold(0u64, |sum, &(_, length)| sum.saturating_add(length))
            .min(MAX_RW_COUNT)
    }

    /// Goes through the next `length` bytes: `copy` gets each part that is in one buffer, as a
    /// range of the `length` bytes and an address. Returns how many went well before a bad
    /// address; an error only if that was none.
    pub(super) fn advance(
        &mut self,
        length: usize,
        mut copy: impl FnMut(Range<usize>, u64) -> Result<(), Errno>,
    ) -> Result<usize, Errno> {
        let mut done = 0;
        while done < length
            && let Some((address, left)) = self.list.get_mut(self.next)
        {
            let part = (length - done).min(*left as usize);
            match copy(done..done + part, *address) {
                Ok(()) => {}
                Err(error) if done == 0 => return Err(error),
                Err(_) => break,
            }
            done += part;
            *address = address.wrapping_add(part as u64);
            *left -= part as u64;
            if *left == 0 {
                self.next += 1;
            }
        }
        Ok(done)
    }
}

/// Reads from `file` into the buffers, at `offset` or (`None`) at the file position. Reads in
/// pieces; after a full piece the next one does not wait, so a file or disk gives everything
/// asked for, and a pipe or terminal what it has now (as on Linux, where a read that got some
/// bytes does not wait for more).
fn read_into(file: &OpenFile, mut buffers: Buffers, offset: Option<u64>) -> SyscallResult {
    let count = buffers.left();
    if let (Some(socket), None) = (file.file.socket(), offset) {
        // A read of nothing does not even look, as opposed to `recv`.
        if count == 0 {
            return Ok(0);
        }
        return sockets::receive(file, socket, &mut buffers, 0).map(|received| received.length);
    }
    let mut done = 0;
    loop {
        let mut bytes = pressure::transfer_buffer(((count - done) as usize).min(MAX_TRANSFER));
        let result = match offset {
            Some(offset) => file.file.read_at(&mut bytes, offset + done),
            None => file.file.read(&mut bytes, file.nonblocking() || done > 0),
        };
        let result = result.and_then(|read| {
            let given =
                buffers.advance(read, |range, address| write_user(address, &bytes[range]))?;
            Ok((given, given == bytes.len()))
        });
        match result {
            Ok((given, full)) => {
                done += given as u64;
                if !full || done == count {
                    return Ok(done);
                }
            }
            // An error after some bytes went through shows on the next call.
            Err(_) if done > 0 => return Ok(done),
            Err(error) => return Err(error),
        }
    }
}

/// Where a write goes.
#[derive(Clone, Copy, Default)]
struct Destination {
    /// `None`: the file position.
    offset: Option<u64>,
    /// To the end of the file or not, whatever `O_APPEND` says (`None`: as it says).
    append: Option<bool>,
    /// It must be on the disk before the call returns.
    sync: bool,
}

/// Writes what is in the buffers. In pieces, but all of it unless the file takes less (a
/// blocking pipe takes everything, as on Linux).
fn write_from(file: &OpenFile, mut buffers: Buffers, to: Destination) -> SyscallResult {
    if let (Some(socket), None) = (file.file.socket(), to.offset) {
        return sockets::send(file, socket, buffers, 0);
    }
    let count = buffers.left();
    let mut done = 0;
    let result = loop {
        let mut bytes = pressure::transfer_buffer(((count - done) as usize).min(MAX_TRANSFER));
        let wanted = bytes.len();
        let result = buffers
            .advance(wanted, |range, address| {
                read_user(&mut bytes[range], address)
            })
            // What was gathered before a bad buffer is still written, as on Linux.
            .and_then(|gathered| write_piece(file, &bytes[..gathered], done, to));
        match result {
            Ok(written) => {
                done += written as u64;
                if written < wanted || done == count {
                    break Ok(done);
                }
            }
            // An error after some bytes went through shows on the next call.
            Err(_) if done > 0 => break Ok(done),
            Err(error) => break Err(error),
        }
    };
    if (to.sync || file.is_synchronous()) && matches!(result, Ok(written) if written > 0) {
        file.file.sync()?;
    }
    with_signal(result)
}

/// Writes `bytes`, which come after `done` bytes that this call has written already.
fn write_piece(file: &OpenFile, bytes: &[u8], done: u64, to: Destination) -> Result<usize, Errno> {
    let nonblocking = file.nonblocking();
    let offset = to.offset.map(|offset| offset + done);
    match (to.append, offset) {
        (Some(append), _) => file.file.write_placed(bytes, offset, append, nonblocking),
        (None, Some(offset)) => file.file.write_at(bytes, offset),
        (None, None) => file.file.write(bytes, nonblocking),
    }
}

/// Two errors of writing come with a signal, which ends a program that neither ignores nor
/// handles it: `EPIPE` for a pipe that nobody reads (`man 7 pipe`), and `EFBIG` for a file
/// larger than the process may make (`RLIMIT_FSIZE`).
pub(super) fn with_signal(result: SyscallResult) -> SyscallResult {
    let signal = match result {
        Err(EPIPE) => SIGPIPE,
        Err(EFBIG) if limits::own(Resource::FileSize) != limits::INFINITY => SIGXFSZ,
        _ => return result,
    };
    raise(signal);
    result
}

/// Sends the calling thread a signal because of what it does.
pub(super) fn raise(signal: u8) {
    if let (Ok(process), Ok(thread)) = (current(), current_thread()) {
        let info = signal::from_user(&process);
        signal::send_to_thread(&process, &thread, signal, info);
    }
}

/// An offset argument; `EINVAL` for a negative one.
fn checked_offset(offset: u64) -> Result<Option<u64>, Errno> {
    if (offset as i64) < 0 {
        return Err(EINVAL);
    }
    Ok(Some(offset))
}

/// `read(fd, buf, count)`.
pub fn read(fd: u64, buffer: u64, count: u64) -> SyscallResult {
    read_into(&*open_file(fd)?, Buffers::one(buffer, count), None)
}

/// `write(fd, buf, count)`.
pub fn write(fd: u64, buffer: u64, count: u64) -> SyscallResult {
    let file = open_file(fd)?;
    write_from(&file, Buffers::one(buffer, count), Destination::default())
}

/// `pread64(fd, buf, count, offset)`: leaves the file position alone.
pub fn pread64(fd: u64, buffer: u64, count: u64, offset: u64) -> SyscallResult {
    let offset = checked_offset(offset)?;
    read_into(&*open_file(fd)?, Buffers::one(buffer, count), offset)
}

/// `pwrite64(fd, buf, count, offset)`.
pub fn pwrite64(fd: u64, buffer: u64, count: u64, offset: u64) -> SyscallResult {
    let to = Destination {
        offset: checked_offset(offset)?,
        ..Destination::default()
    };
    write_from(&*open_file(fd)?, Buffers::one(buffer, count), to)
}

/// `readv(fd, iov, iovcnt)`: one read, spread over several buffers.
pub fn readv(fd: u64, vector: u64, count: u64) -> SyscallResult {
    let file = open_file(fd)?;
    read_into(&file, Buffers::vector(vector, count)?, None)
}

/// `writev(fd, iov, iovcnt)`: writes several buffers as one.
pub fn writev(fd: u64, vector: u64, count: u64) -> SyscallResult {
    let file = open_file(fd)?;
    let buffers = Buffers::vector(vector, count)?;
    write_from(&file, buffers, Destination::default())
}

/// Flags of `preadv2` and `pwritev2` (`include/uapi/linux/fs.h`).
mod rwf {
    /// Look for the answer of a fast disk instead of waiting for its interrupt: only a hint.
    pub const HIPRI: u64 = 1;
    pub const DSYNC: u64 = 2;
    pub const SYNC: u64 = 4;
    pub const APPEND: u64 = 0x10;
    pub const NOAPPEND: u64 = 0x20;
    /// The others ask for something that a kernel or a file may not have (not to wait, not to
    /// tear the write apart…): programs then do without.
    pub const KNOWN: u64 = HIPRI | DSYNC | SYNC | APPEND | NOAPPEND;
}

/// The offset of `preadv2` and `pwritev2`: -1 means the file position.
fn offset_or_position(offset: u64) -> Result<Option<u64>, Errno> {
    if offset == u64::MAX {
        return Ok(None);
    }
    checked_offset(offset)
}

/// `preadv2(fd, iov, iovcnt, offset, flags)`, and `preadv`, which has no flags and no special
/// meaning for the offset -1.
pub fn preadv2(fd: u64, vector: u64, count: u64, offset: u64, rw_flags: u64) -> SyscallResult {
    let offset = offset_or_position(offset)?;
    let file = open_file(fd)?;
    let buffers = Buffers::vector(vector, count)?;
    if rw_flags & !rwf::KNOWN != 0 {
        return Err(EOPNOTSUPP);
    }
    read_into(&file, buffers, offset)
}

pub fn preadv(fd: u64, vector: u64, count: u64, offset: u64) -> SyscallResult {
    checked_offset(offset)?;
    preadv2(fd, vector, count, offset, 0)
}

/// `pwritev2(fd, iov, iovcnt, offset, flags)`, and `pwritev`.
pub fn pwritev2(fd: u64, vector: u64, count: u64, offset: u64, rw_flags: u64) -> SyscallResult {
    let offset = offset_or_position(offset)?;
    let file = open_file(fd)?;
    let buffers = Buffers::vector(vector, count)?;
    if rw_flags & !rwf::KNOWN != 0 {
        return Err(EOPNOTSUPP);
    }
    let append = match (rw_flags & rwf::APPEND != 0, rw_flags & rwf::NOAPPEND != 0) {
        (true, true) => return Err(EINVAL),
        (true, false) => Some(true),
        (false, true) => Some(false),
        (false, false) => None,
    };
    let to = Destination {
        offset,
        append,
        sync: rw_flags & (rwf::DSYNC | rwf::SYNC) != 0,
    };
    write_from(&file, buffers, to)
}

pub fn pwritev(fd: u64, vector: u64, count: u64, offset: u64) -> SyscallResult {
    checked_offset(offset)?;
    pwritev2(fd, vector, count, offset, 0)
}

/// Copies up to `count` bytes of `input` from byte `start` on, giving each piece to `write`
/// with how much was copied before it. Returns how much was copied.
fn copy(
    input: &OpenFile,
    start: u64,
    count: u64,
    mut write: impl FnMut(&[u8], u64) -> Result<usize, Errno>,
) -> SyscallResult {
    let mut done = 0;
    while done < count {
        let mut bytes = pressure::transfer_buffer(((count - done) as usize).min(MAX_TRANSFER));
        let result = match input.file.read_at(&mut bytes, start + done) {
            Ok(0) => break,
            Ok(read) => write(&bytes[..read], done).map(|written| (written, written == read)),
            Err(error) => Err(error),
        };
        match result {
            Ok((written, whole)) => {
                done += written as u64;
                if !whole {
                    break;
                }
            }
            Err(_) if done > 0 => break,
            Err(error) => return Err(error),
        }
    }
    Ok(done)
}

/// The offset that `address` points to, where a copy is to start; `None` for NULL, which
/// means the file position.
fn read_offset(address: u64) -> Result<Option<u64>, Errno> {
    match address {
        0 => Ok(None),
        _ => checked_offset(read_u64(address)?),
    }
}

/// Where in `file` the copy starts.
fn start_in(file: &OpenFile, offset: Option<u64>) -> Result<u64, Errno> {
    offset.map_or_else(|| file.file.seek(0, SEEK_CUR), Ok)
}

/// After the copy: stores where the next one starts.
fn store_end(file: &OpenFile, address: u64, end: u64) -> Result<(), Errno> {
    if address == 0 {
        file.file.seek(end as i64, SEEK_SET)?;
        return Ok(());
    }
    write_user(address, &end.to_le_bytes())
}

/// `sendfile(out_fd, in_fd, offset, count)`: copies from a file to anything that can be
/// written, without a detour through the program.
pub fn sendfile(out_fd: u64, in_fd: u64, offset: u64, count: u64) -> SyscallResult {
    let input = open_file(in_fd)?;
    let output = open_file(out_fd)?;
    if output.file.access_mode() == flags::O_RDONLY {
        return Err(EBADF);
    }
    // Linux: what has no position (a pipe, a terminal) cannot be the source.
    let start = start_in(&input, read_offset(offset)?).map_err(|_| EINVAL)?;
    if output.file.append() {
        return Err(EINVAL);
    }
    let result = copy(&input, start, count.min(MAX_RW_COUNT), |bytes, _| {
        output.file.write(bytes, output.nonblocking())
    });
    let for_messages = |socket: &Socket| socket.kind() != Kind::Stream;
    let copied = if output.file.socket().is_some_and(for_messages) {
        // For these `EPIPE` comes without a signal.
        result?
    } else {
        with_signal(result)?
    };
    store_end(&input, offset, start + copied)?;
    Ok(copied)
}

/// `copy_file_range(fd_in, off_in, fd_out, off_out, len, flags)`: copies between two regular
/// files of one filesystem.
pub fn copy_file_range(
    in_fd: u64,
    in_offset: u64,
    out_fd: u64,
    out_offset: u64,
    count: u64,
    copy_flags: u64,
) -> SyscallResult {
    let input = open_file(in_fd)?;
    let output = open_file(out_fd)?;
    let (from, to) = (read_offset(in_offset)?, read_offset(out_offset)?);
    if copy_flags != 0 {
        return Err(EINVAL);
    }
    let (source, target) = (input.file.stat(), output.file.stat());
    if source.is_directory() || target.is_directory() {
        return Err(EISDIR);
    }
    if !source.is_regular() || !target.is_regular() {
        return Err(EINVAL);
    }
    if input.file.access_mode() == flags::O_WRONLY
        || output.file.access_mode() == flags::O_RDONLY
        || output.file.append()
    {
        return Err(EBADF);
    }
    if source.device != target.device {
        return Err(EXDEV);
    }
    let (from, to) = (start_in(&input, from)?, start_in(&output, to)?);
    // Only what there is counts for whether the ranges overlap.
    let count = count
        .min(source.size.saturating_sub(from))
        .min(MAX_RW_COUNT);
    if source.inode == target.inode && from < to + count && to < from + count {
        return Err(EINVAL);
    }
    let copied = with_signal(copy(&input, from, count, |bytes, done| {
        output.file.write_at(bytes, to + done)
    }))?;
    store_end(&input, in_offset, from + copied)?;
    store_end(&output, out_offset, to + copied)?;
    Ok(copied)
}
