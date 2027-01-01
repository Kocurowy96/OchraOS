// SPDX-License-Identifier: GPL-2.0-only

//! `clone`, `clone3`, `fork` and `vfork` (`man 2 clone`): new processes and threads.
//!
//! For Linux both are "tasks" that share more or less with the one that makes them, and a flag
//! says so for each thing: the memory, the open files, the signal handlers… Here a process and a
//! thread are different things, so only those combinations work that make one of the two. All
//! that C libraries and language runtimes use do. For the others the answer is `EINVAL`, which
//! Linux also gives for combinations that make no sense.

use core::sync::atomic::Ordering;

use log::debug;
use ochra_frame::mm::user::USER_END;
use ochra_frame::task::Differences;
use ochra_frame::user_mode::UserContext;

use super::{SyscallResult, current, current_thread, read_user, write_user};
use crate::errno::{E2BIG, EINVAL, EPERM, ESRCH};
use crate::fs::procfs;
use crate::pressure;
use crate::process::{self, Request};
use crate::signal::SIGCHLD;

/// The flags (`include/uapi/linux/sched.h`).
mod flag {
    /// In `clone`, the lowest byte is the signal that tells the parent of the child's end.
    pub const SIGNAL: u64 = 0xff;
    pub const VM: u64 = 0x100;
    pub const FS: u64 = 0x200;
    pub const FILES: u64 = 0x400;
    pub const SIGHAND: u64 = 0x800;
    pub const PIDFD: u64 = 0x1000;
    pub const PTRACE: u64 = 0x2000;
    pub const VFORK: u64 = 0x4000;
    pub const THREAD: u64 = 0x1_0000;
    pub const SYSVSEM: u64 = 0x4_0000;
    pub const SETTLS: u64 = 0x8_0000;
    pub const PARENT_SETTID: u64 = 0x10_0000;
    pub const CHILD_CLEARTID: u64 = 0x20_0000;
    /// Means nothing any more.
    pub const DETACHED: u64 = 0x40_0000;
    pub const UNTRACED: u64 = 0x80_0000;
    pub const CHILD_SETTID: u64 = 0x100_0000;
    pub const IO: u64 = 0x8000_0000;
    /// Only in `clone3`.
    pub const CLEAR_SIGHAND: u64 = 0x1_0000_0000;

    /// About things that do not exist here, or make no difference: tracing, System V semaphores,
    /// I/O priorities.
    pub const WITHOUT_EFFECT: u64 = PTRACE | SYSVSEM | DETACHED | UNTRACED | IO;
    /// What a thread shares with the others of its process.
    pub const SHARED_BY_THREADS: u64 = VM | FS | FILES | SIGHAND;
    pub const FOR_BOTH: u64 = SETTLS | PARENT_SETTID | CHILD_CLEARTID | CHILD_SETTID;
}

/// What the two syscalls ask for, in the form of `clone3`.
#[derive(Clone, Copy, Debug, Default)]
struct Arguments {
    flags: u64,
    pidfd: u64,
    child_tid: u64,
    parent_tid: u64,
    exit_signal: u64,
    /// The new stack pointer; 0 to keep the caller's.
    stack: u64,
    thread_pointer: u64,
}

/// `fork()`.
pub fn fork(context: &UserContext) -> SyscallResult {
    run(
        context,
        &Arguments {
            exit_signal: SIGCHLD.into(),
            ..Arguments::default()
        },
    )
}

/// `vfork()`: a child in the memory of its parent, which waits until the child has started
/// another program or has ended. For programs that only want to start another one, it is `fork`
/// without the work of copying.
pub fn vfork(context: &UserContext) -> SyscallResult {
    run(
        context,
        &Arguments {
            flags: flag::VM | flag::VFORK,
            exit_signal: SIGCHLD.into(),
            ..Arguments::default()
        },
    )
}

/// `clone(flags, stack, parent_tid, child_tid, tls)`.
pub fn clone(
    context: &UserContext,
    flags: u64,
    stack: u64,
    parent_tid: u64,
    child_tid: u64,
    thread_pointer: u64,
) -> SyscallResult {
    // As Linux: the upper half means nothing.
    let flags = flags & u64::from(u32::MAX);
    run(
        context,
        &Arguments {
            flags: flags & !flag::SIGNAL,
            // It has no argument of its own here.
            pidfd: parent_tid,
            child_tid,
            parent_tid,
            exit_signal: flags & flag::SIGNAL,
            stack,
            thread_pointer,
        },
    )
}

/// `clone3(args, size)`: the same with a `struct clone_args`, which can grow. `size` is that of
/// the program's version: what the kernel knows beyond that is 0, and what the program knows
/// beyond the kernel must be 0.
pub fn clone3(context: &UserContext, address: u64, size: u64) -> SyscallResult {
    /// The first version, and the one with `cgroup`, in 64-bit words.
    const LEAST: usize = 8;
    const KNOWN: usize = 11;
    const PAGE: u64 = 4096;
    if size > PAGE {
        return Err(E2BIG);
    }
    if size < LEAST as u64 * 8 {
        return Err(EINVAL);
    }
    let mut bytes = pressure::buffer(size as usize)?;
    read_user(&mut bytes, address)?;
    let known = bytes.len().min(KNOWN * 8);
    if bytes[known..].iter().any(|&byte| byte != 0) {
        return Err(E2BIG);
    }
    let mut words = [0; KNOWN];
    for (word, bytes) in words.iter_mut().zip(bytes[..known].as_chunks::<8>().0) {
        *word = u64::from_le_bytes(*bytes);
    }
    let [
        flags,
        pidfd,
        child_tid,
        parent_tid,
        exit_signal,
        stack,
        stack_size,
        thread_pointer,
        _set_tid,
        set_tid_size,
        _cgroup,
    ] = words;
    // The signal has a field of its own here, and an old flag is gone.
    let refused = flags & (flag::SIGNAL | flag::DETACHED) != 0 || exit_signal > flag::SIGNAL;
    // `stack` is the lowest address: without the size, the kernel would not know where to start.
    let half_a_stack = (stack == 0) != (stack_size == 0);
    if refused || half_a_stack {
        return Err(EINVAL);
    }
    if set_tid_size != 0 {
        debug!("clone3 with chosen IDs is not implemented");
        return Err(EINVAL);
    }
    let top = stack.checked_add(stack_size).filter(|&top| top <= USER_END);
    run(
        context,
        &Arguments {
            flags,
            pidfd,
            child_tid,
            parent_tid,
            exit_signal,
            stack: top.ok_or(EINVAL)?,
            thread_pointer,
        },
    )
}

fn run(context: &UserContext, arguments: &Arguments) -> SyscallResult {
    let has = |flags: u64| arguments.flags & flags == flags;
    let is_thread = has(flag::THREAD);
    // These are Linux's rules.
    if is_thread && !has(flag::SIGHAND)
        || has(flag::SIGHAND) && !has(flag::VM)
        || has(flag::SIGHAND) && has(flag::CLEAR_SIGHAND)
        || has(flag::PIDFD) && has(flag::DETACHED)
        || has(flag::PIDFD | flag::PARENT_SETTID) && arguments.pidfd == arguments.parent_tid
    {
        return Err(EINVAL);
    }
    // These are ours: see above.
    let rest = arguments.flags & !(flag::WITHOUT_EFFECT | flag::FOR_BOTH);
    let possible = match is_thread {
        true => rest == flag::THREAD | flag::SHARED_BY_THREADS,
        false => {
            rest & !(flag::VM | flag::VFORK | flag::CLEAR_SIGHAND | flag::PIDFD) == 0
                && arguments.exit_signal == u64::from(SIGCHLD)
        }
    };
    if !possible {
        debug!("clone is not implemented like this: {arguments:x?}");
        return Err(EINVAL);
    }
    if has(flag::SETTLS) && arguments.thread_pointer >= USER_END {
        return Err(EPERM);
    }
    let if_asked = |flag: u64, value: u64| has(flag).then_some(value);
    let request = Request {
        share_memory: has(flag::VM),
        wait: has(flag::VFORK),
        reset_handlers: has(flag::CLEAR_SIGHAND),
        differences: Differences {
            stack: (arguments.stack != 0).then_some(arguments.stack),
            thread_pointer: if_asked(flag::SETTLS, arguments.thread_pointer),
        },
        id_for_parent: if_asked(flag::PARENT_SETTID, arguments.parent_tid),
        id_for_child: if_asked(flag::CHILD_SETTID, arguments.child_tid),
        descriptor: if_asked(flag::PIDFD, arguments.pidfd),
        clear_at_end: if_asked(flag::CHILD_CLEARTID, arguments.child_tid),
    };
    let (process, thread) = (current()?, current_thread()?);
    let id = match is_thread {
        true => process::start_thread(&process, &thread, context, &request)?,
        false => process::fork(&process, &thread, context, &request)?,
    };
    Ok(id.into())
}

/// `set_robust_list(head, len)`: the list of locks that the thread would leave behind if it ended
/// now, kept by the C library in the program's memory (see `futex::leave_behind`).
pub fn set_robust_list(head: u64, size: u64) -> SyscallResult {
    if size != ROBUST_LIST_HEAD {
        return Err(EINVAL);
    }
    let thread = current_thread()?;
    thread.robust_list.store(head, Ordering::Relaxed);
    Ok(0)
}

/// `sizeof(struct robust_list_head)`.
const ROBUST_LIST_HEAD: u64 = 24;

/// `get_robust_list(pid, head_ptr, len_ptr)`: that of a thread, by its ID, or the caller's for 0.
pub fn get_robust_list(id: u64, head: u64, size: u64) -> SyscallResult {
    let thread = match id as i32 {
        0 => current_thread()?,
        id => {
            let target = u32::try_from(id).ok().and_then(process::find_thread);
            let target = target.ok_or(ESRCH)?;
            procfs::may_inspect(&target.process).map_err(|_| EPERM)?;
            target.thread
        }
    };
    let list = thread.robust_list.load(Ordering::Relaxed);
    write_user(size, &ROBUST_LIST_HEAD.to_le_bytes())?;
    write_user(head, &list.to_le_bytes())?;
    Ok(0)
}
