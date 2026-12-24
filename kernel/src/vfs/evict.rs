// SPDX-License-Identifier: GPL-2.0-only

//! Eviction: dropping cached pages of files on disks when memory is short. They can be read
//! again, so nothing is lost; it only takes time.
//!
//! Only a **clean** page may go (a dirty one holds data that is not on the disk yet), and only
//! one that **nobody uses**: not a syscall that is copying it, not a page table. A page that
//! programs map is first taken out of all their page tables, with a TLB shootdown, and goes
//! only if nobody has it after that ([`evict_mapped`]).
//!
//! Which page goes is decided by the "clock" (second chance) algorithm: a hand goes round over
//! all the pages; one that was used since the hand's last visit stays for another round, one
//! that was not goes. That is close to "the page used longest ago", without a list to be
//! updated at every use.
//!
//! Nothing here waits for a lock that its caller could be holding: a cache or a process that
//! is busy is skipped ([`try_lock`](crate::sched::Mutex::try_lock)).

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::Ordering;

use ochra_frame::mm::PhysAddr;
use ochra_frame::mm::frames;
use ochra_frame::sync::IrqMutex;

use super::page_cache::{self, Page, PageCache};
use crate::memory;
use crate::sched::Mutex;

/// How many pages one step takes out of a cache.
const BATCH: usize = 64;

/// Mapped pages are left alone when no more than this part of the memory is clean file pages.
/// They are mostly the code of running programs: without it, every program would do nothing
/// but read its code again, and the one that takes all the memory would never be stopped.
const FLOOR_FRACTION: u64 = 32;

/// The caches of files on disks, by their ID.
static CACHES: IrqMutex<BTreeMap<u64, Weak<PageCache>>> = IrqMutex::new(BTreeMap::new());

/// Where a hand of the clock is: the next page to look at.
struct Hand {
    cache: u64,
    page: u64,
}

/// One hand for each kind of eviction. Whoever holds the lock waits for nothing but other CPUs'
/// TLBs.
static HANDS: Mutex<[Hand; 2]> = Mutex::new([const { Hand { cache: 0, page: 0 } }; 2]);

pub(super) fn register(cache: &Arc<PageCache>) {
    CACHES.lock().insert(cache.id, Arc::downgrade(cache));
}

impl Drop for PageCache {
    fn drop(&mut self) {
        if self.backing() == page_cache::Backing::Disk {
            CACHES.lock().remove(&self.id);
        }
    }
}

/// The first cache with an ID of at least `id`.
fn next_cache(id: u64) -> Option<Arc<PageCache>> {
    CACHES
        .lock()
        .range(id..)
        .find_map(|(_, cache)| cache.upgrade())
}

/// How many frames eviction can free for sure: clean pages beyond the floor.
pub fn evictable() -> u64 {
    let stats = page_cache::stats();
    let clean = stats.on_disk.saturating_sub(stats.dirty);
    clean.saturating_sub(frames::stats().total / FLOOR_FRACTION)
}

/// Evicts about `target` clean pages that no program maps; returns how many went.
pub fn evict(target: u64) -> u64 {
    let mut hands = HANDS.lock();
    // The first time round may only find pages that were used, the second gets them. A third,
    // as the hand starts somewhere in the middle.
    go_round(&mut hands[0], target, 3, PageCache::evict_step)
}

/// Evicts about `target` clean pages that programs map; returns how many went.
pub fn evict_mapped(target: u64) -> u64 {
    let spare = evictable();
    if spare == 0 {
        return 0;
    }
    let mut hands = HANDS.lock();
    go_round(&mut hands[1], target.min(spare), 2, PageCache::unmap_step)
}

/// Moves `hand` on, at most `rounds` times over the end, until `step` has freed `target`
/// pages. `step(cache, from, most)` returns how many it freed and the page to go on at (`None`:
/// it is done with this cache).
fn go_round(
    hand: &mut Hand,
    target: u64,
    rounds: u32,
    step: fn(&PageCache, u64, usize) -> (usize, Option<u64>),
) -> u64 {
    let mut freed = 0;
    let mut round = 0;
    while freed < target {
        let Some(cache) = next_cache(hand.cache) else {
            round += 1;
            if round == rounds {
                break;
            }
            *hand = Hand { cache: 0, page: 0 };
            continue;
        };
        let from = if cache.id == hand.cache { hand.page } else { 0 };
        let most = ((target - freed) as usize).min(BATCH);
        let (count, next) = step(&cache, from, most);
        freed += count as u64;
        *hand = match next {
            Some(page) => Hand {
                cache: cache.id,
                page,
            },
            None => Hand {
                cache: cache.id + 1,
                page: 0,
            },
        };
    }
    freed
}

/// Whether nobody but the cache uses the page, and it is clean. With the cache's lock held it
/// stays so: using a page starts with getting it from the cache.
fn is_idle(page: &mut Arc<Page>) -> bool {
    Arc::get_mut(page).is_some_and(|page| !*page.dirty.get_mut())
}

impl PageCache {
    /// Evicts at most `most` pages from page `from` on that are not mapped.
    fn evict_step(&self, from: u64, most: usize) -> (usize, Option<u64>) {
        let Some(mut pages) = self.pages.try_lock() else {
            return (0, None);
        };
        let mut found = [0; BATCH];
        let mut count = 0;
        for (&index, page) in pages.range_mut(from..) {
            if count == most {
                break;
            }
            if is_idle(page)
                && page.frame().is_unique()
                && !page.used.swap(false, Ordering::Relaxed)
            {
                found[count] = index;
                count += 1;
            }
        }
        for index in &found[..count] {
            pages.remove(index);
        }
        let more = count == most;
        (count, more.then(|| found[count - 1] + 1))
    }

    /// Takes at most `most` mapped pages from page `from` on away from the programs, and
    /// evicts those that nobody has then.
    fn unmap_step(&self, from: u64, most: usize) -> (usize, Option<u64>) {
        // Held to the end: nobody can get hold of the pages meanwhile.
        let Some(mut pages) = self.pages.try_lock() else {
            return (0, None);
        };
        let mut found = [(0, PhysAddr(0)); BATCH];
        let mut count = 0;
        for (&index, page) in pages.range_mut(from..) {
            if count == most {
                break;
            }
            if is_idle(page) && !page.frame().is_unique() {
                found[count] = (index, page.frame().address());
                count += 1;
            }
        }
        if count == 0 {
            return (0, None);
        }
        let found = &found[..count];
        let (first, last) = (found[0].0, found[count - 1].0);
        // A page that a program has its own copy of has another frame: the copy stays.
        memory::try_unmap_file(self, first..last + 1, &|index, frame| {
            found.binary_search(&(index, frame)).is_ok()
        });
        let mut evicted = 0;
        for (index, _) in found {
            let unused = pages
                .get(index)
                .is_some_and(|page| page.frame().is_unique());
            if unused {
                pages.remove(index);
                evicted += 1;
            }
        }
        (evicted, (count == most).then_some(last + 1))
    }

    /// Evicts every page that can go now, mapped or not, whatever was used lately (for the
    /// self-tests); returns how many went.
    #[cfg(feature = "selftest")]
    pub fn evict_all(&self) -> usize {
        // The first round may only find pages that were used.
        (0..2)
            .map(|_| self.evict_step(0, BATCH).0 + self.unmap_step(0, BATCH).0)
            .sum()
    }

    /// Whether page `index` is cached (for the self-tests).
    #[cfg(feature = "selftest")]
    pub fn has_page(&self, index: u64) -> bool {
        self.pages.lock().contains_key(&index)
    }
}
