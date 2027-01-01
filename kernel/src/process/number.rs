// SPDX-License-Identifier: GPL-2.0-only

//! The numbers of processes and threads, which are used again once nobody has them.
//!
//! A number is a poor name for a process: a moment later it may be somebody else's. So there are
//! two types for the two things that a number is good for:
//!
//! - A [`Role`] *has* the number: a thread, a process, a process group, a session. They share one
//!   record, and when the last of them is over, the number goes back ([`Drop`] for [`Number`]).
//!   A process keeps its role until its parent has waited for it.
//! - An [`Identity`] only *remembers* who had it, for those who come back to a process or a group
//!   later: a terminal, `wait4`. It does not keep the number from being used again, or a program
//!   could use all of them up with what it remembers of processes that are gone; but the next one
//!   to have the number is another identity. It is a plain value, so an interrupt handler (a key
//!   was typed: which group gets Ctrl-C?) can copy it and has nothing to free.
//!
//! Linux has both in one, `struct pid`: an object that can outlive its number.
//!
//! Numbers are given out in a circle, as on Linux, not the lowest free one: that way it takes long
//! until one comes back, and a program that uses an old number by mistake most likely finds nobody.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use log::error;
use ochra_frame::sync::IrqMutex;

use crate::errno::{EAGAIN, EINVAL, Errno};

/// There can be no more numbers than this (Linux's `PID_MAX_LIMIT` on 64-bit machines): a futex
/// word has room for 30 bits of a thread's number, next to its flags.
pub const LIMIT: u32 = 4 * 1024 * 1024;

/// After the first time around the lowest numbers are left alone (Linux's `RESERVED_PIDS`): the
/// services that were started first keep small numbers, which people know them by.
const RESERVED: u32 = 300;

/// The one record of a number that is in use; those who have it share it.
pub struct Number {
    identity: Identity,
}

/// A thread, a process, a group or a session has the number as long as it keeps this.
pub type Role = Arc<Number>;

/// Who had a number: the number, and how many had been given out before. That one never repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    number: u32,
    serial: u64,
}

impl Identity {
    pub fn number(self) -> u32 {
        self.number
    }
}

impl Number {
    pub fn identity(&self) -> Identity {
        self.identity
    }
}

impl Drop for Number {
    /// The last role is over. This may happen under the lock of the process table, or in an
    /// interrupt handler that had the last reference to a process: the lock here is the innermost
    /// of all, and nothing is allocated, freed or waited for under it.
    fn drop(&mut self) {
        POOL.lock().give_back(self.identity.number);
    }
}

/// Which numbers are in use. One bit for each, 512 KiB in all: with a list that grows, giving a
/// number back would free memory.
struct Pool {
    words: [u64; WORDS],
    /// Which of the words above are full, one bit for each. Without this, the search for the last
    /// free number would look at 65536 words, with interrupts off.
    full: [u64; WORDS / 64],
    /// The one that was given out last; the search goes on after it. (Not "the next one", which
    /// would start with 1: as all of this is zero, the kernel's file need not contain it.)
    last: u32,
}

const WORDS: usize = LIMIT as usize / 64;

static POOL: IrqMutex<Pool> = IrqMutex::new(Pool::new());

/// `/proc/sys/kernel/pid_max`: numbers are below this. Linux itself starts with 32768, and systemd
/// raises it to the limit; here it is the limit from the start.
static MAX: AtomicU32 = AtomicU32::new(LIMIT);

/// A number that nobody has, with its first role. `EAGAIN` if there is none left, as `fork` gives
/// it on Linux.
pub fn allocate() -> Result<Role, Errno> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    loop {
        let number = POOL.lock().take(max()).ok_or(EAGAIN)?;
        // Every process in the table has its number, so this cannot happen. If it did, signals for
        // one process would reach the other, so a number is lost rather than given out twice.
        if super::TABLE.lock().contains_key(&number) {
            debug_assert!(false, "number {number} is free and in the table");
            error!("process number {number} is still in use; it will not be given out again");
            continue;
        }
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        return Ok(Arc::new(Number {
            identity: Identity { number, serial },
        }));
    }
}

pub fn max() -> u32 {
    MAX.load(Ordering::Relaxed)
}

/// Those who have a higher number keep it.
pub fn set_max(max: u64) -> Result<(), Errno> {
    let max = u32::try_from(max).map_err(|_| EINVAL)?;
    if !(RESERVED + 1..=LIMIT).contains(&max) {
        return Err(EINVAL);
    }
    MAX.store(max, Ordering::Relaxed);
    Ok(())
}

/// The number that a thread, a process, a group or a session goes by. The identity can still be
/// read after the role is over: a process that was waited for has its number in the log, and
/// whoever kept the record can see that it is not the one that has the number now.
pub struct Name(IrqMutex<(Identity, Option<Role>)>);

impl Name {
    pub fn new(role: Role) -> Self {
        Self(IrqMutex::new((role.identity(), Some(role))))
    }

    pub fn number(&self) -> u32 {
        self.identity().number
    }

    pub fn identity(&self) -> Identity {
        self.0.lock().0
    }

    /// Another role under the same number, for one who joins the group or the session. `None` once
    /// it is given up.
    pub fn role(&self) -> Option<Role> {
        self.0.lock().1.clone()
    }

    /// Takes a new number in place of the old one.
    pub fn change(&self, role: Role) {
        let old = core::mem::replace(&mut *self.0.lock(), (role.identity(), Some(role)));
        // Not under the lock, although that would do no harm.
        drop(old);
    }

    /// The role is over.
    pub fn give_up(&self) {
        let role = self.0.lock().1.take();
        drop(role);
    }
}

impl Pool {
    const fn new() -> Self {
        Self {
            words: [0; WORDS],
            full: [0; WORDS / 64],
            last: 0,
        }
    }

    /// The next free number below `max`, now in use.
    fn take(&mut self, max: u32) -> Option<u32> {
        // 0 is never given out: it means nobody, as in `kill(0, …)` and for the parent of init.
        let next = self.last + 1;
        let lowest = if next > RESERVED { RESERVED } else { 1 };
        let number = self
            .first_free(next, max)
            .or_else(|| self.first_free(lowest, max.min(next)))?;
        let (word, bit) = (number as usize / 64, number % 64);
        self.words[word] |= 1 << bit;
        if self.words[word] == u64::MAX {
            self.full[word / 64] |= 1 << (word % 64);
        }
        self.last = number;
        Some(number)
    }

    /// The first free number from `from` on, and below `end`.
    fn first_free(&self, from: u32, end: u32) -> Option<u32> {
        if from >= end {
            return None;
        }
        // The word that `from` is in, without the numbers before it; then whole words.
        let mut word = from as usize / 64;
        let mut free = !self.words[word] & (u64::MAX << (from % 64));
        if free == 0 {
            word = self.first_free_word(word + 1)?;
            free = !self.words[word];
        }
        let number = word as u32 * 64 + free.trailing_zeros();
        (number < end).then_some(number)
    }

    /// The first word from `from` on that is not full.
    fn first_free_word(&self, from: usize) -> Option<usize> {
        let mut mask = u64::MAX << (from % 64);
        for (index, full) in self.full.iter().enumerate().skip(from / 64) {
            let free = !full & mask;
            if free != 0 {
                return Some(index * 64 + free.trailing_zeros() as usize);
            }
            mask = u64::MAX;
        }
        None
    }

    fn give_back(&mut self, number: u32) {
        let word = number as usize / 64;
        self.words[word] &= !(1 << (number % 64));
        self.full[word / 64] &= !(1 << (word % 64));
    }
}

/// Self-test: every number is given out once, in a circle, and is free again when it was given
/// back. Logs how long the search takes at worst, as it goes on under a lock, with interrupts off.
#[cfg(feature = "selftest")]
pub fn check() {
    /// Not the real one: its numbers would be missing meanwhile. Too large for a stack.
    static SPARE: IrqMutex<Pool> = IrqMutex::new(Pool::new());
    /// Small enough to come around soon, and not at the end of a word.
    const MAX: u32 = 1000;

    let mut pool = SPARE.lock();
    for expected in 1..MAX {
        assert_eq!(
            pool.take(MAX),
            Some(expected),
            "self-test numbers: first round"
        );
    }
    assert_eq!(pool.take(MAX), None, "self-test numbers: one too many");
    // Two are free, and one that is left to those who were there first.
    for number in [200, 700, 320] {
        pool.give_back(number);
    }
    for expected in [Some(320), Some(700), None] {
        assert_eq!(pool.take(MAX), expected, "self-test numbers: second round");
    }
    // Not the lowest free one, but the next.
    pool.give_back(320);
    pool.give_back(800);
    assert_eq!(pool.take(MAX), Some(800), "self-test numbers: in a circle");

    // All are in use but the last one that the search comes to, or not even that. It looks at the
    // whole table twice then: up to the end, and from the start.
    pool.words.fill(u64::MAX);
    pool.full.fill(u64::MAX);
    let mut worst = 0;
    for free in [None, Some(RESERVED), Some(LIMIT - 1), Some(LIMIT / 2)] {
        if let Some(number) = free {
            pool.give_back(number);
        }
        for last in [RESERVED, LIMIT / 2, LIMIT - 1] {
            pool.last = last;
            let started = crate::time::monotonic();
            let found = pool.take(LIMIT);
            worst = worst.max(crate::time::monotonic() - started);
            assert_eq!(
                found, free,
                "self-test numbers: after {last} of a full table"
            );
            if let Some(number) = found {
                pool.give_back(number);
            }
        }
        if let Some(number) = free {
            pool.last = number - 1;
            assert_eq!(pool.take(LIMIT), free, "self-test numbers: full again");
        }
    }
    drop(pool);
    log::info!("self-test numbers: ok (the longest search took {worst} ns)");
}
