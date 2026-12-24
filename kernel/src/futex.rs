// SPDX-License-Identifier: GPL-2.0-only

//! Futexes ("fast user-space mutexes", `man 7 futex`): how threads and processes wait for each
//! other. Every lock, condition variable and semaphore of a C library is made of them.
//!
//! A lock is a 32-bit number in the program's memory. As long as nobody has to wait, taking it
//! is a single atomic instruction, and the kernel never hears of it. Only a thread that finds
//! it taken calls [`wait`]: "sleep, if the number is still what I saw". Whoever gives the lock
//! back changes the number and calls [`wake`].
//!
//! The kernel keeps nothing for a futex but the list of those who wait ([`WAITERS`]).
//!
//! **No wake-up may be lost.** [`wait`] compares the number and joins the list under one lock,
//! which [`wake`] takes as well. So either the waiter still sees the old number, and is on the
//! list before the waker looks; or it sees the new one and does not sleep. Joining first and
//! comparing afterwards would be wrong too: the wake-up could go to a waiter that is about to
//! leave again, instead of one that sleeps.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use ochra_frame::mm::user::USER_END;
use ochra_frame::sync::IrqMutex;
use ochra_frame::user_mode::load_from_user;

use crate::errno::{EAGAIN, EFAULT, EINVAL, ERESTARTSYS, ETIMEDOUT, Errno};
use crate::memory::AddressSpace;
use crate::sched::{self, WaitQueue};
use crate::syscall::read_user;
use crate::time;
use crate::vfs::PageCache;

/// Which futex an address means, the same for everyone who can see that memory.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    /// The address of the [`AddressSpace`], or, for memory shared through a file, of the file's
    /// [`PageCache`]. Who waits keeps it alive, so it cannot come to mean another one.
    object: usize,
    /// The address in the program, or the position in the file.
    offset: u64,
}

/// A futex to wait at or to wake.
#[derive(Clone)]
struct Place {
    key: Key,
    /// Keeps the object of the key alive. (An address space lives as long as a task runs in it.)
    file: Option<Arc<PageCache>>,
}

impl Place {
    /// The futex at `address`. If the caller says that it is `shared`, processes may wait for
    /// each other in memory they share, which each may have mapped elsewhere.
    fn find(space: &Arc<AddressSpace>, address: u64, shared: bool) -> Result<Self, Errno> {
        if !address.is_multiple_of(size_of::<u32>() as u64) {
            return Err(EINVAL);
        }
        if address >= USER_END {
            return Err(EFAULT);
        }
        let in_file = match shared {
            true => space.memory.lock().shared_place(address)?,
            false => None,
        };
        Ok(match in_file {
            Some((file, offset)) => Self {
                key: Key {
                    object: Arc::as_ptr(&file) as usize,
                    offset,
                },
                file: Some(file),
            },
            None => Self {
                key: Key {
                    object: Arc::as_ptr(space) as usize,
                    offset: address,
                },
                file: None,
            },
        })
    }
}

struct Waiter {
    /// Where it waits now; changed only under the lock of [`WAITERS`].
    key: IrqMutex<Key>,
    /// A wake-up reaches it only if it has one of these bits as well.
    bits: u32,
    woken: AtomicBool,
    queue: WaitQueue,
}

struct Entry {
    waiter: Arc<Waiter>,
    /// Of the [`Place`] where it waits. Never dropped under the lock of [`WAITERS`]: it could be
    /// the last user of the file.
    file: Option<Arc<PageCache>>,
}

impl Entry {
    /// For an entry that is off the list already.
    fn wake(&self) {
        self.waiter.woken.store(true, Ordering::Release);
        self.waiter.queue.wake_all();
    }
}

/// Everyone who waits, by futex, in the order they came.
static WAITERS: IrqMutex<BTreeMap<Key, VecDeque<Entry>>> = IrqMutex::new(BTreeMap::new());

/// Matches every waiter and every wake-up.
pub const ALL_BITS: u32 = u32::MAX;

/// What a thread waits for.
#[derive(Clone, Copy, Debug)]
pub struct Wait {
    pub address: u64,
    pub shared: bool,
    /// Sleep only while the number is this.
    pub expected: u32,
    pub bits: u32,
    /// When to give up, on the monotonic clock.
    pub deadline: Option<u64>,
}

/// Sleeps until somebody wakes this futex. `EAGAIN` if the number is not the expected one,
/// `ETIMEDOUT` after the deadline, `ERESTARTSYS` if a signal is to be delivered.
pub fn wait(space: &Arc<AddressSpace>, wait: &Wait) -> Result<(), Errno> {
    if wait.bits == 0 {
        return Err(EINVAL);
    }
    let place = Place::find(space, wait.address, wait.shared)?;
    let waiter = Arc::new(Waiter {
        key: IrqMutex::new(place.key),
        bits: wait.bits,
        woken: AtomicBool::new(false),
        queue: WaitQueue::new(),
    });
    let mut entry = Some(Entry {
        waiter: waiter.clone(),
        file: place.file,
    });
    while let Some(new) = entry.take() {
        let mut waiters = WAITERS.lock();
        match load_from_user(wait.address) {
            Ok(value) if value == wait.expected => {
                waiters.entry(place.key).or_default().push_back(new);
            }
            Ok(_) => {
                // Before `new` goes: see `Entry`.
                drop(waiters);
                return Err(EAGAIN);
            }
            Err(_) => {
                // The page is not there. Bringing it in may sleep, so not under the lock.
                drop(waiters);
                read_user(&mut [0; size_of::<u32>()], wait.address)?;
                entry = Some(new);
            }
        }
    }

    let queues = [&waiter.queue, time::ticks_queue()];
    // The clock's queue only for those who look at the clock.
    let queues = &queues[..if wait.deadline.is_some() { 2 } else { 1 }];
    let result = sched::wait_any(queues, || {
        if waiter.woken.load(Ordering::Acquire) {
            Some(Ok(()))
        } else if wait
            .deadline
            .is_some_and(|deadline| time::monotonic() >= deadline)
        {
            Some(Err(ETIMEDOUT))
        } else if crate::signal::interrupted() {
            Some(Err(ERESTARTSYS))
        } else {
            None
        }
    });
    if result.is_err() && !leave(&waiter) {
        // Somebody woke it just now, and counted it: that must not get lost.
        return Ok(());
    }
    result
}

/// Takes `waiter` off the list; `false` if it is not there any more, because it was woken.
fn leave(waiter: &Arc<Waiter>) -> bool {
    let mut waiters = WAITERS.lock();
    let key = *waiter.key.lock();
    let Some(list) = waiters.get_mut(&key) else {
        return false;
    };
    let index = list
        .iter()
        .position(|entry| Arc::ptr_eq(&entry.waiter, waiter));
    let entry = index.and_then(|index| list.remove(index));
    if list.is_empty() {
        waiters.remove(&key);
    }
    drop(waiters);
    entry.is_some()
}

/// Wakes at most `most` of those who wait at `address` for one of `bits`, the first ones first.
/// Returns how many there were.
pub fn wake(
    space: &Arc<AddressSpace>,
    address: u64,
    shared: bool,
    most: usize,
    bits: u32,
) -> Result<usize, Errno> {
    if bits == 0 {
        return Err(EINVAL);
    }
    let place = Place::find(space, address, shared)?;
    let mut woken = Vec::new();
    let mut waiters = WAITERS.lock();
    if let Some(list) = waiters.get_mut(&place.key) {
        let mut index = 0;
        while index < list.len() && woken.len() < most {
            if list[index].waiter.bits & bits == 0 {
                index += 1;
            } else {
                woken.extend(list.remove(index));
            }
        }
        if list.is_empty() {
            waiters.remove(&place.key);
        }
    }
    drop(waiters);
    woken.iter().for_each(Entry::wake);
    Ok(woken.len())
}

/// Wakes at most `wake` of those who wait at `from`, and has at most `move_on` others wait at
/// `to` from now on; but only if the number at `from` is `expected` (when given), or else
/// `EAGAIN`. Returns how many it woke and moved.
///
/// A condition variable wakes all its waiters this way: they all need the same lock next, so
/// only one of them can go on, and the others may as well wait for the lock at once.
pub fn requeue(
    space: &Arc<AddressSpace>,
    [from, to]: [u64; 2],
    shared: bool,
    [wake, move_on]: [usize; 2],
    expected: Option<u32>,
) -> Result<usize, Errno> {
    let from_place = Place::find(space, from, shared)?;
    let to_place = Place::find(space, to, shared)?;
    let mut waiters = loop {
        let waiters = WAITERS.lock();
        let Some(expected) = expected else {
            break waiters;
        };
        match load_from_user(from) {
            Ok(value) if value == expected => break waiters,
            Ok(_) => return Err(EAGAIN),
            Err(_) => {
                drop(waiters);
                read_user(&mut [0; size_of::<u32>()], from)?;
            }
        }
    };
    let mut list = waiters.remove(&from_place.key).unwrap_or_default();
    let mut moved = list.split_off(wake.min(list.len()));
    let stay = moved.split_off(move_on.min(moved.len()));
    let count = list.len() + moved.len();
    // What the moved ones no longer need, to be dropped after the lock.
    let mut files = Vec::new();
    for entry in &mut moved {
        *entry.waiter.key.lock() = to_place.key;
        files.push(core::mem::replace(&mut entry.file, to_place.file.clone()));
    }
    // In this order, as both may be the same futex.
    for (key, entries) in [(from_place.key, stay), (to_place.key, moved)] {
        if !entries.is_empty() {
            waiters.entry(key).or_default().extend(entries);
        }
    }
    drop(waiters);
    list.iter().for_each(Entry::wake);
    Ok(count)
}
