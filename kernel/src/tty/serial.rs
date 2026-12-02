// SPDX-License-Identifier: GPL-2.0-only

//! The serial port COM1 as a terminal: `/dev/ttyS0`, also `/dev/console`.
//!
//! The UART does not interrupt us (decisions.md): the boot CPU takes what arrived on every
//! timer tick ([`poll`]) and gives it to the line discipline. Output shares the port with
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
        while serial::drain() {}
    }
}

/// Takes what arrived on the serial port, and wakes the `console` task if output waits. Called
/// on the boot CPU's timer tick: the kernel log does not wake it itself, as a message may be
/// logged anywhere (even with the scheduler's lock held), so it goes out within a tick.
pub fn poll() {
    if serial::pending() {
        OUTPUT.wake_all();
    }
    let Some(console) = CONSOLE.lock().clone() else {
        return;
    };
    // One byte at a time, so the port is not locked against printing for long. While the
    // `console` task sends, the bytes wait in the UART for the next tick.
    while let Some(byte) = serial::COM1.try_lock().and_then(|mut port| port.receive()) {
        // A full raw buffer drops the byte, as a UART overrun would.
        console.receive(&[byte]);
    }
}
