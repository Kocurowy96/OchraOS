// SPDX-License-Identifier: GPL-2.0-only

//! Syscalls that describe files (`stat` in its many forms, `statx`) and filesystems
//! (`statfs`).

use super::paths::{
    AT_EMPTY_PATH, AT_FDCWD, AT_NO_AUTOMOUNT, AT_SYMLINK_NOFOLLOW, lookup, read_path,
};
use super::{SyscallResult, current, write_user};
use crate::errno::{EBADF, EINVAL, Errno};
use crate::file::major_minor;
use crate::vfs::{self, BLOCK_SIZE, Metadata, Path};

/// `stat(pathname, statbuf)`.
pub fn stat(path: u64, buffer: u64) -> SyscallResult {
    newfstatat(AT_FDCWD, path, buffer, 0)
}

/// `lstat(pathname, statbuf)`: a link itself, not what it points to.
pub fn lstat(path: u64, buffer: u64) -> SyscallResult {
    newfstatat(AT_FDCWD, path, buffer, AT_SYMLINK_NOFOLLOW)
}

/// `fstat(fd, statbuf)`.
pub fn fstat(fd: u64, buffer: u64) -> SyscallResult {
    let file = current()?.files.lock().file_or_place(fd)?;
    write_user(buffer, &file.file.stat().to_stat())?;
    Ok(0)
}

/// `newfstatat(dirfd, pathname, statbuf, flags)`; with `AT_EMPTY_PATH` and an empty path,
/// `dirfd` itself (as `fstat`).
pub fn newfstatat(dirfd: i32, path: u64, buffer: u64, at_flags: u64) -> SyscallResult {
    if at_flags & !(AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT | AT_EMPTY_PATH) != 0 {
        return Err(EINVAL);
    }
    let (_, metadata) = describe(dirfd, path, at_flags)?;
    write_user(buffer, &metadata.to_stat())?;
    Ok(0)
}

/// The file that `path` names from `dirfd`, or with `AT_EMPTY_PATH` and an empty (or NULL)
/// path, `dirfd` itself; and its metadata. Nothing here is mounted on demand, so
/// `AT_NO_AUTOMOUNT` makes no difference.
fn describe(dirfd: i32, path: u64, at_flags: u64) -> Result<(Path, Metadata), Errno> {
    let may_be_empty = at_flags & AT_EMPTY_PATH != 0;
    if !(may_be_empty && path == 0) {
        let path = read_path(path)?;
        if !(may_be_empty && path.is_empty()) {
            let found = lookup(dirfd, &path, at_flags & AT_SYMLINK_NOFOLLOW == 0)?;
            let metadata = found.metadata();
            return Ok((found, metadata));
        }
    }
    if dirfd == AT_FDCWD {
        let found = current()?.cwd.lock().clone();
        let metadata = found.metadata();
        return Ok((found, metadata));
    }
    let fd = u64::try_from(dirfd).map_err(|_| EBADF)?;
    let file = current()?.files.lock().file_or_place(fd)?;
    Ok((vfs::place_of(file.file.as_ref()), file.file.stat()))
}

/// `statx(dirfd, pathname, flags, mask, statxbuf)`: `stat` with more fields, each of which
/// the caller asks for in `mask`, and is told which it got.
pub fn statx(dirfd: i32, path: u64, at_flags: u64, mask: u64, buffer: u64) -> SyscallResult {
    /// How fresh the answer must be on a network filesystem; both at once make no sense.
    const AT_STATX_SYNC_TYPE: u64 = 0x6000;
    const KNOWN: u64 = AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT | AT_EMPTY_PATH | AT_STATX_SYNC_TYPE;
    /// Reserved for a longer structure.
    const STATX_RESERVED: u32 = 0x8000_0000;
    let mask = mask as u32;
    if at_flags & !KNOWN != 0
        || at_flags & AT_STATX_SYNC_TYPE == AT_STATX_SYNC_TYPE
        || mask & STATX_RESERVED != 0
    {
        return Err(EINVAL);
    }
    let (path, metadata) = describe(dirfd, path, at_flags)?;
    write_user(buffer, &statx_bytes(&path, &metadata, mask))?;
    Ok(0)
}

/// Encodes `struct statx` (`include/uapi/linux/stat.h`).
fn statx_bytes(path: &Path, metadata: &Metadata, mask: u32) -> [u8; 256] {
    /// Everything that `stat` has too: always there, asked for or not.
    const STATX_BASIC_STATS: u32 = 0x7ff;
    const STATX_BTIME: u32 = 0x800;
    const STATX_MNT_ID: u32 = 0x1000;
    const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;

    let mut got = STATX_BASIC_STATS | STATX_MNT_ID;
    let created = metadata.created.filter(|_| mask & STATX_BTIME != 0);
    if created.is_some() {
        got |= STATX_BTIME;
    }
    let attributes = if path.is_mount_root() {
        STATX_ATTR_MOUNT_ROOT
    } else {
        0
    };
    let mut bytes = [0; 256];
    let mut put = |offset: usize, value: &[u8]| {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    };
    put(0, &got.to_le_bytes());
    put(4, &BLOCK_SIZE.to_le_bytes());
    put(8, &attributes.to_le_bytes());
    put(16, &metadata.links.to_le_bytes());
    put(20, &metadata.user.to_le_bytes());
    put(24, &metadata.group.to_le_bytes());
    put(28, &(metadata.mode as u16).to_le_bytes());
    put(32, &metadata.inode.to_le_bytes());
    put(40, &metadata.size.to_le_bytes());
    put(48, &metadata.blocks.to_le_bytes());
    // Which attributes this kernel knows about at all.
    put(56, &STATX_ATTR_MOUNT_ROOT.to_le_bytes());
    let times = [
        metadata.accessed,
        created.unwrap_or_default(),
        metadata.changed,
        metadata.modified,
    ];
    for (index, time) in times.iter().enumerate() {
        put(64 + index * 16, &time.seconds.to_le_bytes());
        put(72 + index * 16, &time.nanoseconds.to_le_bytes());
    }
    for (offset, device) in [(128, metadata.rdev), (136, metadata.device)] {
        let (major, minor) = major_minor(device);
        put(offset, &major.to_le_bytes());
        put(offset + 4, &minor.to_le_bytes());
    }
    put(144, &path.mount.id().to_le_bytes());
    bytes
}

/// `statfs(path, buf)`: about the filesystem that `path` is on.
pub fn statfs(path: u64, buffer: u64) -> SyscallResult {
    let path = read_path(path)?;
    let found = lookup(AT_FDCWD, &path, true)?;
    write_user(buffer, &statfs_bytes(&found))?;
    Ok(0)
}

/// `fstatfs(fd, buf)`.
pub fn fstatfs(fd: u64, buffer: u64) -> SyscallResult {
    let file = current()?.files.lock().file_or_place(fd)?;
    let path = vfs::place_of(file.file.as_ref());
    write_user(buffer, &statfs_bytes(&path))?;
    Ok(0)
}

/// Encodes `struct statfs` (`include/uapi/asm-generic/statfs.h`) for the mount `path` is in.
fn statfs_bytes(path: &Path) -> [u8; 120] {
    /// The flags are there at all (older kernels left them out).
    const ST_VALID: u64 = 0x20;
    const ST_RDONLY: u64 = 1;
    /// How access times are kept (`vfs::touch_accessed`).
    const ST_RELATIME: u64 = 0x1000;

    let space = path.mount.space();
    let mut flags = ST_VALID | ST_RELATIME;
    if path.mount.read_only {
        flags |= ST_RDONLY;
    }
    let block_size = u64::from(space.block_size);
    let id = u64::from(space.id[0]) | u64::from(space.id[1]) << 32;
    let mut bytes = [0; 120];
    let fields = [
        space.magic,
        block_size,
        space.blocks,
        space.free_blocks,
        space.available_blocks,
        space.files,
        space.free_files,
        id,
        vfs::NAME_MAX as u64,
        // The unit that blocks are counted in (`f_frsize`).
        block_size,
        flags,
    ];
    for (index, field) in fields.iter().enumerate() {
        bytes[index * 8..index * 8 + 8].copy_from_slice(&field.to_le_bytes());
    }
    bytes
}
