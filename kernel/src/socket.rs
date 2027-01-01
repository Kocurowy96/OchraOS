// SPDX-License-Identifier: GPL-2.0-only

//! Pairs of sockets (`man 2 socketpair`, `man 7 unix`): two files that are connected to each
//! other. Unlike a pipe each end can be read and written, and there are three kinds ([`Kind`]),
//! two of which keep the limits of messages.
//!
//! What one end sends waits at the other end, in its [`Side`]. Both sides are under **one lock**:
//! closing an end or shutting it down changes what both may do, and nobody sees one half of that.
//!
//! Sockets with a name, which programs find and connect to, come later (stage 5). So does handing
//! over descriptors and credentials with a message: until then that is refused, never ignored
//! (`syscall/sockets.rs`).

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;

use ochra_frame::sync::IrqMutex;

use crate::byte_queue::ByteQueue;
use crate::errno::{
    EAGAIN, ECONNREFUSED, ECONNRESET, EMSGSIZE, ENFILE, ENOBUFS, ENOMEM, ENOTCONN, ENOTTY, EPIPE,
    Errno,
};
use crate::file::{File, anonymous_metadata, events, flags, nameless_number};
use crate::process::Process;
use crate::process::number::Identity;
use crate::quota::{self, Kept, Limit, Share};
use crate::sched::{Mutex, MutexGuard, WaitQueue, wait_any_interruptible};
use crate::syscall::write_user;
use crate::thread;
use crate::vfs::{Credentials, Metadata, Timestamp, mode};

/// How much may wait at one end: Linux's default (`/proc/sys/net/core/wmem_default`).
pub const CAPACITY: usize = 212_992;
/// The same when the user who made the pair has too much waiting already ([`quota`]). An empty
/// socket still takes one message of any length, or nobody could ever send it.
const SMALL_CAPACITY: usize = 8192;
/// What a message counts besides its bytes, as about on Linux. Without this a program could leave
/// any number of empty ones.
const MESSAGE_COST: usize = 768;
/// The longest message, as on Linux with that capacity.
pub const LONGEST_MESSAGE: usize = CAPACITY - 32;

/// A stream takes what it is given in pieces of at most this. Each goes in whole, so what several
/// programs write at once is never mixed within a small write, also as on Linux.
pub const PIECE: usize = 32 * 1024;

/// The device number (`st_dev`) of the internal filesystem of sockets, as Linux's sockfs.
const SOCKET_DEVICE: u64 = 0x08;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Bytes, as in a pipe: what was written at once can be read in parts, or with other bytes.
    Stream,
    /// Messages: each read gets one, and what it has no room for is lost.
    Datagram,
    /// Messages, but the ends are connected as those of a stream: the end of one is the end of
    /// the file at the other.
    SeqPacket,
}

/// Who made the pair: what each end says of the other (`SO_PEERCRED`). They may be gone by now,
/// and their number may be somebody else's, so it is the identity that is remembered.
#[derive(Clone, Copy)]
pub struct Maker {
    pub process: Identity,
    pub user: u32,
    pub group: u32,
}

struct Pair {
    kind: Kind,
    maker: Maker,
    created: Timestamp,
    /// What `fstat` calls each end.
    inodes: [u64; 2],
    /// What the pair itself counts for the user who made it: a page for its records.
    records: Share,
    /// Root made it, so it has no limits, whoever has it now.
    unlimited: bool,
    sides: IrqMutex<[Side; 2]>,
    queues: [Queues; 2],
}

/// Who waits at one end.
struct Queues {
    /// For something to read.
    readable: WaitQueue,
    /// For room at the other end.
    writable: WaitQueue,
}

impl Queues {
    fn new() -> Self {
        Self {
            readable: WaitQueue::new(),
            writable: WaitQueue::new(),
        }
    }

    /// Anything may have changed.
    fn wake_all(&self) {
        self.readable.wake_all();
        self.writable.wake_all();
    }
}

/// One end.
struct Side {
    /// What the other end has sent, and this one has not read.
    incoming: ByteQueue,
    /// How long each message in there is. Nothing for a stream.
    messages: VecDeque<usize>,
    /// What these two count for the user who made the pair.
    share: Share,
    unlimited: bool,
    /// Whether anything can still come, and go (`shutdown`, or the other end is closed).
    receives: bool,
    sends: bool,
    /// The other end was closed before it had read everything. Told once.
    reset: bool,
    /// Whether it is still open.
    open: bool,
    /// A [`Kind::Datagram`] learns only from sending that nobody is there any more.
    connected: bool,
}

impl Side {
    fn new(credentials: &Credentials) -> Self {
        Self {
            incoming: ByteQueue::default(),
            messages: VecDeque::new(),
            share: Share::new(credentials.user),
            unlimited: credentials.is_root(),
            receives: true,
            sends: true,
            reset: false,
            open: true,
            connected: true,
        }
    }

    /// How much of the capacity is used up.
    fn used(&self) -> usize {
        self.incoming.len() + self.messages.len() * MESSAGE_COST
    }

    /// How much may wait here as things are.
    fn capacity(&self) -> usize {
        if self.share.is_tight() && !self.unlimited {
            SMALL_CAPACITY
        } else {
            CAPACITY
        }
    }

    /// Whether the other end is told that it can write: only once most of it is free, as on
    /// Linux. Otherwise two programs that are equally fast would wake each other for every byte.
    fn has_much_room(&self) -> bool {
        self.used() <= self.capacity() / 4
    }

    /// Adds `data`, as a message of its own if `is_message`. All of it or nothing.
    fn add(&mut self, data: &[u8], is_message: bool) -> Result<(), Errno> {
        let limit = match self.unlimited {
            true => Limit::None,
            false => Limit::Hard,
        };
        // The list of messages is never longer than a page: see `MESSAGE_COST`.
        let pages = self.incoming.pages_with(data.len()) + usize::from(is_message);
        if !self.share.set(pages as u64, limit) {
            return Err(ENOBUFS);
        }
        if !self.incoming.make_room(data.len()) {
            self.count();
            return Err(ENOMEM);
        }
        self.incoming.push(data);
        if is_message {
            self.messages.push_back(data.len());
        }
        Ok(())
    }

    /// Takes the first `count` bytes away, and the first message if there are any.
    fn remove(&mut self, count: usize) {
        self.incoming.consume(count);
        self.messages.pop_front();
        if self.messages.is_empty() {
            // An empty queue keeps no memory.
            self.messages = VecDeque::new();
        }
        self.count();
    }

    /// Less is waiting now.
    fn count(&mut self) {
        let pages = self.incoming.pages() + usize::from(!self.messages.is_empty());
        self.share.set(pages as u64, Limit::None);
    }

    fn is_empty(&self, kind: Kind) -> bool {
        match kind {
            Kind::Stream => self.incoming.len() == 0,
            Kind::Datagram | Kind::SeqPacket => self.messages.is_empty(),
        }
    }

    fn forget_all(&mut self) {
        self.messages.truncate(1);
        self.remove(usize::MAX);
    }

    fn take_reset(&mut self) -> Result<(), Errno> {
        if core::mem::take(&mut self.reset) {
            return Err(ECONNRESET);
        }
        Ok(())
    }
}

/// One end of a pair, as a file.
pub struct Socket {
    pair: Arc<Pair>,
    /// 0 or 1.
    side: usize,
    /// Held while bytes of a stream go to a program: only what has arrived there is taken, and no
    /// other reader comes in between.
    reading: Mutex<()>,
}

/// Creates two sockets that are connected to each other, for `process`. `ENFILE` if its user has
/// too much waiting in others.
pub fn pair(kind: Kind, process: &Process) -> Result<[Arc<Socket>; 2], Errno> {
    let credentials = thread::credentials();
    let unlimited = credentials.is_root();
    let mut records = Share::new(credentials.user);
    let limit = if unlimited { Limit::None } else { Limit::Hard };
    if !records.set(1, limit) {
        quota::tell_limit(credentials.user);
        return Err(ENFILE);
    }
    let pair = Arc::new(Pair {
        kind,
        maker: Maker {
            process: process.identity(),
            user: credentials.effective_user,
            group: credentials.effective_group,
        },
        created: Timestamp::now(),
        inodes: [nameless_number(), nameless_number()],
        records,
        unlimited,
        sides: IrqMutex::new([Side::new(&credentials), Side::new(&credentials)]),
        queues: [Queues::new(), Queues::new()],
    });
    Ok([0, 1].map(|side| {
        Arc::new(Socket {
            pair: pair.clone(),
            side,
            reading: Mutex::new(()),
        })
    }))
}

impl Socket {
    pub fn kind(&self) -> Kind {
        self.pair.kind
    }

    pub fn maker(&self) -> Maker {
        self.pair.maker
    }

    /// Runs `work` with this side and the other one. Nothing of a pair changes in another way, so
    /// this is where the user's other sockets hear that there is room again.
    fn with_sides<T>(&self, work: impl FnOnce(&mut Side, &mut Side) -> T) -> T {
        let result = {
            let mut sides = self.pair.sides.lock();
            let [first, second] = &mut *sides;
            if self.side == 0 {
                work(first, second)
            } else {
                work(second, first)
            }
        };
        self.pair.records.account().tell();
        result
    }

    fn own_queues(&self) -> &Queues {
        &self.pair.queues[self.side]
    }

    fn other_queues(&self) -> &Queues {
        &self.pair.queues[1 - self.side]
    }

    /// Sends a message, or at most a [`PIECE`] for a stream: all of it or nothing. Waits for room
    /// unless `nonblocking`.
    pub fn send(&self, data: &[u8], nonblocking: bool) -> Result<(), Refusal> {
        let mut waits = false;
        let attempt = || {
            let result =
                self.with_sides(|own, other| deliver(self.pair.kind, own, other, data, waits));
            match result {
                Err(Refusal { error: EAGAIN, .. }) if !nonblocking => {
                    waits = true;
                    None
                }
                result => Some(result),
            }
        };
        // Room may come from the reader of this one, or from any other one of the same user.
        let room = [&self.own_queues().writable, self.pair.records.relieved()];
        let result = wait_any_interruptible(&room, attempt)?;
        if let Err(Refusal { error: ENOBUFS, .. }) = result {
            quota::tell_limit(self.pair.records.account().user());
        }
        result?;
        self.other_queues().readable.wake_for(events::READABLE);
        Ok(())
    }

    /// Waits until there is something to read, and returns how much: everything in a stream, or
    /// the length of the first message. `None` if nothing will come any more.
    pub fn wait_for_data(&self, nonblocking: bool) -> Result<Option<usize>, Errno> {
        let kind = self.pair.kind;
        self.own_queues().readable.wait_interruptible(|| {
            self.with_sides(|own, _| {
                // As on Linux, a stream gives what is left first, and messages come after the error.
                if kind != Kind::Stream
                    && let Err(error) = own.take_reset()
                {
                    return Some(Err(error));
                }
                if !own.is_empty(kind) {
                    let first = own.messages.front().copied();
                    return Some(Ok(Some(first.unwrap_or(own.incoming.len()))));
                }
                if let Err(error) = own.take_reset() {
                    return Some(Err(error));
                }
                // Linux: a datagram socket that was shut down ends a wait, but "nothing there" is
                // still the answer for those who do not wait.
                if !own.receives && !(kind == Kind::Datagram && nonblocking) {
                    return Some(Ok(None));
                }
                nonblocking.then_some(Err(EAGAIN))
            })
        })?
    }

    /// Takes the first message, or with `keep` only looks at it; what `buffer` has no room for is
    /// lost. `None` if the first one is not `length` bytes long: somebody else has taken the one
    /// that the caller has waited for.
    pub fn take_message(&self, buffer: &mut [u8], length: usize, keep: bool) -> Option<usize> {
        let (count, room) = self.with_sides(|own, _| {
            if own.messages.front() != Some(&length) {
                return None;
            }
            let within = buffer.len().min(length);
            let count = own.incoming.peek(0, &mut buffer[..within]);
            let had_room = own.has_much_room();
            if !keep {
                own.remove(length);
            }
            Some((count, !had_room && own.has_much_room()))
        })?;
        self.tell_of_room(room);
        Some(count)
    }

    /// No other reader of the stream takes bytes as long as the caller keeps this.
    pub fn only_reader(&self) -> MutexGuard<'_, ()> {
        self.reading.lock()
    }

    /// How many bytes of a stream are there.
    pub fn available(&self) -> usize {
        self.with_sides(|own, _| own.incoming.len())
    }

    /// Copies bytes of a stream, those after the first `skip`, and returns how many.
    pub fn peek(&self, skip: usize, buffer: &mut [u8]) -> usize {
        self.with_sides(|own, _| own.incoming.peek(skip, buffer))
    }

    /// Takes the first `count` bytes out of a stream.
    pub fn consume(&self, count: usize) {
        let room = self.with_sides(|own, _| {
            let had_room = own.has_much_room();
            own.remove(count);
            !had_room && own.has_much_room()
        });
        self.tell_of_room(room);
    }

    fn tell_of_room(&self, room: bool) {
        if room {
            self.other_queues().writable.wake_for(events::WRITABLE);
        }
    }

    /// `shutdown(2)`: nothing more comes, goes, or both. Only ends that are connected to each other
    /// tell the other one.
    pub fn shut_down(&self, receiving: bool, sending: bool) {
        self.with_sides(|own, other| {
            own.receives &= !receiving;
            own.sends &= !sending;
            if self.pair.kind != Kind::Datagram {
                other.receives &= !sending;
                other.sends &= !receiving;
            }
        });
        self.own_queues().wake_all();
        if self.pair.kind != Kind::Datagram {
            self.other_queues().wake_all();
        }
    }

    /// `SO_ERROR`: what has gone wrong since the last time, or 0.
    pub fn take_error(&self) -> Errno {
        let reset = self.with_sides(|own, _| own.take_reset());
        reset.err().unwrap_or(0)
    }

    pub fn is_connected(&self) -> bool {
        self.with_sides(|own, _| own.connected)
    }
}

/// Why nothing was sent.
pub struct Refusal {
    pub error: Errno,
    /// Whether `SIGPIPE` comes with it: only for a stream, and only if it was over before the
    /// program began to wait. So it is on Linux.
    pub signal: bool,
}

impl From<Errno> for Refusal {
    fn from(error: Errno) -> Self {
        Self {
            error,
            signal: false,
        }
    }
}

/// Puts `data` where `other` will find it; `EAGAIN` if there is no room. The checks are in Linux's
/// order, which shows when several things are wrong. `waits`: this is not the first try.
fn deliver(
    kind: Kind,
    own: &mut Side,
    other: &mut Side,
    data: &[u8],
    waits: bool,
) -> Result<(), Refusal> {
    let stream = kind == Kind::Stream;
    if !stream || waits {
        own.take_reset()?;
    }
    if !own.connected {
        return Err(ENOTCONN.into());
    }
    if !stream && data.len() > LONGEST_MESSAGE {
        return Err(EMSGSIZE.into());
    }
    if !own.sends {
        return Err(Refusal {
            error: EPIPE,
            signal: stream && !waits,
        });
    }
    if stream && data.is_empty() {
        return Ok(());
    }
    // The last one may go beyond the limit, or a long one would never fit next to a short one.
    if other.used() >= other.capacity() {
        return Err(EAGAIN.into());
    }
    if kind == Kind::Datagram && !other.open {
        // From now on it is a socket without a partner. Linux drops what is still there from the
        // old one.
        own.connected = false;
        own.forget_all();
        return Err(ECONNREFUSED.into());
    }
    if !other.receives {
        return Err(EPIPE.into());
    }
    other.add(data, !stream)?;
    Ok(())
}

/// Without `read`: whoever receives needs more than bytes, so `read(2)` goes through
/// `syscall/sockets.rs` as well. `write` is for what the kernel itself sends (`sendfile`).
impl File for Socket {
    fn write(&self, data: &[u8], nonblocking: bool) -> Result<usize, Errno> {
        if self.pair.kind != Kind::Stream || data.is_empty() {
            let result = self.send(data, nonblocking);
            return result.map(|()| data.len()).map_err(|refusal| refusal.error);
        }
        let mut sent = 0;
        for piece in data.chunks(PIECE) {
            match self.send(piece, nonblocking) {
                Ok(()) => sent += piece.len(),
                // What went before counts; the error shows on the next call.
                Err(_) if sent > 0 => break,
                Err(refusal) => return Err(refusal.error),
            }
        }
        Ok(sent)
    }

    fn access_mode(&self) -> u32 {
        flags::O_RDWR
    }

    fn ioctl(&self, request: u64, argument: u64) -> Result<u64, Errno> {
        /// How many bytes are there (`int *argp`); for a datagram socket, in the first message.
        const FIONREAD: u64 = 0x541b;
        if request != FIONREAD {
            return Err(ENOTTY);
        }
        let waiting = self.with_sides(|own, _| match self.pair.kind {
            Kind::Datagram => own.messages.front().copied().unwrap_or(0),
            Kind::Stream | Kind::SeqPacket => own.incoming.len(),
        });
        write_user(argument, &(waiting as u32).to_le_bytes())?;
        Ok(0)
    }

    fn can_poll(&self) -> bool {
        true
    }

    fn poll(&self) -> u32 {
        self.with_sides(|own, other| {
            let mut ready = 0;
            if own.reset {
                ready |= events::ERR;
            }
            if !own.receives {
                ready |= events::READABLE | events::RDHUP;
                if !own.sends {
                    ready |= events::HUP;
                }
            }
            if !own.is_empty(self.pair.kind) {
                ready |= events::READABLE;
            }
            // Also when writing is over: it would fail at once, and not wait.
            if other.has_much_room() {
                ready |= events::WRITABLE | events::WRBAND;
            }
            ready
        })
    }

    fn wait_queues<'a>(&'a self, queues: &mut Vec<&'a WaitQueue>) {
        let own = self.own_queues();
        queues.extend([&own.readable, &own.writable]);
        if !self.pair.unlimited {
            queues.push(self.pair.records.relieved());
        }
    }

    fn stat(&self) -> Metadata {
        let inode = self.pair.inodes[self.side];
        let mut metadata = anonymous_metadata(mode::SOCKET | 0o777, 0, SOCKET_DEVICE, inode);
        (metadata.user, metadata.group) = (self.pair.maker.user, self.pair.maker.group);
        metadata.accessed = self.pair.created;
        metadata.modified = self.pair.created;
        metadata.changed = self.pair.created;
        metadata
    }

    fn kept(&self) -> Option<Kept> {
        let what = Arc::as_ptr(&self.pair).addr();
        let mut kept = self.pair.records.kept(what);
        for side in &*self.pair.sides.lock() {
            kept.pages += side.share.kept(what).pages;
        }
        Some(kept)
    }

    fn socket(&self) -> Option<&Socket> {
        Some(self)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let kind = self.pair.kind;
        let room = self.with_sides(|own, other| {
            let unread = !own.is_empty(kind);
            let had_room = own.has_much_room();
            own.forget_all();
            own.open = false;
            if kind != Kind::Datagram {
                other.receives = false;
                other.sends = false;
                other.reset |= unread;
            }
            !had_room
        });
        if kind == Kind::Datagram {
            // The other end notices nothing else.
            self.tell_of_room(room);
        } else {
            self.other_queues().wake_all();
        }
    }
}
