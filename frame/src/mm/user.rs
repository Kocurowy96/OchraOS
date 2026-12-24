// SPDX-License-Identifier: GPL-2.0-only

//! User address spaces: one set of page tables per process.
//!
//! The lower half of the 48-bit address space (`0` to [`USER_END`]) belongs to the process;
//! the upper half is the kernel, shared by every process: a new address space copies the 256
//! kernel-half PML4 entries, so all of them point to the same kernel tables. (The kernel half
//! never gains new PML4 entries after boot, see `paging`.) Kernel pages are supervisor-only,
//! so user code cannot touch them.
//!
//! Every page table entry holds one reference to its frame ([`SharedFrame`]); it is dropped
//! when the page is unmapped, or with the whole address space, together with its page tables.
//!
//! **Copy-on-write.** [`UserSpace::duplicate`] (`fork`) does not copy the pages: both address
//! spaces get the same frames, all of them read-only. The first write to a page then faults,
//! and [`UserSpace::make_writable`] gives the writer a copy of its own (or just the write
//! permission back, if nobody else has the frame any more). So a writable entry always means
//! "this frame is mapped nowhere else": every function here that makes entries keeps that
//! rule, whatever access it is asked for.
//!
//! **Shared pages** ([`UserSpace::map_shared`]) are the exception: `MAP_SHARED` memory, whose
//! writes everyone who maps it must see. Their entries are marked ([`SHARED`]), and stay as
//! they are across `fork`. They become writable only when the kernel says so, page by page
//! ([`UserSpace::allow_write`]), so that it knows which pages of a file have changed, and
//! [`UserSpace::write_protect`] takes the right away again before they are written to the disk.
//!
//! **Stale translations.** Each CPU keeps recently used entries in its TLB, and goes on using
//! them after the entry in memory changed. Taking rights away therefore ends with a "TLB
//! shootdown" ([`tlb::flush`]): when it returns, no CPU can still use the old entry. Only then
//! may a frame be freed, or shared with someone who relies on it not changing. Giving rights
//! needs none: a CPU with the old entry faults once, looks again and goes on.
//!
//! A page can also be mapped with no access at all (`PROT_NONE` in Linux, used for guard
//! pages): its entry keeps the frame but is not present, so any access faults. Software bit 9
//! ([`OWNED`]) marks every level-1 entry that holds a frame, present or not.

use core::ops::ControlFlow::{self, Break, Continue};
use core::ops::Range;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::frames::{self, Frame, Reserve, SharedFrame};
use super::paging::{
    self, ADDRESS_MASK, Access, Create, NO_EXECUTE, PRESENT, USER, WRITABLE, entry_pointer,
};
use super::{FRAME_SIZE, PhysAddr, direct_map, tlb};
use crate::arch::interrupts;
use crate::sync::IrqMutex;

/// First address past the user half.
pub const USER_END: u64 = 0x0000_8000_0000_0000;

/// Marks a level-1 entry that owns a frame (the CPU ignores bit 9).
const OWNED: u64 = 1 << 9;

/// Marks a level-1 entry of a page that is shared with whoever else maps it, instead of
/// copied when written to (bit 10, which the CPU ignores too).
const SHARED: u64 = 1 << 10;

/// Permissions of a user page, as in `mmap`'s `PROT_*` flags. The CPU cannot make a page
/// writable or executable without making it readable, so those imply `readable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserAccess {
    pub readable: bool,
    pub writable: bool,
    pub executable: bool,
}

impl UserAccess {
    /// No access: any use of the page faults.
    pub const NONE: Self = Self {
        readable: false,
        writable: false,
        executable: false,
    };
    pub const READ: Self = Self {
        readable: true,
        writable: false,
        executable: false,
    };
    pub const READ_WRITE: Self = Self {
        readable: true,
        writable: true,
        executable: false,
    };
    pub const READ_EXECUTE: Self = Self {
        readable: true,
        writable: false,
        executable: true,
    };

    fn is_none(self) -> bool {
        !self.readable && !self.writable && !self.executable
    }
}

/// Why a page could not be mapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// Not page-aligned, or not in the user half.
    BadAddress,
    AlreadyMapped,
    /// No memory left for a page table or a copy of the page.
    OutOfMemory,
}

/// How many pages [`UserSpace::unmap`] takes out before it tells the other CPUs.
const UNMAP_BATCH: usize = 64;
/// How many pages a long walk handles with interrupts off ([`UserSpace::for_each_page`]).
const WALK_BATCH: usize = 512;

/// One process's address space.
pub struct UserSpace {
    root: PhysAddr,
    /// Serialises changes to the user half of the tables.
    lock: IrqMutex<()>,
    /// On how many CPUs this address space is in CR3 right now.
    active: AtomicU32,
    /// How many pages are mapped.
    resident: AtomicU64,
}

impl UserSpace {
    /// Creates an empty address space (only the kernel half is mapped). `None` if memory is
    /// exhausted.
    pub fn new(reserve: Reserve) -> Option<Self> {
        let mut frame = frames::allocate_from(reserve)?;
        frame.zero();
        let root = frame.into_address();
        let kernel = paging::kernel_root();
        for index in 256..512 {
            let virt = (index as u64) << 39;
            // SAFETY: both PML4s are live page table frames; the kernel's upper half no longer
            // changes at PML4 level (frozen in `paging::init`), and the new one is ours alone.
            unsafe {
                let value = entry_pointer(kernel, virt, 4).read();
                entry_pointer(root, virt, 4).write(value);
            }
        }
        Some(Self {
            root,
            lock: IrqMutex::new(()),
            active: AtomicU32::new(0),
            resident: AtomicU64::new(0),
        })
    }

    /// Maps `frame` at the page `virt`. If others have the frame too, the page is read-only
    /// for now even if `access` says writable (copy-on-write, see the module's
    /// documentation). `reserve`: whose memory new page tables are.
    pub fn map(
        &self,
        virt: u64,
        frame: impl Into<SharedFrame>,
        access: UserAccess,
        reserve: Reserve,
    ) -> Result<(), MapError> {
        let frame = frame.into();
        let bits = entry_bits(access, frame.address());
        self.put(virt, frame, bits, reserve)
    }

    /// Maps `frame` at the page `virt` for sharing: writes go to the frame itself, whoever
    /// else has it. Writable right away only if `access` says so.
    pub fn map_shared(
        &self,
        virt: u64,
        frame: SharedFrame,
        access: UserAccess,
        reserve: Reserve,
    ) -> Result<(), MapError> {
        self.put(virt, frame, shared_bits(access), reserve)
    }

    /// Lets the program write to the shared page `virt`, if it is mapped (and may be read).
    pub fn allow_write(&self, virt: u64) {
        let _guard = self.lock.lock();
        if let Some(entry) = self.leaf(virt) {
            let value = entry.load(Ordering::Relaxed);
            if value & SHARED != 0 && value & PRESENT != 0 {
                // One atomic step, as the CPU itself sets bits in the entry. Giving a right
                // needs no flush.
                entry.fetch_or(WRITABLE, Ordering::Relaxed);
            }
        }
    }

    /// Takes the right to write to the shared pages among `pages` pages from `start` away.
    /// When it returns, no CPU writes to them any more; the next write faults.
    pub fn write_protect(&self, start: u64, pages: u64) {
        let mut changed = false;
        let range = start..start + pages * FRAME_SIZE;
        let _ = self.for_each_page(range, &mut |_, entry| {
            let value = entry.load(Ordering::Relaxed);
            if value & SHARED != 0 && value & WRITABLE != 0 {
                entry.fetch_and(!WRITABLE, Ordering::Relaxed);
                changed = true;
            }
            Continue(())
        });
        if changed {
            self.flush(start, pages);
        }
    }

    /// Writes the entry for `virt`: `frame` with the bits `bits`.
    fn put(
        &self,
        virt: u64,
        frame: SharedFrame,
        bits: u64,
        reserve: Reserve,
    ) -> Result<(), MapError> {
        if !is_user_page(virt) {
            return Err(MapError::BadAddress);
        }
        let _guard = self.lock.lock();
        let mut created = 0;
        let create = Create::Yes {
            user: true,
            reserve,
        };
        // SAFETY: `root` is this space's live PML4, changed only under `lock`.
        let entry = unsafe { paging::walk(self.root, virt, 1, create, &mut created) }
            .ok_or(MapError::OutOfMemory)?;
        // SAFETY: `walk` returned an entry inside a live table of this space.
        let entry = unsafe { AtomicU64::from_ptr(entry) };
        if entry.load(Ordering::Relaxed) & OWNED != 0 {
            return Err(MapError::AlreadyMapped);
        }
        // The frame's reference moves into the entry. A page that was not present cannot be
        // in any TLB: no flush needed.
        entry.store(frame.into_address().0 | bits, Ordering::Release);
        self.resident.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Unmaps `pages` pages from `start` (holes are skipped) and returns how many were
    /// mapped. A frame that nobody else has is freed, once no CPU can use it any more.
    pub fn unmap(&self, start: u64, pages: u64) -> u64 {
        self.unmap_if(start, pages, &mut |_, _| true)
    }

    /// The same for the pages that `chosen(address, frame)` picks. It is called with interrupts
    /// off.
    pub fn unmap_if(
        &self,
        start: u64,
        pages: u64,
        chosen: &mut dyn FnMut(u64, PhysAddr) -> bool,
    ) -> u64 {
        let end = start + pages * FRAME_SIZE;
        let mut cursor = start;
        let mut unmapped = 0;
        loop {
            let mut batch = [PhysAddr(0); UNMAP_BATCH];
            let mut count = 0;
            let mut first = cursor;
            let finished;
            {
                let _guard = self.lock.lock();
                let mut left = WALK_BATCH;
                let walk = self.visit_pages(cursor..end, &mut |virt, entry| {
                    if count == UNMAP_BATCH || left == 0 {
                        return Break(());
                    }
                    left -= 1;
                    let frame = PhysAddr(entry.load(Ordering::Relaxed) & ADDRESS_MASK);
                    if !chosen(virt, frame) {
                        cursor = virt + FRAME_SIZE;
                        return Continue(());
                    }
                    if count == 0 {
                        first = virt;
                    }
                    let value = entry.swap(0, Ordering::Relaxed);
                    batch[count] = PhysAddr(value & ADDRESS_MASK);
                    count += 1;
                    cursor = virt + FRAME_SIZE;
                    Continue(())
                });
                finished = walk.is_continue();
            }
            if count == 0 {
                if finished {
                    return unmapped;
                }
                continue;
            }
            self.flush(first, (cursor - first) / FRAME_SIZE);
            for address in &batch[..count] {
                // SAFETY: the entry held this reference (`put`); it is cleared, and no CPU has
                // it in its TLB any more.
                drop(unsafe { SharedFrame::from_address(*address) });
            }
            self.resident.fetch_sub(count as u64, Ordering::Relaxed);
            unmapped += count as u64;
        }
    }

    /// Moves the mapped pages among `pages` pages from `from` to the same places from `to` on,
    /// where nothing is mapped (the ranges do not overlap). If memory runs out for a page
    /// table, everything is where it was before.
    pub fn move_pages(
        &self,
        from: u64,
        to: u64,
        pages: u64,
        reserve: Reserve,
    ) -> Result<(), MapError> {
        let mut result = Ok(());
        let mut cursor = from;
        while result.is_ok() {
            // Find the next page, then make sure of its new page table, then move it: the
            // tables come from the frame allocator, and this way nothing is half moved then.
            let mut next = None;
            let _ = self.for_each_page(cursor..from + pages * FRAME_SIZE, &mut |virt, _| {
                next = Some(virt);
                Break(())
            });
            let Some(virt) = next else {
                break;
            };
            result = self.move_page(virt, to + (virt - from), reserve);
            cursor = virt + FRAME_SIZE;
        }
        if result.is_err() {
            // Back again; the old tables still exist, so this cannot fail.
            let moved = (cursor - from) / FRAME_SIZE;
            for page in 0..moved {
                let (old, new) = (from + page * FRAME_SIZE, to + page * FRAME_SIZE);
                let _ = self.move_page(new, old, reserve);
            }
            self.flush(to, moved);
        }
        // Until here a CPU may have gone on writing to a page through its old address. It is
        // the same frame, so nothing is lost; but afterwards the old address is dead.
        self.flush(from, pages);
        result
    }

    /// Moves the page at `from`, if there is one. No flush.
    fn move_page(&self, from: u64, to: u64, reserve: Reserve) -> Result<(), MapError> {
        let _guard = self.lock.lock();
        let Some(source) = self
            .leaf(from)
            .filter(|entry| entry.load(Ordering::Relaxed) & OWNED != 0)
        else {
            return Ok(());
        };
        let create = Create::Yes {
            user: true,
            reserve,
        };
        let mut created = 0;
        // SAFETY: `root` is this space's live PML4, changed only under `lock`.
        let target = unsafe { paging::walk(self.root, to, 1, create, &mut created) }
            .ok_or(MapError::OutOfMemory)?;
        // SAFETY: `walk` returned an entry inside a live table of this space.
        let target = unsafe { AtomicU64::from_ptr(target) };
        // The reference to the frame moves along with the entry.
        target.store(source.swap(0, Ordering::Relaxed), Ordering::Release);
        Ok(())
    }

    /// Changes the permissions of the mapped pages among `pages` pages from `start`. Returns
    /// how many there are. A page that others have too stays read-only, as in [`map`]
    /// (Self::map), and a shared one becomes writable only by [`allow_write`]
    /// (Self::allow_write).
    pub fn protect(&self, start: u64, pages: u64, access: UserAccess) -> u64 {
        let mut changed = 0;
        let range = start..start + pages * FRAME_SIZE;
        let _ = self.for_each_page(range, &mut |_, entry| {
            let value = entry.load(Ordering::Relaxed);
            let address = PhysAddr(value & ADDRESS_MASK);
            let bits = if value & SHARED != 0 {
                shared_bits(UserAccess {
                    writable: access.writable && value & WRITABLE != 0,
                    ..access
                })
            } else {
                entry_bits(access, address)
            };
            entry.store(address.0 | bits, Ordering::Relaxed);
            changed += 1;
            Continue(())
        });
        if changed > 0 {
            self.flush(start, pages);
        }
        changed
    }

    /// The program is about to write to the page `virt`, which is mapped with `access`
    /// (writable): makes sure that the entry allows it and that nobody else sees the write.
    /// A frame that others have too is replaced with a copy. Fine to call for a page that is
    /// writable already (another CPU was faster, or this one had an old entry in its TLB).
    ///
    /// The caller keeps others from changing the page's mapping meanwhile (the process's
    /// memory lock).
    pub fn make_writable(
        &self,
        virt: u64,
        access: UserAccess,
        reserve: Reserve,
    ) -> Result<(), MapError> {
        let shared = {
            let _guard = self.lock.lock();
            let entry = self.leaf(virt).ok_or(MapError::BadAddress)?;
            let value = entry.load(Ordering::Relaxed);
            if value & OWNED == 0 {
                return Err(MapError::BadAddress);
            }
            let address = PhysAddr(value & ADDRESS_MASK);
            if frames::is_unique(address) {
                entry.store(address.0 | entry_bits(access, address), Ordering::Relaxed);
                return Ok(());
            }
            // SAFETY: the entry holds a reference, and does not change under the lock.
            unsafe { SharedFrame::share(address) }
        };
        let copy = shared.duplicate(reserve).ok_or(MapError::OutOfMemory)?;
        drop(shared);
        // The old page goes first, on every CPU, and only then comes the new one. The other
        // way round, a CPU could still read the old frame through its TLB after another CPU
        // wrote to the new one, so two threads would see the same memory differently.
        self.unmap(virt, 1);
        self.map(virt, copy, access, reserve)
    }

    /// The frame and permissions mapped at the page `virt`, if any (the permissions of the
    /// entry: a page waiting to be copied shows as read-only).
    pub fn translate(&self, virt: u64) -> Option<(PhysAddr, UserAccess)> {
        let _guard = self.lock.lock();
        let value = self.leaf(virt)?.load(Ordering::Relaxed);
        (value & OWNED != 0).then(|| {
            let present = value & PRESENT != 0;
            let access = UserAccess {
                readable: present,
                writable: present && value & WRITABLE != 0,
                executable: present && value & NO_EXECUTE == 0,
            };
            (PhysAddr(value & ADDRESS_MASK), access)
        })
    }

    /// Another reference to the frame mapped at the page `virt`, if any.
    pub fn frame(&self, virt: u64) -> Option<SharedFrame> {
        let _guard = self.lock.lock();
        let value = self.leaf(virt)?.load(Ordering::Relaxed);
        // SAFETY: the entry holds a reference to its frame, and does not change under the
        // lock.
        (value & OWNED != 0).then(|| unsafe { SharedFrame::share(PhysAddr(value & ADDRESS_MASK)) })
    }

    /// How many pages are mapped (each counts here, shared or not).
    pub fn resident(&self) -> u64 {
        self.resident.load(Ordering::Relaxed)
    }

    /// Writes `bytes` to user address `virt` through the direct map, whatever the pages'
    /// permissions (the loader fills read-only code pages this way). Fails if a page in the
    /// range is not mapped, or is shared: the others must not see the change.
    pub fn write_bytes(&self, virt: u64, bytes: &[u8]) -> Result<(), MapError> {
        let mut done = 0;
        while done < bytes.len() {
            let address = virt + done as u64;
            let page = address & !(FRAME_SIZE - 1);
            let offset = (address - page) as usize;
            let length = (FRAME_SIZE as usize - offset).min(bytes.len() - done);
            let _guard = self.lock.lock();
            let entry = self.leaf(page).ok_or(MapError::BadAddress)?;
            let value = entry.load(Ordering::Relaxed);
            let frame = PhysAddr(value & ADDRESS_MASK);
            if value & OWNED == 0 || !frames::is_unique(frame) {
                return Err(MapError::BadAddress);
            }
            // SAFETY: the frame belongs to this space alone and stays mapped while we hold the
            // lock; `offset + length` is within the frame. The program may be writing to it at
            // the same time (see `copy_raw`), which only makes the bytes unpredictable.
            unsafe {
                frames::copy_raw(
                    bytes[done..].as_ptr(),
                    direct_map(frame).wrapping_add(offset),
                    length,
                )
            };
            done += length;
        }
        Ok(())
    }

    /// The address space of a forked process: the same pages, shared until one of the two
    /// writes to them. `None` if memory runs out for the page tables (as far as `reserve`
    /// allows).
    ///
    /// As in [`make_writable`](Self::make_writable), the caller holds the process's memory
    /// lock.
    pub fn duplicate(&self, reserve: Reserve) -> Option<Self> {
        let copy = Self::new(reserve)?;
        let result = self.for_each_page(0..USER_END, &mut |virt, entry| {
            // Read-only from now on, for the parent too (unless the page is for sharing). One
            // atomic step: the CPU itself sets bits in the entry (accessed, dirty) while
            // programs run.
            let value = if entry.load(Ordering::Relaxed) & SHARED != 0 {
                entry.load(Ordering::Relaxed)
            } else {
                entry.fetch_and(!WRITABLE, Ordering::Relaxed) & !WRITABLE
            };
            // SAFETY: the entry holds a reference, and does not change under the lock.
            let frame = unsafe { SharedFrame::share(PhysAddr(value & ADDRESS_MASK)) };
            match copy.put(virt, frame, value & !ADDRESS_MASK, reserve) {
                Ok(()) => Continue(()),
                Err(_) => Break(()),
            }
        });
        // The child must not run before every CPU has forgotten the write permission, or a
        // thread of the parent could change what the child sees. Also when memory ran out:
        // the entries are read-only now, so nobody would flush them later.
        self.flush(0, USER_END / FRAME_SIZE);
        result.is_continue().then_some(copy)
    }

    /// The physical address of the PML4, for CR3.
    pub(crate) fn root(&self) -> PhysAddr {
        self.root
    }

    /// Bookkeeping for the task switch: this space was loaded into / removed from CR3 on
    /// the current CPU.
    pub(crate) fn note_loaded(&self) {
        // SeqCst pairs with `flush`: either `flush` sees this CPU as active, or this CPU
        // loads CR3 (dropping old translations) after the page table change.
        self.active.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn note_unloaded(&self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }

    /// The level-1 entry for `virt`, without creating tables. Hold `lock`.
    fn leaf(&self, virt: u64) -> Option<&AtomicU64> {
        if !is_user_page(virt) {
            return None;
        }
        let mut unused = 0;
        // SAFETY: `root` is this space's live PML4; the caller holds `lock`.
        let entry = unsafe { paging::walk(self.root, virt, 1, Create::No, &mut unused) }?;
        // SAFETY: the entry is inside a live table of this space, which lives as long as the
        // space; from here on it is only used as an atomic.
        Some(unsafe { AtomicU64::from_ptr(entry) })
    }

    /// Calls `visit(virtual address, entry)` for every level-1 entry in `range` that holds a
    /// frame, in order, until it breaks. Hold `lock`.
    fn visit_pages(
        &self,
        range: Range<u64>,
        visit: &mut dyn FnMut(u64, &AtomicU64) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let range = range.start..range.end.min(USER_END);
        // SAFETY: `root` is this space's live PML4, whose tables only change under `lock`,
        // which the caller holds.
        unsafe { visit_table(self.root, 4, 0, &range, visit) }
    }

    /// The same, but takes the lock itself, for [`WALK_BATCH`] pages at a time: interrupts
    /// are off while it is held, and a large program has hundreds of thousands of pages. The
    /// caller keeps the mapping from changing in between (the process's memory lock).
    fn for_each_page(
        &self,
        range: Range<u64>,
        visit: &mut dyn FnMut(u64, &AtomicU64) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut cursor = range.start;
        loop {
            let rest = cursor..range.end;
            let mut left = WALK_BATCH;
            let mut result = Continue(());
            let _guard = self.lock.lock();
            let walk = self.visit_pages(rest, &mut |virt, entry| {
                if left == 0 {
                    return Break(());
                }
                left -= 1;
                cursor = virt + FRAME_SIZE;
                result = visit(virt, entry);
                result
            });
            if walk.is_continue() || result.is_break() {
                return result;
            }
        }
    }

    /// TLB shootdown after a change; other CPUs only if they may use this space. It waits
    /// for them, so no spin lock may be held.
    fn flush(&self, start: u64, pages: u64) {
        // Interrupts off from looking at this CPU's CR3 to flushing its TLB: moved to another
        // CPU in between, the task would leave this one with its old entries.
        let were_enabled = interrupts::disable();
        let here = paging::read_cr3() & ADDRESS_MASK == self.root.0;
        let active = self.active.load(Ordering::SeqCst);
        let on_others = active > u32::from(here);
        tlb::flush(self.root, start, pages, on_others);
        if were_enabled {
            interrupts::enable();
        }
    }
}

impl Drop for UserSpace {
    fn drop(&mut self) {
        // No CPU has it in CR3 (every running task holds a reference to its space), so no CPU
        // has its translations cached either: freeing needs no shootdown.
        assert_eq!(
            self.active.load(Ordering::SeqCst),
            0,
            "dropping an address space that is still loaded"
        );
        // SAFETY: nothing uses this space any more; its user half is freed exactly once.
        unsafe { free_table(self.root, 4, 0..256) };
        // SAFETY: the PML4 itself; its kernel half only points to shared tables, not freed.
        drop(unsafe { Frame::from_address(self.root) });
    }
}

/// Frees what the entries `range` of the table at `level` point to: the page frames (level 1)
/// or the lower tables, recursively.
///
/// # Safety
///
/// The table must be a live page table that nothing uses any more, owning what it points to.
unsafe fn free_table(table: PhysAddr, level: u32, range: core::ops::Range<usize>) {
    let entries = direct_map(table).cast::<u64>();
    for index in range {
        // SAFETY: `index < 512`, inside the table frame, reached through the direct map.
        let value = unsafe { entries.add(index).read() };
        let owns = if level > 1 { PRESENT } else { OWNED };
        if value & owns == 0 {
            continue;
        }
        let address = PhysAddr(value & ADDRESS_MASK);
        if level > 1 {
            // SAFETY: a present entry above level 1 points to a lower table of this space.
            unsafe { free_table(address, level - 1, 0..512) };
        }
        if level > 1 {
            // SAFETY: the entry owned this table, and nothing uses it now.
            drop(unsafe { Frame::from_address(address) });
        } else {
            // SAFETY: the entry held this reference, and nothing uses the entry now.
            drop(unsafe { SharedFrame::from_address(address) });
        }
    }
}

/// The recursive part of [`UserSpace::for_each_page`], for the table at `level` that covers
/// addresses from `base` on. Tables that do not exist are skipped as a whole, so a large
/// range with few pages is quick.
///
/// # Safety
///
/// The table must be a live page table of a user address space whose lock is held.
unsafe fn visit_table(
    table: PhysAddr,
    level: u32,
    base: u64,
    range: &Range<u64>,
    visit: &mut dyn FnMut(u64, &AtomicU64) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let entries = direct_map(table).cast::<u64>();
    /// Entries in one table.
    const ENTRIES: u64 = 512;
    // The entries of this table that cover some of the range.
    let span = FRAME_SIZE << (9 * (level - 1));
    let first = range.start.saturating_sub(base) / span;
    let last = range.end.saturating_sub(base).div_ceil(span).min(ENTRIES);
    for index in first..last {
        // SAFETY: `index < 512`, inside the table frame, reached through the direct map; the
        // entry is only used as an atomic while the lock is held.
        let entry = unsafe { AtomicU64::from_ptr(entries.add(index as usize)) };
        let value = entry.load(Ordering::Relaxed);
        let virt = base + index * span;
        if level == 1 {
            if value & OWNED != 0 {
                visit(virt, entry)?;
            }
        } else if value & PRESENT != 0 {
            // SAFETY: a present entry above level 1 points to a lower table of this space.
            unsafe {
                visit_table(
                    PhysAddr(value & ADDRESS_MASK),
                    level - 1,
                    virt,
                    range,
                    visit,
                )
            }?;
        }
    }
    Continue(())
}

fn is_user_page(virt: u64) -> bool {
    virt.is_multiple_of(FRAME_SIZE) && virt < USER_END
}

/// The entry's bits for a shared page: writable exactly if `access` says so.
fn shared_bits(access: UserAccess) -> u64 {
    if access.is_none() {
        return OWNED | SHARED;
    }
    Access {
        writable: access.writable,
        executable: access.executable,
        user: true,
    }
    .entry_bits()
        | USER
        | OWNED
        | SHARED
}

/// The entry's bits for a page with `access` and the frame at `address`. Writable only if the
/// frame has no other references: the first write to a shared one must fault.
fn entry_bits(access: UserAccess, address: PhysAddr) -> u64 {
    if access.is_none() {
        return OWNED;
    }
    Access {
        writable: access.writable && frames::is_unique(address),
        executable: access.executable,
        user: true,
    }
    .entry_bits()
        | USER
        | OWNED
}
