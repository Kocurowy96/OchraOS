// SPDX-License-Identifier: GPL-2.0-only

//! Linux error numbers (`include/uapi/asm-generic/errno-base.h` and `errno.h`). A syscall
//! that fails returns `-errno` in RAX; the C library turns that into `errno`.

pub type Errno = i64;

pub const EPERM: Errno = 1;
pub const ENOENT: Errno = 2;
pub const ESRCH: Errno = 3;
pub const EINTR: Errno = 4;
pub const EIO: Errno = 5;
pub const ENXIO: Errno = 6;
pub const E2BIG: Errno = 7;
pub const ENOEXEC: Errno = 8;
pub const EBADF: Errno = 9;
pub const ECHILD: Errno = 10;
pub const EAGAIN: Errno = 11;
pub const ENOMEM: Errno = 12;
pub const EACCES: Errno = 13;
pub const EFAULT: Errno = 14;
/// The source of `mount` is not a block device.
pub const ENOTBLK: Errno = 15;
pub const EBUSY: Errno = 16;
pub const EEXIST: Errno = 17;
pub const EXDEV: Errno = 18;
/// `mount`: no such filesystem type.
pub const ENODEV: Errno = 19;
pub const ENOTDIR: Errno = 20;
pub const EISDIR: Errno = 21;
pub const EINVAL: Errno = 22;
/// Too many open files in the whole system, or too much in pipes for this user.
pub const ENFILE: Errno = 23;
pub const EMFILE: Errno = 24;
pub const ENOTTY: Errno = 25;
/// A program that runs is opened for writing, or the other way round.
pub const ETXTBSY: Errno = 26;
pub const EFBIG: Errno = 27;
pub const ENOSPC: Errno = 28;
pub const ESPIPE: Errno = 29;
/// A change on a filesystem mounted read-only.
pub const EROFS: Errno = 30;
/// Too many hard links to one file (Linux's `EXT4_LINK_MAX` is 65000).
pub const EMLINK: Errno = 31;
pub const EPIPE: Errno = 32;
pub const ERANGE: Errno = 34;
pub const ENAMETOOLONG: Errno = 36;
pub const ENOSYS: Errno = 38;
pub const ENOTEMPTY: Errno = 39;
pub const ELOOP: Errno = 40;
/// A checksum on the disk does not match (Linux's `EFSBADCRC`).
pub const EBADMSG: Errno = 74;
pub const EOVERFLOW: Errno = 75;
/// The interpreter of a program (`ld.so`) is not a proper ELF file.
pub const ELIBBAD: Errno = 80;
/// The descriptor is not a socket.
pub const ENOTSOCK: Errno = 88;
pub const EMSGSIZE: Errno = 90;
/// A socket has no such option.
pub const ENOPROTOOPT: Errno = 92;
pub const EPROTONOSUPPORT: Errno = 93;
pub const ESOCKTNOSUPPORT: Errno = 94;
pub const EOPNOTSUPP: Errno = 95;
pub const EAFNOSUPPORT: Errno = 97;
pub const ECONNRESET: Errno = 104;
pub const ENOBUFS: Errno = 105;
pub const EISCONN: Errno = 106;
pub const ENOTCONN: Errno = 107;
pub const ETIMEDOUT: Errno = 110;
pub const ECONNREFUSED: Errno = 111;
/// A directory entry names an inode that is no longer in use.
pub const ESTALE: Errno = 116;
/// A structure on the disk is corrupted (Linux's `EFSCORRUPTED`).
pub const EUCLEAN: Errno = 117;

// Kernel-internal codes (`include/linux/errno.h`): a syscall interrupted by a signal returns
// one of them, and the signal code decides, before going back to the program, whether the
// syscall runs again or fails with `EINTR`. A program never sees them.

/// Restart if the handler has `SA_RESTART` (or there is no handler); else `EINTR`.
pub const ERESTARTSYS: Errno = 512;
/// Always restart.
pub const ERESTARTNOINTR: Errno = 513;
/// Restart only if no handler runs; else `EINTR` (`pause`, `rt_sigsuspend`).
pub const ERESTARTNOHAND: Errno = 514;
/// Restart through `restart_syscall` (which goes on from what the syscall saved in
/// `Signals::restart_block`, e.g. a sleep's deadline) if no handler runs; else `EINTR`.
pub const ERESTART_RESTARTBLOCK: Errno = 516;
