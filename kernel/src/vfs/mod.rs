// SPDX-License-Identifier: GPL-2.0-only

//! The virtual filesystem: one interface over every filesystem, as `docs/vfs.md` describes.
//!
//! - [`Inode`] (`inode`): a file, directory, link or device node of some filesystem;
//! - [`PageCache`] (`page_cache`): the cached pages of a regular file's contents, and what
//!   goes when memory is short (`evict`);
//! - dentries, mounts and [`Path`] (`path`): names, mounts, and looking paths up;
//! - [`may_access`] (`permission`): the one place that decides about access;
//! - [`VfsFile`] (`file`): an open file or directory.
//!
//! At boot (`init`) a tmpfs becomes the root, the initramfs is unpacked into it, and tmpfs
//! instances are mounted at `/dev` (with the device nodes) and `/tmp`.

mod evict;
mod file;
mod inode;
mod page_cache;
mod path;
mod permission;
mod unnamed;

use alloc::sync::Arc;

pub use evict::{evict, evict_mapped, evictable};
pub use file::{DeviceNode, SEEK_CUR, SEEK_SET, VfsFile, touch_accessed, truncate};
pub use inode::{BLOCK_SIZE, DirectoryEntry, Inode, Metadata, NewNode, Timestamp};
pub use page_cache::{
    Backing, DenyWrite, Page, PageCache, PageError, Purpose, WriteAccess, stats as cache_stats,
    too_much_dirty,
};
pub use path::{
    MountInfo, NAME_MAX, NewMount, PATH_MAX, Parent, Path, Rename, Space, SuperBlock, Unmount,
    Walk, mount, mounts, rename, replace_root, root, unmount,
};
pub use permission::{Access, Credentials, may_access, may_delete, may_own};
pub use unnamed::place_of;

use crate::fs::tmpfs;

/// File type bits of `st_mode` (`include/uapi/linux/stat.h`).
pub mod mode {
    pub const TYPE: u32 = 0o170_000;
    pub const SYMLINK: u32 = 0o120_000;
    pub const REGULAR: u32 = 0o100_000;
    pub const BLOCK_DEVICE: u32 = 0o060_000;
    pub const DIRECTORY: u32 = 0o040_000;
    pub const CHARACTER_DEVICE: u32 = 0o020_000;
    pub const FIFO: u32 = 0o010_000;
    pub const SOCKET: u32 = 0o140_000;
    pub const SET_UID: u32 = 0o4000;
    pub const SET_GID: u32 = 0o2000;
    /// The sticky bit: in a directory, only owners may delete entries.
    pub const STICKY: u32 = 0o1000;
    /// Permission bits and the three above: what `chmod` may change.
    pub const CHANGEABLE: u32 = 0o7777;
}

/// The device numbers (`st_dev`) of the in-memory filesystems: the "unnamed" major 0, as
/// Linux gives tmpfs and similar, with a minor number per instance.
pub fn anonymous_device() -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Mounts the root tmpfs, unpacks `initramfs` (if one was loaded) into it, then mounts
/// `/dev` (with the device nodes) and `/tmp`. Call once at boot, before any process starts.
pub fn init(initramfs: Option<&'static [u8]>) {
    path::set_root(tmpfs::new(0o755), "tmpfs");
    match initramfs.map(|archive| (archive, crate::initramfs::unpack(archive, &root()))) {
        Some((archive, Ok(count))) => log::info!(
            "vfs: root is a tmpfs, {count} initramfs entries ({} KiB) unpacked into it",
            archive.len() / 1024
        ),
        Some((_, Err(error))) => {
            log::error!("vfs: unpacking the initramfs failed (errno {error})")
        }
        None => log::info!("vfs: root is an empty tmpfs (no initramfs)"),
    }
    let credentials = Credentials::root();
    let mount_at = |path: &str, inode: InodeRef, kind: &'static str| {
        let at = match root().walk(path, Walk::Follow, &credentials) {
            Ok(at) => at,
            Err(_) => {
                let parent = root()
                    .walk_parent(path, &credentials)
                    .expect("mount points are below existing directories");
                parent
                    .directory
                    .create(&parent.name, NewNode::Directory, 0o755, &credentials)
                    .expect("the root tmpfs takes new directories")
            }
        };
        mount(&at, NewMount::memory(inode, kind)).expect("filesystems mount on directories");
    };
    mount_at("dev", tmpfs::new(0o755), "tmpfs");
    let dev = root()
        .walk("dev", Walk::Follow, &credentials)
        .expect("/dev was just mounted");
    crate::file::create_device_nodes(&dev);
    mount_at("dev/pts", crate::tty::devpts_root(), "devpts");
    mount_at("tmp", tmpfs::new(0o1777), "tmpfs");
    // `/init` does not mount these itself yet (`mount(2)` exists since P4a), so the kernel
    // does (docs/decisions.md).
    mount_at("proc", crate::fs::procfs::root(), "proc");
    mount_at("sys", crate::fs::sysfs::root(), "sysfs");
}

/// Whether `path` is a file root could run (Linux's `init_eaccess`, which decides whether
/// the initramfs's `/init` starts, or the root disk is mounted instead).
pub fn is_executable(path: &str) -> bool {
    let credentials = Credentials::root();
    root()
        .walk(path, Walk::Follow, &credentials)
        .is_ok_and(|found| {
            let metadata = found.metadata();
            metadata.is_regular()
                && found
                    .may_access(&metadata, &credentials, Access::EXECUTE)
                    .is_ok()
        })
}

/// The `/dev` directory (mounted by [`init`]).
pub fn dev() -> Path {
    root()
        .walk("dev", Walk::Follow, &Credentials::root())
        .expect("/dev is mounted at boot")
}

/// An inode behind an `Arc`.
pub type InodeRef = Arc<dyn Inode>;
