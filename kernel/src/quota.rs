// SPDX-License-Identifier: GPL-2.0-only

//! How much of the kernel's memory a user may fill with what nobody has read yet.
//!
//! What waits in a pipe or a socket is in the kernel's memory, not in that of a program. So nobody is killed
//! for it when memory runs out, and without a limit one program could leave nothing for all the
//! others. Linux has two limits for it, and so has OchraOS:
//!
//! - Above the **soft** one ([`Limit::Soft`]) everything goes on, but new pipes are small, and
//!   only a little waits in each socket.
//! - Above the **hard** one ([`Limit::Hard`]) there are no new pipes and sockets, and nothing more
//!   goes into those there are. On Linux it is off at first. Here it is on: a user can have so
//!   many processes, each with so many descriptors, that the little alone would take all the
//!   memory.
//!
//! Linux has them only for pipes. Here both count together. A pipe counts as much as it can hold,
//! as on Linux, and it stays as it was made. A socket counts what is in it: there are many more of
//! them, and most are empty.
//!
//! Root has no limits. What a pipe takes counts for the user who made it, for as long as it is
//! there: whoever writes to it, whoever has it by now (`fork`), and whoever its maker has become
//! since (`setuid`). It is the real user ID, as on Linux: a set-user-ID program counts for the
//! user who has started it.
//!
//! At the hard limit programs get errors that they may not expect, and it may be another program
//! of the user that is the reason. So the log says which one has the most ([`tell_limit`]).

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use log::warn;
use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames;
use ochra_frame::sync::IrqMutex;

use crate::errno::Errno;
use crate::file::{OpenFile, events};
use crate::logger::Foreign;
use crate::process::{self, Process};
use crate::sched::WaitQueue;
use crate::time::{self, NANOSECONDS_PER_SECOND};

/// How far a user may go.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Soft,
    Hard,
    /// For root, and for giving back.
    None,
    /// So many pages. For the self-test: the others can change while it runs.
    #[cfg(feature = "selftest")]
    Pages(u64),
}

/// A limit that root can set, in pages; 0 for none.
struct Setting {
    /// [`UNSET`] until somebody needs it.
    pages: AtomicU64,
    /// At first it is this much, or the part of the memory that `fraction` says, if that is less.
    most_at_first: u64,
    fraction: u64,
}

const UNSET: u64 = u64::MAX;

/// 64 MiB, as on Linux, but at most an eighth of the memory.
static SOFT: Setting = Setting::new(16_384, 8);
/// 256 MiB, and at most a quarter of the memory.
static HARD: Setting = Setting::new(65_536, 4);

impl Setting {
    const fn new(most_at_first: u64, fraction: u64) -> Self {
        Self {
            pages: AtomicU64::new(UNSET),
            most_at_first,
            fraction,
        }
    }

    fn get(&self) -> u64 {
        let pages = self.pages.load(Ordering::Relaxed);
        if pages != UNSET {
            return pages;
        }
        let first = (frames::stats().total / self.fraction).clamp(1, self.most_at_first);
        let set = self
            .pages
            .compare_exchange(UNSET, first, Ordering::Relaxed, Ordering::Relaxed);
        // Root may have been faster.
        set.map_or_else(|other| other, |_| first)
    }

    fn set(&self, pages: u64) {
        self.pages.store(pages, Ordering::Relaxed);
    }

    fn allows(&self, pages: u64) -> bool {
        let most = self.get();
        most == 0 || pages <= most
    }
}

impl Limit {
    fn allows(self, pages: u64) -> bool {
        match self {
            Self::Soft => SOFT.allows(pages) && HARD.allows(pages),
            Self::Hard => HARD.allows(pages),
            Self::None => true,
            #[cfg(feature = "selftest")]
            Self::Pages(most) => pages <= most,
        }
    }
}

/// `/proc/sys/fs/pipe-user-pages-soft`.
pub fn soft() -> u64 {
    SOFT.get()
}

pub fn set_soft(pages: u64) -> Result<(), Errno> {
    SOFT.set(pages);
    // Who waits is not to wait for a limit that is no longer there.
    for account in Account::all() {
        let pages = account.pages.lock();
        account.judge(*pages);
        drop(pages);
        account.tell();
    }
    Ok(())
}

/// `/proc/sys/fs/pipe-user-pages-hard`.
pub fn hard() -> u64 {
    HARD.get()
}

pub fn set_hard(pages: u64) -> Result<(), Errno> {
    HARD.set(pages);
    Ok(())
}

/// What one user has. It is there as long as there is a [`Share`] in it.
pub struct Account {
    user: u32,
    pages: IrqMutex<u64>,
    /// It is above the soft limit, or was and is not yet well below. Changes under the lock of
    /// `pages`.
    tight: AtomicBool,
    /// That has ended, and those in `relieved` do not know it yet.
    news: AtomicBool,
    /// Those who wait for room in a socket. It may come from any other one of the same user.
    relieved: WaitQueue,
}

static ACCOUNTS: IrqMutex<BTreeMap<u32, Weak<Account>>> = IrqMutex::new(BTreeMap::new());

impl Account {
    fn of(user: u32) -> Arc<Self> {
        let mut accounts = ACCOUNTS.lock();
        if let Some(account) = accounts.get(&user).and_then(Weak::upgrade) {
            return account;
        }
        let account = Arc::new(Self {
            user,
            pages: IrqMutex::new(0),
            tight: AtomicBool::new(false),
            news: AtomicBool::new(false),
            relieved: WaitQueue::new(),
        });
        accounts.insert(user, Arc::downgrade(&account));
        account
    }

    pub fn user(&self) -> u32 {
        self.user
    }

    /// Everybody's.
    fn all() -> Vec<Arc<Self>> {
        // They go outside the lock: the last reference may be among them by then.
        ACCOUNTS.lock().values().filter_map(Weak::upgrade).collect()
    }

    /// For whoever has just changed `pages`, and still has the lock. It ends only at three
    /// quarters of the limit: everybody who waits is woken then, and that must not happen for
    /// every message when a user is just at the limit.
    fn judge(&self, pages: u64) {
        let was = self.tight.load(Ordering::Relaxed);
        let soft = SOFT.get();
        let most = if was { soft / 4 * 3 } else { soft };
        let is = soft != 0 && pages > most;
        self.tight.store(is, Ordering::Relaxed);
        if was && !is {
            self.news.store(true, Ordering::Relaxed);
        }
    }

    /// Tells those who wait for room in a socket, if there is some again. [`Share::set`] cannot do
    /// it: its caller has the lock of a file, and nobody wakes others under one
    /// (`docs/events.md`, "Locks"). So this is for after it, wherever less may count than before.
    pub fn tell(&self) {
        if self.news.load(Ordering::Relaxed) && self.news.swap(false, Ordering::Relaxed) {
            self.relieved.wake_for(events::WRITABLE);
        }
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        // Every share has given back what it had.
        debug_assert_eq!(*self.pages.lock(), 0, "pages that count for nobody");
        let mut accounts = ACCOUNTS.lock();
        // There may be a new one for the same user already.
        if accounts
            .get(&self.user)
            .is_some_and(|account| account.strong_count() == 0)
        {
            accounts.remove(&self.user);
        }
    }
}

/// What one pipe counts for its user. It gives everything back when it goes, whichever way that
/// happens, so nobody else has to remember.
pub struct Share {
    account: Arc<Account>,
    pages: u64,
}

impl Share {
    /// Nothing yet, for `user`.
    pub fn new(user: u32) -> Self {
        Self {
            account: Account::of(user),
            pages: 0,
        }
    }

    /// From now on it is `pages`. Returns whether that is so: more only if the user stays within
    /// `limit`, less always.
    pub fn set(&mut self, pages: u64, limit: Limit) -> bool {
        let mut all = self.account.pages.lock();
        let changed = *all - self.pages + pages;
        if pages > self.pages && !limit.allows(changed) {
            return false;
        }
        *all = changed;
        self.pages = pages;
        self.account.judge(changed);
        true
    }

    /// For [`File::kept`](crate::file::File::kept), by the pipe or pair at address `what`.
    pub fn kept(&self, what: usize) -> Kept {
        Kept {
            user: self.account.user,
            pages: self.pages,
            what,
        }
    }

    /// Whether the user has too much for more than a little in each socket.
    pub fn is_tight(&self) -> bool {
        self.account.tight.load(Ordering::Relaxed)
    }

    /// Who waits here hears when that ends.
    pub fn relieved(&self) -> &WaitQueue {
        &self.account.relieved
    }

    /// For [`Account::tell`].
    pub fn account(&self) -> &Arc<Account> {
        &self.account
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.set(0, Limit::None);
        self.account.tell();
    }
}

/// What a file keeps in the kernel's memory for a user.
pub struct Kept {
    pub user: u32,
    pub pages: u64,
    /// The same for both ends of a pipe or a pair of sockets, and different for each of them.
    pub what: usize,
}

/// Says in the log that `user` is at the hard limit, and which program has the most of it: at most
/// once a minute for each user, as a program may try again and again.
///
/// It looks at the files of every process, so its caller must not hold a lock.
pub fn tell_limit(user: u32) {
    const PAUSE: u64 = 60 * NANOSECONDS_PER_SECOND;
    /// Until when nothing more is said about a user. Each has a time of their own: else who is at
    /// the limit all the time would hide everybody else.
    static QUIET: IrqMutex<BTreeMap<u32, u64>> = IrqMutex::new(BTreeMap::new());

    let now = time::monotonic();
    {
        let mut quiet = QUIET.lock();
        quiet.retain(|_, until| *until > now);
        if quiet.contains_key(&user) {
            return;
        }
        quiet.insert(user, now + PAUSE);
    }
    let kilobytes = |pages| pages * FRAME_SIZE / 1024;
    let all = kilobytes(pages_of(user));
    let most = process::matching(|process| process.exit().is_none())
        .into_iter()
        .map(|process| (kept_by(&process, user), process))
        .max_by_key(|(pages, _)| *pages);
    match most {
        Some((pages, process)) if pages > 0 => warn!(
            "user {user} is at the limit for pipes and sockets, {all} kB: {} has the most, {} kB \
             (process {})",
            Foreign(&process.name()),
            kilobytes(pages),
            process.id,
        ),
        // Whoever had them has ended meanwhile.
        _ => warn!("user {user} is at the limit for pipes and sockets, {all} kB"),
    }
}

/// How many pages that count for `user` the files of `process` keep. Others may have the same ones.
fn kept_by(process: &Process, user: u32) -> u64 {
    // They are not asked under the lock, which would keep interrupts off for long.
    let files: Vec<Arc<OpenFile>> = process
        .files
        .lock()
        .descriptors()
        .map(|(_, descriptor)| descriptor.file.clone())
        .collect();
    // Both ends, and every copy of them, are one pipe or one pair.
    let all: BTreeMap<usize, u64> = files
        .iter()
        .filter_map(|file| file.file.kept())
        .filter(|kept| kept.user == user)
        .map(|kept| (kept.what, kept.pages))
        .collect();
    all.values().sum()
}

/// How many pages count for `user`.
pub fn pages_of(user: u32) -> u64 {
    let account = ACCOUNTS.lock().get(&user).and_then(Weak::upgrade);
    account.map_or(0, |account| *account.pages.lock())
}

/// The user with the most, and how many pages that is. For the log when memory runs out; who is
/// to answer for it comes with the OOM killer (stage 4, P5).
pub fn largest() -> Option<(u32, u64)> {
    Account::all()
        .iter()
        .map(|account| (account.user, *account.pages.lock()))
        .max_by_key(|(_, pages)| *pages)
}
