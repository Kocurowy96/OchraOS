// SPDX-License-Identifier: GPL-2.0-only

//! Kernel log on the serial port, through the `log` crate.
//!
//! `log` is the standard logging facade of the Rust ecosystem: code calls `log::info!(…)`
//! and friends, and one "logger" chosen at start-up decides where the text goes. Here it goes
//! to COM1, one coloured line per message:
//!
//! ```text
//! [INFO  cpu0] kernel::boot: message
//! ```
//!
//! Some of the text in it is not the kernel's own: the path of a program, what a disk says its
//! name is. Whoever chose it must not be able to end the line and begin one that looks like the
//! kernel's, nor to send the terminal of whoever reads the log a sequence that hides or replaces
//! what is there. So such text goes through [`Foreign`]; and because that can be forgotten, the
//! logger itself lets no control character through, whoever wrote it.

use core::fmt::{self, Write};

use log::{Level, LevelFilter, Log, Metadata, Record};

use ochra_frame::color::{GREY, OCHRE, PINE, RED, RESET, YELLOW};
use ochra_frame::println;

struct SerialLogger;

static LOGGER: SerialLogger = SerialLogger;

/// Installs the serial logger. Call once, after `serial::init`.
pub fn init() {
    // `set_logger` only fails if a logger is already set, i.e. if `init` is called twice.
    if log::set_logger(&LOGGER).is_ok() {
        // Debug builds show `debug!` too; `trace!` (very detailed, e.g. the whole memory map)
        // is always off.
        let level = if cfg!(debug_assertions) {
            LevelFilter::Debug
        } else {
            LevelFilter::Info
        };
        log::set_max_level(level);
    }
}

/// `debug` on the kernel command line shows `debug!` messages in release builds too, as it
/// does on Linux.
pub fn configure(command_line: &str) {
    if command_line
        .split_whitespace()
        .any(|argument| argument == "debug")
    {
        log::set_max_level(LevelFilter::Debug);
    }
}

impl Log for SerialLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let color = match record.level() {
            Level::Error => RED,
            Level::Warn => YELLOW,
            Level::Info => PINE,
            Level::Debug => OCHRE,
            Level::Trace => GREY,
        };
        // `{:<5}` pads the level name to 5 characters, so the messages line up.
        println!(
            "{color}[{:<5} cpu{}]{RESET} {GREY}{}:{RESET} {}",
            record.level(),
            ochra_frame::cpu_local::cpu_index(),
            record.target(),
            Message(record.args())
        );
    }

    fn flush(&self) {}
}

/// Text from outside the kernel, for a line of the log or the message of a panic: a name or a path
/// that a user, a device or the command line has chosen. At most 100 characters of it.
///
/// What cannot be seen is written as in a Rust string, `\n` or `\u{1b}`, and so is the backslash:
/// then nothing else can look like it.
pub struct Foreign<'a>(pub &'a str);

impl fmt::Display for Foreign<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MOST: usize = 100;
        let mut characters = self.0.chars();
        for character in characters.by_ref().take(MOST) {
            match character {
                '\\' => f.write_str("\\\\")?,
                _ => write_visibly(f, character)?,
            }
        }
        match characters.next() {
            Some(_) => f.write_char('…'),
            None => Ok(()),
        }
    }
}

/// A whole message, without the control characters that somebody forgot in it. Backslashes stay:
/// they may come from [`Foreign`].
pub struct Message<'a>(pub &'a fmt::Arguments<'a>);

impl fmt::Display for Message<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Filter<'a, 'b>(&'a mut fmt::Formatter<'b>);
        impl Write for Filter<'_, '_> {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                text.chars()
                    .try_for_each(|character| write_visibly(self.0, character))
            }
        }
        Filter(f).write_fmt(*self.0)
    }
}

/// Writes `character`, or its number if it cannot be seen. That is more than the control
/// characters: others turn the direction of the text around, or take no room.
fn write_visibly(out: &mut impl Write, character: char) -> fmt::Result {
    match character {
        // These would get a backslash, as they end a string.
        '"' | '\'' | '\\' => out.write_char(character),
        _ => character
            .escape_debug()
            .try_for_each(|part| out.write_char(part)),
    }
}
