// SPDX-License-Identifier: GPL-2.0-only

//! `mount` and `umount2` (`man 2 mount`, `man 2 umount`): attaching a filesystem at a
//! directory, and taking it away again.
//!
//! What can be mounted: ext2, ext3, ext4 and EROFS from a block device (for writing only on
//! a disk that may be written, `docs/security.md`: elsewhere a mount without `MS_RDONLY` is
//! `EACCES`, after which `mount(8)` retries read-only, as on Linux), and new instances of
//! tmpfs, procfs and sysfs. Remounting, bind mounts, moving mounts and mount propagation are
//! not there yet (`EINVAL`, `docs/decisions.md`).

use alloc::string::String;

use super::paths::{AT_FDCWD, credentials, lookup, read_path};
use super::{SyscallResult, read_string};
use crate::errno::{EFAULT, EINVAL, ENODEV, ENOTBLK, ENXIO, EPERM, Errno};
use crate::fs::{self, ext4, procfs, sysfs, tmpfs};
use crate::pressure;
use crate::vfs::{self, NewMount, Unmount, mode};

/// `mount` flags (`include/uapi/linux/mount.h`).
const MS_RDONLY: u64 = 1;
const MS_REMOUNT: u64 = 32;
const MS_BIND: u64 = 4096;
const MS_MOVE: u64 = 8192;
const MS_UNBINDABLE: u64 = 1 << 17;
const MS_PRIVATE: u64 = 1 << 18;
const MS_SLAVE: u64 = 1 << 19;
const MS_SHARED: u64 = 1 << 20;
const MS_NOUSER: u64 = 1 << 31;
/// Old programs put this "magic" in the top 16 bits; Linux ignores it.
const MS_MGC_VAL: u64 = 0xc0ed_0000;
const MS_MGC_MASK: u64 = 0xffff_0000;

/// `umount2` flags.
const MNT_FORCE: u64 = 1;
const MNT_DETACH: u64 = 2;
const MNT_EXPIRE: u64 = 4;
const UMOUNT_NOFOLLOW: u64 = 8;

/// The longest string argument, as Linux's `copy_mount_string` (a page).
const MAX_STRING: usize = 4095;

/// Reads a string argument that may be NULL.
fn optional_string(address: u64) -> Result<Option<String>, Errno> {
    if address == 0 {
        return Ok(None);
    }
    let bytes = read_string(address, MAX_STRING).map_err(|error| error.unwrap_or(EINVAL))?;
    String::from_utf8(bytes).map(Some).map_err(|_| EINVAL)
}

/// `mount(source, target, filesystemtype, mountflags, data)`.
///
/// The order of the checks is Linux's: the strings are copied (`EFAULT`), the target is
/// looked up (`ENOENT`…), then the caller must be root (`EPERM`), then the type must exist
/// (`ENODEV`), then the source is checked.
pub fn mount(source: u64, target: u64, kind: u64, flags: u64, data: u64) -> SyscallResult {
    pressure::check()?;
    let kind = optional_string(kind)?;
    let source = optional_string(source)?;
    let data = optional_string(data)?;
    if target == 0 {
        return Err(EFAULT);
    }
    let at = lookup(AT_FDCWD, &read_path(target)?, true)?;
    let mut flags = flags;
    if flags & MS_MGC_MASK == MS_MGC_VAL {
        flags &= !MS_MGC_MASK;
    }
    if flags & MS_NOUSER != 0 {
        return Err(EINVAL);
    }
    if !credentials()?.is_root() {
        return Err(EPERM);
    }
    let unsupported = MS_REMOUNT | MS_BIND | MS_MOVE | MS_SHARED | MS_PRIVATE | MS_SLAVE;
    if flags & (unsupported | MS_UNBINDABLE) != 0 {
        log::info!("mount: remounting, bind mounts and propagation are not supported yet");
        return Err(EINVAL);
    }
    let read_only = flags & MS_RDONLY != 0;
    let data = data.unwrap_or_default();
    let new = match kind.as_deref().ok_or(EINVAL)? {
        "ext2" => mount_disk("ext2", source, read_only, &data)?,
        "ext3" => mount_disk("ext3", source, read_only, &data)?,
        "ext4" => mount_disk("ext4", source, read_only, &data)?,
        "erofs" => mount_disk("erofs", source, read_only, &data)?,
        "tmpfs" => NewMount {
            read_only,
            source: source.unwrap_or_default(),
            ..NewMount::memory(tmpfs::new(tmpfs_mode(&data)?), "tmpfs")
        },
        "proc" => memory_mount(procfs::root(), "proc", source, read_only, &data)?,
        "sysfs" => memory_mount(sysfs::root(), "sysfs", source, read_only, &data)?,
        _ => return Err(ENODEV),
    };
    vfs::mount(&at, new)?;
    Ok(0)
}

/// A filesystem of type `kind` on the block device at the path `source`.
fn mount_disk(
    kind: &'static str,
    source: Option<String>,
    read_only: bool,
    data: &str,
) -> Result<NewMount, Errno> {
    // Linux's ext4 and EROFS refuse options they do not know; OchraOS knows none yet.
    if !data.is_empty() {
        return Err(EINVAL);
    }
    let source = source.ok_or(EINVAL)?;
    let device = lookup(AT_FDCWD, &source, true)?.metadata();
    if device.file_type() != mode::BLOCK_DEVICE {
        return Err(ENOTBLK);
    }
    let (major, minor) = crate::file::major_minor(device.rdev);
    let node = crate::block::find_number(major as u32, minor as u32).ok_or(ENXIO)?;
    let name = String::from(node.device.name());
    let mounted = fs::mount_device(node, &name, kind, read_only)?;
    Ok(NewMount {
        root: mounted.root,
        kind,
        source,
        read_only: mounted.read_only,
        superblock: Some(mounted.superblock),
    })
}

/// procfs or sysfs: the one tree there is, mounted again. They take no options yet.
fn memory_mount(
    root: crate::vfs::InodeRef,
    kind: &'static str,
    source: Option<String>,
    read_only: bool,
    data: &str,
) -> Result<NewMount, Errno> {
    if !data.is_empty() {
        return Err(EINVAL);
    }
    Ok(NewMount {
        read_only,
        source: source.unwrap_or_default(),
        ..NewMount::memory(root, kind)
    })
}

/// The permissions of a new tmpfs's root: `mode=` (octal), else 1777 as Linux's. Size
/// limits (`size=`, `nr_inodes=`) are accepted but not enforced yet; other options are
/// `EINVAL`, as Linux answers an unknown one.
fn tmpfs_mode(data: &str) -> Result<u32, Errno> {
    let mut permissions = 0o1777;
    for option in data.split(',').filter(|option| !option.is_empty()) {
        if let Some(value) = option.strip_prefix("mode=") {
            permissions = u32::from_str_radix(value, 8).map_err(|_| EINVAL)? & mode::CHANGEABLE;
        } else if !(option.starts_with("size=") || option.starts_with("nr_inodes=")) {
            return Err(EINVAL);
        }
    }
    Ok(permissions)
}

/// `umount2(target, flags)`.
pub fn umount2(target: u64, flags: u64) -> SyscallResult {
    if flags & !(MNT_FORCE | MNT_DETACH | MNT_EXPIRE | UMOUNT_NOFOLLOW) != 0 {
        return Err(EINVAL);
    }
    let follow = flags & UMOUNT_NOFOLLOW == 0;
    let found = lookup(AT_FDCWD, &read_path(target)?, follow)?;
    if !credentials()?.is_root() {
        return Err(EPERM);
    }
    if flags & MNT_EXPIRE != 0 && flags & MNT_FORCE != 0 {
        return Err(EINVAL);
    }
    // `MNT_FORCE` only matters to network filesystems: here it unmounts as usual.
    let how = Unmount {
        detach: flags & MNT_DETACH != 0,
        expire: flags & MNT_EXPIRE != 0,
    };
    vfs::unmount(&found, how)?;
    // The last user of the mount: once it goes, an ext4 volume nobody else uses is marked
    // clean on the disk before `umount2` returns.
    drop(found);
    ext4::finish_closed();
    Ok(0)
}
