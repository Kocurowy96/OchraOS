// SPDX-License-Identifier: GPL-2.0-only

//! Syscalls about resource limits; see [`crate::limits`].

use alloc::sync::Arc;

use super::{SyscallResult, current, current_thread, read_user, write_user};
use crate::errno::{EPERM, ESRCH, Errno};
use crate::limits::{Limit, Resource};
use crate::process::{self, Process};

/// Reads a `struct rlimit`: two 64-bit numbers.
fn read_limit(address: u64) -> Result<Limit, Errno> {
    let mut bytes = [0; 16];
    read_user(&mut bytes, address)?;
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
    Ok(Limit {
        soft: word(0),
        hard: word(8),
    })
}

fn write_limit(address: u64, limit: Limit) -> Result<(), Errno> {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&limit.soft.to_le_bytes());
    bytes[8..].copy_from_slice(&limit.hard.to_le_bytes());
    write_user(address, &bytes)
}

/// `getrlimit(resource, rlim)`.
pub fn getrlimit(resource: u64, address: u64) -> SyscallResult {
    prlimit64(0, resource, 0, address)
}

/// `setrlimit(resource, rlim)`.
pub fn setrlimit(resource: u64, address: u64) -> SyscallResult {
    let new = read_limit(address)?;
    let process = current()?;
    change(&process, resource, Some(new))?;
    Ok(0)
}

/// `prlimit64(pid, resource, new_limit, old_limit)`: sets a limit of any process of the same
/// user, unless `new_limit` is NULL, and gives the one it had.
pub fn prlimit64(pid: u64, resource: u64, new: u64, old: u64) -> SyscallResult {
    let new = match new {
        0 => None,
        address => Some(read_limit(address)?),
    };
    let caller = current()?;
    let target = match pid as i32 {
        0 => caller.clone(),
        pid => u32::try_from(pid)
            .ok()
            .and_then(process::find)
            .ok_or(ESRCH)?,
    };
    if !Arc::ptr_eq(&caller, &target) {
        let caller = current_thread()?.credentials.lock().clone();
        let target = target.credentials();
        let same_user = [target.user, target.effective_user, target.saved_user]
            .iter()
            .all(|&user| user == caller.user);
        let same_group = [target.group, target.effective_group, target.saved_group]
            .iter()
            .all(|&group| group == caller.group);
        if !caller.is_root() && !(same_user && same_group) {
            return Err(EPERM);
        }
    }
    let before = change(&target, resource as u32 as u64, new)?;
    if old != 0 {
        write_limit(old, before)?;
    }
    Ok(0)
}

/// Sets a limit of `process`, if there is a new one, and returns the old one.
fn change(process: &Process, resource: u64, new: Option<Limit>) -> Result<Limit, Errno> {
    let is_root = current_thread()?.credentials.lock().is_root();
    let mut limits = process.limits.lock();
    let old = limits.get(resource)?;
    if let Some(new) = new {
        limits.set(resource, new, is_root)?;
        if resource == Resource::Descriptors as u64 {
            // Never more than `MAX_DESCRIPTORS`.
            process.files.lock().limit = new.soft as usize;
        }
    }
    Ok(old)
}
