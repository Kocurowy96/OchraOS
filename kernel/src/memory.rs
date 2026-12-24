// SPDX-License-Identifier: GPL-2.0-only

//! A process's memory: which parts of its address space are in use ("areas") and for what,
//! the program break (`brk`), anonymous `mmap`, `munmap`, `mprotect`, `madvise`, and the stack
//! that grows on demand.
//!
//! **Demand paging.** The areas say what the program may use; no memory is behind an area
//! until the program touches it. The first access to a page finds no page table entry and
//! raises a page fault; [`Memory::fault`] looks the address up in the areas, gives the page a
//! zeroed frame, and the program runs the same instruction again. So the areas are the truth
//! about what is mapped with which access, and the page tables (`UserSpace`) only hold what
//! was needed so far. An access the areas do not allow is the program's mistake (`SIGSEGV`).
//!
//! **Copy-on-write.** After `fork` parent and child share their pages, read-only in both page
//! tables, while the areas still say "writable". That difference is how a fault on such a
//! page is told from a forbidden write: the writer gets its own copy
//! (`UserSpace::make_writable`).
//!
//! Every page a program gets is zeroed first, so it never sees what another process (or the
//! kernel) had there.

use alloc::vec::Vec;

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::{self, Reserve};
use ochra_frame::mm::user::{MapError, USER_END, UserAccess, UserSpace};

use crate::errno::{EACCES, EBADF, EEXIST, EINVAL, ENOMEM, EPERM, Errno};
use crate::pressure;

/// Nothing is mapped below this address, so a NULL pointer (plus a small offset) always
/// faults. Linux's default `vm.mmap_min_addr`.
pub const MIN_ADDRESS: u64 = 0x1_0000;

/// How far the stack may grow: Linux's default `RLIMIT_STACK` (8 MiB).
pub const STACK_LIMIT: u64 = 8 * 1024 * 1024;

/// Free space kept below the stack's room to grow, where `mmap` puts nothing: Linux's
/// `stack_guard_gap` (256 pages). Without it, a mapping could sit right under the stack, and
/// a large stack frame could jump over the last stack page straight into it ("Stack Clash").
pub const STACK_GUARD_GAP: u64 = 256 * FRAME_SIZE;

/// How much of the stack below the first stack pointer belongs to the stack's area from the
/// start, as on Linux (`setup_arg_pages`). Only `/proc/<pid>/maps` shows the difference.
const INITIAL_STACK: u64 = 128 * 1024;

/// Most areas a process may have: Linux's default `vm.max_map_count`.
const MAX_AREAS: usize = 65530;

pub fn page_down(address: u64) -> u64 {
    address & !(FRAME_SIZE - 1)
}

/// Rounds up to a page boundary; `None` on overflow.
pub fn page_up(address: u64) -> Option<u64> {
    Some(address.checked_add(FRAME_SIZE - 1)? & !(FRAME_SIZE - 1))
}

/// `mmap`/`mprotect` protection bits.
mod prot {
    pub const READ: u64 = 1;
    pub const WRITE: u64 = 2;
    pub const EXEC: u64 = 4;
}

/// `mmap` flags (`include/uapi/linux/mman.h`, `asm-generic/mman-common.h`, `asm/mman.h`).
mod map {
    pub const SHARED: u64 = 0x01;
    pub const PRIVATE: u64 = 0x02;
    pub const SHARED_VALIDATE: u64 = 0x03;
    pub const TYPE: u64 = 0x0f;
    pub const FIXED: u64 = 0x10;
    pub const ANONYMOUS: u64 = 0x20;
    pub const NORESERVE: u64 = 0x4000;
    pub const POPULATE: u64 = 0x8000;
    pub const FIXED_NOREPLACE: u64 = 0x10_0000;
}

/// `madvise` advice.
mod advice {
    pub const DONTNEED: u64 = 4;
}

/// Turns `PROT_*` bits into page permissions: `EINVAL` for unknown bits, `EACCES` for
/// writable and executable at once. User memory is W^X too, for now (docs/decisions.md);
/// Linux refuses the same way when SELinux forbids `execmem`. JIT compilers will need a way
/// around it later.
fn access(protection: u64) -> Result<UserAccess, Errno> {
    if protection & !(prot::READ | prot::WRITE | prot::EXEC) != 0 {
        return Err(EINVAL);
    }
    let writable = protection & prot::WRITE != 0;
    let executable = protection & prot::EXEC != 0;
    if writable && executable {
        return Err(EACCES);
    }
    Ok(UserAccess {
        readable: protection & prot::READ != 0 || writable || executable,
        writable,
        executable,
    })
}

/// What a program (or the kernel for it) is doing with a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    Read,
    Write,
    Execute,
}

/// Why a page could not be made ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultError {
    /// Nothing is mapped at the address.
    NotMapped,
    /// Something is, but it does not allow this access.
    NoAccess,
    NoMemory,
}

/// What an area is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The program itself, or anonymous `mmap`.
    Anonymous,
    /// The part of the heap that `brk` moves.
    Heap,
    Stack,
    /// Below the stack: its room to grow, and the guard gap under that. Reserved, so that
    /// `mmap` puts nothing there, but not mapped as far as the program can tell.
    StackGap,
}

/// A range of addresses (whole pages) with the same use and access.
#[derive(Clone, Copy)]
struct Area {
    start: u64,
    end: u64,
    access: UserAccess,
    kind: Kind,
}

/// The areas, sorted by address; they never overlap. Neighbours that do not differ are
/// joined, as in Linux. A sorted vector: a process has few areas (tens to some hundreds),
/// and `fork` can copy it with one allocation that may fail.
#[derive(Default)]
struct Areas(Vec<Area>);

impl Areas {
    /// The index of the first area that ends after `address`: the one containing it, or the
    /// next one above.
    fn index(&self, address: u64) -> usize {
        self.0.partition_point(|area| area.end <= address)
    }

    fn find(&self, address: u64) -> Option<&Area> {
        self.0
            .get(self.index(address))
            .filter(|area| area.start <= address)
    }

    fn is_free(&self, start: u64, end: u64) -> bool {
        self.0
            .get(self.index(start))
            .is_none_or(|area| area.start >= end)
    }

    /// Whether every byte of the range is mapped, as the program sees it.
    fn covers(&self, start: u64, end: u64) -> bool {
        let mut cursor = start;
        while cursor < end {
            match self.find(cursor) {
                Some(area) if area.kind != Kind::StackGap => cursor = area.end,
                _ => return false,
            }
        }
        true
    }

    /// Makes room for `extra` more areas, so that a change that follows cannot fail halfway.
    fn prepare(&mut self, extra: usize) -> Result<(), Errno> {
        if self.0.len() + extra > MAX_AREAS {
            return Err(ENOMEM);
        }
        pressure::reserve_room(&mut self.0, extra)
    }

    /// How many more areas there will be if the range is cut out of the ones it lies in, or
    /// given another access (at most one more at each end).
    fn cuts(&self, start: u64, end: u64) -> usize {
        let inside = |address: u64| {
            self.find(address)
                .is_some_and(|area| area.start < address && address < area.end)
        };
        usize::from(inside(start)) + usize::from(inside(end))
    }

    /// Adds an area where nothing is, joined with a neighbour like it. The caller has called
    /// [`prepare`](Self::prepare).
    fn insert(&mut self, new: Area) {
        debug_assert!(self.is_free(new.start, new.end));
        let index = self.index(new.start);
        self.0.insert(index, new);
        self.join(index + 1);
        self.join(index);
    }

    /// Joins the area at `index` with the one before it, if they touch and do not differ.
    fn join(&mut self, index: usize) {
        if index == 0 || index >= self.0.len() {
            return;
        }
        let (before, area) = (self.0[index - 1], self.0[index]);
        if before.end == area.start && before.access == area.access && before.kind == area.kind {
            self.0[index - 1].end = area.end;
            self.0.remove(index);
        }
    }

    /// Cuts the area around `address` in two there, if `address` is inside one.
    fn split(&mut self, address: u64) {
        let index = self.index(address);
        if let Some(area) = self.0.get_mut(index)
            && area.start < address
        {
            let upper = Area {
                start: address,
                ..*area
            };
            area.end = address;
            self.0.insert(index + 1, upper);
        }
    }

    /// Takes the range out, except for a stack gap in it if `keep_gap` says so; areas that
    /// stick out of it stay as far as they do. Needs room for as many areas as
    /// [`cuts`](Self::cuts) says.
    fn remove(&mut self, start: u64, end: u64, keep_gap: bool) {
        self.split(start);
        self.split(end);
        let first = self.index(start);
        // The area at `last` may start at `end` or above; everything before it is inside.
        let last = self.index(end);
        // Move what stays to the front of the range, then cut the rest out.
        let mut kept = first;
        for index in first..last {
            if keep_gap && self.0[index].kind == Kind::StackGap {
                self.0.swap(kept, index);
                kept += 1;
            }
        }
        self.0.drain(kept..last);
        // A gap that was split but stays is one area again.
        for index in (first..=kept).rev() {
            self.join(index);
        }
    }

    /// Gives the range (which is all mapped) another access. Needs room as `remove` does.
    fn set_access(&mut self, start: u64, end: u64, access: UserAccess) {
        self.split(start);
        self.split(end);
        let (first, last) = (self.index(start), self.index(end));
        for area in &mut self.0[first..last] {
            area.access = access;
        }
        // From the top down, so that joining does not move the ones still to be looked at.
        for index in (first..=last).rev() {
            self.join(index);
        }
    }

    /// The highest free range of `length` bytes that ends at or below `top`.
    fn find_free(&self, length: u64, top: u64) -> Option<u64> {
        let mut top = top;
        let below = self.0.partition_point(|area| area.start < top);
        for area in self.0[..below].iter().rev() {
            if area.end <= top && top - area.end >= length {
                return Some(top - length);
            }
            top = top.min(area.start);
        }
        (top.checked_sub(length)? >= MIN_ADDRESS).then(|| top - length)
    }
}

/// A mapped range with the same access, for `/proc/<pid>/maps`.
pub struct Region {
    pub start: u64,
    pub end: u64,
    pub access: UserAccess,
    /// `[heap]`, `[stack]`, or empty.
    pub name: &'static str,
}

pub struct Memory {
    areas: Areas,
    /// The program break: `brk_start..brk` is the heap that `brk` grows and shrinks; its
    /// pages are `brk_start..page_up(brk)`.
    brk_start: u64,
    brk: u64,
    /// `mmap` without an address looks for free space below this (top down, as Linux).
    mmap_base: u64,
}

impl Memory {
    pub fn new(mmap_base: u64) -> Self {
        Self {
            areas: Areas::default(),
            brk_start: 0,
            brk: 0,
            mmap_base,
        }
    }

    /// The same layout for the child of `fork` (its pages are shared separately,
    /// `UserSpace::duplicate`).
    pub fn duplicate(&self) -> Result<Self, Errno> {
        let mut areas = Vec::new();
        pressure::reserve_room(&mut areas, self.areas.0.len())?;
        areas.extend_from_slice(&self.areas.0);
        Ok(Self {
            areas: Areas(areas),
            ..*self
        })
    }

    /// What is mapped, by address (`/proc/<pid>/maps`).
    pub fn regions(&self) -> impl Iterator<Item = Region> {
        self.areas
            .0
            .iter()
            .filter(|area| area.kind != Kind::StackGap)
            .map(|area| Region {
                start: area.start,
                end: area.end,
                access: area.access,
                name: match area.kind {
                    Kind::Heap => "[heap]",
                    Kind::Stack => "[stack]",
                    Kind::Anonymous | Kind::StackGap => "",
                },
            })
    }

    /// Makes the page at `address` ready for `touch`, as the areas allow: maps a zeroed page
    /// where none is yet, copies a page shared since `fork` before a write, grows the stack.
    /// `Ok` also when the page was ready all along (another thread was faster).
    pub fn fault(
        &mut self,
        space: &UserSpace,
        address: u64,
        touch: Touch,
        reserve: Reserve,
    ) -> Result<(), FaultError> {
        let page = page_down(address);
        let mut area = *self.areas.find(address).ok_or(FaultError::NotMapped)?;
        if area.kind == Kind::StackGap {
            area = self.grow_stack(page).ok_or(FaultError::NotMapped)?;
        }
        let allowed = match touch {
            Touch::Read => area.access.readable,
            Touch::Write => area.access.writable,
            Touch::Execute => area.access.executable,
        };
        if !allowed {
            return Err(FaultError::NoAccess);
        }
        let result = match (space.translate(page), touch) {
            (None, _) => map_zeroed(space, page, area.access, reserve),
            (Some(_), Touch::Write) => space.make_writable(page, area.access, reserve),
            (Some(_), _) => Ok(()),
        };
        result.map_err(|error| match error {
            MapError::OutOfMemory => FaultError::NoMemory,
            // Cannot happen: the areas are in the user half, and the lock on this `Memory`
            // keeps others from mapping the page meanwhile.
            MapError::BadAddress | MapError::AlreadyMapped => FaultError::NotMapped,
        })
    }

    /// The program touched `page` in the gap below the stack: the stack now reaches down to
    /// it, unless it would come too close to the end of the gap. (The gap starts one guard
    /// gap below the stack's limit, or higher if the program mapped something into it.)
    /// Returns the stack's area.
    fn grow_stack(&mut self, page: u64) -> Option<Area> {
        let index = self.areas.index(page);
        let Some([gap, stack]) = self.areas.0.get_mut(index..index + 2) else {
            return None;
        };
        if stack.kind != Kind::Stack || gap.end != stack.start || page - gap.start < STACK_GUARD_GAP
        {
            return None;
        }
        gap.end = page;
        stack.start = page;
        Some(*stack)
    }

    /// Reserves `start..end` (page-aligned) for a part of the program; `EINVAL` if it cannot
    /// be there.
    pub fn map_area(&mut self, start: u64, end: u64, access: UserAccess) -> Result<(), Errno> {
        if start < MIN_ADDRESS || end > USER_END || start >= end || !self.areas.is_free(start, end)
        {
            return Err(EINVAL);
        }
        if access.writable {
            check_commitment(end - start)?;
        }
        self.areas.prepare(1)?;
        self.areas.insert(Area {
            start,
            end,
            access,
            kind: Kind::Anonymous,
        });
        Ok(())
    }

    /// Gives the page at `page`, which is mapped, another access.
    pub fn set_page_access(
        &mut self,
        space: &UserSpace,
        page: u64,
        access: UserAccess,
    ) -> Result<(), Errno> {
        self.areas.prepare(2)?;
        self.areas.set_access(page, page + FRAME_SIZE, access);
        space.protect(page, 1, access);
        Ok(())
    }

    /// Adds the stack of a program that will start with the stack pointer `pointer`: from a
    /// little below that up to `top`, with room to grow (and the guard gap) under it.
    pub fn map_stack(&mut self, top: u64, pointer: u64) -> Result<(), Errno> {
        let limit = top - STACK_LIMIT;
        let reserved = limit - STACK_GUARD_GAP;
        let bottom = page_down(pointer - INITIAL_STACK).max(limit);
        if !self.areas.is_free(reserved, top) {
            return Err(ENOMEM);
        }
        self.areas.prepare(2)?;
        self.areas.insert(Area {
            start: reserved,
            end: bottom,
            access: UserAccess::NONE,
            kind: Kind::StackGap,
        });
        self.areas.insert(Area {
            start: bottom,
            end: top,
            access: UserAccess::READ_WRITE,
            kind: Kind::Stack,
        });
        Ok(())
    }

    /// Writes `bytes` at `address` into areas of a program that does not run yet, whatever
    /// their access; maps the pages it needs.
    pub fn fill(&self, space: &UserSpace, address: u64, bytes: &[u8]) -> Result<(), Errno> {
        let end = address + bytes.len() as u64;
        for page in (page_down(address)..end).step_by(FRAME_SIZE as usize) {
            if space.translate(page).is_none() {
                let area = self.areas.find(page).ok_or(ENOMEM)?;
                map_zeroed(space, page, area.access, Reserve::Keep).map_err(|_| ENOMEM)?;
            }
        }
        space.write_bytes(address, bytes).map_err(|_| ENOMEM)
    }

    /// The heap starts at `start` (page-aligned, just past the program, plus a random gap).
    pub fn set_brk_start(&mut self, start: u64) {
        self.brk_start = start;
        self.brk = start;
    }

    /// `brk(address)`: moves the program break and returns the new one, or the old one if
    /// it cannot move (that is how Linux reports failure: the C library compares). Address 0
    /// (or any address below the start) only asks for the current break.
    pub fn brk(&mut self, space: &UserSpace, address: u64) -> u64 {
        if address < self.brk_start || address >= USER_END {
            return self.brk;
        }
        let (Some(old_end), Some(new_end)) = (page_up(self.brk), page_up(address)) else {
            return self.brk;
        };
        let moved = if new_end > old_end {
            self.grow_heap(old_end, new_end)
        } else {
            self.unmap(space, new_end, old_end, true)
        };
        if moved.is_ok() {
            self.brk = address;
        }
        self.brk
    }

    fn grow_heap(&mut self, old_end: u64, new_end: u64) -> Result<(), Errno> {
        if !self.areas.is_free(old_end, new_end) {
            return Err(ENOMEM);
        }
        pressure::check()?;
        check_commitment(new_end - old_end)?;
        self.areas.prepare(1)?;
        self.areas.insert(Area {
            start: old_end,
            end: new_end,
            access: UserAccess::READ_WRITE,
            kind: Kind::Heap,
        });
        Ok(())
    }

    /// `mmap(address, length, protection, flags, fd, offset)`, private anonymous memory only
    /// for now (files and shared memory come in step P1b of stage 4).
    pub fn mmap(
        &mut self,
        space: &UserSpace,
        address: u64,
        length: u64,
        protection: u64,
        flags: u64,
        offset: u64,
    ) -> Result<u64, Errno> {
        let access = access(protection)?;
        if length == 0 || !offset.is_multiple_of(FRAME_SIZE) {
            return Err(EINVAL);
        }
        match flags & map::TYPE {
            map::PRIVATE => {}
            map::SHARED | map::SHARED_VALIDATE => {
                log::debug!("mmap: MAP_SHARED is not supported yet");
                return Err(EINVAL);
            }
            _ => return Err(EINVAL),
        }
        if flags & map::ANONYMOUS == 0 {
            return Err(EBADF);
        }
        let length = page_up(length).ok_or(ENOMEM)?;
        if access.writable && flags & map::NORESERVE == 0 {
            check_commitment(length)?;
        }
        let fixed = flags & (map::FIXED | map::FIXED_NOREPLACE) != 0;
        let start = if fixed {
            if !address.is_multiple_of(FRAME_SIZE) {
                return Err(EINVAL);
            }
            let end = address.checked_add(length).ok_or(ENOMEM)?;
            if end > USER_END {
                return Err(ENOMEM);
            }
            if address < MIN_ADDRESS {
                return Err(EPERM);
            }
            if !self.areas.is_free(address, end) && flags & map::FIXED_NOREPLACE != 0 {
                return Err(EEXIST);
            }
            address
        } else {
            // The address is only a hint: used if it is free, otherwise anything goes.
            let hint = page_down(address);
            let hint_fits = hint >= MIN_ADDRESS
                && hint
                    .checked_add(length)
                    .is_some_and(|end| end <= USER_END && self.areas.is_free(hint, end));
            if hint_fits {
                hint
            } else {
                self.areas.find_free(length, self.mmap_base).ok_or(ENOMEM)?
            }
        };
        let end = start + length;
        // Room for the new area too, so nothing fails once the old ones are gone.
        self.areas.prepare(self.areas.cuts(start, end) + 1)?;
        self.unmap(space, start, end, false)?;
        self.areas.insert(Area {
            start,
            end,
            access,
            kind: Kind::Anonymous,
        });
        if flags & map::POPULATE != 0 {
            // Only a hint to make the pages now: as on Linux, running out of memory on the
            // way is not an error (and here it does not kill the program either).
            for page in (start..end).step_by(FRAME_SIZE as usize) {
                if map_zeroed(space, page, access, Reserve::Keep).is_err() {
                    break;
                }
            }
        }
        Ok(start)
    }

    /// `munmap(address, length)`. Holes in the range are fine. `ENOMEM` if it would cut an
    /// area in two and there may be no more areas.
    pub fn munmap(&mut self, space: &UserSpace, address: u64, length: u64) -> Result<(), Errno> {
        let end = check_range(address, length)?;
        self.unmap(space, address, end, true)
    }

    /// `mprotect(address, length, protection)`. Fails with `ENOMEM` if part of the range is
    /// not mapped, as Linux.
    pub fn mprotect(
        &mut self,
        space: &UserSpace,
        address: u64,
        length: u64,
        protection: u64,
    ) -> Result<(), Errno> {
        let access = access(protection)?;
        if length == 0 && address.is_multiple_of(FRAME_SIZE) {
            return Ok(());
        }
        let end = check_range(address, length)?;
        if !self.areas.covers(address, end) {
            return Err(ENOMEM);
        }
        self.areas.prepare(self.areas.cuts(address, end))?;
        self.areas.set_access(address, end, access);
        space.protect(address, (end - address) / FRAME_SIZE, access);
        Ok(())
    }

    /// `madvise(address, length, advice)`, for now only `MADV_DONTNEED`: the pages go, and
    /// read as zeros when they are used again. Parts of the range that are not mapped are
    /// skipped, but reported with `ENOMEM` afterwards, as on Linux.
    pub fn madvise(
        &mut self,
        space: &UserSpace,
        address: u64,
        length: u64,
        advice: u64,
    ) -> Result<(), Errno> {
        if advice != advice::DONTNEED || !address.is_multiple_of(FRAME_SIZE) {
            return Err(EINVAL);
        }
        if length == 0 {
            return Ok(());
        }
        let end = check_range(address, length)?;
        space.unmap(address, (end - address) / FRAME_SIZE);
        if self.areas.covers(address, end) {
            Ok(())
        } else {
            Err(ENOMEM)
        }
    }

    /// Unmaps the range. The gap below the stack stays if `keep_gap` says so: for the program
    /// nothing is mapped there, so `munmap` must not take the stack's room to grow away; a
    /// new mapping at a fixed address does.
    fn unmap(
        &mut self,
        space: &UserSpace,
        start: u64,
        end: u64,
        keep_gap: bool,
    ) -> Result<(), Errno> {
        self.areas.prepare(self.areas.cuts(start, end))?;
        // First out of the areas, then out of the page tables; both under this `Memory`'s
        // lock, so no fault can bring a page back in between.
        self.areas.remove(start, end, keep_gap);
        space.unmap(start, (end - start) / FRAME_SIZE);
        Ok(())
    }

    /// How much address space is mapped, in bytes (`VmSize`).
    pub fn size(&self) -> u64 {
        self.regions().map(|region| region.end - region.start).sum()
    }
}

/// Maps a zeroed page at `page`.
fn map_zeroed(
    space: &UserSpace,
    page: u64,
    access: UserAccess,
    reserve: Reserve,
) -> Result<(), MapError> {
    let mut frame = frames::allocate_from(reserve).ok_or(MapError::OutOfMemory)?;
    // Whatever was there before belongs to someone else.
    frame.zero();
    space.map(page, frame, access, reserve)
}

/// Linux's default overcommit rule (`vm.overcommit_memory` 0): a program may ask for more
/// memory than there is in total, but not for more than that in one piece.
fn check_commitment(length: u64) -> Result<(), Errno> {
    if length / FRAME_SIZE > frames::stats().total {
        return Err(ENOMEM);
    }
    Ok(())
}

/// Checks an `munmap`/`mprotect`/`madvise` range; returns its page-aligned end.
fn check_range(address: u64, length: u64) -> Result<u64, Errno> {
    if !address.is_multiple_of(FRAME_SIZE) || length == 0 {
        return Err(EINVAL);
    }
    let end = page_up(address.checked_add(length).ok_or(EINVAL)?).ok_or(EINVAL)?;
    if end > USER_END {
        return Err(EINVAL);
    }
    Ok(end)
}
