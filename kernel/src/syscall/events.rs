// SPDX-License-Identifier: GPL-2.0-only

//! Files that tell of events: `eventfd`, `timerfd`, and `epoll`, which waits for many files at
//! once. How they work is in `crate::eventfd`, `crate::timerfd` and `crate::epoll`.

use alloc::sync::Arc;

use ochra_frame::mm::user::USER_END;

use super::files::open_file;
use super::poll::{self, Deadline, deadline_after, wait_for_events, with_mask};
use super::system::{ClockId, clock_id, read_timespec};
use super::timers::write_setting;
use super::{SyscallResult, current, read_user, write_user};
use crate::epoll::{self, Epoll, Interest};
use crate::errno::{EBADF, EFAULT, EINTR, EINVAL, EPERM, Errno};
use crate::eventfd::EventFile;
use crate::file::{Descriptor, File, OpenFile, flags};
use crate::pressure;
use crate::thread;
use crate::time;
use crate::timerfd::TimerFile;
use crate::timers::First;

/// Checks that `given` has no flags but `O_CLOEXEC` and `O_NONBLOCK` (which these calls name in
/// their own way, with the same bits).
fn checked_flags(given: u64) -> Result<u32, Errno> {
    // An `int`.
    let given = given as u32;
    if given & !(flags::O_CLOEXEC | flags::O_NONBLOCK) != 0 {
        return Err(EINVAL);
    }
    Ok(given)
}

/// A descriptor for a new file.
pub(super) fn descriptor(file: Arc<dyn File>, open_flags: u32) -> SyscallResult {
    let descriptor = Descriptor {
        file: OpenFile::new(file, open_flags),
        close_on_exec: open_flags & flags::O_CLOEXEC != 0,
    };
    current()?.files.lock().insert(descriptor, 0)
}

/// `eventfd2(initval, flags)`, and `eventfd`, which has no flags.
pub fn eventfd2(count: u64, event_flags: u64) -> SyscallResult {
    const EFD_SEMAPHORE: u64 = 1;
    let open_flags = checked_flags(event_flags & !EFD_SEMAPHORE)?;
    pressure::check()?;
    // An `unsigned int`.
    let count = u64::from(count as u32);
    let file = EventFile::new(count, event_flags & EFD_SEMAPHORE != 0);
    descriptor(file, open_flags)
}

/// `timerfd_create(clockid, flags)`.
pub fn timerfd_create(clock: u64, timer_flags: u64) -> SyscallResult {
    /// The clocks that also wake a sleeping machine, and those that they show.
    const REALTIME_ALARM: u64 = 8;
    const BOOTTIME_ALARM: u64 = 9;
    let open_flags = checked_flags(timer_flags)?;
    let wakes = matches!(clock, REALTIME_ALARM | BOOTTIME_ALARM);
    if wakes && !thread::credentials().is_root() {
        return Err(EPERM);
    }
    let zero = match clock {
        REALTIME_ALARM => time::boot_time(),
        BOOTTIME_ALARM => 0,
        _ => match clock_id(clock)? {
            ClockId::Real => time::boot_time(),
            ClockId::Monotonic => 0,
            _ => return Err(EINVAL),
        },
    };
    pressure::check()?;
    descriptor(TimerFile::new(zero), open_flags)
}

/// `timerfd_settime(fd, flags, new_value, old_value)`.
pub fn timerfd_settime(fd: u64, set_flags: u64, new: u64, old: u64) -> SyscallResult {
    const TFD_TIMER_ABSTIME: u64 = 1;
    /// To end a read with an error when someone sets the clock. Nobody can, yet.
    const TFD_TIMER_CANCEL_ON_SET: u64 = 2;
    let (interval, first) = (read_timespec(new)?, read_timespec(new.wrapping_add(16))?);
    if set_flags & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 {
        return Err(EINVAL);
    }
    let file = open_file(fd)?;
    let timer = file.file.timer().ok_or(EINVAL)?;
    pressure::check()?;
    let first = match first {
        0 => First::Never,
        time if set_flags & TFD_TIMER_ABSTIME == 0 => First::In(time),
        time => First::At(time),
    };
    let before = timer.set(first, interval);
    if old != 0 {
        write_setting(old, before)?;
    }
    Ok(0)
}

/// `timerfd_gettime(fd, curr_value)`.
pub fn timerfd_gettime(fd: u64, address: u64) -> SyscallResult {
    let file = open_file(fd)?;
    let timer = file.file.timer().ok_or(EINVAL)?;
    write_setting(address, timer.get())?;
    Ok(0)
}

/// `epoll_create1(flags)`.
pub fn epoll_create1(epoll_flags: u64) -> SyscallResult {
    let epoll_flags = epoll_flags as u32;
    if epoll_flags & !flags::O_CLOEXEC != 0 {
        return Err(EINVAL);
    }
    pressure::check()?;
    descriptor(Epoll::new(thread::credentials().user), epoll_flags)
}

/// `epoll_create(size)`: the size has not meant anything for long, but it must not be 0.
pub fn epoll_create(size: u64) -> SyscallResult {
    if size as i32 <= 0 {
        return Err(EINVAL);
    }
    epoll_create1(0)
}

/// A `struct epoll_event`: `uint32_t events; uint64_t data;` without a gap, on x86-64.
const EVENT_SIZE: usize = 12;

/// `epoll_ctl(epfd, op, fd, event)`.
pub fn epoll_ctl(epfd: u64, operation: u64, fd: u64, event: u64) -> SyscallResult {
    const EPOLL_CTL_ADD: i32 = 1;
    const EPOLL_CTL_DEL: i32 = 2;
    const EPOLL_CTL_MOD: i32 = 3;
    let operation = operation as i32;
    let mut interest = Interest::default();
    if operation != EPOLL_CTL_DEL {
        let mut bytes = [0; EVENT_SIZE];
        read_user(&mut bytes, event)?;
        interest.events = u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes"));
        interest.data = u64::from_le_bytes(bytes[4..].try_into().expect("8 bytes"));
    }
    let this = open_file(epfd)?;
    let file = open_file(fd)?;
    if !file.file.can_poll() {
        return Err(EPERM);
    }
    let epoll = this.file.epoll().ok_or(EINVAL)?;
    if Arc::ptr_eq(&this, &file) {
        return Err(EINVAL);
    }
    let fd = u32::try_from(fd).map_err(|_| EBADF)?;
    match operation {
        EPOLL_CTL_ADD => epoll::add(&this, &file, fd, interest)?,
        EPOLL_CTL_DEL => epoll.remove(&file, fd)?,
        EPOLL_CTL_MOD => epoll.change(&file, fd, interest)?,
        _ => return Err(EINVAL),
    }
    Ok(0)
}

/// The common part of the three ways to wait.
fn wait(epfd: u64, address: u64, most: u64, deadline: Deadline) -> Result<usize, Errno> {
    let most = usize::try_from(most as i32).map_err(|_| EINVAL)?;
    if most == 0 || most > i32::MAX as usize / EVENT_SIZE {
        return Err(EINVAL);
    }
    // The rest of the address shows only when there is something to write.
    let end = address.checked_add((most * EVENT_SIZE) as u64);
    if end.is_none_or(|end| end > USER_END) {
        return Err(EFAULT);
    }
    let this = open_file(epfd)?;
    let epoll = this.file.epoll().ok_or(EINVAL)?;
    // Always `EINTR` after a signal: it is not started again, whatever the handler's flags say.
    wait_for_events(core::slice::from_ref(&this), deadline, EINTR, || {
        epoll.take(most, |index, found| {
            let mut bytes = [0; EVENT_SIZE];
            bytes[..4].copy_from_slice(&found.events.to_le_bytes());
            bytes[4..].copy_from_slice(&found.data.to_le_bytes());
            write_user(address + (index * EVENT_SIZE) as u64, &bytes)
        })
    })
}

/// A timeout in milliseconds, negative for none.
fn milliseconds(timeout: u64) -> Deadline {
    let timeout = u64::try_from(timeout as i32).ok()?;
    deadline_after(timeout * 1_000_000)
}

/// `epoll_wait(epfd, events, maxevents, timeout)`.
pub fn epoll_wait(epfd: u64, address: u64, most: u64, timeout: u64) -> SyscallResult {
    wait(epfd, address, most, milliseconds(timeout)).map(|count| count as u64)
}

/// The same with a signal mask for the wait.
fn masked_wait(
    epfd: u64,
    address: u64,
    most: u64,
    deadline: Deadline,
    mask: u64,
    set_size: u64,
) -> SyscallResult {
    if mask != 0 && set_size != poll::SET_SIZE {
        return Err(EINVAL);
    }
    with_mask(mask, || wait(epfd, address, most, deadline)).map(|count| count as u64)
}

/// `epoll_pwait(epfd, events, maxevents, timeout, sigmask, sigsetsize)`.
pub fn epoll_pwait(
    epfd: u64,
    address: u64,
    most: u64,
    timeout: u64,
    mask: u64,
    set_size: u64,
) -> SyscallResult {
    masked_wait(epfd, address, most, milliseconds(timeout), mask, set_size)
}

/// `epoll_pwait2(epfd, events, maxevents, timeout, sigmask, sigsetsize)`: the timeout as a
/// `struct timespec` (NULL for none), which is not written back.
pub fn epoll_pwait2(
    epfd: u64,
    address: u64,
    most: u64,
    timeout: u64,
    mask: u64,
    set_size: u64,
) -> SyscallResult {
    let deadline = match timeout {
        0 => None,
        timeout => deadline_after(poll::read_time(timeout, 1)?),
    };
    masked_wait(epfd, address, most, deadline, mask, set_size)
}
