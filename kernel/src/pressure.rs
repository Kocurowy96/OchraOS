// SPDX-License-Identifier: GPL-2.0-only

//! What the kernel does when memory runs out (see `docs/memory.md`).
//!
//! Three things use physical memory: the pages of programs, the kernel's own memory that a
//! program asked for (a process record, an open file, page tables…), and the kernel's work
//! for itself (writing a disk's data back). The last part of free memory is a reserve
//! (`ochra_frame::mm::frames::Reserve`) that only the last kind may use up:
//!
//! - **A syscall that makes the kernel keep more memory** (`fork`, `open`, `pipe`, `mmap`…)
//!   fails with `ENOMEM` ([`check`]), before it allocates anything. Rust's collections panic
//!   when the heap cannot grow, so the check has to come first; what a syscall still
//!   allocates after it is small, or checked by its size ([`room_for`]). This happens a
//!   little ([`headroom`]) before the reserve is reached, so that the program can still touch
//!   its pages and deal with the error.
//! - **A page a program touches** comes from above the reserve. If there is none, and nothing
//!   to reclaim, the program is killed ([`handle_fault`]). Never a panic.
//! - **What syscalls need only while they run** (a path, a list of descriptors) may come from
//!   the reserve if it is small, or the shell could not even read a key. The number of
//!   processes and threads is limited so that the reserve has [`RESERVE_PER_PROCESS`] for each
//!   ([`process_limit`]).
//! - **Cached pages of files** take what is left, and give it back first ([`reclaim`]): a clean
//!   page of a file on a disk can be read again.
//! - **Init** may use the reserve down to half. Beyond that its syscalls fail like everyone's,
//!   and a page it touches makes it wait until memory is freed: killing it would be a kernel
//!   panic.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use log::warn;
use ochra_frame::arch::interrupts;
use ochra_frame::mm::frames::{self, Frame, Reserve};
use ochra_frame::mm::{FRAME_SIZE, heap};
use ochra_frame::sync::IrqMutex;

use crate::errno::{ENOMEM, Errno};
use crate::logger::Foreign;
use crate::memory::{AddressSpace, FaultError, Touch};
use crate::process::{self, Exit, Process};
use crate::signal::SIGKILL;
use crate::{block, fs, quota, thread, time, vfs};

/// Allocations up to this size need no check: they may come from the reserve.
const SMALL: usize = 4096;
/// How much of the reserve each process may count on: a small transfer buffer and as much
/// again for paths, lists and the like.
const RESERVE_PER_PROCESS: u64 = 2 * SMALL as u64;

/// How far into the reserve memory for `process` may go.
pub fn reserve_for(process: Option<&Process>) -> Reserve {
    match process {
        Some(process) if process::is_init(process) => Reserve::Half,
        _ => Reserve::Keep,
    }
}

/// How many frames syscalls leave free above the reserve, for the pages programs touch.
fn headroom() -> u64 {
    frames::stats().reserve / 4
}

/// `ENOMEM` if memory is almost down to the reserve. For syscalls that make the kernel keep
/// more memory; called before they allocate anything.
pub fn check() -> Result<(), Errno> {
    room(0)
}

/// `ENOMEM` if there is no room for `bytes` more on the kernel heap without the reserve.
/// (A small amount always has room: see the module's documentation.) Other CPUs may take the
/// memory before the caller does; the reserve makes up for that.
pub fn room_for(bytes: usize) -> Result<(), Errno> {
    if bytes <= SMALL {
        return Ok(());
    }
    room((bytes as u64).div_ceil(FRAME_SIZE))
}

fn room(frames: u64) -> Result<(), Errno> {
    let reserve = reserve_for(process::current().as_deref());
    // One call frees only a few frames, and others may take them.
    while frames::available(reserve) <= frames + headroom() {
        if reclaim() == 0 {
            return Err(ENOMEM);
        }
    }
    Ok(())
}

/// A frame for a page of a file that `read` or `write` needs, or `None`: like a syscall, they
/// leave some memory free for the pages programs touch.
pub fn frame_for_copy() -> Option<Frame> {
    room(1).ok()?;
    frames::allocate_from(reserve_for(process::current().as_deref()))
}

/// How many frames programs can still get: the free ones, and those of cached pages that can
/// be read again, less the reserve.
pub fn available() -> u64 {
    let stats = frames::stats();
    let (_, buffers) = block::cached();
    (stats.free + vfs::evictable() + buffers).saturating_sub(stats.reserve)
}

/// Whether only the reserve is left: caches should not grow now.
pub fn is_low() -> bool {
    frames::available(Reserve::Keep) == 0
}

/// Makes room for `extra` more elements in `vector`, or fails with `ENOMEM`.
pub fn reserve_room<T>(vector: &mut Vec<T>, extra: usize) -> Result<(), Errno> {
    let needed = vector.len().checked_add(extra).ok_or(ENOMEM)?;
    if needed <= vector.capacity() {
        return Ok(());
    }
    // `try_reserve` at least doubles the capacity, so that growing stays cheap.
    let bytes = needed
        .max(vector.capacity() * 2)
        .checked_mul(size_of::<T>())
        .ok_or(ENOMEM)?;
    room_for(bytes)?;
    vector.try_reserve(extra).map_err(|_| ENOMEM)
}

/// A zeroed buffer of `length` bytes, or `ENOMEM`.
pub fn buffer(length: usize) -> Result<Vec<u8>, Errno> {
    room_for(length)?;
    Ok(alloc::vec![0; length])
}

/// A zeroed buffer for copying `length` bytes between a program and a file, or a smaller one
/// (one page) when memory is short: the copy then takes more rounds.
pub fn transfer_buffer(length: usize) -> Vec<u8> {
    let length = match room_for(length) {
        Ok(()) => length,
        Err(_) => SMALL,
    };
    alloc::vec![0; length]
}

/// Gets some memory back that nobody needs now; returns how many frames. First clean pages of
/// files that no program maps, then those of the disks' own caches, then what the heap has left
/// over, then pages that programs map but can read again. Waits for no disk and no lock the
/// caller may hold.
fn reclaim() -> u64 {
    /// So much at once that the next few allocations need not come here.
    const FRAMES: u64 = 64;
    if !interrupts::are_enabled() {
        // The caller holds a spin lock: it cannot sleep, and other CPUs may be waiting for it
        // with their interrupts off, so they would not answer a TLB shootdown.
        return heap::trim();
    }
    let steps: [fn() -> u64; 4] = [
        || vfs::evict(FRAMES),
        || block::evict(FRAMES),
        heap::trim,
        || vfs::evict_mapped(FRAMES),
    ];
    steps
        .iter()
        .map(|step| step())
        .find(|&freed| freed > 0)
        .unwrap_or(0)
}

/// Writes the dirty pages of all files back, so that they can go, and reclaims; returns how
/// many frames that freed. Only for callers that hold no lock.
pub fn reclaim_dirty() -> u64 {
    // Even if no page is dirty now: another task may be writing them at this moment, and until
    // it is done they cannot go. This waits for it.
    fs::ext4::sync_all();
    reclaim()
}

/// The most processes and threads there can be together (Linux's `kernel.threads-max` is also
/// set by the amount of memory). Each has a kernel stack, and may be in a syscall that needs a
/// little of the reserve.
pub fn process_limit() -> usize {
    (frames::stats().reserve * FRAME_SIZE / RESERVE_PER_PROCESS) as usize
}

/// The address space of the process killed last for want of memory. While it exists, its
/// memory is about to be freed.
static VICTIM: IrqMutex<Weak<AddressSpace>> = IrqMutex::new(Weak::new());

/// Makes the page at `address` of `process` (the current one) ready for `touch`: after a page
/// fault, or before the kernel copies to or from it. Without memory, the process gets
/// `SIGKILL`, which ends it on its way back to user mode; init waits.
pub fn handle_fault(process: &Process, address: u64, touch: Touch) -> Result<(), FaultError> {
    /// How many ticks (10 ms) to wait for another process that was killed to be gone. It is
    /// usually one; but the other process may itself be waiting for something this one holds.
    const PATIENCE: u32 = 100;
    let space = process.space().map_err(|_| FaultError::NotMapped)?;
    let is_init = process::is_init(process);
    let mut waited = 0;
    loop {
        let reserve = reserve_for(Some(process));
        let result = space.fault(address, touch, reserve);
        if result != Err(FaultError::NoMemory) {
            if result.is_ok()
                && let Some(thread) = thread::current()
            {
                thread.faults.fetch_add(1, Ordering::Relaxed);
            }
            return result;
        }
        if reclaim() > 0 || reclaim_dirty() > 0 {
            continue;
        }
        if is_init {
            if waited == 0 {
                warn!("Out of memory: init waits until some is freed");
            }
        } else if waited == PATIENCE || !killed_another(&space) {
            break;
        }
        waited += 1;
        time::wait_for_tick();
    }
    // As Linux words it. Not a second time, if the kernel goes on copying for it.
    if !process.is_ending() {
        warn!(
            "Out of memory: Killed process {} ({}), resident {} kB",
            process.id,
            Foreign(&process.name()),
            space.tables.resident() * FRAME_SIZE / 1024
        );
        /// Less than this (1 MiB) is not the reason.
        const WORTH_TELLING: u64 = 256;
        // It is in nobody's `resident`, so it would be missed.
        if let Some((user, pages)) = quota::largest()
            && pages >= WORTH_TELLING
        {
            warn!(
                "Out of memory: most in pipes has user {user}, up to {} kB",
                pages * FRAME_SIZE / 1024
            );
        }
        process.end(Exit::Signal(SIGKILL));
    }
    Err(FaultError::NoMemory)
}

/// Whether a process other than the one with `space` was killed for want of memory and still
/// has its memory. If not, `space`'s process is the next to go, and others see that.
fn killed_another(space: &Arc<AddressSpace>) -> bool {
    let mut victim = VICTIM.lock();
    if victim.strong_count() > 0 && victim.as_ptr() != Arc::as_ptr(space) {
        return true;
    }
    *victim = Arc::downgrade(space);
    false
}
