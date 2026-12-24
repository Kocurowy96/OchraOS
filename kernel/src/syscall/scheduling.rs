// SPDX-License-Identifier: GPL-2.0-only

//! What programs may ask and tell the scheduler: `sched_yield`, `nice` values, and queries
//! about CPUs and policies. OchraOS has one policy, round-robin for everyone, which it calls
//! by the name of Linux's normal one (`SCHED_OTHER`).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::{SyscallResult, current, write_user};
use crate::errno::{EACCES, EINVAL, EPERM, ESRCH, Errno};
use crate::process::{self, Process};
use crate::{sched, time};

/// `sched_yield()`: lets the next task run.
pub fn sched_yield() -> SyscallResult {
    sched::schedule();
    Ok(0)
}

/// The process with this ID, or the caller for 0.
fn target(pid: u64) -> Result<Arc<Process>, Errno> {
    match pid as i32 {
        0 => current(),
        pid if pid < 0 => Err(EINVAL),
        pid => process::find(pid as u32).ok_or(ESRCH),
    }
}

/// `sched_getaffinity(pid, cpusetsize, mask)`: on which CPUs the process may run, a bit for
/// each: all of them. Returns how many bytes that takes.
pub fn sched_getaffinity(pid: u64, size: u64, address: u64) -> SyscallResult {
    let cpus = time::cpus() as usize;
    let words = cpus.div_ceil(64);
    // Too small for all CPUs, or not whole `long`s.
    if size.saturating_mul(8) < cpus as u64 || !size.is_multiple_of(8) {
        return Err(EINVAL);
    }
    target(pid)?;
    let mut mask = Vec::new();
    for word in 0..words {
        let in_word = (cpus - word * 64).min(64);
        mask.extend_from_slice(&(u64::MAX >> (64 - in_word)).to_le_bytes());
    }
    let length = mask.len().min(size as usize);
    write_user(address, &mask[..length])?;
    Ok(length as u64)
}

/// `sched_getscheduler(pid)`: `SCHED_OTHER`.
pub fn sched_getscheduler(pid: u64) -> SyscallResult {
    target(pid).map(|_| 0)
}

/// `sched_getparam(pid, param)`: the priority, which only real-time policies have.
pub fn sched_getparam(pid: u64, address: u64) -> SyscallResult {
    if address == 0 {
        return Err(EINVAL);
    }
    target(pid)?;
    write_user(address, &[0; 4])?;
    Ok(0)
}

/// `sched_get_priority_max(policy)` and `sched_get_priority_min`: the range of priorities
/// that a policy has on Linux.
pub fn priority_limit(policy: u64, highest: bool) -> SyscallResult {
    match policy as i32 {
        // SCHED_FIFO, SCHED_RR
        1 | 2 if highest => Ok(99),
        1 | 2 => Ok(1),
        // SCHED_OTHER, SCHED_BATCH, SCHED_IDLE, SCHED_DEADLINE, SCHED_EXT
        0 | 3 | 5 | 6 | 7 => Ok(0),
        _ => Err(EINVAL),
    }
}

/// The processes that `getpriority` and `setpriority` mean.
fn chosen(which: u64, who: u64) -> Result<Vec<Arc<Process>>, Errno> {
    const PRIO_PROCESS: i32 = 0;
    const PRIO_PGRP: i32 = 1;
    const PRIO_USER: i32 = 2;
    let caller = current()?;
    let who = who as u32;
    let found = match which as i32 {
        PRIO_PROCESS if who == 0 => alloc::vec![caller],
        PRIO_PROCESS => process::find(who).into_iter().collect(),
        PRIO_PGRP => {
            let group = if who == 0 { caller.group() } else { who };
            process::matching(|process| process.group() == group)
        }
        PRIO_USER => {
            let own = caller.credentials.lock().user;
            let user = if who == 0 { own } else { who };
            process::matching(|process| process.credentials.lock().user == user)
        }
        _ => return Err(EINVAL),
    };
    match found.is_empty() {
        true => Err(ESRCH),
        false => Ok(found),
    }
}

/// `getpriority(which, who)`: the lowest nice value among them, as 20 minus it: a syscall
/// cannot return negative numbers, those are errors. The C library turns it back.
pub fn getpriority(which: u64, who: u64) -> SyscallResult {
    let nice = chosen(which, who)?
        .iter()
        .map(|process| process.nice.load(Ordering::Relaxed))
        .min();
    Ok((20 - nice.unwrap_or(0)) as u64)
}

/// `setpriority(which, who, prio)`: sets the nice value. Everyone may become nicer; only root
/// may become less so again, or change the processes of others.
pub fn setpriority(which: u64, who: u64, nice: u64) -> SyscallResult {
    let nice = (nice as i32).clamp(-20, 19);
    let caller = current()?.credentials.lock().clone();
    let mut result = Err(ESRCH);
    for process in chosen(which, who)? {
        let user = process.credentials.lock().user;
        let own = caller.effective_user == user
            || caller.effective_user == process.credentials.lock().effective_user;
        if !caller.is_root() && !own {
            result = Err(EPERM);
        } else if !caller.is_root() && nice < process.nice.load(Ordering::Relaxed) {
            result = Err(EACCES);
        } else {
            process.nice.store(nice, Ordering::Relaxed);
            // An error with an earlier one stays.
            if result == Err(ESRCH) {
                result = Ok(0);
            }
        }
    }
    result
}
