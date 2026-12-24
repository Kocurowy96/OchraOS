// SPDX-License-Identifier: GPL-2.0-only

//! Interrupt vectors for devices.
//!
//! A device interrupt arrives as one of the CPU's 256 vectors. Vectors 0x50–0xEF are handed
//! out here, one per interrupt source (an MSI-X entry, an I/O APIC input), each with its
//! handler; `ochra_frame`'s interrupt entry calls [`dispatch`], which finds it.
//!
//! Handlers run with interrupts off, on the CPU the interrupt was sent to, and must not
//! sleep: they take what the device has, wake the tasks that wait for it, and return.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use ochra_frame::arch::interrupts::{self, Interrupt};
use ochra_frame::sync::IrqMutex;

/// The vectors handed out (the higher the vector, the higher its priority in the APIC; the
/// timer and reschedule IPI are below, at 0x30 and 0x31).
const FIRST: u8 = 0x50;
const LAST: u8 = 0xef;

pub type Handler = Arc<dyn Fn() + Send + Sync>;

struct Source {
    name: String,
    handler: Handler,
    count: AtomicU64,
}

/// One entry per vector from [`FIRST`] to [`LAST`].
static SOURCES: IrqMutex<Vec<Option<Source>>> = IrqMutex::new(Vec::new());

/// Gives `handler` a vector of its own and returns it; `None` when every vector is taken.
/// `name` is for the log (as in Linux's `/proc/interrupts`: `nvme0q1`, `ttyS0`…).
pub fn allocate(name: String, handler: Handler) -> Option<u8> {
    let mut sources = SOURCES.lock();
    if sources.is_empty() {
        sources.resize_with(usize::from(LAST - FIRST) + 1, || None);
    }
    let index = sources.iter().position(Option::is_none)?;
    sources[index] = Some(Source {
        name,
        handler,
        count: AtomicU64::new(0),
    });
    let vector = FIRST + index as u8;
    drop(sources);
    interrupts::set_handler(vector, dispatch);
    Some(vector)
}

/// Called by `ochra_frame` for every vector handed out here.
fn dispatch(interrupt: Interrupt) {
    let Some(index) = interrupt.vector.checked_sub(FIRST) else {
        return;
    };
    // The handler runs without the lock, so it may itself hand out vectors or log.
    let handler = SOURCES
        .lock()
        .get(usize::from(index))
        .and_then(Option::as_ref)
        .map(|source| {
            source.count.fetch_add(1, Ordering::Relaxed);
            source.handler.clone()
        });
    if let Some(handler) = handler {
        handler();
    }
}

/// `(vector, name, count)` of every vector handed out, for the log and the self-tests.
#[cfg_attr(
    not(feature = "selftest"),
    expect(
        dead_code,
        reason = "only the self-tests list vectors until /proc/interrupts"
    )
)]
pub fn sources() -> Vec<(u8, String, u64)> {
    SOURCES
        .lock()
        .iter()
        .enumerate()
        .filter_map(|(index, source)| {
            let source = source.as_ref()?;
            Some((
                FIRST + index as u8,
                source.name.clone(),
                source.count.load(Ordering::Relaxed),
            ))
        })
        .collect()
}
