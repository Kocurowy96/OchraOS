// SPDX-License-Identifier: GPL-2.0-only

//! What programs may ask and tell the scheduler: `sched_yield`, `nice` values, and queries
//! about CPUs and policies. OchraOS has one policy, round-robin for everyone, which it calls
//! by the name of Linux's normal one (`SCHED_OTHER`).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::{SyscallResult, current, current_thread, write_user};
use crate::errno::{EACCES, EINVAL, EPERM, ESRCH, Errno};
use crate::process::{self, Process};
use crate::sched::{self, UserThread};
use crate::time;

/// `sched_yield()`: lets the next task run.
pub fn sched_yield() -> SyscallResult {
    sched::schedule();
    Ok(0)
}

/// What these calls call a process is a thread, by its ID: that of a process is its main
/// thread. 0 is the caller.
fn target(id: u64) -> Result<UserThread, Errno> {
    match id as i32 {
        0 => caller(),
        id if id < 0 => Err(EINVAL),
        id => process::find_thread(id as u32).ok_or(ESRCH),
    }
}

fn caller() -> Result<UserThread, Errno> {
    Ok(UserThread {
        process: current()?,
        thread: current_thread()?,
    })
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

/// The threads that `getpriority` and `setpriority` mean: one, or all of a process group or of
/// a user. (POSIX speaks of processes; on Linux every thread has its own nice value.)
fn chosen(which: u64, who: u64) -> Result<Vec<UserThread>, Errno> {
    const PRIO_PROCESS: i32 = 0;
    const PRIO_PGRP: i32 = 1;
    const PRIO_USER: i32 = 2;
    let caller = caller()?;
    let who = who as u32;
    let found = match which as i32 {
        PRIO_PROCESS if who == 0 => alloc::vec![caller],
        PRIO_PROCESS => process::find_thread(who).into_iter().collect(),
        PRIO_PGRP => {
            let group = if who == 0 {
                caller.process.group()
            } else {
                who
            };
            threads_of(process::matching(|process| process.group() == group))
        }
        PRIO_USER => {
            let own = caller.thread.credentials.lock().user;
            let user = if who == 0 { own } else { who };
            let mut threads = threads_of(process::matching(|_| true));
            threads.retain(|target| target.thread.credentials.lock().user == user);
            threads
        }
        _ => return Err(EINVAL),
    };
    match found.is_empty() {
        true => Err(ESRCH),
        false => Ok(found),
    }
}

fn threads_of(processes: Vec<Arc<Process>>) -> Vec<UserThread> {
    let mut found = Vec::new();
    for process in &processes {
        process.with_threads(|threads| {
            found.extend(threads.iter().map(|thread| UserThread {
                process: process.clone(),
                thread: thread.clone(),
            }));
        });
    }
    found
}

/// `getpriority(which, who)`: the lowest nice value among them, as 20 minus it: a syscall
/// cannot return negative numbers, those are errors. The C library turns it back.
pub fn getpriority(which: u64, who: u64) -> SyscallResult {
    let nice = chosen(which, who)?
        .iter()
        .map(|target| target.thread.nice.load(Ordering::Relaxed))
        .min();
    Ok((20 - nice.unwrap_or(0)) as u64)
}

/// `setpriority(which, who, prio)`: sets the nice value. Everyone may become nicer; only root
/// may become less so again, or change the threads of others.
pub fn setpriority(which: u64, who: u64, nice: u64) -> SyscallResult {
    let nice = (nice as i32).clamp(-20, 19);
    let caller = current_thread()?.credentials.lock().clone();
    let mut result = Err(ESRCH);
    for UserThread { thread, .. } in chosen(which, who)? {
        let own = {
            let credentials = thread.credentials.lock();
            [credentials.user, credentials.effective_user].contains(&caller.effective_user)
        };
        if !caller.is_root() && !own {
            result = Err(EPERM);
        } else if !caller.is_root() && nice < thread.nice.load(Ordering::Relaxed) {
            result = Err(EACCES);
        } else {
            thread.nice.store(nice, Ordering::Relaxed);
            // An error with an earlier one stays.
            if result == Err(ESRCH) {
                result = Ok(0);
            }
        }
    }
    result
}
