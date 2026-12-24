// SPDX-License-Identifier: GPL-2.0-only

//! The serial port COM1 as a terminal: `/dev/ttyS0`, also `/dev/console`.
//!
//! Input: the UART interrupts when bytes arrive (through the I/O APIC, see
//! [`enable_input_interrupt`]), and the handler gives them to the line discipline. The boot
//! CPU's timer tick also looks ([`poll`]): a byte left in the UART because the port was busy
//! sending raises no new interrupt, and a machine without an I/O APIC still gets its input,
//! a tick later. Output shares the port with
//! the kernel's own log: once tasks run, both go into `ochra_frame::serial`'s buffer, and the
//! `console` task sends it ([`start_output_task`]), so neither waits for the slow port.

use alloc::string::String;
use alloc::sync::Arc;

use ochra_frame::serial;
use ochra_frame::sync::IrqMutex;

use crate::sched::{self, WaitQueue};

use super::termios::Termios;
use super::{Driver, Tty};
use crate::errno::Errno;
use crate::file::device;

static CONSOLE: IrqMutex<Option<Arc<Tty>>> = IrqMutex::new(None);

struct Serial;

impl Driver for Serial {
    fn write(&self, data: &[u8], _nonblocking: bool) -> Result<(), Errno> {
        self.echo(data);
        Ok(())
    }

    fn echo(&self, data: &[u8]) {
        serial::write_bytes(data);
        OUTPUT.wake_all();
    }
}

pub fn init() {
    let tty = Tty::new(
        String::from("ttyS0"),
        device(4, 64),
        Arc::new(Serial),
        Termios::standard(),
    );
    *CONSOLE.lock() = Some(tty);
}

/// The console terminal.
pub fn console() -> Arc<Tty> {
    CONSOLE.lock().clone().expect("tty::init runs at boot")
}

/// Woken when output waits in the buffer.
static OUTPUT: WaitQueue = WaitQueue::new();

/// From now on, output to the serial port is buffered and sent by the `console` task. Call
/// once, before the scheduler starts.
pub fn start_output_task() {
    serial::start_buffering();
    sched::spawn("console", send_output);
}

fn send_output() -> ! {
    loop {
        OUTPUT.wait_until(|| serial::pending().then_some(()));
        // Input in between: under a flood of output the port is nearly always locked by this
        // task when the interrupt handler or the tick looks, and nobody could stop the flood.
        while serial::drain() {
            receive();
        }
    }
}

/// Takes what arrived on the serial port, and wakes the `console` task if output waits. Called
/// on the boot CPU's timer tick: the kernel log does not wake it itself, as a message may be
/// logged anywhere (even with the scheduler's lock held), so it goes out within a tick.
pub fn poll() {
    if serial::pending() {
        OUTPUT.wake_all();
    }
    receive();
}

/// Lets the UART interrupt when input arrives: ISA IRQ 4, through the I/O APIC, to the boot
/// CPU. Call once, on the boot CPU, after `ioapic::init`.
pub fn enable_input_interrupt() {
    let handler = alloc::sync::Arc::new(|| {
        if !FIRST_INTERRUPT.swap(true, core::sync::atomic::Ordering::Relaxed) {
            // For `cargo xtask test` (a debug build): it comes right after the shell's
            // prompt, where it is noise for anyone typing.
            log::debug!("ttyS0: first input interrupt");
        }
        receive();
    });
    let Some(vector) = crate::irq::allocate(String::from("ttyS0"), handler) else {
        log::warn!("ttyS0: no free interrupt vector; input is polled");
        return;
    };
    let apic_id = ochra_frame::cpu_local::apic_id();
    match crate::ioapic::route_isa(4, vector, apic_id) {
        Some(gsi) => {
            serial::COM1.lock().enable_receive_interrupt();
            log::info!("ttyS0: input by interrupt (IRQ 4, GSI {gsi}, vector {vector:#x})");
        }
        None => log::warn!("ttyS0: no I/O APIC input for IRQ 4; input is polled"),
    }
}

static FIRST_INTERRUPT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Held while bytes go from the UART to the terminal, so that two CPUs cannot swap them.
static RECEIVING: IrqMutex<()> = IrqMutex::new(());

/// Gives every byte waiting in the UART to the console terminal.
fn receive() {
    let Some(console) = CONSOLE.lock().clone() else {
        return;
    };
    // Whoever is at it takes everything there is.
    let Some(_receiving) = RECEIVING.try_lock() else {
        return;
    };
    // One byte at a time, so the port is not locked against printing for long. While the
    // `console` task sends, the bytes wait in the UART until it looks for them.
    while let Some(byte) = serial::COM1.try_lock().and_then(|mut port| port.receive()) {
        // A full raw buffer drops the byte, as a UART overrun would.
        console.receive(&[byte]);
    }
}
