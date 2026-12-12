// SPDX-License-Identifier: GPL-2.0-only

//! Block device files: `/dev/nvme0n1`, `/dev/nvme0n1p1`… read and written at any byte offset
//! through the disk's cache, as on Linux without `O_DIRECT` (`block/fops.c`).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;

use super::Node;
use crate::errno::{EACCES, EINVAL, ENOSPC, ENXIO, EPERM, Errno};
use crate::file::{self, File};
use crate::sched::Mutex;
use crate::syscall::write_user;
use crate::vfs::{Credentials, Metadata, NewNode, Path, mode};

/// Block device `ioctl`s (`include/uapi/linux/fs.h`).
const BLKROGET: u64 = 0x125e;
const BLKGETSIZE: u64 = 0x1260;
const BLKFLSBUF: u64 = 0x1261;
const BLKSSZGET: u64 = 0x1268;
const BLKPBSZGET: u64 = 0x127b;
const BLKGETSIZE64: u64 = 0x8008_1272;

/// `lseek`'s `whence`.
const SEEK_SET: u32 = 0;
const SEEK_CUR: u32 = 1;
const SEEK_END: u32 = 2;
const SEEK_DATA: u32 = 3;
const SEEK_HOLE: u32 = 4;

/// An opened block device, with its own position.
pub struct BlockFile {
    node: Arc<Node>,
    access_mode: u32,
    position: Mutex<u64>,
}

/// The block device with this device number, opened; `ENXIO` if there is none.
pub fn open(rdev: u64, access_mode: u32) -> Result<Arc<dyn File>, Errno> {
    let (major, minor) = file::major_minor(rdev);
    let node = super::find_number(major as u32, minor as u32).ok_or(ENXIO)?;
    Ok(Arc::new(BlockFile {
        node,
        access_mode,
        position: Mutex::new(0),
    }))
}

/// Creates a node in `dev` for every disk and partition: root's, `rw-rw----` (Linux gives
/// them to the group `disk`, which OchraOS has no use for yet).
pub fn create_device_nodes(dev: &Path) {
    let credentials = Credentials::root();
    for node in super::nodes() {
        let rdev = file::device(u64::from(node.major), u64::from(node.minor));
        if let Err(error) = dev.create(
            node.device.name(),
            NewNode::BlockDevice(rdev),
            0o660,
            &credentials,
        ) {
            log::error!("cannot create /dev/{} (errno {error})", node.device.name());
        }
    }
}

/// `/proc/partitions`: every disk and partition, its numbers and size in KiB, as Linux
/// prints it (`block/genhd.c`).
pub fn partitions() -> String {
    let mut text = String::from("major minor  #blocks  name\n\n");
    for node in super::nodes() {
        text += &format!(
            "{:4}  {:7} {:10} {}\n",
            node.major,
            node.minor,
            node.device.size() / 1024,
            node.device.name()
        );
    }
    text
}

impl BlockFile {
    fn size(&self) -> u64 {
        self.node.device.size()
    }

    fn read_from(&self, buffer: &mut [u8], offset: u64) -> Result<usize, Errno> {
        let size = self.size();
        if offset >= size || buffer.is_empty() {
            return Ok(0);
        }
        let count = buffer.len().min((size - offset) as usize);
        self.node
            .cache
            .read(self.node.start + offset, &mut buffer[..count])?;
        Ok(count)
    }

    /// As Linux's `blkdev_write_iter`: `EPERM` on a read-only device, nothing written for
    /// nothing to write, `ENOSPC` at or past the end, and a write that reaches the end is
    /// cut there.
    fn write_to(&self, data: &[u8], offset: u64) -> Result<usize, Errno> {
        if !self.node.device.writable() {
            return Err(EPERM);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let size = self.size();
        if offset >= size {
            return Err(ENOSPC);
        }
        let count = data.len().min((size - offset) as usize);
        self.node
            .cache
            .write(self.node.start + offset, &data[..count])?;
        Ok(count)
    }
}

impl File for BlockFile {
    fn read(&self, buffer: &mut [u8], _nonblocking: bool) -> Result<usize, Errno> {
        let mut position = self.position.lock();
        let count = self.read_from(buffer, *position)?;
        *position += count as u64;
        Ok(count)
    }

    fn write(&self, data: &[u8], _nonblocking: bool) -> Result<usize, Errno> {
        let mut position = self.position.lock();
        let count = self.write_to(data, *position)?;
        *position += count as u64;
        Ok(count)
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> Result<usize, Errno> {
        self.read_from(buffer, offset)
    }

    fn write_at(&self, data: &[u8], offset: u64) -> Result<usize, Errno> {
        self.write_to(data, offset)
    }

    fn access_mode(&self) -> u32 {
        self.access_mode
    }

    fn stat(&self) -> Metadata {
        let rdev = file::device(u64::from(self.node.major), u64::from(self.node.minor));
        file::anonymous_metadata(mode::BLOCK_DEVICE | 0o660, rdev, 0, 0)
    }

    /// As Linux's `blkdev_llseek`: the position stays between 0 and the device's size; the
    /// whole device is data, with the only "hole" at its end.
    fn seek(&self, offset: i64, whence: u32) -> Result<u64, Errno> {
        let size = self.size();
        let mut position = self.position.lock();
        let new = match whence {
            SEEK_SET => u64::try_from(offset).ok(),
            SEEK_CUR => position.checked_add_signed(offset),
            SEEK_END => size.checked_add_signed(offset),
            SEEK_DATA | SEEK_HOLE => {
                let offset = u64::try_from(offset).map_err(|_| ENXIO)?;
                if offset >= size {
                    return Err(ENXIO);
                }
                Some(if whence == SEEK_DATA { offset } else { size })
            }
            _ => return Err(EINVAL),
        };
        let new = new.filter(|new| *new <= size).ok_or(EINVAL)?;
        *position = new;
        Ok(new)
    }

    fn ioctl(&self, request: u64, argument: u64) -> Result<u64, Errno> {
        let device = &self.node.device;
        match request {
            BLKGETSIZE64 => write_user(argument, &device.size().to_le_bytes())?,
            BLKGETSIZE => write_user(argument, &(device.size() / 512).to_le_bytes())?,
            BLKSSZGET => write_user(argument, &(device.block_size() as i32).to_le_bytes())?,
            // NVMe can report a larger physical block, which OchraOS does not read yet.
            BLKPBSZGET => write_user(argument, &device.block_size().to_le_bytes())?,
            BLKROGET => write_user(argument, &i32::from(!device.writable()).to_le_bytes())?,
            BLKFLSBUF => {
                // Linux asks for CAP_SYS_ADMIN: root, here.
                let root = crate::process::current()
                    .is_none_or(|process| process.credentials.lock().is_root());
                if !root {
                    return Err(EACCES);
                }
                self.node.cache.drop_pages()?;
            }
            _ => return Err(crate::errno::ENOTTY),
        }
        Ok(0)
    }

    /// `fsync` and `fdatasync`: everything written through the cache goes to the disk.
    fn sync(&self) -> Result<(), Errno> {
        self.node.cache.write_back()
    }
}
