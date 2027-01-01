// SPDX-License-Identifier: GPL-2.0-only

//! Signals, as in Linux (`man 7 signal`).
//!
//! A signal is a small number sent to a process: by another process (`kill`), by the kernel
//! (`SIGCHLD` when a child exits, `SIGPIPE` on a pipe nobody reads), or by the CPU through
//! the kernel (`SIGSEGV` for a bad memory access). For every signal a process chooses an
//! action (`rt_sigaction`): the default (end the process, or ignore), ignore, or call a
//! handler function. It may also block signals (`rt_sigprocmask`): they then stay pending
//! until unblocked.
//!
//! The actions belong to the process, but every thread has its own mask, and a signal is
//! delivered to one thread. Most are sent to the process ([`send`]): they are for any thread
//! that does not block them. Some are meant for one thread ([`send_to_thread`]): those of
//! `tgkill`, and the errors of its own program code ([`force`]). So the process and each of
//! its threads have a set of [`Pending`] signals. Where both locks are needed, that of the
//! process comes first.
//!
//! Delivery happens on the way back to user mode (`on_return`, called by `ochra-frame` after
//! every syscall, interrupt and exception). To call a handler, the kernel saves the
//! program's registers in a "signal frame" on the user stack, in Linux's layout
//! (`struct rt_sigframe`), and makes the program continue in the handler. The handler
//! returns to `sa_restorer`, a few instructions of the C library that call `rt_sigreturn`,
//! which loads the saved registers back.
//!
//! A task blocked in a syscall (reading an empty pipe, `wait4`…) is woken by a signal; the
//! syscall then returns `ERESTARTSYS` or similar, and `on_return` decides: run it again
//! (no handler, or the handler has `SA_RESTART`) or fail with `EINTR`.
//!
//! Job control (sessions and process groups: `man 7 credentials`): a stop signal
//! (`SIGSTOP`, or `SIGTSTP`/`SIGTTIN`/`SIGTTOU` without a handler) stops the process until
//! `SIGCONT`; its parent learns both through `SIGCHLD` and `wait4`. `SIGCONT` and the stop
//! signals act when they are *sent*: `SIGCONT` resumes the process at once and drops pending
//! stop signals, and a stop signal drops a pending `SIGCONT`.
//!
//! Simplifications for now: standard signals and real-time signals (32–64) are both
//! "one pending at a time" (Linux queues real-time ones).

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use core::sync::atomic::Ordering;

use ochra_frame::mm::user::USER_END;
use ochra_frame::task;
use ochra_frame::user_mode::{Registers, UserContext, UserFault};

use crate::errno::{
    EFAULT, EINTR, EINVAL, ENOMEM, ERESTART_RESTARTBLOCK, ERESTARTNOHAND, ERESTARTNOINTR,
    ERESTARTSYS, Errno,
};
use crate::futex;
use crate::memory::FaultError;
use crate::process::number::Identity;
use crate::process::{self, Exit, Order, Process};
use crate::syscall::{read_user, write_user};
use crate::thread::{self, Thread};
use crate::timers;

pub const SIGHUP: u8 = 1;
pub const SIGINT: u8 = 2;
pub const SIGQUIT: u8 = 3;
pub const SIGILL: u8 = 4;
pub const SIGTRAP: u8 = 5;
pub const SIGABRT: u8 = 6;
pub const SIGBUS: u8 = 7;
pub const SIGFPE: u8 = 8;
pub const SIGKILL: u8 = 9;
pub const SIGSEGV: u8 = 11;
pub const SIGPIPE: u8 = 13;
pub const SIGALRM: u8 = 14;
pub const SIGCHLD: u8 = 17;
pub const SIGCONT: u8 = 18;
pub const SIGSTOP: u8 = 19;
pub const SIGTSTP: u8 = 20;
pub const SIGTTIN: u8 = 21;
pub const SIGTTOU: u8 = 22;
pub const SIGURG: u8 = 23;
pub const SIGXCPU: u8 = 24;
pub const SIGXFSZ: u8 = 25;
pub const SIGVTALRM: u8 = 26;
pub const SIGPROF: u8 = 27;
pub const SIGWINCH: u8 = 28;
pub const SIGSYS: u8 = 31;
/// The highest signal number (Linux's `_NSIG`).
pub const MAX_SIGNAL: u8 = 64;

/// A signal's bit in a signal set (`sigset_t`): bit 0 is signal 1.
pub fn bit(signal: u8) -> u64 {
    1 << (signal - 1)
}

/// `SIGKILL` and `SIGSTOP` can be neither blocked, ignored nor handled.
pub const UNBLOCKABLE: u64 = 1 << (SIGKILL - 1) | 1 << (SIGSTOP - 1);

/// Special handler values.
pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

/// `sa_flags` bits (`include/uapi/asm-generic/signal-defs.h`, x86's `SA_RESTORER`).
pub mod flags {
    /// No `SIGCHLD` when a child stops or continues.
    pub const SA_NOCLDSTOP: u64 = 1;
    pub const SA_NOCLDWAIT: u64 = 2;
    pub const SA_RESTORER: u64 = 0x0400_0000;
    /// The handler runs on the alternate stack (`sigaltstack`), if there is one.
    pub const SA_ONSTACK: u64 = 0x0800_0000;
    pub const SA_RESTART: u64 = 0x1000_0000;
    pub const SA_NODEFER: u64 = 0x4000_0000;
    pub const SA_RESETHAND: u64 = 0x8000_0000;
}

/// What a process does with one signal (`struct sigaction` as the kernel sees it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Action {
    pub handler: u64,
    pub flags: u64,
    /// Where the handler returns to: code that calls `rt_sigreturn`.
    pub restorer: u64,
    /// Signals blocked while the handler runs (besides the signal itself).
    pub mask: u64,
}

/// What an interrupted syscall left for `restart_syscall` to go on with.
#[derive(Clone, Copy, Debug)]
pub enum RestartBlock {
    /// A relative `nanosleep`/`clock_nanosleep`: sleep until `deadline` (monotonic), and
    /// write the time left to `remaining` (if not 0) if interrupted again.
    Sleep { deadline: u64, remaining: u64 },
    /// A `futex` wait with a time limit: the same again, until the same `deadline`.
    Futex(futex::Wait),
}

/// What the default action does with a signal.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Default {
    Terminate,
    /// Terminate with a core dump in Linux; there are no core dumps here.
    Core,
    Ignore,
    /// Job control: stop the process until `SIGCONT`.
    Stop,
}

fn default_action(signal: u8) -> Default {
    match signal {
        SIGQUIT | SIGILL | SIGTRAP | SIGABRT | SIGBUS | SIGFPE | SIGSEGV | SIGXCPU | SIGXFSZ
        | SIGSYS => Default::Core,
        SIGCHLD | SIGCONT | SIGURG | SIGWINCH => Default::Ignore,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => Default::Stop,
        _ => Default::Terminate,
    }
}

/// Where a signal came from, for the handler (`siginfo_t`).
#[derive(Clone, Copy, Debug)]
pub enum Info {
    /// Sent by a process (`kill`: `SI_USER`, `tkill`: `SI_TKILL`) or by the kernel. With the
    /// sender's real user.
    Sent { code: i32, sender: u32, user: u32 },
    /// A child exited (`SIGCHLD`): its real user, and the CPU time it used in ticks.
    Child {
        code: i32,
        child: u32,
        user: u32,
        status: i32,
        user_time: u64,
        system_time: u64,
    },
    /// A POSIX timer (`timer_create`). `overrun` is known when the signal is delivered.
    Timer { id: i32, overrun: i32, value: u64 },
    /// A CPU exception.
    Fault {
        code: i32,
        address: u64,
        vector: u8,
        error_code: u64,
    },
}

/// `si_code` values.
pub mod code {
    pub const SI_USER: i32 = 0;
    pub const SI_TIMER: i32 = -2;
    pub const SI_TKILL: i32 = -6;
    pub const SI_KERNEL: i32 = 0x80;
    pub const CLD_EXITED: i32 = 1;
    pub const CLD_KILLED: i32 = 2;
    pub const CLD_STOPPED: i32 = 5;
    pub const CLD_CONTINUED: i32 = 6;
    pub const SEGV_MAPERR: i32 = 1;
    pub const SEGV_ACCERR: i32 = 2;
    pub const BUS_ADRERR: i32 = 2;
}

impl Info {
    /// `siginfo_t`: 128 bytes; the number, `errno` and code, then fields by kind.
    fn to_bytes(self, signal: u8) -> [u8; 128] {
        let mut bytes = [0; 128];
        bytes[0..4].copy_from_slice(&i32::from(signal).to_le_bytes());
        let code = match self {
            Self::Sent { code, sender, user } => {
                bytes[16..20].copy_from_slice(&sender.to_le_bytes());
                bytes[20..24].copy_from_slice(&user.to_le_bytes());
                code
            }
            Self::Child {
                code,
                child,
                user,
                status,
                user_time,
                system_time,
            } => {
                bytes[16..20].copy_from_slice(&child.to_le_bytes());
                bytes[20..24].copy_from_slice(&user.to_le_bytes());
                bytes[24..28].copy_from_slice(&status.to_le_bytes());
                bytes[32..40].copy_from_slice(&user_time.to_le_bytes());
                bytes[40..48].copy_from_slice(&system_time.to_le_bytes());
                code
            }
            Self::Timer { id, overrun, value } => {
                bytes[16..20].copy_from_slice(&id.to_le_bytes());
                bytes[20..24].copy_from_slice(&overrun.to_le_bytes());
                bytes[24..32].copy_from_slice(&value.to_le_bytes());
                code::SI_TIMER
            }
            Self::Fault { code, address, .. } => {
                bytes[16..24].copy_from_slice(&address.to_le_bytes());
                code
            }
        };
        bytes[8..12].copy_from_slice(&code.to_le_bytes());
        bytes
    }
}

/// The stack for handlers that ask for it with `SA_ONSTACK` (`sigaltstack`): a program that
/// overflowed its stack can still handle the `SIGSEGV` there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlternateStack {
    pub start: u64,
    /// 0: there is none.
    pub size: u64,
    /// `SS_AUTODISARM`: there is none while a handler runs on it, so the handler may switch
    /// to other code that sets up its own.
    pub disarm: bool,
}

impl AlternateStack {
    /// `ss_flags` (`include/uapi/linux/signal.h`).
    pub const SS_ONSTACK: u32 = 1;
    pub const SS_DISABLE: u32 = 2;
    pub const SS_AUTODISARM: u32 = 1 << 31;

    /// Whether a program with this stack pointer runs on it now. With `SS_AUTODISARM` it
    /// never counts as on it.
    pub fn holds(&self, stack_pointer: u64) -> bool {
        // The stack grows down: its end belongs to it, its start is full.
        !self.disarm && stack_pointer > self.start && stack_pointer - self.start <= self.size
    }

    /// `stack_t`: address, flags, size.
    pub fn to_bytes(self, stack_pointer: u64) -> [u8; 24] {
        let mut flags = match self.size {
            0 => Self::SS_DISABLE,
            _ if self.holds(stack_pointer) => Self::SS_ONSTACK,
            _ => 0,
        };
        if self.disarm {
            flags |= Self::SS_AUTODISARM;
        }
        let mut bytes = [0; 24];
        bytes[..8].copy_from_slice(&self.start.to_le_bytes());
        bytes[8..12].copy_from_slice(&flags.to_le_bytes());
        bytes[16..].copy_from_slice(&self.size.to_le_bytes());
        bytes
    }

    pub fn from_bytes(bytes: &[u8; 24]) -> Result<Self, Errno> {
        /// The least Linux takes on a CPU without AVX-512 (`MINSIGSTKSZ`).
        const SMALLEST: u64 = 2048;
        let word = |at: usize| u64::from_le_bytes(bytes[at..][..8].try_into().expect("8 bytes"));
        let flags = word(8) as u32;
        let disarm = flags & Self::SS_AUTODISARM != 0;
        match flags & !Self::SS_AUTODISARM {
            Self::SS_DISABLE => Ok(Self {
                start: 0,
                size: 0,
                disarm,
            }),
            // `SS_ONSTACK` was always accepted here, and means nothing.
            0 | Self::SS_ONSTACK if word(16) < SMALLEST => Err(ENOMEM),
            0 | Self::SS_ONSTACK => Ok(Self {
                start: word(0),
                size: word(16),
                disarm,
            }),
            _ => Err(EINVAL),
        }
    }
}

/// Signals that were sent and wait to be delivered, at most one of each kind.
struct Pending {
    /// Bit `n - 1` for signal `n`.
    set: u64,
    /// Where each came from. On the heap: kernel stacks are small.
    info: Box<[Option<Info>]>,
}

impl Pending {
    fn new() -> Self {
        Self {
            set: 0,
            info: vec![None; usize::from(MAX_SIGNAL)].into_boxed_slice(),
        }
    }

    fn add(&mut self, signal: u8, info: Info) -> Sent {
        if self.set & bit(signal) != 0 {
            return Sent::AlreadyPending;
        }
        self.set |= bit(signal);
        self.info[usize::from(signal - 1)] = Some(info);
        Sent::Pending
    }

    fn discard(&mut self, signal: u8) {
        self.set &= !bit(signal);
        self.info[usize::from(signal - 1)] = None;
    }

    /// Takes the one with the lowest number that is not in `blocked`.
    fn take(&mut self, blocked: u64) -> Option<(u8, Info)> {
        let deliverable = self.set & !blocked;
        if deliverable == 0 {
            return None;
        }
        let signal = deliverable.trailing_zeros() as u8 + 1;
        let info = self.info[usize::from(signal - 1)].take();
        self.set &= !bit(signal);
        Some((signal, info.unwrap_or(from_kernel())))
    }
}

/// What the threads of a process share.
pub struct Signals {
    /// By signal number minus 1.
    actions: Box<[Action]>,
    /// Those sent to the process: any thread may take them.
    pending: Pending,
    /// A thread has taken a stop signal, and `SIGCONT` was not sent since: see
    /// [`may_still_stop`].
    stop_taken: bool,
}

impl Signals {
    pub fn new() -> Self {
        Self {
            actions: vec![Action::default(); usize::from(MAX_SIGNAL)].into_boxed_slice(),
            pending: Pending::new(),
            stop_taken: false,
        }
    }

    /// The state of a `fork` child: the same actions, nothing pending.
    pub fn for_child(&self) -> Self {
        Self {
            actions: self.actions.clone(),
            ..Self::new()
        }
    }

    /// `execve`: handlers belong to the old program, so they go back to the default;
    /// ignored signals stay ignored. Pending signals stay.
    pub fn reset_handlers(&mut self) {
        for action in self.actions.iter_mut() {
            let ignored = action.handler == SIG_IGN;
            *action = Action::default();
            if ignored {
                action.handler = SIG_IGN;
            }
        }
    }

    pub fn action(&self, signal: u8) -> Action {
        self.actions[usize::from(signal - 1)]
    }

    /// For `/proc/<pid>/status`: ignored signals (`SIG_IGN`) and caught ones (with a handler).
    fn ignored_and_caught(&self) -> (u64, u64) {
        let (mut ignored, mut caught) = (0, 0);
        for (index, action) in self.actions.iter().enumerate() {
            match action.handler {
                SIG_DFL => {}
                SIG_IGN => ignored |= 1 << index,
                _ => caught |= 1 << index,
            }
        }
        (ignored, caught)
    }

    /// Whether the action for `signal` is to ignore it.
    fn ignores(&self, signal: u8) -> bool {
        match self.action(signal).handler {
            SIG_IGN => true,
            SIG_DFL => default_action(signal) == Default::Ignore,
            _ => false,
        }
    }

    /// Whether a child's exit should leave no zombie: `SIGCHLD` ignored explicitly, or
    /// `SA_NOCLDWAIT` (`man 2 wait`, "NOTES").
    pub fn reaps_children(&self) -> bool {
        let action = self.action(SIGCHLD);
        action.handler == SIG_IGN || action.flags & flags::SA_NOCLDWAIT != 0
    }
}

/// What each thread has for itself.
pub struct ThreadSignals {
    /// Signals that wait while blocked.
    pub blocked: u64,
    /// Those it waits for in `rt_sigtimedwait`: they wake it even if they are blocked.
    awaited: u64,
    /// Those sent to this thread.
    pending: Pending,
    /// The syscall that just returned a restart code (`ERESTARTSYS`…), by number; set by the
    /// syscall dispatcher, taken by `on_return` before going back to the program.
    pub restart: Option<u64>,
    /// How `restart_syscall` goes on with a syscall that returned `ERESTART_RESTARTBLOCK`
    /// (Linux's `restart_block`).
    pub restart_block: Option<RestartBlock>,
    /// The mask to restore after a handler started by a syscall with a temporary mask
    /// ([`Self::set_temporary_mask`]).
    saved_mask: Option<u64>,
    pub alternate_stack: AlternateStack,
}

impl ThreadSignals {
    pub fn new() -> Self {
        Self {
            blocked: 0,
            awaited: 0,
            pending: Pending::new(),
            restart: None,
            restart_block: None,
            saved_mask: None,
            alternate_stack: AlternateStack::default(),
        }
    }

    /// For the only thread of a `fork` child: the same mask and stack, nothing pending.
    pub fn for_child(&self) -> Self {
        Self {
            blocked: self.blocked,
            alternate_stack: self.alternate_stack,
            ..Self::new()
        }
    }

    /// Another mask while a syscall waits (`rt_sigsuspend`, `ppoll`). The old one comes back
    /// after the handler of the signal that ends the wait, as the handler runs with this one.
    pub fn set_temporary_mask(&mut self, mask: u64) {
        self.saved_mask = Some(self.blocked);
        self.blocked = mask & !UNBLOCKABLE;
    }

    /// The old one back, if there is one.
    pub fn restore_mask(&mut self) {
        if let Some(mask) = self.saved_mask.take() {
            self.blocked = mask;
        }
    }
}

/// Sets the action of a process for `signal`; returns the old one. A pending signal that is
/// now ignored is dropped (as in Linux).
pub fn set_action(process: &Process, signal: u8, action: Action) -> Action {
    process.with_threads(|threads| {
        let mut signals = process.signals.lock();
        let slot = &mut signals.actions[usize::from(signal - 1)];
        let old = core::mem::replace(slot, action);
        if signals.ignores(signal) {
            discard(&mut signals, threads, &[signal]);
        }
        old
    })
}

/// Drops pending signals of a process, wherever they wait.
fn discard(signals: &mut Signals, threads: &[Arc<Thread>], which: &[u8]) {
    for &signal in which {
        signals.pending.discard(signal);
        for thread in threads {
            thread.signals.lock().pending.discard(signal);
        }
    }
}

/// The signals that wait for a thread because it blocks them (`rt_sigpending`).
pub fn pending_blocked(process: &Process, thread: &Thread) -> u64 {
    let signals = process.signals.lock();
    let own = thread.signals.lock();
    (signals.pending.set | own.pending.set) & own.blocked
}

/// For `/proc`: signals as bit masks (bit `n - 1` for signal `n`).
pub struct Masks {
    /// Pending for the thread, and for the process.
    pub pending: u64,
    pub shared_pending: u64,
    pub blocked: u64,
    /// `SIG_IGN`, and with a handler.
    pub ignored: u64,
    pub caught: u64,
}

pub fn masks(process: &Process, thread: &Thread) -> Masks {
    let signals = process.signals.lock();
    let own = thread.signals.lock();
    let (ignored, caught) = signals.ignored_and_caught();
    Masks {
        pending: own.pending.set,
        shared_pending: signals.pending.set,
        blocked: own.blocked,
        ignored,
        caught,
    }
}

/// Whether a thread blocks `signal`, or its process ignores it: then a terminal does not stop
/// a background process with it (Linux's `is_ignored` in `tty_check_change`).
pub fn blocks_or_ignores(process: &Process, thread: &Thread, signal: u8) -> bool {
    let blocks = thread.signals.lock().blocked & bit(signal) != 0;
    blocks || process.signals.lock().action(signal).handler == SIG_IGN
}

/// A stop signal acts in two steps: a thread takes it, and then orders the process to stop. If
/// `SIGCONT` is sent in between, the process must not stop any more, as nobody would continue it.
pub fn may_still_stop(process: &Process) -> bool {
    process.signals.lock().stop_taken
}

/// Wakes the other threads of a process if signals for the process are waiting that they can
/// take. For when `thread` has blocked some, or ends: it may have been chosen to take one of them
/// (Linux's `retarget_shared_pending`).
pub fn pass_on(process: &Process, thread: &Thread) {
    let waiting = process.signals.lock().pending.set;
    if waiting == 0 {
        return;
    }
    process.for_each_thread(|other| {
        let takes = waiting & !other.signals.lock().blocked != 0;
        if takes && !core::ptr::eq(Arc::as_ptr(other), thread) {
            other.wake();
        }
    });
}

/// What became of a signal that was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    Pending,
    /// One was pending before, which counts for both.
    AlreadyPending,
    /// The process ignores it, or has ended.
    Dropped,
}

/// Sends `signal` to `process`: to whichever of its threads does not block it. A signal it
/// ignores is dropped at once (unless blocked: the action may change before it is unblocked); a
/// signal already pending is not queued twice. Init never gets signals it has no handler for, so
/// it cannot be killed by mistake (as in Linux).
pub fn send(process: &Process, signal: u8, info: Info) -> Sent {
    post(process, None, signal, info)
}

/// Sends `signal` to one thread of `process`, in the same way.
pub fn send_to_thread(process: &Process, thread: &Thread, signal: u8, info: Info) -> Sent {
    post(process, Some(thread), signal, info)
}

fn post(process: &Process, only: Option<&Thread>, signal: u8, info: Info) -> Sent {
    if process.exit().is_some() {
        return Sent::Dropped;
    }
    if signal == SIGKILL && !process::is_init(process) {
        // No thread has to take it: it ends all of them, whatever they do.
        process.end(Exit::Signal(SIGKILL));
        return Sent::Pending;
    }
    let blocks = |thread: &Thread| thread.signals.lock().blocked & bit(signal) != 0;
    let takes = |thread: &Thread| {
        let own = thread.signals.lock();
        let wanted = !own.blocked | own.awaited;
        wanted & bit(signal) != 0 && !thread.ended.load(Ordering::Relaxed)
    };
    let (sent, receiver) = process.with_threads(|threads| {
        let mut signals = process.signals.lock();
        // Job control happens when the signal is sent, even if it is blocked or ignored.
        if signal == SIGCONT {
            let stops = [SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU];
            discard(&mut signals, threads, &stops);
            signals.stop_taken = false;
        } else if is_stop(signal) {
            discard(&mut signals, threads, &[SIGCONT]);
        }
        let default = signals.action(signal).handler == SIG_DFL;
        let unwanted = signals.ignores(signal) || default && process::is_init(process);
        // For a signal to the process, the mask of the main thread counts here.
        let sent = if unwanted && !blocks(only.unwrap_or(&threads[0])) {
            Sent::Dropped
        } else {
            match only {
                Some(thread) => thread.signals.lock().pending.add(signal, info),
                None => signals.pending.add(signal, info),
            }
        };
        let receiver = match only {
            _ if sent == Sent::Dropped => None,
            Some(thread) => takes(thread).then(|| thread.task()),
            // Nobody now: it waits until a thread unblocks it.
            None => threads
                .iter()
                .find(|thread| takes(thread))
                .map(|thread| thread.task()),
        };
        (sent, receiver.flatten())
    });
    // Only now, with `SIGCONT` already pending: the process may run on another CPU at once and
    // must find it there, or it could even exit before its handler ran (Linux does both under
    // one lock).
    if signal == SIGCONT {
        process.resume();
    }
    // A blocked task gives up its wait (see `interrupted`); a running one sees the signal
    // when it next returns to user mode, at the latest after one timer tick.
    if let Some(task) = receiver {
        crate::sched::wake(&task);
    }
    sent
}

fn is_stop(signal: u8) -> bool {
    matches!(signal, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU)
}

/// Sends `signal` to every process in `group`; whether there was one. Those who have kept the group
/// for a while send nothing to another one that has its number now.
pub fn send_to_group(group: Identity, signal: u8, info: Info) -> bool {
    let members = process::matching(|target| target.group_identity() == group);
    for member in &members {
        send(member, signal, info);
    }
    !members.is_empty()
}

/// A signal the kernel sends on its own account (a terminal's `SIGINT`, a hangup).
pub fn from_kernel() -> Info {
    Info::Sent {
        code: code::SI_KERNEL,
        sender: 0,
        user: 0,
    }
}

/// The information of a signal that `process`, the running one, causes itself or sends with
/// `kill`.
pub fn from_user(process: &Process) -> Info {
    Info::Sent {
        code: code::SI_USER,
        sender: process.id,
        user: thread::credentials().user,
    }
}

/// Sends the running thread a signal it cannot go on without (a CPU exception): if it is
/// blocked or ignored, the default action applies, which ends the process. Delivered by
/// `on_return`.
pub fn force(process: &Process, thread: &Thread, signal: u8, info: Info) {
    let mut signals = process.signals.lock();
    let mut own = thread.signals.lock();
    let action = &mut signals.actions[usize::from(signal - 1)];
    if own.blocked & bit(signal) != 0 || action.handler == SIG_IGN {
        action.handler = SIG_DFL;
        own.blocked &= !bit(signal);
    }
    // In place of one that is pending already: this one tells what went wrong.
    own.pending.discard(signal);
    own.pending.add(signal, info);
}

/// Whether the running thread has a signal to deliver, or is to end or to stop: then a blocking
/// syscall gives up its wait.
pub fn interrupted() -> bool {
    let (Some(process), Some(thread)) = (process::current(), thread::current()) else {
        return false;
    };
    if process.order(&thread) != Order::None {
        return true;
    }
    let signals = process.signals.lock();
    let own = thread.signals.lock();
    (signals.pending.set | own.pending.set) & !own.blocked != 0
}

/// Takes a signal of `which` that is pending for the running thread, whether it is blocked or
/// not, with what to tell the program about it. Until [`stop_awaiting`], one that is sent wakes
/// the thread.
pub fn await_one(process: &Process, thread: &Thread, which: u64) -> Option<(u8, [u8; 128])> {
    let (signal, info) = {
        let mut signals = process.signals.lock();
        let mut own = thread.signals.lock();
        own.awaited = which;
        own.pending
            .take(!which)
            .or_else(|| signals.pending.take(!which))?
    };
    Some((signal, info_for_program(process, info).to_bytes(signal)))
}

pub fn stop_awaiting(process: &Process, thread: &Thread) {
    thread.signals.lock().awaited = 0;
    // One that came just now may have been meant for this thread.
    pass_on(process, thread);
}

/// Fills in what is only known at the moment a signal is delivered.
fn info_for_program(process: &Process, mut info: Info) -> Info {
    if let Info::Timer { id, overrun, .. } = &mut info {
        *overrun = timers::delivered(process, *id);
    }
    info
}

/// Takes the next signal for the running thread, with what to do about it: first those sent to
/// it alone, then those for the process.
fn take_next(process: &Process, thread: &Thread) -> Option<(u8, Info, Action)> {
    let mut signals = process.signals.lock();
    let mut own = thread.signals.lock();
    let blocked = own.blocked;
    let (signal, info) = own
        .pending
        .take(blocked)
        .or_else(|| signals.pending.take(blocked))?;
    signals.stop_taken |= is_stop(signal);
    Some((signal, info, signals.action(signal)))
}

/// The signal for a CPU exception in user mode, as Linux chooses it, with its `si_code`. For a
/// page fault, `reason` says why the access was refused: the CPU only knows whether there was
/// a page, which may just not have been touched yet.
pub fn for_fault(fault: &UserFault, reason: FaultError) -> (u8, Info) {
    /// Page fault error code bit 0: the page was present (a protection fault).
    const PRESENT: u64 = 1;
    let signal = match fault.vector {
        0 | 16 | 19 => SIGFPE, // divide error, x87 and SIMD floating point
        // A page of a mapped file that is past its end, or could not be read.
        _ if reason == FaultError::Bus => SIGBUS,
        1 | 3 => SIGTRAP, // debug, breakpoint
        6 => SIGILL,      // invalid opcode
        17 => SIGBUS,     // alignment check
        _ => SIGSEGV,     // page fault, general protection and the rest
    };
    let (code, address) = match (fault.address, reason) {
        (Some(address), FaultError::Bus) => (code::BUS_ADRERR, address),
        (Some(address), FaultError::NoAccess) => (code::SEGV_ACCERR, address),
        (Some(address), _) => (code::SEGV_MAPERR, address),
        // A general protection fault has no address; Linux reports it from the kernel.
        (None, _) => (code::SI_KERNEL, 0),
    };
    let mut error_code = fault.error_code;
    if address >= USER_END {
        // As Linux: a program must not learn which kernel addresses are mapped.
        error_code |= PRESENT;
    }
    let info = Info::Fault {
        code,
        address,
        vector: fault.vector,
        error_code,
    };
    (signal, info)
}

/// Called before every return to user mode: carries out what the threads of the process were
/// ordered to do (`process/threads.rs`), finishes an interrupted syscall (run it again, or
/// `EINTR`) and delivers the pending signals that are not blocked.
pub fn on_return(context: &mut UserContext) {
    let (Some(process), Some(thread)) = (process::current(), thread::current()) else {
        return;
    };
    if !deliver(context, &process, &thread) {
        // What the parent hears was said with the order.
        process::leave(process, thread, Exit::Status(0));
    }
}

/// Does the work of [`on_return`]; `false` if the thread is to end.
fn deliver(context: &mut UserContext, process: &Arc<Process>, thread: &Thread) -> bool {
    let mut restart = thread.signals.lock().restart.take();
    loop {
        match process.order(thread) {
            Order::None => {}
            Order::End => return false,
            Order::Stop => {
                process.stop_here(thread);
                continue;
            }
        }
        let Some((signal, info, action)) = take_next(process, thread) else {
            break;
        };
        let info = info_for_program(process, info);
        match action.handler {
            SIG_IGN => continue,
            SIG_DFL => match default_action(signal) {
                Default::Ignore => continue,
                Default::Stop => {
                    // Stopping a group nobody outside it can continue would leave it stuck,
                    // so only `SIGSTOP` stops an orphaned group (POSIX).
                    let group = process.group();
                    if signal == SIGSTOP || !process::is_orphaned_group(group, None) {
                        process.stop(thread, signal);
                    }
                    continue;
                }
                Default::Terminate | Default::Core => {
                    process.end(Exit::Signal(signal));
                    return false;
                }
            },
            _ => {}
        }
        if let Some(number) = restart.take() {
            finish_syscall(context, number, Some(action.flags));
        }
        let (mask, stack) = {
            let own = thread.signals.lock();
            let mask = own.saved_mask.unwrap_or(own.blocked);
            (mask, own.alternate_stack)
        };
        if setup_frame(context, signal, info, &action, mask, stack).is_err() {
            // No room for the frame (or no restorer): the program cannot go on.
            process.end(Exit::Signal(SIGSEGV));
            return false;
        }
        if action.flags & flags::SA_RESETHAND != 0 {
            process.signals.lock().actions[usize::from(signal - 1)] = Action::default();
        }
        let mut own = thread.signals.lock();
        own.saved_mask = None;
        // A handler ran: the interrupted syscall failed with `EINTR`, nothing to go on with.
        own.restart_block = None;
        if stack.disarm {
            own.alternate_stack = AlternateStack::default();
        }
        own.blocked |= action.mask;
        if action.flags & flags::SA_NODEFER == 0 {
            own.blocked |= bit(signal);
        }
        own.blocked &= !UNBLOCKABLE;
        drop(own);
        pass_on(process, thread);
    }
    // No handler ran: an interrupted syscall simply runs again, and the temporary mask of
    // `rt_sigsuspend` goes away.
    if let Some(number) = restart {
        finish_syscall(context, number, None);
    }
    thread.signals.lock().restore_mask();
    true
}

/// Turns the restart code in RAX of syscall `number` into what the program sees: `EINTR`,
/// or the same syscall again (RAX back to the number, RIP back over the 2-byte `syscall`).
/// `handler_flags` is `None` when no handler runs.
fn finish_syscall(context: &mut UserContext, number: u64, handler_flags: Option<u64>) {
    let code = -(context.registers().rax as i64);
    /// `restart_syscall`, which continues from the restart block.
    const RESTART_SYSCALL: u64 = 219;
    let fail = match (code, handler_flags) {
        (ERESTARTNOINTR, _) | (_, None) => false,
        (ERESTARTSYS, Some(flags)) => flags & flags::SA_RESTART == 0,
        (ERESTARTNOHAND | ERESTART_RESTARTBLOCK, Some(_)) => true,
        _ => return,
    };
    if fail {
        context.set_result((-EINTR) as u64);
    } else {
        let number = if code == ERESTART_RESTARTBLOCK {
            RESTART_SYSCALL
        } else {
            number
        };
        context.set_result(number);
        context.set_instruction_pointer(context.instruction_pointer() - 2);
    }
}

/// The layout of `struct rt_sigframe`: the return address (to `sa_restorer`), then
/// `struct ucontext` (`uc_flags`, `uc_link`, `uc_stack`, `uc_mcontext`, `uc_sigmask`), then
/// `siginfo_t`. The x87/SSE state goes separately, above it.
mod frame {
    pub const UCONTEXT: u64 = 8;
    /// In the `ucontext`: `uc_stack`, `uc_mcontext` and `uc_sigmask`.
    pub const STACK: usize = 16;
    pub const MCONTEXT: usize = 40;
    pub const SIGMASK: usize = 296;
    pub const UCONTEXT_SIZE: usize = 304;
    pub const INFO: u64 = UCONTEXT + UCONTEXT_SIZE as u64;
    pub const SIZE: u64 = INFO + 128;
    /// In `uc_mcontext` (`struct sigcontext`): the 18 registers, the selectors, then these.
    pub const ERROR_CODE: usize = 152;
    pub const TRAP_NUMBER: usize = 160;
    pub const OLD_MASK: usize = 168;
    pub const FAULT_ADDRESS: usize = 176;
    pub const FPU_STATE: usize = 184;
    /// Bytes below the stack pointer the program may use without moving it (the System V
    /// "red zone"); the frame goes below them.
    pub const RED_ZONE: u64 = 128;
    pub const FPU_SIZE: u64 = 512;
}

/// The least room a handler's stack needs for the frame alone (`AT_MINSIGSTKSZ`), with the
/// most that the alignment takes.
pub const SMALLEST_STACK: u64 = (frame::FPU_SIZE + 63 + frame::SIZE + 15 + 8).next_multiple_of(16);

/// The order of the registers in `struct sigcontext`.
fn register_list(registers: &mut Registers) -> [&mut u64; 18] {
    let r = registers;
    [
        &mut r.r8,
        &mut r.r9,
        &mut r.r10,
        &mut r.r11,
        &mut r.r12,
        &mut r.r13,
        &mut r.r14,
        &mut r.r15,
        &mut r.rdi,
        &mut r.rsi,
        &mut r.rbp,
        &mut r.rbx,
        &mut r.rdx,
        &mut r.rax,
        &mut r.rcx,
        &mut r.rsp,
        &mut r.rip,
        &mut r.rflags,
    ]
}

/// Writes the signal frame below the program's stack pointer, or on the alternate stack
/// `stack` if there is one and the action wants it, and makes the program continue
/// in the handler: `handler(signal, &info, &ucontext)`, returning to `sa_restorer`.
fn setup_frame(
    context: &mut UserContext,
    signal: u8,
    info: Info,
    action: &Action,
    mask: u64,
    stack: AlternateStack,
) -> Result<(), Errno> {
    // x86-64 programs must give a restorer (the C library always does).
    if action.flags & flags::SA_RESTORER == 0 {
        return Err(EFAULT);
    }
    let mut registers = context.registers();
    let below = |address: u64, size: u64| address.checked_sub(size).ok_or(EFAULT);
    // A handler that interrupts another one there goes on below it.
    let on_alternate = stack.holds(registers.rsp);
    let switch = action.flags & flags::SA_ONSTACK != 0 && stack.size != 0 && !on_alternate;
    let top = match switch {
        true => stack.start.saturating_add(stack.size),
        false => below(registers.rsp, frame::RED_ZONE)?,
    };
    // As Linux's `get_sigframe`: the FPU state 64-byte aligned, the frame so that the
    // stack pointer is 16-byte aligned plus 8, as right after a `call`.
    let fpu_address = below(top, frame::FPU_SIZE)? & !63;
    let frame_address = below(below(fpu_address, frame::SIZE)? & !15, 8)?;
    if (on_alternate || switch) && frame_address < stack.start {
        // It is full. What lies below it is not a stack, and must not be overwritten.
        return Err(EFAULT);
    }

    let mut bytes = [0; frame::SIZE as usize];
    bytes[..8].copy_from_slice(&action.restorer.to_le_bytes());
    let ucontext = &mut bytes[frame::UCONTEXT as usize..frame::INFO as usize];
    ucontext[frame::STACK..][..24].copy_from_slice(&stack.to_bytes(registers.rsp));
    let mcontext = &mut ucontext[frame::MCONTEXT..frame::SIGMASK];
    for (index, value) in register_list(&mut registers).into_iter().enumerate() {
        mcontext[index * 8..][..8].copy_from_slice(&value.to_le_bytes());
    }
    if let Info::Fault {
        address,
        vector,
        error_code,
        ..
    } = info
    {
        mcontext[frame::ERROR_CODE..][..8].copy_from_slice(&error_code.to_le_bytes());
        mcontext[frame::TRAP_NUMBER..][..8].copy_from_slice(&u64::from(vector).to_le_bytes());
        mcontext[frame::FAULT_ADDRESS..][..8].copy_from_slice(&address.to_le_bytes());
    }
    mcontext[frame::OLD_MASK..][..8].copy_from_slice(&mask.to_le_bytes());
    mcontext[frame::FPU_STATE..][..8].copy_from_slice(&fpu_address.to_le_bytes());
    ucontext[frame::SIGMASK..][..8].copy_from_slice(&mask.to_le_bytes());
    bytes[frame::INFO as usize..].copy_from_slice(&info.to_bytes(signal));

    write_user(fpu_address, &task::fpu_state())?;
    write_user(frame_address, &bytes)?;

    /// Cleared for the handler, as in Linux: single-stepping (TF) and the direction (DF).
    const TRAP_AND_DIRECTION: u64 = 1 << 8 | 1 << 10;
    context.set_registers(&Registers {
        rip: action.handler,
        rsp: frame_address,
        rdi: u64::from(signal),
        rsi: frame_address + frame::INFO,
        rdx: frame_address + frame::UCONTEXT,
        rax: 0,
        rflags: registers.rflags & !TRAP_AND_DIRECTION,
        ..registers
    });
    // The handler starts with a clean x87/SSE state; the program's is in the frame.
    task::reset_fpu();
    Ok(())
}

/// `rt_sigreturn()`: back from a handler. The handler's `ret` popped the return address, so
/// the stack pointer is at the `ucontext`. Every register comes back from it (the program
/// may have changed them; `set_registers` keeps that harmless), and so do the x87/SSE state
/// and the signal mask. The result is the restored RAX.
pub fn sigreturn(
    process: &Process,
    thread: &Thread,
    context: &mut UserContext,
) -> Result<u64, Errno> {
    let mut ucontext = [0; frame::UCONTEXT_SIZE];
    if read_user(&mut ucontext, context.stack_pointer()).is_err() {
        return Err(bad_frame(process, thread));
    }
    let word = |offset: usize| u64::from_le_bytes(ucontext[offset..][..8].try_into().unwrap());
    let mut registers = Registers::default();
    for (index, value) in register_list(&mut registers).into_iter().enumerate() {
        *value = word(frame::MCONTEXT + index * 8);
    }
    let fpu_address = word(frame::MCONTEXT + frame::FPU_STATE);
    if fpu_address == 0 {
        task::reset_fpu();
    } else {
        let mut fpu = [0; frame::FPU_SIZE as usize];
        if read_user(&mut fpu, fpu_address).is_err() {
            return Err(bad_frame(process, thread));
        }
        task::set_fpu_state(&fpu);
    }
    context.set_registers(&registers);
    let stack = ucontext[frame::STACK..][..24].try_into().expect("24 bytes");
    let mut own = thread.signals.lock();
    own.blocked = word(frame::SIGMASK) & !UNBLOCKABLE;
    // As if with `sigaltstack`, whose errors do not matter here: back on that stack, it cannot
    // be changed, and need not be.
    if !own.alternate_stack.holds(registers.rsp)
        && let Ok(stack) = AlternateStack::from_bytes(stack)
    {
        own.alternate_stack = stack;
    }
    drop(own);
    pass_on(process, thread);
    Ok(registers.rax)
}

/// A signal frame the program broke: `SIGSEGV`, as in Linux.
fn bad_frame(process: &Process, thread: &Thread) -> Errno {
    force(process, thread, SIGSEGV, from_kernel());
    EFAULT
}

/// The `SIGCHLD` information for a child that stopped (`signal`) or continued (`None`).
pub fn child_stopped(child: &Process, signal: Option<u8>) -> Info {
    let (code, status) = match signal {
        Some(signal) => (code::CLD_STOPPED, i32::from(signal)),
        None => (code::CLD_CONTINUED, i32::from(SIGCONT)),
    };
    child_changed(child, code, status)
}

/// The `si_code` of a `SIGCHLD` and the status for a child that ended with `exit`.
pub fn child_info(child: &Process, exit: Exit) -> Info {
    let (code, status) = match exit {
        Exit::Status(status) => (code::CLD_EXITED, i32::from(status)),
        Exit::Signal(signal) => (code::CLD_KILLED, i32::from(signal)),
    };
    child_changed(child, code, status)
}

fn child_changed(child: &Process, code: i32, status: i32) -> Info {
    let time = child.cpu_time();
    Info::Child {
        code,
        child: child.id,
        user: child.credentials().user,
        status,
        user_time: crate::time::user_ticks(time.user),
        system_time: crate::time::user_ticks(time.system),
    }
}
