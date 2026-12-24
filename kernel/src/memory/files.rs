// SPDX-License-Identifier: GPL-2.0-only

//! Files in memory: `mmap` of a file maps the pages of its cache (`vfs::PageCache`) into the
//! program.
//!
//! - `MAP_PRIVATE`: the cache's pages, read-only; a program that writes to one gets its own
//!   copy, like after `fork`. The file never changes.
//! - `MAP_SHARED`: the cache's pages themselves. Writes go to the file, and everyone who maps
//!   or reads it sees them.
//!
//! **A fault that needs a page of a file** may have to wait for the disk. The memory lock of
//! the process is not held meanwhile (writing a file back needs the disk first and then this
//! lock, so that would be a deadlock). So such a fault takes two steps: `Memory::fault` says
//! which page it needs ([`Request`]); without the lock the page is brought in
//! ([`Request::prepare`]); then `Memory::fault` looks at everything again, as it may have
//! changed, and maps the page.
//!
//! **The first write to a shared page** faults too, although the area is writable: that is how
//! the kernel learns that the page is dirty. Before the write is allowed, the page gets its
//! blocks on the disk (a full disk is a `SIGBUS` now, not lost data later), and the file its new
//! modification time. All this happens under the file's write lock, which writing back and
//! truncating also hold.

use alloc::sync::Arc;
use core::ops::Range;

use ochra_frame::mm::frames::{Reserve, SharedFrame};
use ochra_frame::mm::user::UserSpace;
use ochra_frame::mm::{FRAME_SIZE, PhysAddr};

use super::areas::{Area, FilePart};
use super::{AddressSpace, FaultError, Memory};
use crate::errno::{EACCES, EINVAL, EOPNOTSUPP, Errno};
use crate::file::{Mapping, OpenFile, flags};
use crate::fs::tmpfs;
use crate::sched::MutexGuard;
use crate::vfs::{Backing, InodeRef, Page, PageCache, PageError, Purpose, Timestamp};

/// A file that is mapped somewhere.
pub struct MappedFile {
    inode: InodeRef,
    cache: Arc<PageCache>,
    /// The open file, which stays open as long as it is mapped, as on Linux. `None` for shared
    /// anonymous memory: a file in memory that has no name.
    file: Option<Arc<OpenFile>>,
}

impl MappedFile {
    /// `file` for mapping; `None` if it is `/dev/zero`, which gives anonymous memory. `ENODEV`
    /// for files that cannot be mapped.
    pub fn new(file: &Arc<OpenFile>) -> Result<Option<Arc<Self>>, Errno> {
        let Mapping::File(inode) = file.file.mapping()? else {
            return Ok(None);
        };
        let cache = inode.page_cache().ok_or(crate::errno::ENODEV)?.clone();
        Ok(Some(Arc::new(Self {
            inode,
            cache,
            file: Some(file.clone()),
        })))
    }

    /// Shared anonymous memory of `length` bytes.
    pub fn anonymous(length: u64) -> Arc<Self> {
        let (inode, cache) = tmpfs::unlinked_file(length);
        Arc::new(Self {
            inode,
            cache,
            file: None,
        })
    }

    /// Whether both came from one open file, so that neighbours can be one area.
    pub fn is_same(self: &Arc<Self>, other: &Arc<Self>) -> bool {
        match (&self.file, &other.file) {
            (Some(file), Some(other)) => Arc::ptr_eq(file, other),
            _ => Arc::ptr_eq(self, other),
        }
    }

    pub fn inode(&self) -> &InodeRef {
        &self.inode
    }

    pub fn cache(&self) -> &Arc<PageCache> {
        &self.cache
    }

    /// The open file; `None` for shared anonymous memory.
    pub fn open_file(&self) -> Option<&Arc<OpenFile>> {
        self.file.as_ref()
    }

    /// Takes `pages` out of the file (`MADV_REMOVE`), which reads as zeros there then. Only a
    /// file in memory can do that for now.
    pub fn punch(&self, pages: Range<u64>) -> Result<(), Errno> {
        if self.cache.backing() != Backing::Memory {
            return Err(EOPNOTSUPP);
        }
        let _writes = self.cache.lock_writes();
        self.cache.remove(pages, false);
        let now = Timestamp::now();
        self.inode.set_metadata(&mut |metadata| {
            metadata.modified = now;
            metadata.changed = now;
        })
    }
}

/// How `mmap` was asked to map a file.
pub(super) struct Sharing {
    pub shared: bool,
    pub may_write: bool,
}

impl Sharing {
    /// Checks that `file` was opened for what the mapping needs (`man 2 mmap`, `EACCES`).
    pub fn check(file: &OpenFile, shared: bool, writes: bool) -> Result<Self, Errno> {
        let mode = file.file.access_mode();
        let writable = mode != flags::O_RDONLY;
        if (shared && writes && !writable) || mode == flags::O_WRONLY {
            return Err(EACCES);
        }
        Ok(Self {
            shared,
            may_write: !shared || writable,
        })
    }
}

/// A page of a file that a fault needs.
pub(super) struct Request {
    file: Arc<MappedFile>,
    index: u64,
    /// The program is about to write to the shared page.
    write: bool,
}

/// The page, ready to be mapped.
pub(super) struct FilePage<'a> {
    request: &'a Request,
    page: Arc<Page>,
    /// For a page about to be written: nobody writes it back before it is mapped.
    _writes: Option<MutexGuard<'a, ()>>,
}

impl Request {
    pub fn new(part: &FilePart, index: u64, write: bool) -> Self {
        Self {
            file: part.file.clone(),
            index,
            write,
        }
    }

    /// Brings the page in. May wait for the disk: call it without the process's memory lock.
    pub fn prepare(&self, reserve: Reserve) -> Result<FilePage<'_>, FaultError> {
        let MappedFile { inode, cache, .. } = &*self.file;
        let writes = self.write.then(|| cache.lock_writes());
        if self.write {
            // Only as far as the file goes: a mapping never makes it longer.
            let offset = self.index * FRAME_SIZE;
            let length = inode.metadata().size.saturating_sub(offset).min(FRAME_SIZE);
            if length == 0 || inode.reserve(offset, length).ok() != Some(length) {
                return Err(FaultError::Bus);
            }
        }
        let page = cache
            .page(inode.as_ref(), self.index, Purpose::Fault(reserve))
            .map_err(|error| match error {
                PageError::NoMemory => FaultError::NoMemory,
                PageError::PastEnd | PageError::Failed(_) => FaultError::Bus,
            })?;
        if self.write {
            page.mark_dirty();
            let now = Timestamp::now();
            // The time is all that would be lost.
            let _ = inode.set_metadata(&mut |metadata| {
                metadata.modified = now;
                metadata.changed = now;
            });
        }
        Ok(FilePage {
            request: self,
            page,
            _writes: writes,
        })
    }

    /// After the write was allowed: a program that makes pages dirty faster than the disk takes
    /// them writes its file back itself.
    pub fn finish(&self) {
        if self.write && crate::vfs::too_much_dirty() {
            // An error is kept for `fsync` and `msync`.
            let _ = self.file.inode.write_back();
        }
    }
}

impl FilePage<'_> {
    /// The page, if it is the one wanted now and still part of the file.
    pub fn page_for(&self, part: &FilePart, index: u64, write: bool) -> Option<&Arc<Page>> {
        let fits = Arc::ptr_eq(&self.request.file.cache, &part.file.cache)
            && self.request.index == index
            && (self.request.write || !write)
            && !self.page.is_gone();
        fits.then_some(&self.page)
    }
}

/// Called with the page tables, the area's file, the first address, and the pages of the file
/// from there on.
type Visit<'a> = &'a mut dyn FnMut(&UserSpace, &FilePart, u64, Range<u64>);

impl Memory {
    /// Calls `visit` for every place where pages in `range` of the file with this cache may be
    /// mapped.
    fn visit_file(&self, tables: &UserSpace, cache: &PageCache, range: &Range<u64>, visit: Visit) {
        for Area {
            start, end, file, ..
        } in self.areas.iter()
        {
            let Some(part) = file else { continue };
            if !core::ptr::eq(Arc::as_ptr(&part.file.cache), cache) {
                continue;
            }
            let first = part.first.max(range.start);
            let last = (part.first + (end - start) / FRAME_SIZE).min(range.end);
            if first < last {
                let address = start + (first - part.first) * FRAME_SIZE;
                visit(tables, part, address, first..last);
            }
        }
    }
}

/// Which of the pages found should be unmapped: `(page of the file, frame mapped there)`.
type Chosen<'a> = &'a dyn Fn(u64, PhysAddr) -> bool;

fn unmap_chosen(
    space: &AddressSpace,
    memory: &Memory,
    cache: &PageCache,
    range: &Range<u64>,
    chosen: Chosen,
) {
    memory.visit_file(
        &space.tables,
        cache,
        range,
        &mut |tables, _, start, pages| {
            tables.unmap_if(start, pages.end - pages.start, &mut |address, frame| {
                chosen(pages.start + (address - start) / FRAME_SIZE, frame)
            });
        },
    );
}

/// Calls `visit` for every address space that may map pages of the file with this cache, with
/// its memory locked (this waits for the lock). A child forked meanwhile is visited too, unless
/// its parent had been before. The caller holds the file's write lock.
pub fn for_each_user(cache: &PageCache, visit: &mut dyn FnMut(&AddressSpace, &Memory)) {
    let round = cache.start_round();
    let mut last = 0;
    while let Some((number, space)) = cache.next_user(last, round) {
        let memory = space.memory.lock();
        visit(&space, &memory);
        // Before the lock goes: from then on it may fork.
        cache.visited(number, round);
        last = number;
    }
}

/// The same without waiting, for a caller that does not need everyone: skips those that are
/// busy with their memory (the caller may be one), and those that come meanwhile.
pub fn for_each_idle_user(cache: &PageCache, visit: &mut dyn FnMut(&AddressSpace, &Memory)) {
    let newest = cache.newest_user();
    let mut last = 0;
    while let Some((number, space)) = cache.next_user(last, u64::MAX) {
        if number > newest {
            break;
        }
        if let Some(memory) = space.memory.try_lock() {
            visit(&space, &memory);
        }
        last = number;
    }
}

/// Unmaps the pages in `range` of the file with this cache that `chosen` picks, in every
/// process. The caller holds the file's write lock.
pub fn unmap_file(cache: &PageCache, range: Range<u64>, chosen: Chosen) {
    for_each_user(cache, &mut |space, memory| {
        unmap_chosen(space, memory, cache, &range, chosen);
    });
}

/// The same in the processes that [`for_each_idle_user`] finds.
pub fn try_unmap_file(cache: &PageCache, range: Range<u64>, chosen: Chosen) {
    for_each_idle_user(cache, &mut |space, memory| {
        unmap_chosen(space, memory, cache, &range, chosen);
    });
}

/// Takes the right to write to the shared pages of the file with this cache away from every
/// process: whoever writes next asks for it again ([`Request`]). When this returns, no CPU
/// writes to them any more. The caller holds the file's write lock.
pub fn write_protect_file(cache: &PageCache) {
    for_each_user(cache, &mut |space, memory| {
        memory.visit_file(
            &space.tables,
            cache,
            &(0..u64::MAX),
            &mut |tables, part, start, pages| {
                if part.shared {
                    tables.write_protect(start, pages.end - pages.start);
                }
            },
        );
    });
}

/// `msync` flags (`include/uapi/asm-generic/mman-common.h`).
mod sync {
    pub const ASYNC: u64 = 1;
    pub const INVALIDATE: u64 = 2;
    pub const SYNC: u64 = 4;
}

impl AddressSpace {
    /// `msync(address, length, flags)`: with `MS_SYNC`, writes the files mapped shared in the
    /// range to their disks. `MS_ASYNC` only checks, as on Linux: the `writeback` task writes
    /// them soon anyway. Holes give `ENOMEM`, after the rest is done.
    pub fn msync(&self, address: u64, length: u64, flags: u64) -> Result<(), Errno> {
        if flags & !(sync::ASYNC | sync::INVALIDATE | sync::SYNC) != 0
            || !address.is_multiple_of(FRAME_SIZE)
            || flags & sync::ASYNC != 0 && flags & sync::SYNC != 0
        {
            return Err(EINVAL);
        }
        let end = super::page_up(length)
            .and_then(|length| address.checked_add(length))
            .ok_or(crate::errno::ENOMEM)?;
        if flags & sync::SYNC != 0 {
            self.sync_files(address, end)?;
        }
        if address == end || self.memory.lock().areas.covers(address, end) {
            Ok(())
        } else {
            Err(crate::errno::ENOMEM)
        }
    }
}

impl AddressSpace {
    /// Writes the files mapped shared in the range to their disks.
    fn sync_files(&self, start: u64, end: u64) -> Result<(), Errno> {
        let mut cursor = start;
        loop {
            // One at a time: writing takes long, and needs this lock.
            let found = {
                let memory = self.memory.lock();
                let mut areas = memory.areas.within(cursor, end);
                areas
                    .find(|area| area.is_shared())
                    .and_then(|area| Some((area.end, area.file.as_ref()?.file.clone())))
            };
            let Some((next, file)) = found else {
                return Ok(());
            };
            file.inode.sync()?;
            cursor = next;
        }
    }
}

/// The frame of a cached page, for one more page table entry.
pub(super) fn frame_of(page: &Page) -> SharedFrame {
    page.frame().clone()
}
