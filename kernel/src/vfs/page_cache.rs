// SPDX-License-Identifier: GPL-2.0-only

//! The page cache: a regular file's contents in 4 KiB pages, by page number.
//!
//! Reads and writes of a file go through it: a page that is not cached is first filled by
//! the filesystem (`Inode::read_page`: from the disk, or zeros for a tmpfs hole). `mmap` maps
//! the very same frames into programs, so a program that maps a file and one that reads it
//! see the same bytes.
//!
//! **Dirty pages.** A changed page is marked dirty until the filesystem writes it back
//! ([`PageCache::write_back`]; ext4 does on `fsync`, `sync` and every few seconds). `write`
//! marks it itself. A program that writes through `MAP_SHARED` memory tells nobody, so its
//! page table entry is read-only at first: the write faults, the kernel marks the page and
//! only then allows writing (`crate::memory::files`). Writing back takes the right away again
//! before it copies the page, so the next write is noticed too.
//!
//! **Clean pages of a file on a disk** can be read again, so they go when memory is short
//! (`evict`). The pages of a tmpfs are the file itself: they stay.
//!
//! **Locks**, in the order they are taken: [`PageCache::lock_writes`], then the memory lock of
//! a process, then `pages`. A process's memory lock is never held while waiting for a disk, and
//! `pages` may be (a page is read under it), so with a memory lock held `pages` is only
//! *tried* ([`PageCache::cached_now`]).
//!
//! The file's size lives in its metadata, not here: these functions only move bytes.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::{self, Reserve, SharedFrame};
use ochra_frame::sync::IrqMutex;

use super::{Inode, evict};
use crate::errno::{ENOMEM, ENOSPC, ETXTBSY, Errno};
use crate::memory::{self, AddressSpace};
use crate::pressure;
use crate::sched::{Mutex, MutexGuard};

pub(super) const PAGE: u64 = FRAME_SIZE;
const ZEROS: [u8; PAGE as usize] = [0; PAGE as usize];

/// How many pages of files on disks, and of files in memory, are cached; and how many of them
/// are dirty.
static ON_DISK: AtomicU64 = AtomicU64::new(0);
static IN_MEMORY: AtomicU64 = AtomicU64::new(0);
static DIRTY: AtomicU64 = AtomicU64::new(0);

/// How many pages are cached, for `/proc/meminfo`.
pub struct Stats {
    pub on_disk: u64,
    pub in_memory: u64,
    pub dirty: u64,
}

pub fn stats() -> Stats {
    Stats {
        on_disk: ON_DISK.load(Ordering::Relaxed),
        in_memory: IN_MEMORY.load(Ordering::Relaxed),
        dirty: DIRTY.load(Ordering::Relaxed),
    }
}

/// Whether so much of the memory is dirty that whoever makes more has to write some back
/// first. Dirty pages cannot be evicted, so without a limit a fast writer would fill the
/// memory with them. A fifth, as Linux's `vm.dirty_ratio`.
pub fn too_much_dirty() -> bool {
    DIRTY.load(Ordering::Relaxed) > frames::stats().total / 5
}

/// What a file's pages stand for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backing {
    /// Data on a disk: a clean page can be dropped and read again.
    Disk,
    /// Nothing else (tmpfs): the pages are the file.
    Memory,
}

/// One cached page.
pub struct Page {
    frame: SharedFrame,
    backing: Backing,
    /// Changed since it was last written back. Never set for a file in memory.
    pub(super) dirty: AtomicBool,
    /// Used since the last look of `evict`.
    pub(super) used: AtomicBool,
    /// No longer part of the file (truncated). Whoever still holds the page may read it, but
    /// must not map it any more.
    gone: AtomicBool,
}

impl Page {
    fn new(frame: SharedFrame, backing: Backing) -> Arc<Self> {
        Self::counter(backing).fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            frame,
            backing,
            dirty: AtomicBool::new(false),
            used: AtomicBool::new(true),
            gone: AtomicBool::new(false),
        })
    }

    fn counter(backing: Backing) -> &'static AtomicU64 {
        match backing {
            Backing::Disk => &ON_DISK,
            Backing::Memory => &IN_MEMORY,
        }
    }

    pub fn frame(&self) -> &SharedFrame {
        &self.frame
    }

    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }

    /// The page has changed, or is about to (a program may write to it from now on).
    pub fn mark_dirty(&self) {
        // Release: whoever clears the flag then sees the bytes written before.
        if self.backing == Backing::Disk && !self.dirty.swap(true, Ordering::Release) {
            DIRTY.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn mark_clean(&self) {
        if self.dirty.swap(false, Ordering::Acquire) {
            DIRTY.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        self.mark_clean();
        Self::counter(self.backing).fetch_sub(1, Ordering::Relaxed);
    }
}

/// Why a page of a file cannot be had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageError {
    /// The file ends before it.
    PastEnd,
    NoMemory,
    /// The filesystem could not read it.
    Failed(Errno),
}

/// What for, and so for whose memory, a page is brought in.
#[derive(Clone, Copy)]
pub enum Purpose {
    /// `read` and `write`: they can fail, and so leave some memory free for page faults.
    Copy,
    /// A page fault: only for pages inside the file, with memory down to this reserve.
    Fault(Reserve),
}

/// The address spaces that may map pages of a file.
#[derive(Default)]
struct Users {
    /// With increasing numbers, in the order they came. A forked child comes after its
    /// parent, so whoever goes through the list in order cannot miss it: either the parent's
    /// page was unmapped before the fork, or the child is still ahead in the list.
    list: Vec<User>,
    /// The number of the newest user.
    newest: u64,
    /// How many visits to all users there have been (`memory::for_each_user`).
    rounds: u64,
}

struct User {
    number: u64,
    space: Weak<AddressSpace>,
    /// The last round that has been here, or had been at the parent before the `fork`: what
    /// it did there, the child has inherited. Without this, programs that fork faster than
    /// the round goes on would keep it busy forever.
    round: u64,
}

/// A file's cached pages.
pub struct PageCache {
    /// Names the cache for `evict`.
    pub(super) id: u64,
    backing: Backing,
    pub(super) pages: Mutex<BTreeMap<u64, Arc<Page>>>,
    /// How many `pages` there are, for a file in memory (one on a disk loses some in `evict`).
    held: AtomicU64,
    /// Held across a write and its size change, so appends and truncates do not interleave;
    /// and while a page becomes dirty, so none does during [`write_back`](Self::write_back).
    writes: Mutex<()>,
    users: IrqMutex<Users>,
    /// Above 0: how many have the file open for writing. Below 0: how many run it as a
    /// program. Never both (`ETXTBSY`), as Linux's `i_writecount`.
    writers: AtomicI32,
}

impl PageCache {
    pub fn new(backing: Backing) -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let cache = Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            backing,
            pages: Mutex::new(BTreeMap::new()),
            held: AtomicU64::new(0),
            writes: Mutex::new(()),
            users: IrqMutex::new(Users::default()),
            writers: AtomicI32::new(0),
        });
        if backing == Backing::Disk {
            evict::register(&cache);
        }
        cache
    }

    pub fn backing(&self) -> Backing {
        self.backing
    }

    /// Serialises the writers of the file (`write`, `truncate`) with their size updates.
    pub fn lock_writes(&self) -> MutexGuard<'_, ()> {
        self.writes.lock()
    }

    /// How many pages a file in memory has. Without the lock: whoever holds it may ask an inode
    /// for its metadata, which this is part of.
    pub fn held(&self) -> u64 {
        self.held.load(Ordering::Relaxed)
    }

    /// The first page from `index` on that is cached, or (`missing`) that is not.
    pub fn find(&self, index: u64, missing: bool) -> Option<u64> {
        let pages = self.pages.lock();
        let mut cached = pages.range(index..).map(|(&index, _)| index);
        if missing {
            return (index..).find(|&index| cached.next() != Some(index));
        }
        cached.next()
    }

    /// Page `index` if it is cached and nobody is busy with the cache. Never waits.
    pub fn cached_now(&self, index: u64) -> Option<Arc<Page>> {
        let page = self.pages.try_lock()?.get(&index)?.clone();
        page.used.store(true, Ordering::Relaxed);
        Some(page)
    }

    /// Page `index` of `inode`'s file, filled by the filesystem if it was not cached.
    pub fn page(
        &self,
        inode: &dyn Inode,
        index: u64,
        purpose: Purpose,
    ) -> Result<Arc<Page>, PageError> {
        let cached = |pages: &BTreeMap<u64, Arc<Page>>| {
            let page = pages.get(&index)?;
            page.used.store(true, Ordering::Relaxed);
            Some(page.clone())
        };
        if let Some(page) = cached(&self.pages.lock()) {
            return Ok(page);
        }
        // Before the lock: making room may take pages out of this very cache.
        let frame = match purpose {
            Purpose::Copy => pressure::frame_for_copy(),
            Purpose::Fault(reserve) => frames::allocate_from(reserve),
        };
        let mut frame = frame.ok_or(PageError::NoMemory)?;
        let mut pages = self.pages.lock();
        if let Some(page) = cached(&pages) {
            return Ok(page);
        }
        // Looked up under the lock: `truncate` sets the size first and takes the pages out
        // after that, so a page past the new end cannot come back.
        if matches!(purpose, Purpose::Fault(_)) && index >= inode.metadata().size.div_ceil(PAGE) {
            return Err(PageError::PastEnd);
        }
        inode
            .read_page(index, &mut frame)
            .map_err(PageError::Failed)?;
        let page = Page::new(frame.into(), self.backing);
        pages.insert(index, page.clone());
        self.held.store(pages.len() as u64, Ordering::Relaxed);
        Ok(page)
    }

    /// The errno for `read` and `write`. A full tmpfs is "no space", as Linux reports it.
    fn errno(&self, error: PageError) -> Errno {
        match (error, self.backing) {
            (PageError::Failed(errno), _) => errno,
            (_, Backing::Memory) => ENOSPC,
            (_, Backing::Disk) => ENOMEM,
        }
    }

    /// Copies the file's bytes from `offset` into `buffer`, up to the file's `size`; returns
    /// how many.
    pub fn read(
        &self,
        inode: &dyn Inode,
        offset: u64,
        buffer: &mut [u8],
        size: u64,
    ) -> Result<usize, Errno> {
        let end = size.min(offset.saturating_add(buffer.len() as u64));
        let mut position = offset;
        while position < end {
            let within = (position % PAGE) as usize;
            let count = ((PAGE - within as u64).min(end - position)) as usize;
            let done = (position - offset) as usize;
            let buffer = &mut buffer[done..done + count];
            match self.page(inode, position / PAGE, Purpose::Copy) {
                Ok(page) => page.frame.read_bytes(within, buffer),
                Err(PageError::NoMemory) if self.backing == Backing::Disk => {
                    self.read_uncached(inode, position / PAGE, within, buffer)?;
                }
                Err(error) => return Err(self.errno(error)),
            }
            position += count as u64;
        }
        Ok((end.saturating_sub(offset)) as usize)
    }

    /// Reads a part of page `index` without keeping the page, for when there is no memory to
    /// cache it: programs do not expect `read` to fail for that. The frame comes from the
    /// reserve, but only one at a time, for the whole system.
    fn read_uncached(
        &self,
        inode: &dyn Inode,
        index: u64,
        within: usize,
        buffer: &mut [u8],
    ) -> Result<(), Errno> {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _turn = ONE_AT_A_TIME.lock();
        let mut frame = frames::allocate_from(Reserve::All).ok_or(ENOMEM)?;
        let pages = self.pages.lock();
        if let Some(page) = pages.get(&index) {
            page.frame.read_bytes(within, buffer);
            return Ok(());
        }
        // Under the lock, so that nobody caches the page and changes it meanwhile.
        inode.read_page(index, &mut frame)?;
        SharedFrame::from(frame).read_bytes(within, buffer);
        Ok(())
    }

    /// Makes sure that page `index` is cached: a hole of a file in memory becomes zeros that
    /// take room.
    pub fn bring(&self, inode: &dyn Inode, index: u64) -> Result<(), Errno> {
        self.page(inode, index, Purpose::Copy)
            .map(drop)
            .map_err(|error| self.errno(error))
    }

    /// Copies `data` into the file at `offset`; returns how many bytes went in (fewer only
    /// when memory runs out after some did). The caller holds the write lock (except at boot)
    /// and updates the size.
    pub fn write(&self, inode: &dyn Inode, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        let mut done = 0;
        while done < data.len() {
            let position = offset + done as u64;
            let within = (position % PAGE) as usize;
            let count = (PAGE as usize - within).min(data.len() - done);
            let page = match self.page(inode, position / PAGE, Purpose::Copy) {
                Ok(page) => page,
                Err(_) if done > 0 => break,
                Err(error) => return Err(self.errno(error)),
            };
            page.frame.write_bytes(within, &data[done..done + count]);
            page.mark_dirty();
            done += count;
        }
        Ok(done)
    }

    /// Hands every dirty page to `store(index, bytes)` and marks it clean. Bytes past the end
    /// of the file (a program can write some, in the last page of a mapping) go as zeros.
    ///
    /// Nobody can make a page dirty meanwhile: `write` needs the write lock, held here, and so
    /// does a program that wants to write to a page it maps, once the right to is taken away.
    /// The lock is returned, so the caller can note that the file is clean while it is.
    pub fn write_back(
        &self,
        inode: &dyn Inode,
        store: &mut dyn FnMut(u64, &[u8]),
    ) -> MutexGuard<'_, ()> {
        let writes = self.lock_writes();
        let mut bytes = alloc::vec![0; PAGE as usize];
        let mut next = 0;
        loop {
            let dirty = self.dirty_pages(next);
            let Some((last, _)) = dirty.last() else {
                return writes;
            };
            if next == 0 {
                memory::write_protect_file(self);
            }
            next = last + 1;
            for (index, page) in dirty {
                page.mark_clean();
                page.frame.read_bytes(0, &mut bytes);
                let in_file = inode.metadata().size.saturating_sub(index * PAGE);
                if in_file < PAGE {
                    bytes[in_file as usize..].fill(0);
                }
                store(index, &bytes);
            }
        }
    }

    /// Some of the dirty pages from `first` on, by index. Not all at once: the list takes
    /// memory, and writing back is what frees some.
    fn dirty_pages(&self, first: u64) -> Vec<(u64, Arc<Page>)> {
        const AT_ONCE: usize = 128;
        self.pages
            .lock()
            .range(first..)
            .filter(|(_, page)| page.dirty.load(Ordering::Relaxed))
            .take(AT_ONCE)
            .map(|(index, page)| (*index, page.clone()))
            .collect()
    }

    /// The file's size went from `old` to `new` bytes: pages past the new end go, also from
    /// the programs that map them (their next access is a `SIGBUS`), and what is in memory
    /// after the end is zeroed, so growing the file shows zeros and not old bytes. The caller
    /// holds the write lock.
    pub fn truncate(&self, old: u64, new: u64) {
        self.zero_after(old.min(new));
        if new < old {
            self.remove(new.div_ceil(PAGE)..u64::MAX, true);
        }
    }

    /// Zeroes the rest of the page that the byte `end` is in, if it is cached.
    pub fn zero_after(&self, end: u64) {
        let within = (end % PAGE) as usize;
        if within != 0
            && let Some(page) = self.pages.lock().get(&(end / PAGE))
        {
            page.frame
                .write_bytes(within, &ZEROS[..PAGE as usize - within]);
        }
    }

    /// Takes the pages in `range` out of the file: they read as zeros from now on (if the
    /// file, which is in memory, still reaches there). `copies`: programs also lose the
    /// private copies they made of them. The caller holds the write lock.
    pub fn remove(&self, range: core::ops::Range<u64>, copies: bool) {
        let removed = {
            let mut pages = self.pages.lock();
            let mut removed = pages.split_off(&range.start);
            pages.append(&mut removed.split_off(&range.end));
            self.held.store(pages.len() as u64, Ordering::Relaxed);
            for page in removed.values() {
                // Before the programs' page tables are gone through: a fault that is under way
                // sees this, or its page is found there.
                page.gone.store(true, Ordering::Release);
            }
            removed
        };
        memory::unmap_file(self, range, &|index, frame| {
            copies
                || removed
                    .get(&index)
                    .is_some_and(|page| page.frame.address() == frame)
        });
    }

    /// `space` may map pages of the file from now on. The caller holds its memory lock, and
    /// for a forked child also that of its `parent`.
    pub fn add_user(
        &self,
        space: &Arc<AddressSpace>,
        parent: Option<&AddressSpace>,
    ) -> Result<(), Errno> {
        let mut users = self.users.lock();
        let users = &mut *users;
        users.list.retain(|user| user.space.strong_count() > 0);
        let find = |space: *const AddressSpace| {
            let mut list = users.list.iter();
            list.find(|user| user.space.as_ptr() == space)
        };
        if find(Arc::as_ptr(space)).is_some() {
            return Ok(());
        }
        let round = match parent {
            Some(parent) => find(parent).map_or(0, |parent| parent.round),
            // It maps nothing of the file yet, so the round under way has nothing to do here.
            None => users.rounds,
        };
        users.list.try_reserve(1).map_err(|_| ENOMEM)?;
        users.newest += 1;
        users.list.push(User {
            number: users.newest,
            space: Arc::downgrade(space),
            round,
        });
        Ok(())
    }

    /// Starts a round of visits to all users; returns its number. The caller holds the write
    /// lock until the end, so there is only one round at a time.
    pub fn start_round(&self) -> u64 {
        let mut users = self.users.lock();
        users.rounds += 1;
        users.rounds
    }

    /// The first address space after number `after` that may map pages of the file and that
    /// `round` has not been to.
    pub fn next_user(&self, after: u64, round: u64) -> Option<(u64, Arc<AddressSpace>)> {
        let users = self.users.lock();
        let first = users.list.partition_point(|user| user.number <= after);
        users.list[first..]
            .iter()
            .filter(|user| user.round < round)
            .find_map(|user| Some((user.number, user.space.upgrade()?)))
    }

    /// `round` has been to the user with this number. The caller holds its memory lock.
    pub fn visited(&self, number: u64, round: u64) {
        let mut users = self.users.lock();
        if let Ok(at) = users.list.binary_search_by_key(&number, |user| user.number) {
            users.list[at].round = round;
        }
    }

    /// The number of the newest user.
    pub fn newest_user(&self) -> u64 {
        self.users.lock().newest
    }

    /// Opens the file for writing: `ETXTBSY` while it runs as a program.
    pub fn write_access(self: &Arc<Self>) -> Result<WriteAccess, Errno> {
        self.change_writers(|writers| (writers >= 0).then_some(writers + 1))?;
        Ok(WriteAccess(self.clone()))
    }

    /// Runs the file as a program: `ETXTBSY` while someone has it open for writing.
    pub fn deny_write(self: &Arc<Self>) -> Result<DenyWrite, Errno> {
        self.change_writers(|writers| (writers <= 0).then_some(writers - 1))?;
        Ok(DenyWrite(self.clone()))
    }

    fn change_writers(&self, change: impl FnMut(i32) -> Option<i32>) -> Result<(), Errno> {
        self.writers
            .try_update(Ordering::AcqRel, Ordering::Acquire, change)
            .map(|_| ())
            .map_err(|_| ETXTBSY)
    }
}

/// The file is open for writing as long as this exists.
pub struct WriteAccess(Arc<PageCache>);

impl Drop for WriteAccess {
    fn drop(&mut self) {
        self.0.writers.fetch_sub(1, Ordering::Release);
    }
}

/// The file runs as a program as long as this exists: nobody may open it for writing.
pub struct DenyWrite(Arc<PageCache>);

impl Clone for DenyWrite {
    fn clone(&self) -> Self {
        // `self` keeps the number below 0, so nobody has the file open for writing.
        self.0.writers.fetch_sub(1, Ordering::Relaxed);
        Self(self.0.clone())
    }
}

impl Drop for DenyWrite {
    fn drop(&mut self) {
        self.0.writers.fetch_add(1, Ordering::Release);
    }
}
