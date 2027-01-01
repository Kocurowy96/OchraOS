// SPDX-License-Identifier: GPL-2.0-only

//! Pipes (`man 7 pipe`) and FIFOs (`man 7 fifo`): bytes written to one end come out of the
//! other, in order.
//!
//! A pipe has no name; a FIFO is a pipe that programs find through a node in a filesystem.
//! The node stores nothing: whoever has the FIFO open shares one [`Pipe`], found by the
//! node's device and inode number, which goes with the last of them.
//!
//! Opening a FIFO waits for the other side: a reader until there is a writer, a writer until
//! there is a reader. Reading and writing work the same for both kinds.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::{self, Frame};
use ochra_frame::sync::IrqMutex;

use crate::errno::{
    EAGAIN, EBADF, EBUSY, EINVAL, ENFILE, ENOMEM, ENOTTY, ENXIO, EPERM, EPIPE, Errno,
};
use crate::file::{File, anonymous_metadata, events, flags, nameless_number};
use crate::quota::{self, Kept, Limit, Share};
use crate::sched::WaitQueue;
use crate::syscall::write_user;
use crate::thread;
use crate::vfs::{Metadata, Path, Timestamp, mode};

const PAGE: usize = FRAME_SIZE as usize;
/// How much a pipe holds at first: Linux's default, 16 pages.
const DEFAULT_CAPACITY: usize = 16 * PAGE;
/// How much a new one holds if its user has too much in pipes already ([`Limit::Soft`]), as on
/// Linux. With a single page a writer and a reader would hardly ever run at the same time.
const SMALL_CAPACITY: usize = 2 * PAGE;
/// How much a program that is not root may make it hold (`/proc/sys/fs/pipe-max-size`).
const MAX_CAPACITY: usize = 1024 * 1024;
/// Writes up to this size are atomic: never mixed with other writers' bytes (POSIX).
const PIPE_BUF: usize = 4096;

/// The device number (`st_dev`) of the internal filesystem of pipes, as Linux's pipefs.
pub const PIPE_DEVICE: u64 = 0x0d;

pub struct Pipe {
    state: IrqMutex<PipeState>,
    /// Readers wait here for data (or for the last writer to go).
    readable: WaitQueue,
    /// Writers wait here for room (or for the last reader to go).
    writable: WaitQueue,
    /// Those who open a FIFO wait here for the other side.
    opened: WaitQueue,
    created: Timestamp,
    /// One number per pipe, as Linux's pipefs gives each its own inode.
    inode: u64,
    /// Whose it is (`fstat`): that of the process that made it.
    owner: (u32, u32),
}

struct PipeState {
    buffer: PipeBuffer,
    capacity: usize,
    /// What it counts for the user who made it: as much as it can hold, full or not.
    share: Share,
    /// How many have it open for reading, and for writing.
    readers: usize,
    writers: usize,
    /// How many ever had. Whoever waits for the other side looks at these: it may have come
    /// and gone again before the one who waits runs.
    readers_ever: u64,
    writers_ever: u64,
}

impl PipeState {
    /// Whether there is room for every write that must go in whole.
    fn takes_small_write(&self) -> bool {
        self.capacity - self.buffer.length >= PIPE_BUF
    }
}

/// The bytes in a pipe, in frames of their own rather than on the kernel heap: with many full
/// pipes they are a lot of memory, which a program must not take from the kernel's reserve.
#[derive(Default)]
struct PipeBuffer {
    pages: VecDeque<Frame>,
    /// Where the first byte is in the first page.
    start: usize,
    length: usize,
}

impl PipeBuffer {
    /// Adds as much of `data` as there is memory for, and returns how much.
    fn push(&mut self, data: &[u8]) -> usize {
        let mut done = 0;
        while done < data.len() {
            let end = self.start + self.length;
            let (page, within) = (end / PAGE, end % PAGE);
            if page == self.pages.len() {
                match frames::allocate() {
                    Some(frame) => self.pages.push_back(frame),
                    None => break,
                }
            }
            let count = (PAGE - within).min(data.len() - done);
            self.pages[page].write_bytes(within, &data[done..done + count]);
            self.length += count;
            done += count;
        }
        done
    }

    /// Takes as many bytes as `buffer` has room for (or as there are), and returns how many.
    fn pop(&mut self, buffer: &mut [u8]) -> usize {
        let total = buffer.len().min(self.length);
        let mut done = 0;
        while done < total {
            let count = (PAGE - self.start).min(total - done);
            self.pages[0].read_bytes(self.start, &mut buffer[done..done + count]);
            self.start += count;
            self.length -= count;
            done += count;
            if self.start == PAGE {
                self.pages.pop_front();
                self.start = 0;
            }
        }
        if self.length == 0 {
            // An empty pipe needs no memory.
            self.pages.clear();
            self.start = 0;
        }
        done
    }

    /// Whether `count` bytes (at most a page) can be added; gets the memory for them.
    fn make_room(&mut self, count: usize) -> bool {
        let needed = (self.start + self.length + count).div_ceil(PAGE);
        if needed > self.pages.len() {
            match frames::allocate() {
                Some(frame) => self.pages.push_back(frame),
                None => return false,
            }
        }
        true
    }
}

/// The most pages that `capacity` bytes take: they may begin in the middle of the first one.
fn pages_for(capacity: usize) -> u64 {
    (capacity / PAGE + 1) as u64
}

impl Pipe {
    /// `ENFILE` if its user has too much in pipes for even a small one.
    fn new() -> Result<Arc<Self>, Errno> {
        let credentials = thread::credentials();
        let mut share = Share::new(credentials.user);
        let (soft, hard) = match credentials.is_root() {
            true => (Limit::None, Limit::None),
            false => (Limit::Soft, Limit::Hard),
        };
        let capacity = if share.set(pages_for(DEFAULT_CAPACITY), soft) {
            DEFAULT_CAPACITY
        } else if share.set(pages_for(SMALL_CAPACITY), hard) {
            SMALL_CAPACITY
        } else {
            quota::tell_limit(credentials.user);
            return Err(ENFILE);
        };
        Ok(Arc::new(Self {
            state: IrqMutex::new(PipeState {
                buffer: PipeBuffer::default(),
                capacity,
                share,
                readers: 0,
                writers: 0,
                readers_ever: 0,
                writers_ever: 0,
            }),
            readable: WaitQueue::new(),
            writable: WaitQueue::new(),
            opened: WaitQueue::new(),
            created: Timestamp::now(),
            inode: nameless_number(),
            owner: (credentials.effective_user, credentials.effective_group),
        }))
    }

    /// `F_GETPIPE_SZ`.
    pub fn capacity(&self) -> usize {
        self.state.lock().capacity
    }

    /// `F_SETPIPE_SZ`: at least `size` bytes, in a power of two of pages. Returns how many.
    pub fn set_capacity(&self, size: usize, is_root: bool) -> Result<usize, Errno> {
        /// Linux's `round_pipe_size` gives up past this.
        const LARGEST: usize = 1 << 31;
        if size > LARGEST {
            return Err(EINVAL);
        }
        let capacity = size.max(PAGE).next_power_of_two();
        let mut state = self.state.lock();
        let more = capacity > state.capacity;
        if more && capacity > MAX_CAPACITY && !is_root {
            return Err(EPERM);
        }
        if state.buffer.length > capacity {
            return Err(EBUSY);
        }
        let limit = if is_root { Limit::None } else { Limit::Soft };
        // Less is always allowed, also above the limit.
        if !state.share.set(pages_for(capacity), limit) {
            return Err(EPERM);
        }
        state.capacity = capacity;
        drop(state);
        self.writable.wake_all();
        Ok(capacity)
    }
}

/// Someone's opening of a pipe: one end of it, or both (a FIFO opened with `O_RDWR`). When the
/// last `Arc` of an end is dropped, the other side learns it.
pub struct PipeEnd {
    pipe: Arc<Pipe>,
    reads: bool,
    writes: bool,
    /// The FIFO's node; `None` for a pipe.
    path: Option<Path>,
    /// Opened without waiting while there was no writer: `poll` says "hung up" only once one
    /// has come (more than this many ever were) and gone.
    expects_after: Option<u64>,
}

/// Creates a pipe and returns its read end and write end.
pub fn pipe() -> Result<[Arc<dyn File>; 2], Errno> {
    let pipe = Pipe::new()?;
    let reader = open(&pipe, flags::O_RDONLY);
    let writer = open(&pipe, flags::O_WRONLY);
    Ok([reader, writer])
}

/// Opens a pipe once more (through `/proc/<pid>/fd`), which never waits.
pub fn open(pipe: &Arc<Pipe>, access_mode: u32) -> Arc<dyn File> {
    Arc::new(PipeEnd::new(pipe, access_mode, None))
}

/// Opens the FIFO at `path`, and waits for the other side unless it is there. With
/// `nonblocking`, a reader does not wait, and a writer without a reader fails with `ENXIO`.
pub fn open_fifo(path: Path, access_mode: u32, nonblocking: bool) -> Result<Arc<dyn File>, Errno> {
    /// The FIFOs that someone has open, by device and inode number.
    static FIFOS: IrqMutex<BTreeMap<(u64, u64), Weak<Pipe>>> = IrqMutex::new(BTreeMap::new());

    let metadata = path.metadata();
    let new = Pipe::new();
    let mut end = {
        // Under the lock until the end counts, so that the pipe cannot go in between.
        let mut fifos = FIFOS.lock();
        let key = (metadata.device, metadata.inode);
        let pipe = match fifos.get(&key).and_then(Weak::upgrade) {
            Some(pipe) => pipe,
            None => {
                // Linux's error for a FIFO, where a pipe gets `ENFILE`.
                let new = new.map_err(|_| ENOMEM)?;
                fifos.retain(|_, pipe| pipe.strong_count() > 0);
                fifos.insert(key, Arc::downgrade(&new));
                new
            }
        };
        let nobody_reads = pipe.state.lock().readers == 0;
        if nonblocking && access_mode == flags::O_WRONLY && nobody_reads {
            return Err(ENXIO);
        }
        PipeEnd::new(&pipe, access_mode, Some(path))
    };
    let pipe = end.pipe.clone();
    let (alone, readers_ever, writers_ever) = {
        let state = pipe.state.lock();
        let alone = state.readers == 0 || state.writers == 0;
        (alone, state.readers_ever, state.writers_ever)
    };
    pipe.opened.wake_all();
    if !alone {
        return Ok(Arc::new(end));
    }
    if nonblocking {
        end.expects_after = Some(writers_ever);
        return Ok(Arc::new(end));
    }
    // A signal ends the wait; `end` then goes, and no longer counts.
    pipe.opened.wait_interruptible(|| {
        let state = pipe.state.lock();
        let came = if end.reads {
            state.writers_ever != writers_ever
        } else {
            state.readers_ever != readers_ever
        };
        came.then_some(())
    })?;
    Ok(Arc::new(end))
}

impl PipeEnd {
    fn new(pipe: &Arc<Pipe>, access_mode: u32, path: Option<Path>) -> Self {
        let reads = access_mode != flags::O_WRONLY;
        let writes = access_mode != flags::O_RDONLY;
        let mut state = pipe.state.lock();
        if reads {
            state.readers += 1;
            state.readers_ever += 1;
        }
        if writes {
            state.writers += 1;
            state.writers_ever += 1;
        }
        drop(state);
        Self {
            pipe: pipe.clone(),
            reads,
            writes,
            path,
            expects_after: None,
        }
    }

    /// `poll` for a pipe end, as Linux's `pipe_poll`: the read end is readable with data and
    /// hung up without writers; the write end is writable with room for an atomic write and
    /// in error without readers.
    fn events(&self) -> u32 {
        let state = self.pipe.state.lock();
        let mut ready = 0;
        if self.reads {
            if state.buffer.length > 0 {
                ready |= events::READABLE;
            }
            if state.writers == 0 && self.expects_after != Some(state.writers_ever) {
                ready |= events::HUP;
            }
        }
        if self.writes {
            if state.takes_small_write() {
                ready |= events::WRITABLE;
            }
            if state.readers == 0 {
                ready |= events::ERR;
            }
        }
        ready
    }
}

impl File for PipeEnd {
    fn read(&self, buffer: &mut [u8], nonblocking: bool) -> Result<usize, Errno> {
        if !self.reads {
            return Err(EBADF);
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        let pipe = &self.pipe;
        let mut was_full = false;
        let result = pipe.readable.wait_interruptible(|| {
            let mut state = pipe.state.lock();
            if state.buffer.length > 0 {
                was_full = !state.takes_small_write();
                Some(Ok(state.buffer.pop(buffer)))
            } else if state.writers == 0 {
                Some(Ok(0))
            } else if nonblocking {
                Some(Err(EAGAIN))
            } else {
                None
            }
        })?;
        // Only then does anyone wait for room. An epoll with `EPOLLET` can tell the difference.
        if was_full {
            pipe.writable.wake_for(events::WRITABLE);
        }
        result
    }

    fn write(&self, data: &[u8], nonblocking: bool) -> Result<usize, Errno> {
        if !self.writes {
            return Err(EBADF);
        }
        let pipe = &self.pipe;
        let mut written = 0;
        while written < data.len() {
            let rest = &data[written..];
            let step = pipe.writable.wait_interruptible(|| {
                let mut state = pipe.state.lock();
                if state.readers == 0 {
                    // The syscall layer adds `SIGPIPE`.
                    return Some(Err(EPIPE));
                }
                let room = state.capacity - state.buffer.length;
                // A small write goes in whole or waits; a large one goes in pieces.
                let needed = if rest.len() <= PIPE_BUF {
                    rest.len()
                } else {
                    1
                };
                if room >= needed {
                    if !state.buffer.make_room(needed) {
                        return Some(Err(ENOMEM));
                    }
                    let count = room.min(rest.len());
                    Some(Ok(state.buffer.push(&rest[..count])))
                } else if nonblocking {
                    Some(Err(EAGAIN))
                } else {
                    None
                }
            });
            match step.and_then(|step| step) {
                Ok(count) => {
                    written += count;
                    pipe.readable.wake_for(events::READABLE);
                }
                // What was written before counts; the error shows on the next call.
                Err(_) if written > 0 => break,
                Err(error) => return Err(error),
            }
        }
        Ok(written)
    }

    fn access_mode(&self) -> u32 {
        match (self.reads, self.writes) {
            (true, true) => flags::O_RDWR,
            (false, _) => flags::O_WRONLY,
            _ => flags::O_RDONLY,
        }
    }

    fn ioctl(&self, request: u64, argument: u64) -> Result<u64, Errno> {
        /// How many bytes a read could take now (`int *argp`).
        const FIONREAD: u64 = 0x541b;
        if request != FIONREAD {
            return Err(ENOTTY);
        }
        let length = self.pipe.state.lock().buffer.length as u32;
        write_user(argument, &length.to_le_bytes())?;
        Ok(0)
    }

    fn can_poll(&self) -> bool {
        true
    }

    fn poll(&self) -> u32 {
        self.events()
    }

    fn wait_queues<'a>(&'a self, queues: &mut Vec<&'a WaitQueue>) {
        if self.reads {
            queues.push(&self.pipe.readable);
        }
        if self.writes {
            queues.push(&self.pipe.writable);
        }
    }

    fn stat(&self) -> Metadata {
        if let Some(path) = &self.path {
            return path.metadata();
        }
        let mut metadata = anonymous_metadata(mode::FIFO | 0o600, 0, PIPE_DEVICE, self.pipe.inode);
        (metadata.user, metadata.group) = self.pipe.owner;
        metadata.accessed = self.pipe.created;
        metadata.modified = self.pipe.created;
        metadata.changed = self.pipe.created;
        metadata
    }

    fn path(&self) -> Option<Path> {
        self.path.clone()
    }

    fn pipe(&self) -> Option<&Arc<Pipe>> {
        Some(&self.pipe)
    }

    fn kept(&self) -> Option<Kept> {
        let state = self.pipe.state.lock();
        Some(state.share.kept(Arc::as_ptr(&self.pipe).addr()))
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        {
            let mut state = self.pipe.state.lock();
            state.readers -= usize::from(self.reads);
            state.writers -= usize::from(self.writes);
        }
        // Readers now see the end of file, or writers `EPIPE`.
        self.pipe.readable.wake_all();
        self.pipe.writable.wake_all();
    }
}
