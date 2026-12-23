// SPDX-License-Identifier: GPL-2.0-only

//! Filesystems: the implementations of the VFS's [`Inode`](crate::vfs::Inode).

pub mod erofs;
pub mod ext4;
pub mod procfs;
pub mod root;
pub mod synthetic;
pub mod sysfs;
pub mod tmpfs;

use alloc::sync::Arc;

use crate::block::Node;
use crate::errno::{ENODEV, Errno};
use crate::vfs::{InodeRef, SuperBlock};

/// A filesystem on a block device, ready for the VFS to attach.
pub struct Mounted {
    pub root: InodeRef,
    pub superblock: Arc<dyn SuperBlock>,
    /// Read-only, also when writing was asked for but the filesystem cannot be written.
    pub read_only: bool,
}

/// The types of filesystem a block device can hold, in the order Linux registers them (its
/// ext4 driver serves ext3 and ext2 too).
pub const DISK_FILESYSTEMS: [&str; 4] = ["ext3", "ext2", "ext4", "erofs"];

/// Mounts the filesystem on `node` (named `name` in `/dev`) as `kind`, one of
/// [`DISK_FILESYSTEMS`] (`ENODEV` otherwise), read-only or for writing.
pub fn mount_device(
    node: Arc<Node>,
    name: &str,
    kind: &str,
    read_only: bool,
) -> Result<Mounted, Errno> {
    match kind {
        "ext2" | "ext3" | "ext4" => ext4::mount(node, name, kind, read_only),
        "erofs" => erofs::mount(node, name, read_only),
        _ => Err(ENODEV),
    }
}

/// How often the `writeback` task writes changes to the disks.
const WRITEBACK_INTERVAL_NS: u64 = 5 * crate::time::NANOSECONDS_PER_SECOND;

/// Writes back everything: the filesystems' changes (file pages, inodes freed, superblocks),
/// then every disk's cache (`sync`, and the `writeback` task). Errors are logged where they
/// happen, not returned: there is no one to tell (as Linux's `sync`).
pub fn sync_all() {
    ext4::sync_all();
    let _ = crate::block::sync_all();
}

/// Starts the `writeback` task: every 5 seconds it writes everything back, so changes reach
/// the disks without `sync` too.
pub fn start_writeback_task() {
    fn writeback() -> ! {
        loop {
            let deadline = crate::time::monotonic() + WRITEBACK_INTERVAL_NS;
            // A kernel task gets no signals, so the sleep is never cut short.
            let _ = crate::time::sleep_until(deadline);
            sync_all();
        }
    }
    crate::sched::spawn("writeback", writeback);
}
