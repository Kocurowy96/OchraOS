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
use ochra_frame::user_mode::{compare_exchange_user, load_from_user};

use crate::errno::{EAGAIN, EFAULT, EINVAL, ERESTARTSYS, ETIMEDOUT, Errno};
use crate::memory::AddressSpace;
use crate::process::Process;
use crate::sched::{self, WaitQueue};
use crate::syscall::{make_writable, read_user, write_user};
use crate::thread::Thread;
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
static WAITERS: IrqMutex<Waiters> = IrqMutex::new(BTreeMap::new());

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

type Waiters = BTreeMap<Key, VecDeque<Entry>>;

/// Takes at most `most` of those who wait at `key` for one of `bits` off the list, the first ones
/// first. They are to be woken after the lock.
fn take(waiters: &mut Waiters, key: Key, most: usize, bits: u32) -> Vec<Entry> {
    let mut taken = Vec::new();
    if let Some(list) = waiters.get_mut(&key) {
        let mut index = 0;
        while index < list.len() && taken.len() < most {
            if list[index].waiter.bits & bits == 0 {
                index += 1;
            } else {
                taken.extend(list.remove(index));
            }
        }
        if list.is_empty() {
            waiters.remove(&key);
        }
    }
    taken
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
    let woken = take(&mut WAITERS.lock(), place.key, most, bits);
    woken.iter().for_each(Entry::wake);
    Ok(woken.len())
}

/// What `FUTEX_WAKE_OP` does to a number, and what it asks about the old one.
#[derive(Clone, Copy, Debug)]
pub struct Operation {
    pub change: Change,
    pub argument: u32,
    pub comparison: Comparison,
    pub compared_with: i32,
}

#[derive(Clone, Copy, Debug)]
pub enum Change {
    Set,
    Add,
    Or,
    AndNot,
    Xor,
}

#[derive(Clone, Copy, Debug)]
pub enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

impl Operation {
    fn new_value(&self, old: u32) -> u32 {
        match self.change {
            Change::Set => self.argument,
            Change::Add => old.wrapping_add(self.argument),
            Change::Or => old | self.argument,
            Change::AndNot => old & !self.argument,
            Change::Xor => old ^ self.argument,
        }
    }

    fn holds(&self, old: u32) -> bool {
        let old = old.cast_signed();
        match self.comparison {
            Comparison::Equal => old == self.compared_with,
            Comparison::NotEqual => old != self.compared_with,
            Comparison::Less => old < self.compared_with,
            Comparison::LessOrEqual => old <= self.compared_with,
            Comparison::Greater => old > self.compared_with,
            Comparison::GreaterOrEqual => old >= self.compared_with,
        }
    }
}

/// `FUTEX_WAKE_OP`: changes the number at `second`, wakes at most `most` of those who wait at
/// `first`, and, if the old number was as `operation` asks, also at most `most_second` of those at
/// `second`. All in one step for everyone who waits or wakes. Returns how many it woke.
pub fn wake_and_change(
    space: &Arc<AddressSpace>,
    [first, second]: [u64; 2],
    shared: bool,
    [most, most_second]: [usize; 2],
    operation: Operation,
) -> Result<usize, Errno> {
    let first = Place::find(space, first, shared)?;
    let second_place = Place::find(space, second, shared)?;
    let (mut waiters, old) = loop {
        let waiters = WAITERS.lock();
        let changed = load_from_user(second).and_then(|old| {
            let new = operation.new_value(old);
            Ok(compare_exchange_user(second, old, new)?.map(|()| old))
        });
        match changed {
            Ok(Ok(old)) => break (waiters, old),
            // Another thread changed it in between.
            Ok(Err(_)) => {}
            Err(_) => {
                // The page is not there, or shared since `fork`. Making it ready may sleep.
                drop(waiters);
                make_writable(second)?;
            }
        }
    };
    let mut woken = take(&mut waiters, first.key, most, ALL_BITS);
    if operation.holds(old) {
        woken.extend(take(&mut waiters, second_place.key, most_second, ALL_BITS));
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

/// Bits that the C library and the kernel agree on in the number of a robust or
/// priority-inheriting lock: somebody waits for it; its owner ended without giving it back; and
/// the ID of the thread that has it.
const WAITERS_BIT: u32 = 0x8000_0000;
const OWNER_DIED_BIT: u32 = 0x4000_0000;
const OWNER_BITS: u32 = 0x3fff_ffff;

/// What a thread that ends, or starts another program, owes to those who share its memory:
/// - the locks on its "robust list" that it still has are marked, so that whoever waits for one
///   gets it, and learns that the data behind it may be half changed (`EOWNERDEAD`);
/// - the word where it promised to do so is cleared, which tells `pthread_join` that its stack
///   is no longer in use.
///
/// Everything here is in the program's memory and may be nonsense. Errors only end the work.
pub fn leave_behind(process: &Process, thread: &Thread) {
    let list = thread.robust_list.swap(0, Ordering::Relaxed);
    let word = thread.clear_at_end.swap(0, Ordering::Relaxed);
    let Ok(space) = process.space() else {
        return;
    };
    if list != 0 {
        let _ = give_back_locks(&space, thread.id(), list);
    }
    // With nobody left to look, Linux leaves the word alone as well.
    if word != 0 && (process.has_others() || space.is_shared()) {
        let _ = write_user(word, &0u32.to_le_bytes());
        let _ = wake(&space, word, true, 1, ALL_BITS);
    }
}

/// Goes through the robust list at `head` (`struct robust_list_head`): a ring of the locks the
/// thread has, each with a pointer to the next; how far the number of a lock is from that
/// pointer; and a lock that it was just taking or giving back when it ended.
fn give_back_locks(space: &Arc<AddressSpace>, owner: u32, head: u64) -> Result<(), Errno> {
    /// As in Linux: the ring could be endless.
    const MOST: usize = 2048;
    let read = |address: u64| -> Result<u64, Errno> {
        let mut bytes = [0; 8];
        read_user(&mut bytes, address)?;
        Ok(u64::from_le_bytes(bytes))
    };
    // The lowest bit of a pointer marks a lock with priority inheritance.
    let split = |pointer: u64| (pointer & !1, pointer & 1 != 0);
    let distance = read(head.wrapping_add(8))?;
    let (unfinished, unfinished_inherits) = split(read(head.wrapping_add(16))?);
    let (mut entry, mut inherits) = split(read(head)?);
    for _ in 0..MOST {
        if entry == head {
            break;
        }
        // First: once a lock is given back, another thread may change the ring.
        let next = read(entry);
        if entry != unfinished {
            give_back(space, owner, entry.wrapping_add(distance), inherits, false)?;
        }
        (entry, inherits) = split(next?);
    }
    if unfinished != 0 {
        let number = unfinished.wrapping_add(distance);
        give_back(space, owner, number, unfinished_inherits, true)?;
    }
    Ok(())
}

/// Marks the lock at `address`, if `owner` has it, and wakes one of those who wait for it.
fn give_back(
    space: &Arc<AddressSpace>,
    owner: u32,
    address: u64,
    inherits: bool,
    unfinished: bool,
) -> Result<(), Errno> {
    if !address.is_multiple_of(size_of::<u32>() as u64) {
        return Err(EINVAL);
    }
    let wake_one = || wake(space, address, true, 1, ALL_BITS).map(|_| ());
    loop {
        let old = match load_from_user(address) {
            Ok(old) => old,
            Err(_) => {
                read_user(&mut [0; size_of::<u32>()], address)?;
                continue;
            }
        };
        if unfinished && !inherits && old == 0 {
            // It had given the lock back, but not woken anyone yet.
            return wake_one();
        }
        if old & OWNER_BITS != owner {
            return Ok(());
        }
        let marked = old & WAITERS_BIT | OWNER_DIED_BIT;
        match compare_exchange_user(address, old, marked) {
            Ok(Ok(())) if !inherits && old & WAITERS_BIT != 0 => return wake_one(),
            Ok(Ok(())) => return Ok(()),
            // Somebody has just begun to wait for it.
            Ok(Err(_)) => {}
            Err(_) => make_writable(address)?,
        }
    }
}
