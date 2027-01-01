// SPDX-License-Identifier: GPL-2.0-only

//! Self-test of `quota` with several tasks at once: each wants more than half of what a user may
//! have, so there is only ever room for one of them. From a program the moment in which two could
//! both take it is a few nanoseconds in some microseconds (`userspace/tests/pipe_limit_root.c`
//! tries that as well); here they do nothing else.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::quota::{self, Limit, Share};
use crate::sched;

const TASKS: u32 = 4;
const ROUNDS: u32 = 20_000;
/// Nobody has this user ID.
const USER: u32 = 0xfff0_0000;

static INSIDE: AtomicU32 = AtomicU32::new(0);
static HAD: AtomicU32 = AtomicU32::new(0);
static DONE: AtomicU32 = AtomicU32::new(0);

pub fn spawn_tasks() {
    fn contend() -> ! {
        // Not the limit that root can set: a program that is tested meanwhile does that.
        let limit = Limit::Pages(1000);
        let more_than_half = 501;
        let mut share = Share::new(USER);
        for round in 0..ROUNDS {
            if share.set(more_than_half, limit) {
                assert_eq!(
                    INSIDE.fetch_add(1, Ordering::SeqCst),
                    0,
                    "self-test quota: two at once where there is room for one"
                );
                for _ in 0..50 {
                    core::hint::spin_loop();
                }
                INSIDE.fetch_sub(1, Ordering::SeqCst);
                share.set(0, Limit::None);
                HAD.fetch_add(1, Ordering::Relaxed);
            }
            if round % 256 == 0 {
                sched::schedule();
            }
        }
        // Still there as long as the last task has its own.
        if DONE.fetch_add(1, Ordering::AcqRel) + 1 == TASKS {
            assert_eq!(
                quota::pages_of(USER),
                0,
                "self-test quota: not all given back"
            );
            let had = HAD.load(Ordering::Relaxed);
            assert!(had > ROUNDS / 10, "self-test quota: hardly tried ({had})");
            log::info!("self-test quota: ok (taken {had} times by {TASKS} tasks)");
        }
        drop(share);
        super::end_background_task()
    }
    for _ in 0..TASKS {
        super::start_in_background("quota", contend);
    }
}

pub fn finished() -> bool {
    DONE.load(Ordering::Acquire) == TASKS
}
