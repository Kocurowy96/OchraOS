// SPDX-License-Identifier: GPL-2.0-only

//! Process syscalls: `execve`, `exit`, `wait4` and `waitid`, IDs, `pidfd_open`, and per-thread
//! settings. `fork` and its relatives are in `clone.rs`.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use log::{debug, info};
use ochra_frame::user_mode::UserContext;
use ochra_frame::{random, task};

use super::events::descriptor;
use super::files::open_file;
use super::usage::rusage;
use super::{SyscallResult, current, current_thread, read_string, read_u64, read_user, write_user};
use crate::errno::{
    E2BIG, EAGAIN, EBADF, EFAULT, EINVAL, ENAMETOOLONG, ENOENT, EPERM, ESRCH, Errno,
};
use crate::exec::Strings;
use crate::file::flags;
use crate::memory::STACK_LIMIT;
use crate::pidfd::ProcessFile;
use crate::pressure;
use crate::process::{self, Exit, Found, Selector, WaitFor};
use crate::signal::{MAX_SIGNAL, SIGCHLD};
use crate::thread;

/// Longest path `execve` takes, with its NUL (Linux's `PATH_MAX`).
const PATH_MAX: usize = 4096;
/// Longest single argument or environment string (Linux's `MAX_ARG_STRLEN`).
const MAX_ARGUMENT: usize = 32 * 4096;

/// `execve(pathname, argv, envp)`.
pub fn execve(
    context: &mut UserContext,
    path: u64,
    arguments: u64,
    environment: u64,
) -> SyscallResult {
    let path = read_string(path, PATH_MAX - 1).map_err(|error| error.unwrap_or(ENAMETOOLONG))?;
    // Names in the VFS are UTF-8 strings for now, so a path that is not cannot exist.
    let path = String::from_utf8(path).map_err(|_| ENOENT)?;
    let mut total = 0;
    let arguments = read_strings(arguments, &mut total)?;
    let environment = read_strings(environment, &mut total)?;
    let process = current()?;
    let thread = current_thread()?;
    process::exec(&process, &thread, context, &path, arguments, environment)?;
    Ok(0)
}

/// Reads a NULL-terminated array of string pointers (a NULL array is empty, as in Linux),
/// adding the space it needs on the new stack to `total`.
fn read_strings(array: u64, total: &mut usize) -> Result<Strings, Errno> {
    let mut strings = Strings::default();
    if array == 0 {
        return Ok(strings);
    }
    loop {
        let pointer = read_u64(array + strings.count() as u64 * 8)?;
        if pointer == 0 {
            return Ok(strings);
        }
        let text =
            read_string(pointer, MAX_ARGUMENT - 1).map_err(|error| error.unwrap_or(E2BIG))?;
        // The string, its NUL and its pointer; Linux allows a quarter of the stack limit.
        *total += text.len() + 1 + 8;
        if *total > STACK_LIMIT as usize / 4 {
            return Err(E2BIG);
        }
        strings.push(&text)?;
    }
}

/// `exit(status)`: ends the calling thread. If it is the last one, the process ends with that
/// status.
pub fn exit(status: i32) -> SyscallResult {
    let exit = Exit::Status(status as u8);
    match (process::current(), thread::current()) {
        (Some(process), Some(thread)) => process::leave(process, thread, exit),
        _ => {
            let name = task::current().map_or("?", |task| task.name());
            info!("user task {name} {exit}");
            crate::sched::exit_current()
        }
    }
}

/// `exit_group(status)`: ends the process. The calling thread ends like all the others, on its
/// way back to the program.
pub fn exit_group(status: i32) -> SyscallResult {
    let Some(process) = process::current() else {
        return exit(status);
    };
    process.end(Exit::Status(status as u8));
    Ok(0)
}

/// The options of `wait4` and `waitid` (`include/uapi/linux/wait.h`).
mod option {
    pub const WNOHANG: u32 = 1;
    /// Children that stopped; `wait4` calls it `WUNTRACED`.
    pub const WSTOPPED: u32 = 2;
    /// Those that ended, which `wait4` always reports.
    pub const WEXITED: u32 = 4;
    pub const WCONTINUED: u32 = 8;
    /// Leave the child as it is.
    pub const WNOWAIT: u32 = 0x100_0000;
    /// Which children count: those of the calling thread only (`__WNOTHREAD`); and those that
    /// end without `SIGCHLD` (`__WALL`, `__WCLONE`), which there are none of. All children are
    /// those of the process here.
    pub const WHOSE: u32 = 0x2000_0000 | 0x4000_0000 | 0x8000_0000;
}

/// What the options ask for, apart from children that ended.
fn wait_for(options: u32) -> WaitFor {
    WaitFor {
        ended: options & option::WEXITED != 0,
        stopped: options & option::WSTOPPED != 0,
        continued: options & option::WCONTINUED != 0,
        keep: options & option::WNOWAIT != 0,
        no_hang: options & option::WNOHANG != 0,
    }
}

/// `wait4(pid, wstatus, options, rusage)`.
pub fn wait4(pid: i64, status: u64, options: u64, usage: u64) -> SyscallResult {
    use option::*;
    // An `int`.
    let options = options as u32;
    if options & !(WNOHANG | WSTOPPED | WCONTINUED | WHOSE) != 0 {
        return Err(EINVAL);
    }
    let process = current()?;
    let selector = match pid {
        -1 => Selector::Any,
        0 => Selector::Group(process.group_identity()),
        pid if pid < -1 => Selector::group(pid.unsigned_abs() as u32)?,
        pid => Selector::process(pid as u32)?,
    };
    let Some(found) = process::wait(&process, selector, wait_for(options | WEXITED))? else {
        return Ok(0);
    };
    if status != 0 {
        write_user(status, &found.change.wait_status().to_le_bytes())?;
    }
    if usage != 0 {
        write_user(usage, &rusage(&found.usage))?;
    }
    Ok(u64::from(found.child))
}

/// `waitid(idtype, id, infop, options, rusage)`: `wait4` with more to choose from. The caller
/// says which changes it wants to hear of, can only look (`WNOWAIT`), and can name the child by
/// a descriptor. The answer is a `siginfo_t`, as that of the child's `SIGCHLD`.
pub fn waitid(id_type: u64, id: u64, info: u64, options: u64, usage: u64) -> SyscallResult {
    let found = wait_by_type(id_type as u32, id as i32, options as u32);
    let mut bytes = [0; 28];
    if let Ok(Some(found)) = &found {
        if usage != 0 {
            write_user(usage, &rusage(&found.usage))?;
        }
        let (code, status) = found.change.code_and_status();
        bytes[0..4].copy_from_slice(&i32::from(SIGCHLD).to_le_bytes());
        bytes[8..12].copy_from_slice(&code.to_le_bytes());
        bytes[16..20].copy_from_slice(&found.child.to_le_bytes());
        bytes[20..24].copy_from_slice(&found.user.to_le_bytes());
        bytes[24..28].copy_from_slice(&status.to_le_bytes());
    }
    // Zeros if nothing was found: that is how the program tells. Only the fields that count
    // here, not what is between and behind them.
    if info != 0 {
        write_user(info, &bytes[..12])?;
        write_user(info.wrapping_add(16), &bytes[16..])?;
    }
    found.map(|_| 0)
}

fn wait_by_type(id_type: u32, id: i32, options: u32) -> Result<Option<Found>, Errno> {
    use option::*;
    const P_ALL: u32 = 0;
    const P_PID: u32 = 1;
    const P_PGID: u32 = 2;
    const P_PIDFD: u32 = 3;
    const CHANGES: u32 = WEXITED | WSTOPPED | WCONTINUED;
    if options & !(CHANGES | WNOHANG | WNOWAIT | WHOSE) != 0 || options & CHANGES == 0 {
        return Err(EINVAL);
    }
    let process = current()?;
    let number = || u32::try_from(id).map_err(|_| EINVAL);
    let mut wanted = wait_for(options);
    let mut nonblocking = false;
    let selector = match id_type {
        P_ALL => Selector::Any,
        P_PID if id > 0 => Selector::process(number()?)?,
        P_PGID if id == 0 => Selector::Group(process.group_identity()),
        P_PGID => Selector::group(number()?)?,
        P_PIDFD => {
            let file = open_file(number()?.into())?;
            // With `O_NONBLOCK` it does not wait either, but says so in another way.
            nonblocking = file.nonblocking() && !wanted.no_hang;
            wanted.no_hang |= nonblocking;
            Selector::Process(file.file.process().ok_or(EBADF)?)
        }
        _ => return Err(EINVAL),
    };
    match process::wait(&process, selector, wanted)? {
        None if nonblocking => Err(EAGAIN),
        found => Ok(found),
    }
}

/// `pidfd_open(pid, flags)`: a descriptor of the process (see `crate::pidfd`). Anyone may have
/// one of any process: what it is good for is checked when it is used.
pub fn pidfd_open(pid: u64, open_flags: u64) -> SyscallResult {
    // `PIDFD_NONBLOCK`. Linux 6.12 also knows `PIDFD_THREAD`, for a single thread. That is a known
    // difference (`docs/processes.md`), planned for stage 5.
    if open_flags as u32 & !flags::O_NONBLOCK != 0 {
        return Err(EINVAL);
    }
    let pid = u32::try_from(pid as i32).ok().filter(|&pid| pid != 0);
    let pid = pid.ok_or(EINVAL)?;
    pressure::check()?;
    let Some(process) = process::find(pid) else {
        // The number may be that of a thread that is not the main one.
        return Err(process::find_thread(pid).map_or(ESRCH, |_| EINVAL));
    };
    // It is never left open for another program by mistake.
    let open_flags = open_flags as u32 | flags::O_CLOEXEC;
    descriptor(ProcessFile::new(&process), open_flags)
}

/// `getpid()`.
pub fn getpid() -> SyscallResult {
    Ok(u64::from(current()?.id))
}

/// `gettid()`.
pub fn gettid() -> SyscallResult {
    Ok(u64::from(current_thread()?.id()))
}

/// `set_tid_address(tidptr)`: where to clear the thread's ID, and wake whoever waits there, when
/// it ends. Returns the ID.
pub fn set_tid_address(address: u64) -> SyscallResult {
    let thread = current_thread()?;
    thread.clear_at_end.store(address, Ordering::Relaxed);
    Ok(u64::from(thread.id()))
}

/// `getppid()`: 0 for a process the kernel started (init too, as in Linux).
pub fn getppid() -> SyscallResult {
    Ok(u64::from(current()?.parent()))
}

/// `getuid()`, `getgid()`, `geteuid()` and `getegid()`, by syscall number.
pub fn identity(number: u64) -> SyscallResult {
    let thread = current_thread()?;
    let credentials = thread.credentials.lock();
    let id = match number {
        super::number::GETUID => credentials.user,
        super::number::GETEUID => credentials.effective_user,
        super::number::GETGID => credentials.group,
        _ => credentials.effective_group,
    };
    Ok(u64::from(id))
}

/// `setsid()`: a new session and group led by the caller; returns the session ID.
pub fn setsid() -> SyscallResult {
    let process = current()?;
    Ok(u64::from(process::new_session(&process)?))
}

/// `setpgid(pid, pgid)`: 0 for `pid` means the caller, 0 for `pgid` means `pid`.
pub fn setpgid(pid: u64, pgid: u64) -> SyscallResult {
    let process = current()?;
    // As Linux: pid 0 is the caller, group 0 is the same as the pid; then a negative group
    // (also from a negative pid) is `EINVAL`.
    let pid = match pid as i32 {
        0 => process.id as i32,
        pid => pid,
    };
    let pgid = match pgid as i32 {
        0 => pid,
        pgid => pgid,
    };
    if pgid < 0 {
        return Err(EINVAL);
    }
    if pid < 0 {
        return Err(ESRCH);
    }
    process::set_group(&process, pid as u32, pgid as u32)?;
    Ok(0)
}

/// The process `pid` names for `getpgid`/`getsid`: 0 is the caller.
fn named(pid: u64) -> Result<alloc::sync::Arc<crate::process::Process>, Errno> {
    let pid = pid as i32;
    if pid == 0 {
        return current();
    }
    u32::try_from(pid).ok().and_then(process::find).ok_or(ESRCH)
}

/// `getpgid(pid)`.
pub fn getpgid(pid: u64) -> SyscallResult {
    Ok(u64::from(named(pid)?.group()))
}

/// `getsid(pid)`.
pub fn getsid(pid: u64) -> SyscallResult {
    Ok(u64::from(named(pid)?.session()))
}

/// `getpgrp()`.
pub fn getpgrp() -> SyscallResult {
    let process = current()?;
    Ok(u64::from(process.group()))
}

/// `arch_prctl(code, addr)`: the thread pointer, which the C library sets up for
/// thread-local storage (TLS) and reads through the FS segment.
pub fn arch_prctl(code: u64, address: u64) -> SyscallResult {
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;
    match code {
        ARCH_SET_FS => {
            task::set_fs_base(address).map_err(|_| EPERM)?;
            Ok(0)
        }
        ARCH_GET_FS => {
            let task = task::current().ok_or(EINVAL)?;
            write_user(address, &task.fs_base().to_le_bytes())?;
            Ok(0)
        }
        _ => {
            // The GS base and the CPUID and shadow stack controls come when needed.
            debug!("arch_prctl {code:#x} is not implemented");
            Err(EINVAL)
        }
    }
}

/// `prctl(option, arg2, …)`: all kinds of settings of the calling process or thread. Those that
/// programs here use; the others answer `EINVAL`, as an older Linux does for what it does not
/// know.
pub fn prctl(option: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> SyscallResult {
    const PR_SET_PDEATHSIG: i32 = 1;
    const PR_GET_PDEATHSIG: i32 = 2;
    const PR_GET_DUMPABLE: i32 = 3;
    const PR_SET_DUMPABLE: i32 = 4;
    const PR_SET_NAME: i32 = 15;
    const PR_GET_NAME: i32 = 16;
    const PR_CAPBSET_READ: i32 = 23;
    const PR_SET_NO_NEW_PRIVS: i32 = 38;
    const PR_GET_NO_NEW_PRIVS: i32 = 39;
    /// `TASK_COMM_LEN`: a name of 15 bytes and its NUL.
    const NAME_SIZE: usize = 16;
    /// The last capability of Linux 6.12 (`CAP_CHECKPOINT_RESTORE`).
    const LAST_CAPABILITY: u64 = 40;
    let process = current()?;
    let rest_is_zero = a2 == 0 && a3 == 0 && a4 == 0;
    match option as i32 {
        PR_SET_PDEATHSIG => {
            let signal = u8::try_from(a1).ok().filter(|&signal| signal <= MAX_SIGNAL);
            let signal = signal.ok_or(EINVAL)?;
            process.parent_death_signal.store(signal, Ordering::Relaxed);
        }
        PR_GET_PDEATHSIG => {
            let signal = process.parent_death_signal.load(Ordering::Relaxed);
            write_user(a1, &i32::from(signal).to_le_bytes())?;
        }
        PR_GET_DUMPABLE => return Ok(process.dumpable.load(Ordering::Relaxed).into()),
        PR_SET_DUMPABLE if a1 <= 1 => process.dumpable.store(a1 == 1, Ordering::Relaxed),
        PR_SET_NAME => {
            // Byte by byte up to the NUL: the name may be the last thing on its page.
            let mut name = Vec::new();
            while name.len() < NAME_SIZE - 1 {
                let mut byte = [0];
                read_user(&mut byte, a1.wrapping_add(name.len() as u64))?;
                if byte == [0] {
                    break;
                }
                name.push(byte[0]);
            }
            current_thread()?.set_name(&String::from_utf8_lossy(&name));
        }
        PR_GET_NAME => {
            let mut bytes = [0; NAME_SIZE];
            let name = current_thread()?.name();
            bytes[..name.len()].copy_from_slice(name.as_bytes());
            write_user(a1, &bytes)?;
        }
        // Whether root's programs can get this capability. There are none here, and root may do
        // everything. Libraries ask to learn which ones the kernel knows.
        PR_CAPBSET_READ if a1 <= LAST_CAPABILITY => return Ok(1),
        PR_CAPBSET_READ => return Err(EINVAL),
        // It cannot be taken back.
        PR_SET_NO_NEW_PRIVS if a1 == 1 && rest_is_zero => {
            let given_up = &current_thread()?.no_new_privileges;
            given_up.store(true, Ordering::Relaxed);
        }
        PR_GET_NO_NEW_PRIVS if a1 == 0 && rest_is_zero => {
            let given_up = &current_thread()?.no_new_privileges;
            return Ok(given_up.load(Ordering::Relaxed).into());
        }
        option => {
            debug!("prctl {option:#x} is not implemented");
            return Err(EINVAL);
        }
    }
    Ok(0)
}

/// `getrandom(buf, buflen, flags)`: bytes from the kernel's ChaCha20 generator, which is
/// seeded at boot, so it never blocks.
pub fn getrandom(buffer: u64, length: u64, flags: u64) -> SyscallResult {
    const GRND_NONBLOCK: u64 = 1;
    const GRND_RANDOM: u64 = 2;
    const GRND_INSECURE: u64 = 4;
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0
        || flags & (GRND_RANDOM | GRND_INSECURE) == GRND_RANDOM | GRND_INSECURE
    {
        return Err(EINVAL);
    }
    let length = length.min(i32::MAX as u64);
    let mut done = 0;
    let mut chunk = [0; 256];
    while done < length {
        let size = (length - done).min(chunk.len() as u64) as usize;
        random::fill(&mut chunk[..size]);
        let written = write_user(buffer + done, &chunk[..size]);
        chunk.fill(0);
        if written.is_err() {
            // Linux reports the bytes already written, or EFAULT if there are none.
            return if done == 0 { Err(EFAULT) } else { Ok(done) };
        }
        done += size as u64;
    }
    Ok(done)
}
