// SPDX-License-Identifier: GPL-2.0-only

//! `futex` (`man 2 futex`); what it does is in `crate::futex`.
//!
//! Not there yet: `FUTEX_WAKE_OP`, the operations with priority inheritance (`FUTEX_LOCK_PI`
//! and its relatives), and the lists of robust futexes. Programs get `ENOSYS`, as from a Linux
//! without them.

use log::debug;

use super::system::read_timespec;
use super::{SyscallResult, current};
use crate::errno::{EINVAL, ENOSYS, ERESTART_RESTARTBLOCK, ERESTARTSYS};
use crate::futex::{self, ALL_BITS, Wait};
use crate::signal::RestartBlock;
use crate::time;

const WAIT: u32 = 0;
const WAKE: u32 = 1;
const REQUEUE: u32 = 3;
const CMP_REQUEUE: u32 = 4;
const WAIT_BITSET: u32 = 9;
const WAKE_BITSET: u32 = 10;

/// Only threads of one process use the futex.
const PRIVATE_FLAG: u32 = 128;
/// The time limit is on the wall clock.
const CLOCK_REALTIME: u32 = 256;

/// `futex(uaddr, op, val, timeout or val2, uaddr2, val3)`.
pub fn futex(
    address: u64,
    operation: u64,
    value: u64,
    timeout: u64,
    second: u64,
    value3: u64,
) -> SyscallResult {
    let operation = operation as u32;
    let command = operation & !(PRIVATE_FLAG | CLOCK_REALTIME);
    let shared = operation & PRIVATE_FLAG == 0;
    let realtime = operation & CLOCK_REALTIME != 0;
    let value = value as u32;
    let value3 = value3 as u32;

    // The time limit comes first, as in Linux: a bad one counts before anything else.
    let deadline = match command {
        WAIT | WAIT_BITSET if timeout != 0 => {
            let time = read_timespec(timeout)?;
            let now = time::monotonic();
            Some(match (command, realtime) {
                // From now on.
                (WAIT, _) => now.saturating_add(time),
                (_, false) => time,
                (_, true) => now.saturating_add(time.saturating_sub(time::realtime())),
            })
        }
        _ => None,
    };
    if realtime && command != WAIT_BITSET {
        return Err(ENOSYS);
    }
    let space = current()?.space()?;
    match command {
        WAIT | WAIT_BITSET => run(Wait {
            address,
            shared,
            expected: value,
            bits: if command == WAIT { ALL_BITS } else { value3 },
            deadline,
        }),
        WAKE | WAKE_BITSET => {
            // Linux counts after it wakes, so it always wakes one.
            let most = (value as i32).max(1) as usize;
            let bits = if command == WAKE { ALL_BITS } else { value3 };
            futex::wake(&space, address, shared, most, bits).map(|count| count as u64)
        }
        REQUEUE | CMP_REQUEUE => {
            // `val2` is where the time limit would be.
            let count = |value: u32| usize::try_from(value as i32).map_err(|_| EINVAL);
            let counts = [count(value)?, count(timeout as u32)?];
            let expected = (command == CMP_REQUEUE).then_some(value3);
            futex::requeue(&space, [address, second], shared, counts, expected)
                .map(|count| count as u64)
        }
        _ => {
            debug!("futex operation {command} is not implemented");
            Err(ENOSYS)
        }
    }
}

/// Waits; after a signal without a handler, a wait with a time limit goes on until the same
/// moment (through `restart_syscall`), not for the whole time again.
pub fn run(wait: Wait) -> SyscallResult {
    let process = current()?;
    let space = process.space()?;
    match futex::wait(&space, &wait) {
        Err(ERESTARTSYS) if wait.deadline.is_some() => {
            process.signals.lock().restart_block = Some(RestartBlock::Futex(wait));
            Err(ERESTART_RESTARTBLOCK)
        }
        result => result.map(|()| 0),
    }
}
