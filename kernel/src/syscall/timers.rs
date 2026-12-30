// SPDX-License-Identifier: GPL-2.0-only

//! Timers that send signals: `alarm`, `setitimer`, `getitimer`, and POSIX timers
//! (`timer_create` and its relatives). How they work is in `crate::timers`.

use alloc::sync::Arc;

use super::system::{ClockId, clock_id, read_timespec, timespec};
use super::{SyscallResult, current, read_user, write_user};
use crate::errno::{EINVAL, EOPNOTSUPP, Errno};
use crate::signal::{MAX_SIGNAL, SIGALRM};
use crate::time::{self, NANOSECONDS_PER_SECOND};
use crate::timers::{self, Clock, First, Key, Setting};

const NANOSECONDS_PER_MICROSECOND: u64 = 1000;

/// `alarm(seconds)`: `SIGALRM` after that time, or never for 0. Returns how many seconds were
/// left of the last one.
pub fn alarm(seconds: u64) -> SyscallResult {
    // An `unsigned int`.
    let first = match seconds as u32 {
        0 => First::Never,
        seconds => First::In(u64::from(seconds) * NANOSECONDS_PER_SECOND),
    };
    let old = timers::set(&current()?, Key::Alarm, first, 0)?.first;
    // To the nearest second, but not 0: that would mean that there was no alarm.
    let seconds = (old + NANOSECONDS_PER_SECOND / 2) / NANOSECONDS_PER_SECOND;
    Ok(if old != 0 { seconds.max(1) } else { 0 })
}

/// `ITIMER_REAL`, `ITIMER_VIRTUAL` and `ITIMER_PROF`.
fn interval_timer(which: u64) -> Result<Key, Errno> {
    match which as i32 {
        0 => Ok(Key::Alarm),
        1 => Ok(Key::Virtual),
        2 => Ok(Key::Profile),
        _ => Err(EINVAL),
    }
}

/// Reads a `struct timeval` (seconds, microseconds) as nanoseconds.
fn timeval(bytes: &[u8]) -> Result<u64, Errno> {
    let word = |at: usize| i64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
    let (seconds, microseconds) = (word(0), word(8));
    if seconds < 0 || !(0..1_000_000).contains(&microseconds) {
        return Err(EINVAL);
    }
    Ok((seconds as u64)
        .saturating_mul(NANOSECONDS_PER_SECOND)
        .saturating_add(microseconds as u64 * NANOSECONDS_PER_MICROSECOND))
}

/// Writes a `struct itimerval`: the interval, then the time left. A timer that is on never
/// shows 0.
fn write_interval_timer(address: u64, setting: Setting) -> Result<(), Errno> {
    let mut bytes = [0; 32];
    let first = match setting.first {
        0 => 0,
        first => first.max(NANOSECONDS_PER_MICROSECOND),
    };
    for (index, time) in [setting.interval, first].into_iter().enumerate() {
        let seconds = time / NANOSECONDS_PER_SECOND;
        let microseconds = time % NANOSECONDS_PER_SECOND / NANOSECONDS_PER_MICROSECOND;
        bytes[index * 16..][..8].copy_from_slice(&seconds.to_le_bytes());
        bytes[index * 16 + 8..][..8].copy_from_slice(&microseconds.to_le_bytes());
    }
    write_user(address, &bytes)
}

/// `getitimer(which, curr_value)`.
pub fn getitimer(which: u64, address: u64) -> SyscallResult {
    let setting = timers::get(&*current()?, interval_timer(which)?)?;
    write_interval_timer(address, setting)?;
    Ok(0)
}

/// `setitimer(which, new_value, old_value)`. Linux takes a NULL `new_value` as zeros.
pub fn setitimer(which: u64, new: u64, old: u64) -> SyscallResult {
    let mut bytes = [0; 32];
    if new != 0 {
        read_user(&mut bytes, new)?;
    }
    let (interval, first) = (timeval(&bytes[..16])?, timeval(&bytes[16..])?);
    let first = match first {
        0 => First::Never,
        time => First::In(time),
    };
    let before = timers::set(&current()?, interval_timer(which)?, first, interval)?;
    if old != 0 {
        write_interval_timer(old, before)?;
    }
    Ok(0)
}

/// `timer_create(clockid, sevp, timerid)`.
pub fn timer_create(clock: u64, event: u64, id: u64) -> SyscallResult {
    /// `sigev_notify`: no signal, or one for this very thread; else one for the process.
    const SIGEV_NONE: u32 = 1;
    const SIGEV_THREAD_ID: u32 = 4;
    let process = current()?;
    let id_of_clock = clock_id(clock)?;
    let zero = match id_of_clock {
        ClockId::Real => time::realtime().saturating_sub(time::monotonic()),
        _ => 0,
    };
    let mut threads = timers::Threads::default();
    let clock = match id_of_clock {
        ClockId::Real | ClockId::Monotonic => Clock::Real,
        ClockId::Coarse | ClockId::Raw => return Err(EOPNOTSUPP),
        ClockId::Process { id, user_only } if id == process.id => match user_only {
            true => Clock::User,
            false => Clock::Cpu,
        },
        ClockId::Thread { id, user_only } => {
            let thread = process.thread(id).ok_or(EINVAL)?;
            threads.measured = Some(Arc::downgrade(&thread));
            match user_only {
                true => Clock::User,
                false => Clock::Cpu,
            }
        }
        // Of another process: allowed on Linux, but nobody needs it so far.
        ClockId::Process { .. } => return Err(EINVAL),
    };
    // Without a `struct sigevent`: `SIGALRM`, with the timer's ID as its value.
    let (signal, value) = if event == 0 {
        (Some(SIGALRM), None)
    } else {
        let mut bytes = [0; 64];
        read_user(&mut bytes, event)?;
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
        let value = u64::from(word(0)) | u64::from(word(4)) << 32;
        let signal = u8::try_from(word(8)).ok();
        let signal = signal.filter(|signal| (1..=MAX_SIGNAL).contains(signal));
        let signal = match word(12) {
            SIGEV_NONE => None,
            // `SIGEV_SIGNAL` and `SIGEV_THREAD`: the C library makes the thread.
            0 | 2 => Some(signal.ok_or(EINVAL)?),
            SIGEV_THREAD_ID => {
                let thread = process.thread(word(16)).ok_or(EINVAL)?;
                threads.receiver = Some(Arc::downgrade(&thread));
                Some(signal.ok_or(EINVAL)?)
            }
            _ => return Err(EINVAL),
        };
        (signal, Some(value))
    };
    let timer = timers::create(&process, clock, threads, zero, signal, value)?;
    if let Err(error) = write_user(id, &timer.to_le_bytes()) {
        timers::delete(&process, timer)?;
        return Err(error);
    }
    Ok(0)
}

/// Writes a `struct itimerspec`: the interval, then the time left.
fn write_setting(address: u64, setting: Setting) -> Result<(), Errno> {
    write_user(address, &timespec(setting.interval))?;
    write_user(address + 16, &timespec(setting.first))
}

/// `timer_settime(timerid, flags, new_value, old_value)`.
pub fn timer_settime(id: u64, flags: u64, new: u64, old: u64) -> SyscallResult {
    const TIMER_ABSTIME: u64 = 1;
    if new == 0 {
        return Err(EINVAL);
    }
    let (interval, first) = (read_timespec(new)?, read_timespec(new.wrapping_add(16))?);
    let process = current()?;
    let key = Key::Posix(id as i32);
    let first = match first {
        0 => First::Never,
        time if flags & TIMER_ABSTIME == 0 => First::In(time),
        time => First::At(time.saturating_sub(timers::zero(&process, id as i32)?)),
    };
    let before = timers::set(&process, key, first, interval)?;
    if old != 0 {
        write_setting(old, before)?;
    }
    Ok(0)
}

/// `timer_gettime(timerid, curr_value)`.
pub fn timer_gettime(id: u64, address: u64) -> SyscallResult {
    let setting = timers::get(&*current()?, Key::Posix(id as i32))?;
    write_setting(address, setting)?;
    Ok(0)
}

/// `timer_getoverrun(timerid)`.
pub fn timer_getoverrun(id: u64) -> SyscallResult {
    Ok(timers::last_overrun(&*current()?, id as i32)? as u64)
}

/// `timer_delete(timerid)`.
pub fn timer_delete(id: u64) -> SyscallResult {
    timers::delete(&*current()?, id as i32)?;
    Ok(0)
}
