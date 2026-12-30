// SPDX-License-Identifier: GPL-2.0-only

//! CPU time: how long a task has run, and how much of it in user mode.
//!
//! The total is exact: the scheduler reads the clock whenever a task gets a CPU or leaves it.
//! Its split into user and system time is an estimate. Reading the clock at every syscall
//! would make all of them slower, so each timer tick only notes which of the two it
//! interrupted, and the total is divided in that proportion. Linux does the same (the
//! "tick-based" accounting that most distributions use).

use core::sync::atomic::{AtomicU64, Ordering};

/// The scheduler's stopwatch of one task.
///
/// `ran` and `since` change, and are read, only under the run queue lock, so they always fit
/// together.
#[derive(Default)]
pub struct Stopwatch {
    /// Nanoseconds on a CPU, up to the last time the task left one.
    ran: AtomicU64,
    /// When it got the CPU it is on now; 0 while it is on none.
    since: AtomicU64,
    /// Timer ticks that interrupted it in user mode, and in the kernel.
    user_ticks: AtomicU64,
    system_ticks: AtomicU64,
    /// How often it left the CPU to wait for something, and how often because its time was up.
    waits: AtomicU64,
    preemptions: AtomicU64,
}

/// What a [`Stopwatch`] shows at one moment.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reading {
    /// Nanoseconds on a CPU.
    pub ran: u64,
    pub user_ticks: u64,
    pub system_ticks: u64,
    pub waits: u64,
    pub preemptions: u64,
}

impl Reading {
    /// Adds what another task used: a process's threads together.
    pub fn add(&mut self, other: &Self) {
        self.ran += other.ran;
        self.user_ticks += other.user_ticks;
        self.system_ticks += other.system_ticks;
        self.waits += other.waits;
        self.preemptions += other.preemptions;
    }
}

/// Why a task leaves its CPU.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Leaving {
    ToWait,
    Preempted,
}

impl Stopwatch {
    /// The task gets a CPU.
    pub fn start(&self, now: u64) {
        self.since.store(now, Ordering::Relaxed);
    }

    /// The task leaves its CPU.
    pub fn stop(&self, now: u64, why: Leaving) {
        self.ran.store(self.ran_until(now), Ordering::Relaxed);
        self.since.store(0, Ordering::Relaxed);
        let count = match why {
            Leaving::ToWait => &self.waits,
            Leaving::Preempted => &self.preemptions,
        };
        count.fetch_add(1, Ordering::Relaxed);
    }

    /// A timer tick interrupted the task.
    pub fn tick(&self, user_mode: bool) {
        let count = match user_mode {
            true => &self.user_ticks,
            false => &self.system_ticks,
        };
        count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn read(&self, now: u64) -> Reading {
        let value = |count: &AtomicU64| count.load(Ordering::Relaxed);
        Reading {
            ran: self.ran_until(now),
            user_ticks: value(&self.user_ticks),
            system_ticks: value(&self.system_ticks),
            waits: value(&self.waits),
            preemptions: value(&self.preemptions),
        }
    }

    fn ran_until(&self, now: u64) -> u64 {
        let since = match self.since.load(Ordering::Relaxed) {
            0 => now,
            since => since,
        };
        // The clocks of two CPUs may be a few nanoseconds apart.
        self.ran.load(Ordering::Relaxed) + now.saturating_sub(since)
    }
}

/// User and system time in nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Split {
    pub user: u64,
    pub system: u64,
}

impl Split {
    pub fn total(self) -> u64 {
        self.user + self.system
    }

    /// Divides the time of `reading` as its ticks say. Neither part is ever less than in
    /// `self`, the last answer: a later tick changes the proportion, but no clock may go
    /// back (Linux's `cputime_adjust`).
    pub fn next(self, reading: &Reading) -> Self {
        let ran = reading.ran;
        if self.total() >= ran {
            return self;
        }
        let ticks = reading.user_ticks + reading.system_ticks;
        let system = match (reading.user_ticks, reading.system_ticks) {
            // No tick in the kernel, or none at all yet.
            (_, 0) => 0,
            (0, _) => ran,
            (_, system) => (u128::from(ran) * u128::from(system) / u128::from(ticks)) as u64,
        };
        let system = system.max(self.system);
        let user = ran.saturating_sub(system).max(self.user);
        Self {
            user,
            system: ran - user,
        }
    }
}
