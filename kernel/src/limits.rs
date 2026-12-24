// SPDX-License-Identifier: GPL-2.0-only

//! Resource limits of processes (`man 2 getrlimit`, `ulimit` in the shell).
//!
//! Every limit can be set and read, and a child inherits it, but only two are enforced: the
//! number of descriptors ([`Resource::Descriptors`], in the table of descriptors) and the size
//! of files ([`Resource::FileSize`]). What the others would limit, the kernel limits for all
//! processes together (memory, the number of processes: `pressure.rs`) or does not have
//! (core dumps, real-time priorities).

use crate::errno::{EINVAL, EPERM, Errno};
use crate::file::{DEFAULT_DESCRIPTORS, MAX_DESCRIPTORS};
use crate::memory::STACK_LIMIT;
use crate::process;

/// No limit (`RLIM_INFINITY`).
pub const INFINITY: u64 = u64::MAX;

/// How many kinds there are (Linux's `RLIM_NLIMITS`).
const COUNT: usize = 16;

/// The kinds that the kernel uses itself, by Linux's numbers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    FileSize = 1,
    Descriptors = 7,
}

/// One limit: the soft one counts, the hard one is how far a program may raise it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub soft: u64,
    pub hard: u64,
}

/// The limits of one process.
#[derive(Clone)]
pub struct Limits([Limit; COUNT]);

impl Limits {
    /// What Linux gives init, in the order of the numbers.
    pub fn new() -> Self {
        let same = |value| Limit {
            soft: value,
            hard: value,
        };
        let raisable = |soft, hard| Limit { soft, hard };
        let processes = crate::pressure::process_limit() as u64;
        Self([
            same(INFINITY),                                         // CPU time
            same(INFINITY),                                         // file size
            same(INFINITY),                                         // data segment
            raisable(STACK_LIMIT, INFINITY),                        // stack
            raisable(0, INFINITY),                                  // core dump
            same(INFINITY),                                         // resident memory
            same(processes),                                        // processes
            raisable(DEFAULT_DESCRIPTORS as u64, HARD_DESCRIPTORS), // descriptors
            same(8 * 1024 * 1024),                                  // locked memory
            same(INFINITY),                                         // address space
            same(INFINITY),                                         // file locks
            same(processes),                                        // pending signals
            same(819_200),                                          // message queues
            same(0),                                                // nice
            same(0),                                                // real-time priority
            same(INFINITY),                                         // real-time CPU time
        ])
    }

    /// Limit number `resource`; `EINVAL` for one that does not exist.
    pub fn get(&self, resource: u64) -> Result<Limit, Errno> {
        let index = usize::try_from(resource).map_err(|_| EINVAL)?;
        self.0.get(index).copied().ok_or(EINVAL)
    }

    /// Changes it. Only root may raise a hard limit, and nobody that of the descriptors past
    /// what the kernel can do.
    pub fn set(&mut self, resource: u64, new: Limit, is_root: bool) -> Result<(), Errno> {
        let old = self.get(resource)?;
        if new.soft > new.hard {
            return Err(EINVAL);
        }
        if resource == Resource::Descriptors as u64 && new.hard > MAX_DESCRIPTORS as u64 {
            return Err(EPERM);
        }
        if new.hard > old.hard && !is_root {
            return Err(EPERM);
        }
        self.0[resource as usize] = new;
        Ok(())
    }
}

/// Linux's hard limit for descriptors, before systemd raises it.
const HARD_DESCRIPTORS: u64 = 4096;

/// The soft limit of the calling process; none for the kernel's own tasks.
pub fn own(resource: Resource) -> u64 {
    process::current().map_or(INFINITY, |process| {
        process.limits.lock().0[resource as usize].soft
    })
}
