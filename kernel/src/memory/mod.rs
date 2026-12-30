// SPDX-License-Identifier: GPL-2.0-only

//! A process's memory: which parts of its address space are in use ("areas") and for what,
//! the program break (`brk`), `mmap` and its relatives, and the stack that grows on demand.
//!
//! **Demand paging.** The areas say what the program may use; no memory is behind an area
//! until the program touches it. The first access to a page finds no page table entry and
//! raises a page fault; [`AddressSpace::fault`] looks the address up in the areas, gives the
//! page a zeroed frame (or, for a mapped file, the page of the file: `files`), and the program
//! runs the same instruction again. So the areas are the truth about what is mapped with which
//! access, and the page tables (`UserSpace`) only hold what was needed so far. An access the
//! areas do not allow is the program's mistake (`SIGSEGV`).
//!
//! **Copy-on-write.** After `fork` parent and child share their pages, read-only in both page
//! tables, while the areas still say "writable". That difference is how a fault on such a
//! page is told from a forbidden write: the writer gets its own copy
//! (`UserSpace::make_writable`). A private mapping of a file works the same way, with the
//! page cache as the other owner.
//!
//! Every page of anonymous memory is zeroed first, so a program never sees what another
//! process (or the kernel) had there.
//!
//! - `areas`: the list of areas;
//! - `files`: mapped files, and `msync`;
//! - `advice`: `madvise`;
//! - `remap`: `mremap`.

mod advice;
mod areas;
mod files;
mod remap;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::{self, Reserve};
use ochra_frame::mm::user::{MapError, USER_END, UserAccess, UserSpace};

use crate::errno::{EACCES, EEXIST, EFAULT, EINVAL, ENOMEM, EOPNOTSUPP, EOVERFLOW, EPERM, Errno};
use crate::file::OpenFile;
use crate::pressure;
use crate::sched::Mutex;
use crate::vfs::{DenyWrite, Page, PageCache};
use areas::{Area, Areas, FilePart, Flags, Kind};
use files::{FilePage, Request, Sharing};

pub use files::{MappedFile, try_unmap_file, unmap_file, write_protect_file};
#[cfg(feature = "selftest")]
pub use files::{for_each_idle_user, for_each_user};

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

/// The largest file (and so the largest offset): `MAX_LFS_FILESIZE` on 64-bit Linux.
const MAX_FILE_SIZE: u64 = i64::MAX as u64;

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
    /// Atomic instructions work on the memory: they always do here.
    pub const SEM: u64 = 8;
    pub const ALL: u64 = READ | WRITE | EXEC | SEM;
}

/// `mmap` flags (`include/uapi/linux/mman.h`, `asm-generic/mman-common.h`, `asm/mman.h`).
mod map {
    pub const SHARED: u64 = 0x01;
    pub const PRIVATE: u64 = 0x02;
    pub const SHARED_VALIDATE: u64 = 0x03;
    pub const TYPE: u64 = 0x0f;
    pub const FIXED: u64 = 0x10;
    pub const LOCKED: u64 = 0x2000;
    pub const NORESERVE: u64 = 0x4000;
    pub const POPULATE: u64 = 0x8000;
    pub const NONBLOCK: u64 = 0x1_0000;
    pub const FIXED_NOREPLACE: u64 = 0x10_0000;
    /// What `MAP_SHARED_VALIDATE` accepts (Linux's `LEGACY_MAP_MASK`): the point of that type
    /// is that a flag the kernel does not know is an error. The last three are
    /// `MAP_UNINITIALIZED` and the two sizes of huge pages.
    pub const VALIDATED: u64 = 0x7_f9f3 | 0x400_0000 | 21 << 26 | 30 << 26;
}

/// Turns `PROT_*` bits into page permissions: `EACCES` for writable and executable at once.
/// User memory is W^X too, for now (docs/decisions.md); Linux refuses the same way when
/// SELinux forbids `execmem`. JIT compilers will need a way around it later.
fn access(protection: u64) -> Result<UserAccess, Errno> {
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
    /// The file mapped there ends before the page, or could not be read (`SIGBUS`).
    Bus,
}

/// What [`Memory::fault`] did.
enum Fault {
    /// The page is ready.
    Done,
    /// It needs this page of a file first.
    Needs(Request),
}

/// A mapped range with the same access, for `/proc/<pid>/maps`.
pub struct Region {
    pub start: u64,
    pub end: u64,
    pub access: UserAccess,
    pub shared: bool,
    /// Where `start` is in the file, in bytes.
    pub offset: u64,
    pub file: Option<Arc<MappedFile>>,
    /// `[heap]`, `[stack]`, or empty.
    pub name: &'static str,
}

/// An address space: what is mapped where, and the page tables for it. The threads of a process
/// share one, and so do processes that asked for it (`vfork`, `CLONE_VM`).
pub struct AddressSpace {
    /// How many processes run in it. The `Arc` cannot tell: others hold it for a moment too, for
    /// instance to look at it for `/proc`.
    users: AtomicU32,
    pub tables: Arc<UserSpace>,
    /// Whoever changes the address space holds this lock; it may be held for long (a page is
    /// copied), so it is one that sleeps. It is never held while waiting for a disk: see
    /// `files`.
    pub memory: Mutex<Memory>,
}

impl AddressSpace {
    /// An empty one. `mmap` without an address looks for free space below `mmap_base`.
    pub fn new(mmap_base: u64) -> Result<Arc<Self>, Errno> {
        let tables = UserSpace::new(Reserve::Keep).ok_or(ENOMEM)?;
        Ok(Arc::new(Self {
            users: AtomicU32::new(1),
            tables: Arc::new(tables),
            memory: Mutex::new(Memory::new(mmap_base)),
        }))
    }

    /// The same one for another process.
    pub fn share(self: &Arc<Self>) -> Arc<Self> {
        self.users.fetch_add(1, Ordering::Relaxed);
        self.clone()
    }

    /// Whether another process runs in it as well.
    pub fn is_shared(&self) -> bool {
        self.users.load(Ordering::Relaxed) > 1
    }

    /// A process runs in it no more. With the last one the files that are mapped go: someone
    /// may still hold the address space itself for a moment, but the program's file is to be
    /// free for writing once its end is known.
    pub fn leave(&self) {
        if self.users.fetch_sub(1, Ordering::AcqRel) == 1 {
            let memory = core::mem::replace(&mut *self.memory.lock(), Memory::new(0));
            drop(memory);
        }
    }

    /// The address space for the child of `fork`: the same areas, and the same pages until
    /// someone writes to them. `reserve`: whose memory the new page tables are.
    pub fn fork(&self, reserve: Reserve) -> Result<Arc<Self>, Errno> {
        // Under one lock, so that the areas and the pages belong together.
        let memory = self.memory.lock();
        let tables = self.tables.duplicate(reserve).ok_or(ENOMEM)?;
        let copy = memory.duplicate(&tables)?;
        let child = Arc::new(Self {
            users: AtomicU32::new(1),
            tables: Arc::new(tables),
            memory: Mutex::new(copy),
        });
        // Before the parent's lock goes: whoever unmaps a file's pages everywhere finds them
        // either still here or already there (`PageCache::next_user`).
        let mut copy = child.memory.lock();
        let registered = copy
            .areas
            .iter()
            .filter_map(|area| area.file.as_ref())
            .try_for_each(|part| part.file.cache().add_user(&child, Some(self)));
        if let Err(errno) = registered {
            // Someone going through the users may hold the child for a moment more, but it
            // must not be the one who closes the files.
            *copy = Memory::new(0);
            return Err(errno);
        }
        drop(copy);
        drop(memory);
        Ok(child)
    }

    /// Makes the page at `address` ready for `touch`, as the areas allow: maps a zeroed page
    /// or a page of a file where none is yet, copies a shared page before a write, grows the
    /// stack. `Ok` also when the page was ready all along (another thread was faster). May
    /// wait for a disk.
    pub fn fault(&self, address: u64, touch: Touch, reserve: Reserve) -> Result<(), FaultError> {
        self.fault_while(address, touch, reserve, || ())
    }

    /// The same; calls `meanwhile` when a page of a file is ready but not mapped yet. No lock on
    /// the process's memory is held then, so others may change everything: the self-tests do.
    pub fn fault_while(
        &self,
        address: u64,
        touch: Touch,
        reserve: Reserve,
        mut meanwhile: impl FnMut(),
    ) -> Result<(), FaultError> {
        let fault = |ready: Option<&FilePage>| {
            self.memory
                .lock()
                .fault(&self.tables, address, touch, reserve, ready)
        };
        let mut request = match fault(None)? {
            Fault::Done => return Ok(()),
            Fault::Needs(request) => request,
        };
        loop {
            let ready = request.prepare(reserve)?;
            meanwhile();
            let next = fault(Some(&ready))?;
            // Lets go of the file's write lock, which `finish` may need.
            drop(ready);
            match next {
                Fault::Done => {
                    request.finish();
                    return Ok(());
                }
                // Someone changed the mapping or the file meanwhile.
                Fault::Needs(other) => request = other,
            }
        }
    }

    /// Makes every page of the range ready, up to the first that cannot be.
    fn populate(&self, start: u64, end: u64, touch: Touch) -> Result<(), (u64, FaultError)> {
        for page in (start..end).step_by(FRAME_SIZE as usize) {
            self.fault(page, touch, Reserve::Keep)
                .map_err(|error| (page, error))?;
        }
        Ok(())
    }

    /// `mmap(address, length, protection, flags, file, offset)`; without a file, anonymous
    /// memory. `offset` is a multiple of the page size.
    pub fn mmap(
        self: &Arc<Self>,
        address: u64,
        length: u64,
        protection: u64,
        flags: u64,
        file: Option<&Arc<OpenFile>>,
        offset: u64,
    ) -> Result<u64, Errno> {
        // Bits that mean nothing are ignored here, as on Linux (`mprotect` refuses them).
        let access = access(protection)?;
        if length == 0 {
            return Err(EINVAL);
        }
        let length = page_up(length).ok_or(ENOMEM)?;
        let shared = match flags & map::TYPE {
            map::PRIVATE => false,
            map::SHARED => true,
            map::SHARED_VALIDATE if file.is_some() => {
                if flags & !map::VALIDATED != 0 {
                    return Err(EOPNOTSUPP);
                }
                true
            }
            _ => return Err(EINVAL),
        };
        let zeros = |first| FilePart {
            file: MappedFile::anonymous(length),
            first,
            shared: true,
            may_write: true,
        };
        let part = match file {
            None => shared.then(|| zeros(0)),
            Some(file) => {
                if offset
                    .checked_add(length)
                    .is_none_or(|end| end > MAX_FILE_SIZE)
                {
                    return Err(EOVERFLOW);
                }
                let sharing = Sharing::check(file, shared, access.writable)?;
                match MappedFile::new(file)? {
                    Some(file) => Some(FilePart {
                        file,
                        first: offset / FRAME_SIZE,
                        shared: sharing.shared,
                        may_write: sharing.may_write,
                    }),
                    // `/dev/zero`.
                    None => shared.then(|| zeros(0)),
                }
            }
        };
        // Shared pages of a file are the file's memory, not the program's.
        let takes_memory = !shared || file.is_none();
        if access.writable && takes_memory && flags & map::NORESERVE == 0 {
            check_commitment(length)?;
        }
        let start = {
            let mut memory = self.memory.lock();
            let start = memory.place(address, length, flags)?;
            self.put_area(
                &mut memory,
                Area {
                    start,
                    end: start + length,
                    access,
                    kind: Kind::Plain,
                    flags: Flags::default(),
                    file: part,
                },
            )?;
            start
        };
        if let Some(path) = file.and_then(|file| file.file.path()) {
            crate::vfs::touch_accessed(&path);
        }
        if flags & (map::POPULATE | map::LOCKED) != 0 && flags & map::NONBLOCK == 0 {
            let touch = if access.writable && !shared {
                Touch::Write
            } else {
                Touch::Read
            };
            // Only a hint to make the pages now: as on Linux, running out of memory on the
            // way is not an error (and here it does not kill the program either).
            let _ = self.populate(start, start + length, touch);
        }
        Ok(start)
    }

    /// Adds `area`, in place of whatever is mapped there. If it fails, nothing has changed.
    fn put_area(self: &Arc<Self>, memory: &mut Memory, area: Area) -> Result<(), Errno> {
        let (start, end) = (area.start, area.end);
        if let Some(part) = &area.file {
            part.file.cache().add_user(self, None)?;
        }
        // Room for the new area too, so nothing fails once the old ones are gone.
        memory.areas.prepare(memory.areas.cuts(start, end) + 1)?;
        memory.unmap(&self.tables, start, end, false)?;
        memory.areas.insert(area);
        Ok(())
    }

    /// Maps a part of a program that is being loaded at `start..end` (page-aligned), in place
    /// of what is there: anonymous memory, or `file` from its page `first` on. `EINVAL` if it
    /// cannot be there.
    pub fn map_program(
        self: &Arc<Self>,
        start: u64,
        end: u64,
        access: UserAccess,
        file: Option<(&Arc<MappedFile>, u64)>,
    ) -> Result<(), Errno> {
        if start < MIN_ADDRESS || end > USER_END || start >= end {
            return Err(EINVAL);
        }
        if access.writable {
            check_commitment(end - start)?;
        }
        let area = Area {
            file: file.map(|(file, first)| FilePart {
                file: file.clone(),
                first,
                shared: false,
                may_write: true,
            }),
            ..Area::anonymous(start, end, access, Kind::Plain)
        };
        self.put_area(&mut self.memory.lock(), area)
    }
}

pub struct Memory {
    areas: Areas,
    /// The program break: `brk_start..brk` is the heap that `brk` grows and shrinks; its
    /// pages are `brk_start..page_up(brk)`.
    brk_start: u64,
    brk: u64,
    /// `mmap` without an address looks for free space below this (top down, as Linux).
    mmap_base: u64,
    /// Keeps others from opening the program's file for writing while it runs.
    program: Option<DenyWrite>,
}

impl Memory {
    pub fn new(mmap_base: u64) -> Self {
        Self {
            areas: Areas::default(),
            brk_start: 0,
            brk: 0,
            mmap_base,
            program: None,
        }
    }

    pub fn set_program(&mut self, program: DenyWrite) {
        self.program = Some(program);
    }

    /// The same layout for the child of `fork`, whose page tables `tables` are a copy of this
    /// process's: what the child should not have (`madvise`) is unmapped there.
    fn duplicate(&self, tables: &UserSpace) -> Result<Self, Errno> {
        let mut areas = Areas::with_room(self.areas.len())?;
        for area in self.areas.iter() {
            let Flags {
                dont_fork,
                wipe_on_fork,
                guard,
            } = area.flags;
            if dont_fork || wipe_on_fork {
                tables.unmap(area.start, (area.end - area.start) / FRAME_SIZE);
            }
            if !dont_fork {
                let mut area = area.clone();
                // A guard region is wiped too, as on Linux.
                area.flags.guard = guard && !wipe_on_fork;
                areas.insert(area);
            }
        }
        Ok(Self {
            areas,
            brk_start: self.brk_start,
            brk: self.brk,
            mmap_base: self.mmap_base,
            program: self.program.clone(),
        })
    }

    /// What is mapped, by address (`/proc/<pid>/maps`).
    pub fn regions(&self) -> Result<Vec<Region>, Errno> {
        let mut regions: Vec<Region> = Vec::new();
        pressure::reserve_room(&mut regions, self.areas.len())?;
        let mut before: Option<&Area> = None;
        for area in self.areas.iter() {
            if area.kind == Kind::StackGap {
                continue;
            }
            if let Some(region) = regions.last_mut()
                && before.is_some_and(|before| before.continues_in(area, false))
            {
                region.end = area.end;
            } else {
                regions.push(Region {
                    start: area.start,
                    end: area.end,
                    access: area.access,
                    shared: area.is_shared(),
                    offset: area.file.as_ref().map_or(0, |part| part.first * FRAME_SIZE),
                    file: area.file.as_ref().map(|part| part.file.clone()),
                    name: match area.kind {
                        Kind::Heap => "[heap]",
                        Kind::Stack => "[stack]",
                        Kind::Plain | Kind::StackGap => "",
                    },
                });
            }
            before = Some(area);
        }
        Ok(regions)
    }

    /// See [`AddressSpace::fault`]; `ready` is the page that the last [`Fault::Needs`] asked
    /// for.
    fn fault(
        &mut self,
        tables: &UserSpace,
        address: u64,
        touch: Touch,
        reserve: Reserve,
        ready: Option<&FilePage>,
    ) -> Result<Fault, FaultError> {
        let page = page_down(address);
        let in_gap = |area: &Area| area.kind == Kind::StackGap;
        if self.areas.find(address).is_some_and(in_gap)
            && !self.areas.grow_stack(page, STACK_GUARD_GAP)
        {
            return Err(FaultError::NotMapped);
        }
        let area = self.areas.find(address).ok_or(FaultError::NotMapped)?;
        if area.flags.guard {
            return Err(FaultError::NotMapped);
        }
        let allowed = match touch {
            Touch::Read => area.access.readable,
            Touch::Write => area.access.writable,
            Touch::Execute => area.access.executable,
        };
        if !allowed {
            return Err(FaultError::NoAccess);
        }
        let write = touch == Touch::Write;
        let mapped = tables.translate(page).map(|(_, access)| access);
        if mapped.is_some_and(|access| access.writable || !write) {
            return Ok(Fault::Done);
        }
        let result = match &area.file {
            // Here and below: mapped, but not for writing.
            None if mapped.is_some() => tables.make_writable(page, area.access, reserve),
            None => map_zeroed(tables, page, area.access, reserve),
            Some(part) if mapped.is_some() && !part.shared => {
                tables.make_writable(page, area.access, reserve)
            }
            Some(part) => {
                let index = part.first + (page - area.start) / FRAME_SIZE;
                let shared_write = part.shared && write;
                let ready = ready.and_then(|ready| ready.page_for(part, index, shared_write));
                let cached = match ready {
                    Some(ready) => Some(ready.clone()),
                    // The write has to be announced first (`Request::prepare`).
                    None if shared_write => None,
                    None => part.file.cache().cached_now(index),
                };
                let Some(cached) = cached else {
                    return Ok(Fault::Needs(Request::new(part, index, shared_write)));
                };
                map_file_page(
                    tables,
                    page,
                    area.access,
                    part.shared,
                    &cached,
                    write,
                    reserve,
                )
            }
        };
        match result {
            Ok(()) => Ok(Fault::Done),
            Err(MapError::OutOfMemory) => Err(FaultError::NoMemory),
            // Cannot happen: the areas are in the user half, and the lock on this `Memory`
            // keeps others from mapping the page meanwhile.
            Err(MapError::BadAddress | MapError::AlreadyMapped) => Err(FaultError::NotMapped),
        }
    }

    /// Which byte of which file is at `address`, if it is in memory shared through a file (also
    /// shared anonymous memory); `None` for memory of the process's own. `EFAULT` if the program
    /// cannot read there.
    pub fn shared_place(&self, address: u64) -> Result<Option<(Arc<PageCache>, u64)>, Errno> {
        let area = self
            .areas
            .find(address)
            .filter(|area| area.access.readable && !area.flags.guard)
            .ok_or(EFAULT)?;
        Ok(area.file.as_ref().filter(|part| part.shared).map(|part| {
            let offset = part.first * FRAME_SIZE + (address - area.start);
            (part.file.cache().clone(), offset)
        }))
    }

    /// Where `mmap` puts `length` bytes: at `address` if `flags` or free space there say so.
    pub fn place(&self, address: u64, length: u64, flags: u64) -> Result<u64, Errno> {
        if flags & (map::FIXED | map::FIXED_NOREPLACE) != 0 {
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
            if flags & map::FIXED_NOREPLACE != 0 && !self.areas.is_free(address, end) {
                return Err(EEXIST);
            }
            return Ok(address);
        }
        // The address is only a hint: used if it is free, otherwise anything goes.
        let hint = page_down(address);
        let hint_fits = hint >= MIN_ADDRESS
            && hint
                .checked_add(length)
                .is_some_and(|end| end <= USER_END && self.areas.is_free(hint, end));
        if hint_fits {
            return Ok(hint);
        }
        self.areas.find_free(length, self.mmap_base).ok_or(ENOMEM)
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
        let none = UserAccess::NONE;
        self.areas
            .insert(Area::anonymous(reserved, bottom, none, Kind::StackGap));
        let access = UserAccess::READ_WRITE;
        self.areas
            .insert(Area::anonymous(bottom, top, access, Kind::Stack));
        Ok(())
    }

    /// Writes `bytes` at `address` into anonymous memory of a program that does not run yet,
    /// whatever its access; maps the pages it needs.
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
        let access = UserAccess::READ_WRITE;
        self.areas
            .insert(Area::anonymous(old_end, new_end, access, Kind::Heap));
        Ok(())
    }

    /// `munmap(address, length)`. Holes in the range are fine. `ENOMEM` if it would cut an
    /// area in two and there may be no more areas.
    pub fn munmap(&mut self, space: &UserSpace, address: u64, length: u64) -> Result<(), Errno> {
        let end = check_range(address, length)?;
        self.unmap(space, address, end, true)
    }

    /// `mprotect(address, length, protection)`. Fails with `ENOMEM` if part of the range is
    /// not mapped, as Linux, and with `EACCES` if it would let the program write to a file that
    /// was opened only for reading.
    pub fn mprotect(
        &mut self,
        space: &UserSpace,
        address: u64,
        length: u64,
        protection: u64,
    ) -> Result<(), Errno> {
        if protection & !prot::ALL != 0 {
            return Err(EINVAL);
        }
        let access = access(protection)?;
        if length == 0 && address.is_multiple_of(FRAME_SIZE) {
            return Ok(());
        }
        let end = check_range(address, length)?;
        if !self.areas.covers(address, end) {
            return Err(ENOMEM);
        }
        let read_only = |area: &Area| area.file.as_ref().is_some_and(|part| !part.may_write);
        if access.writable && self.areas.within(address, end).any(read_only) {
            return Err(EACCES);
        }
        self.areas.prepare(self.areas.cuts(address, end))?;
        self.areas.update(address, end, |area| area.access = access);
        space.protect(address, (end - address) / FRAME_SIZE, access);
        Ok(())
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
        self.areas
            .iter()
            .filter(|area| area.kind != Kind::StackGap)
            .map(|area| area.end - area.start)
            .sum()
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

/// Maps the cached page of a file at `page`, or a private copy of it for writing. (Shared and
/// about to be written: the write was announced, so it is allowed.)
fn map_file_page(
    tables: &UserSpace,
    page: u64,
    access: UserAccess,
    shared: bool,
    cached: &Page,
    write: bool,
    reserve: Reserve,
) -> Result<(), MapError> {
    let frame = files::frame_of(cached);
    if shared {
        match tables.translate(page) {
            Some((mapped, _)) if mapped == frame.address() => {
                tables.allow_write(page);
                return Ok(());
            }
            Some(_) => {
                tables.unmap(page, 1);
            }
            None => {}
        }
        let access = UserAccess {
            writable: write,
            ..access
        };
        tables.map_shared(page, frame, access, reserve)
    } else if write {
        let copy = frame.duplicate(reserve).ok_or(MapError::OutOfMemory)?;
        tables.map(page, copy, access, reserve)
    } else {
        // Read-only for now even if `access` allows writing: the cache has the frame too.
        tables.map(page, frame, access, reserve)
    }
}

/// Linux's default overcommit rule (`vm.overcommit_memory` 0): a program may ask for more
/// memory than there is in total, but not for more than that in one piece.
fn check_commitment(length: u64) -> Result<(), Errno> {
    if length / FRAME_SIZE > frames::stats().total {
        return Err(ENOMEM);
    }
    Ok(())
}

/// Checks an `munmap`/`mprotect` range; returns its page-aligned end.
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
