// SPDX-License-Identifier: GPL-2.0-only

//! `pidfd` (`man 2 pidfd_open`): a process as an open file. A number may be somebody else's a
//! moment later; a descriptor means the same process for ever. A program can wait for its end
//! together with other files (`poll`, `epoll`), collect it (`waitid`), and send it signals that
//! never reach another one.
//!
//! The descriptor outlives the process, and a program can have thousands of them. So it must not
//! keep anything that is scarce: not the number, or nobody could start a process any more, and not
//! the process's record either. It keeps an [`Identity`], to find the process again as long as
//! there is one, and a share in its [`Life`].

use alloc::sync::Arc;
use alloc::vec::Vec;

use ochra_frame::sync::IrqMutex;

use crate::errno::{EINVAL, Errno};
use crate::file::{self, File, events, flags};
use crate::process::Process;
use crate::process::number::Identity;
use crate::sched::WaitQueue;
use crate::vfs::Metadata;

/// How far a process has come: the little that is still to be known of it when its record is gone.
pub struct Life {
    stage: IrqMutex<Stage>,
    changed: WaitQueue,
}

/// In this order, and never back.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Running,
    /// All its threads have ended; its parent has not waited for it yet.
    Ended,
    /// Its parent has, or nobody will. The number may be somebody else's now.
    Gone,
}

impl Life {
    pub fn new() -> Self {
        Self {
            stage: IrqMutex::new(Stage::Running),
            changed: WaitQueue::new(),
        }
    }

    /// Nothing happens if it is there already, or further: the parent may be faster than the
    /// process that is just ending.
    pub fn advance(&self, to: Stage) {
        {
            let mut stage = self.stage.lock();
            if *stage >= to {
                return;
            }
            *stage = to;
        }
        self.changed.wake_all();
    }
}

/// What the descriptor stands for.
pub struct ProcessFile {
    process: Identity,
    life: Arc<Life>,
}

impl ProcessFile {
    pub fn new(process: &Process) -> Arc<Self> {
        Arc::new(Self {
            process: process.identity(),
            life: process.life.clone(),
        })
    }
}

impl File for ProcessFile {
    // There is nothing to read or write. Linux says so with `EINVAL`, not `EBADF`: the
    // descriptor is open for both.
    fn read(&self, _buffer: &mut [u8], _nonblocking: bool) -> Result<usize, Errno> {
        Err(EINVAL)
    }

    fn write(&self, _data: &[u8], _nonblocking: bool) -> Result<usize, Errno> {
        Err(EINVAL)
    }

    fn access_mode(&self) -> u32 {
        flags::O_RDWR
    }

    fn can_poll(&self) -> bool {
        true
    }

    /// "Readable" once it has ended, so that `waitid` does not wait; "hung up" when there is
    /// nobody to wait for any more.
    fn poll(&self) -> u32 {
        match *self.life.stage.lock() {
            Stage::Running => 0,
            Stage::Ended => events::READABLE,
            Stage::Gone => events::READABLE | events::HUP,
        }
    }

    fn wait_queues<'a>(&'a self, queues: &mut Vec<&'a WaitQueue>) {
        queues.push(&self.life.changed);
    }

    fn stat(&self) -> Metadata {
        file::nameless_metadata()
    }

    fn process(&self) -> Option<Identity> {
        Some(self.process)
    }

    fn label(&self) -> Option<&'static str> {
        Some("[pidfd]")
    }
}
