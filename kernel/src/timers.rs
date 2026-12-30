// SPDX-License-Identifier: GPL-2.0-only

//! Timers that send signals: `alarm`, `setitimer` and POSIX timers (`timer_create`).
//!
//! Every process has its timers in a [`Timers`] table. Most count real time. Those also stand
//! in one queue for the whole system, ordered by when they are due, so that a timer tick only
//! has to compare the clock with one number. When something is due, the tick wakes a kernel
//! task, and that sends the signals: the interrupt handler itself stays short. The timers
//! behind descriptors (`crate::timerfd`) wait in the same queue.
//!
//! The others count the CPU time of their process, which passes only while it runs. The tick
//! that interrupts it checks them.
//!
//! All of this is as precise as the tick, 10 ms.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU64, Ordering};

use ochra_frame::sync::IrqMutex;

use crate::cpu_time::Split;
use crate::errno::{EAGAIN, EINVAL, Errno};
use crate::process::Process;
use crate::sched::{self, WaitQueue};
use crate::signal::{self, Info, SIGALRM, SIGPROF, SIGVTALRM, Sent};
use crate::thread::Thread;
use crate::time;
use crate::timerfd::TimerFile;

/// What a timer measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    /// Real time: the monotonic clock. (Nothing sets the wall clock yet, so timers on that
    /// one are the same, with another zero.)
    Real,
    /// The time the process ran.
    Cpu,
    /// The time it ran in user mode.
    User,
}

/// The threads that a POSIX timer is about, if it is not about the process.
#[derive(Default)]
pub struct Threads {
    /// Whose CPU time it measures.
    pub measured: Option<Weak<Thread>>,
    /// Who gets the signal.
    pub receiver: Option<Weak<Thread>>,
}

/// Which timer of a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    /// `alarm`, `ITIMER_REAL`
    Alarm,
    /// `ITIMER_VIRTUAL`
    Virtual,
    /// `ITIMER_PROF`
    Profile,
    /// One made with `timer_create`, by its ID.
    Posix(i32),
}

struct Timer {
    clock: Clock,
    threads: Threads,
    /// The signal to send; `None` for a timer that is only looked at (`SIGEV_NONE`).
    signal: Option<u8>,
    /// What a POSIX timer's signal carries (`si_value`).
    value: u64,
    /// Where its clock was, for the program, when `clock` was at 0: only the wall clock did
    /// not start with the system.
    zero: u64,
    /// When it is due, on its clock; 0 while it is off.
    due: u64,
    /// From one time to the next; 0 for a timer that rings once.
    interval: u64,
    /// How often it was due since its last signal was sent, without another one: that one was
    /// still waiting to be delivered.
    missed: u32,
    /// The same for the signal delivered last (`timer_getoverrun`).
    overrun: u32,
}

/// When a timer rings, as programs set and read it: nanoseconds until then, and from then on.
/// `first` is 0 for a timer that is off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Setting {
    pub first: u64,
    pub interval: u64,
}

/// The timers of one process. `fork` gives the child none.
#[derive(Default)]
pub struct Timers {
    timers: BTreeMap<Key, Timer>,
    next_id: i32,
}

/// The timers on real time that are on, by when they are due and what makes them unique.
type Queue = BTreeMap<(u64, Id), Owner>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Id {
    /// The process's ID, and which of its timers.
    Signal(u32, Key),
    /// The number of a [`TimerFile`].
    File(u64),
}

/// Whom to tell.
enum Owner {
    Process(Weak<Process>, Key),
    File(Weak<TimerFile>),
}

static QUEUE: IrqMutex<Queue> = IrqMutex::new(BTreeMap::new());
/// When the first in the queue is due, for the tick.
static NEXT: AtomicU64 = AtomicU64::new(u64::MAX);
static DUE: WaitQueue = WaitQueue::new();

/// The most POSIX timers one process may have. (Linux counts them as pending signals, and
/// the limit for those is of this size.)
const MAX_TIMERS: usize = 4096;

/// Starts the task that sends the signals.
pub fn init() {
    sched::spawn("timers", ring);
}

/// Called on every tick of the boot CPU.
pub fn on_tick() {
    if something_due() {
        DUE.wake_all();
    }
}

fn something_due() -> bool {
    time::monotonic() >= NEXT.load(Ordering::Relaxed)
}

fn ring() -> ! {
    loop {
        DUE.wait_until(|| something_due().then_some(()));
        while let Some((due, owner)) = take_due() {
            match owner {
                Owner::Process(process, key) => {
                    if let Some(process) = process.upgrade() {
                        expire(&process, key);
                    }
                }
                Owner::File(timer) => {
                    if let Some(timer) = timer.upgrade() {
                        timer.ring(due);
                    }
                }
            }
        }
    }
}

/// Takes the first timer out of the queue, if it is due; returns since when.
fn take_due() -> Option<(u64, Owner)> {
    let mut queue = QUEUE.lock();
    let first = queue.first_entry()?;
    if first.key().0 > time::monotonic() {
        return None;
    }
    let ((due, _), owner) = first.remove_entry();
    set_next(&queue);
    Some((due, owner))
}

fn set_next(queue: &Queue) {
    let next = queue.first_key_value().map_or(u64::MAX, |(key, _)| key.0);
    NEXT.store(next, Ordering::Relaxed);
}

fn insert(due: u64, id: Id, owner: Owner) {
    let mut queue = QUEUE.lock();
    queue.insert((due, id), owner);
    set_next(&queue);
}

fn remove(due: u64, id: Id) {
    let mut queue = QUEUE.lock();
    queue.remove(&(due, id));
    set_next(&queue);
}

/// Puts timer `key` of `process` into the queue, or takes it out.
fn enqueue(process: &Arc<Process>, key: Key, due: u64) {
    let owner = Owner::Process(Arc::downgrade(process), key);
    insert(due, Id::Signal(process.id, key), owner);
}

fn dequeue(process: &Process, key: Key, due: u64) {
    remove(due, Id::Signal(process.id, key));
}

/// The same for the timer behind a descriptor with number `id`.
pub fn enqueue_file(id: u64, due: u64, timer: &Weak<TimerFile>) {
    insert(due, Id::File(id), Owner::File(timer.clone()));
}

pub fn dequeue_file(id: u64, due: u64) {
    remove(due, Id::File(id));
}

/// Checks the timers of the running process that count its CPU time. In the timer interrupt.
pub fn check_cpu_timers(process: &Arc<Process>) {
    if !process.has_cpu_timers.load(Ordering::Relaxed) {
        return;
    }
    // One at a time: sending a signal takes other locks.
    loop {
        // Once for all timers: it goes through all threads, and this is an interrupt handler.
        let time = process.cpu_time();
        let due = process
            .timers
            .lock()
            .timers
            .iter()
            .find(|(_, timer)| timer.clock != Clock::Real && timer.is_due(timer.now(|| time)))
            .map(|(key, _)| *key);
        match due {
            Some(key) => expire(process, key),
            None => return,
        }
    }
}

/// Timer `key` of `process` is due: sends its signal, and sets it again if it is periodic.
fn expire(process: &Arc<Process>, key: Key) {
    let (signal, info, receiver) = {
        let mut timers = process.timers.lock();
        let Some(timer) = timers.timers.get_mut(&key) else {
            return;
        };
        let now = timer.now(|| process.cpu_time());
        // It may have been set to another time since.
        if !timer.is_due(now) {
            return;
        }
        let missed = timer.advance(now);
        timer.missed = timer.missed.saturating_add(missed);
        if timer.clock == Clock::Real && timer.due != 0 {
            enqueue(process, key, timer.due);
        }
        let info = match key {
            Key::Posix(id) => Info::Timer {
                id,
                overrun: 0,
                value: timer.value,
            },
            _ => signal::from_kernel(),
        };
        (timer.signal, info, timer.threads.receiver.clone())
    };
    let Some(signal) = signal else {
        return;
    };
    let sent = match receiver {
        None => signal::send(process, signal, info),
        Some(thread) => match thread.upgrade() {
            Some(thread) => signal::send_to_thread(process, &thread, signal, info),
            None => Sent::Dropped,
        },
    };
    if sent == Sent::AlreadyPending
        && let Some(timer) = process.timers.lock().timers.get_mut(&key)
    {
        timer.missed = timer.missed.saturating_add(1);
    }
}

/// The signal of POSIX timer `id` is delivered now: how often the timer was due since the
/// signal was sent.
pub fn delivered(process: &Process, id: i32) -> i32 {
    let mut timers = process.timers.lock();
    let Some(timer) = timers.timers.get_mut(&Key::Posix(id)) else {
        return 0;
    };
    timer.overrun = core::mem::take(&mut timer.missed);
    overrun(timer)
}

fn overrun(timer: &Timer) -> i32 {
    i32::try_from(timer.overrun).unwrap_or(i32::MAX)
}

impl Timer {
    fn new(clock: Clock, signal: Option<u8>) -> Self {
        Self {
            clock,
            threads: Threads::default(),
            signal,
            value: 0,
            zero: 0,
            due: 0,
            interval: 0,
            missed: 0,
            overrun: 0,
        }
    }

    /// What time it is on its clock, in nanoseconds; `of_process` tells how long the process
    /// ran. A thread that is gone runs no more.
    fn now(&self, of_process: impl FnOnce() -> Split) -> u64 {
        if self.clock == Clock::Real {
            return time::monotonic();
        }
        let time = match &self.threads.measured {
            None => of_process(),
            Some(thread) => match thread.upgrade() {
                Some(thread) => thread.cpu_time(),
                None => return 0,
            },
        };
        match self.clock {
            Clock::User => time.user,
            _ => time.total(),
        }
    }

    fn is_due(&self, now: u64) -> bool {
        self.due != 0 && self.due <= now
    }

    /// Moves a timer that is due to the next time after `now`, or turns it off. Returns how
    /// many times lie in between. They stay on the grid of the first one, however late this
    /// is called.
    fn advance(&mut self, now: u64) -> u32 {
        if self.interval == 0 {
            self.due = 0;
            return 0;
        }
        let skipped = (now - self.due) / self.interval;
        let steps = (skipped + 1).saturating_mul(self.interval);
        self.due = self.due.saturating_add(steps);
        u32::try_from(skipped).unwrap_or(u32::MAX)
    }

    fn setting(&self, now: u64) -> Setting {
        let first = match self.due {
            0 => 0,
            // Due, but its signal is not sent yet: it is still on for the program.
            due if due <= now => 1,
            due => due - now,
        };
        Setting {
            first,
            interval: self.interval,
        }
    }
}

/// What timer `key` of `process` is set to. The three old timers always exist.
pub fn get(process: &Process, key: Key) -> Result<Setting, Errno> {
    let timers = process.timers.lock();
    match timers.timers.get(&key) {
        Some(timer) => Ok(timer.setting(timer.now(|| process.cpu_time()))),
        None if matches!(key, Key::Posix(_)) => Err(EINVAL),
        None => Ok(Setting::default()),
    }
}

/// What to take from an absolute time of the program's clock to get one of the timer's.
pub fn zero(process: &Process, id: i32) -> Result<u64, Errno> {
    let timers = process.timers.lock();
    let timer = timers.timers.get(&Key::Posix(id)).ok_or(EINVAL)?;
    Ok(timer.zero)
}

/// When a timer is to ring for the first time.
#[derive(Clone, Copy, Debug)]
pub enum First {
    Never,
    In(u64),
    /// At this time of its clock.
    At(u64),
}

/// Sets timer `key` and returns what it was set to.
pub fn set(
    process: &Arc<Process>,
    key: Key,
    first: First,
    interval: u64,
) -> Result<Setting, Errno> {
    crate::pressure::check()?;
    let mut timers = process.timers.lock();
    let timer = match key {
        Key::Posix(_) => timers.timers.get_mut(&key).ok_or(EINVAL)?,
        _ => timers.timers.entry(key).or_insert_with(|| {
            let (clock, signal) = match key {
                Key::Virtual => (Clock::User, SIGVTALRM),
                Key::Profile => (Clock::Cpu, SIGPROF),
                _ => (Clock::Real, SIGALRM),
            };
            Timer::new(clock, Some(signal))
        }),
    };
    let now = timer.now(|| process.cpu_time());
    let old = timer.setting(now);
    if timer.clock == Clock::Real && timer.due != 0 {
        dequeue(process, key, timer.due);
    }
    timer.due = match first {
        First::Never => 0,
        First::In(time) => now.saturating_add(time).max(1),
        First::At(time) => time.max(1),
    };
    timer.interval = interval;
    timer.missed = 0;
    timer.overrun = 0;
    if timer.due != 0 {
        match timer.clock {
            Clock::Real => enqueue(process, key, timer.due),
            _ => process.has_cpu_timers.store(true, Ordering::Relaxed),
        }
    }
    Ok(old)
}

/// Makes a POSIX timer, which is off at first, and returns its ID. It sends `signal` with
/// `value`, or with its ID as the value. `zero` is the difference between the program's clock
/// and `clock`.
pub fn create(
    process: &Process,
    clock: Clock,
    threads: Threads,
    zero: u64,
    signal: Option<u8>,
    value: Option<u64>,
) -> Result<i32, Errno> {
    crate::pressure::check()?;
    let mut timers = process.timers.lock();
    if timers.timers.len() >= MAX_TIMERS {
        return Err(EAGAIN);
    }
    let id = timers.next_id;
    timers.next_id = id.checked_add(1).ok_or(EAGAIN)?;
    let timer = Timer {
        threads,
        zero,
        value: value.unwrap_or(id as u64),
        ..Timer::new(clock, signal)
    };
    timers.timers.insert(Key::Posix(id), timer);
    Ok(id)
}

/// `timer_delete`.
pub fn delete(process: &Process, id: i32) -> Result<(), Errno> {
    let key = Key::Posix(id);
    let timer = process.timers.lock().timers.remove(&key).ok_or(EINVAL)?;
    forget(process, key, &timer);
    Ok(())
}

/// `timer_getoverrun`.
pub fn last_overrun(process: &Process, id: i32) -> Result<i32, Errno> {
    let timers = process.timers.lock();
    timers
        .timers
        .get(&Key::Posix(id))
        .map(overrun)
        .ok_or(EINVAL)
}

/// The process ends, or starts another program: that one keeps the old timers, as an alarm
/// set for it, but not the POSIX ones.
pub fn delete_all(process: &Process, only_posix: bool) {
    let old = {
        let mut timers = process.timers.lock();
        let kept = match only_posix {
            // `Posix` is the last kind in the order of the keys.
            true => {
                let posix = timers.timers.split_off(&Key::Posix(i32::MIN));
                core::mem::replace(&mut timers.timers, posix)
            }
            false => BTreeMap::new(),
        };
        timers.next_id = 0;
        core::mem::replace(&mut timers.timers, kept)
    };
    for (key, timer) in &old {
        forget(process, *key, timer);
    }
}

fn forget(process: &Process, key: Key, timer: &Timer) {
    if timer.clock == Clock::Real && timer.due != 0 {
        dequeue(process, key, timer.due);
    }
}
