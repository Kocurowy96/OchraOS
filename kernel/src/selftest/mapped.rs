// SPDX-License-Identifier: GPL-2.0-only

//! Self-test of mapped files: the page cache, eviction and writing back, with programs that
//! map the file. The "disk" is a buffer in memory, so the test sees what gets there and when.
//!
//! First step by step: a page that was evicted and read again holds the same data, a page
//! that would lose data is not evicted, and a truncated page leaves every address space. Then
//! the same against tasks that write to the mapped file on the other CPUs all the time (the
//! loop of `cow`). A CPU that still had the old, writable entry of a page in its TLB would
//! change it after it was copied to the disk, evicted or truncated, and the write would be lost.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::{Frame, Reserve};
use ochra_frame::sync::IrqMutex;

use super::cow::{COUNTERS, SCRATCH, against_tasks, watch};
use crate::errno::Errno;
use crate::file::{File, Mapping, OpenFile, flags};
use crate::memory::{self, AddressSpace, FaultError, Touch};
use crate::sched;
use crate::vfs::{Backing, Inode, InodeRef, Metadata, PageCache, mode};

const PAGE: usize = FRAME_SIZE as usize;
const READ_WRITE: u64 = 3;
const SHARED: u64 = 0x01;
const PRIVATE: u64 = 0x02;
const FIXED: u64 = 0x10;

/// A file on a "disk".
struct TestFile {
    disk: IrqMutex<Vec<u8>>,
    metadata: IrqMutex<Metadata>,
    cache: Arc<PageCache>,
}

impl TestFile {
    /// `pages` pages, each filled with its number plus 1.
    fn new(pages: usize) -> Arc<Self> {
        let disk: Vec<u8> = (0..pages * PAGE).map(|at| (at / PAGE) as u8 + 1).collect();
        Arc::new(Self {
            metadata: IrqMutex::new(Metadata {
                mode: mode::REGULAR,
                size: disk.len() as u64,
                ..Metadata::default()
            }),
            disk: IrqMutex::new(disk),
            cache: PageCache::new(Backing::Disk),
        })
    }

    /// Opened for reading and writing.
    fn open(self: &Arc<Self>) -> Arc<OpenFile> {
        OpenFile::new(Arc::new(TestOpen(self.clone())), 0)
    }

    /// What `ftruncate` does.
    fn truncate(&self, size: usize) {
        let old = self.metadata().size;
        self.set_metadata(&mut |metadata| metadata.size = size as u64)
            .expect("never fails");
        self.cache.truncate(old, size as u64);
    }

    fn on_disk(&self, at: usize) -> u8 {
        self.disk.lock()[at]
    }

    /// The first bytes of the page as `read` gives them.
    fn read(&self, page: usize) -> [u8; 8] {
        let mut bytes = [0; 8];
        let size = self.metadata().size;
        self.cache
            .read(self, (page * PAGE) as u64, &mut bytes, size)
            .expect("self-test mapped files: read");
        bytes
    }
}

impl Inode for TestFile {
    fn metadata(&self) -> Metadata {
        *self.metadata.lock()
    }

    fn set_metadata(&self, change: &mut dyn FnMut(&mut Metadata)) -> Result<(), Errno> {
        let mut metadata = self.metadata.lock();
        change(&mut metadata);
        // What is cut off is gone from the disk too.
        self.disk.lock()[metadata.size as usize..].fill(0);
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn page_cache(&self) -> Option<&Arc<PageCache>> {
        Some(&self.cache)
    }

    fn read_page(&self, index: u64, frame: &mut Frame) -> Result<(), Errno> {
        let start = index as usize * PAGE;
        frame.write_bytes(0, &self.disk.lock()[start..start + PAGE]);
        Ok(())
    }
}

struct TestOpen(Arc<TestFile>);

impl File for TestOpen {
    fn access_mode(&self) -> u32 {
        flags::O_RDWR
    }

    fn stat(&self) -> Metadata {
        self.0.metadata()
    }

    fn mapping(&self) -> Result<Mapping, Errno> {
        let inode: InodeRef = self.0.clone();
        Ok(Mapping::File(inode))
    }
}

/// Copies the dirty pages to the "disk"; the file's write lock is held until the result goes.
fn write_back(file: &TestFile) -> crate::sched::MutexGuard<'_, ()> {
    file.cache.write_back(file, &mut |index, bytes| {
        let start = index as usize * PAGE;
        file.disk.lock()[start..start + PAGE].copy_from_slice(bytes);
    })
}

/// Maps `pages` pages of `file` at `address`.
fn map(space: &Arc<AddressSpace>, file: &Arc<TestFile>, address: u64, pages: u64, sharing: u64) {
    let length = pages * FRAME_SIZE;
    let flags = sharing | FIXED;
    space
        .mmap(address, length, READ_WRITE, flags, Some(&file.open()), 0)
        .expect("self-test mapped files: mmap");
}

/// The program in `space` reads the first byte of the page at `address`.
fn load(space: &AddressSpace, address: u64) -> Result<u8, FaultError> {
    space.fault(address, Touch::Read, Reserve::Keep)?;
    let page = space.tables.frame(address).expect("just mapped");
    let mut byte = [0];
    page.read_bytes(0, &mut byte);
    Ok(byte[0])
}

/// The program in `space` writes `value` to the first byte of the page at `address`.
fn store(space: &AddressSpace, address: u64, value: u8) {
    space
        .fault(address, Touch::Write, Reserve::Keep)
        .expect("self-test mapped files: a write");
    let page = space.tables.frame(address).expect("just mapped");
    page.write_bytes(0, &[value]);
}

pub fn check() {
    step_by_step();
    changes_during_a_fault();
    ready_all_along();
    forks_meanwhile();
    let (rounds, tasks, evicted) = race();
    log::info!(
        "self-test mapped files: ok ({rounds} rounds against {tasks} tasks, {evicted} pages evicted)"
    );
}

fn step_by_step() {
    const PAGES: u64 = 4;
    const AT_SHARED: u64 = 0x1000_0000;
    const AT_PRIVATE: u64 = 0x2000_0000;
    let page = |start: u64, index: u64| start + index * FRAME_SIZE;
    let file = TestFile::new(PAGES as usize);
    let space = AddressSpace::new(0).expect("out of memory");
    map(&space, &file, AT_SHARED, PAGES, SHARED);
    map(&space, &file, AT_PRIVATE, PAGES, PRIVATE);
    let child = space.fork(Reserve::Keep).expect("out of memory");

    // Everyone sees the file; then its pages go, although they are mapped, and come back.
    let check = |expected: [u8; PAGES as usize]| {
        for (index, expected) in (0..).zip(expected) {
            for (who, space) in [("parent", &space), ("child", &child)] {
                let found = load(space, page(AT_SHARED, index));
                assert_eq!(
                    found,
                    Ok(expected),
                    "self-test mapped files: {who}, {index}"
                );
            }
            assert_eq!(file.read(index as usize)[0], expected);
        }
    };
    check([1, 2, 3, 4]);
    // Eviction does not wait for a process that is busy with its memory, so what that one maps
    // has to stay.
    let busy = child.memory.lock();
    assert_eq!(file.cache.evict_all(), 0);
    assert!(space.tables.frame(AT_SHARED).is_none());
    assert!((0..PAGES).all(|index| file.cache.has_page(index)));
    drop(busy);
    check([1, 2, 3, 4]);
    assert_eq!(load(&child, page(AT_PRIVATE, 1)), Ok(2));
    assert_eq!(file.cache.evict_all(), PAGES as usize);
    assert!((0..PAGES).all(|index| !file.cache.has_page(index)));
    assert!(space.tables.frame(AT_SHARED).is_none());
    assert!(child.tables.frame(page(AT_PRIVATE, 1)).is_none());
    check([1, 2, 3, 4]);

    // A write through shared memory is in the file for everyone, but not on the disk: the
    // page must not go. Once it is written back it may.
    store(&child, page(AT_SHARED, 1), 22);
    check([1, 22, 3, 4]);
    assert_eq!(file.on_disk(PAGE), 2);
    assert_eq!(file.cache.evict_all(), PAGES as usize - 1);
    assert!(
        file.cache.has_page(1),
        "self-test mapped files: dirty page lost"
    );
    drop(write_back(&file));
    assert_eq!(file.on_disk(PAGE), 22);
    assert_eq!(file.cache.evict_all(), 1);
    check([1, 22, 3, 4]);

    // A private write stays private, and survives the eviction of the file's page.
    store(&space, page(AT_PRIVATE, 2), 33);
    check([1, 22, 3, 4]);
    file.cache.evict_all();
    assert_eq!(load(&space, page(AT_PRIVATE, 2)), Ok(33));
    assert_eq!(load(&child, page(AT_PRIVATE, 2)), Ok(3));

    // A shorter file: what is past the end is gone everywhere, private copies too. What a
    // program wrote past the end in the last page never gets to the disk.
    store(&child, page(AT_SHARED, 3), 44);
    file.truncate(PAGE + 1);
    for space in [&space, &child] {
        for start in [AT_SHARED, AT_PRIVATE] {
            assert!(space.tables.frame(page(start, 2)).is_none());
            assert_eq!(load(space, page(start, 2)), Err(FaultError::Bus));
        }
    }
    store(&child, page(AT_SHARED, 1), 55);
    let last = child
        .tables
        .frame(page(AT_SHARED, 1))
        .expect("just written");
    last.write_bytes(1, &[66]);
    drop(last);
    drop(write_back(&file));
    assert_eq!((file.on_disk(PAGE), file.on_disk(PAGE + 1)), (55, 0));
    // Longer again: zeros, not what was there.
    file.truncate(PAGES as usize * PAGE);
    check([1, 55, 0, 0]);
    assert_eq!(file.read(1), [55, 0, 0, 0, 0, 0, 0, 0]);
}

/// While a fault waits for a page of the file, the file is cut off, or the program unmaps it.
/// The page that was brought in must not be mapped then.
fn changes_during_a_fault() {
    const AT: u64 = 0x1000_0000;
    let second = AT + FRAME_SIZE;
    let file = TestFile::new(2);
    let space = AddressSpace::new(0).expect("out of memory");
    map(&space, &file, AT, 2, SHARED);
    let read_while = |change: &dyn Fn()| {
        let mut changed = false;
        let result = space.fault_while(second, Touch::Read, Reserve::Keep, || {
            if !changed {
                changed = true;
                change();
            }
        });
        assert!(changed, "self-test mapped files: the page was there");
        result
    };

    // Cut off and longer again: a new page, of zeros.
    let result = read_while(&|| {
        let _writes = file.cache.lock_writes();
        file.truncate(PAGE);
        file.truncate(2 * PAGE);
    });
    assert_eq!(result, Ok(()));
    assert_eq!(
        load(&space, second),
        Ok(0),
        "self-test mapped files: a page that was cut off is mapped"
    );
    // Evicted: read again, or kept; the same data in any case.
    file.cache.evict_all();
    let result = read_while(&|| {
        file.cache.evict_all();
    });
    assert_eq!((result, load(&space, second)), (Ok(()), Ok(0)));
    // Cut off.
    file.cache.evict_all();
    let result = read_while(&|| {
        let _writes = file.cache.lock_writes();
        file.truncate(PAGE);
    });
    assert_eq!(result, Err(FaultError::Bus));
    // Unmapped.
    let _ = file.set_metadata(&mut |metadata| metadata.size = 2 * PAGE as u64);
    let result = read_while(&|| {
        let mut memory = space.memory.lock();
        memory
            .munmap(&space.tables, second, FRAME_SIZE)
            .expect("self-test mapped files: munmap");
    });
    assert_eq!(result, Err(FaultError::NotMapped));
}

/// A fault on a page that is ready changes nothing, and the program just tries again. Threads
/// on two CPUs can touch a page at the same time; and Intel's Xeon 6 sometimes does not see a
/// page that was mapped a moment ago when it fetches an instruction (journal, 2026-12-24).
fn ready_all_along() {
    const READ_EXECUTE: u64 = 5;
    const ANONYMOUS: u64 = 0x20;
    const AT: u64 = 0x1000_0000;
    let file = TestFile::new(1);
    let space = AddressSpace::new(0).expect("out of memory");
    let open = file.open();
    let mappings = [
        (READ_EXECUTE, PRIVATE, Some(&open), Touch::Execute),
        (READ_EXECUTE, PRIVATE | ANONYMOUS, None, Touch::Execute),
        (READ_WRITE, PRIVATE, Some(&open), Touch::Write),
        (READ_WRITE, PRIVATE | ANONYMOUS, None, Touch::Write),
        (READ_WRITE, SHARED, Some(&open), Touch::Write),
    ];
    for (number, (protection, sharing, file, touch)) in (0..).zip(mappings) {
        let address = AT + number * 0x10_0000;
        space
            .mmap(address, FRAME_SIZE, protection, sharing | FIXED, file, 0)
            .expect("self-test mapped files: mmap");
        let entry = |touch| {
            let result = space.fault(address, touch, Reserve::Keep);
            assert_eq!(result, Ok(()), "self-test mapped files: mapping {number}");
            space.tables.translate(address).expect("just mapped")
        };
        let first = entry(touch);
        for again in [touch, touch, Touch::Read] {
            assert!(
                entry(again) == first,
                "self-test mapped files: a second fault changed mapping {number}"
            );
        }
    }
}

/// Goes through the users of a file while they fork all the time: it has to end, and must not
/// miss a child that was forked before its parent's turn.
fn forks_meanwhile() {
    const AT: u64 = 0x1000_0000;
    const MOST: usize = 20;
    let file = TestFile::new(1);
    let first = AddressSpace::new(0).expect("out of memory");
    map(&first, &file, AT, 1, SHARED);
    let second = first.fork(Reserve::Keep).expect("out of memory");
    let fork = |space: &AddressSpace| space.fork(Reserve::Keep).expect("out of memory");

    let writes = file.cache.lock_writes();
    // The visit to the first one: its page has gone, the second one's has not. From then on
    // every visit comes with a fork of a program that had its visit.
    let mut spaces = vec![first, second];
    let mut visited: Vec<*const AddressSpace> = Vec::new();
    memory::for_each_user(&file.cache, &mut |space, _| {
        let parent = usize::from(visited.is_empty());
        visited.push(space);
        if visited.len() < MOST {
            spaces.push(fork(&spaces[parent]));
        }
    });
    drop(writes);
    let expected: Vec<_> = spaces[..3].iter().map(Arc::as_ptr).collect();
    assert!(
        visited == expected,
        "self-test mapped files: {} visits instead of 3",
        visited.len()
    );

    // The one that does not need everyone: those that were there at the start, once each.
    let known = spaces.len();
    let mut visits = 0;
    memory::for_each_idle_user(&file.cache, &mut |space, _| {
        visits += 1;
        let other = usize::from(Arc::as_ptr(&spaces[0]) == core::ptr::from_ref(space));
        if visits < MOST {
            spaces.push(fork(&spaces[other]));
        }
    });
    assert_eq!(visits, known, "self-test mapped files: visits");
}

/// Returns how many rounds and tasks there were, and how many pages were evicted.
fn race() -> (u32, usize, usize) {
    let file = TestFile::new(2);
    file.disk.lock().fill(0);
    let mut evicted = 0;
    let (rounds, tasks) = against_tasks(
        "mapped files",
        |space| {
            assert_eq!(SCRATCH, COUNTERS + FRAME_SIZE);
            map(space, &file, COUNTERS, 2, SHARED);
        },
        |space, tasks| {
            // As long as the lock is held, every task that wants to write has to wait for it.
            let writes = write_back(&file);
            let mut looks = 0;
            for index in 0..2 {
                let mut cached = vec![0; PAGE];
                for look in ["at once", "a moment later"] {
                    let page = file.cache.cached_now(index);
                    let Some(page) = page else { continue };
                    page.frame().read_bytes(0, &mut cached);
                    let start = index as usize * PAGE;
                    assert!(
                        file.disk.lock()[start..start + PAGE] == cached[..],
                        "self-test mapped files: page {index} changed after writeback, {look}"
                    );
                    looks += 1;
                    drop(page);
                    sched::schedule();
                }
            }
            evicted += file.cache.evict_all();
            drop(writes);

            // Cut the second page off and add it again: the old one is nobody's to write.
            let writes = file.cache.lock_writes();
            let page = space.tables.frame(SCRATCH);
            file.truncate(PAGE);
            file.truncate(2 * PAGE);
            drop(writes);
            if let Some(page) = page {
                watch(space, SCRATCH, page, tasks, "after truncate");
                looks += 1;
            }
            looks
        },
    );
    assert!(evicted > 0, "self-test mapped files: nothing was evicted");
    (rounds, tasks, evicted)
}
