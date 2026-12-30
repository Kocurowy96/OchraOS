// SPDX-License-Identifier: GPL-2.0-only

//! `futex` (`man 2 futex`); what it does is in `crate::futex`.
//!
//! Not there: the operations with priority inheritance (`FUTEX_LOCK_PI` and its relatives), as
//! the scheduler has no priorities. Programs get `ENOSYS`, as from a Linux without them.

use log::debug;

use super::system::read_timespec;
use super::{SyscallResult, current, current_thread};
use crate::errno::{EINVAL, ENOSYS, ERESTART_RESTARTBLOCK, ERESTARTSYS, Errno};
use crate::futex::{self, ALL_BITS, Change, Comparison, Operation, Wait};
use crate::signal::RestartBlock;
use crate::time;

const WAIT: u32 = 0;
const WAKE: u32 = 1;
const REQUEUE: u32 = 3;
const CMP_REQUEUE: u32 = 4;
const WAKE_OP: u32 = 5;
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
        WAKE_OP => {
            let most = |value: u32| (value as i32).max(1) as usize;
            let counts = [most(value), most(timeout as u32)];
            let operation = decode(value3)?;
            futex::wake_and_change(&space, [address, second], shared, counts, operation)
                .map(|count| count as u64)
        }
        _ => {
            debug!("futex operation {command} is not implemented");
            Err(ENOSYS)
        }
    }
}

/// What `FUTEX_WAKE_OP` is to do, packed into one number (`FUTEX_OP` in `man 2 futex`): four bits
/// for the change, four for the comparison, and twelve for the argument of each.
fn decode(packed: u32) -> Result<Operation, Errno> {
    /// The argument is the number of a bit.
    const SHIFT: u32 = 8;
    // Signed numbers of 12 bits.
    let signed = |bits: u32| (bits << 20).cast_signed() >> 20;
    let kind = packed >> 28;
    let argument = signed(packed >> 12);
    Ok(Operation {
        change: match kind & !SHIFT {
            0 => Change::Set,
            1 => Change::Add,
            2 => Change::Or,
            3 => Change::AndNot,
            4 => Change::Xor,
            _ => return Err(ENOSYS),
        },
        argument: match kind & SHIFT {
            0 => argument.cast_unsigned(),
            _ => 1 << (argument & 31),
        },
        comparison: match packed >> 24 & 0xf {
            0 => Comparison::Equal,
            1 => Comparison::NotEqual,
            2 => Comparison::Less,
            3 => Comparison::LessOrEqual,
            4 => Comparison::Greater,
            5 => Comparison::GreaterOrEqual,
            _ => return Err(ENOSYS),
        },
        compared_with: signed(packed),
    })
}

/// Waits; after a signal without a handler, a wait with a time limit goes on until the same
/// moment (through `restart_syscall`), not for the whole time again.
pub fn run(wait: Wait) -> SyscallResult {
    let space = current()?.space()?;
    match futex::wait(&space, &wait) {
        Err(ERESTARTSYS) if wait.deadline.is_some() => {
            current_thread()?.signals.lock().restart_block = Some(RestartBlock::Futex(wait));
            Err(ERESTART_RESTARTBLOCK)
        }
        result => result.map(|()| 0),
    }
}
