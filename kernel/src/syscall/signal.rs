// SPDX-License-Identifier: GPL-2.0-only

//! Signal syscalls: actions, the mask, sending, waiting and returning from a handler. The
//! signals themselves are in `crate::signal`.

use alloc::sync::Arc;

use ochra_frame::user_mode::UserContext;

use super::files::open_file;
use super::system::read_timespec;
use super::{SyscallResult, current, current_thread, read_user, write_user};
use crate::errno::{EAGAIN, EBADF, EINTR, EINVAL, EPERM, ERESTARTNOHAND, ESRCH, Errno};
use crate::fs::synthetic;
use crate::process::{self, Process};
use crate::sched::{self, UserThread, WaitQueue};
use crate::signal::{
    self, Action, AlternateStack, Info, MAX_SIGNAL, SIGCONT, SIGKILL, SIGSTOP, UNBLOCKABLE, code,
};
use crate::time;
use crate::vfs::Credentials;

/// The size of the kernel's signal set: 64 bits. The C library passes it to every call.
const SET_SIZE: u64 = 8;

/// A signal number from a syscall: 1 to 64.
fn signal_number(value: u64) -> Result<u8, Errno> {
    u8::try_from(value)
        .ok()
        .filter(|signal| (1..=MAX_SIGNAL).contains(signal))
        .ok_or(EINVAL)
}

fn read_word(address: u64) -> Result<u64, Errno> {
    let mut bytes = [0; 8];
    read_user(&mut bytes, address)?;
    Ok(u64::from_le_bytes(bytes))
}

/// `rt_sigaction(signum, act, oldact, sigsetsize)`. The kernel's `struct sigaction` on
/// x86-64: handler, flags, restorer, mask (four 8-byte words).
pub fn rt_sigaction(number: u64, new: u64, old: u64, set_size: u64) -> SyscallResult {
    if set_size != SET_SIZE {
        return Err(EINVAL);
    }
    let signal = signal_number(number)?;
    let new_action = if new == 0 {
        None
    } else {
        if signal == SIGKILL || signal == SIGSTOP {
            return Err(EINVAL);
        }
        let mut bytes = [0; 32];
        read_user(&mut bytes, new)?;
        let word = |index: usize| u64::from_le_bytes(bytes[index * 8..][..8].try_into().unwrap());
        Some(Action {
            handler: word(0),
            flags: word(1),
            restorer: word(2),
            mask: word(3) & !UNBLOCKABLE,
        })
    };
    let process = current()?;
    let previous = match new_action {
        Some(action) => signal::set_action(&process, signal, action),
        None => process.signals.lock().action(signal),
    };
    if old != 0 {
        let mut bytes = [0; 32];
        let words = [
            previous.handler,
            previous.flags,
            previous.restorer,
            previous.mask,
        ];
        for (index, word) in words.iter().enumerate() {
            bytes[index * 8..][..8].copy_from_slice(&word.to_le_bytes());
        }
        write_user(old, &bytes)?;
    }
    Ok(0)
}

/// `rt_sigprocmask(how, set, oldset, sigsetsize)`.
pub fn rt_sigprocmask(how: u64, set: u64, old: u64, set_size: u64) -> SyscallResult {
    const SIG_BLOCK: u64 = 0;
    const SIG_UNBLOCK: u64 = 1;
    const SIG_SETMASK: u64 = 2;
    if set_size != SET_SIZE {
        return Err(EINVAL);
    }
    let new = if set == 0 {
        None
    } else {
        if how > SIG_SETMASK {
            return Err(EINVAL);
        }
        Some(read_word(set)?)
    };
    let thread = current_thread()?;
    let previous = {
        let mut signals = thread.signals.lock();
        let previous = signals.blocked;
        if let Some(new) = new {
            let blocked = match how {
                SIG_BLOCK => previous | new,
                SIG_UNBLOCK => previous & !new,
                _ => new,
            };
            signals.blocked = blocked & !UNBLOCKABLE;
        }
        previous
    };
    if old != 0 {
        write_user(old, &previous.to_le_bytes())?;
    }
    if new.is_some() {
        signal::pass_on(&*current()?, &thread);
    }
    // A signal unblocked here is delivered on the way back (`signal::on_return`).
    Ok(0)
}

/// `sigaltstack(ss, old_ss)`: the stack for handlers with `SA_ONSTACK`. It cannot change while
/// one of them runs on it.
pub fn sigaltstack(context: &UserContext, new: u64, old: u64) -> SyscallResult {
    let stack_pointer = context.stack_pointer();
    let new = match new {
        0 => None,
        address => {
            let mut bytes = [0; 24];
            read_user(&mut bytes, address)?;
            Some(bytes)
        }
    };
    let thread = current_thread()?;
    let previous = {
        let mut signals = thread.signals.lock();
        let previous = signals.alternate_stack;
        if let Some(new) = new {
            if previous.holds(stack_pointer) {
                return Err(EPERM);
            }
            signals.alternate_stack = AlternateStack::from_bytes(&new)?;
        }
        previous
    };
    if old != 0 {
        write_user(old, &previous.to_bytes(stack_pointer))?;
    }
    Ok(0)
}

/// `rt_sigpending(set, sigsetsize)`: the signals that wait because they are blocked.
pub fn rt_sigpending(set: u64, set_size: u64) -> SyscallResult {
    if set_size > SET_SIZE {
        return Err(EINVAL);
    }
    let pending = signal::pending_blocked(&*current()?, &*current_thread()?);
    write_user(set, &pending.to_le_bytes()[..set_size as usize])?;
    Ok(0)
}

/// Nobody wakes this queue: a task waiting on it waits for a signal (which wakes the task
/// itself, see `signal::send`).
static NOTHING: WaitQueue = WaitQueue::new();

/// Blocks until a signal is to be delivered.
fn wait_for_signal() {
    let _interrupted = NOTHING.wait_interruptible(|| None::<()>);
}

/// `pause()`: waits for a signal that runs a handler (or ends the process). Returns
/// `EINTR` after the handler; a signal without a handler makes it wait again.
pub fn pause() -> SyscallResult {
    wait_for_signal();
    Err(ERESTARTNOHAND)
}

/// `rt_sigsuspend(mask, sigsetsize)`: `pause` with `mask` as the signal mask meanwhile. The
/// old mask comes back after the handler (it is the one saved in the signal frame).
pub fn rt_sigsuspend(mask: u64, set_size: u64) -> SyscallResult {
    if set_size != SET_SIZE {
        return Err(EINVAL);
    }
    let mask = read_word(mask)?;
    let (process, thread) = (current()?, current_thread()?);
    thread.signals.lock().set_temporary_mask(mask);
    signal::pass_on(&process, &thread);
    wait_for_signal();
    Err(ERESTARTNOHAND)
}

/// `rt_sigtimedwait(set, info, timeout, sigsetsize)`: takes a signal of `set` as soon as there is
/// one, instead of having a handler called. The program blocks them first, or another thread or
/// a handler could get them. Returns the signal; `EAGAIN` when the time is up.
pub fn rt_sigtimedwait(set: u64, info: u64, timeout: u64, set_size: u64) -> SyscallResult {
    if set_size != SET_SIZE {
        return Err(EINVAL);
    }
    let which = read_word(set)? & !UNBLOCKABLE;
    let deadline = match timeout {
        0 => None,
        address => Some(time::monotonic().saturating_add(read_timespec(address)?)),
    };
    let (process, thread) = (current()?, current_thread()?);
    let queues = [time::ticks_queue()];
    // Only for those who look at the clock; a signal wakes the task itself.
    let queues = &queues[..deadline.iter().len()];
    let result = sched::wait_any(queues, || {
        if let Some(taken) = signal::await_one(&process, &thread, which) {
            Some(Ok(taken))
        } else if deadline.is_some_and(|deadline| time::monotonic() >= deadline) {
            Some(Err(EAGAIN))
        } else if signal::interrupted() {
            Some(Err(EINTR))
        } else {
            None
        }
    });
    signal::stop_awaiting(&process, &thread);
    let (signal, bytes) = result?;
    if info != 0 {
        write_user(info, &bytes)?;
    }
    Ok(signal.into())
}

/// `rt_sigreturn()`: see `signal::sigreturn`.
pub fn rt_sigreturn(context: &mut UserContext) -> SyscallResult {
    signal::sigreturn(&*current()?, &*current_thread()?, context)
}

/// Whom a `kill` reaches, which decides how refusals are reported (Linux's
/// `kill_something_info`): for one process, its error; for a group, success if the signal
/// reached anyone; for everyone (-1), refusals do not count at all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    One,
    Group,
    Everyone,
}

/// Sends signal `number` (0: only checks) from `sender` to every target it may signal.
fn send_to(
    sender: &Process,
    targets: &[Arc<Process>],
    number: u64,
    info: Info,
    reach: Reach,
) -> SyscallResult {
    let signal = if number == 0 {
        None
    } else {
        Some(signal_number(number)?)
    };
    if targets.is_empty() {
        return Err(ESRCH);
    }
    let own = current_thread()?.credentials.lock().clone();
    let mut reached = false;
    let mut refused = None;
    for target in targets {
        match may_signal(sender, &own, target, &target.credentials(), signal) {
            Ok(()) => {
                if let Some(signal) = signal {
                    signal::send(target, signal, info);
                }
                reached = true;
            }
            Err(errno) => refused = Some(errno),
        }
    }
    match (reach, refused) {
        (Reach::Everyone, _) | (_, None) => Ok(0),
        (Reach::Group, Some(_)) if reached => Ok(0),
        (_, Some(errno)) => Err(errno),
    }
}

/// Whether `sender` may send `signal` to `target` (Linux's `check_kill_permission`): to
/// itself; with the privilege (`CAP_KILL`: root); when its real or effective user ID is the
/// target's real or saved one; and `SIGCONT` within one session, so a shell can continue the
/// jobs it started even if they changed user. The IDs are those of the two threads concerned.
fn may_signal(
    sender: &Process,
    own: &Credentials,
    target: &Process,
    theirs: &Credentials,
    signal: Option<u8>,
) -> Result<(), Errno> {
    if sender.id == target.id {
        return Ok(());
    }
    let same_user = [own.user, own.effective_user]
        .iter()
        .any(|id| *id == theirs.user || *id == theirs.saved_user);
    let continuing = signal == Some(SIGCONT) && sender.session() == target.session();
    if own.is_root() || same_user || continuing {
        Ok(())
    } else {
        Err(EPERM)
    }
}

/// `kill(pid, sig)`: to one process (`pid` > 0), the caller's group (0), every process but
/// init and the caller (-1), or the group `-pid`.
pub fn kill(pid: i32, number: u64) -> SyscallResult {
    if number > u64::from(MAX_SIGNAL) {
        return Err(EINVAL);
    }
    let process = current()?;
    let own_group = process.group();
    let targets = match pid {
        0 => process::matching(|target| target.group() == own_group),
        -1 => process::matching(|target| target.id != process.id && !process::is_init(target)),
        i32::MIN => return Err(ESRCH),
        pid if pid < 0 => process::matching(|target| target.group() == pid.unsigned_abs()),
        pid => process::matching(|target| target.id == pid as u32),
    };
    let reach = match pid {
        -1 => Reach::Everyone,
        pid if pid <= 0 => Reach::Group,
        _ => Reach::One,
    };
    let info = signal::from_user(&process);
    send_to(&process, &targets, number, info, reach)
}

/// `tkill(tid, sig)`: to one thread, of any process.
pub fn tkill(tid: i32, number: u64) -> SyscallResult {
    if tid <= 0 {
        return Err(EINVAL);
    }
    signal_thread(None, tid as u32, number)
}

/// `tgkill(tgid, tid, sig)`: to one thread of process `tgid`. Without that, the signal could
/// reach a new thread that has got the ID of one that has ended.
pub fn tgkill(tgid: i32, tid: i32, number: u64) -> SyscallResult {
    if tgid <= 0 || tid <= 0 {
        return Err(EINVAL);
    }
    signal_thread(Some(tgid as u32), tid as u32, number)
}

fn signal_thread(process: Option<u32>, thread: u32, number: u64) -> SyscallResult {
    let sender = current()?;
    let target = match process {
        None => process::find_thread(thread),
        Some(id) => process::find(id).and_then(|process| {
            let thread = process.thread(thread)?;
            Some(UserThread { process, thread })
        }),
    };
    send_to_thread(&sender, &target.ok_or(ESRCH)?, number, None)
}

/// Sends signal `number` (0: only checks) to one thread. Without `info`, that of `tkill`.
fn send_to_thread(
    sender: &Process,
    target: &UserThread,
    number: u64,
    info: Option<Info>,
) -> SyscallResult {
    let signal = match number {
        0 => None,
        number => Some(signal_number(number)?),
    };
    let own = current_thread()?.credentials.lock().clone();
    let theirs = target.thread.credentials.lock().clone();
    may_signal(sender, &own, &target.process, &theirs, signal)?;
    if let Some(signal) = signal {
        let info = info.unwrap_or(Info::Sent {
            code: code::SI_TKILL,
            sender: sender.id,
            user: own.user,
        });
        signal::send_to_thread(&target.process, &target.thread, signal, info);
    }
    Ok(0)
}

/// `pidfd_send_signal(pidfd, sig, info, flags)`: `kill` for the process that a descriptor stands
/// for, and for no other: `ESRCH` once its parent has waited for it, whoever has its number then.
/// The descriptor itself gives no rights. They are checked each time, as `kill` does.
///
/// A descriptor of the directory `/proc/<pid>` will do, too: that is how it was before
/// `pidfd_open`.
pub fn pidfd_send_signal(fd: u64, number: u64, info: u64, send_flags: u64) -> SyscallResult {
    // Only to the main thread, to the process as a whole (also without a flag), or to the
    // process group that has its name.
    const PIDFD_SIGNAL_THREAD: u32 = 1;
    const PIDFD_SIGNAL_THREAD_GROUP: u32 = 2;
    const PIDFD_SIGNAL_PROCESS_GROUP: u32 = 4;
    const KNOWN: u32 = PIDFD_SIGNAL_THREAD | PIDFD_SIGNAL_THREAD_GROUP | PIDFD_SIGNAL_PROCESS_GROUP;
    let send_flags = send_flags as u32;
    if send_flags & !KNOWN != 0 || send_flags.count_ones() > 1 {
        return Err(EINVAL);
    }
    let file = open_file(fd)?;
    let whom = file.file.process().or_else(|| {
        let directory = file.file.directory()?;
        synthetic::process_of(directory.inode())
    });
    let whom = whom.ok_or(EBADF)?;
    let sender = current()?;
    let to_group = send_flags == PIDFD_SIGNAL_PROCESS_GROUP;
    let to_itself = sender.identity() == whom && !to_group;
    let info = match info {
        0 => None,
        address => Some(read_info(address, number, to_itself)?),
    };
    if to_group {
        let members = process::matching(|target| target.group_identity() == whom);
        let info = info.unwrap_or_else(|| signal::from_user(&sender));
        return send_to(&sender, &members, number, info, Reach::Group);
    }
    let process = process::find_again(whom).ok_or(ESRCH)?;
    if send_flags == PIDFD_SIGNAL_THREAD {
        let thread = process.main();
        return send_to_thread(&sender, &UserThread { process, thread }, number, info);
    }
    let info = info.unwrap_or_else(|| signal::from_user(&sender));
    send_to(&sender, &[process], number, info, Reach::One)
}

/// The `siginfo_t` that a program made for signal `number`. To others it may not pretend that the
/// signal comes from the kernel or from `kill` (codes from 0 on), or from `tkill`.
fn read_info(address: u64, number: u64, to_itself: bool) -> Result<Info, Errno> {
    let mut bytes = [0; 128];
    read_user(&mut bytes, address)?;
    let word = |offset: usize| {
        let bytes = bytes[offset..][..4].try_into().expect("4 bytes");
        u32::from_le_bytes(bytes)
    };
    if u64::from(word(0)) != number {
        return Err(EINVAL);
    }
    let code = word(8) as i32;
    if !to_itself && (code >= 0 || code == code::SI_TKILL) {
        return Err(EPERM);
    }
    Ok(Info::Queued {
        code,
        sender: word(16),
        user: word(20),
        value: u64::from(word(24)) | u64::from(word(28)) << 32,
    })
}
