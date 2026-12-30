// SPDX-License-Identifier: GPL-2.0-only

//! `timerfd` (`man 2 timerfd_create`): a timer behind a descriptor. When it is due, the
//! descriptor becomes readable, and a read tells how often it was due since the last one.
//!
//! It waits in the queue of `crate::timers`, whose task calls [`TimerFile::ring`]: as precise as
//! the tick, 10 ms.
//!
//! A periodic timer rings **once**, and then not again until the program has looked (a read, or
//! asking for the time left): the times in between are computed, not counted. So a timer that
//! nobody reads costs nothing, however short its interval is. Linux does the same, and a
//! program can tell: an epoll with `EPOLLET` hears of it once.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use ochra_frame::sync::IrqMutex;

use crate::errno::{EAGAIN, EINVAL, Errno};
use crate::file::{self, File, events, flags};
use crate::sched::WaitQueue;
use crate::time;
use crate::timers::{self, First, Setting};
use crate::vfs::Metadata;

pub struct TimerFile {
    /// For the queue of timers, where it waits.
    this: Weak<Self>,
    /// Its number there.
    id: u64,
    /// Where the program's clock was when the monotonic clock was at 0. All times here are on
    /// the program's clock: one long ago may be from before the machine started.
    zero: u64,
    state: IrqMutex<State>,
    readable: WaitQueue,
}

#[derive(Default)]
struct State {
    /// When it is due next, or was due when it rang; 0 while it is off.
    due: u64,
    /// From one time to the next; 0 for a timer that rings once.
    interval: u64,
    /// It rang at `due`, and nobody has looked since. Then it is not in the queue.
    rang: bool,
    /// How often it was due since the last read, as far as that is known: see [`State::settle`].
    count: u64,
}

impl State {
    /// Counts the times that a timer that rang was due since, and sets it to the next one.
    fn settle(&mut self, now: u64) {
        if !self.rang {
            return;
        }
        self.rang = false;
        if self.interval == 0 {
            self.due = 0;
            return;
        }
        let missed = now.saturating_sub(self.due) / self.interval;
        self.count = self.count.saturating_add(missed);
        let steps = (missed + 1).saturating_mul(self.interval);
        self.due = self.due.saturating_add(steps);
    }

    fn setting(&self, now: u64) -> Setting {
        Setting {
            first: match self.due {
                0 => 0,
                // Due, and about to ring.
                due => due.saturating_sub(now).max(1),
            },
            interval: self.interval,
        }
    }
}

impl TimerFile {
    /// A timer that is off. `zero`: where the program's clock was when the monotonic clock was
    /// at 0.
    pub fn new(zero: u64) -> Arc<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            zero,
            state: IrqMutex::new(State::default()),
            readable: WaitQueue::new(),
        })
    }

    fn now(&self) -> u64 {
        self.zero.saturating_add(time::monotonic())
    }

    /// When it is due on the monotonic clock, by which the queue goes; `None` if it does not wait
    /// there.
    fn place(&self, state: &State) -> Option<u64> {
        let waits = state.due != 0 && !state.rang;
        waits.then(|| state.due.saturating_sub(self.zero))
    }

    /// Lets `change` at the state, and keeps the queue of timers right.
    fn with_state<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state.lock();
        let before = self.place(&state);
        let result = change(&mut state);
        let after = self.place(&state);
        if before != after {
            if let Some(due) = before {
                timers::dequeue_file(self.id, due);
            }
            if let Some(due) = after {
                timers::enqueue_file(self.id, due, &self.this);
            }
        }
        result
    }

    /// Sets it, and returns what it was set to. The times that nobody read are forgotten.
    pub fn set(&self, first: First, interval: u64) -> Setting {
        self.with_state(|state| {
            let now = self.now();
            state.settle(now);
            let old = state.setting(now);
            *state = State {
                due: match first {
                    First::Never => 0,
                    First::In(time) => now.saturating_add(time).max(1),
                    First::At(time) => time.max(1),
                },
                interval,
                ..State::default()
            };
            old
        })
    }

    /// How long until it is due.
    pub fn get(&self) -> Setting {
        self.with_state(|state| {
            let now = self.now();
            state.settle(now);
            state.setting(now)
        })
    }

    /// The queue's task took it out: it was due at `due`, on the monotonic clock.
    pub fn ring(&self, due: u64) {
        {
            let mut state = self.state.lock();
            // It may have been set to another time since.
            if self.place(&state) != Some(due) {
                return;
            }
            state.rang = true;
            state.count += 1;
        }
        self.readable.wake_for(events::READABLE);
    }
}

impl Drop for TimerFile {
    fn drop(&mut self) {
        self.with_state(|state| state.due = 0);
    }
}

impl File for TimerFile {
    fn read(&self, buffer: &mut [u8], nonblocking: bool) -> Result<usize, Errno> {
        let answer = buffer.first_chunk_mut::<8>().ok_or(EINVAL)?;
        let count = self.readable.wait_interruptible(|| {
            let count = self.with_state(|state| {
                state.settle(self.now());
                core::mem::take(&mut state.count)
            });
            match count {
                0 => nonblocking.then_some(Err(EAGAIN)),
                count => Some(Ok(count)),
            }
        })??;
        *answer = count.to_le_bytes();
        Ok(answer.len())
    }

    fn write(&self, _data: &[u8], _nonblocking: bool) -> Result<usize, Errno> {
        Err(EINVAL)
    }

    fn access_mode(&self) -> u32 {
        flags::O_RDWR
    }

    fn can_poll(&self) -> bool {
        true
    }

    fn poll(&self) -> u32 {
        match self.state.lock().count {
            0 => 0,
            _ => events::IN,
        }
    }

    fn wait_queues<'a>(&'a self, queues: &mut Vec<&'a WaitQueue>) {
        queues.push(&self.readable);
    }

    fn seek(&self, _offset: i64, _whence: u32) -> Result<u64, Errno> {
        Ok(0)
    }

    fn stat(&self) -> Metadata {
        file::nameless_metadata()
    }

    fn timer(&self) -> Option<&TimerFile> {
        Some(self)
    }

    fn label(&self) -> Option<&'static str> {
        Some("[timerfd]")
    }
}
