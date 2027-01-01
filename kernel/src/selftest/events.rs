// SPDX-License-Identifier: GPL-2.0-only

//! Self-tests of epoll, where user programs cannot look:
//!
//! - **[`end_while_waking`]**: interrupt handlers wake a queue all the time, while a task adds
//!   watches to it and ends them, in each of the three ways. A handler that got to drop the last
//!   reference to a watch would panic (`epoll::Watch` checks that), and one that still used a
//!   watch after its end would put it onto a list that is gone.
//! - **[`races`]**: an event comes while a file is added, changed, looked at, removed or closed.
//!   The program `epoll_race` does the same, but without system calls in between far more
//!   rounds fit into the same time, and the two sides meet more closely.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ochra_frame::arch::{apic, interrupts};

use crate::epoll::{self, Epoll, Interest, mode};
use crate::errno::{EEXIST, EINVAL, ELOOP};
use crate::eventfd::EventFile;
use crate::file::{self, File, OpenFile, events, flags};
use crate::sched::{self, WaitQueue};
use crate::time;
use crate::vfs::Metadata;

static CHECKED: AtomicBool = AtomicBool::new(false);

pub fn finished() -> bool {
    CHECKED.load(Ordering::Acquire)
}

pub fn spawn_tasks() {
    interrupts::set_handler(BELL_VECTOR, |_| BELL.wake_all());
    for _ in 0..RINGERS {
        super::start_in_background("epoll bell", ring);
    }
    super::start_in_background("epoll events", give);
    super::start_in_background("epoll", check);
}

fn check() -> ! {
    nesting();
    event_while_asked();
    closed_while_told();
    let ends = end_while_waking();
    let rounds = races();
    assert_eq!(
        epoll::count(NOBODY),
        0,
        "self-test epoll: watches left over"
    );
    log::info!(
        "self-test epoll: ok ({ends} watches ended under wake-ups from interrupts, \
         {rounds} races with an event)"
    );
    CHECKED.store(true, Ordering::Release);
    super::end_background_task()
}

fn open(file: Arc<dyn File>) -> Arc<OpenFile> {
    OpenFile::new(file, 0)
}

/// The user that the watches count for: programs may run at the same time, and have some, too.
const NOBODY: u32 = u32::MAX;

fn new_epoll() -> Arc<OpenFile> {
    open(Epoll::new(NOBODY))
}

fn of(file: &OpenFile) -> &Epoll {
    file.file.epoll().expect("it is an epoll")
}

const READ: Interest = Interest {
    events: events::IN,
    data: 7,
};

/// How many events the epoll reports now, up to 8.
fn found(epoll: &OpenFile) -> usize {
    of(epoll).take(8, |_, _| Ok(())).unwrap_or(0)
}

/// Circles and depth, whichever end is joined last. (Linux checks the part above the new epoll
/// only since 6.16, so the user program leaves that out.)
fn nesting() {
    for above in 1..=5 {
        for below in 1..=5 {
            let chain = |length: usize| -> Vec<Arc<OpenFile>> {
                let epolls: Vec<_> = (0..length).map(|_| new_epoll()).collect();
                for pair in epolls.windows(2) {
                    assert_eq!(epoll::add(&pair[0], &pair[1], 1, READ), Ok(()));
                }
                epolls
            };
            let (high, low) = (chain(above), chain(below));
            let (last, first) = (&high[above - 1], &low[0]);
            let expected = if above + below <= 5 {
                Ok(())
            } else {
                Err(ELOOP)
            };
            let joined = epoll::add(last, first, 1, READ);
            assert_eq!(joined, expected, "self-test epoll: {above} on {below}");
            if joined.is_ok() {
                assert_eq!(epoll::add(last, first, 1, READ), Err(EEXIST));
                let circle = epoll::add(&low[below - 1], &high[0], 1, READ);
                assert_eq!(circle, Err(ELOOP), "self-test epoll: a circle");
            }
        }
    }
    // One event may not go more than 10 ways through five epolls.
    let bell = open(Arc::new(Bell));
    let chain: Vec<_> = (0..5).map(|_| new_epoll()).collect();
    for pair in chain[1..].windows(2) {
        assert_eq!(epoll::add(&pair[0], &pair[1], 1, READ), Ok(()));
    }
    let tops: Vec<_> = (0..11).map(|_| new_epoll()).collect();
    for top in &tops {
        assert_eq!(epoll::add(top, &chain[1], 1, READ), Ok(()));
    }
    let joined = epoll::add(&chain[4], &bell, 1, READ);
    assert_eq!(joined, Err(EINVAL), "self-test epoll: 11 ways");
    drop(tops);
    assert_eq!(epoll::add(&chain[4], &bell, 1, READ), Ok(()));
}

/// The tasks that make their CPUs interrupt themselves, and the vector for that.
const RINGERS: u32 = 2;
const BELL_VECTOR: u8 = 0x41;
/// Woken only in the handler of that interrupt.
static BELL: WaitQueue = WaitQueue::new();
static ENOUGH: AtomicBool = AtomicBool::new(false);

fn ring() -> ! {
    while !ENOUGH.load(Ordering::Acquire) {
        apic::send_self_ipi(BELL_VECTOR);
    }
    super::end_background_task()
}

/// A file that is always ready, and whose queue is the bell.
struct Bell;

impl File for Bell {
    fn access_mode(&self) -> u32 {
        flags::O_RDONLY
    }

    fn can_poll(&self) -> bool {
        true
    }

    fn poll(&self) -> u32 {
        events::IN
    }

    fn wait_queues<'a>(&'a self, queues: &mut Vec<&'a WaitQueue>) {
        queues.push(&BELL);
    }

    fn stat(&self) -> Metadata {
        file::nameless_metadata()
    }
}

/// A file whose event comes at the worst moment: right after it was asked and said "nothing".
/// On its own that happens too rarely to wait for it (the time until the asker goes on is shorter
/// than the way of an event), but a timer tick in between is enough.
struct Late {
    ready: AtomicBool,
    queue: WaitQueue,
}

impl Late {
    /// It had an event, and somebody took it.
    fn reset(&self) {
        self.ready.store(false, Ordering::Release);
        self.queue.wake_for(events::READABLE);
    }
}

impl File for Late {
    fn access_mode(&self) -> u32 {
        flags::O_RDONLY
    }

    fn can_poll(&self) -> bool {
        true
    }

    fn poll(&self) -> u32 {
        if self.ready.swap(true, Ordering::AcqRel) {
            return events::IN;
        }
        self.queue.wake_for(events::READABLE);
        0
    }

    fn wait_queues<'a>(&'a self, queues: &mut Vec<&'a WaitQueue>) {
        queues.push(&self.queue);
    }

    fn stat(&self) -> Metadata {
        file::nameless_metadata()
    }
}

/// An event that comes while its file is asked is heard afterwards, whoever asks.
fn event_while_asked() {
    let late = Arc::new(Late {
        ready: AtomicBool::new(false),
        queue: WaitQueue::new(),
    });
    let (epoll, file) = (new_epoll(), open(late.clone()));
    let edge = |events| Interest {
        events: events | mode::EDGE,
        data: 1,
    };
    assert_eq!(epoll::add(&epoll, &file, 1, edge(events::IN)), Ok(()));
    assert_eq!(found(&epoll), 1, "self-test epoll: lost while added");
    late.reset();
    assert_eq!(found(&epoll), 0);
    assert_eq!(found(&epoll), 1, "self-test epoll: lost while looked at");
    late.reset();
    assert_eq!(epoll.file.poll(), 0);
    assert_eq!(found(&epoll), 1, "self-test epoll: lost while polled");
    assert_eq!(of(&epoll).change(&file, 1, edge(events::PRI)), Ok(()));
    late.reset();
    assert_eq!(of(&epoll).change(&file, 1, edge(events::IN)), Ok(()));
    assert_eq!(found(&epoll), 1, "self-test epoll: lost while changed");
}

/// The last descriptor of a file is closed at the very moment when an event of it is told.
fn closed_while_told() {
    let (epoll, bell) = (new_epoll(), open(Arc::new(Bell)));
    assert_eq!(epoll::add(&epoll, &bell, 1, READ), Ok(()));
    let mut bell = Some(bell);
    let told = of(&epoll).take(8, |_, _| {
        bell = None;
        Ok(())
    });
    assert_eq!(told, Ok(1));
    assert_eq!(
        epoll::count(NOBODY),
        0,
        "self-test epoll: back after its end"
    );
}

/// Runs `round` with 1, 2, 3… for `milliseconds`, and returns how often: at least 12 times, as
/// the kinds of rounds take turns, six at most. Only a number of rounds instead would take very
/// long on a machine with one CPU, where the two sides wait for each other's time slices.
fn repeat(milliseconds: u64, mut round: impl FnMut(u32)) -> u32 {
    let end = time::monotonic() + milliseconds * 1_000_000;
    let mut count = 0;
    while count < 12 || time::monotonic() < end {
        count += 1;
        round(count);
    }
    count
}

/// Ends watches while handlers go through the queue that they stand in; returns how many.
fn end_while_waking() -> u32 {
    // Some that stay, so that a wake-up takes a while, and one epoll on another.
    let others: Vec<_> = (0..4)
        .map(|_| (new_epoll(), open(Arc::new(Bell))))
        .collect();
    for (epoll, bell) in &others {
        assert_eq!(epoll::add(epoll, bell, 1, READ), Ok(()));
    }
    let count = repeat(100, |round| {
        let (epoll, outer, bell) = (new_epoll(), new_epoll(), open(Arc::new(Bell)));
        assert_eq!(epoll::add(&outer, &epoll, 1, READ), Ok(()));
        assert_eq!(epoll::add(&epoll, &bell, 1, READ), Ok(()));
        delay(round % 60);
        if round % 2 == 0 {
            assert!(found(&epoll) > 0, "self-test epoll: the bell is not heard");
        }
        match round % 3 {
            0 => {
                assert_eq!(of(&epoll).remove(&bell, 1), Ok(()));
                assert_eq!(found(&epoll), 0, "self-test epoll: heard after its end");
            }
            1 => {
                drop(bell);
                assert_eq!(found(&epoll), 0, "self-test epoll: heard after it closed");
            }
            _ => drop(epoll),
        }
        // At once, and not only when the other side of the watch goes, too: those that stay, and
        // the one on `epoll` if that is still open.
        let left = others.len() as u64 + u64::from(round % 3 != 2);
        assert_eq!(epoll::count(NOBODY), left, "self-test epoll: not ended");
    });
    ENOUGH.store(true, Ordering::Release);
    count
}

fn delay(steps: u32) {
    for _ in 0..steps {
        core::hint::spin_loop();
    }
}

/// The round that the giver is to give an event in, and the last one it did. Then it waits a
/// little first.
static ROUND: AtomicU32 = AtomicU32::new(0);
static GIVEN: AtomicU32 = AtomicU32::new(0);
static DELAY: AtomicU32 = AtomicU32::new(0);
const LAST_ROUND: u32 = u32::MAX;

static COUNTER: ochra_frame::sync::IrqMutex<Option<Arc<EventFile>>> =
    ochra_frame::sync::IrqMutex::new(None);

fn wait_for(value: &AtomicU32, wanted: impl Fn(u32) -> bool) -> u32 {
    // With one CPU the other side needs this one. With more, giving it away would mean to come
    // back only after the time slices of other tasks; much later, it may still be needed.
    let patience = if time::cpus() == 1 { 0 } else { 20_000 };
    let mut spins = 0;
    loop {
        let now = value.load(Ordering::Acquire);
        if wanted(now) {
            return now;
        }
        spins += 1;
        if spins > patience {
            sched::schedule();
        } else {
            core::hint::spin_loop();
        }
    }
}

/// The task that gives the events.
fn give() -> ! {
    let mut last = 0;
    loop {
        let round = wait_for(&ROUND, |round| round != last);
        if round == LAST_ROUND {
            super::end_background_task()
        }
        let counter = COUNTER.lock().clone().expect("set before the first round");
        delay(DELAY.load(Ordering::Relaxed));
        assert_eq!(counter.write(&1u64.to_le_bytes(), true), Ok(8));
        last = round;
        GIVEN.store(round, Ordering::Release);
    }
}

/// Lets an event come at the same time as `action`, or nearly.
fn meanwhile<T>(round: u32, action: impl FnOnce() -> T) -> T {
    let (mine, others) = match round % 120 {
        early @ 0..60 => (0, 60 - early),
        late => (late - 60, 0),
    };
    DELAY.store(others, Ordering::Relaxed);
    ROUND.store(round, Ordering::Release);
    delay(mine);
    let result = action();
    wait_for(&GIVEN, |given| given == round);
    result
}

/// Returns how many races there were.
fn races() -> u32 {
    let edge = Interest {
        events: events::IN | mode::EDGE,
        data: 1,
    };
    let one_shot = Interest {
        events: events::IN | mode::ONE_SHOT,
        data: 1,
    };
    let counter = EventFile::new(0, false);
    *COUNTER.lock() = Some(counter.clone());
    let kept = (new_epoll(), open(counter.clone()));
    let count = repeat(200, |round| {
        let (epoll, file) = (new_epoll(), open(counter.clone()));
        let interest = if round % 2 == 0 { edge } else { READ };
        // What must be found after both sides are done.
        let (heard, what) = match round % 6 {
            0 => {
                assert_eq!(
                    meanwhile(round, || epoll::add(&epoll, &file, 1, interest)),
                    Ok(())
                );
                (found(&epoll) == 1, "added")
            }
            1 => {
                let nothing = Interest { events: 0, data: 1 };
                assert_eq!(epoll::add(&epoll, &file, 1, nothing), Ok(()));
                let changed = meanwhile(round, || of(&epoll).change(&file, 1, one_shot));
                assert_eq!(changed, Ok(()));
                (found(&epoll) == 1 && found(&epoll) == 0, "changed")
            }
            2 => {
                // On the ready list, but not ready any more.
                assert_eq!(epoll::add(&epoll, &file, 1, edge), Ok(()));
                assert_eq!(counter.write(&1u64.to_le_bytes(), true), Ok(8));
                empty(&counter);
                let meanwhile = meanwhile(round, || found(&epoll));
                (meanwhile == 1 || found(&epoll) == 1, "looked at")
            }
            3 => {
                assert_eq!(epoll::add(&epoll, &file, 1, interest), Ok(()));
                assert_eq!(meanwhile(round, || of(&epoll).remove(&file, 1)), Ok(()));
                (found(&epoll) == 0, "removed")
            }
            4 => {
                assert_eq!(epoll::add(&epoll, &file, 1, interest), Ok(()));
                meanwhile(round, || drop(file));
                (found(&epoll) == 0, "closed")
            }
            _ => {
                // The same event goes to an epoll that stays, and through a chain.
                let (kept, _) = &kept;
                assert_eq!(epoll::add(kept, &epoll, round, edge), Ok(()));
                let added = meanwhile(round, || epoll::add(&epoll, &file, 1, interest));
                assert_eq!(added, Ok(()));
                (
                    found(kept) == 1 && found(&epoll) == 1,
                    "added below another",
                )
            }
        };
        assert!(
            heard,
            "self-test epoll: round {round}, {what}: wrong events"
        );
        empty(&counter);
    });
    ROUND.store(LAST_ROUND, Ordering::Release);
    *COUNTER.lock() = None;
    count
}

/// Reads what the counter has.
fn empty(counter: &EventFile) {
    let _ = counter.read(&mut [0; 8], true);
}
