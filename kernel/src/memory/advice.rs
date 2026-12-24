// SPDX-License-Identifier: GPL-2.0-only

//! `madvise`: what a program tells the kernel about its memory (`man 2 madvise`). Some of it
//! is only a hint, and some changes what the memory holds or what `fork` does with it.
//!
//! Not there yet: `MADV_FREE` (with the OOM killer, step P5 of stage 4), and what needs huge
//! or broken pages (`MADV_COLLAPSE`, `MADV_HWPOISON`); they are `EINVAL`, as on a Linux that is
//! built without them.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::user::USER_END;

use super::areas::Area;
use super::{AddressSpace, FaultError, MappedFile, Touch, page_up};
use crate::errno::{EACCES, EFAULT, EINVAL, ENOMEM, Errno};
use crate::pressure;

/// `MADV_*` (`include/uapi/asm-generic/mman-common.h`).
#[derive(Clone, Copy)]
enum Advice {
    /// How the memory will be used: nothing to do.
    Hint,
    /// The pages go; what comes in their place is what a new mapping would show.
    DontNeed,
    /// The pages go out of the file, too.
    Remove,
    DontFork(bool),
    WipeOnFork(bool),
    /// Make the pages now.
    Populate(Touch),
    /// Make any access a `SIGSEGV`, or allow it again.
    Guard(bool),
}

impl Advice {
    fn new(advice: u64) -> Result<Self, Errno> {
        Ok(match advice {
            // NORMAL, RANDOM, SEQUENTIAL, WILLNEED; MERGEABLE to DODUMP; COLD, PAGEOUT.
            0..=3 | 12..=17 | 20 | 21 => Self::Hint,
            // DONTNEED, and DONTNEED_LOCKED: `mlock` does not exist yet.
            4 | 24 => Self::DontNeed,
            9 => Self::Remove,
            10 => Self::DontFork(true),
            11 => Self::DontFork(false),
            18 => Self::WipeOnFork(true),
            19 => Self::WipeOnFork(false),
            22 => Self::Populate(Touch::Read),
            23 => Self::Populate(Touch::Write),
            102 => Self::Guard(true),
            103 => Self::Guard(false),
            _ => return Err(EINVAL),
        })
    }
}

impl AddressSpace {
    /// `madvise(address, length, advice)`. Parts of the range that are not mapped are skipped,
    /// but reported with `ENOMEM` afterwards, as on Linux.
    pub fn madvise(&self, address: u64, length: u64, advice: u64) -> Result<(), Errno> {
        let advice = Advice::new(advice)?;
        if !address.is_multiple_of(FRAME_SIZE) {
            return Err(EINVAL);
        }
        let end = page_up(length)
            .and_then(|length| address.checked_add(length))
            .ok_or(EINVAL)?;
        if address == end {
            return Ok(());
        }
        match advice {
            Advice::Populate(touch) => return self.populate_range(address, end, touch),
            Advice::Remove => self.remove_from_files(address, end)?,
            _ => self.apply(address, end, advice)?,
        }
        if self.memory.lock().areas.covers(address, end) {
            Ok(())
        } else {
            Err(ENOMEM)
        }
    }

    /// The advice that needs nothing but the memory lock.
    fn apply(&self, start: u64, end: u64, advice: Advice) -> Result<(), Errno> {
        // Nothing is mapped above, and the arithmetic below stays simple.
        let end = end.min(USER_END);
        if start >= end {
            return Ok(());
        }
        let mut memory = self.memory.lock();
        let areas = &mut memory.areas;
        if matches!(advice, Advice::WipeOnFork(true))
            && areas.within(start, end).any(|area| area.file.is_some())
        {
            return Err(EINVAL);
        }
        let change: &dyn Fn(&mut Area) = match advice {
            Advice::DontFork(on) => &move |area| area.flags.dont_fork = on,
            Advice::WipeOnFork(on) => &move |area| area.flags.wipe_on_fork = on,
            Advice::Guard(on) => &move |area| area.flags.guard = on,
            _ => &|_| {},
        };
        if !matches!(advice, Advice::Hint | Advice::DontNeed) {
            areas.prepare(areas.cuts(start, end))?;
            areas.update(start, end, change);
        }
        if matches!(advice, Advice::DontNeed | Advice::Guard(true)) {
            self.tables.unmap(start, (end - start) / FRAME_SIZE);
        }
        Ok(())
    }

    /// `MADV_POPULATE_READ` and `MADV_POPULATE_WRITE`: unlike `MAP_POPULATE`, they say what went
    /// wrong.
    fn populate_range(&self, start: u64, end: u64, touch: Touch) -> Result<(), Errno> {
        let (page, error) = match self.populate(start, end, touch) {
            Ok(()) => return Ok(()),
            Err(failed) => failed,
        };
        Err(match error {
            FaultError::NoAccess => EINVAL,
            FaultError::Bus => EFAULT,
            // A guard region is mapped, but nobody may touch it.
            FaultError::NotMapped if self.memory.lock().areas.find(page).is_some() => EFAULT,
            FaultError::NotMapped | FaultError::NoMemory => ENOMEM,
        })
    }

    /// `MADV_REMOVE`: the pages of the files mapped shared (and for writing) in the range.
    fn remove_from_files(&self, start: u64, end: u64) -> Result<(), Errno> {
        let mut found: Vec<(Arc<MappedFile>, Range<u64>)> = Vec::new();
        {
            let memory = self.memory.lock();
            let count = memory.areas.within(start, end).count();
            pressure::reserve_room(&mut found, count)?;
            for area in memory.areas.within(start, end) {
                let area = area.part(area.start.max(start), area.end.min(end));
                let pages = (area.end - area.start) / FRAME_SIZE;
                let part = area.file.ok_or(EINVAL)?;
                if !part.shared || !part.may_write {
                    return Err(EACCES);
                }
                found.push((part.file, part.first..part.first + pages));
            }
        }
        // Without the lock: every process that maps the file loses the pages, this one too.
        for (file, pages) in found {
            file.punch(pages)?;
        }
        Ok(())
    }
}
