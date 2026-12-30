// SPDX-License-Identifier: GPL-2.0-only

//! What processes use: `getrusage`, `times`, and the same as `wait4` reports it. And the
//! system as a whole: `sysinfo`.

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames;

use super::{SyscallResult, current, current_thread, write_user};
use crate::errno::EINVAL;
use crate::process::{self, Usage};
use crate::time::{self, NANOSECONDS_PER_SECOND};
use crate::{block, vfs};

/// `struct rusage`: the two times as `timeval`s and 14 `long`s, of which Linux itself fills
/// in only some. Page faults that needed a disk are not told apart yet (`ru_majflt` is 0),
/// and disk transfers are not counted per process.
pub(super) fn rusage(usage: &Usage) -> [u8; 144] {
    let microseconds = |time: u64| time % NANOSECONDS_PER_SECOND / 1000;
    let mut bytes = [0; 144];
    for (index, value) in [
        (0, usage.time.user / NANOSECONDS_PER_SECOND),
        (1, microseconds(usage.time.user)),
        (2, usage.time.system / NANOSECONDS_PER_SECOND),
        (3, microseconds(usage.time.system)),
        // `ru_maxrss`, in kB
        (4, usage.largest_memory / 1024),
        (8, usage.faults),
        (16, usage.waits),
        (17, usage.preemptions),
    ] {
        bytes[index * 8..][..8].copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// `getrusage(who, usage)`.
pub fn getrusage(who: u64, address: u64) -> SyscallResult {
    const RUSAGE_THREAD: i32 = 1;
    const RUSAGE_SELF: i32 = 0;
    const RUSAGE_CHILDREN: i32 = -1;
    let process = current()?;
    let usage = match who as i32 {
        RUSAGE_SELF => process.usage(),
        RUSAGE_THREAD => process.usage_of_thread(&*current_thread()?),
        RUSAGE_CHILDREN => process.children_usage(),
        _ => return Err(EINVAL),
    };
    write_user(address, &rusage(&usage))?;
    Ok(0)
}

/// `times(buf)`: CPU time in clock ticks, the process's own and its children's. Returns the
/// ticks since some moment in the past.
pub fn times(address: u64) -> SyscallResult {
    if address != 0 {
        let process = current()?;
        let (own, children) = (process.usage().time, process.children_usage().time);
        let mut bytes = [0; 32];
        for (index, time) in [own.user, own.system, children.user, children.system]
            .into_iter()
            .enumerate()
        {
            bytes[index * 8..][..8].copy_from_slice(&time::user_ticks(time).to_le_bytes());
        }
        write_user(address, &bytes)?;
    }
    Ok(time::user_ticks(time::monotonic()))
}

/// `sysinfo(info)`: `struct sysinfo`. The load averages stay 0: nobody works them out yet.
pub fn sysinfo(address: u64) -> SyscallResult {
    let memory = frames::stats();
    let files = vfs::cache_stats();
    let (buffers, _) = block::cached();
    let processes = process::matching(|_| true).len() as u64;
    let mut bytes = [0; 112];
    for (index, value) in [
        // Rounded up, as Linux does.
        (0, time::monotonic().div_ceil(NANOSECONDS_PER_SECOND)),
        (4, memory.total * FRAME_SIZE),
        (5, memory.free * FRAME_SIZE),
        (6, files.in_memory * FRAME_SIZE),
        (7, buffers * FRAME_SIZE),
        // 8 and 9: swap, of which there is none. The number of processes has 16 bits.
        (10, processes.min(u64::from(u16::MAX))),
        // `mem_unit`: the sizes are in bytes.
        (13, 1),
    ] {
        bytes[index * 8..][..8].copy_from_slice(&value.to_le_bytes());
    }
    write_user(address, &bytes)?;
    Ok(0)
}
