// SPDX-License-Identifier: GPL-2.0-only

//! Self-test of `sched::Mutex` under contention: several tasks take one lock many times,
//! sometimes giving up the CPU while they hold it, so the others find it taken, sleep, and
//! are woken when it is freed. A lost wake-up shows as a task that never finishes (the boot
//! then never reports "idling").
//!
//! It caught a real one: a waiter used to register in the wait queue before marking itself
//! sleeping, and a wake-up in between was used up for nothing (`sched::wait_any`).

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::sched::{self, Mutex};

const TASKS: u32 = 4;
const ROUNDS: u64 = 3000;

static COUNTER: Mutex<u64> = Mutex::new(0);
static DONE: AtomicU32 = AtomicU32::new(0);
static CHECKED: AtomicBool = AtomicBool::new(false);

pub fn spawn_tasks() {
    fn contend() -> ! {
        for round in 0..ROUNDS {
            let mut counter = COUNTER.lock();
            *counter += 1;
            // Now and then, keep the lock across a switch: the others then find it taken.
            if round % 3 == 0 {
                sched::schedule();
            }
            drop(counter);
            if round % 5 == 0 {
                sched::schedule();
            }
        }
        // The last task to finish checks that no increment was lost either.
        if DONE.fetch_add(1, Ordering::AcqRel) + 1 == TASKS {
            let total = *COUNTER.lock();
            assert_eq!(
                total,
                u64::from(TASKS) * ROUNDS,
                "self-test lock contention: increments lost"
            );
            log::info!("self-test lock contention: ok ({total} locks by {TASKS} tasks)");
            CHECKED.store(true, Ordering::Release);
        }
        super::end_background_task()
    }
    for _ in 0..TASKS {
        super::start_in_background("lock contention", contend);
    }
}

pub fn finished() -> bool {
    CHECKED.load(Ordering::Acquire)
}
