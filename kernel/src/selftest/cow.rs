// SPDX-License-Identifier: GPL-2.0-only

//! Self-test of copy-on-write and TLB shootdowns with several CPUs in one address space.
//! Programs cannot do that before they have threads (stage 4, P3), so this test makes the
//! tasks itself: they run a small loop in ring 3 (`ochra_frame::selftest::user_program`,
//! "cow"), each with a counter of its own in one shared page, while this side takes the page
//! away from them in every way the kernel knows.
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

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::{Reserve, SharedFrame};
use ochra_frame::mm::user::{UserAccess, UserSpace};
use ochra_frame::smp;
use ochra_frame::task::Task;

use crate::memory::{Memory, Touch};
use crate::sched::{self, Mutex};
use crate::time;

const CODE: u64 = 0x40_0000;
/// Each task's counter: a 64-bit word per task.
const COUNTERS: u64 = 0x50_0000;
/// A page every task writes to and reads back (the loop expects it right after the counters).
const SCRATCH: u64 = COUNTERS + FRAME_SIZE;
/// The loop ends when the first word here is not 0, and sets the second if it finds a
/// mistake. (The loop knows this address.)
const CONTROL: u64 = 0x60_0000;

/// The test ends after this many rounds or this time, whichever comes first.
const ROUNDS: u32 = 400;
const TIME: u64 = 300_000_000;

/// The address space the tasks run in, and its areas, as a process has them.
struct Shared {
    space: Arc<UserSpace>,
    memory: Memory,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
static CHECKED: AtomicBool = AtomicBool::new(false);

pub fn finished() -> bool {
    CHECKED.load(Ordering::Acquire)
}

/// A page fault of a user task without a process: one of this test's, if this returns true.
/// Does for them what `pressure::handle_fault` does for a process.
pub fn handle_fault(address: u64, touch: Touch) -> bool {
    let mut shared = SHARED.lock();
    shared.as_mut().is_some_and(|shared| {
        shared
            .memory
            .fault(&shared.space, address, touch, Reserve::Keep)
            .is_ok()
    })
}

pub fn spawn_tasks() {
    sched::spawn("copy-on-write", race);
}

fn race() -> ! {
    let (space, tasks) = start_tasks();
    while !all_ran(&space, tasks.len()) {
        sched::schedule();
    }
    let started = time::monotonic();
    let mut rounds = 0;
    while rounds < ROUNDS && time::monotonic() - started < TIME {
        // `fork`: from here on the child's page is nobody's to write. The tasks go on in a
        // copy of their own.
        let child = with(|shared| {
            shared
                .space
                .duplicate(Reserve::Keep)
                .expect("out of memory")
        });
        if let Some(page) = child.frame(COUNTERS) {
            watch(&space, COUNTERS, page, tasks.len(), "after fork");
        }
        // Dropped before the next step, or there would be more and more owners.
        drop(child);

        // The page stays allocated as long as it is held here, so whoever writes to it now
        // does so through a stale entry. The tasks get a new one.
        let page = with(|shared| {
            let page = shared.space.frame(SCRATCH);
            shared
                .memory
                .madvise(&shared.space, SCRATCH, FRAME_SIZE, 4)
                .expect("the page is mapped");
            page
        });
        if let Some(page) = page {
            watch(&space, SCRATCH, page, tasks.len(), "after madvise");
        }
        rounds += 1;
    }

    // Everyone ends at the next look at the control page.
    with(|shared| shared.memory.fill(&space, CONTROL, &1u64.to_le_bytes()))
        .expect("the control page has one owner now");
    while tasks.iter().any(|task| task.strong_count() > 0) {
        sched::schedule();
    }
    let control = space.frame(CONTROL).expect("written above");
    assert_eq!(
        control.read_u64(1),
        0,
        "self-test copy-on-write: a write was lost"
    );
    log::info!(
        "self-test copy-on-write: ok ({rounds} rounds against {} tasks)",
        tasks.len()
    );
    drop((space, control));
    *SHARED.lock() = None;
    CHECKED.store(true, Ordering::Release);
    // This function never returns, so nothing would drop it.
    drop(tasks);
    sched::exit_current()
}

/// Builds the address space and starts a task for every CPU but one, which is for the task
/// that watches them (it would only get a turn with every timer tick otherwise). At least two.
fn start_tasks() -> (Arc<UserSpace>, Vec<Weak<Task>>) {
    let space = Arc::new(UserSpace::new(Reserve::Keep).expect("out of memory"));
    let mut memory = Memory::new(0);
    let areas = [
        (CODE, UserAccess::READ_EXECUTE),
        (COUNTERS, UserAccess::READ_WRITE),
        (SCRATCH, UserAccess::READ_WRITE),
        (CONTROL, UserAccess::READ_WRITE),
    ];
    for (start, access) in areas {
        memory
            .map_area(start, start + FRAME_SIZE, access)
            .expect("a fixed, free address");
    }
    let code = ochra_frame::selftest::user_program("cow");
    memory.fill(&space, CODE, code).expect("out of memory");
    let shared = Shared {
        space: space.clone(),
        memory,
    };
    *SHARED.lock() = Some(shared);
    let tasks = (0..u64::from((smp::cpu_count() - 1).max(2)))
        .map(|index| {
            // The loop makes no calls and gets no signals, so its stack pointer is free to
            // say which counter is its own.
            let counter = COUNTERS + index * 8;
            let task =
                sched::user_task("cow", space.clone(), CODE, counter, None).expect("out of memory");
            sched::enqueue(task.clone());
            Arc::downgrade(&task)
        })
        .collect();
    (space, tasks)
}

/// Whether each of the `count` tasks has counted.
fn all_ran(space: &UserSpace, count: usize) -> bool {
    let counters = space.frame(COUNTERS);
    counters.is_some_and(|page| (0..count).all(|index| page.read_u64(index) != 0))
}

/// Runs `action` with the address space locked, as syscalls run with the memory lock.
fn with<T>(action: impl FnOnce(&mut Shared) -> T) -> T {
    action(SHARED.lock().as_mut().expect("set until the test ends"))
}

/// `page` was the one at `address` until now, and nobody may write to it any more: its first
/// `words` words must stay as they are until a task has written to the page that took its
/// place.
fn watch(space: &UserSpace, address: u64, page: SharedFrame, words: usize, when: &str) {
    let read = || -> Vec<u64> { (0..words).map(|index| page.read_u64(index)).collect() };
    let before = read();
    let replaced = || {
        // Not under the lock: the tasks need it now.
        let current = space.frame(address);
        current.is_some_and(|current| current.address() != page.address())
    };
    while !replaced() {
        // With one CPU the tasks only run if this one lets them.
        sched::schedule();
    }
    assert_eq!(
        read(),
        before,
        "self-test copy-on-write: a page changed {when}"
    );
}
