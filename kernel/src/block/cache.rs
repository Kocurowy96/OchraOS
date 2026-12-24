// SPDX-License-Identifier: GPL-2.0-only

//! The block cache: a disk's contents in memory, in 4 KiB pages (see `docs/storage.md`).
//!
//! There is one cache per disk, keyed by byte offset on the disk, so a disk and its
//! partitions always see the same data. A page is read from the disk the first time it is
//! needed; a write only changes the page and marks it dirty. Dirty pages go to the disk on
//! [`Cache::write_back`]: when someone asks (`fsync`, `sync`, `BLKFLSBUF`) and every few
//! seconds from the `writeback` task.
//!
//! Locking: the map of pages is locked only to find or add a page. Each page has a lock of
//! its own, held while it is read from or written to the disk, so a task waiting for one
//! page never holds up requests for others.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use log::warn;

use super::{BlockDevice, DmaBuffer};
use crate::errno::Errno;
use crate::pressure;
use crate::sched::Mutex;

pub const PAGE_SIZE: u64 = 4096;

/// Pages a cache keeps before it drops the ones used longest ago: 8 MiB. Enough for the
/// metadata of a filesystem (P4); reading a whole disk through `/dev` then costs no more.
pub const MAX_PAGES: usize = 2048;

/// The same when memory is short (256 KiB): the pages come from the kernel's reserve then. So
/// many of the last uses also protect a page from [`Cache::evict`].
const MAX_PAGES_WHEN_LOW: usize = 64;

/// The pages of all caches that have their bytes in memory, and how many of those are dirty.
static LOADED: AtomicU64 = AtomicU64::new(0);
static DIRTY: AtomicU64 = AtomicU64::new(0);

/// How many frames all caches have (`Buffers` in `/proc/meminfo`).
pub fn loaded() -> u64 {
    LOADED.load(Ordering::Relaxed)
}

/// How many of them [`Cache::evict`] could free, with `disks` caches.
pub fn evictable(disks: u64) -> u64 {
    loaded().saturating_sub(DIRTY.load(Ordering::Relaxed) + disks * MAX_PAGES_WHEN_LOW as u64)
}

/// When full, a cache drops this part of the pages it may have, not just one: finding the
/// pages used longest ago sorts the whole map, which should not happen on every new page.
const SHRINK_FRACTION: usize = 8;

pub struct Cache {
    disk: Arc<dyn BlockDevice>,
    pages: Mutex<BTreeMap<u64, Arc<Page>>>,
    /// Counts uses, to tell which page was used longest ago.
    clock: AtomicU64,
    /// Pages went to the disk since its last flush: they may be only in the disk's volatile
    /// cache. Without it, [`write_back`](Self::write_back) does not flush, so the
    /// `writeback` task leaves a disk nobody wrote alone.
    unflushed: AtomicBool,
}

struct Page {
    /// The page's bytes; `None` until read from the disk (or fully written).
    data: Mutex<Option<DmaBuffer>>,
    /// Changed in memory, not yet on the disk. Set and cleared with `data` locked; read
    /// without the lock when deciding what to drop.
    dirty: AtomicBool,
    /// The clock when the page was last used.
    last_used: AtomicU64,
}

impl Page {
    fn set_dirty(&self, dirty: bool) {
        match (self.dirty.swap(dirty, Ordering::Relaxed), dirty) {
            (false, true) => DIRTY.fetch_add(1, Ordering::Relaxed),
            (true, false) => DIRTY.fetch_sub(1, Ordering::Relaxed),
            _ => return,
        };
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        self.set_dirty(false);
        // Nobody else has the page any more, so the lock is free.
        if self.data.try_lock().is_some_and(|data| data.is_some()) {
            LOADED.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Cache {
    pub fn new(disk: Arc<dyn BlockDevice>) -> Arc<Self> {
        Arc::new(Self {
            disk,
            pages: Mutex::new(BTreeMap::new()),
            clock: AtomicU64::new(0),
            unflushed: AtomicBool::new(false),
        })
    }

    /// Copies `out.len()` bytes from byte `offset` of the disk into `out`. The caller has
    /// checked that they are on the disk.
    pub fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), Errno> {
        let mut done = 0;
        while done < out.len() {
            let position = offset + done as u64;
            let (index, in_page) = (position / PAGE_SIZE, (position % PAGE_SIZE) as usize);
            let piece = (PAGE_SIZE as usize - in_page).min(out.len() - done);
            let page = self.page(index);
            let mut data = page.data.lock();
            let buffer = self.load(index, &mut data, false)?;
            buffer.read(in_page, &mut out[done..done + piece]);
            done += piece;
        }
        Ok(())
    }

    /// Copies `data` to byte `offset` of the disk, in the cache: the pages become dirty. The
    /// caller has checked that the bytes are on the disk and that it may be written.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), Errno> {
        let mut done = 0;
        while done < data.len() {
            let position = offset + done as u64;
            let (index, in_page) = (position / PAGE_SIZE, (position % PAGE_SIZE) as usize);
            let piece = (PAGE_SIZE as usize - in_page).min(data.len() - done);
            let page = self.page(index);
            let mut page_data = page.data.lock();
            // A write of a whole page needs nothing from the disk.
            let whole = piece == self.page_length(index);
            let buffer = self.load(index, &mut page_data, whole)?;
            buffer.write(in_page, &data[done..done + piece]);
            page.set_dirty(true);
            done += piece;
        }
        Ok(())
    }

    /// Writes every dirty page to the disk, then flushes the disk if anything went to it
    /// since its last flush. Pages that could not be written stay dirty, and the error is
    /// returned.
    pub fn write_back(&self) -> Result<(), Errno> {
        let pages: Vec<(u64, Arc<Page>)> = self
            .pages
            .lock()
            .iter()
            .map(|(index, page)| (*index, page.clone()))
            .collect();
        let mut result = Ok(());
        for (index, page) in pages {
            if let Err(errno) = self.store(index, &page) {
                result = Err(errno);
            }
        }
        // A failed flush is tried again next time.
        if self.unflushed.swap(false, Ordering::AcqRel)
            && let Err(errno) = self.disk.flush()
        {
            self.unflushed.store(true, Ordering::Release);
            result = result.and(Err(errno));
        }
        result
    }

    /// Writes back, then forgets every page no one uses (`BLKFLSBUF`): the next read comes
    /// from the disk.
    pub fn drop_pages(&self) -> Result<(), Errno> {
        self.write_back()?;
        self.pages
            .lock()
            .retain(|_, page| Arc::strong_count(page) > 1 || page.dirty.load(Ordering::Relaxed));
        Ok(())
    }

    /// Pages in the cache now (for the self-tests).
    #[cfg_attr(
        not(feature = "selftest"),
        expect(dead_code, reason = "only the self-tests look")
    )]
    pub fn pages(&self) -> usize {
        self.pages.lock().len()
    }

    /// The page with this index, added (empty) if it is not in the cache. Makes room first
    /// if the cache is full.
    fn page(&self, index: u64) -> Arc<Page> {
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        let limit = if pressure::is_low() {
            MAX_PAGES_WHEN_LOW
        } else {
            MAX_PAGES
        };
        let (page, full) = {
            let mut pages = self.pages.lock();
            let page = pages
                .entry(index)
                .or_insert_with(|| {
                    Arc::new(Page {
                        data: Mutex::new(None),
                        dirty: AtomicBool::new(false),
                        last_used: AtomicU64::new(now),
                    })
                })
                .clone();
            (page, pages.len() > limit)
        };
        page.last_used.store(now, Ordering::Relaxed);
        if full {
            self.shrink(limit - limit / SHRINK_FRACTION);
        }
        page
    }

    /// Drops the pages used longest ago until `target` are left, writing dirty ones back
    /// first. Pages someone is using are kept.
    fn shrink(&self, target: usize) {
        let victims: Vec<(u64, Arc<Page>)> = {
            let pages = self.pages.lock();
            let excess = pages.len().saturating_sub(target);
            let mut unused: Vec<(u64, Arc<Page>)> = pages
                .iter()
                .filter(|(_, page)| Arc::strong_count(page) == 1)
                .map(|(index, page)| (*index, page.clone()))
                .collect();
            unused.sort_unstable_by_key(|(_, page)| page.last_used.load(Ordering::Relaxed));
            unused.truncate(excess);
            unused
        };
        for (index, page) in victims {
            if self.store(index, &page).is_err() {
                continue;
            }
            let mut pages = self.pages.lock();
            // Only if no one took it meanwhile (the map and `page` hold the two references;
            // taking one needs the map's lock, held now) and no one dirtied it again.
            if Arc::strong_count(&page) == 2 && !page.dirty.load(Ordering::Relaxed) {
                pages.remove(&index);
            }
        }
    }

    /// Drops up to `most` clean pages that no one uses, but not those used a moment ago, for
    /// others who need the memory (`pressure`); returns how many. Unlike [`shrink`](Self::shrink)
    /// it allocates nothing and does not wait.
    pub fn evict(&self, most: u64) -> u64 {
        let Some(mut pages) = self.pages.try_lock() else {
            return 0;
        };
        let now = self.clock.load(Ordering::Relaxed);
        let recent = now.saturating_sub(MAX_PAGES_WHEN_LOW as u64);
        let mut dropped = 0;
        pages.retain(|_, page| {
            let keep = dropped == most
                || Arc::strong_count(page) > 1
                || page.dirty.load(Ordering::Relaxed)
                || page.last_used.load(Ordering::Relaxed) >= recent;
            dropped += u64::from(!keep);
            keep
        });
        dropped
    }

    /// Bytes of page `index` that are on the disk: all of it, except at the end of a disk
    /// whose size is not a multiple of the page size.
    fn page_length(&self, index: u64) -> usize {
        let start = index * PAGE_SIZE;
        PAGE_SIZE.min(self.disk.size().saturating_sub(start)) as usize
    }

    /// Page `index`'s bytes, read from the disk if they are not in memory yet; with
    /// `overwrite`, only room for them (the caller replaces all of them).
    fn load<'a>(
        &self,
        index: u64,
        data: &'a mut Option<DmaBuffer>,
        overwrite: bool,
    ) -> Result<&'a mut DmaBuffer, Errno> {
        if data.is_none() {
            let mut buffer = DmaBuffer::new(0, self.page_length(index))?;
            if !overwrite {
                let lba = index * PAGE_SIZE / u64::from(self.disk.block_size());
                self.disk.read(lba, &mut buffer)?;
            }
            *data = Some(buffer);
            LOADED.fetch_add(1, Ordering::Relaxed);
        }
        Ok(data.as_mut().expect("just filled"))
    }

    /// Writes page `index` to the disk if it is dirty.
    fn store(&self, index: u64, page: &Page) -> Result<(), Errno> {
        let mut data = page.data.lock();
        if !page.dirty.load(Ordering::Relaxed) {
            return Ok(());
        }
        let buffer = data.as_mut().expect("a dirty page has its bytes");
        let lba = index * PAGE_SIZE / u64::from(self.disk.block_size());
        match self.disk.write(lba, buffer) {
            Ok(()) => {
                page.set_dirty(false);
                self.unflushed.store(true, Ordering::Release);
                Ok(())
            }
            Err(errno) => {
                warn!(
                    "{}: writing back the page at byte {} failed (errno {errno})",
                    self.disk.name(),
                    index * PAGE_SIZE
                );
                if buffer.len() == 0 {
                    // The driver gave up on the disk and leaked the bytes: they are lost.
                    *data = None;
                    LOADED.fetch_sub(1, Ordering::Relaxed);
                    page.set_dirty(false);
                }
                Err(errno)
            }
        }
    }
}
