// SPDX-License-Identifier: GPL-2.0-only

//! Memory syscalls; the work is done by `crate::memory`.

use ochra_frame::mm::FRAME_SIZE;

use super::{SyscallResult, current};
use crate::errno::EINVAL;
use crate::pressure;

/// `brk(addr)`: returns the new program break, or the old one if it could not move.
pub fn brk(address: u64) -> SyscallResult {
    let space = current()?.space()?;
    let result = space.memory.lock().brk(&space.tables, address);
    Ok(result)
}

/// `mmap(addr, length, prot, flags, fd, offset)`.
pub fn mmap(
    address: u64,
    length: u64,
    protection: u64,
    flags: u64,
    fd: u64,
    offset: u64,
) -> SyscallResult {
    const ANONYMOUS: u64 = 0x20;
    if !offset.is_multiple_of(FRAME_SIZE) {
        return Err(EINVAL);
    }
    let process = current()?;
    let file = if flags & ANONYMOUS == 0 {
        // The descriptor is an `int`: the rest of the register means nothing.
        let fd = u64::from(fd as u32);
        Some(process.files.lock().get(fd)?.file.clone())
    } else {
        None
    };
    pressure::check()?;
    process
        .space()?
        .mmap(address, length, protection, flags, file.as_ref(), offset)
}

pub fn munmap(address: u64, length: u64) -> SyscallResult {
    let space = current()?.space()?;
    let result = space.memory.lock().munmap(&space.tables, address, length);
    result.map(|()| 0)
}

pub fn mprotect(address: u64, length: u64, protection: u64) -> SyscallResult {
    let space = current()?.space()?;
    let result = space
        .memory
        .lock()
        .mprotect(&space.tables, address, length, protection);
    result.map(|()| 0)
}

/// `mremap(old_address, old_size, new_size, flags, new_address)`.
pub fn mremap(old: u64, old_length: u64, new_length: u64, flags: u64, new: u64) -> SyscallResult {
    pressure::check()?;
    current()?
        .space()?
        .mremap(old, old_length, new_length, flags, new)
}

/// `msync(addr, length, flags)`.
pub fn msync(address: u64, length: u64, flags: u64) -> SyscallResult {
    current()?.space()?.msync(address, length, flags)?;
    Ok(0)
}

/// `madvise(addr, length, advice)`.
pub fn madvise(address: u64, length: u64, advice: u64) -> SyscallResult {
    current()?.space()?.madvise(address, length, advice)?;
    Ok(0)
}
