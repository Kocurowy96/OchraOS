// SPDX-License-Identifier: GPL-2.0-only

//! Filesystems: the implementations of the VFS's [`Inode`](crate::vfs::Inode).

pub mod ext4;
pub mod procfs;
pub mod root;
pub mod synthetic;
pub mod sysfs;
pub mod tmpfs;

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
