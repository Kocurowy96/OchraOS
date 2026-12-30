// SPDX-License-Identifier: GPL-2.0-only

//! `eventfd` (`man 2 eventfd`): a counter behind a descriptor. A write adds to it, a read takes
//! it all (or one, for a semaphore) and waits while it is 0. Threads and processes tell each
//! other "there is something to do" with it, and unlike a pipe it cannot run full of messages
//! that all say the same.

use alloc::sync::Arc;
use alloc::vec::Vec;

use ochra_frame::sync::IrqMutex;

use crate::errno::{EAGAIN, EINVAL, Errno};
use crate::file::{self, File, events, flags};
use crate::sched::WaitQueue;
use crate::vfs::Metadata;

/// The most that it can hold; the number after this one cannot even be written.
const MAX: u64 = u64::MAX - 1;

pub struct EventFile {
    count: IrqMutex<u64>,
    /// Every read takes only 1.
    semaphore: bool,
    /// Woken by a write.
    readable: WaitQueue,
    /// Woken by a read.
    writable: WaitQueue,
}

impl EventFile {
    pub fn new(count: u64, semaphore: bool) -> Arc<Self> {
        Arc::new(Self {
            count: IrqMutex::new(count),
            semaphore,
            readable: WaitQueue::new(),
            writable: WaitQueue::new(),
        })
    }
}

impl File for EventFile {
    fn read(&self, buffer: &mut [u8], nonblocking: bool) -> Result<usize, Errno> {
        let answer = buffer.first_chunk_mut::<8>().ok_or(EINVAL)?;
        let taken = self.readable.wait_interruptible(|| {
            let mut count = self.count.lock();
            match *count {
                0 => nonblocking.then_some(Err(EAGAIN)),
                all => {
                    let taken = if self.semaphore { 1 } else { all };
                    *count -= taken;
                    Some(Ok(taken))
                }
            }
        })??;
        self.writable.wake_for(events::WRITABLE);
        *answer = taken.to_le_bytes();
        Ok(answer.len())
    }

    fn write(&self, data: &[u8], nonblocking: bool) -> Result<usize, Errno> {
        let added = u64::from_le_bytes(data.try_into().map_err(|_| EINVAL)?);
        if added > MAX {
            return Err(EINVAL);
        }
        self.writable.wait_interruptible(|| {
            let mut count = self.count.lock();
            if added <= MAX - *count {
                *count += added;
                return Some(Ok(()));
            }
            nonblocking.then_some(Err(EAGAIN))
        })??;
        // Even if nothing was added, as Linux does.
        self.readable.wake_for(events::READABLE);
        Ok(data.len())
    }

    fn access_mode(&self) -> u32 {
        flags::O_RDWR
    }

    fn can_poll(&self) -> bool {
        true
    }

    fn poll(&self) -> u32 {
        let count = *self.count.lock();
        let mut ready = 0;
        if count > 0 {
            ready |= events::IN;
        }
        if count < MAX {
            ready |= events::OUT;
        }
        ready
    }

    fn wait_queues<'a>(&'a self, queues: &mut Vec<&'a WaitQueue>) {
        queues.extend([&self.readable, &self.writable]);
    }

    fn seek(&self, _offset: i64, _whence: u32) -> Result<u64, Errno> {
        Ok(0)
    }

    fn stat(&self) -> Metadata {
        file::nameless_metadata()
    }

    fn label(&self) -> Option<&'static str> {
        Some("[eventfd]")
    }
}
