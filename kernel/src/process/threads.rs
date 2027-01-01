// SPDX-License-Identifier: GPL-2.0-only

//! The threads of a process: how they start and end, and how all of them do something together.
//!
//! No thread can be ended or stopped from outside: it may hold locks, or be in the middle of a
//! change to something all of them use. So three things are only *ordered*, and every thread
//! carries the order out itself, on its way back to user mode (`signal::on_return`), where it
//! holds nothing:
//!
//! - **The process ends** (`exit_group`, or a signal): every thread ends. The last one to go
//!   does what the process as a whole has to do ([`super::exit`]).
//! - **A new program starts** (`execve`): every thread but the caller ends. The caller waits for
//!   that, and becomes the main thread.
//! - **The process stops** (`SIGSTOP`, Ctrl-Z): every thread waits for `SIGCONT`. When all of
//!   them do, the parent hears of it.
//!
//! Whoever gives an order wakes all the threads. One that sleeps in a syscall then gives up its
//! wait (`signal::interrupted`), and one that runs in user mode comes by at the latest with the
//! next timer tick.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use log::debug;
use ochra_frame::task;
use ochra_frame::user_mode::UserContext;

use super::{Change, Exit, Process, Request, exit, notify_parent, number, store, tasks};
use crate::cpu_time::Reading;
use crate::errno::{EAGAIN, ENOMEM, ERESTARTNOINTR, Errno};
use crate::logger::Foreign;
use crate::sched::{self, UserThread};
use crate::signal;
use crate::syscall::write_user;
use crate::thread::Thread;
use crate::{futex, pressure};

/// How many threads there are besides the main ones, in all processes.
static OTHERS: AtomicUsize = AtomicUsize::new(0);

pub(super) fn others() -> usize {
    OTHERS.load(Ordering::Relaxed)
}

/// The threads of one process, and the orders they were given.
pub(super) struct Threads {
    /// In the order in which they joined ([`Thread::place`]). The main thread, the first one,
    /// stays here as long as the process does, even after it has ended; the others go when they
    /// end.
    pub list: Vec<Arc<Thread>>,
    /// The place of the last one that joined.
    last_place: u64,
    /// How many have not ended.
    live: usize,
    /// All are to end, and this is what the parent will hear.
    ending: Option<Exit>,
    /// All but this one are to end: it starts a new program.
    alone: Option<Arc<Thread>>,
    /// All are to stop, because of this signal.
    stopping: Option<u8>,
    /// All have done so, and the parent knows.
    stopped: bool,
    /// The main thread has ended, and others went on.
    outlived_main: bool,
    /// What those that are gone from the list have used.
    pub past: Reading,
    pub past_faults: u64,
}

/// What a thread has to do before it may go on in user mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    None,
    Stop,
    End,
}

impl Threads {
    pub fn new(main: Thread) -> Self {
        Self {
            list: alloc::vec![Arc::new(main)],
            last_place: 0,
            live: 1,
            ending: None,
            alone: None,
            stopping: None,
            stopped: false,
            outlived_main: false,
            past: Reading::default(),
            past_faults: 0,
        }
    }

    fn order(&self, thread: &Thread) -> Order {
        let replaced = |alone: &Arc<Thread>| !core::ptr::eq(Arc::as_ptr(alone), thread);
        if self.ending.is_some() || self.alone.as_ref().is_some_and(replaced) {
            Order::End
        } else if self.stopping.is_some() && !thread.stopped.load(Ordering::Relaxed) {
            Order::Stop
        } else {
            Order::None
        }
    }

    /// Notes that the last thread has stopped, if that is so now and was not before; returns the
    /// signal it was.
    fn all_stopped(&mut self) -> Option<u8> {
        let signal = self.stopping?;
        let waits = |thread: &Arc<Thread>| {
            thread.stopped.load(Ordering::Relaxed) || thread.ended.load(Ordering::Relaxed)
        };
        let ends = self.ending.is_some() || self.live == 0;
        if self.stopped || ends || !self.list.iter().all(waits) {
            return None;
        }
        self.stopped = true;
        Some(signal)
    }

    /// Keeps what a thread has used that is about to leave the list.
    fn remember(&mut self, thread: &Thread) {
        self.past.add(&thread.reading());
        self.past_faults += thread.faults.load(Ordering::Relaxed);
    }
}

impl Process {
    /// Changes the orders. The flag spares every syscall the lock, as there are rarely any.
    fn give_order<T>(&self, change: impl FnOnce(&mut Threads) -> T) -> T {
        let mut threads = self.threads.lock();
        let result = change(&mut threads);
        let any = threads.ending.is_some() || threads.alone.is_some() || threads.stopping.is_some();
        self.has_orders.store(any, Ordering::Release);
        result
    }

    /// What `thread` has to do now.
    pub fn order(&self, thread: &Thread) -> Order {
        match self.has_orders.load(Ordering::Acquire) {
            true => self.threads.lock().order(thread),
            false => Order::None,
        }
    }

    /// Whether the process as a whole is about to end.
    pub fn is_ending(&self) -> bool {
        self.threads.lock().ending.is_some()
    }

    /// Whether it is stopped, all of it.
    pub fn is_stopped(&self) -> bool {
        self.threads.lock().stopped
    }

    /// Whether the main thread has ended while others went on. It is a zombie then, although the
    /// process is not one.
    pub fn outlived_main(&self) -> bool {
        self.threads.lock().outlived_main
    }

    /// Whether other threads run besides the caller's.
    pub fn has_others(&self) -> bool {
        self.threads.lock().live > 1
    }

    /// Calls `visit` for every thread, without holding a lock meanwhile. One that starts or ends
    /// while this goes on may be left out, but none of the others.
    pub fn for_each_thread(&self, mut visit: impl FnMut(&Arc<Thread>)) {
        let place = |thread: &Arc<Thread>| thread.place.load(Ordering::Relaxed);
        // Those with a lower place have been visited, or are gone.
        let mut from = 0;
        loop {
            let next = {
                let threads = self.threads.lock();
                let index = threads.list.partition_point(|thread| place(thread) < from);
                threads.list.get(index).cloned()
            };
            let Some(thread) = next else { return };
            from = place(&thread) + 1;
            visit(&thread);
        }
    }

    fn wake_threads(&self) {
        self.for_each_thread(|thread| thread.wake());
    }

    /// Orders all threads to end; the parent will hear `how`. The first one to say so counts.
    pub fn end(&self, how: Exit) {
        self.give_order(|threads| {
            threads.ending.get_or_insert(how);
        });
        self.wake_threads();
    }

    /// Takes a thread that has ended off the list. If it was the last one, returns how the process
    /// ended: as ordered, or else as this thread did.
    fn remove(self: &Arc<Self>, thread: &Arc<Thread>, how: Exit) -> Option<Exit> {
        let (ended, stopped) = {
            let mut threads = self.threads.lock();
            threads.live -= 1;
            thread.ended.store(true, Ordering::Relaxed);
            if !Arc::ptr_eq(&threads.list[0], thread) {
                threads.remember(thread);
                threads.list.retain(|other| !Arc::ptr_eq(other, thread));
                thread.number.give_up();
                OTHERS.fetch_sub(1, Ordering::Relaxed);
            } else if threads.live > 0 {
                threads.outlived_main = true;
            }
            let last = threads.live == 0;
            let ended = last.then(|| threads.ending.unwrap_or(how));
            (ended, self.stopped_now(&mut threads))
        };
        // The others may all have been waiting for `SIGCONT` already.
        if let Some(signal) = stopped {
            self.tell_of_stop(signal);
        }
        self.thread_ended.wake_all();
        ended
    }

    /// `execve`: ends all threads but `thread`, the running one, which becomes the main one. An
    /// error means that something else ends the process, `thread` included.
    pub(super) fn become_only_thread(&self, thread: &Arc<Thread>) -> Result<(), Errno> {
        let taken = self.give_order(|threads| {
            let free = threads.ending.is_none() && threads.alone.is_none();
            if free {
                threads.alone = Some(thread.clone());
            }
            !free
        });
        if taken {
            return Err(EAGAIN);
        }
        self.wake_threads();
        let result = self.thread_ended.wait_until(|| {
            let threads = self.threads.lock();
            match threads.ending {
                Some(_) => Some(Err(EAGAIN)),
                None => (threads.live == 1).then_some(Ok(())),
            }
        });
        let former = self.give_order(|threads| {
            threads.alone = None;
            if result.is_err() || Arc::ptr_eq(&threads.list[0], thread) {
                return None;
            }
            let former = threads.list.remove(0);
            // It has a new one, which runs.
            threads.outlived_main = false;
            threads.remember(&former);
            OTHERS.fetch_sub(1, Ordering::Relaxed);
            // The number of the process goes from one to the other, and the one that `thread` had
            // is free.
            former.number.give_up();
            if let Some(number) = self.own.role() {
                thread.number.change(number);
            }
            Some(former)
        });
        drop(former);
        result
    }

    /// Stops the process because of `signal`, which `thread`, the running one, has received.
    /// Returns when it is continued, or is to end.
    pub fn stop(self: &Arc<Self>, thread: &Thread, signal: u8) {
        self.give_order(|threads| {
            // Not if `SIGCONT` was sent since the thread took the signal.
            if signal::may_still_stop(self) && threads.ending.is_none() {
                threads.stopping.get_or_insert(signal);
            }
        });
        self.wake_threads();
        self.stop_here(thread);
    }

    /// Carries out [`Order::Stop`].
    pub fn stop_here(self: &Arc<Self>, thread: &Thread) {
        let last = {
            let mut threads = self.threads.lock();
            if threads.order(thread) != Order::Stop {
                return;
            }
            thread.stopped.store(true, Ordering::Relaxed);
            self.stopped_now(&mut threads)
        };
        if let Some(signal) = last {
            self.tell_of_stop(signal);
        }
        // Not interruptible: other signals wait until `SIGCONT`. That takes the mark away, and
        // the mark is what counts: when the process is to stop once more before this thread has
        // woken up, the thread has to come here again, to be counted again.
        self.resumed.wait_until(|| {
            let threads = self.threads.lock();
            let continued = !thread.stopped.load(Ordering::Relaxed);
            (continued || threads.order(thread) == Order::End).then_some(())
        });
    }

    /// If the last thread has just stopped, notes it for the parent and returns the signal. That
    /// happens under the lock, as in [`Process::resume`]: the note must be about what is true, and
    /// `SIGCONT` may come at any moment.
    fn stopped_now(&self, threads: &mut Threads) -> Option<u8> {
        let signal = threads.all_stopped()?;
        *self.report.lock() = Some(Change::Stopped(signal));
        Some(signal)
    }

    fn tell_of_stop(self: &Arc<Self>, signal: u8) {
        debug!(
            "process {} ({}) stopped by signal {signal}",
            self.id,
            Foreign(&self.name())
        );
        notify_parent(self, signal::child_info(self, Change::Stopped(signal)));
    }

    /// `SIGCONT` was sent: a stopped process runs again, and its parent hears of it.
    pub fn resume(&self) {
        let was_stopped = self.give_order(|threads| {
            threads.stopping = None;
            for thread in &threads.list {
                thread.stopped.store(false, Ordering::Relaxed);
            }
            let was_stopped = core::mem::take(&mut threads.stopped);
            if was_stopped {
                *self.report.lock() = Some(Change::Continued);
            }
            was_stopped
        });
        self.resumed.wake_all();
        if was_stopped {
            debug!("process {} ({}) continued", self.id, Foreign(&self.name()));
            notify_parent(self, signal::child_info(self, Change::Continued));
        }
    }
}

/// Starts another thread in `process` that continues from `context` with 0 as the result, as
/// `request` says. Returns its ID.
pub fn start_thread(
    process: &Arc<Process>,
    caller: &Thread,
    context: &UserContext,
    request: &Request,
) -> Result<u32, Errno> {
    if tasks() >= pressure::process_limit() {
        return Err(EAGAIN);
    }
    pressure::check()?;
    let reserve = pressure::reserve_for(Some(process));
    let space = process.space()?;
    let thread = caller.copy(number::allocate()?);
    thread.signals.lock().alternate_stack = signal::AlternateStack::default();
    let clear_at_end = request.clear_at_end.unwrap_or(0);
    thread.clear_at_end.store(clear_at_end, Ordering::Relaxed);
    let user = UserThread {
        process: process.clone(),
        thread: Arc::new(thread),
    };
    let thread = user.thread.clone();
    let tables = space.tables.clone();
    let task = sched::fork_task(tables, context, request.differences, user, reserve);
    let task = task.ok_or(ENOMEM)?;
    thread.set_task(&task);
    let id = thread.id();
    let joined = {
        let mut threads = process.threads.lock();
        // An order that comes later reaches the new thread too. For one that is there already
        // it might be too late, so the caller carries it out first and then tries again.
        let ordered =
            threads.ending.is_some() || threads.alone.is_some() || threads.stopping.is_some();
        if !ordered {
            threads.last_place += 1;
            thread.place.store(threads.last_place, Ordering::Relaxed);
            threads.list.push(thread);
            threads.live += 1;
            OTHERS.fetch_add(1, Ordering::Relaxed);
        }
        !ordered
    };
    if !joined {
        return Err(ERESTARTNOINTR);
    }
    // As on Linux, nobody is told when it cannot be written there.
    if let Some(address) = request.id_for_parent {
        let _ = write_user(address, &id.to_le_bytes());
    }
    if let Some(address) = request.id_for_child {
        let _ = store(&space, address, &id.to_le_bytes(), reserve);
    }
    sched::enqueue(task);
    Ok(id)
}

/// Ends the running thread, and the process with it if it was the last one: `how` is then what
/// the parent hears, unless the process was ordered to end in another way.
///
/// It takes the caller's references: this function never returns, so those that the caller kept
/// would never be dropped, and the records would stay on the heap forever.
pub fn leave(process: Arc<Process>, thread: Arc<Thread>, how: Exit) -> ! {
    // While the memory is still there. After that nobody may find this CPU in it any more: the
    // last thread gives it back.
    futex::leave_behind(&process, &thread);
    task::leave_space();
    let last = process.remove(&thread, how);
    if last.is_none() {
        // It may have been chosen to take one.
        signal::pass_on(&process, &thread);
    }
    drop(thread);
    match last {
        Some(how) => exit(process, how),
        None => {
            drop(process);
            sched::exit_current()
        }
    }
}
