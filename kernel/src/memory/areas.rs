// SPDX-License-Identifier: GPL-2.0-only

//! The areas of an address space: which addresses are in use, for what and with which access
//! (Linux's `vm_area_struct`s).

use alloc::sync::Arc;
use alloc::vec::Vec;

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::user::UserAccess;

use super::MIN_ADDRESS;
use super::files::MappedFile;
use crate::errno::{ENOMEM, Errno};
use crate::pressure;

/// Most areas a process may have: Linux's default `vm.max_map_count`.
const MAX_AREAS: usize = 65530;

/// What an area is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// The program itself, or `mmap`.
    Plain,
    /// The part of the heap that `brk` moves.
    Heap,
    Stack,
    /// Below the stack: its room to grow, and the guard gap under that. Reserved, so that
    /// `mmap` puts nothing there, but not mapped as far as the program can tell.
    StackGap,
}

/// What `madvise` was told about an area.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Flags {
    /// The child of a `fork` does not get it (`MADV_DONTFORK`).
    pub dont_fork: bool,
    /// The child of a `fork` finds zeros there (`MADV_WIPEONFORK`).
    pub wipe_on_fork: bool,
    /// Any access is a `SIGSEGV`, whatever the area's access says (`MADV_GUARD_INSTALL`). On
    /// Linux this is a mark in the page tables and the area stays one; here it is an area of
    /// its own, which `/proc/<pid>/maps` shows joined with its neighbours.
    pub guard: bool,
}

/// The file behind an area.
#[derive(Clone)]
pub(super) struct FilePart {
    pub file: Arc<MappedFile>,
    /// The page of the file at the area's start.
    pub first: u64,
    /// `MAP_SHARED`: writes go to the file. Otherwise the writer gets its own copy of the page.
    pub shared: bool,
    /// Whether `mprotect` may make it writable: not shared memory of a file that was opened
    /// only for reading.
    pub may_write: bool,
}

/// A range of addresses (whole pages) with the same use and access.
#[derive(Clone)]
pub(super) struct Area {
    pub start: u64,
    pub end: u64,
    pub access: UserAccess,
    pub kind: Kind,
    pub flags: Flags,
    /// `None`: anonymous memory, which starts as zeros.
    pub file: Option<FilePart>,
}

impl Area {
    pub fn anonymous(start: u64, end: u64, access: UserAccess, kind: Kind) -> Self {
        Self {
            start,
            end,
            access,
            kind,
            flags: Flags::default(),
            file: None,
        }
    }

    pub fn is_shared(&self) -> bool {
        self.file.as_ref().is_some_and(|part| part.shared)
    }

    /// The part of the area between two addresses in it.
    pub fn part(&self, start: u64, end: u64) -> Self {
        let mut part = self.clone();
        if let Some(file) = &mut part.file {
            file.first += (start - self.start) / FRAME_SIZE;
        }
        (part.start, part.end) = (start, end);
        part
    }

    /// Whether `next` goes on where this area ends and is the same kind of memory. With
    /// `guards`, guard regions differ from what is around them.
    pub fn continues_in(&self, next: &Self, guards: bool) -> bool {
        let same_flags = if guards {
            self.flags == next.flags
        } else {
            let plain = |flags: Flags| Flags {
                guard: false,
                ..flags
            };
            plain(self.flags) == plain(next.flags)
        };
        let same_file = match (&self.file, &next.file) {
            (None, None) => true,
            (Some(file), Some(next)) => {
                file.first + (self.end - self.start) / FRAME_SIZE == next.first
                    && file.shared == next.shared
                    && file.may_write == next.may_write
                    && file.file.is_same(&next.file)
            }
            _ => false,
        };
        self.end == next.start
            && self.access == next.access
            && self.kind == next.kind
            && same_flags
            && same_file
    }
}

/// The areas, sorted by address; they never overlap. Neighbours that do not differ are
/// joined, as in Linux. A sorted vector: a process has few areas (tens to some hundreds),
/// and `fork` can copy it with one allocation that may fail.
#[derive(Default)]
pub(super) struct Areas(Vec<Area>);

impl Areas {
    /// Room for `count` areas.
    pub fn with_room(count: usize) -> Result<Self, Errno> {
        let mut areas = Self::default();
        pressure::reserve_room(&mut areas.0, count)?;
        Ok(areas)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> core::slice::Iter<'_, Area> {
        self.0.iter()
    }

    /// The areas with something in the range, in order.
    pub fn within(&self, start: u64, end: u64) -> impl Iterator<Item = &Area> {
        self.0[self.index(start)..]
            .iter()
            .take_while(move |area| area.start < end)
    }

    /// The index of the first area that ends after `address`: the one containing it, or the
    /// next one above.
    fn index(&self, address: u64) -> usize {
        self.0.partition_point(|area| area.end <= address)
    }

    pub fn find(&self, address: u64) -> Option<&Area> {
        self.0
            .get(self.index(address))
            .filter(|area| area.start <= address)
    }

    pub fn is_free(&self, start: u64, end: u64) -> bool {
        self.within(start, end).next().is_none()
    }

    /// Whether every byte of the range is mapped, as the program sees it.
    pub fn covers(&self, start: u64, end: u64) -> bool {
        let mut cursor = start;
        for area in self.within(start, end) {
            if area.start > cursor || area.kind == Kind::StackGap {
                return false;
            }
            cursor = area.end;
        }
        cursor >= end
    }

    /// Where the memory that `address` is in ends: guard regions in it do not count.
    pub fn end_of(&self, address: u64) -> Option<u64> {
        self.find(address)?;
        let mut index = self.index(address);
        while let Some([area, next]) = self.0.get(index..index + 2)
            && area.continues_in(next, false)
        {
            index += 1;
        }
        Some(self.0[index].end)
    }

    /// Makes room for `extra` more areas, so that a change that follows cannot fail halfway.
    pub fn prepare(&mut self, extra: usize) -> Result<(), Errno> {
        if self.0.len() + extra > MAX_AREAS {
            return Err(ENOMEM);
        }
        pressure::reserve_room(&mut self.0, extra)
    }

    /// How many more areas there will be if the range is cut out of the ones it lies in, or
    /// changed (at most one more at each end).
    pub fn cuts(&self, start: u64, end: u64) -> usize {
        let inside = |address: u64| {
            self.find(address)
                .is_some_and(|area| area.start < address && address < area.end)
        };
        usize::from(inside(start)) + usize::from(inside(end))
    }

    /// Adds an area where nothing is, joined with a neighbour like it. The caller has called
    /// [`prepare`](Self::prepare).
    pub fn insert(&mut self, new: Area) {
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
        if self.0[index - 1].continues_in(&self.0[index], true) {
            let joined = self.0.remove(index);
            self.0[index - 1].end = joined.end;
        }
    }

    /// Cuts the area around `address` in two there, if `address` is inside one.
    fn split(&mut self, address: u64) {
        let index = self.index(address);
        if let Some(area) = self.0.get_mut(index)
            && area.start < address
        {
            let upper = area.part(address, area.end);
            area.end = address;
            self.0.insert(index + 1, upper);
        }
    }

    /// Takes the range out, except for a stack gap in it if `keep_gap` says so; areas that
    /// stick out of it stay as far as they do. Needs room for as many areas as
    /// [`cuts`](Self::cuts) says.
    pub fn remove(&mut self, start: u64, end: u64, keep_gap: bool) {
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

    /// Changes the areas in the range with `change`. Needs room as `remove` does.
    pub fn update(&mut self, start: u64, end: u64, change: impl Fn(&mut Area)) {
        self.split(start);
        self.split(end);
        let (first, last) = (self.index(start), self.index(end));
        for area in &mut self.0[first..last] {
            if area.kind != Kind::StackGap {
                change(area);
            }
        }
        // From the top down, so that joining does not move the ones still to be looked at.
        for index in (first..=last).rev() {
            self.join(index);
        }
    }

    /// The program touched `page` in the gap below the stack: the stack now reaches down to
    /// it, unless it would come closer than `guard_gap` to the end of the gap. (The gap starts
    /// that far below the stack's limit, or higher if the program mapped something into it.)
    /// Whether it did.
    pub fn grow_stack(&mut self, page: u64, guard_gap: u64) -> bool {
        let index = self.index(page);
        let Some([gap, stack]) = self.0.get_mut(index..index + 2) else {
            return false;
        };
        if stack.kind != Kind::Stack || gap.end != stack.start || page - gap.start < guard_gap {
            return false;
        }
        gap.end = page;
        stack.start = page;
        true
    }

    /// The highest free range of `length` bytes that ends at or below `top`.
    pub fn find_free(&self, length: u64, top: u64) -> Option<u64> {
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
