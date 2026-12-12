// SPDX-License-Identifier: GPL-2.0-only

//! Driver for the 16550 UART, the classic PC serial port.
//!
//! A UART sends bytes one bit at a time over a wire. Every PC-compatible machine (and QEMU)
//! has one at I/O port 0x3F8, called COM1. It works before anything else in the kernel does
//! — no memory allocation, no interrupts, no graphics — which makes it the ideal first output
//! for a kernel. QEMU forwards it to the terminal (`-serial stdio`) or a file.
//!
//! The port is slow (and under KVM every register access is an exit to QEMU, so a line of
//! log costs milliseconds). Once the kernel runs tasks it calls [`start_buffering`]: from then
//! on everything printed (the kernel log, terminal output) goes into a buffer, in order, and a
//! kernel task sends it with [`drain`]. Code that prints no longer waits for the port. A panic
//! sends what is still in the buffer before its report ([`emergency_writer`]).

use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::IrqMutex;

use crate::arch::port::{inb, outb};

/// I/O port base address of COM1.
const COM1_BASE: u16 = 0x3F8;

/// The shared COM1 port. The lock makes sure two CPUs (later) never mix their bytes in the
/// middle of a line.
pub static COM1: IrqMutex<SerialPort> = IrqMutex::new(
    // SAFETY: COM1 is the standard PC serial port and this is the only regular owner of it;
    // the panic handler's emergency writer is documented in `SerialPort::new`.
    unsafe { SerialPort::new(COM1_BASE) },
);

// Register offsets from the base port. The same offset can mean two registers, depending on
// whether we read or write, and on the DLAB bit in the line control register.
const DATA: u16 = 0; // data in/out; with DLAB = 1: divisor, low byte
const INTERRUPT_ENABLE: u16 = 1; // with DLAB = 1: divisor, high byte
const FIFO_CONTROL: u16 = 2;
const LINE_CONTROL: u16 = 3;
const MODEM_CONTROL: u16 = 4;
const LINE_STATUS: u16 = 5;

/// Line status bit: the transmit holding register is empty, a new byte can be written. With
/// the FIFOs on (`init` turns them on), the whole transmit FIFO is empty.
const TRANSMIT_EMPTY: u8 = 1 << 5;
/// Bytes the transmit FIFO takes at once when it is empty.
const FIFO_SIZE: usize = 16;

/// One 16550 UART.
pub struct SerialPort {
    base: u16,
}

/// The UART could not be set up.
#[derive(Debug)]
pub struct NoSerialPort;

impl SerialPort {
    /// # Safety
    ///
    /// `base` must be the I/O base of a 16550-compatible UART that nothing else drives.
    /// The one exception is [`emergency_writer`] (panics and fatal exceptions), which may
    /// write to COM1 without its lock: the worst outcome is mixed-up characters, and the CPU
    /// stops right after.
    pub const unsafe fn new(base: u16) -> Self {
        Self { base }
    }

    /// Configures the port for 115200 baud, 8 data bits, no parity, 1 stop bit ("8N1"),
    /// and checks that a UART is really there.
    pub fn init(&mut self) -> Result<(), NoSerialPort> {
        self.write_reg(INTERRUPT_ENABLE, 0x00); // no interrupts until the kernel asks
        // Baud rate = 115200 / divisor. Setting DLAB exposes the two divisor registers.
        self.write_reg(LINE_CONTROL, 0x80); // DLAB = 1
        self.write_reg(DATA, 1); // divisor low byte: 1 -> 115200 baud
        self.write_reg(INTERRUPT_ENABLE, 0); // divisor high byte
        self.write_reg(LINE_CONTROL, 0x03); // DLAB = 0, 8 bits, no parity, 1 stop bit
        self.write_reg(FIFO_CONTROL, 0xC7); // enable and clear the FIFOs, 14-byte threshold

        // Loopback self-test: in loopback mode the UART receives what it sends. If the byte
        // does not come back, there is no working UART at this address.
        self.write_reg(MODEM_CONTROL, 0x1E); // loopback, RTS, OUT1, OUT2
        self.write_reg(DATA, 0xAE);
        if self.read_reg(DATA) != 0xAE {
            return Err(NoSerialPort);
        }

        self.write_reg(MODEM_CONTROL, 0x0F); // normal operation: DTR, RTS, OUT1, OUT2
        Ok(())
    }

    /// Sends one byte, waiting until the UART can take it.
    pub fn send(&mut self, byte: u8) {
        self.wait_until_empty();
        self.write_reg(DATA, byte);
    }

    /// Sends `bytes` unchanged, a FIFO's worth after every wait: fewer port accesses than
    /// [`send`](Self::send) for each byte.
    pub fn send_all(&mut self, bytes: &[u8]) {
        for block in bytes.chunks(FIFO_SIZE) {
            self.wait_until_empty();
            for &byte in block {
                self.write_reg(DATA, byte);
            }
        }
    }

    fn wait_until_empty(&mut self) {
        while self.read_reg(LINE_STATUS) & TRANSMIT_EMPTY == 0 {
            core::hint::spin_loop();
        }
    }

    /// Makes the UART interrupt when bytes have arrived: when its receive FIFO reaches the
    /// threshold (14 bytes), or when fewer bytes have waited for four characters' time. The
    /// interrupt reaches the CPU through the I/O APIC (OUT2, set in `init`, connects the
    /// UART's interrupt line on PCs).
    pub fn enable_receive_interrupt(&mut self) {
        self.write_reg(INTERRUPT_ENABLE, 0x01);
    }

    /// A byte that has arrived, if any (never waits). Its receive buffer holds 16 bytes.
    pub fn receive(&mut self) -> Option<u8> {
        /// Line status bit 0: a received byte is waiting in the data register.
        const DATA_READY: u8 = 1;
        (self.read_reg(LINE_STATUS) & DATA_READY != 0).then(|| self.read_reg(DATA))
    }

    fn write_reg(&mut self, offset: u16, value: u8) {
        // SAFETY: `new` guarantees that we own the UART at `base`, and every offset used in
        // this file is one of its registers.
        unsafe { outb(self.base + offset, value) }
    }

    fn read_reg(&mut self, offset: u16) -> u8 {
        // SAFETY: as in `write_reg`.
        unsafe { inb(self.base + offset) }
    }
}

impl fmt::Write for SerialPort {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            // Terminals expect "\r\n": carriage return (back to column 0), then line feed.
            if byte == b'\n' {
                self.send(b'\r');
            }
            self.send(byte);
        }
        Ok(())
    }
}

/// How often [`emergency_writer`] tries to take the `COM1` lock before writing without it.
/// Long enough for another CPU to finish a line, short enough not to matter when the lock
/// will never come free.
const EMERGENCY_LOCK_ATTEMPTS: u32 = 10_000_000;

/// Writer for the panic handler and fatal exceptions.
///
/// It takes the `COM1` lock if it can, so the report does not mix with lines another CPU is
/// printing, and keeps it: the CPU stops after the report, and output from the others would
/// only bury it. If the lock does not come free, the code that crashed may hold it itself
/// (e.g. a panic inside `println!`) and it would never be released, so it writes without it.
pub fn emergency_writer() -> EmergencyWriter {
    let guard = (0..EMERGENCY_LOCK_ATTEMPTS).find_map(|_| {
        let guard = COM1.try_lock();
        if guard.is_none() {
            core::hint::spin_loop();
        }
        guard
    });
    if let Some(guard) = guard {
        core::mem::forget(guard);
    }
    // SAFETY: this is the documented exception in `SerialPort::new`.
    let mut port = unsafe { SerialPort::new(COM1_BASE) };
    // What was printed before the crash comes first. If the buffer's lock does not come
    // free, the crash happened while it was held, and its contents are given up.
    let buffer = (0..EMERGENCY_LOCK_ATTEMPTS).find_map(|_| {
        let guard = BUFFER.try_lock();
        if guard.is_none() {
            core::hint::spin_loop();
        }
        guard
    });
    if let Some(mut buffer) = buffer {
        let mut chunk = [0; DRAIN_CHUNK];
        loop {
            let count = buffer.pop(&mut chunk);
            if count == 0 {
                break;
            }
            port.send_all(&chunk[..count]);
        }
    }
    EmergencyWriter(port)
}

/// See [`emergency_writer`].
pub struct EmergencyWriter(SerialPort);

impl fmt::Write for EmergencyWriter {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.write_str(text)
    }
}

/// Output waiting to be sent, once [`start_buffering`] has been called.
static BUFFER: IrqMutex<Buffer> = IrqMutex::new(Buffer::new());
static BUFFERED: AtomicBool = AtomicBool::new(false);

const BUFFER_SIZE: usize = 64 * 1024;
/// Room made (by sending) before a formatted message is buffered. A message longer than the
/// room left loses its end, and a note says how many bytes were lost.
const MESSAGE_ROOM: usize = 16 * 1024;
/// Bytes sent by one [`drain`]: the `COM1` lock (with interrupts off) is held that long, so
/// one FIFO's worth (under KVM, each byte is an exit to QEMU).
const DRAIN_CHUNK: usize = FIFO_SIZE;

/// A ring buffer of bytes.
struct Buffer {
    bytes: [u8; BUFFER_SIZE],
    start: usize,
    len: usize,
    /// Bytes that did not fit, not yet reported.
    lost: usize,
}

impl Buffer {
    const fn new() -> Self {
        Self {
            bytes: [0; BUFFER_SIZE],
            start: 0,
            len: 0,
            lost: 0,
        }
    }

    fn room(&self) -> usize {
        BUFFER_SIZE - self.len
    }

    fn push(&mut self, byte: u8) {
        if self.len == BUFFER_SIZE {
            self.lost += 1;
            return;
        }
        self.bytes[(self.start + self.len) % BUFFER_SIZE] = byte;
        self.len += 1;
    }

    /// Takes the oldest bytes into `out`; returns how many.
    fn pop(&mut self, out: &mut [u8]) -> usize {
        let count = out.len().min(self.len);
        for slot in &mut out[..count] {
            *slot = self.bytes[self.start];
            self.start = (self.start + 1) % BUFFER_SIZE;
        }
        self.len -= count;
        count
    }
}

/// Formats into the buffer, with the same "\r\n" line ends as `SerialPort`.
impl fmt::Write for Buffer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            if byte == b'\n' {
                self.push(b'\r');
            }
            self.push(byte);
        }
        Ok(())
    }
}

/// From now on, printing only buffers; the caller must make sure [`drain`] gets called.
pub fn start_buffering() {
    BUFFERED.store(true, Ordering::Release);
}

/// Whether output waits in the buffer.
pub fn pending() -> bool {
    BUFFER.lock().len > 0
}

/// Sends the oldest buffered bytes (up to [`DRAIN_CHUNK`]); returns whether more wait.
/// Several CPUs may call it at once: the `COM1` lock, taken before the buffer's, keeps the
/// bytes in order.
pub fn drain() -> bool {
    use fmt::Write;

    let mut port = COM1.lock();
    let mut chunk = [0; DRAIN_CHUNK];
    let (count, lost, more) = {
        let mut buffer = BUFFER.lock();
        let count = buffer.pop(&mut chunk);
        // Reported once the buffer is empty, after the output that did fit.
        let lost = if buffer.len == 0 {
            core::mem::take(&mut buffer.lost)
        } else {
            0
        };
        (count, lost, buffer.len > 0)
    };
    port.send_all(&chunk[..count]);
    if lost > 0 {
        let _ = write!(
            port,
            "\n[{lost} bytes of output lost: the buffer was full]\n"
        );
    }
    more
}

/// Prints `bytes` unchanged (terminal output, already processed by the line discipline).
/// When the buffer is full, sends some of it first, so nothing is lost.
pub fn write_bytes(bytes: &[u8]) {
    if !BUFFERED.load(Ordering::Acquire) {
        COM1.lock().send_all(bytes);
        return;
    }
    let mut rest = bytes;
    loop {
        {
            let mut buffer = BUFFER.lock();
            let count = buffer.room().min(rest.len());
            for &byte in &rest[..count] {
                buffer.push(byte);
            }
            rest = &rest[count..];
        }
        if rest.is_empty() {
            return;
        }
        drain();
    }
}

/// Used by `print!` and `println!`; not meant to be called directly.
#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use fmt::Write;
    // Writing cannot fail, so the `fmt::Result` carries no information.
    if !BUFFERED.load(Ordering::Acquire) {
        let _ = COM1.lock().write_fmt(args);
        return;
    }
    while BUFFER.lock().room() < MESSAGE_ROOM {
        drain();
    }
    let _ = BUFFER.lock().write_fmt(args);
}

/// Prints to the serial port, like `std::print!`.
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::serial::_print(format_args!($($arg)*))
    };
}

/// Prints to the serial port with a newline, like `std::println!`.
#[macro_export]
macro_rules! println {
    () => {
        $crate::print!("\n")
    };
    ($($arg:tt)*) => {
        $crate::serial::_print(format_args!("{}\n", format_args!($($arg)*)))
    };
}
