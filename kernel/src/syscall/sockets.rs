// SPDX-License-Identifier: GPL-2.0-only

//! Sockets (`man 2 socketpair`, `man 7 unix`), so far only pairs of them: sending and receiving in
//! all their forms, `shutdown`, and what can be asked about a socket. What a pair does is in
//! `crate::socket`.
//!
//! `read` and `write` on a socket come here, too ([`receive`], [`send`]): a message has to go in
//! one piece, which the usual way through `transfer.rs` does not promise.
//!
//! **What is not there yet is refused.** A message may carry descriptors (`SCM_RIGHTS`) or the
//! sender's credentials (`SCM_CREDENTIALS`), and an option asks for the latter (`SO_PASSCRED`). A
//! program that is told "sent" counts on them: so these calls fail, and nothing of the message
//! arrives.

use alloc::string::String;
use alloc::vec::Vec;

use super::files::{insert_two, open_file};
use super::paths::{self, AT_FDCWD};
use super::transfer::{Buffers, MAX_BUFFERS, MAX_TRANSFER, raise};
use super::{SyscallResult, current, read_user, write_user};
use crate::errno::{
    EAFNOSUPPORT, ECONNREFUSED, EFAULT, EINVAL, EISCONN, EMSGSIZE, ENOBUFS, ENOENT, ENOPROTOOPT,
    ENOTCONN, ENOTSOCK, EOPNOTSUPP, EPROTONOSUPPORT, ESOCKTNOSUPPORT, Errno,
};
use crate::file::{OpenFile, flags};
use crate::pressure;
use crate::signal::SIGPIPE;
use crate::socket::{self, CAPACITY, Kind, LONGEST_MESSAGE, PIECE, Refusal, Socket};
use crate::vfs::Access;

/// The only family of sockets there is: those within one machine.
const AF_UNIX: u16 = 1;

/// Flags of sending and receiving (`include/linux/socket.h`). Linux ignores those it does not
/// know; so the ones that are not here only ask for what does not matter for a pair.
mod message {
    /// One byte that overtakes the others. Linux has it for streams, and hardly anyone uses it.
    pub const OOB: u64 = 1;
    pub const PEEK: u64 = 2;
    pub const TRUNC: u64 = 0x20;
    pub const DONTWAIT: u64 = 0x40;
    pub const WAITALL: u64 = 0x100;
    pub const NOSIGNAL: u64 = 0x4000;
    pub const CMSG_CLOEXEC: u64 = 0x4000_0000;
}

/// Runs `work` with the socket behind `fd`.
fn with_socket<T>(
    fd: u64,
    work: impl FnOnce(&OpenFile, &Socket) -> Result<T, Errno>,
) -> Result<T, Errno> {
    let file = open_file(fd)?;
    let socket = file.file.socket().ok_or(ENOTSOCK)?;
    work(&file, socket)
}

/// `socketpair(domain, type, protocol, sv)`: two sockets that are connected to each other.
pub fn socketpair(family: u64, kind: u64, protocol: u64, descriptors: u64) -> SyscallResult {
    /// Kinds have a number below this (`SOCK_MAX`), and flags are beyond the lowest four bits.
    const KINDS: u32 = 11;
    const KIND_MASK: u32 = 0xf;
    let (family, kind, protocol) = (family as u32, kind as u32, protocol as u32);
    // The same bits as `SOCK_CLOEXEC` and `SOCK_NONBLOCK`.
    let status = kind & !KIND_MASK;
    if status & !(flags::O_CLOEXEC | flags::O_NONBLOCK) != 0 {
        return Err(EINVAL);
    }
    if family != u32::from(AF_UNIX) {
        return Err(EAFNOSUPPORT);
    }
    if kind & KIND_MASK >= KINDS {
        return Err(EINVAL);
    }
    if protocol != 0 && protocol != u32::from(AF_UNIX) {
        return Err(EPROTONOSUPPORT);
    }
    let kind = match kind & KIND_MASK {
        1 => Kind::Stream,
        // `SOCK_RAW` makes no difference within one machine.
        2 | 3 => Kind::Datagram,
        5 => Kind::SeqPacket,
        _ => return Err(ESOCKTNOSUPPORT),
    };
    pressure::check()?;
    let [first, second] = socket::pair(kind, &*current()?)?;
    insert_two(first, second, status, descriptors)
}

/// What came in.
pub(super) struct Received {
    pub length: u64,
    /// `MSG_TRUNC` if the message was longer than the buffers.
    flags: u64,
}

impl Received {
    fn bytes(length: u64) -> Self {
        Self { length, flags: 0 }
    }
}

/// Receives into `buffers`, for every call that does.
pub(super) fn receive(
    file: &OpenFile,
    socket: &Socket,
    buffers: &mut Buffers,
    receive_flags: u64,
) -> Result<Received, Errno> {
    if receive_flags & message::OOB != 0 {
        return Err(EOPNOTSUPP);
    }
    let nonblocking = file.nonblocking() || receive_flags & message::DONTWAIT != 0;
    match socket.kind() {
        Kind::Stream => {
            receive_bytes(socket, buffers, receive_flags, nonblocking).map(Received::bytes)
        }
        Kind::Datagram | Kind::SeqPacket => {
            receive_message(socket, buffers, receive_flags, nonblocking)
        }
    }
}

/// Bytes of a stream: what is there, or with `MSG_WAITALL` as much as was asked for.
fn receive_bytes(
    socket: &Socket,
    buffers: &mut Buffers,
    receive_flags: u64,
    nonblocking: bool,
) -> SyscallResult {
    let keep = receive_flags & message::PEEK != 0;
    let all = receive_flags & message::WAITALL != 0;
    let wanted = buffers.left();
    if wanted == 0 {
        // Linux waits for something even then.
        return socket.wait_for_data(nonblocking).map(|_| 0);
    }
    let mut done = 0;
    while done < wanted {
        let reading = socket.only_reader();
        let skip = if keep { done as usize } else { 0 };
        let there = socket.available().saturating_sub(skip);
        if there == 0 {
            drop(reading);
            // Who looks without taking would find the same bytes again.
            if done > 0 && (keep || !all) {
                break;
            }
            match socket.wait_for_data(nonblocking) {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) if done > 0 => break,
                Err(error) => return Err(error),
            }
        }
        let length = there.min((wanted - done) as usize).min(MAX_TRANSFER);
        let mut bytes = pressure::transfer_buffer(length);
        let count = socket.peek(skip, &mut bytes);
        // Only what has arrived is taken: after a bad address the rest can still be read.
        let given = match buffers.advance(count, |range, at| write_user(at, &bytes[range])) {
            Ok(given) => given,
            Err(_) if done > 0 => break,
            Err(error) => return Err(error),
        };
        if !keep {
            socket.consume(given);
        }
        done += given as u64;
        if given < count {
            break;
        }
    }
    Ok(done)
}

/// One message, and only one, however much room there is.
fn receive_message(
    socket: &Socket,
    buffers: &mut Buffers,
    receive_flags: u64,
    nonblocking: bool,
) -> Result<Received, Errno> {
    let keep = receive_flags & message::PEEK != 0;
    let wanted = buffers.left();
    while let Some(length) = socket.wait_for_data(nonblocking)? {
        let mut bytes = pressure::buffer((length as u64).min(wanted) as usize)?;
        let Some(count) = socket.take_message(&mut bytes, length, keep) else {
            continue;
        };
        // Here Linux, too, has taken the message already when it finds a bad address.
        if buffers.advance(count, |range, at| write_user(at, &bytes[range]))? < count {
            return Err(EFAULT);
        }
        let cut = count < length;
        return Ok(Received {
            length: if receive_flags & message::TRUNC != 0 {
                length as u64
            } else {
                count as u64
            },
            flags: if cut { message::TRUNC } else { 0 },
        });
    }
    Ok(Received::bytes(0))
}

/// Sends what is in the buffers, for every call that does.
pub(super) fn send(
    file: &OpenFile,
    socket: &Socket,
    mut buffers: Buffers,
    send_flags: u64,
) -> SyscallResult {
    if send_flags & message::OOB != 0 {
        return Err(EOPNOTSUPP);
    }
    let nonblocking = file.nonblocking() || send_flags & message::DONTWAIT != 0;
    if socket.kind() == Kind::Stream {
        return send_bytes(socket, buffers, send_flags, nonblocking);
    }
    let length = buffers.left() as usize;
    // Before any memory is taken for it.
    if length > LONGEST_MESSAGE {
        return Err(EMSGSIZE);
    }
    let mut bytes = pressure::buffer(length)?;
    if buffers.advance(length, |range, at| read_user(&mut bytes[range], at))? < length {
        return Err(EFAULT);
    }
    match socket.send(&bytes, nonblocking) {
        Ok(()) => Ok(length as u64),
        Err(refusal) => Err(refused(&refusal, send_flags)),
    }
}

/// The error for a program that could not send, and the signal that comes with some of them.
fn refused(refusal: &Refusal, send_flags: u64) -> Errno {
    if refusal.signal && send_flags & message::NOSIGNAL == 0 {
        raise(SIGPIPE);
    }
    refusal.error
}

/// Bytes for a stream: all of them, or as many as fit now.
fn send_bytes(
    socket: &Socket,
    mut buffers: Buffers,
    send_flags: u64,
    nonblocking: bool,
) -> SyscallResult {
    let count = buffers.left();
    let mut done = 0;
    loop {
        let mut bytes = pressure::transfer_buffer(((count - done) as usize).min(PIECE));
        let wanted = bytes.len();
        let gathered = match buffers.advance(wanted, |range, at| read_user(&mut bytes[range], at)) {
            Ok(gathered) => gathered,
            Err(_) if done > 0 => return Ok(done),
            Err(error) => return Err(error),
        };
        match socket.send(&bytes[..gathered], nonblocking) {
            Ok(()) => done += gathered as u64,
            // What went before counts; the error shows on the next call.
            Err(_) if done > 0 => return Ok(done),
            Err(refusal) => return Err(refused(&refusal, send_flags)),
        }
        if gathered < wanted || done == count {
            return Ok(done);
        }
    }
}

/// Checks the address that a message is to go to, as a pair has its partner already.
fn check_destination(socket: &Socket, address: &[u8]) -> Result<(), Errno> {
    /// `struct sockaddr_un`: the family (2 bytes) and a path.
    const LONGEST: usize = 110;
    match socket.kind() {
        Kind::Stream => return Err(EISCONN),
        // Linux does not even look at it.
        Kind::SeqPacket => return Ok(()),
        Kind::Datagram => {}
    }
    let (family, path) = address.split_first_chunk::<2>().ok_or(EINVAL)?;
    if path.is_empty() || address.len() > LONGEST || u16::from_le_bytes(*family) != AF_UNIX {
        return Err(EINVAL);
    }
    // One that starts with 0 is the name of a socket that is in no directory.
    let name = path.split(|&byte| byte == 0).next().unwrap_or_default();
    if !name.is_empty() {
        let name = String::from_utf8(name.to_vec()).map_err(|_| ENOENT)?;
        let found = paths::lookup(AT_FDCWD, &name, true)?;
        found.may_access(&found.metadata(), &paths::credentials()?, Access::WRITE)?;
    }
    // No socket has a name yet, so nobody is there.
    Err(ECONNREFUSED)
}

/// Reads an address of `length` bytes from the program; none if the pointer is NULL.
fn read_address(address: u64, length: i32) -> Result<Vec<u8>, Errno> {
    /// `struct sockaddr_storage`: as long as an address of any family.
    const LONGEST: i32 = 128;
    if address == 0 {
        return Ok(Vec::new());
    }
    if !(0..=LONGEST).contains(&length) {
        return Err(EINVAL);
    }
    let mut bytes = alloc::vec![0; length as usize];
    read_user(&mut bytes, address)?;
    Ok(bytes)
}

/// Gives the program an address, as much of it as it has room for, and its real length. The
/// `int` at `length` says how much room there is.
fn write_address(address: u64, length: u64, value: &[u8]) -> Result<(), Errno> {
    let room = usize::try_from(read_int(length)?).map_err(|_| EINVAL)?;
    write_user(address, &value[..room.min(value.len())])?;
    write_user(length, &(value.len() as u32).to_le_bytes())
}

fn read_int(address: u64) -> Result<i32, Errno> {
    let mut bytes = [0; 4];
    read_user(&mut bytes, address)?;
    Ok(i32::from_le_bytes(bytes))
}

/// `sendto(fd, buf, len, flags, dest_addr, addrlen)`, and `send`, which the C library makes of it.
pub fn sendto(
    fd: u64,
    buffer: u64,
    length: u64,
    send_flags: u64,
    address: u64,
    address_length: u64,
) -> SyscallResult {
    with_socket(fd, |file, socket| {
        let address = read_address(address, address_length as i32)?;
        if !address.is_empty() {
            check_destination(socket, &address)?;
        }
        send(file, socket, Buffers::one(buffer, length), send_flags)
    })
}

/// `recvfrom(fd, buf, len, flags, src_addr, addrlen)`, and `recv`.
pub fn recvfrom(
    fd: u64,
    buffer: u64,
    length: u64,
    receive_flags: u64,
    address: u64,
    address_length: u64,
) -> SyscallResult {
    with_socket(fd, |file, socket| {
        let received = receive(
            file,
            socket,
            &mut Buffers::one(buffer, length),
            receive_flags,
        )?;
        if address != 0 {
            // The sender has no name.
            write_address(address, address_length, &[])?;
        }
        Ok(received.length)
    })
}

/// `struct msghdr`: where a message is, and what comes with it.
struct Header {
    name: u64,
    name_length: i32,
    buffers: Buffers,
    control: u64,
    control_length: u64,
}

impl Header {
    /// Its size, and where the fields are that the kernel fills in.
    const SIZE: usize = 56;
    const NAME_LENGTH: u64 = 8;
    const CONTROL_LENGTH: u64 = 40;
    const FLAGS: u64 = 48;

    fn read(address: u64) -> Result<Self, Errno> {
        let mut bytes = [0; Self::SIZE];
        read_user(&mut bytes, address)?;
        let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
        let name = word(0);
        // Without a name its length does not matter.
        let name_length = if name == 0 { 0 } else { word(8) as i32 };
        if name_length < 0 {
            return Err(EINVAL);
        }
        // `readv` says `EINVAL` to too many.
        if word(24) > MAX_BUFFERS {
            return Err(EMSGSIZE);
        }
        Ok(Self {
            name,
            name_length,
            buffers: Buffers::vector(word(16), word(24))?,
            control: word(32),
            control_length: word(40),
        })
    }
}

/// Refuses what cannot be sent along with a message yet.
fn check_control(address: u64, length: u64) -> Result<(), Errno> {
    /// `struct cmsghdr`: the length with this header (8 bytes), the level and the type (4 each).
    const HEADER: usize = 16;
    /// Linux's `optmem_max`: more control data than this is never sent.
    const LARGEST: u64 = 128 * 1024;
    const SOL_SOCKET: u32 = 1;
    const SCM_RIGHTS: u32 = 1;
    const SCM_CREDENTIALS: u32 = 2;
    if length > LARGEST {
        return Err(ENOBUFS);
    }
    let mut control = pressure::buffer(length as usize)?;
    read_user(&mut control, address)?;
    let mut rest = control.as_slice();
    while let Some((header, _)) = rest.split_first_chunk::<HEADER>() {
        let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().expect("4 bytes"));
        let length = u64::from_le_bytes(header[..8].try_into().expect("8 bytes"));
        let length = usize::try_from(length).map_err(|_| EINVAL)?;
        if !(HEADER..=rest.len()).contains(&length) {
            return Err(EINVAL);
        }
        // What is for other levels is none of the socket's business.
        if word(8) == SOL_SOCKET {
            match word(12) {
                // No descriptor at all: nothing is lost.
                SCM_RIGHTS if length < HEADER + 4 => {}
                SCM_RIGHTS | SCM_CREDENTIALS => return Err(EOPNOTSUPP),
                _ => return Err(EINVAL),
            }
        }
        rest = rest.get(length.next_multiple_of(8)..).unwrap_or_default();
    }
    Ok(())
}

/// `sendmsg(fd, msg, flags)`.
pub fn sendmsg(fd: u64, header: u64, send_flags: u64) -> SyscallResult {
    with_socket(fd, |file, socket| {
        let header = Header::read(header)?;
        let address = read_address(header.name, header.name_length.min(128))?;
        check_control(header.control, header.control_length)?;
        if !address.is_empty() {
            check_destination(socket, &address)?;
        }
        send(file, socket, header.buffers, send_flags)
    })
}

/// `recvmsg(fd, msg, flags)`.
pub fn recvmsg(fd: u64, address: u64, receive_flags: u64) -> SyscallResult {
    with_socket(fd, |file, socket| {
        let mut header = Header::read(address)?;
        let received = receive(file, socket, &mut header.buffers, receive_flags)?;
        if header.name != 0 {
            write_address(header.name, address + Header::NAME_LENGTH, &[])?;
        }
        let answer = received.flags | receive_flags & message::CMSG_CLOEXEC;
        write_user(address + Header::FLAGS, &(answer as u32).to_le_bytes())?;
        // Nothing ever comes with a message yet.
        write_user(address + Header::CONTROL_LENGTH, &0u64.to_le_bytes())?;
        Ok(received.length)
    })
}

/// `shutdown(fd, how)`.
pub fn shutdown(fd: u64, how: u64) -> SyscallResult {
    with_socket(fd, |_, socket| {
        let (receiving, sending) = match how as u32 {
            0 => (true, false),
            1 => (false, true),
            2 => (true, true),
            _ => return Err(EINVAL),
        };
        socket.shut_down(receiving, sending);
        Ok(0)
    })
}

/// The address of a socket that has no name: only the family.
const NO_NAME: [u8; 2] = AF_UNIX.to_le_bytes();

/// `getsockname(fd, addr, addrlen)`.
pub fn getsockname(fd: u64, address: u64, length: u64) -> SyscallResult {
    with_socket(fd, |_, _| {
        write_address(address, length, &NO_NAME)?;
        Ok(0)
    })
}

/// `getpeername(fd, addr, addrlen)`.
pub fn getpeername(fd: u64, address: u64, length: u64) -> SyscallResult {
    with_socket(fd, |_, socket| {
        if !socket.is_connected() {
            return Err(ENOTCONN);
        }
        write_address(address, length, &NO_NAME)?;
        Ok(0)
    })
}

/// The level of the options that every socket has; a pair has no others.
const SOL_SOCKET: u64 = 1;

/// `getsockopt(fd, level, optname, optval, optlen)`.
pub fn getsockopt(fd: u64, level: u64, option: u64, value: u64, length: u64) -> SyscallResult {
    const SO_TYPE: u64 = 3;
    const SO_ERROR: u64 = 4;
    const SO_SNDBUF: u64 = 7;
    const SO_RCVBUF: u64 = 8;
    const SO_PEERCRED: u64 = 17;
    const SO_ACCEPTCONN: u64 = 30;
    const SO_PROTOCOL: u64 = 38;
    const SO_DOMAIN: u64 = 39;
    with_socket(fd, |_, socket| {
        if level != SOL_SOCKET {
            return Err(EOPNOTSUPP);
        }
        let room = usize::try_from(read_int(length)?).map_err(|_| EINVAL)?;
        let number = |number: u32| number.to_le_bytes().to_vec();
        let answer = match option {
            SO_TYPE => number(match socket.kind() {
                Kind::Stream => 1,
                Kind::Datagram => 2,
                Kind::SeqPacket => 5,
            }),
            SO_ERROR => number(socket.take_error() as u32),
            SO_SNDBUF | SO_RCVBUF => number(CAPACITY as u32),
            SO_PEERCRED => {
                // `struct ucred`. Who made the pair, not who has the other end now, as on Linux;
                // and the number that they had then.
                let maker = socket.maker();
                [maker.process.number(), maker.user, maker.group]
                    .map(u32::to_le_bytes)
                    .concat()
            }
            SO_ACCEPTCONN | SO_PROTOCOL => number(0),
            SO_DOMAIN => number(u32::from(AF_UNIX)),
            _ => return Err(ENOPROTOOPT),
        };
        let given = room.min(answer.len());
        write_user(value, &answer[..given])?;
        write_user(length, &(given as u32).to_le_bytes())?;
        Ok(0)
    })
}

/// `setsockopt(fd, level, optname, optval, optlen)`: no option can be changed yet, and a program
/// that tries is told so.
pub fn setsockopt(fd: u64, level: u64, _option: u64, value: u64, length: u64) -> SyscallResult {
    with_socket(fd, |_, _| {
        if (length as i32) < 0 {
            return Err(EINVAL);
        }
        if level != SOL_SOCKET {
            return Err(EOPNOTSUPP);
        }
        if (length as i32) < 4 {
            return Err(EINVAL);
        }
        read_int(value)?;
        Err(ENOPROTOOPT)
    })
}
