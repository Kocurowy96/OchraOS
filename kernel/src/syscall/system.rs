// SPDX-License-Identifier: GPL-2.0-only

//! Syscalls about the system as a whole: its name and the clocks.

use super::{SyscallResult, current, current_thread, read_user, write_user};
use crate::errno::{
    EFAULT, EINTR, EINVAL, EOPNOTSUPP, EPERM, ERESTART_RESTARTBLOCK, ERESTARTNOHAND, ERESTARTSYS,
    Errno,
};
use crate::hostname;
use crate::process;
use crate::signal::RestartBlock;
use crate::time::{self, NANOSECONDS_PER_SECOND};

/// The Linux release whose syscall interface OchraOS aims at (the "ABI target", see
/// `docs/architecture.md`). Programs and C libraries read it to decide what they may use
/// (glibc refuses kernels older than it was built for), so it is a Linux version, marked as
/// ours by the suffix.
pub const ABI_TARGET_RELEASE: &str = "6.12.0-ochra";

/// What programs expect the system to be called.
pub const SYSTEM_NAME: &str = "Linux";

/// The kernel's own name and version (`uname -v`, `/proc/version`).
pub const VERSION: &str = concat!("OchraOS ", env!("CARGO_PKG_VERSION"));

/// `uname(buf)`: `struct utsname`, six NUL-terminated fields of 65 bytes. The system name is
/// "Linux", as programs expect of a Linux ABI; the version field says what really runs.
pub fn uname(buffer: u64) -> SyscallResult {
    const FIELD: usize = hostname::LONGEST + 1;
    let fields = [
        SYSTEM_NAME.as_bytes(),
        &hostname::HOST.get(),
        ABI_TARGET_RELEASE.as_bytes(),
        VERSION.as_bytes(),
        b"x86_64",
        &hostname::DOMAIN.get(),
    ];
    let mut bytes = [0; FIELD * 6];
    for (index, field) in fields.iter().enumerate() {
        // Every field is shorter than 65 bytes, so a NUL always follows it.
        bytes[index * FIELD..][..field.len()].copy_from_slice(field);
    }
    write_user(buffer, &bytes)?;
    Ok(0)
}

/// `sethostname(name, len)` and `setdomainname`: only root may.
pub fn set_name(name: &hostname::Name, address: u64, length: u64) -> SyscallResult {
    if !current_thread()?.credentials.lock().is_root() {
        return Err(EPERM);
    }
    // An `int`: a negative one is refused like one that is too large.
    let length = usize::try_from(length as i32).map_err(|_| EINVAL)?;
    if length > hostname::LONGEST {
        return Err(EINVAL);
    }
    let mut bytes = [0; hostname::LONGEST];
    read_user(&mut bytes[..length], address)?;
    name.set(&bytes[..length]);
    Ok(0)
}

/// Clock IDs (`include/uapi/linux/time.h`).
mod clock {
    pub const REALTIME: i32 = 0;
    pub const MONOTONIC: i32 = 1;
    pub const PROCESS_CPUTIME: i32 = 2;
    pub const THREAD_CPUTIME: i32 = 3;
    pub const MONOTONIC_RAW: i32 = 4;
    pub const REALTIME_COARSE: i32 = 5;
    pub const MONOTONIC_COARSE: i32 = 6;
    pub const BOOTTIME: i32 = 7;
}

/// The clocks, grouped by what the syscalls treat alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClockId {
    /// The wall clock.
    Real,
    /// Time since boot. Nothing suspends the machine yet, so `CLOCK_BOOTTIME` is the same.
    Monotonic,
    /// Clocks that can only be read: `CLOCK_MONOTONIC_RAW`, and the cheap ones.
    Raw,
    Coarse,
    /// The CPU time of a process, or only the part in user mode.
    Process {
        id: u32,
        user_only: bool,
    },
    /// The same of one thread.
    Thread {
        id: u32,
        user_only: bool,
    },
}

pub(super) fn clock_id(id: u64) -> Result<ClockId, Errno> {
    // A `clockid_t` is an `int`.
    let id = id as i32;
    Ok(match id {
        clock::REALTIME => ClockId::Real,
        clock::MONOTONIC | clock::BOOTTIME => ClockId::Monotonic,
        clock::MONOTONIC_RAW => ClockId::Raw,
        clock::REALTIME_COARSE | clock::MONOTONIC_COARSE => ClockId::Coarse,
        clock::PROCESS_CPUTIME => ClockId::Process {
            id: current()?.id,
            user_only: false,
        },
        clock::THREAD_CPUTIME => ClockId::Thread {
            id: current_thread()?.id(),
            user_only: false,
        },
        // Any process's or thread's clock, from `clock_getcpuclockid` or
        // `pthread_getcpuclockid`: the ID, inverted, then a bit for "this is a thread", and two
        // for the kind of clock.
        _ if id < 0 => {
            const THREAD: i32 = 4;
            let user_only = match id & 3 {
                // CPUCLOCK_PROF and CPUCLOCK_SCHED: all of it, one counted in ticks
                0 | 2 => false,
                // CPUCLOCK_VIRT
                1 => true,
                // A clock device, by descriptor.
                _ => return Err(EINVAL),
            };
            let is_thread = id & THREAD != 0;
            let process = current()?;
            let id = match !(id >> 3) {
                0 if is_thread => current_thread()?.id(),
                0 => process.id,
                id => u32::try_from(id).map_err(|_| EINVAL)?,
            };
            if is_thread {
                // Only of the caller's own process.
                let target = process::find_thread(id).ok_or(EINVAL)?;
                if target.process.id != process.id {
                    return Err(EINVAL);
                }
                ClockId::Thread { id, user_only }
            } else {
                process::find(id).ok_or(EINVAL)?;
                ClockId::Process { id, user_only }
            }
        }
        _ => return Err(EINVAL),
    })
}

/// The time of clock `id` in nanoseconds.
fn read_clock(id: u64) -> Result<u64, Errno> {
    if id as i32 == clock::REALTIME_COARSE {
        return Ok(time::realtime());
    }
    Ok(match clock_id(id)? {
        ClockId::Real => time::realtime(),
        ClockId::Monotonic | ClockId::Raw | ClockId::Coarse => time::monotonic(),
        ClockId::Process { id, user_only } => {
            let time = process::find(id).ok_or(EINVAL)?.cpu_time();
            if user_only { time.user } else { time.total() }
        }
        ClockId::Thread { id, user_only } => {
            let target = process::find_thread(id).ok_or(EINVAL)?;
            let time = target.thread.cpu_time();
            if user_only { time.user } else { time.total() }
        }
    })
}

/// A `struct timespec` (seconds, nanoseconds).
pub(super) fn timespec(nanoseconds: u64) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&(nanoseconds / NANOSECONDS_PER_SECOND).to_le_bytes());
    bytes[8..].copy_from_slice(&(nanoseconds % NANOSECONDS_PER_SECOND).to_le_bytes());
    bytes
}

/// Reads a `struct timespec` as nanoseconds; `EINVAL` for a negative time or nanoseconds out
/// of range.
pub(super) fn read_timespec(address: u64) -> Result<u64, Errno> {
    let mut bytes = [0; 16];
    read_user(&mut bytes, address)?;
    let seconds = i64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
    let nanoseconds = i64::from_le_bytes(bytes[8..].try_into().expect("8 bytes"));
    if seconds < 0 || !(0..NANOSECONDS_PER_SECOND as i64).contains(&nanoseconds) {
        return Err(EINVAL);
    }
    Ok((seconds as u64)
        .saturating_mul(NANOSECONDS_PER_SECOND)
        .saturating_add(nanoseconds as u64))
}

/// `clock_gettime(clockid, tp)`.
pub fn clock_gettime(id: u64, address: u64) -> SyscallResult {
    let now = read_clock(id)?;
    write_user(address, &timespec(now))?;
    Ok(0)
}

/// `clock_getres(clockid, res)`: 1 ns with the TSC, one tick otherwise; a tick for the
/// coarse clocks, as Linux.
pub fn clock_getres(id: u64, address: u64) -> SyscallResult {
    let tick = NANOSECONDS_PER_SECOND / u64::from(time::HZ);
    let coarse = clock_id(id)? == ClockId::Coarse;
    let resolution = if time::precise() && !coarse { 1 } else { tick };
    if address != 0 {
        write_user(address, &timespec(resolution))?;
    }
    Ok(0)
}

/// `gettimeofday(tv, tz)`: seconds and microseconds; the time zone is always UTC (zeros).
pub fn gettimeofday(address: u64, zone: u64) -> SyscallResult {
    let now = time::realtime();
    if address != 0 {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&(now / NANOSECONDS_PER_SECOND).to_le_bytes());
        bytes[8..].copy_from_slice(&(now % NANOSECONDS_PER_SECOND / 1000).to_le_bytes());
        write_user(address, &bytes)?;
    }
    if zone != 0 {
        write_user(zone, &[0; 8])?;
    }
    Ok(0)
}

/// `time(tloc)`.
pub fn time(address: u64) -> SyscallResult {
    let seconds = time::realtime() / NANOSECONDS_PER_SECOND;
    if address != 0 {
        write_user(address, &seconds.to_le_bytes())?;
    }
    Ok(seconds)
}

/// `nanosleep(req, rem)`: `clock_nanosleep` on the monotonic clock, relative.
pub fn nanosleep(request: u64, remaining: u64) -> SyscallResult {
    clock_nanosleep(clock::MONOTONIC as u64, 0, request, remaining)
}

/// `clock_nanosleep(clockid, flags, request, remain)`. A signal ends the sleep with `EINTR`
/// and, for a relative sleep, the time left in `remain`. (Linux restarts the sleep for the
/// rest of the time when no handler runs; here every signal that interrupts a sleep has a
/// handler or ends the process, since ignored signals are dropped when sent.)
pub fn clock_nanosleep(id: u64, flags: u64, request: u64, remaining: u64) -> SyscallResult {
    const TIMER_ABSTIME: u64 = 1;
    match clock_id(id)? {
        ClockId::Real | ClockId::Monotonic => {}
        ClockId::Raw | ClockId::Coarse => return Err(EOPNOTSUPP),
        // Until a process has run for so long: not there yet.
        ClockId::Process { .. } | ClockId::Thread { .. } => return Err(EINVAL),
    }
    let start = read_clock(id)?;
    let duration = read_timespec(request)?;
    let absolute = flags & TIMER_ABSTIME != 0;
    // The deadline on the monotonic clock, which the sleep uses.
    let wait = if absolute {
        duration.saturating_sub(start)
    } else {
        duration
    };
    let deadline = time::monotonic().saturating_add(wait);
    if absolute {
        // The same deadline again, whenever it restarts.
        return match time::sleep_until(deadline) {
            Err(ERESTARTSYS) => Err(ERESTARTNOHAND),
            result => result.map(|()| 0),
        };
    }
    sleep_relative(deadline, remaining)
}

/// A relative sleep until `deadline`. Interrupted, it writes the time left to `remaining`
/// and leaves the deadline for `restart_syscall`: a stop signal (Ctrl-Z) and `SIGCONT`, or
/// a signal without a handler, do not cut the sleep short (Linux's `hrtimer_nanosleep`).
fn sleep_relative(deadline: u64, remaining: u64) -> SyscallResult {
    match time::sleep_until(deadline) {
        Ok(()) => Ok(0),
        Err(ERESTARTSYS) => {
            if remaining != 0 {
                let left = deadline.saturating_sub(time::monotonic());
                write_user(remaining, &timespec(left)).map_err(|_| EFAULT)?;
            }
            let thread = crate::thread::current().ok_or(EINTR)?;
            thread.signals.lock().restart_block = Some(RestartBlock::Sleep {
                deadline,
                remaining,
            });
            Err(ERESTART_RESTARTBLOCK)
        }
        Err(error) => Err(error),
    }
}

/// `restart_syscall()`: goes on with the syscall a signal interrupted (the kernel makes the
/// program call it; programs never do). Without a saved restart block, `EINTR`.
pub fn restart_syscall() -> SyscallResult {
    let thread = crate::thread::current().ok_or(EINTR)?;
    let block = thread.signals.lock().restart_block.take();
    match block {
        Some(RestartBlock::Sleep {
            deadline,
            remaining,
        }) => sleep_relative(deadline, remaining),
        Some(RestartBlock::Futex(wait)) => super::futex::run(wait),
        None => Err(EINTR),
    }
}
