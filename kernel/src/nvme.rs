// SPDX-License-Identifier: GPL-2.0-only

//! The NVMe driver (NVM Express base specification 2.0), polling for completions.
//!
//! An NVMe controller is driven through queues in memory. The driver writes 64-byte commands
//! into a submission queue and tells the controller how far it got by writing the queue's
//! "tail doorbell" register; the controller does the work by DMA and writes a 16-byte entry
//! into the matching completion queue. Each completion entry carries a phase bit that the
//! controller flips every time it wraps around the queue, so the driver can tell a new entry
//! from an old one without the controller ever clearing anything.
//!
//! Queue 0 is the admin queue (identify, create queues…); I/O goes through one more pair.
//! The driver waits for each command before the next on the same queue, holding the queue's
//! lock; that is simple and enough until interrupts (MSI-X) arrive in P3b.
//!
//! Data is described by PRPs ("physical region page" entries): PRP1 is the address of the
//! first byte (it may be inside a page), PRP2 is either the second page or, when more than
//! two pages are involved, the address of a PRP list: a page of further page addresses.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering, fence};

use log::{error, info, warn};
use ochra_frame::mm::dma::DmaFrame;
use ochra_frame::mm::mmio::Mmio;
use ochra_frame::mm::{FRAME_SIZE, PhysAddr};

use crate::block::{self, BlockDevice, DmaBuffer};
use crate::errno::{EIO, ENOMEM, EPERM, Errno};
use crate::logger::Foreign;
use crate::pci::{BarKind, Device};
use crate::sched;

/// Controller registers (offsets in BAR 0).
const CAP: u64 = 0x00;
const VS: u64 = 0x08;
const CC: u64 = 0x14;
const CSTS: u64 = 0x1c;
const AQA: u64 = 0x24;
const ASQ: u64 = 0x28;
const ACQ: u64 = 0x30;
const DOORBELLS: u64 = 0x1000;

/// Controller configuration bits.
const CC_ENABLE: u32 = 1 << 0;
/// Submission entries of 2^6 = 64 bytes, completion entries of 2^4 = 16 bytes.
const CC_ENTRY_SIZES: u32 = 6 << 16 | 4 << 20;
/// Controller status bits.
const CSTS_READY: u32 = 1 << 0;
const CSTS_FATAL: u32 = 1 << 1;

/// Admin commands.
const ADMIN_CREATE_SQ: u8 = 0x01;
const ADMIN_CREATE_CQ: u8 = 0x05;
const ADMIN_IDENTIFY: u8 = 0x06;
/// NVM commands.
const NVM_FLUSH: u8 = 0x00;
const NVM_WRITE: u8 = 0x01;
const NVM_READ: u8 = 0x02;

/// What Identify returns (the CNS field).
const IDENTIFY_NAMESPACE: u32 = 0x00;
const IDENTIFY_CONTROLLER: u32 = 0x01;
const IDENTIFY_ACTIVE_NAMESPACES: u32 = 0x02;

/// Entries per queue: one page of 64-byte submission entries.
const MAX_QUEUE_ENTRIES: u16 = (FRAME_SIZE / 64) as u16;
/// The largest transfer per command, whatever the controller allows: 1 MiB (256 pages, so
/// the PRP list, one page of 512 entries, is never full).
const MAX_TRANSFER: usize = 1024 * 1024;
/// How long a command may take before the controller counts as failed: as Linux, 60 s for
/// admin commands and 30 s for I/O.
const ADMIN_TIMEOUT_NS: u64 = 60_000_000_000;
const IO_TIMEOUT_NS: u64 = 30_000_000_000;
/// QEMU's PCI vendor ID (Red Hat): only its disks may be written (`docs/security.md`).
const QEMU_VENDOR: u16 = 0x1b36;

/// One NVMe controller.
pub struct Controller {
    name: String,
    registers: Mmio,
    /// Bytes between doorbell registers: `4 << CAP.DSTRD`.
    doorbell_stride: u64,
    admin: sched::Mutex<Queue>,
    io: sched::Mutex<Option<Queue>>,
    /// Largest transfer per command, in bytes.
    max_transfer: usize,
    /// Set when the controller stopped answering or reported a fatal error; every request
    /// then fails with `EIO` (resetting it comes later).
    failed: AtomicBool,
    /// Whether this is one of QEMU's controllers.
    virtual_disk: bool,
    /// Whether completions interrupt (MSI-X); otherwise the driver polls.
    interrupts: AtomicBool,
    /// Woken by the interrupt handler when a completion queue has new entries.
    completed: Arc<sched::WaitQueue>,
}

/// A submission queue and its completion queue.
struct Queue {
    id: u16,
    submission: DmaFrame,
    completion: DmaFrame,
    entries: u16,
    /// Where the next command goes.
    tail: u16,
    /// The next completion entry to look at.
    head: u16,
    /// The phase bit that new completion entries have now.
    phase: bool,
    next_command_id: u16,
}

/// A command: the 16 dwords of a submission entry, without the command ID (filled in on
/// submission).
#[derive(Default)]
struct Command {
    dwords: [u32; 16],
}

impl Command {
    fn new(opcode: u8, namespace: u32) -> Self {
        let mut command = Self::default();
        command.dwords[0] = u32::from(opcode);
        command.dwords[1] = namespace;
        command
    }

    fn prp(mut self, prp1: PhysAddr, prp2: PhysAddr) -> Self {
        self.dwords[6] = prp1.0 as u32;
        self.dwords[7] = (prp1.0 >> 32) as u32;
        self.dwords[8] = prp2.0 as u32;
        self.dwords[9] = (prp2.0 >> 32) as u32;
        self
    }

    /// Sets command dwords 10 and up.
    fn args(mut self, args: &[u32]) -> Self {
        self.dwords[10..10 + args.len()].copy_from_slice(args);
        self
    }
}

/// Why a command failed.
enum Failure {
    /// The controller answered with this status (status code type << 8 | status code).
    Status(u16),
    /// No answer in time, or a fatal controller error: the controller is now failed.
    Dead,
    /// No memory for the command's data.
    NoMemory,
}

impl Queue {
    fn new(id: u16, entries: u16) -> Option<Self> {
        Some(Self {
            id,
            submission: DmaFrame::allocate()?,
            completion: DmaFrame::allocate()?,
            entries,
            tail: 0,
            head: 0,
            phase: true,
            next_command_id: 0,
        })
    }
}

impl Controller {
    /// Offset of the doorbell register for a queue's tail (submission) or head (completion).
    fn doorbell(&self, queue: u16, completion: bool) -> u64 {
        DOORBELLS + (2 * u64::from(queue) + u64::from(completion)) * self.doorbell_stride
    }

    /// Submits `command` on `queue` and waits for its completion.
    fn run(
        &self,
        queue: &mut Queue,
        mut command: Command,
        timeout_ns: u64,
    ) -> Result<u32, Failure> {
        if self.failed.load(Ordering::Acquire) {
            return Err(Failure::Dead);
        }
        let command_id = queue.next_command_id;
        queue.next_command_id = queue.next_command_id.wrapping_add(1);
        command.dwords[0] |= u32::from(command_id) << 16;

        let slot = usize::from(queue.tail) * 16;
        for (index, dword) in command.dwords.iter().enumerate() {
            queue.submission.write_u32(slot + index, *dword);
        }
        queue.tail = (queue.tail + 1) % queue.entries;
        // The command must be in memory before the controller hears about it.
        fence(Ordering::Release);
        self.registers
            .write_u32(self.doorbell(queue.id, false), u32::from(queue.tail));

        let deadline = crate::time::monotonic() + timeout_ns;
        let opcode = command.dwords[0] & 0xff;
        let mut check = || self.check(queue, command_id, opcode, deadline);
        if self.interrupts.load(Ordering::Acquire) && sched::in_task() {
            // The interrupt handler wakes `completed`. The tick queue wakes the task too, so
            // a lost interrupt costs a tick and the deadline is noticed.
            sched::wait_any(&[&self.completed, crate::time::ticks_queue()], check)
        } else {
            loop {
                if let Some(result) = check() {
                    return result;
                }
                // Let other tasks run meanwhile (before the scheduler starts, this does
                // nothing).
                sched::schedule();
                core::hint::spin_loop();
            }
        }
    }

    /// Looks at the completion queue: the result of command `command_id` if it completed,
    /// a failure if the controller failed or `deadline` passed, `None` if it is still
    /// running.
    fn check(
        &self,
        queue: &mut Queue,
        command_id: u16,
        opcode: u32,
        deadline: u64,
    ) -> Option<Result<u32, Failure>> {
        loop {
            let entry = usize::from(queue.head) * 4;
            let status_word = queue.completion.read_u32(entry + 3);
            if (status_word >> 16) & 1 != u32::from(queue.phase) {
                break;
            }
            // The entry is new; nothing the controller wrote before it may be read earlier
            // than this.
            fence(Ordering::Acquire);
            let result = queue.completion.read_u32(entry);
            queue.head += 1;
            if queue.head == queue.entries {
                queue.head = 0;
                queue.phase = !queue.phase;
            }
            self.registers
                .write_u32(self.doorbell(queue.id, true), u32::from(queue.head));
            if status_word & 0xffff != u32::from(command_id) {
                // Cannot happen with one command at a time; a confused controller.
                warn!(
                    "{}: completion for unknown command {}",
                    self.name,
                    status_word & 0xffff
                );
                continue;
            }
            let status = ((status_word >> 17) & 0x7ff) as u16;
            return Some(match status {
                0 => Ok(result),
                status => Err(Failure::Status(status)),
            });
        }
        if self.registers.read_u32(CSTS) & CSTS_FATAL != 0 {
            error!("{}: fatal controller error", self.name);
            self.failed.store(true, Ordering::Release);
            return Some(Err(Failure::Dead));
        }
        if crate::time::monotonic() > deadline {
            error!(
                "{}: command {opcode:#04x} on queue {} timed out",
                self.name, queue.id
            );
            self.failed.store(true, Ordering::Release);
            return Some(Err(Failure::Dead));
        }
        None
    }

    /// Runs an admin command without data.
    fn admin(&self, command: Command) -> Result<u32, Failure> {
        self.run(&mut self.admin.lock(), command, ADMIN_TIMEOUT_NS)
    }

    /// Runs an admin command that returns one page of data (Identify), and returns the page.
    fn admin_page(&self, command: Command) -> Result<DmaFrame, Failure> {
        let page = DmaFrame::allocate().ok_or(Failure::NoMemory)?;
        let command = command.prp(page.address(), PhysAddr(0));
        match self.run(&mut self.admin.lock(), command, ADMIN_TIMEOUT_NS) {
            Ok(_) => Ok(page),
            Err(Failure::Dead) => {
                // The controller may still write the page.
                page.leak();
                Err(Failure::Dead)
            }
            Err(failure) => Err(failure),
        }
    }

    /// Moves `buffer.len()` bytes between `buffer` and `namespace`, starting at `lba`
    /// (`NVM_READ`: into the buffer, `NVM_WRITE`: from it), in commands of at most
    /// `max_transfer` bytes. On a timeout the buffer is leaked: the controller may still use
    /// it.
    fn transfer(
        &self,
        namespace: &Namespace,
        opcode: u8,
        lba: u64,
        buffer: &mut DmaBuffer,
    ) -> Result<(), Errno> {
        let block_size = namespace.block_size as usize;
        let per_command = self.max_transfer / block_size * block_size;
        let mut queue = self.io.lock();
        let queue = queue.as_mut().ok_or(EIO)?;
        let mut done = 0;
        while done < buffer.len() {
            let length = per_command.min(buffer.len() - done);
            let blocks = (length / block_size) as u64;
            let first_lba = lba + (done / block_size) as u64;
            let (prp1, prp2, list) = describe(buffer, done, length)?;
            let command = Command::new(opcode, namespace.id).prp(prp1, prp2).args(&[
                first_lba as u32,
                (first_lba >> 32) as u32,
                (blocks - 1) as u32,
            ]);
            match self.run(queue, command, IO_TIMEOUT_NS) {
                Ok(_) => {}
                Err(Failure::Status(status)) => {
                    warn!(
                        "{}: {} of {blocks} blocks at {first_lba} failed with status {status:#x}",
                        namespace.name,
                        if opcode == NVM_WRITE { "write" } else { "read" }
                    );
                    return Err(EIO);
                }
                Err(Failure::Dead | Failure::NoMemory) => {
                    buffer.leak();
                    if let Some(list) = list {
                        list.leak();
                    }
                    return Err(EIO);
                }
            }
            done += length;
        }
        Ok(())
    }

    /// Makes everything written to `namespace` so far durable (out of the controller's
    /// volatile write cache, if it has one).
    fn flush(&self, namespace: &Namespace) -> Result<(), Errno> {
        let mut queue = self.io.lock();
        let queue = queue.as_mut().ok_or(EIO)?;
        match self.run(queue, Command::new(NVM_FLUSH, namespace.id), IO_TIMEOUT_NS) {
            Ok(_) => Ok(()),
            Err(Failure::Status(status)) => {
                warn!("{}: flush failed with status {status:#x}", namespace.name);
                Err(EIO)
            }
            Err(_) => Err(EIO),
        }
    }
}

/// PRP1 and PRP2 for bytes `start..start + length` of `buffer`, and the PRP list page if
/// one is needed (it must live until the command completes).
fn describe(
    buffer: &DmaBuffer,
    start: usize,
    length: usize,
) -> Result<(PhysAddr, PhysAddr, Option<DmaFrame>), Errno> {
    let mut pieces = buffer.pieces(start, length);
    let (prp1, _) = pieces.next().expect("a transfer is never empty");
    let rest: Vec<PhysAddr> = pieces.map(|(address, _)| address).collect();
    match rest.as_slice() {
        [] => Ok((prp1, PhysAddr(0), None)),
        [second] => Ok((prp1, *second, None)),
        pages => {
            let mut list = DmaFrame::allocate().ok_or(ENOMEM)?;
            for (index, page) in pages.iter().enumerate() {
                list.write_u64(index, page.0);
            }
            Ok((prp1, list.address(), Some(list)))
        }
    }
}

/// One namespace: a disk, as far as the rest of the kernel is concerned.
pub struct Namespace {
    controller: Arc<Controller>,
    id: u32,
    name: String,
    block_size: u32,
    blocks: u64,
    /// The namespace says it is write-protected (QEMU: a read-only drive).
    write_protected: bool,
}

impl BlockDevice for Namespace {
    fn name(&self) -> &str {
        &self.name
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn writable(&self) -> bool {
        self.controller.virtual_disk && !self.write_protected
    }

    fn read(&self, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno> {
        block::blocks_in(self, lba, buffer)?;
        self.controller.transfer(self, NVM_READ, lba, buffer)
    }

    fn write(&self, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno> {
        block::blocks_in(self, lba, buffer)?;
        if !self.writable() {
            return Err(EPERM);
        }
        self.controller.transfer(self, NVM_WRITE, lba, buffer)
    }

    fn flush(&self) -> Result<(), Errno> {
        if !self.writable() {
            return Ok(());
        }
        self.controller.flush(self)
    }
}

/// Starts the NVMe controller `device` as `nvme<index>` and adds its namespaces as disks.
pub fn probe(device: &Device, index: usize) {
    let name = format!("nvme{index}");
    match start(device, &name) {
        Ok(namespaces) => {
            for namespace in namespaces {
                block::add_disk(namespace, block::Numbering::Extended);
            }
        }
        Err(problem) => error!("{name}: {problem}"),
    }
}

fn start(device: &Device, name: &str) -> Result<Vec<Arc<dyn BlockDevice>>, String> {
    let bar = device.bars[0]
        .filter(|bar| bar.kind != BarKind::Io)
        .ok_or("BAR 0 is not a memory BAR")?;
    let registers = Mmio::map(PhysAddr(bar.address), bar.size)
        .map_err(|problem| format!("cannot map BAR 0: {problem:?}"))?;
    device.enable_memory_and_dma();

    let capabilities = registers.read_u64(CAP);
    let max_entries = (capabilities & 0xffff) as u16 as u32 + 1;
    let ready_timeout_ns = ((capabilities >> 24) & 0xff).max(1) * 500_000_000;
    let doorbell_stride = 4 << ((capabilities >> 32) & 0xf);
    let nvm_command_set = (capabilities >> 37) & 1 != 0;
    let min_page = 1u64 << (12 + ((capabilities >> 48) & 0xf));
    if !nvm_command_set || min_page > FRAME_SIZE {
        return Err(String::from(
            "controller without the NVM command set or 4 KiB pages",
        ));
    }

    // Reset: disable, and wait until the controller says it stopped.
    let config = registers.read_u32(CC);
    if config & CC_ENABLE != 0 {
        registers.write_u32(CC, config & !CC_ENABLE);
    }
    wait_ready(&registers, false, ready_timeout_ns)?;

    let entries = max_entries.clamp(2, u32::from(MAX_QUEUE_ENTRIES)) as u16;
    let admin = Queue::new(0, entries).ok_or("out of memory")?;
    let size = u32::from(entries - 1);
    registers.write_u32(AQA, size << 16 | size);
    registers.write_u64(ASQ, admin.submission.address().0);
    registers.write_u64(ACQ, admin.completion.address().0);
    // NVM command set, 4 KiB pages, round-robin arbitration: all zeros.
    registers.write_u32(CC, CC_ENTRY_SIZES | CC_ENABLE);
    let mut controller = Controller {
        name: String::from(name),
        registers,
        doorbell_stride,
        admin: sched::Mutex::new(admin),
        io: sched::Mutex::new(None),
        max_transfer: MAX_TRANSFER,
        failed: AtomicBool::new(false),
        virtual_disk: device.vendor == QEMU_VENDOR,
        interrupts: AtomicBool::new(false),
        completed: Arc::new(sched::WaitQueue::new()),
    };
    match set_up(&mut controller, device, ready_timeout_ns, min_page, entries) {
        Ok(namespace_ids) => {
            let controller = Arc::new(controller);
            let mut disks: Vec<Arc<dyn BlockDevice>> = Vec::new();
            for id in namespace_ids {
                match identify_namespace(&controller, id) {
                    Ok(Some(namespace)) => {
                        let access = if namespace.writable() {
                            "writable"
                        } else if namespace.write_protected {
                            "read-only (write-protected)"
                        } else {
                            "read-only (not a QEMU disk)"
                        };
                        info!(
                            "{}: {} blocks of {} bytes ({} MiB), {access}",
                            namespace.name,
                            namespace.blocks,
                            namespace.block_size,
                            namespace.size() / (1024 * 1024)
                        );
                        disks.push(Arc::new(namespace));
                    }
                    Ok(None) => {}
                    Err(problem) => warn!("{name}n{id}: {problem}"),
                }
            }
            Ok(disks)
        }
        Err(problem) => {
            // The controller is enabled and may still use its queues: their frames must
            // never be reused, so the whole controller is leaked.
            core::mem::forget(controller);
            Err(problem)
        }
    }
}

/// Waits for the enabled controller, identifies it, and creates the I/O queues. Returns the
/// IDs of the active namespaces.
fn set_up(
    controller: &mut Controller,
    device: &Device,
    ready_timeout_ns: u64,
    min_page: u64,
    entries: u16,
) -> Result<Vec<u32>, String> {
    let name = controller.name.clone();
    wait_ready(&controller.registers, true, ready_timeout_ns)?;
    let version = controller.registers.read_u32(VS);

    let identify = controller
        .admin_page(Command::new(ADMIN_IDENTIFY, 0).args(&[IDENTIFY_CONTROLLER]))
        .map_err(|_| "Identify Controller failed")?;
    let serial = ascii(&identify, 4, 20);
    let model = ascii(&identify, 24, 40);
    let firmware = ascii(&identify, 64, 8);
    // MDTS: the largest transfer, as a power of two of the minimum page size (0: no limit).
    controller.max_transfer = match byte(&identify, 77) {
        0 => MAX_TRANSFER,
        mdts => (min_page << mdts).min(MAX_TRANSFER as u64) as usize,
    };
    let namespace_count = identify.read_u32(516 / 4);
    info!(
        "{name}: {} (serial {}, firmware {}), NVMe {}.{}, up to {} KiB per command",
        Foreign(&model),
        Foreign(&serial),
        Foreign(&firmware),
        version >> 16,
        (version >> 8) & 0xff,
        controller.max_transfer / 1024
    );

    let interrupts = set_up_interrupts(controller, device);

    // The I/O queues: the completion queue first, then the submission queue that uses it.
    let io = Queue::new(1, entries).ok_or("out of memory")?;
    let size = u32::from(entries - 1);
    // Physically contiguous (bit 0); with interrupts, enabled (bit 1) on MSI-X entry 1.
    let flags = if interrupts { 1 | 1 << 1 | 1 << 16 } else { 1 };
    let completion_queue = Command::new(ADMIN_CREATE_CQ, 0)
        .prp(io.completion.address(), PhysAddr(0))
        .args(&[size << 16 | 1, flags]);
    let submission_queue = Command::new(ADMIN_CREATE_SQ, 0)
        .prp(io.submission.address(), PhysAddr(0))
        // Queue 1 of `entries`; its completions go to queue 1, physically contiguous.
        .args(&[size << 16 | 1, 1 << 16 | 1]);
    if controller.admin(completion_queue).is_err() || controller.admin(submission_queue).is_err() {
        // The controller may use the queues' frames: never give them back.
        core::mem::forget(io);
        return Err(String::from("cannot create the I/O queues"));
    }
    *controller.io.lock() = Some(io);
    controller.interrupts.store(interrupts, Ordering::Release);

    // The active namespaces (a list of up to 1024 IDs, ended by 0).
    let ids = match controller
        .admin_page(Command::new(ADMIN_IDENTIFY, 0).args(&[IDENTIFY_ACTIVE_NAMESPACES]))
    {
        Ok(list) => (0..1024)
            .map(|index| list.read_u32(index))
            .take_while(|id| *id != 0)
            .collect(),
        // NVMe before 1.1 has no such list: try every ID up to the count.
        Err(Failure::Status(_)) => (1..=namespace_count).collect(),
        Err(_) => return Err(String::from("Identify failed")),
    };
    Ok(ids)
}

/// Points MSI-X entry 0 (the admin queue's, always) and entry 1 (the I/O queue's) at vectors
/// of their own, on the boot CPU, and enables MSI-X. Returns whether that worked; without,
/// the driver polls.
fn set_up_interrupts(controller: &Controller, device: &Device) -> bool {
    let name = &controller.name;
    let msix = match device.msix() {
        Some(Ok(msix)) if msix.entries() >= 2 => msix,
        Some(Ok(_)) => {
            warn!("{name}: fewer than 2 MSI-X entries; polling");
            return false;
        }
        Some(Err(problem)) => {
            warn!("{name}: {problem}; polling");
            return false;
        }
        None => {
            warn!("{name}: no MSI-X; polling");
            return false;
        }
    };
    let mut vectors = Vec::new();
    for queue in 0..2 {
        let completed = controller.completed.clone();
        let handler = Arc::new(move || completed.wake_all());
        match crate::irq::allocate(format!("{name}q{queue}"), handler) {
            Some(vector) => vectors.push(vector),
            None => {
                warn!("{name}: no free interrupt vector; polling");
                return false;
            }
        }
    }
    let apic_id = ochra_frame::cpu_local::apic_id();
    for (entry, vector) in vectors.iter().enumerate() {
        msix.set(entry as u16, apic_id, *vector);
    }
    msix.enable();
    info!(
        "{name}: MSI-X, vector {:#x} for the admin queue, {:#x} for I/O",
        vectors[0], vectors[1]
    );
    true
}

/// Reads a namespace's size and block format. `None` for an inactive namespace.
fn identify_namespace(controller: &Arc<Controller>, id: u32) -> Result<Option<Namespace>, String> {
    let page = controller
        .admin_page(Command::new(ADMIN_IDENTIFY, id).args(&[IDENTIFY_NAMESPACE]))
        .map_err(|_| "Identify Namespace failed")?;
    let blocks = page.read_u64(0);
    if blocks == 0 {
        return Ok(None);
    }
    // The format in use: low 4 bits of FLBAS, plus bits 5–6 as bits 4–5 of the index.
    let flbas = byte(&page, 26);
    let format = usize::from(flbas & 0xf | (flbas >> 1) & 0x30);
    let descriptor = page.read_u32((128 + 4 * format) / 4);
    let metadata = descriptor & 0xffff;
    let block_shift = (descriptor >> 16) & 0xff;
    if metadata != 0 {
        return Err(format!(
            "{metadata} bytes of metadata per block are not supported"
        ));
    }
    if !(9..=12).contains(&block_shift) {
        return Err(format!("blocks of 2^{block_shift} bytes are not supported"));
    }
    // NSATTR bit 0: write-protected.
    let write_protected = byte(&page, 99) & 1 != 0;
    Ok(Some(Namespace {
        controller: controller.clone(),
        id,
        name: format!("{}n{id}", controller.name),
        block_size: 1 << block_shift,
        blocks,
        write_protected,
    }))
}

/// Waits until `CSTS.RDY` is `ready`, for at most `timeout_ns`.
fn wait_ready(registers: &Mmio, ready: bool, timeout_ns: u64) -> Result<(), String> {
    let deadline = crate::time::monotonic() + timeout_ns;
    loop {
        let status = registers.read_u32(CSTS);
        if status & CSTS_FATAL != 0 && ready {
            return Err(String::from("fatal controller error while enabling"));
        }
        if (status & CSTS_READY != 0) == ready {
            return Ok(());
        }
        if crate::time::monotonic() > deadline {
            return Err(format!(
                "the controller did not become {} in time",
                if ready { "ready" } else { "idle" }
            ));
        }
        core::hint::spin_loop();
    }
}

fn byte(page: &DmaFrame, offset: usize) -> u8 {
    let mut value = [0];
    page.read_bytes(offset, &mut value);
    value[0]
}

/// An ASCII field of an Identify page, without the padding spaces.
fn ascii(page: &DmaFrame, offset: usize, length: usize) -> String {
    let mut bytes = alloc::vec![0; length];
    page.read_bytes(offset, &mut bytes);
    bytes
        .iter()
        .map(|byte| {
            if byte.is_ascii_graphic() || *byte == b' ' {
                *byte as char
            } else {
                '?'
            }
        })
        .collect::<String>()
        .trim_end()
        .into()
}
