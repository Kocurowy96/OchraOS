// SPDX-License-Identifier: GPL-2.0-only

//! System calls, with Linux numbers and Linux behaviour (see `man 2 <name>`).
//!
//! `ochra_frame::user_mode` brings every `syscall` here with the user's registers; the number
//! picks the function, and the result goes back in RAX: a value, or `-errno` on failure.
//! The functions are grouped by topic: files, memory and processes.

mod attributes;
mod clone;
mod credentials;
mod events;
mod files;
mod futex;
mod limits;
mod memory;
mod mounts;
mod names;
mod paths;
mod poll;
mod process;
mod scheduling;
mod signal;
mod sockets;
mod stat;
mod system;
mod timers;
mod transfer;
mod usage;

pub use system::{ABI_TARGET_RELEASE, SYSTEM_NAME, VERSION};

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;

use log::{debug, info};
use ochra_frame::arch::interrupts;
use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::task;
use ochra_frame::user_mode::{
    self, BadAddress, UserContext, UserFault, copy_from_user, copy_to_user,
};

use self::attributes::Target;
use crate::errno::{
    EFAULT, ENOSYS, ERESTART_RESTARTBLOCK, ERESTARTNOHAND, ERESTARTNOINTR, ERESTARTSYS, Errno,
};
use crate::hostname;
use crate::logger::Foreign;
use crate::memory::{FaultError, Touch};
use crate::pressure;
use crate::process::Process;
use crate::thread::Thread;

/// Linux x86-64 syscall numbers (`arch/x86/entry/syscalls/syscall_64.tbl`).
mod number {
    pub const READ: u64 = 0;
    pub const WRITE: u64 = 1;
    pub const OPEN: u64 = 2;
    pub const CLOSE: u64 = 3;
    pub const STAT: u64 = 4;
    pub const FSTAT: u64 = 5;
    pub const LSTAT: u64 = 6;
    pub const POLL: u64 = 7;
    pub const LSEEK: u64 = 8;
    pub const MMAP: u64 = 9;
    pub const MPROTECT: u64 = 10;
    pub const MUNMAP: u64 = 11;
    pub const BRK: u64 = 12;
    pub const RT_SIGACTION: u64 = 13;
    pub const RT_SIGPROCMASK: u64 = 14;
    pub const RT_SIGRETURN: u64 = 15;
    pub const IOCTL: u64 = 16;
    pub const PREAD64: u64 = 17;
    pub const PWRITE64: u64 = 18;
    pub const READV: u64 = 19;
    pub const WRITEV: u64 = 20;
    pub const ACCESS: u64 = 21;
    pub const PIPE: u64 = 22;
    pub const SELECT: u64 = 23;
    pub const SCHED_YIELD: u64 = 24;
    pub const MREMAP: u64 = 25;
    pub const MSYNC: u64 = 26;
    pub const MADVISE: u64 = 28;
    pub const DUP: u64 = 32;
    pub const DUP2: u64 = 33;
    pub const PAUSE: u64 = 34;
    pub const NANOSLEEP: u64 = 35;
    pub const GETITIMER: u64 = 36;
    pub const ALARM: u64 = 37;
    pub const SETITIMER: u64 = 38;
    pub const GETPID: u64 = 39;
    pub const SENDFILE: u64 = 40;
    pub const SENDTO: u64 = 44;
    pub const RECVFROM: u64 = 45;
    pub const SENDMSG: u64 = 46;
    pub const RECVMSG: u64 = 47;
    pub const SHUTDOWN: u64 = 48;
    pub const GETSOCKNAME: u64 = 51;
    pub const GETPEERNAME: u64 = 52;
    pub const SOCKETPAIR: u64 = 53;
    pub const SETSOCKOPT: u64 = 54;
    pub const GETSOCKOPT: u64 = 55;
    pub const CLONE: u64 = 56;
    pub const FORK: u64 = 57;
    pub const VFORK: u64 = 58;
    pub const EXECVE: u64 = 59;
    pub const EXIT: u64 = 60;
    pub const WAIT4: u64 = 61;
    pub const KILL: u64 = 62;
    pub const UNAME: u64 = 63;
    pub const FCNTL: u64 = 72;
    pub const FSYNC: u64 = 74;
    pub const FDATASYNC: u64 = 75;
    pub const TRUNCATE: u64 = 76;
    pub const FTRUNCATE: u64 = 77;
    pub const GETCWD: u64 = 79;
    pub const CHDIR: u64 = 80;
    pub const FCHDIR: u64 = 81;
    pub const RENAME: u64 = 82;
    pub const MKDIR: u64 = 83;
    pub const RMDIR: u64 = 84;
    pub const CREAT: u64 = 85;
    pub const LINK: u64 = 86;
    pub const UNLINK: u64 = 87;
    pub const SYMLINK: u64 = 88;
    pub const READLINK: u64 = 89;
    pub const CHMOD: u64 = 90;
    pub const FCHMOD: u64 = 91;
    pub const CHOWN: u64 = 92;
    pub const FCHOWN: u64 = 93;
    pub const LCHOWN: u64 = 94;
    pub const UMASK: u64 = 95;
    pub const GETTIMEOFDAY: u64 = 96;
    pub const GETRLIMIT: u64 = 97;
    pub const GETRUSAGE: u64 = 98;
    pub const SYSINFO: u64 = 99;
    pub const TIMES: u64 = 100;
    pub const GETUID: u64 = 102;
    pub const GETGID: u64 = 104;
    pub const SETUID: u64 = 105;
    pub const SETGID: u64 = 106;
    pub const GETEUID: u64 = 107;
    pub const GETEGID: u64 = 108;
    pub const SETPGID: u64 = 109;
    pub const GETPPID: u64 = 110;
    pub const GETPGRP: u64 = 111;
    pub const SETSID: u64 = 112;
    pub const SETREUID: u64 = 113;
    pub const SETREGID: u64 = 114;
    pub const GETGROUPS: u64 = 115;
    pub const SETGROUPS: u64 = 116;
    pub const SETRESUID: u64 = 117;
    pub const GETRESUID: u64 = 118;
    pub const SETRESGID: u64 = 119;
    pub const GETRESGID: u64 = 120;
    pub const GETPGID: u64 = 121;
    pub const GETSID: u64 = 124;
    pub const RT_SIGPENDING: u64 = 127;
    pub const RT_SIGTIMEDWAIT: u64 = 128;
    pub const RT_SIGSUSPEND: u64 = 130;
    pub const SIGALTSTACK: u64 = 131;
    pub const MKNOD: u64 = 133;
    pub const STATFS: u64 = 137;
    pub const FSTATFS: u64 = 138;
    pub const GETPRIORITY: u64 = 140;
    pub const SETPRIORITY: u64 = 141;
    pub const SCHED_GETPARAM: u64 = 143;
    pub const SCHED_GETSCHEDULER: u64 = 145;
    pub const SCHED_GET_PRIORITY_MAX: u64 = 146;
    pub const SCHED_GET_PRIORITY_MIN: u64 = 147;
    pub const PRCTL: u64 = 157;
    pub const ARCH_PRCTL: u64 = 158;
    pub const SETRLIMIT: u64 = 160;
    pub const CHROOT: u64 = 161;
    pub const SYNC: u64 = 162;
    pub const MOUNT: u64 = 165;
    pub const UMOUNT2: u64 = 166;
    pub const SETHOSTNAME: u64 = 170;
    pub const SETDOMAINNAME: u64 = 171;
    pub const GETTID: u64 = 186;
    pub const SETXATTR: u64 = 188;
    pub const LSETXATTR: u64 = 189;
    pub const FSETXATTR: u64 = 190;
    pub const GETXATTR: u64 = 191;
    pub const LGETXATTR: u64 = 192;
    pub const FGETXATTR: u64 = 193;
    pub const LISTXATTR: u64 = 194;
    pub const LLISTXATTR: u64 = 195;
    pub const FLISTXATTR: u64 = 196;
    pub const REMOVEXATTR: u64 = 197;
    pub const LREMOVEXATTR: u64 = 198;
    pub const FREMOVEXATTR: u64 = 199;
    pub const TKILL: u64 = 200;
    pub const TIME: u64 = 201;
    pub const FUTEX: u64 = 202;
    pub const SCHED_GETAFFINITY: u64 = 204;
    pub const EPOLL_CREATE: u64 = 213;
    pub const GETDENTS64: u64 = 217;
    pub const SET_TID_ADDRESS: u64 = 218;
    pub const RESTART_SYSCALL: u64 = 219;
    pub const FADVISE64: u64 = 221;
    pub const TIMER_CREATE: u64 = 222;
    pub const TIMER_SETTIME: u64 = 223;
    pub const TIMER_GETTIME: u64 = 224;
    pub const TIMER_GETOVERRUN: u64 = 225;
    pub const TIMER_DELETE: u64 = 226;
    pub const CLOCK_GETTIME: u64 = 228;
    pub const CLOCK_GETRES: u64 = 229;
    pub const CLOCK_NANOSLEEP: u64 = 230;
    pub const EXIT_GROUP: u64 = 231;
    pub const EPOLL_WAIT: u64 = 232;
    pub const EPOLL_CTL: u64 = 233;
    pub const TGKILL: u64 = 234;
    pub const WAITID: u64 = 247;
    pub const OPENAT: u64 = 257;
    pub const MKDIRAT: u64 = 258;
    pub const MKNODAT: u64 = 259;
    pub const FCHOWNAT: u64 = 260;
    pub const NEWFSTATAT: u64 = 262;
    pub const UNLINKAT: u64 = 263;
    pub const RENAMEAT: u64 = 264;
    pub const LINKAT: u64 = 265;
    pub const SYMLINKAT: u64 = 266;
    pub const READLINKAT: u64 = 267;
    pub const FCHMODAT: u64 = 268;
    pub const FACCESSAT: u64 = 269;
    pub const PSELECT6: u64 = 270;
    pub const PPOLL: u64 = 271;
    pub const SET_ROBUST_LIST: u64 = 273;
    pub const GET_ROBUST_LIST: u64 = 274;
    pub const UTIMENSAT: u64 = 280;
    pub const EPOLL_PWAIT: u64 = 281;
    pub const TIMERFD_CREATE: u64 = 283;
    pub const EVENTFD: u64 = 284;
    pub const FALLOCATE: u64 = 285;
    pub const TIMERFD_SETTIME: u64 = 286;
    pub const TIMERFD_GETTIME: u64 = 287;
    pub const EVENTFD2: u64 = 290;
    pub const EPOLL_CREATE1: u64 = 291;
    pub const DUP3: u64 = 292;
    pub const PIPE2: u64 = 293;
    pub const PREADV: u64 = 295;
    pub const PWRITEV: u64 = 296;
    pub const PRLIMIT64: u64 = 302;
    pub const SYNCFS: u64 = 306;
    pub const RENAMEAT2: u64 = 316;
    pub const GETRANDOM: u64 = 318;
    pub const COPY_FILE_RANGE: u64 = 326;
    pub const PREADV2: u64 = 327;
    pub const PWRITEV2: u64 = 328;
    pub const STATX: u64 = 332;
    pub const PIDFD_SEND_SIGNAL: u64 = 424;
    pub const PIDFD_OPEN: u64 = 434;
    pub const CLONE3: u64 = 435;
    pub const CLOSE_RANGE: u64 = 436;
    pub const FACCESSAT2: u64 = 439;
    pub const EPOLL_PWAIT2: u64 = 441;
    pub const FCHMODAT2: u64 = 452;
}

/// Registers the handlers with `ochra-frame`. Call once, before any user task runs.
pub fn init() {
    user_mode::set_syscall_handler(dispatch);
    user_mode::set_fault_handler(on_fault);
    user_mode::set_return_handler(crate::signal::on_return);
}

type SyscallResult = Result<u64, Errno>;

fn dispatch(context: &mut UserContext) {
    let number = context.syscall_number();
    let a = |index| context.argument(index);
    let (a0, a1, a2, a3, a4, a5) = (a(0), a(1), a(2), a(3), a(4), a(5));
    // A directory descriptor argument is an `int`.
    let dirfd = a0 as i32;
    let result = match number {
        number::READ => transfer::read(a0, a1, a2),
        number::WRITE => transfer::write(a0, a1, a2),
        number::READV => transfer::readv(a0, a1, a2),
        number::WRITEV => transfer::writev(a0, a1, a2),
        number::CLOSE => files::close(a0),
        number::OPEN => paths::open(a0, a1, a2),
        number::OPENAT => paths::openat(dirfd, a1, a2, a3),
        number::CREAT => paths::creat(a0, a1),
        number::LSEEK => files::lseek(a0, a1, a2),
        number::PREAD64 => transfer::pread64(a0, a1, a2, a3),
        number::PWRITE64 => transfer::pwrite64(a0, a1, a2, a3),
        number::PREADV => transfer::preadv(a0, a1, a2, a3),
        number::PWRITEV => transfer::pwritev(a0, a1, a2, a3),
        number::PREADV2 => transfer::preadv2(a0, a1, a2, a3, a5),
        number::PWRITEV2 => transfer::pwritev2(a0, a1, a2, a3, a5),
        number::SENDFILE => transfer::sendfile(a0, a1, a2, a3),
        number::COPY_FILE_RANGE => transfer::copy_file_range(a0, a1, a2, a3, a4, a5),
        number::FADVISE64 => files::fadvise64(a0, a1, a2, a3),
        number::FALLOCATE => files::fallocate(a0, a1, a2, a3),
        number::CLOSE_RANGE => files::close_range(a0, a1, a2),
        number::GETRLIMIT => limits::getrlimit(a0, a1),
        number::SETRLIMIT => limits::setrlimit(a0, a1),
        number::PRLIMIT64 => limits::prlimit64(a0, a1, a2, a3),
        number::FSTAT => stat::fstat(a0, a1),
        number::FTRUNCATE => files::ftruncate(a0, a1),
        number::FSYNC | number::FDATASYNC => files::fsync(a0),
        number::SYNCFS => files::syncfs(a0),
        number::SYNC => files::sync(),
        number::MOUNT => mounts::mount(a0, a1, a2, a3, a4),
        number::UMOUNT2 => mounts::umount2(a0, a1),
        number::GETDENTS64 => files::getdents64(a0, a1, a2),
        number::STAT => stat::stat(a0, a1),
        number::LSTAT => stat::lstat(a0, a1),
        number::NEWFSTATAT => stat::newfstatat(dirfd, a1, a2, a3),
        number::STATX => stat::statx(dirfd, a1, a2, a3, a4),
        number::STATFS => stat::statfs(a0, a1),
        number::FSTATFS => stat::fstatfs(a0, a1),
        number::CHROOT => paths::chroot(a0),
        number::ACCESS => paths::access(a0, a1),
        number::FACCESSAT => paths::faccessat2(dirfd, a1, a2, 0),
        number::FACCESSAT2 => paths::faccessat2(dirfd, a1, a2, a3),
        number::GETCWD => paths::getcwd(a0, a1),
        number::CHDIR => paths::chdir(a0),
        number::FCHDIR => paths::fchdir(a0),
        number::READLINK => paths::readlink(a0, a1, a2),
        number::READLINKAT => paths::readlinkat(dirfd, a1, a2, a3),
        number::CHMOD => paths::chmod(a0, a1),
        number::FCHMOD => paths::fchmod(a0, a1),
        number::FCHMODAT => paths::fchmodat2(dirfd, a1, a2, 0),
        number::FCHMODAT2 => paths::fchmodat2(dirfd, a1, a2, a3),
        number::CHOWN => paths::chown(a0, a1, a2),
        number::FCHOWN => paths::fchown(a0, a1, a2),
        number::LCHOWN => paths::lchown(a0, a1, a2),
        number::FCHOWNAT => paths::fchownat(dirfd, a1, a2, a3, a4),
        number::UMASK => paths::umask(a0),
        number::UTIMENSAT => paths::utimensat(dirfd, a1, a2, a3),
        number::TRUNCATE => paths::truncate(a0, a1),
        number::SETXATTR | number::GETXATTR | number::REMOVEXATTR => {
            attributes::one(Target::Path(a0), a1)
        }
        number::LSETXATTR | number::LGETXATTR | number::LREMOVEXATTR => {
            attributes::one(Target::Link(a0), a1)
        }
        number::FSETXATTR | number::FGETXATTR | number::FREMOVEXATTR => {
            attributes::one(Target::Descriptor(a0), a1)
        }
        number::LISTXATTR => attributes::list(Target::Path(a0)),
        number::LLISTXATTR => attributes::list(Target::Link(a0)),
        number::FLISTXATTR => attributes::list(Target::Descriptor(a0)),
        number::MKDIR => names::mkdir(a0, a1),
        number::MKDIRAT => names::mkdirat(dirfd, a1, a2),
        number::RMDIR => names::rmdir(a0),
        number::UNLINK => names::unlink(a0),
        number::UNLINKAT => names::unlinkat(dirfd, a1, a2),
        number::RENAME => names::rename(a0, a1),
        number::RENAMEAT => names::renameat2(dirfd, a1, a2 as i32, a3, 0),
        number::RENAMEAT2 => names::renameat2(dirfd, a1, a2 as i32, a3, a4),
        number::LINK => names::link(a0, a1),
        number::LINKAT => names::linkat(dirfd, a1, a2 as i32, a3, a4),
        number::SYMLINK => names::symlink(a0, a1),
        number::SYMLINKAT => names::symlinkat(a0, a1 as i32, a2),
        number::MKNOD => names::mknod(a0, a1, a2),
        number::MKNODAT => names::mknodat(dirfd, a1, a2, a3),
        number::IOCTL => files::ioctl(a0, a1, a2),
        number::PIPE => files::pipe2(a0, 0),
        number::PIPE2 => files::pipe2(a0, a1),
        number::SOCKETPAIR => sockets::socketpair(a0, a1, a2, a3),
        number::SENDTO => sockets::sendto(a0, a1, a2, a3, a4, a5),
        number::RECVFROM => sockets::recvfrom(a0, a1, a2, a3, a4, a5),
        number::SENDMSG => sockets::sendmsg(a0, a1, a2),
        number::RECVMSG => sockets::recvmsg(a0, a1, a2),
        number::SHUTDOWN => sockets::shutdown(a0, a1),
        number::GETSOCKNAME => sockets::getsockname(a0, a1, a2),
        number::GETPEERNAME => sockets::getpeername(a0, a1, a2),
        number::GETSOCKOPT => sockets::getsockopt(a0, a1, a2, a3, a4),
        number::SETSOCKOPT => sockets::setsockopt(a0, a1, a2, a3, a4),
        number::EVENTFD => events::eventfd2(a0, 0),
        number::EVENTFD2 => events::eventfd2(a0, a1),
        number::TIMERFD_CREATE => events::timerfd_create(a0, a1),
        number::TIMERFD_SETTIME => events::timerfd_settime(a0, a1, a2, a3),
        number::TIMERFD_GETTIME => events::timerfd_gettime(a0, a1),
        number::EPOLL_CREATE => events::epoll_create(a0),
        number::EPOLL_CREATE1 => events::epoll_create1(a0),
        number::EPOLL_CTL => events::epoll_ctl(a0, a1, a2, a3),
        number::EPOLL_WAIT => events::epoll_wait(a0, a1, a2, a3),
        number::EPOLL_PWAIT => events::epoll_pwait(a0, a1, a2, a3, a4, a5),
        number::EPOLL_PWAIT2 => events::epoll_pwait2(a0, a1, a2, a3, a4, a5),
        number::DUP => files::dup(a0),
        number::DUP2 => files::dup2(a0, a1),
        number::DUP3 => files::dup3(a0, a1, a2),
        number::FCNTL => files::fcntl(a0, a1, a2),
        number::BRK => memory::brk(a0),
        number::MMAP => memory::mmap(a0, a1, a2, a3, a4, a5),
        number::MUNMAP => memory::munmap(a0, a1),
        number::MPROTECT => memory::mprotect(a0, a1, a2),
        number::MREMAP => memory::mremap(a0, a1, a2, a3, a4),
        number::MSYNC => memory::msync(a0, a1, a2),
        number::MADVISE => memory::madvise(a0, a1, a2),
        number::FORK => clone::fork(context),
        number::VFORK => clone::vfork(context),
        number::CLONE => clone::clone(context, a0, a1, a2, a3, a4),
        number::CLONE3 => clone::clone3(context, a0, a1),
        number::SET_ROBUST_LIST => clone::set_robust_list(a0, a1),
        number::GET_ROBUST_LIST => clone::get_robust_list(a0, a1, a2),
        number::EXECVE => process::execve(context, a0, a1, a2),
        number::EXIT => process::exit(a0 as i32),
        number::EXIT_GROUP => process::exit_group(a0 as i32),
        number::WAIT4 => process::wait4(a0 as i64, a1, a2, a3),
        number::WAITID => process::waitid(a0, a1, a2, a3, a4),
        number::PIDFD_OPEN => process::pidfd_open(a0, a1),
        number::GETPID => process::getpid(),
        number::GETTID => process::gettid(),
        number::GETPPID => process::getppid(),
        number::GETUID | number::GETGID | number::GETEUID | number::GETEGID => {
            process::identity(number)
        }
        number::SETUID => credentials::setuid(a0),
        number::SETGID => credentials::setgid(a0),
        number::SETREUID => credentials::setreuid(a0, a1),
        number::SETREGID => credentials::setregid(a0, a1),
        number::SETRESUID => credentials::setresuid(a0, a1, a2),
        number::SETRESGID => credentials::setresgid(a0, a1, a2),
        number::GETRESUID => credentials::getresuid(a0, a1, a2),
        number::GETRESGID => credentials::getresgid(a0, a1, a2),
        number::GETGROUPS => credentials::getgroups(a0, a1),
        number::SETGROUPS => credentials::setgroups(a0, a1),
        number::GETPGRP => process::getpgrp(),
        number::SETPGID => process::setpgid(a0, a1),
        number::GETPGID => process::getpgid(a0),
        number::SETSID => process::setsid(),
        number::GETSID => process::getsid(a0),
        number::POLL => poll::poll(a0, a1, a2),
        number::PPOLL => poll::ppoll(a0, a1, a2, a3, a4),
        number::SELECT => poll::select(a0, a1, a2, a3, a4),
        number::PSELECT6 => poll::pselect6(a0, a1, a2, a3, a4, a5),
        number::SCHED_YIELD => scheduling::sched_yield(),
        number::SCHED_GETAFFINITY => scheduling::sched_getaffinity(a0, a1, a2),
        number::SCHED_GETSCHEDULER => scheduling::sched_getscheduler(a0),
        number::SCHED_GETPARAM => scheduling::sched_getparam(a0, a1),
        number::SCHED_GET_PRIORITY_MAX => scheduling::priority_limit(a0, true),
        number::SCHED_GET_PRIORITY_MIN => scheduling::priority_limit(a0, false),
        number::GETPRIORITY => scheduling::getpriority(a0, a1),
        number::SETPRIORITY => scheduling::setpriority(a0, a1, a2),
        number::GETRUSAGE => usage::getrusage(a0, a1),
        number::TIMES => usage::times(a0),
        number::SYSINFO => usage::sysinfo(a0),
        number::ALARM => timers::alarm(a0),
        number::GETITIMER => timers::getitimer(a0, a1),
        number::SETITIMER => timers::setitimer(a0, a1, a2),
        number::TIMER_CREATE => timers::timer_create(a0, a1, a2),
        number::TIMER_SETTIME => timers::timer_settime(a0, a1, a2, a3),
        number::TIMER_GETTIME => timers::timer_gettime(a0, a1),
        number::TIMER_GETOVERRUN => timers::timer_getoverrun(a0),
        number::TIMER_DELETE => timers::timer_delete(a0),
        number::PRCTL => process::prctl(a0, a1, a2, a3, a4),
        number::ARCH_PRCTL => process::arch_prctl(a0, a1),
        number::SET_TID_ADDRESS => process::set_tid_address(a0),
        number::FUTEX => futex::futex(a0, a1, a2, a3, a4, a5),
        number::GETRANDOM => process::getrandom(a0, a1, a2),
        number::RT_SIGACTION => signal::rt_sigaction(a0, a1, a2, a3),
        number::RT_SIGPROCMASK => signal::rt_sigprocmask(a0, a1, a2, a3),
        number::RT_SIGRETURN => signal::rt_sigreturn(context),
        number::RT_SIGPENDING => signal::rt_sigpending(a0, a1),
        number::RT_SIGSUSPEND => signal::rt_sigsuspend(a0, a1),
        number::RT_SIGTIMEDWAIT => signal::rt_sigtimedwait(a0, a1, a2, a3),
        number::PAUSE => signal::pause(),
        number::KILL => signal::kill(a0 as i32, a1),
        number::PIDFD_SEND_SIGNAL => signal::pidfd_send_signal(a0, a1, a2, a3),
        number::SIGALTSTACK => signal::sigaltstack(context, a0, a1),
        number::UNAME => system::uname(a0),
        number::SETHOSTNAME => system::set_name(&hostname::HOST, a0, a1),
        number::SETDOMAINNAME => system::set_name(&hostname::DOMAIN, a0, a1),
        number::CLOCK_GETTIME => system::clock_gettime(a0, a1),
        number::CLOCK_GETRES => system::clock_getres(a0, a1),
        number::CLOCK_NANOSLEEP => system::clock_nanosleep(a0, a1, a2, a3),
        number::NANOSLEEP => system::nanosleep(a0, a1),
        number::RESTART_SYSCALL => system::restart_syscall(),
        number::GETTIMEOFDAY => system::gettimeofday(a0, a1),
        number::TIME => system::time(a0),
        number::TKILL => signal::tkill(a0 as i32, a1),
        number::TGKILL => signal::tgkill(a0 as i32, a1 as i32, a2),
        _ => {
            debug!("syscall {number} is not implemented");
            Err(ENOSYS)
        }
    };
    // `execve` replaced the registers with the new program's; nothing to return there.
    if number == number::EXECVE && result.is_ok() {
        return;
    }
    if let Err(ERESTARTSYS | ERESTARTNOINTR | ERESTARTNOHAND | ERESTART_RESTARTBLOCK) = result
        && let Ok(thread) = current_thread()
    {
        // A signal interrupted the syscall; `signal::on_return` decides what the program sees.
        thread.signals.lock().restart = Some(number);
    }
    context.set_result(match result {
        Ok(value) => value,
        Err(error) => (-error) as u64,
    });
}

/// The calling process. Every syscall comes from a user task; only the built-in ring 3
/// self-tests run without a process, and they make no syscalls that need one.
fn current() -> Result<Arc<Process>, Errno> {
    crate::process::current().ok_or(ENOSYS)
}

/// The calling thread of it.
fn current_thread() -> Result<Arc<Thread>, Errno> {
    crate::thread::current().ok_or(ENOSYS)
}

/// Copies from the program's memory: `copy_from_user`, with the pages that are not there yet
/// brought in first, as when the program itself touches them.
pub(crate) fn read_user(buffer: &mut [u8], address: u64) -> Result<(), Errno> {
    let length = buffer.len();
    copy_user(address, length, Touch::Read, |range, address| {
        copy_from_user(&mut buffer[range], address)
    })
}

/// Copies to the program's memory, in the same way. A page shared since `fork` is copied
/// first, so the other process does not see the change.
pub(crate) fn write_user(address: u64, data: &[u8]) -> Result<(), Errno> {
    copy_user(address, data.len(), Touch::Write, |range, address| {
        copy_to_user(address, &data[range])
    })
}

/// Makes the page at `address` one that the program can write to, if it may: for changes to its
/// memory that are not copies.
pub(crate) fn make_writable(address: u64) -> Result<(), Errno> {
    let process = current().map_err(|_| EFAULT)?;
    pressure::handle_fault(&process, address, Touch::Write).map_err(|_| EFAULT)
}

/// Runs `copy(part of the buffer, its user address)` for the whole buffer at once, which is
/// enough when all the pages are there (the CPU checks the permissions, so nothing needs to
/// be looked up first). If that fails, it goes page by page and makes each one ready.
fn copy_user(
    address: u64,
    length: usize,
    touch: Touch,
    mut copy: impl FnMut(Range<usize>, u64) -> Result<(), BadAddress>,
) -> Result<(), Errno> {
    /// A page that was made ready can be gone again before the copy (another thread unmapped
    /// it), so there are a few tries. More would mean that something is wrong.
    const TRIES: u32 = 100;
    // Bringing a page in may sleep; and it takes the memory lock of the process.
    debug_assert!(
        interrupts::are_enabled(),
        "user memory is copied without spin locks"
    );
    if copy(0..length, address).is_ok() {
        return Ok(());
    }
    let process = current().map_err(|_| EFAULT)?;
    let mut done = 0;
    while done < length {
        let at = address.checked_add(done as u64).ok_or(EFAULT)?;
        let in_page = (FRAME_SIZE - at % FRAME_SIZE) as usize;
        let end = length.min(done + in_page);
        let mut tries = 0;
        while copy(done..end, at).is_err() {
            if tries == TRIES {
                return Err(EFAULT);
            }
            tries += 1;
            pressure::handle_fault(&process, at, touch).map_err(|_| EFAULT)?;
        }
        done = end;
    }
    Ok(())
}

fn read_u64(address: u64) -> Result<u64, Errno> {
    let mut bytes = [0; 8];
    read_user(&mut bytes, address)?;
    Ok(u64::from_le_bytes(bytes))
}

/// Reads a NUL-terminated string of at most `limit` bytes (without the NUL); `Err(None)`
/// if it is longer, `Err(Some(errno))` for a bad pointer.
fn read_string(address: u64, limit: usize) -> Result<Vec<u8>, Option<Errno>> {
    let mut text = Vec::new();
    let mut cursor = address;
    loop {
        // Up to the end of the page, so a string at the end of memory is still readable.
        let in_page = (4096 - (cursor % 4096)) as usize;
        let start = text.len();
        let size = in_page.min(limit + 1 - start);
        pressure::reserve_room(&mut text, size).map_err(Some)?;
        text.resize(start + size, 0);
        read_user(&mut text[start..], cursor).map_err(Some)?;
        if let Some(end) = text[start..].iter().position(|&byte| byte == 0) {
            text.truncate(start + end);
            return Ok(text);
        }
        if text.len() > limit {
            return Err(None);
        }
        cursor += size as u64;
    }
}

/// A user program raised an exception. A page fault is usually no mistake: the page is made
/// ready and the program tries again (see `crate::memory`). Anything else sends the program
/// the signal Linux would send, which `signal::on_return` delivers: a handler runs, or the
/// program ends.
fn on_fault(_context: &mut UserContext, fault: UserFault) {
    let process = crate::process::current();
    let mut reason = FaultError::NotMapped;
    if let (Some(address), Some(process)) = (fault.address, &process) {
        match pressure::handle_fault(process, address, touch(&fault)) {
            // For want of memory the process has `SIGKILL` now.
            Ok(()) | Err(FaultError::NoMemory) => return,
            Err(error) => reason = error,
        }
    }
    let (signal, info) = crate::signal::for_fault(&fault, reason);
    match (process, crate::thread::current()) {
        (Some(process), Some(thread)) => {
            info!(
                "process {} ({}): {fault}",
                process.id,
                Foreign(&process.name())
            );
            crate::signal::force(&process, &thread, signal, info);
        }
        _ => {
            if let Some(address) = fault.address
                && crate::selftest::handle_fault(address, touch(&fault))
            {
                return;
            }
            let name = task::current().map_or("?", |task| task.name());
            info!("user task {name} killed: {fault}");
            crate::sched::exit_current()
        }
    }
}

/// What the program did, from the error code of its page fault.
fn touch(fault: &UserFault) -> Touch {
    const WRITE: u64 = 1 << 1;
    const FETCH: u64 = 1 << 4;
    if fault.error_code & WRITE != 0 {
        Touch::Write
    } else if fault.error_code & FETCH != 0 {
        Touch::Execute
    } else {
        Touch::Read
    }
}
