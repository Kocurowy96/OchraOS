// SPDX-License-Identifier: GPL-2.0-only

//! How much of the kernel's memory a user may fill with what nobody has read yet.
//!
//! What waits in a pipe is in the kernel's memory, not in that of a program. So nobody is killed
//! for it when memory runs out, and without a limit one program could leave nothing for all the
//! others. Linux has two limits for it, and so has OchraOS:
//!
//! - Above the **soft** one ([`Limit::Soft`]) everything goes on, but new pipes are small.
//! - Above the **hard** one ([`Limit::Hard`]) there are no new pipes. On Linux it is off at first.
//!   Here it is on: a user can have so many processes, each with so many descriptors, that the
//!   small pipes alone would take all the memory.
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
use core::sync::atomic::{AtomicU64, Ordering};

use log::warn;
use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames;
use ochra_frame::sync::IrqMutex;

use crate::errno::Errno;
use crate::file::OpenFile;
use crate::process::{self, Process};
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
struct Account {
    user: u32,
    pages: IrqMutex<u64>,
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
        });
        accounts.insert(user, Arc::downgrade(&account));
        account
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
        true
    }

    /// For [`File::kept`](crate::file::File::kept), by the pipe at address `pipe`.
    pub fn kept(&self, pipe: usize) -> Kept {
        Kept {
            user: self.account.user,
            pages: self.pages,
            pipe,
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.set(0, Limit::None);
    }
}

/// What a file keeps in the kernel's memory for a user.
pub struct Kept {
    pub user: u32,
    pub pages: u64,
    /// The same for both ends of a pipe, and different for each pipe.
    pub pipe: usize,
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
            "user {user} is at the limit for pipes, {all} kB: {} has the most, {} kB (process {})",
            process.name_for_log(),
            kilobytes(pages),
            process.id,
        ),
        // Whoever had them has ended meanwhile.
        _ => warn!("user {user} is at the limit for pipes, {all} kB"),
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
    // Both ends, and every copy of them, are one pipe.
    let pipes: BTreeMap<usize, u64> = files
        .iter()
        .filter_map(|file| file.file.kept())
        .filter(|kept| kept.user == user)
        .map(|kept| (kept.pipe, kept.pages))
        .collect();
    pipes.values().sum()
}

/// How many pages count for `user`.
pub fn pages_of(user: u32) -> u64 {
    let account = ACCOUNTS.lock().get(&user).and_then(Weak::upgrade);
    account.map_or(0, |account| *account.pages.lock())
}

/// The user with the most, and how many pages that is. For the log when memory runs out; who is
/// to answer for it comes with the OOM killer (stage 4, P5).
pub fn largest() -> Option<(u32, u64)> {
    // They go outside the lock: the last reference may be among them by then.
    let accounts: Vec<Arc<Account>> = ACCOUNTS.lock().values().filter_map(Weak::upgrade).collect();
    accounts
        .iter()
        .map(|account| (account.user, *account.pages.lock()))
        .max_by_key(|(_, pages)| *pages)
}
