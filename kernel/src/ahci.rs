// SPDX-License-Identifier: GPL-2.0-only

//! The AHCI driver (Serial ATA AHCI 1.3.1) for SATA disks, with MSI interrupts.
//!
//! An AHCI controller ("host bus adapter", HBA) has up to 32 ports, one SATA link each. A
//! port is driven through three structures in memory, all in one frame here:
//!
//! ```text
//! 0x000  command list: 32 command headers of 32 bytes; only slot 0 is used
//! 0x400  received FIS area (256 bytes): what the device sent back
//! 0x800  command table: the command FIS (an ATA command) and the PRDT
//! ```
//!
//! A command header points at its command table. The table holds the ATA command as a
//! "register FIS" (the frame SATA sends the device's registers in) and the PRDT ("physical
//! region descriptor table"): the address and length of each piece of memory for the data,
//! like NVMe's PRPs. The driver sets bit 0 of the port's "command issue" register (`PxCI`);
//! the HBA sends the command, moves the data by DMA, and clears the bit when the device
//! reports it done. Errors show in the port's interrupt status (`PxIS`) and in the ATA
//! status and error registers the device sent back (`PxTFD`).
//!
//! The ATA commands: IDENTIFY DEVICE, READ DMA EXT, WRITE DMA EXT, FLUSH CACHE EXT, with
//! 48-bit block numbers. One command at a time per port, under the port's lock.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};

use log::{error, info, warn};
use ochra_frame::mm::dma::DmaFrame;
use ochra_frame::mm::mmio::Mmio;
use ochra_frame::mm::{FRAME_SIZE, PhysAddr};

use crate::block::{self, BlockDevice, DmaBuffer};
use crate::errno::{EIO, EPERM, Errno};
use crate::logger::Foreign;
use crate::pci::{BarKind, Device};
use crate::sched;

/// HBA registers (offsets in BAR 5, "ABAR").
const CAP: u64 = 0x00;
const GHC: u64 = 0x04;
const IS: u64 = 0x08;
const PI: u64 = 0x0c;
const VS: u64 = 0x10;

/// `CAP` bits.
const CAP_64BIT: u32 = 1 << 31;
const CAP_STAGGERED_SPIN_UP: u32 = 1 << 27;
/// `GHC` bits.
const GHC_RESET: u32 = 1 << 0;
const GHC_INTERRUPTS: u32 = 1 << 1;
const GHC_AHCI: u32 = 1 << 31;

/// Port registers, at `0x100 + 0x80 * port`.
const PX_CLB: u64 = 0x00;
const PX_FB: u64 = 0x08;
const PX_IS: u64 = 0x10;
const PX_IE: u64 = 0x14;
const PX_CMD: u64 = 0x18;
const PX_TFD: u64 = 0x20;
const PX_SIG: u64 = 0x24;
const PX_SSTS: u64 = 0x28;
const PX_SCTL: u64 = 0x2c;
const PX_SERR: u64 = 0x30;
const PX_CI: u64 = 0x38;

/// `PxCMD` bits.
const CMD_START: u32 = 1 << 0;
const CMD_SPIN_UP: u32 = 1 << 1;
const CMD_FIS_RECEIVE: u32 = 1 << 4;
const CMD_FIS_RUNNING: u32 = 1 << 14;
const CMD_LIST_RUNNING: u32 = 1 << 15;

/// `PxIS` and `PxIE` bits: what the device sent (a register FIS, a PIO setup FIS, a DMA
/// setup FIS, a set device bits FIS, a descriptor processed)…
const IS_COMPLETIONS: u32 = 0b10_1111;
/// …and the errors: interface non-fatal, overflow, interface fatal, host bus data, host
/// bus fatal, task file (the device reported an error).
const IS_ERRORS: u32 = 1 << 26 | 1 << 24 | 1 << 27 | 1 << 28 | 1 << 29 | 1 << 30;

/// `PxTFD` status bits (the ATA status register).
const TFD_ERROR: u32 = 1 << 0;
const TFD_DRQ: u32 = 1 << 3;
const TFD_BUSY: u32 = 1 << 7;

/// `PxSSTS.DET`: a device is present and the link is up.
const SSTS_DEVICE_PRESENT: u32 = 3;
/// `PxSIG` of an ATA disk (not ATAPI, a port multiplier…).
const SIGNATURE_ATA: u32 = 0x0000_0101;

/// ATA commands.
const ATA_IDENTIFY: u8 = 0xec;
const ATA_READ_DMA_EXT: u8 = 0x25;
const ATA_WRITE_DMA_EXT: u8 = 0x35;
const ATA_FLUSH_CACHE_EXT: u8 = 0xea;
/// A host-to-device register FIS.
const FIS_REGISTER_H2D: u8 = 0x27;

/// Where the structures are in the port's frame.
const RECEIVED_FIS: u64 = 0x400;
const COMMAND_TABLE: u64 = 0x800;
const PRDT: u64 = COMMAND_TABLE + 0x80;
/// PRDT entries that fit into the rest of the frame.
const MAX_PRDT_ENTRIES: usize = ((FRAME_SIZE - PRDT) / 16) as usize;
/// The largest transfer per command: 256 KiB, at most 65 pieces of memory (the buffer may
/// start inside a page), well within [`MAX_PRDT_ENTRIES`].
const MAX_TRANSFER: usize = 256 * 1024;

/// How long a command may take before the port counts as failed: 30 s, as Linux's
/// default for ATA commands.
const COMMAND_TIMEOUT_NS: u64 = 30_000_000_000;
/// How long the HBA reset, a port's engines stopping and a device becoming ready may take.
const RESET_TIMEOUT_NS: u64 = 1_000_000_000;
/// How long a port's link may take to come up before the port counts as empty. QEMU's
/// links are up at once; real ones take milliseconds (Linux waits up to 2 s for slow ones,
/// which can come later). Every empty port costs this much at boot.
const LINK_TIMEOUT_NS: u64 = 100_000_000;
const STOP_TIMEOUT_NS: u64 = 500_000_000;
/// How long a COMRESET is held: at least 1 ms (AHCI 1.3.1, 10.4.2).
const COMRESET_HOLD_NS: u64 = 1_000_000;

/// The model QEMU's SATA disks report: only these may be written (`docs/security.md`).
const QEMU_MODEL: &str = "QEMU HARDDISK";

/// SATA disks found so far, for their names (`sda`, `sdb`…) and numbers.
static DISKS: AtomicU32 = AtomicU32::new(0);

/// Every SATA disk, for the self-test of error recovery ([`read_past_the_end`]).
#[cfg(feature = "selftest")]
static ALL: ochra_frame::sync::IrqMutex<Vec<Arc<Disk>>> =
    ochra_frame::sync::IrqMutex::new(Vec::new());

/// One controller.
struct Hba {
    name: String,
    registers: Mmio,
    /// Whether the HBA can reach memory above 4 GiB (`CAP.S64A`).
    wide_addresses: bool,
    /// Whether commands complete by interrupt (MSI); otherwise the driver polls.
    interrupts: AtomicBool,
}

impl Hba {
    fn port_register(port: u32, register: u64) -> u64 {
        0x100 + 0x80 * u64::from(port) + register
    }

    fn read(&self, port: u32, register: u64) -> u32 {
        self.registers.read_u32(Self::port_register(port, register))
    }

    fn write(&self, port: u32, register: u64, value: u32) {
        self.registers
            .write_u32(Self::port_register(port, register), value);
    }

    /// Reads and clears the port's interrupt status, and adds it to `events.status`. Called
    /// by the interrupt handler and by a waiting task alike; whichever reads a bit first
    /// passes it on.
    fn collect(&self, events: &Events) {
        let status = self.read(events.port, PX_IS);
        if status != 0 {
            self.write(events.port, PX_IS, status);
            events.status.fetch_or(status, Ordering::AcqRel);
        }
    }
}

/// What the interrupt handler passes to a port's waiting task.
struct Events {
    port: u32,
    /// `PxIS` bits seen since the current command was issued.
    status: AtomicU32,
    /// Woken by the interrupt handler.
    completed: sched::WaitQueue,
}

/// One port with a disk.
struct Port {
    hba: Arc<Hba>,
    number: u32,
    events: Arc<Events>,
    /// The command list, received FIS area and command table; held while a command runs.
    memory: sched::Mutex<DmaFrame>,
    /// Set when the port stopped answering or could not be recovered after an error;
    /// every request then fails with `EIO`.
    failed: AtomicBool,
    /// How often the port was recovered after an error (for the self-tests).
    recoveries: AtomicU32,
}

/// An ATA command with 48-bit block numbers.
struct Command {
    opcode: u8,
    lba: u64,
    count: u16,
}

/// Why a command failed.
enum Failure {
    /// The device or HBA reported an error (`PxIS` bits, `PxTFD`); the port was recovered,
    /// or marked failed if that did not work.
    Error { status: u32, task_file: u32 },
    /// No answer in time, or the port is failed: it may still use the command's memory.
    Dead,
    /// More pieces of memory than the PRDT holds, or memory the HBA cannot reach; nothing
    /// was sent.
    Unsupported,
}

impl Port {
    /// Runs `command`, moving bytes `start..start + length` of `buffer` (into it, unless
    /// `write`), and waits for it.
    fn run(
        &self,
        memory: &mut DmaFrame,
        command: &Command,
        data: Option<(&DmaBuffer, usize, usize)>,
        write: bool,
    ) -> Result<(), Failure> {
        if self.failed.load(Ordering::Acquire) {
            return Err(Failure::Dead);
        }
        let hba = &self.hba;

        // The PRDT: one entry per piece of memory, each with its byte count minus 1.
        let mut entries = 0;
        if let Some((buffer, start, length)) = data {
            for (address, piece) in buffer.pieces(start, length) {
                if entries == MAX_PRDT_ENTRIES || (!hba.wide_addresses && address.0 >> 32 != 0) {
                    return Err(Failure::Unsupported);
                }
                let at = (PRDT as usize + 16 * entries) / 4;
                memory.write_u32(at, address.0 as u32);
                memory.write_u32(at + 1, (address.0 >> 32) as u32);
                memory.write_u32(at + 2, 0);
                memory.write_u32(at + 3, piece as u32 - 1);
                entries += 1;
            }
        }

        // The command FIS: a register FIS with the "command" bit (byte 1, bit 7), the LBA
        // mode bit in the device register (byte 7, bit 6), and the block number and count
        // spread over the "current" and "previous" registers of 48-bit ATA.
        let lba = command.lba.to_le_bytes();
        let count = command.count.to_le_bytes();
        let fis: [u8; 20] = [
            FIS_REGISTER_H2D,
            0x80,
            command.opcode,
            0,
            lba[0],
            lba[1],
            lba[2],
            0x40,
            lba[3],
            lba[4],
            lba[5],
            0,
            count[0],
            count[1],
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        memory.write_bytes(COMMAND_TABLE as usize, &fis);

        // Command header 0: the FIS length in dwords (5), "write" (bit 6), the number of
        // PRDT entries; the bytes transferred (cleared); the command table's address.
        let table = memory.address().0 + COMMAND_TABLE;
        memory.write_u32(0, 5 | u32::from(write) << 6 | (entries as u32) << 16);
        memory.write_u32(1, 0);
        memory.write_u32(2, table as u32);
        memory.write_u32(3, (table >> 32) as u32);

        // Nothing left over from an earlier command.
        hba.collect(&self.events);
        self.events.status.store(0, Ordering::Release);
        // The command must be in memory before the HBA hears about it.
        fence(Ordering::Release);
        hba.write(self.number, PX_CI, 1);

        let deadline = crate::time::monotonic() + COMMAND_TIMEOUT_NS;
        let check = || self.check(command.opcode, deadline);
        let result = if hba.interrupts.load(Ordering::Acquire) && sched::in_task() {
            // The tick queue wakes the task too, so a lost interrupt costs a tick and the
            // deadline is noticed.
            sched::wait_any(&[&self.events.completed, crate::time::ticks_queue()], check)
        } else {
            loop {
                if let Some(result) = check() {
                    break result;
                }
                sched::schedule();
                core::hint::spin_loop();
            }
        };
        // Nothing the device wrote may be read earlier than this.
        fence(Ordering::Acquire);
        if let Err(Failure::Error { .. }) = result
            && !self.recover()
        {
            error!("{}: port {} could not be recovered", hba.name, self.number);
            self.failed.store(true, Ordering::Release);
            // The port may not have stopped: the HBA may still use the command's memory.
            return Err(Failure::Dead);
        }
        result
    }

    /// The command's result if it is done or failed, `None` while it runs.
    fn check(&self, opcode: u8, deadline: u64) -> Option<Result<(), Failure>> {
        let hba = &self.hba;
        hba.collect(&self.events);
        let status = self.events.status.load(Ordering::Acquire);
        let issued = hba.read(self.number, PX_CI) & 1 != 0;
        let task_file = hba.read(self.number, PX_TFD);
        if status & IS_ERRORS != 0 || (!issued && task_file & TFD_ERROR != 0) {
            return Some(Err(Failure::Error { status, task_file }));
        }
        if !issued {
            return Some(Ok(()));
        }
        if crate::time::monotonic() > deadline {
            error!(
                "{}: command {opcode:#04x} on port {} timed out",
                hba.name, self.number
            );
            self.failed.store(true, Ordering::Release);
            return Some(Err(Failure::Dead));
        }
        None
    }

    /// Brings the port back after an error (AHCI 1.3.1, 6.2.2.1): stop it, which also
    /// clears `PxCI`; clear the errors; reset the link (COMRESET) if the device is still
    /// busy; start it again. Returns whether that worked.
    fn recover(&self) -> bool {
        let hba = &self.hba;
        if !stop(hba, self.number) {
            return false;
        }
        hba.write(self.number, PX_SERR, u32::MAX);
        hba.write(self.number, PX_IS, u32::MAX);
        if hba.read(self.number, PX_TFD) & (TFD_BUSY | TFD_DRQ) != 0
            && !link_reset(hba, self.number)
        {
            return false;
        }
        start_port(hba, self.number);
        self.recoveries.fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// One SATA disk.
pub struct Disk {
    port: Port,
    name: String,
    /// Which SATA disk this is (`sda` is 0).
    index: u32,
    block_size: u32,
    blocks: u64,
    /// Whether this is one of QEMU's disks (by its model).
    virtual_disk: bool,
}

impl Disk {
    /// Moves `buffer.len()` bytes between `buffer` and the disk, starting at `lba`, in
    /// commands of at most [`MAX_TRANSFER`] bytes. On a timeout the buffer is leaked: the
    /// HBA may still use it.
    fn transfer(&self, opcode: u8, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno> {
        let block_size = self.block_size as usize;
        let per_command = MAX_TRANSFER / block_size * block_size;
        let mut memory = self.port.memory.lock();
        let mut done = 0;
        while done < buffer.len() {
            let length = per_command.min(buffer.len() - done);
            let blocks = (length / block_size) as u64;
            let first_lba = lba + (done / block_size) as u64;
            let command = Command {
                opcode,
                lba: first_lba,
                count: blocks as u16,
            };
            let write = opcode == ATA_WRITE_DMA_EXT;
            match self
                .port
                .run(&mut memory, &command, Some((buffer, done, length)), write)
            {
                Ok(()) => {}
                Err(Failure::Error { status, task_file }) => {
                    warn!(
                        "{}: {} of {blocks} blocks at {first_lba} failed \
                         (interrupt status {status:#x}, task file {task_file:#x})",
                        self.name,
                        if write { "write" } else { "read" }
                    );
                    return Err(EIO);
                }
                Err(Failure::Unsupported) => {
                    warn!("{}: buffer out of the HBA's reach", self.name);
                    return Err(EIO);
                }
                Err(Failure::Dead) => {
                    buffer.leak();
                    return Err(EIO);
                }
            }
            done += length;
        }
        Ok(())
    }
}

impl BlockDevice for Disk {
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
        self.virtual_disk
    }

    fn read(&self, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno> {
        block::blocks_in(self, lba, buffer)?;
        self.transfer(ATA_READ_DMA_EXT, lba, buffer)
    }

    fn write(&self, lba: u64, buffer: &mut DmaBuffer) -> Result<(), Errno> {
        block::blocks_in(self, lba, buffer)?;
        if !self.writable() {
            return Err(EPERM);
        }
        self.transfer(ATA_WRITE_DMA_EXT, lba, buffer)
    }

    fn flush(&self) -> Result<(), Errno> {
        if !self.writable() {
            return Ok(());
        }
        let mut memory = self.port.memory.lock();
        let command = Command {
            opcode: ATA_FLUSH_CACHE_EXT,
            lba: 0,
            count: 0,
        };
        match self.port.run(&mut memory, &command, None, false) {
            Ok(()) => Ok(()),
            Err(Failure::Error { status, task_file }) => {
                warn!(
                    "{}: flush failed (interrupt status {status:#x}, task file {task_file:#x})",
                    self.name
                );
                Err(EIO)
            }
            Err(_) => Err(EIO),
        }
    }
}

/// Starts the AHCI controller `device` as `ahci<index>` and adds its disks.
pub fn probe(device: &Device, index: usize) {
    let name = format!("ahci{index}");
    match start(device, &name) {
        Ok(disks) => {
            for disk in disks {
                let index = disk.index;
                let disk = Arc::new(disk);
                #[cfg(feature = "selftest")]
                ALL.lock().push(disk.clone());
                block::add_disk(disk, block::Numbering::Scsi { index });
            }
        }
        Err(problem) => error!("{name}: {problem}"),
    }
}

/// Sends the disk `name` a read of the block just past its end, as no request through the
/// block layer can (it checks the range first): the device answers with an error, the
/// port must recover, and the result is `EIO`. For the self-tests; panics if there is no
/// such disk.
#[cfg(feature = "selftest")]
pub fn read_past_the_end(name: &str) -> Result<(), Errno> {
    let disk = ALL
        .lock()
        .iter()
        .find(|disk| disk.name == name)
        .cloned()
        .unwrap_or_else(|| panic!("no SATA disk {name}"));
    let mut buffer = DmaBuffer::new(0, disk.block_size as usize)?;
    disk.transfer(ATA_READ_DMA_EXT, disk.blocks, &mut buffer)
}

/// Whether the port of disk `name` is failed, and how often it was recovered after an
/// error (`None`: no such disk). For the self-tests.
#[cfg(feature = "selftest")]
pub fn port_state(name: &str) -> Option<(bool, u32)> {
    ALL.lock()
        .iter()
        .find(|disk| disk.name == name)
        .map(|disk| {
            (
                disk.port.failed.load(Ordering::Acquire),
                disk.port.recoveries.load(Ordering::Relaxed),
            )
        })
}

/// Resets the HBA, sets up every port with an ATA disk and identifies the disks.
fn start(device: &Device, name: &str) -> Result<Vec<Disk>, String> {
    let bar = device.bars[5]
        .filter(|bar| bar.kind != BarKind::Io)
        .ok_or("BAR 5 is not a memory BAR")?;
    let registers = Mmio::map(PhysAddr(bar.address), bar.size)
        .map_err(|problem| format!("cannot map BAR 5: {problem:?}"))?;
    device.enable_memory_and_dma();

    // Reset the HBA: in AHCI mode, set `GHC.HR` and wait until the HBA clears it. The
    // reset may turn AHCI mode off again.
    registers.write_u32(GHC, GHC_AHCI);
    registers.write_u32(GHC, GHC_AHCI | GHC_RESET);
    if !wait_for(
        || registers.read_u32(GHC) & GHC_RESET == 0,
        RESET_TIMEOUT_NS,
    ) {
        return Err(String::from("the HBA did not finish its reset"));
    }
    registers.write_u32(GHC, GHC_AHCI);

    let capabilities = registers.read_u32(CAP);
    let version = registers.read_u32(VS);
    let implemented = registers.read_u32(PI);
    let hba = Arc::new(Hba {
        name: String::from(name),
        registers,
        wide_addresses: capabilities & CAP_64BIT != 0,
        interrupts: AtomicBool::new(false),
    });
    info!(
        "{name}: AHCI {}.{}, {} ports implemented",
        version >> 16,
        (version >> 8) & 0xff,
        implemented.count_ones()
    );

    // Every implemented port gets its events now, so the interrupt handler can serve all.
    let events: Vec<Arc<Events>> = (0..32)
        .filter(|port| implemented & (1 << port) != 0)
        .map(|port| {
            Arc::new(Events {
                port,
                status: AtomicU32::new(0),
                completed: sched::WaitQueue::new(),
            })
        })
        .collect();
    let interrupts = set_up_interrupts(&hba, device, &events);

    let mut disks = Vec::new();
    for port_events in events {
        let port = port_events.port;
        match set_up_port(&hba, port, port_events, capabilities) {
            Ok(Some(found)) => match identify(found) {
                Ok(disk) => {
                    let access = if disk.writable() {
                        "writable"
                    } else {
                        "read-only (not a QEMU disk)"
                    };
                    info!(
                        "{}: port {port}, {} blocks of {} bytes ({} MiB), {access}",
                        disk.name,
                        disk.blocks,
                        disk.block_size,
                        disk.size() / (1024 * 1024)
                    );
                    disks.push(disk);
                }
                Err(problem) => warn!("{name}: port {port}: {problem}"),
            },
            Ok(None) => {}
            Err(problem) => warn!("{name}: port {port}: {problem}"),
        }
    }
    if interrupts {
        // Interrupts only once every port is set up: until then nothing waits for them.
        hba.registers.write_u32(IS, u32::MAX);
        hba.registers.write_u32(GHC, GHC_AHCI | GHC_INTERRUPTS);
        hba.interrupts.store(true, Ordering::Release);
    }
    Ok(disks)
}

/// Gives the HBA a vector and makes it send MSI to the boot CPU. Returns whether that
/// worked; without, the driver polls.
fn set_up_interrupts(hba: &Arc<Hba>, device: &Device, events: &[Arc<Events>]) -> bool {
    let name = &hba.name;
    let handler_hba = hba.clone();
    let handler_events: Vec<Arc<Events>> = events.to_vec();
    // One message for all ports: `IS` says which ports have news. Each port's status is
    // cleared before the port's bit in `IS`, as AHCI requires.
    let handler = Arc::new(move || {
        let pending = handler_hba.registers.read_u32(IS);
        for events in &handler_events {
            if pending & (1 << events.port) != 0 {
                handler_hba.collect(events);
                events.completed.wake_all();
            }
        }
        handler_hba.registers.write_u32(IS, pending);
    });
    let Some(vector) = crate::irq::allocate(String::from(name.as_str()), handler) else {
        warn!("{name}: no free interrupt vector; polling");
        return false;
    };
    if !device.enable_msi(ochra_frame::cpu_local::apic_id(), vector) {
        warn!("{name}: no MSI; polling");
        return false;
    }
    info!("{name}: MSI, vector {vector:#x}");
    true
}

/// Sets up `port`: stops it, gives it its memory, turns on receiving FISes, and starts it
/// if an ATA disk is there. `None` if nothing (or something other than a disk) is there.
fn set_up_port(
    hba: &Arc<Hba>,
    port: u32,
    events: Arc<Events>,
    capabilities: u32,
) -> Result<Option<Port>, String> {
    if !stop(hba, port) {
        return Err(String::from("its engines did not stop"));
    }
    let memory = DmaFrame::allocate().ok_or("out of memory")?;
    let list = memory.address().0;
    let received = list + RECEIVED_FIS;
    if !hba.wide_addresses && list >> 32 != 0 {
        return Err(String::from("its memory is out of the HBA's reach"));
    }
    hba.write(port, PX_CLB, list as u32);
    hba.write(port, PX_CLB + 4, (list >> 32) as u32);
    hba.write(port, PX_FB, received as u32);
    hba.write(port, PX_FB + 4, (received >> 32) as u32);
    hba.write(port, PX_SERR, u32::MAX);
    hba.write(port, PX_IS, u32::MAX);
    let mut command = hba.read(port, PX_CMD) | CMD_FIS_RECEIVE;
    if capabilities & CAP_STAGGERED_SPIN_UP != 0 {
        command |= CMD_SPIN_UP;
    }
    hba.write(port, PX_CMD, command);
    let port_object = Port {
        hba: hba.clone(),
        number: port,
        events,
        memory: sched::Mutex::new(memory),
        failed: AtomicBool::new(false),
        recoveries: AtomicU32::new(0),
    };

    let present = || hba.read(port, PX_SSTS) & 0xf == SSTS_DEVICE_PRESENT;
    // The link comes up and the device sends its first register FIS (with the
    // signature), then it is no longer busy.
    let ready = || present() && hba.read(port, PX_TFD) & (TFD_BUSY | TFD_DRQ) == 0;
    if !wait_for(present, LINK_TIMEOUT_NS) || !wait_for(ready, RESET_TIMEOUT_NS) {
        // Nothing there. Its memory is given back only once the port surely stopped
        // writing received FISes into it.
        hba.write(port, PX_CMD, hba.read(port, PX_CMD) & !CMD_FIS_RECEIVE);
        if !wait_for(
            || hba.read(port, PX_CMD) & CMD_FIS_RUNNING == 0,
            STOP_TIMEOUT_NS,
        ) {
            core::mem::forget(port_object);
        }
        return Ok(None);
    }
    let signature = hba.read(port, PX_SIG);
    if signature != SIGNATURE_ATA {
        info!(
            "{}: port {port}: not a disk (signature {signature:#x})",
            hba.name
        );
        // Received FISes keep coming: the memory stays the port's for good.
        core::mem::forget(port_object);
        return Ok(None);
    }
    hba.write(port, PX_IE, IS_COMPLETIONS | IS_ERRORS);
    start_port(hba, port);
    Ok(Some(port_object))
}

/// Identifies the disk on `port` and names it. A port whose disk is not used stays
/// running: its memory is never given back.
fn identify(port: Port) -> Result<Disk, String> {
    match read_identity(&port) {
        Ok(identity) => {
            let index = DISKS.fetch_add(1, Ordering::AcqRel);
            let name = block::scsi_disk_name(index);
            info!(
                "{name}: {} (serial {}, firmware {}) on {} port {}",
                Foreign(&identity.model),
                Foreign(&identity.serial),
                Foreign(&identity.firmware),
                port.hba.name,
                port.number
            );
            Ok(Disk {
                port,
                name,
                index,
                block_size: identity.block_size,
                blocks: identity.blocks,
                virtual_disk: identity.model == QEMU_MODEL,
            })
        }
        Err(problem) => {
            core::mem::forget(port);
            Err(problem)
        }
    }
}

/// What IDENTIFY DEVICE says about a disk.
struct Identity {
    model: String,
    serial: String,
    firmware: String,
    block_size: u32,
    blocks: u64,
}

fn read_identity(port: &Port) -> Result<Identity, String> {
    let mut page = DmaBuffer::new(0, 512).map_err(|_| "out of memory")?;
    let command = Command {
        opcode: ATA_IDENTIFY,
        lba: 0,
        count: 0,
    };
    let result = {
        let mut memory = port.memory.lock();
        port.run(&mut memory, &command, Some((&page, 0, 512)), false)
    };
    match result {
        Ok(()) => {}
        Err(Failure::Dead) => {
            page.leak();
            return Err(String::from("IDENTIFY DEVICE timed out"));
        }
        Err(_) => return Err(String::from("IDENTIFY DEVICE failed")),
    }
    let mut bytes = [0; 512];
    page.read(0, &mut bytes);
    let word = |index: usize| u16::from_le_bytes([bytes[2 * index], bytes[2 * index + 1]]);

    // Word 83 bit 10: the 48-bit address feature set (and so READ DMA EXT…).
    if word(83) & (1 << 10) == 0 {
        return Err(String::from("disk without 48-bit addresses"));
    }
    let blocks = (0..4).fold(0u64, |blocks, index| {
        blocks | u64::from(word(100 + index)) << (16 * index)
    });
    // Word 106: valid if bit 14 is set and bit 15 clear; bit 12: blocks larger than 512
    // bytes, their size in words in words 117–118.
    let sizes = word(106);
    let block_size = if sizes & 0xc000 == 0x4000 && sizes & (1 << 12) != 0 {
        (u32::from(word(117)) | u32::from(word(118)) << 16) * 2
    } else {
        512
    };
    if block_size != 512 && block_size != 4096 {
        return Err(format!("blocks of {block_size} bytes are not supported"));
    }
    Ok(Identity {
        model: ata_string(&bytes, 27, 20),
        serial: ata_string(&bytes, 10, 10),
        firmware: ata_string(&bytes, 23, 4),
        block_size,
        blocks,
    })
}

/// Stops the port's command engine and FIS receiving, and waits until both stopped.
fn stop(hba: &Hba, port: u32) -> bool {
    let command = hba.read(port, PX_CMD);
    hba.write(port, PX_CMD, command & !CMD_START);
    if !wait_for(
        || hba.read(port, PX_CMD) & CMD_LIST_RUNNING == 0,
        STOP_TIMEOUT_NS,
    ) {
        return false;
    }
    hba.write(port, PX_CMD, hba.read(port, PX_CMD) & !CMD_FIS_RECEIVE);
    wait_for(
        || hba.read(port, PX_CMD) & CMD_FIS_RUNNING == 0,
        STOP_TIMEOUT_NS,
    )
}

/// Starts the port's FIS receiving and command engine.
fn start_port(hba: &Hba, port: u32) {
    hba.write(port, PX_CMD, hba.read(port, PX_CMD) | CMD_FIS_RECEIVE);
    hba.write(port, PX_CMD, hba.read(port, PX_CMD) | CMD_START);
}

/// Resets the SATA link (COMRESET): `PxSCTL.DET` 1 for at least 1 ms, then 0, and waits
/// for the device and for it to be ready. The port must be stopped.
fn link_reset(hba: &Hba, port: u32) -> bool {
    let control = hba.read(port, PX_SCTL) & !0xf;
    hba.write(port, PX_SCTL, control | 1);
    let held = crate::time::monotonic() + COMRESET_HOLD_NS;
    while crate::time::monotonic() < held {
        core::hint::spin_loop();
    }
    hba.write(port, PX_SCTL, control);
    let up = wait_for(
        || hba.read(port, PX_SSTS) & 0xf == SSTS_DEVICE_PRESENT,
        RESET_TIMEOUT_NS,
    );
    hba.write(port, PX_SERR, u32::MAX);
    // The device answers the reset with a register FIS, which needs FIS receiving.
    hba.write(port, PX_CMD, hba.read(port, PX_CMD) | CMD_FIS_RECEIVE);
    up && wait_for(
        || hba.read(port, PX_TFD) & (TFD_BUSY | TFD_DRQ) == 0,
        RESET_TIMEOUT_NS,
    )
}

/// Spins until `condition` holds, for at most `timeout_ns`. Returns whether it held.
fn wait_for(condition: impl Fn() -> bool, timeout_ns: u64) -> bool {
    let deadline = crate::time::monotonic() + timeout_ns;
    loop {
        if condition() {
            return true;
        }
        if crate::time::monotonic() > deadline {
            return false;
        }
        core::hint::spin_loop();
    }
}

/// An ATA string from IDENTIFY data: `words` words from word `first`, each holding two
/// characters with the first in the high byte; without the padding spaces.
fn ata_string(bytes: &[u8; 512], first: usize, words: usize) -> String {
    bytes[2 * first..2 * (first + words)]
        .as_chunks::<2>()
        .0
        .iter()
        .flat_map(|pair| [pair[1], pair[0]])
        .map(|byte| {
            if byte.is_ascii_graphic() || byte == b' ' {
                byte as char
            } else {
                '?'
            }
        })
        .collect::<String>()
        .trim()
        .into()
}
