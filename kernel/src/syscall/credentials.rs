// SPDX-License-Identifier: GPL-2.0-only

//! Changing who a process is: `setuid`, `setgid`, `setreuid`, `setregid`, `setresuid`,
//! `setresgid`, `setgroups`, and reading it back: `getresuid`, `getresgid`, `getgroups`
//! (`man 7 credentials`, Linux's `kernel/sys.c` and `kernel/groups.c`).
//!
//! A process has three user IDs. The *real* one says who started it, the *effective* one is
//! what permission checks use, and the *saved* one keeps an ID the process may switch back
//! to: a program can drop to a user's effective ID and return later, as long as one of its
//! three IDs still holds the old one. The same goes for groups, plus a list of supplementary
//! groups.
//!
//! Linux lets a process with `CAP_SETUID` (`CAP_SETGID` for groups) set any ID. OchraOS has
//! no capabilities yet: root, an effective user ID of 0, has them all, nobody else has any
//! (as `Credentials::is_root`). Linux's capability rules come to the same result for the
//! usual cases: `setuid(1000)` by root drops everything for good; `seteuid(1000)` keeps 0
//! as the saved ID, so `seteuid(0)` works again.

use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::{SyscallResult, current, current_thread, read_user, write_user};
use crate::errno::{EINVAL, EPERM};
use crate::pressure;
use crate::vfs::Credentials;

/// "Leave this ID as it is", for the calls that take several IDs: `(uid_t) -1`.
const UNCHANGED: u32 = u32::MAX;

/// Most supplementary groups (`NGROUPS_MAX`).
const MAX_GROUPS: u64 = 65536;

/// User or group IDs: the same rules apply to both.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    User,
    Group,
}

/// A process's real, effective and saved IDs of one kind.
#[derive(Clone, Copy)]
struct Ids {
    real: u32,
    effective: u32,
    saved: u32,
}

impl Ids {
    fn of(credentials: &Credentials, kind: Kind) -> Self {
        match kind {
            Kind::User => Self {
                real: credentials.user,
                effective: credentials.effective_user,
                saved: credentials.saved_user,
            },
            Kind::Group => Self {
                real: credentials.group,
                effective: credentials.effective_group,
                saved: credentials.saved_group,
            },
        }
    }

    fn store(self, credentials: &mut Credentials, kind: Kind) {
        match kind {
            Kind::User => {
                credentials.user = self.real;
                credentials.effective_user = self.effective;
                credentials.saved_user = self.saved;
            }
            Kind::Group => {
                credentials.group = self.real;
                credentials.effective_group = self.effective;
                credentials.saved_group = self.saved;
            }
        }
    }

    fn holds(&self, id: u32) -> bool {
        id == self.real || id == self.effective || id == self.saved
    }
}

/// Runs `change` on the caller's IDs of `kind`; `privileged` says whether it may set any ID.
/// Nothing changes if `change` fails.
fn change_ids(
    kind: Kind,
    change: impl FnOnce(Ids, bool) -> Result<Ids, crate::errno::Errno>,
) -> SyscallResult {
    let process = current()?;
    let thread = current_thread()?;
    let mut credentials = thread.credentials.lock();
    let ids = change(Ids::of(&credentials, kind), credentials.is_root())?;
    let effective = Ids::of(&credentials, kind).effective;
    ids.store(&mut credentials, kind);
    drop(credentials);
    if ids.effective != effective {
        // Its memory may hold what only the former user should see. And the parent it wanted
        // to hear of may be of another user now. (Linux's `commit_creds`.)
        process.dumpable.store(false, Ordering::Relaxed);
        process.parent_death_signal.store(0, Ordering::Relaxed);
    }
    Ok(0)
}

/// `setuid(uid)` and `setgid(gid)`: with the privilege, all three IDs; without, only the
/// effective one, and only to the real or saved ID.
fn set_one(kind: Kind, id: u32) -> SyscallResult {
    if id == UNCHANGED {
        return Err(EINVAL);
    }
    change_ids(kind, |ids, privileged| {
        if privileged {
            Ok(Ids {
                real: id,
                effective: id,
                saved: id,
            })
        } else if id == ids.real || id == ids.saved {
            Ok(Ids {
                effective: id,
                ..ids
            })
        } else {
            Err(EPERM)
        }
    })
}

/// `setreuid(ruid, euid)` and `setregid`: without the privilege, the real ID may become the
/// real or effective one, and the effective ID any of the three. The saved ID follows the
/// new effective one when the real ID is set, or the effective one set to anything but the
/// old real ID.
fn set_real_effective(kind: Kind, real: u32, effective: u32) -> SyscallResult {
    change_ids(kind, |ids, privileged| {
        let mut new = ids;
        if real != UNCHANGED {
            if !privileged && real != ids.real && real != ids.effective {
                return Err(EPERM);
            }
            new.real = real;
        }
        if effective != UNCHANGED {
            if !privileged && !ids.holds(effective) {
                return Err(EPERM);
            }
            new.effective = effective;
        }
        if real != UNCHANGED || (effective != UNCHANGED && effective != ids.real) {
            new.saved = new.effective;
        }
        Ok(new)
    })
}

/// `setresuid(ruid, euid, suid)` and `setresgid`: without the privilege, each ID may become
/// any of the three current ones.
fn set_all(kind: Kind, real: u32, effective: u32, saved: u32) -> SyscallResult {
    change_ids(kind, |ids, privileged| {
        let wanted = [real, effective, saved];
        if !privileged && wanted.iter().any(|id| *id != UNCHANGED && !ids.holds(*id)) {
            return Err(EPERM);
        }
        let pick = |id: u32, old: u32| if id == UNCHANGED { old } else { id };
        Ok(Ids {
            real: pick(real, ids.real),
            effective: pick(effective, ids.effective),
            saved: pick(saved, ids.saved),
        })
    })
}

/// `getresuid(ruid, euid, suid)` and `getresgid`: the three IDs, each to its own address.
fn get_all(kind: Kind, addresses: [u64; 3]) -> SyscallResult {
    let ids = Ids::of(&current_thread()?.credentials.lock(), kind);
    for (address, id) in addresses
        .into_iter()
        .zip([ids.real, ids.effective, ids.saved])
    {
        write_user(address, &id.to_le_bytes())?;
    }
    Ok(0)
}

pub fn setuid(uid: u64) -> SyscallResult {
    set_one(Kind::User, uid as u32)
}

pub fn setgid(gid: u64) -> SyscallResult {
    set_one(Kind::Group, gid as u32)
}

pub fn setreuid(ruid: u64, euid: u64) -> SyscallResult {
    set_real_effective(Kind::User, ruid as u32, euid as u32)
}

pub fn setregid(rgid: u64, egid: u64) -> SyscallResult {
    set_real_effective(Kind::Group, rgid as u32, egid as u32)
}

pub fn setresuid(ruid: u64, euid: u64, suid: u64) -> SyscallResult {
    set_all(Kind::User, ruid as u32, euid as u32, suid as u32)
}

pub fn setresgid(rgid: u64, egid: u64, sgid: u64) -> SyscallResult {
    set_all(Kind::Group, rgid as u32, egid as u32, sgid as u32)
}

pub fn getresuid(ruid: u64, euid: u64, suid: u64) -> SyscallResult {
    get_all(Kind::User, [ruid, euid, suid])
}

pub fn getresgid(rgid: u64, egid: u64, sgid: u64) -> SyscallResult {
    get_all(Kind::Group, [rgid, egid, sgid])
}

/// `getgroups(size, list)`: the supplementary groups (sorted, as `setgroups` keeps them);
/// with `size` 0 only how many there are. `EINVAL` if they do not fit.
pub fn getgroups(size: u64, list: u64) -> SyscallResult {
    let size = size as i32;
    if size < 0 {
        return Err(EINVAL);
    }
    let groups = current_thread()?.credentials.lock().groups.clone();
    if size > 0 {
        if groups.len() > size as usize {
            return Err(EINVAL);
        }
        let bytes: Vec<u8> = groups
            .iter()
            .flat_map(|group| group.to_le_bytes())
            .collect();
        write_user(list, &bytes)?;
    }
    Ok(groups.len() as u64)
}

/// `setgroups(size, list)`: replaces the supplementary groups; only with the privilege
/// (checked first, as Linux does), at most `NGROUPS_MAX`. Kept sorted.
pub fn setgroups(size: u64, list: u64) -> SyscallResult {
    let thread = current_thread()?;
    if !thread.credentials.lock().is_root() {
        return Err(EPERM);
    }
    // Linux compares the `int` as unsigned: a negative size is too large.
    let size = u64::from(size as u32);
    if size > MAX_GROUPS {
        return Err(EINVAL);
    }
    pressure::check()?;
    let mut bytes = pressure::buffer(size as usize * 4)?;
    read_user(&mut bytes, list)?;
    let mut groups: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|group| u32::from_le_bytes(*group))
        .collect();
    groups.sort_unstable();
    thread.credentials.lock().groups = groups.into();
    Ok(0)
}
