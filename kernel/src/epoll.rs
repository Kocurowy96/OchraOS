// SPDX-License-Identifier: GPL-2.0-only

//! `epoll` (`man 7 epoll`): waiting for any of many files, without going through all of them
//! each time as `poll` does.
//!
//! An [`Epoll`] is a file of its own. For every descriptor that a program adds to it there is a
//! [`Watch`], which stands in the wait queues of the file. When the file wakes its queues, the
//! watch goes onto the epoll's **ready list**, and `epoll_wait` looks only at what is there. The
//! list says "something happened", not "it is ready": `epoll_wait` asks the file (`poll`) before
//! it tells the program.
//!
//! - *Level-triggered* (the default): after it was reported, a watch goes back onto the list, so
//!   the next `epoll_wait` asks the file again. It leaves the list once the file is not ready.
//! - *Edge-triggered* (`EPOLLET`): it does not go back; the next event puts it there.
//! - *One-shot* (`EPOLLONESHOT`): it is not reported any more until `EPOLL_CTL_MOD`.
//!
//! **No event is lost** because of the order of things. A new watch is put into the file's queues
//! first, and only then is the file asked. `epoll_wait` takes a watch off the list first, and only
//! then asks the file; an event that comes in between puts it back.
//!
//! **Whose a watch is.** The epoll's table, the open file and the file's queues each hold a
//! reference. A watch belongs to the *open file*, not to the descriptor: it goes with
//! `EPOLL_CTL_DEL`, with the epoll, or when the last copy of the descriptor is closed. Whoever
//! wakes a queue only borrows it (`sched::WaitQueue`), so that work is never left to an
//! interrupt handler. `docs/events.md` goes through it step by step.
//!
//! **Locks**, in the order in which they may be taken together:
//!
//! 1. [`Epoll::turn`]: one look through the ready list, or change of the watches, at a time. From
//!    an epoll to one that it watches, never the other way: there are no circles;
//! 2. [`LINKING`], for a moment: one new link between epolls and files at a time in the whole
//!    system, so that the check for circles sees a graph that nobody else adds to;
//! 3. the locks of the file that is asked (`poll`);
//! 4. a queue's lock, from the file's queue to the epoll's (a wake-up goes the other way than 1,
//!    and holds none of 1–3);
//! 5. [`Watch::state`], then the ready list.
//!
//! 1 and 2 let their holder sleep, the others do not. Closing a file takes none of 1–3: it may
//! happen in the middle of `epoll_wait`, which held the last reference.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use ochra_frame::arch::interrupts;
use ochra_frame::mm::{FRAME_SIZE, frames};
use ochra_frame::sync::IrqMutex;

use crate::errno::{EEXIST, EINVAL, ELOOP, ENOENT, ENOSPC, Errno};
use crate::file::{self, File, OpenFile, events, flags};
use crate::pressure;
use crate::sched::{Mutex, WaitQueue};
use crate::vfs::Metadata;

/// What a program asks for besides the events of `poll` (`include/uapi/linux/eventpoll.h`).
pub mod mode {
    /// Of several epolls that watch a file, wake one, not all. Linux promises "at least one";
    /// here it is all.
    pub const EXCLUSIVE: u32 = 1 << 28;
    /// The machine must not go to sleep over this event: it never does yet.
    pub const WAKEUP: u32 = 1 << 29;
    pub const ONE_SHOT: u32 = 1 << 30;
    pub const EDGE: u32 = 1 << 31;
    pub const ALL: u32 = EXCLUSIVE | WAKEUP | ONE_SHOT | EDGE;
}

/// How many epolls may stand one on the other, less one (Linux's `EP_MAX_NESTS`).
const MAX_NESTING: u32 = 4;

/// How many ways there may be from a file to the epolls at the end, by the number of epolls on
/// the way (Linux's `path_limits`): one event goes all of them, with interrupts off. The first
/// number is not used: how many epolls watch a file directly is limited by [`Counted`].
const MAX_PATHS: [u64; MAX_NESTING as usize + 1] = [1000, 500, 100, 50, 10];

/// Held while a watch is linked to its epoll and its file: see the module's documentation.
static LINKING: Mutex<()> = Mutex::new(());

/// What a program wants to hear, and what it wants to be told then.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interest {
    /// `poll` events and [`mode`] bits.
    pub events: u32,
    pub data: u64,
}

impl Interest {
    /// The events of `poll` that count. An error and a hangup are never left out.
    fn wanted(&self) -> u32 {
        self.events & !mode::ALL | events::ERR | events::HUP
    }

    fn has(&self, bit: u32) -> bool {
        self.events & bit != 0
    }
}

/// One descriptor that an epoll watches.
pub struct Watch {
    key: Key,
    file: Weak<OpenFile>,
    /// The epoll, as the open file that it is.
    epoll: Weak<OpenFile>,
    ready: Arc<Ready>,
    state: IrqMutex<State>,
    _counted: Counted,
}

/// A program may add one file under several descriptors, and one number for several files (it is
/// free again once it is closed, while a copy keeps the file open). So Linux takes both.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    fd: u32,
    /// The address of the [`OpenFile`]. It cannot come to mean another one: the watch has a weak
    /// reference, and its memory is not used again as long as there is one.
    file: usize,
}

impl Key {
    fn new(fd: u32, file: &Arc<OpenFile>) -> Self {
        Self {
            fd,
            file: Arc::as_ptr(file).addr(),
        }
    }
}

struct State {
    interest: Interest,
    /// It is on the ready list, or has just been taken off to be looked at.
    listed: bool,
    /// Reported once with `EPOLLONESHOT`: silent until it is changed.
    spent: bool,
    /// It no longer belongs to its epoll, and must not come onto the list any more.
    gone: bool,
}

/// The part of an epoll that a wake-up needs, apart from the rest, so that a watch can hold it
/// without holding the epoll.
struct Ready {
    /// Watches whose files may be ready. It has room for all watches of the epoll: a wake-up must
    /// not allocate.
    list: IrqMutex<VecDeque<Arc<Watch>>>,
    /// Those who wait for a watch to come onto the list.
    queue: WaitQueue,
}

/// Which end of the ready list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Front,
    Back,
}

impl Watch {
    /// What it is found by in the lists of a file.
    pub fn address(self: &Arc<Self>) -> usize {
        Arc::as_ptr(self).addr()
    }

    /// The file woke a queue because of `events`. Perhaps in an interrupt handler, and always
    /// under the lock of that queue: see `sched::WaitQueue`.
    pub fn notify(self: &Arc<Self>, events: u32) {
        {
            let state = self.state.lock();
            if state.spent || events & state.interest.wanted() == 0 {
                return;
            }
        }
        self.enlist(End::Back);
        // Even if it was on the list: an epoll that watches this one with `EPOLLET` is to hear
        // of every event.
        self.ready.queue.wake_for(events::READABLE);
    }

    /// Puts the watch onto the ready list unless it is there. Returns whether it was not.
    fn enlist(self: &Arc<Self>, end: End) -> bool {
        let mut state = self.state.lock();
        if state.listed || state.gone {
            return false;
        }
        state.listed = true;
        let mut list = self.ready.list.lock();
        debug_assert!(
            list.len() < list.capacity(),
            "room was made for every watch"
        );
        match end {
            End::Front => list.push_front(self.clone()),
            End::Back => list.push_back(self.clone()),
        }
        true
    }

    /// Ends the watch. The caller has a reference to `file`, the one it watches, or is just
    /// closing it: so nobody else is ending the same watch, unless its epoll is closed too, and
    /// then nothing here is done twice.
    fn end(self: &Arc<Self>, file: &OpenFile) {
        // First the source of events. When this returns, no wake-up knows the watch any more.
        self.unhook(file);
        {
            let mut state = self.state.lock();
            state.gone = true;
            if state.listed {
                let mut list = self.ready.list.lock();
                list.retain(|watch| !Arc::ptr_eq(watch, self));
            }
        }
        // Last the table: the ready list has room for as many watches as there are in it.
        if let Some(epoll) = self.epoll.upgrade()
            && let Some(epoll) = epoll.file.epoll()
        {
            let removed = epoll.watches.lock().remove(&self.key);
            drop(removed);
        }
    }

    /// Takes it out of the queues and the list of `file`.
    fn unhook(self: &Arc<Self>, file: &OpenFile) {
        let mut queues = Vec::new();
        file.file.wait_queues(&mut queues);
        for queue in queues {
            queue.remove_watch(self);
        }
        file.watches.lock().remove(&self.address());
    }

    /// Asks the file, after the watch was added or the interest changed.
    fn check(self: &Arc<Self>) {
        if self.look() != 0 && self.enlist(End::Back) {
            self.ready.queue.wake_for(events::READABLE);
        }
    }

    /// Asks the file, and returns what of it the program wants to hear; 0 if the file is just
    /// being closed.
    fn look(&self) -> u32 {
        let Some(file) = self.file.upgrade() else {
            return 0;
        };
        let answer = file.file.poll();
        let state = self.state.lock();
        if state.spent || state.gone {
            return 0;
        }
        answer & state.interest.wanted()
    }
}

impl Drop for Watch {
    /// The last reference goes. That is some work, which an interrupt handler must not get to do,
    /// nor anyone who holds a spin lock: see `sched::WaitQueue`.
    fn drop(&mut self) {
        debug_assert!(
            interrupts::are_enabled(),
            "a watch ends in the task that removes it"
        );
    }
}

/// How many watches each user has, for [`Counted`].
static WATCHES: IrqMutex<BTreeMap<u32, u64>> = IrqMutex::new(BTreeMap::new());

/// How many a user may have; the largest number until someone sets it.
static MAX_WATCHES: AtomicU64 = AtomicU64::new(u64::MAX);

/// `/proc/sys/fs/epoll/max_user_watches`. At first what fits into a 25th of the memory, as on
/// Linux, but no more than 65536. Linux has no such cap, and on a machine with much memory a user
/// can have millions of watches there, all on one terminal: each hears of every key, with
/// interrupts off.
pub fn max_watches() -> u64 {
    /// A watch, and what it takes in the lists that it is in.
    const COST: u64 = size_of::<Watch>() as u64 + 128;
    /// An event that goes to so many takes a few milliseconds.
    const MOST_AT_FIRST: u64 = 65_536;
    match MAX_WATCHES.load(Ordering::Relaxed) {
        u64::MAX => (frames::stats().total * FRAME_SIZE / 25 / COST).min(MOST_AT_FIRST),
        set => set,
    }
}

pub fn set_max_watches(count: u64) -> Result<(), Errno> {
    MAX_WATCHES.store(count, Ordering::Relaxed);
    Ok(())
}

/// How many watches `user` has.
#[cfg(feature = "selftest")]
pub fn count(user: u32) -> u64 {
    WATCHES.lock().get(&user).copied().unwrap_or(0)
}

/// One watch of the ones that a user may have. They cost kernel memory and time: every event of a
/// file goes to all watches on it.
struct Counted {
    user: u32,
}

impl Counted {
    fn new(user: u32) -> Result<Self, Errno> {
        let most = max_watches();
        let mut watches = WATCHES.lock();
        let count = watches.entry(user).or_insert(0);
        if *count >= most {
            return Err(ENOSPC);
        }
        *count += 1;
        Ok(Self { user })
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        let mut watches = WATCHES.lock();
        if let Some(count) = watches.get_mut(&self.user) {
            *count -= 1;
            if *count == 0 {
                watches.remove(&self.user);
            }
        }
    }
}

/// An epoll, as a file.
pub struct Epoll {
    watches: IrqMutex<BTreeMap<Key, Arc<Watch>>>,
    ready: Arc<Ready>,
    /// See the module's documentation.
    turn: Mutex<()>,
    /// Who made it: the watches count as theirs.
    user: u32,
}

impl Epoll {
    /// An epoll whose watches count as those of `user`.
    pub fn new(user: u32) -> Arc<Self> {
        Arc::new(Self {
            watches: IrqMutex::new(BTreeMap::new()),
            ready: Arc::new(Ready {
                list: IrqMutex::new(VecDeque::new()),
                queue: WaitQueue::new(),
            }),
            turn: Mutex::new(()),
            user,
        })
    }

    fn find(&self, key: Key) -> Result<Arc<Watch>, Errno> {
        self.watches.lock().get(&key).cloned().ok_or(ENOENT)
    }

    /// `EPOLL_CTL_MOD`.
    pub fn change(&self, file: &Arc<OpenFile>, fd: u32, interest: Interest) -> Result<(), Errno> {
        if interest.has(mode::EXCLUSIVE) {
            return Err(EINVAL);
        }
        let _turn = self.turn.lock();
        let watch = self.find(Key::new(fd, file))?;
        {
            let mut state = watch.state.lock();
            if state.interest.has(mode::EXCLUSIVE) {
                return Err(EINVAL);
            }
            state.interest = interest;
            state.spent = false;
        }
        // An event that came before the change was perhaps not one that the program wanted.
        watch.check();
        Ok(())
    }

    /// `EPOLL_CTL_DEL`.
    pub fn remove(&self, file: &Arc<OpenFile>, fd: u32) -> Result<(), Errno> {
        let _turn = self.turn.lock();
        self.find(Key::new(fd, file))?.end(file);
        Ok(())
    }

    /// Reports up to `most` files that are ready to `report`, each with its events and the
    /// program's data. If that fails, the event is not lost, and the error counts only if it was
    /// the first.
    pub fn take(
        &self,
        most: usize,
        mut report: impl FnMut(usize, Interest) -> Result<(), Errno>,
    ) -> Result<usize, Errno> {
        let _turn = self.turn.lock();
        let mut count = 0;
        // Each once: those that stay ready go to the end, so that the others get their turn.
        let listed = self.ready.list.lock().len();
        for _ in 0..listed {
            if count == most {
                break;
            }
            let Some(watch) = self.next_listed() else {
                break;
            };
            let events = watch.look();
            if events == 0 {
                continue;
            }
            let data = watch.state.lock().interest.data;
            if let Err(error) = report(count, Interest { events, data }) {
                watch.enlist(End::Front);
                return if count == 0 { Err(error) } else { Ok(count) };
            }
            count += 1;
            let interest = {
                let mut state = watch.state.lock();
                state.spent = state.interest.has(mode::ONE_SHOT);
                state.interest
            };
            if !interest.has(mode::ONE_SHOT | mode::EDGE) {
                watch.enlist(End::Back);
            }
        }
        Ok(count)
    }

    /// Takes the first watch off the ready list. From now on an event puts it back, so this comes
    /// before the file is asked.
    fn next_listed(&self) -> Option<Arc<Watch>> {
        let watch = self.ready.list.lock().pop_front()?;
        watch.state.lock().listed = false;
        Some(watch)
    }

    /// The files that this one watches.
    fn watched(&self) -> Vec<Arc<OpenFile>> {
        let watches = self.watches.lock();
        let files = watches.values().filter_map(|watch| watch.file.upgrade());
        files.collect()
    }
}

/// `EPOLL_CTL_ADD`: from now on the epoll that is open as `this` watches `file`, which the program
/// has at `fd`.
pub fn add(
    this: &Arc<OpenFile>,
    file: &Arc<OpenFile>,
    fd: u32,
    interest: Interest,
) -> Result<(), Errno> {
    /// Nothing else goes together with `EPOLLEXCLUSIVE`.
    const WITH_EXCLUSIVE: u32 = events::IN
        | events::OUT
        | events::ERR
        | events::HUP
        | mode::WAKEUP
        | mode::EDGE
        | mode::EXCLUSIVE;
    let epoll = this.file.epoll().ok_or(EINVAL)?;
    let is_epoll = file.file.epoll().is_some();
    if interest.has(mode::EXCLUSIVE) && (is_epoll || interest.events & !WITH_EXCLUSIVE != 0) {
        return Err(EINVAL);
    }
    pressure::check()?;
    // For the lists below and the ready list, which doubles when it grows.
    pressure::room_for((epoll.watches.lock().len() + 1) * 4 * size_of::<Arc<Watch>>())?;

    let _turn = epoll.turn.lock();
    let key = Key::new(fd, file);
    if epoll.find(key).is_ok() {
        return Err(EEXIST);
    }
    let watch = link(this, epoll, file, key, interest)?;
    let mut queues = Vec::new();
    file.file.wait_queues(&mut queues);
    for queue in queues {
        queue.add_watch(&watch);
    }
    // Only now, with the watch in place: the file may have been ready before.
    watch.check();
    Ok(())
}

/// Makes the watch of `epoll`, which is open as `this`, on `file`, if that is not one too many. The
/// two know each other then, but the file does not tell the watch anything yet.
fn link(
    this: &Arc<OpenFile>,
    epoll: &Epoll,
    file: &Arc<OpenFile>,
    key: Key,
    interest: Interest,
) -> Result<Arc<Watch>, Errno> {
    let _linking = LINKING.lock();
    let is_epoll = file.file.epoll().is_some();
    if is_epoll {
        let below = nesting_below(file, this, &mut BTreeMap::new())?;
        if below + 1 + nesting_above(this, &mut BTreeMap::new()) > MAX_NESTING {
            return Err(ELOOP);
        }
    }
    let watch = Arc::new(Watch {
        key,
        file: Arc::downgrade(file),
        epoll: Arc::downgrade(this),
        ready: epoll.ready.clone(),
        state: IrqMutex::new(State {
            interest,
            listed: false,
            spent: false,
            gone: false,
        }),
        _counted: Counted::new(epoll.user)?,
    });
    let count = {
        let mut watches = epoll.watches.lock();
        watches.insert(key, watch.clone());
        watches.len()
    };
    {
        let mut list = epoll.ready.list.lock();
        let more = count.saturating_sub(list.len());
        list.reserve(more);
    }
    file.watches.lock().insert(watch.address(), watch.clone());
    // One epoll on a file is a way that does not count.
    if (is_epoll || !this.watches.lock().is_empty()) && too_many_paths(file) {
        watch.end(file);
        return Err(EINVAL);
    }
    Ok(watch)
}

/// How many epolls stand one below the other under the epoll `file`; `ELOOP` if `new`, the one
/// that is to watch it, is among them. `known` has the answers so far: there may be very many
/// ways to the same epoll.
fn nesting_below(
    file: &Arc<OpenFile>,
    new: &Arc<OpenFile>,
    known: &mut BTreeMap<usize, u32>,
) -> Result<u32, Errno> {
    if Arc::ptr_eq(file, new) {
        return Err(ELOOP);
    }
    let address = Arc::as_ptr(file).addr();
    if let Some(&nesting) = known.get(&address) {
        return Ok(nesting);
    }
    let mut deepest = 0;
    let epoll = file.file.epoll();
    for inner in epoll.map(Epoll::watched).unwrap_or_default() {
        if inner.file.epoll().is_some() {
            deepest = deepest.max(1 + nesting_below(&inner, new, known)?);
        }
    }
    known.insert(address, deepest);
    Ok(deepest)
}

/// The epolls that watch `file`, once for each watch.
fn watchers(file: &OpenFile) -> Vec<Arc<OpenFile>> {
    let watches = file.watches.lock();
    let epolls = watches.values().filter_map(|watch| watch.epoll.upgrade());
    epolls.collect()
}

/// How many epolls stand one above the other over the epoll `file`.
fn nesting_above(file: &Arc<OpenFile>, known: &mut BTreeMap<usize, u32>) -> u32 {
    let address = Arc::as_ptr(file).addr();
    if let Some(&nesting) = known.get(&address) {
        return nesting;
    }
    let outer = watchers(file);
    let nesting = outer.iter().map(|epoll| 1 + nesting_above(epoll, known));
    let highest = nesting.max().unwrap_or(0);
    known.insert(address, highest);
    highest
}

/// The number of ways, by the number of epolls on them less one.
type Paths = [u64; MAX_PATHS.len()];

/// Whether an event of `file` would go too many ways, or, if that is an epoll, one of any file
/// below it.
fn too_many_paths(file: &Arc<OpenFile>) -> bool {
    let mut known = BTreeMap::new();
    let mut seen = BTreeMap::new();
    let mut left = alloc::vec![file.clone()];
    while let Some(file) = left.pop() {
        if seen.insert(Arc::as_ptr(&file).addr(), ()).is_some() {
            continue;
        }
        match file.file.epoll() {
            Some(epoll) => left.extend(epoll.watched()),
            None => {
                let paths = paths(&file, &mut known);
                let mut limits = paths.iter().zip(MAX_PATHS).skip(1);
                if limits.any(|(&count, most)| count > most) {
                    return true;
                }
            }
        }
    }
    false
}

/// The ways from `file` up to the epolls that nobody watches.
fn paths(file: &Arc<OpenFile>, known: &mut BTreeMap<usize, Paths>) -> Paths {
    let address = Arc::as_ptr(file).addr();
    if let Some(&paths) = known.get(&address) {
        return paths;
    }
    let mut all = Paths::default();
    for epoll in watchers(file) {
        let further = paths(&epoll, known);
        if further == Paths::default() {
            all[0] += 1;
        }
        // The nesting was checked, so the last one is always 0.
        for (count, further) in all.iter_mut().skip(1).zip(further) {
            *count = count.saturating_add(further);
        }
    }
    known.insert(address, all);
    all
}

/// The last descriptor of `file` is closed: nobody watches it any more. (Nobody can begin to,
/// either: that takes a reference to it.)
pub fn file_closed(file: &OpenFile) {
    let watches = core::mem::take(&mut *file.watches.lock());
    for watch in watches.values() {
        watch.end(file);
    }
}

impl File for Epoll {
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

    /// Readable if `epoll_wait` would report something.
    fn poll(&self) -> u32 {
        let _turn = self.turn.lock();
        let listed = self.ready.list.lock().len();
        for _ in 0..listed {
            let Some(watch) = self.next_listed() else {
                break;
            };
            if watch.look() != 0 {
                // Not reported to anyone yet.
                watch.enlist(End::Front);
                return events::READABLE;
            }
        }
        0
    }

    fn wait_queues<'a>(&'a self, queues: &mut Vec<&'a WaitQueue>) {
        queues.push(&self.ready.queue);
    }

    fn seek(&self, _offset: i64, _whence: u32) -> Result<u64, Errno> {
        Ok(0)
    }

    fn stat(&self) -> Metadata {
        file::nameless_metadata()
    }

    fn label(&self) -> Option<&'static str> {
        Some("[eventpoll]")
    }

    fn epoll(&self) -> Option<&Epoll> {
        Some(self)
    }
}

impl Drop for Epoll {
    fn drop(&mut self) {
        let watches = core::mem::take(&mut *self.watches.lock());
        for watch in watches.values() {
            watch.state.lock().gone = true;
        }
        // None of them comes back onto the list, so it can go whole.
        let listed = core::mem::take(&mut *self.ready.list.lock());
        drop(listed);
        for watch in watches.values() {
            // Without the file: it is being closed at this moment, and `file_closed` does this.
            if let Some(file) = watch.file.upgrade() {
                watch.unhook(&file);
            }
        }
    }
}
