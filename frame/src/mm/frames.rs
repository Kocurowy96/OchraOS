// SPDX-License-Identifier: GPL-2.0-only

//! The physical frame allocator.
//!
//! It keeps one bit per 4 KiB frame of physical memory (a "bitmap"): 1 = in use or not RAM,
//! 0 = free. 256 MiB of RAM need 65536 bits = 8 KiB of bitmap; 64 GiB need 2 MiB. The bitmap
//! itself is stored in the first free region that is large enough.
//!
//! Frames are handed out as [`Frame`] values that *own* the frame: a `Frame` cannot be copied,
//! and dropping it gives the frame back. So safe code cannot free a frame twice or keep using
//! it after freeing it — the usual memory-corrupting bugs of a C kernel.
//!
//! A frame that several page tables map (after `fork`, until someone writes to it), or that
//! holds a page of a cached file, is a [`SharedFrame`] instead: every page table entry (and
//! the cache) holds one reference, counted per frame, and the last one to go frees the frame.
//!
//! The last part of free memory is a reserve ([`Reserve`]): programs cannot use it up, so the
//! kernel can still do its own work (grow its heap, write a disk's data back) when they have
//! taken everything else. See `docs/memory.md`.
//!
//! Only `Usable` memory is managed for now. "Bootloader reclaimable" memory still holds Limine's
//! page tables and our boot stack; it can join once we run on our own page tables.

use core::arch::asm;
use core::fmt;
use core::sync::atomic::{AtomicU32, Ordering, fence};

use spin::Once;

use super::{FRAME_SIZE, PhysAddr, direct_map};
use crate::boot::{BootInfo, MemoryKind};
use crate::sync::IrqMutex;

/// The allocator, created once by [`init`]. The lock makes it safe to use from several CPUs.
static ALLOCATOR: Once<IrqMutex<Bitmap>> = Once::new();
/// How many [`SharedFrame`]s there are of each frame, by frame number. Set by [`init`].
static REFERENCES: Once<&'static [AtomicU32]> = Once::new();

/// How far into the reserve an allocation may go. The reserve is the last part of free
/// memory; what it is for decides who may touch it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reserve {
    /// Not at all: memory a program asked for, directly or not (its pages, page tables,
    /// kernel stacks, cached files, pipes).
    Keep,
    /// Down to half of it: for init, which must not die, but must not starve the kernel
    /// either.
    Half,
    /// All of it: for the kernel's own work, which cannot wait or fail (the heap, buffers
    /// for disk transfers).
    All,
}

/// The reserve: this part of all frames...
const RESERVE_FRACTION: u64 = 32;
/// ...but at least 2 MiB and at most 128 MiB.
const MIN_RESERVE: u64 = 2 * 1024 * 1024 / FRAME_SIZE;
const MAX_RESERVE: u64 = 128 * 1024 * 1024 / FRAME_SIZE;

/// One owned 4 KiB frame of physical memory. Dropping it frees the frame.
pub struct Frame {
    address: PhysAddr,
}

impl Frame {
    /// Physical start address (always a multiple of [`FRAME_SIZE`]).
    pub fn address(&self) -> PhysAddr {
        self.address
    }

    /// Fills the frame with zeros.
    pub fn zero(&mut self) {
        let start = direct_map(self.address);
        // SAFETY: the frame is RAM reachable through the direct map and owned by `self`;
        // `&mut self` makes this the only access. `rep stosq` writes exactly one frame (the
        // direction flag is clear in the kernel).
        unsafe {
            asm!(
                "rep stosq",
                inout("rcx") FRAME_SIZE / 8 => _,
                inout("rdi") start => _,
                in("rax") 0_u64,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Reads the `index`-th 64-bit word of the frame. Panics if `index` is out of the frame.
    pub fn read_u64(&self, index: usize) -> u64 {
        let pointer = self.word(index);
        // SAFETY: `word` checked the bounds; the frame is RAM reachable through the direct map
        // and owned by `self`, so nothing else writes to it at the same time.
        unsafe { pointer.read_volatile() }
    }

    /// Writes the `index`-th 64-bit word of the frame. Panics if `index` is out of the frame.
    pub fn write_u64(&mut self, index: usize, value: u64) {
        let pointer = self.word(index);
        // SAFETY: as in `read_u64`; `&mut self` makes this the only access.
        unsafe { pointer.write_volatile(value) }
    }

    /// Reads the `index`-th 32-bit word of the frame. Panics if `index` is out of the frame.
    pub fn read_u32(&self, index: usize) -> u32 {
        assert!(
            index < FRAME_SIZE as usize / 4,
            "word {index} is outside the frame"
        );
        let pointer = direct_map(self.address).cast::<u32>().wrapping_add(index);
        // SAFETY: as in `read_u64`.
        unsafe { pointer.read_volatile() }
    }

    /// Writes the `index`-th 32-bit word of the frame. Panics if `index` is out of the frame.
    pub fn write_u32(&mut self, index: usize, value: u32) {
        assert!(
            index < FRAME_SIZE as usize / 4,
            "word {index} is outside the frame"
        );
        let pointer = direct_map(self.address).cast::<u32>().wrapping_add(index);
        // SAFETY: as in `write_u64`.
        unsafe { pointer.write_volatile(value) }
    }

    /// Copies `bytes` into the frame at `offset`. Panics if they do not fit.
    pub fn write_bytes(&mut self, offset: usize, bytes: &[u8]) {
        assert!(
            offset
                .checked_add(bytes.len())
                .is_some_and(|end| end <= FRAME_SIZE as usize),
            "{} bytes at offset {offset} do not fit into a frame",
            bytes.len()
        );
        let pointer = direct_map(self.address).wrapping_add(offset);
        // SAFETY: the range is inside the frame (checked above), which is RAM reachable through
        // the direct map and owned by `self`; `&mut self` makes this the only access, and
        // `bytes` cannot overlap it (safe code has no other reference into the frame).
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer, bytes.len()) };
    }

    /// Copies bytes from the frame at `offset` into `buffer`. Panics if they do not fit.
    pub fn read_bytes(&self, offset: usize, buffer: &mut [u8]) {
        assert!(
            offset
                .checked_add(buffer.len())
                .is_some_and(|end| end <= FRAME_SIZE as usize),
            "{} bytes at offset {offset} do not fit into a frame",
            buffer.len()
        );
        let pointer = direct_map(self.address).wrapping_add(offset);
        // SAFETY: as in `write_bytes`; the frame is only read.
        unsafe { core::ptr::copy_nonoverlapping(pointer, buffer.as_mut_ptr(), buffer.len()) };
    }

    /// Takes ownership of the frame at `address` again (the reverse of `into_address`).
    ///
    /// # Safety
    ///
    /// `address` must come from `into_address`, and the frame must not be owned by anything
    /// else (no other `Frame`, no page table entry that is still used).
    pub(crate) unsafe fn from_address(address: PhysAddr) -> Self {
        Self { address }
    }

    /// Gives up ownership without freeing the frame, e.g. because it became a page table or
    /// stack page that lives as long as the kernel. Returns its address.
    pub(crate) fn into_address(self) -> PhysAddr {
        let address = self.address;
        core::mem::forget(self);
        address
    }

    fn word(&self, index: usize) -> *mut u64 {
        assert!(
            index < FRAME_SIZE as usize / 8,
            "word {index} is outside the frame"
        );
        direct_map(self.address).cast::<u64>().wrapping_add(index)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        allocator().lock().free(self.address);
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Frame({:#x})", self.address.0)
    }
}

/// A frame that may be mapped in several places. Cloning adds a reference, dropping takes
/// one away; the last one frees the frame.
///
/// Programs may be writing to the frame at any time (through their page tables, on other
/// CPUs), so there are no references into its contents, only copies made by the CPU's string
/// instructions, which the compiler knows nothing about.
pub struct SharedFrame {
    address: PhysAddr,
}

impl SharedFrame {
    pub fn address(&self) -> PhysAddr {
        self.address
    }

    /// Whether this is the only reference. Nobody can add another one meanwhile: that takes
    /// a reference to clone.
    pub fn is_unique(&self) -> bool {
        is_unique(self.address)
    }

    /// A new frame with the same contents (for the first write after `fork`). `None` when
    /// memory runs out.
    pub fn duplicate(&self, reserve: Reserve) -> Option<Frame> {
        let copy = allocate_from(reserve)?;
        // SAFETY: both are whole frames of RAM, reachable through the direct map; the source
        // stays allocated while `self` exists, and nothing else uses the new one yet.
        unsafe {
            copy_raw(
                direct_map(self.address),
                direct_map(copy.address),
                FRAME_SIZE as usize,
            )
        };
        Some(copy)
    }

    /// Copies bytes from the frame at `offset` into `buffer`. Panics if they do not fit. If
    /// someone writes to the frame meanwhile, some of the bytes are old and some new.
    pub fn read_bytes(&self, offset: usize, buffer: &mut [u8]) {
        check_range(offset, buffer.len());
        // SAFETY: the range is inside the frame, which stays allocated while `self` exists;
        // `buffer` is the caller's and cannot be in it (nobody has references into it).
        unsafe {
            copy_raw(
                direct_map(self.address).wrapping_add(offset),
                buffer.as_mut_ptr(),
                buffer.len(),
            )
        };
    }

    /// Copies `bytes` into the frame at `offset`, for everyone who has it. Panics if they do
    /// not fit.
    pub fn write_bytes(&self, offset: usize, bytes: &[u8]) {
        check_range(offset, bytes.len());
        // SAFETY: as in `read_bytes`. Others may be using the frame at the same time, but
        // only through copies like this one or from user mode.
        unsafe {
            copy_raw(
                bytes.as_ptr(),
                direct_map(self.address).wrapping_add(offset),
                bytes.len(),
            )
        };
    }

    /// Reads the `index`-th 64-bit word. Panics if `index` is out of the frame.
    pub fn read_u64(&self, index: usize) -> u64 {
        assert!(
            index < FRAME_SIZE as usize / 8,
            "word {index} is outside the frame"
        );
        let mut value = 0;
        // SAFETY: the word is inside the frame (checked above), which stays allocated while
        // `self` exists; `value` is a local of the same size.
        unsafe {
            copy_raw(
                direct_map(self.address).wrapping_add(index * 8),
                (&raw mut value).cast(),
                size_of::<u64>(),
            )
        };
        value
    }

    /// Another reference to the frame at `address`.
    ///
    /// # Safety
    ///
    /// Someone (a page table entry the caller keeps from changing) must hold a reference to
    /// the frame during the call.
    pub(super) unsafe fn share(address: PhysAddr) -> Self {
        let before = references(address).fetch_add(1, Ordering::Relaxed);
        // As in `Arc`: a count that wrapped around would free a frame that is still used.
        // Every reference takes at least 8 bytes, so this needs 16 GiB of page tables.
        assert!(before < u32::MAX / 2, "too many references to a frame");
        Self { address }
    }

    /// Takes over the reference that a page table entry held (the reverse of
    /// `into_address`).
    ///
    /// # Safety
    ///
    /// `address` must come from `into_address`, once for each call, and the entry must be
    /// gone (from every TLB too, if the frame may be freed).
    pub(super) unsafe fn from_address(address: PhysAddr) -> Self {
        Self { address }
    }

    /// Gives the reference to a page table entry; returns the frame's address.
    pub(super) fn into_address(self) -> PhysAddr {
        let address = self.address;
        core::mem::forget(self);
        address
    }
}

impl From<Frame> for SharedFrame {
    fn from(frame: Frame) -> Self {
        let address = frame.into_address();
        // Nobody else knows the frame, so nobody looks at its count now.
        references(address).store(1, Ordering::Relaxed);
        Self { address }
    }
}

impl Clone for SharedFrame {
    fn clone(&self) -> Self {
        // SAFETY: `self` is a reference.
        unsafe { Self::share(self.address) }
    }
}

impl Drop for SharedFrame {
    fn drop(&mut self) {
        // As in `Arc`: everything done through the other references happened before the
        // frame is freed.
        if references(self.address).fetch_sub(1, Ordering::Release) == 1 {
            fence(Ordering::Acquire);
            // SAFETY: that was the last reference, so the frame is owned by nobody else.
            drop(unsafe { Frame::from_address(self.address) });
        }
    }
}

impl fmt::Debug for SharedFrame {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "SharedFrame({:#x})", self.address.0)
    }
}

/// Panics unless `length` bytes at `offset` are inside a frame.
fn check_range(offset: usize, length: usize) {
    assert!(
        offset
            .checked_add(length)
            .is_some_and(|end| end <= FRAME_SIZE as usize),
        "{length} bytes at offset {offset} are not inside a frame"
    );
}

/// Whether the frame at `address` (of a [`SharedFrame`]) has exactly one reference.
pub(super) fn is_unique(address: PhysAddr) -> bool {
    references(address).load(Ordering::Acquire) == 1
}

/// Whether `address` lies below the end of the RAM managed here (so the direct map reaches
/// it). `false` before [`init`].
pub(super) fn is_in_ram(address: PhysAddr) -> bool {
    REFERENCES
        .get()
        .is_some_and(|references| address.0 / FRAME_SIZE < references.len() as u64)
}

fn references(address: PhysAddr) -> &'static AtomicU32 {
    let references = REFERENCES
        .get()
        .expect("frames::init is called before the first allocation");
    &references[(address.0 / FRAME_SIZE) as usize]
}

/// Copies `length` bytes with `rep movsb`. For memory that a program may be changing at the
/// same time: Rust's own copies must not race with other writes, while an instruction the
/// compiler does not see just copies whatever is there.
///
/// # Safety
///
/// `source` must be valid for reading and `target` for writing `length` bytes, and they must
/// not overlap.
pub(super) unsafe fn copy_raw(source: *const u8, target: *mut u8, length: usize) {
    // SAFETY: guaranteed by the caller; the direction flag is clear in the kernel.
    unsafe {
        asm!(
            "rep movsb",
            inout("rcx") length => _,
            inout("rsi") source => _,
            inout("rdi") target => _,
            options(nostack, preserves_flags),
        );
    }
}

/// Allocates one frame for a program, or returns `None` when only the reserve is left.
/// The contents are whatever was there before; call [`Frame::zero`] if that matters (it does
/// for every page a program will see).
pub fn allocate() -> Option<Frame> {
    allocate_from(Reserve::Keep)
}

/// Allocates one frame, going into the reserve as far as `reserve` says.
pub fn allocate_from(reserve: Reserve) -> Option<Frame> {
    let mut bitmap = allocator().lock();
    if bitmap.free <= bitmap.floor(reserve) {
        return None;
    }
    bitmap.allocate().map(|address| Frame { address })
}

/// How many frames [`allocate_from`] could give out now with the same `reserve`.
pub fn available(reserve: Reserve) -> u64 {
    let bitmap = allocator().lock();
    bitmap.free.saturating_sub(bitmap.floor(reserve))
}

/// Counts of frames, for the log and for tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    /// Frames the allocator manages (usable RAM minus its own records).
    pub total: u64,
    pub free: u64,
    /// The last of the free frames, kept for the kernel ([`Reserve`]).
    pub reserve: u64,
}

pub fn stats() -> Stats {
    let bitmap = allocator().lock();
    Stats {
        total: bitmap.total,
        free: bitmap.free,
        reserve: bitmap.reserve,
    }
}

/// Builds the allocator from the memory map. Call once, early; later calls do nothing.
pub fn init(boot: &BootInfo) -> Stats {
    ALLOCATOR.call_once(|| {
        let (bitmap, references) = Bitmap::new(boot);
        REFERENCES.call_once(|| references);
        IrqMutex::new(bitmap)
    });
    stats()
}

fn allocator() -> &'static IrqMutex<Bitmap> {
    ALLOCATOR
        .get()
        .expect("frames::init is called before the first allocation")
}

struct Bitmap {
    /// One bit per frame, starting at physical address 0. Lives in RAM taken from the memory
    /// map, reached through the direct map.
    words: &'static mut [u64],
    /// Where the next search starts ("next fit"): saves rescanning the full words at the start.
    next_word: usize,
    total: u64,
    free: u64,
    reserve: u64,
}

impl Bitmap {
    /// Builds the bitmap and the table of reference counts (all zero), both in RAM taken from
    /// the memory map.
    fn new(boot: &BootInfo) -> (Self, &'static [AtomicU32]) {
        let usable = || {
            boot.memory_regions()
                .filter(|region| region.kind == MemoryKind::Usable)
        };
        // Frames from 0 up to the end of the highest usable region.
        let frame_count = usable().map(|region| region.end()).max().unwrap_or(0) / FRAME_SIZE;
        let word_count = frame_count.div_ceil(64) as usize;
        let bitmap_frames = ((word_count * 8) as u64).div_ceil(FRAME_SIZE);
        let count_frames = (frame_count * size_of::<AtomicU32>() as u64).div_ceil(FRAME_SIZE);
        let record_frames = bitmap_frames + count_frames;

        // Both go at the start of the first usable region that can hold them: the bitmap,
        // then (from a page boundary on) the counts, 4 bytes per frame.
        let home = usable()
            .find(|region| align_up(region.start) + record_frames * FRAME_SIZE <= region.end())
            .expect("no usable memory region is large enough for the frame allocator's records");
        let bitmap_start = PhysAddr(align_up(home.start));
        let counts_start = PhysAddr(bitmap_start.0 + bitmap_frames * FRAME_SIZE);

        // SAFETY: the bitmap's frames are usable RAM according to the memory map, nothing else
        // uses them (they are marked in use below, before any allocation), and Limine's direct
        // map covers all usable memory. `Once` in `init` makes this the only reference.
        let words = unsafe {
            core::slice::from_raw_parts_mut(direct_map(bitmap_start).cast::<u64>(), word_count)
        };
        let counts = direct_map(counts_start).cast::<AtomicU32>();
        // SAFETY: as for the bitmap: the counts' frames follow it, and nothing else uses them.
        // They are zeroed first, and an all-zero `AtomicU32` is valid.
        let counts = unsafe {
            counts.write_bytes(0, frame_count as usize);
            core::slice::from_raw_parts(counts, frame_count as usize)
        };
        // Everything starts "in use"; only usable RAM is then marked free.
        words.fill(u64::MAX);
        let mut bitmap = Self {
            words,
            next_word: 0,
            total: 0,
            free: 0,
            reserve: 0,
        };

        for region in usable() {
            let first = align_up(region.start) / FRAME_SIZE;
            let end = region.end() / FRAME_SIZE;
            for frame in first..end {
                bitmap.set(frame, false);
                bitmap.total += 1;
            }
        }
        // Take back the records' own frames, and frame 0: a physical address 0 is too easily
        // confused with "no address" to ever hand out.
        let records_first = bitmap_start.0 / FRAME_SIZE;
        for frame in (records_first..records_first + record_frames).chain([0]) {
            if !bitmap.is_set(frame) {
                bitmap.set(frame, true);
                bitmap.total -= 1;
            }
        }
        bitmap.free = bitmap.total;
        bitmap.reserve = (bitmap.total / RESERVE_FRACTION).clamp(MIN_RESERVE, MAX_RESERVE);
        (bitmap, counts)
    }

    /// How many free frames an allocation with `reserve` must leave.
    fn floor(&self, reserve: Reserve) -> u64 {
        match reserve {
            Reserve::Keep => self.reserve,
            Reserve::Half => self.reserve / 2,
            Reserve::All => 0,
        }
    }

    fn allocate(&mut self) -> Option<PhysAddr> {
        let words = self.words.len();
        for step in 0..words {
            let index = (self.next_word + step) % words;
            let word = self.words[index];
            if word != u64::MAX {
                // The lowest 0 bit is the first free frame in this word.
                let bit = (!word).trailing_zeros() as u64;
                let frame = index as u64 * 64 + bit;
                self.set(frame, true);
                self.free -= 1;
                self.next_word = index;
                return Some(PhysAddr(frame * FRAME_SIZE));
            }
        }
        None
    }

    fn free(&mut self, address: PhysAddr) {
        let frame = address.0 / FRAME_SIZE;
        // `Frame` ownership makes a double free impossible from safe code; if it happens
        // anyway, the bitmap is corrupt and continuing would hand out a frame twice.
        assert!(self.is_set(frame), "double free of frame {:#x}", address.0);
        self.set(frame, false);
        self.free += 1;
    }

    fn is_set(&self, frame: u64) -> bool {
        self.words[(frame / 64) as usize] & (1 << (frame % 64)) != 0
    }

    fn set(&mut self, frame: u64, in_use: bool) {
        let word = &mut self.words[(frame / 64) as usize];
        if in_use {
            *word |= 1 << (frame % 64);
        } else {
            *word &= !(1 << (frame % 64));
        }
    }
}

fn align_up(address: u64) -> u64 {
    address.div_ceil(FRAME_SIZE) * FRAME_SIZE
}
