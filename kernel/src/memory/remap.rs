// SPDX-License-Identifier: GPL-2.0-only

//! `mremap`: makes a mapping longer or shorter, and moves it if it has to (or is told to).
//! Moving only moves page table entries, so `realloc` of a large block copies nothing.

use alloc::sync::Arc;
use alloc::vec::Vec;

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::Reserve;
use ochra_frame::mm::user::USER_END;

use super::areas::{Area, Flags, Kind};
use super::{AddressSpace, MIN_ADDRESS, check_commitment, page_up};
use crate::errno::{EFAULT, EINVAL, ENOMEM, EPERM, Errno};
use crate::pressure;

/// The mapping may move if it cannot grow where it is.
const MAYMOVE: u64 = 1;
/// It moves to the address given, in place of what is there.
const FIXED: u64 = 2;
/// It moves, but the old addresses stay mapped, with nothing in them.
const DONTUNMAP: u64 = 4;

impl AddressSpace {
    /// `mremap(old, old_length, new_length, flags, new)`; returns where the mapping is now.
    /// An old length of 0 maps the pages of shared memory a second time.
    pub fn mremap(
        self: &Arc<Self>,
        old: u64,
        old_length: u64,
        new_length: u64,
        flags: u64,
        new: u64,
    ) -> Result<u64, Errno> {
        let mut old_length = page_up(old_length).ok_or(EINVAL)?;
        let new_length = page_up(new_length).ok_or(EINVAL)?;
        let moves = flags & (FIXED | DONTUNMAP) != 0;
        if flags & !(MAYMOVE | FIXED | DONTUNMAP) != 0
            || moves && flags & MAYMOVE == 0
            || flags & DONTUNMAP != 0 && old_length != new_length
            || !old.is_multiple_of(FRAME_SIZE)
            || new_length == 0
            || new_length > USER_END
        {
            return Err(EINVAL);
        }
        if flags & FIXED != 0 {
            let overlaps = |old_end| old < new + new_length && new < old_end;
            if !new.is_multiple_of(FRAME_SIZE)
                || new > USER_END - new_length
                || overlaps(old.saturating_add(old_length))
            {
                return Err(EINVAL);
            }
            if new < MIN_ADDRESS {
                return Err(EPERM);
            }
        }

        let mut memory = self.memory.lock();
        let area = memory
            .areas
            .find(old)
            .filter(|area| area.kind != Kind::StackGap)
            .ok_or(EFAULT)?
            .clone();
        if old_length == 0 && !area.is_shared() {
            return Err(EINVAL);
        }
        if new_length <= old_length {
            let end = old.checked_add(old_length).ok_or(EINVAL)?.min(USER_END);
            if new_length < old_length && old + new_length < end {
                memory.unmap(&self.tables, old + new_length, end, true)?;
            }
            if !moves {
                return Ok(old);
            }
            old_length = new_length;
        }
        // From here on the mapping stays as long as it is or grows, and it has to be one.
        let old_end = memory.areas.end_of(old).ok_or(EFAULT)?;
        if old_length > old_end - old {
            return Err(EFAULT);
        }
        let growth = new_length - old_length;
        if area.access.writable && !area.is_shared() {
            check_commitment(growth)?;
        }
        if !moves {
            let end = old + old_length + growth;
            if old_length > 0
                && old + old_length == old_end
                && end <= USER_END
                && memory.areas.is_free(old_end, end)
            {
                let last = memory.areas.find(old_end - 1).ok_or(EFAULT)?;
                let mut more = last.part(last.end, end);
                more.flags.guard = false;
                memory.areas.prepare(1)?;
                memory.areas.insert(more);
                return Ok(old);
            }
            if flags & MAYMOVE == 0 {
                return Err(ENOMEM);
            }
        }
        let target = if flags & FIXED != 0 {
            new
        } else {
            // Without `DONTUNMAP` the address means nothing; with it, it is a hint.
            memory.place(if moves { new } else { 0 }, new_length, 0)?
        };
        self.relocate(
            &mut memory,
            &area,
            old..old + old_length,
            target..target + new_length,
            flags & DONTUNMAP != 0,
        )?;
        Ok(target)
    }

    /// Moves the mapping at `old`, which starts in `area`, to `new`, in place of what is there,
    /// and makes it as long as that. With `keep` the old addresses stay mapped.
    fn relocate(
        self: &Arc<Self>,
        memory: &mut super::Memory,
        area: &Area,
        old: core::ops::Range<u64>,
        new: core::ops::Range<u64>,
        keep: bool,
    ) -> Result<(), Errno> {
        // Several pieces if there are guard regions in it; then what it grows by.
        let mut pieces: Vec<Area> = Vec::new();
        let count = memory.areas.within(old.start, old.end).count() + 1;
        pressure::reserve_room(&mut pieces, count)?;
        for piece in memory.areas.within(old.start, old.end) {
            pieces.push(piece.part(piece.start.max(old.start), piece.end.min(old.end)));
        }
        let end = old.start + (new.end - new.start);
        if old.end < end {
            let mut more = area.part(old.end, end);
            more.flags = Flags {
                guard: false,
                ..more.flags
            };
            pieces.push(more);
        }
        for piece in &mut pieces {
            piece.start = piece.start - old.start + new.start;
            piece.end = piece.end - old.start + new.start;
            // What moved away from the heap or the stack is an ordinary mapping.
            piece.kind = Kind::Plain;
        }
        let areas = &mut memory.areas;
        let cuts = areas.cuts(old.start, old.end) + areas.cuts(new.start, new.end);
        areas.prepare(cuts + pieces.len())?;
        memory.unmap(&self.tables, new.start, new.end, false)?;
        let pages = (old.end - old.start) / FRAME_SIZE;
        self.tables
            .move_pages(old.start, new.start, pages, Reserve::Keep)
            .map_err(|_| ENOMEM)?;
        if !keep && pages > 0 {
            memory.areas.remove(old.start, old.end, true);
        }
        for piece in pieces {
            memory.areas.insert(piece);
        }
        Ok(())
    }
}
