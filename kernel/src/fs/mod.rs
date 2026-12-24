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
use crate::vfs::{BLOCK_SIZE, InodeRef, Space, SuperBlock};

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

/// What `statfs` reports about a filesystem of type `kind` that lives in memory.
pub fn memory_space(kind: &str) -> Space {
    let magic = match kind {
        "tmpfs" => 0x0102_1994,
        "proc" => 0x9fa0,
        "sysfs" => 0x6265_6572,
        "devpts" => 0x1cd1,
        "pipefs" => 0x5049_5045,
        _ => 0,
    };
    let mut space = Space {
        magic,
        block_size: BLOCK_SIZE,
        ..Space::default()
    };
    if kind == "tmpfs" {
        // Linux gives every tmpfs a limit, by default half of the memory. Ours have none yet:
        // each may take what there is.
        space.blocks = ochra_frame::mm::frames::stats().total;
        space.free_blocks = crate::pressure::available();
        space.available_blocks = space.free_blocks;
    }
    space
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
