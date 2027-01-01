// SPDX-License-Identifier: GPL-2.0-only

//! Self-test of copy-on-write and TLB shootdowns with several CPUs in one address space.
//! `userspace/tests/thread_memory.c` does it with the threads of a program; this test makes the
//! tasks itself, so that it can look at the page tables meanwhile. They run a small loop in
//! ring 3 (`ochra_frame::selftest::user_program`, "cow"), each with a counter of its own in one
//! shared page, while this side takes the page away from them in every way the kernel knows.
//!
//! What it looks for are races like "Dirty COW" (CVE-2016-5195, a write that went to the
//! shared page instead of the copy):
//!
//! - after `duplicate` (`fork`), the child's page must not change any more, although the
//!   other CPUs keep writing: one that still had the old, writable entry in its TLB would
//!   write to the page the child now shares;
//! - after `madvise(MADV_DONTNEED)`, nobody may write to the page that was taken out: it may
//!   belong to someone else by then;
//! - no write is lost when a page is copied: every task compares its counter with the number
//!   it keeps in a register.
//!
//! The same tasks then run on pages of a file (`selftest/mapped.rs`).

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::{Reserve, SharedFrame};
use ochra_frame::mm::user::UserAccess;
use ochra_frame::smp;
use ochra_frame::task::Task;

use super::mapped;
use crate::memory::{AddressSpace, FaultError, Touch};
use crate::sched::{self, Mutex};
use crate::time;

const CODE: u64 = 0x40_0000;
/// Each task's counter: a 64-bit word per task.
pub(super) const COUNTERS: u64 = 0x50_0000;
/// A page every task writes to and reads back (the loop expects it right after the counters).
pub(super) const SCRATCH: u64 = COUNTERS + FRAME_SIZE;
/// The loop ends when the first word here is not 0, and sets the second if it finds a
/// mistake. (The loop knows this address.)
const CONTROL: u64 = 0x60_0000;

/// The test ends after this many rounds or this time, whichever comes first.
const ROUNDS: u32 = 400;
const TIME: u64 = 300_000_000;

/// The address space the tasks run in.
static SPACE: Mutex<Option<Arc<AddressSpace>>> = Mutex::new(None);
static CHECKED: AtomicBool = AtomicBool::new(false);

pub fn finished() -> bool {
    CHECKED.load(Ordering::Acquire)
}

/// A page fault of a user task without a process: one of this test's, if this returns true.
/// Does for them what `pressure::handle_fault` does for a process.
pub fn handle_fault(address: u64, touch: Touch) -> bool {
    let space = SPACE.lock().clone();
    space.is_some_and(|space| {
        let result = space.fault(address, touch, Reserve::Keep);
        // `mapped` makes its file shorter for a moment: the task just tries again.
        matches!(result, Ok(()) | Err(FaultError::Bus))
    })
}

pub fn spawn_tasks() {
    super::start_in_background("copy-on-write", race);
}

fn race() -> ! {
    let (rounds, tasks) = against_tasks(
        "copy-on-write",
        |space| {
            space
                .map_program(COUNTERS, SCRATCH + FRAME_SIZE, UserAccess::READ_WRITE, None)
                .expect("a fixed, free address");
        },
        |space, tasks| {
            // `fork`: from here on the child's page is nobody's to write. The tasks go on in a
            // copy of their own.
            let child = space.fork(Reserve::Keep).expect("out of memory");
            let mut looks = 0;
            if let Some(page) = child.tables.frame(COUNTERS) {
                watch(space, COUNTERS, page, tasks, "after fork");
                looks += 1;
            }
            // Dropped before the next step, or there would be more and more owners.
            drop(child);

            // The page stays allocated as long as it is held here, so whoever writes to it now
            // does so through a stale entry. The tasks get a new one.
            let page = space.tables.frame(SCRATCH);
            space
                .madvise(SCRATCH, FRAME_SIZE, 4)
                .expect("the page is mapped");
            if let Some(page) = page {
                watch(space, SCRATCH, page, tasks, "after madvise");
                looks += 1;
            }
            looks
        },
    );
    log::info!("self-test copy-on-write: ok ({rounds} rounds against {tasks} tasks)");
    mapped::check();
    CHECKED.store(true, Ordering::Release);
    super::end_background_task()
}

/// Starts the tasks in a new address space, in which `map` maps the two pages they write to,
/// and calls `round(space, number of tasks)` again and again meanwhile, which returns how often
/// it could look at a page. Then stops them, and panics if one of them found a mistake, or if
/// there never was a page to look at. Returns how many rounds and tasks there were.
pub(super) fn against_tasks(
    test: &str,
    map: impl FnOnce(&Arc<AddressSpace>),
    mut round: impl FnMut(&Arc<AddressSpace>, usize) -> u32,
) -> (u32, usize) {
    let (space, tasks) = start_tasks(map);
    while !all_ran(&space, tasks.len()) {
        sched::schedule();
    }
    let started = time::monotonic();
    let mut rounds = 0;
    let mut looks = 0;
    while rounds < ROUNDS && time::monotonic() - started < TIME {
        looks += round(&space, tasks.len());
        rounds += 1;
    }
    assert!(looks > 0, "self-test {test}: nothing was looked at");

    // Everyone ends at the next look at the control page.
    let memory = space.memory.lock();
    memory
        .fill(&space.tables, CONTROL, &1u64.to_le_bytes())
        .expect("the control page has one owner now");
    drop(memory);
    while tasks.iter().any(|task| task.strong_count() > 0) {
        sched::schedule();
    }
    let control = space.tables.frame(CONTROL).expect("written above");
    assert_eq!(control.read_u64(1), 0, "self-test {test}: a write was lost");
    *SPACE.lock() = None;
    (rounds, tasks.len())
}

/// Builds the address space and starts a task for every CPU but one, which is for the task
/// that watches them (it would only get a turn with every timer tick otherwise). At least two.
fn start_tasks(map: impl FnOnce(&Arc<AddressSpace>)) -> (Arc<AddressSpace>, Vec<Weak<Task>>) {
    let space = AddressSpace::new(0).expect("out of memory");
    let areas = [
        (CODE, UserAccess::READ_EXECUTE),
        (CONTROL, UserAccess::READ_WRITE),
    ];
    for (start, access) in areas {
        space
            .map_program(start, start + FRAME_SIZE, access, None)
            .expect("a fixed, free address");
    }
    map(&space);
    let code = ochra_frame::selftest::user_program("cow");
    let memory = space.memory.lock();
    memory
        .fill(&space.tables, CODE, code)
        .expect("out of memory");
    drop(memory);
    *SPACE.lock() = Some(space.clone());
    let tasks = (0..u64::from((smp::cpu_count() - 1).max(2)))
        .map(|index| {
            // The loop makes no calls and gets no signals, so its stack pointer is free to
            // say which counter is its own.
            let counter = COUNTERS + index * 8;
            let task = sched::user_task("cow", space.tables.clone(), CODE, counter, None)
                .expect("out of memory");
            sched::enqueue(task.clone());
            Arc::downgrade(&task)
        })
        .collect();
    (space, tasks)
}

/// Whether each of the `count` tasks has counted.
fn all_ran(space: &AddressSpace, count: usize) -> bool {
    let counters = space.tables.frame(COUNTERS);
    counters.is_some_and(|page| (0..count).all(|index| page.read_u64(index) != 0))
}

/// `page` was the one at `address` until now, and nobody may write to it any more: its first
/// `words` words must stay as they are until a task has written to the page that took its
/// place.
pub(super) fn watch(
    space: &AddressSpace,
    address: u64,
    page: SharedFrame,
    words: usize,
    when: &str,
) {
    let read = || -> Vec<u64> { (0..words).map(|index| page.read_u64(index)).collect() };
    let before = read();
    let replaced = || {
        let current = space.tables.frame(address);
        current.is_some_and(|current| current.address() != page.address())
    };
    while !replaced() {
        // With one CPU the tasks only run if this one lets them.
        sched::schedule();
    }
    assert_eq!(
        read(),
        before,
        "self-test copy-on-write and mapped files: a page changed {when}"
    );
}
