// SPDX-License-Identifier: GPL-2.0-only

//! Threads: what runs in a process. The process has the memory, the open files, the signal
//! handlers and everything else its threads share; a [`Thread`] is what each of them has for
//! itself.
//!
//! Linux knows only "tasks", some of which share their memory and files, and calls the ID of
//! the first one the process ID. Programs see that: a thread has an ID of its own from the
//! same numbers as processes (`gettid`), and the main thread's is that of the process.
//!
//! A thread does not know its process, or the two would keep each other in memory for ever.
//! Whoever needs both gets both: the scheduler's record of a task has them ([`current`]).

use alloc::string::String;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use ochra_frame::sync::IrqMutex;
use ochra_frame::task::{self, Task};

use crate::cpu_time::{Reading, Split, Stopwatch};
use crate::sched;
use crate::signal::ThreadSignals;
use crate::vfs::Credentials;

pub struct Thread {
    pub id: u32,
    /// What `ps` shows, at most 15 bytes.
    name: IrqMutex<String>,
    /// Whose rights it has. Linux keeps them for each thread; that all of a process change
    /// together is the work of the C library, which has every thread make the same syscall.
    pub credentials: IrqMutex<Credentials>,
    pub signals: IrqMutex<ThreadSignals>,
    /// Page faults that were no mistake: a page came, or was copied.
    pub faults: AtomicU64,
    /// How polite it is to others, from -20 to 19 (`nice`). Kept for the program; the
    /// scheduler treats everyone the same so far.
    pub nice: AtomicI32,
    /// It gave up getting more rights through `execve`, for good (`PR_SET_NO_NEW_PRIVS`).
    pub no_new_privileges: AtomicBool,
    /// How long it has run. Run by the scheduler; kept here and not with the task, so that the
    /// time of a thread that has ended still counts for its process.
    pub stopwatch: Stopwatch,
    /// The last answer to "how much CPU time so far": see [`Split::next`].
    time: IrqMutex<Split>,
    /// The task that runs it, for signals to wake it.
    task: IrqMutex<Weak<Task>>,
}

impl Thread {
    /// A new thread, without a task yet.
    pub fn new(id: u32) -> Self {
        Self {
            id,
            name: IrqMutex::new(String::new()),
            credentials: IrqMutex::new(Credentials::root()),
            signals: IrqMutex::new(ThreadSignals::new()),
            faults: AtomicU64::new(0),
            nice: AtomicI32::new(0),
            no_new_privileges: AtomicBool::new(false),
            stopwatch: Stopwatch::default(),
            time: IrqMutex::new(Split::default()),
            task: IrqMutex::new(Weak::new()),
        }
    }

    /// One that starts as a copy of this one: the only thread of a forked process.
    pub fn copy(&self, id: u32) -> Self {
        let copy = Self::new(id);
        *copy.name.lock() = self.name();
        *copy.credentials.lock() = self.credentials.lock().clone();
        *copy.signals.lock() = self.signals.lock().for_child();
        copy.nice
            .store(self.nice.load(Ordering::Relaxed), Ordering::Relaxed);
        let given_up = self.no_new_privileges.load(Ordering::Relaxed);
        copy.no_new_privileges.store(given_up, Ordering::Relaxed);
        copy
    }

    pub fn name(&self) -> String {
        self.name.lock().clone()
    }

    /// Changes the name: to that of the program just started, or to what the program wants
    /// (`PR_SET_NAME`). At most 15 bytes are kept (Linux's `TASK_COMM_LEN` with the NUL).
    pub fn set_name(&self, name: &str) {
        let kept = String::from(&name[..name.floor_char_boundary(15)]);
        *self.name.lock() = kept;
    }

    /// Its task, while that exists. Do not let go of it under a spin lock: the last one to do so
    /// frees the task's stack, which every CPU has to answer.
    pub fn task(&self) -> Option<Arc<Task>> {
        self.task.lock().upgrade()
    }

    pub fn set_task(&self, task: &Arc<Task>) {
        *self.task.lock() = Arc::downgrade(task);
    }

    /// What the scheduler has measured so far.
    pub fn reading(&self) -> Reading {
        sched::read(&self.stopwatch)
    }

    /// The CPU time it has used, divided.
    pub fn cpu_time(&self) -> Split {
        // Before the lock: this takes others.
        let reading = self.reading();
        let mut time = self.time.lock();
        *time = time.next(&reading);
        *time
    }
}

/// The running thread, if the running task is one of a process.
pub fn current() -> Option<Arc<Thread>> {
    let task = task::current()?;
    let user = sched::record(&task).user.as_ref()?;
    Some(user.thread.clone())
}

/// Whose rights the running code has: those of the running thread, or root's in the kernel's
/// own tasks and before there are any. For code that both programs and the kernel come to; a
/// syscall asks `current_thread()?`, so that it can never take a program for the kernel.
pub fn credentials() -> Credentials {
    match current() {
        Some(thread) => thread.credentials.lock().clone(),
        None => Credentials::root(),
    }
}
