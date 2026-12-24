// SPDX-License-Identifier: GPL-2.0-only

//! Processes: running programs, each in its own address space, as in Linux. How a program
//! gets from its file into memory is in `exec.rs`.
//!
//! The life of a process (`man 2 fork`, `execve`, `wait4`, `_exit`):
//! - `fork` copies the parent: memory (the pages are shared until one of the two writes to
//!   them, "copy-on-write"), open files, registers;
//! - `execve` replaces the program but keeps the process (its ID, parent, open files);
//! - when it exits, its memory and files are released at once, but it stays in the process
//!   table as a "zombie" until its parent collects the exit status with `wait4`;
//! - its children go to init (PID 1), which collects them ("reparenting"). Without an init
//!   (the user-program tests), orphans are collected by the kernel itself.
//! - init must never end: that is a kernel panic, as in Linux.
//!
//! Sessions and process groups (`man 7 credentials`, `man 2 setsid`): a process group is a
//! job (a pipeline the shell started); a session is the groups of one login. A session may
//! have a controlling terminal, whose foreground group gets the terminal's signals (Ctrl-C)
//! and may read from it. A group whose members' parents are all inside it or outside the
//! session is "orphaned": nobody could continue it, so it may not stay stopped.
//!
//! For now a process has one task (thread).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};

use log::debug;
use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::Reserve;
use ochra_frame::sync::IrqMutex;
use ochra_frame::task::{self, Task};
use ochra_frame::user_mode::UserContext;

use crate::cpu_time::Split;
use crate::errno::{EACCES, EAGAIN, ECHILD, ENOMEM, EPERM, ESRCH, Errno};
use crate::exec::{Strings, load_program};
use crate::file::FdTable;
use crate::limits::Limits;
use crate::memory::{AddressSpace, FaultError, Memory, Touch};
use crate::pressure;
use crate::sched::{self, WaitQueue};
use crate::signal::{self, SIGCHLD, Signals};
use crate::timers::{self, Timers};
use crate::tty::Tty;
use crate::vfs::{self, Credentials};

pub struct Process {
    pub id: u32,
    /// The parent's ID; 0 if the kernel started the process (or it was orphaned without
    /// an init to take it).
    parent: AtomicU32,
    /// The process group: inherited, changed by `setpgid` and `setsid`.
    group: AtomicU32,
    /// The session: inherited, changed by `setsid`.
    session: AtomicU32,
    /// The controlling terminal (inherited). It counts only while the terminal still belongs
    /// to this process's session: see [`controlling_tty`].
    pub controlling_tty: IrqMutex<Option<Arc<Tty>>>,
    /// Whether the process has called `execve` (its parent may no longer move it to another
    /// group, `setpgid` gives `EACCES`).
    executed: AtomicBool,
    /// Stopped by a signal, and what `wait4` has not reported yet.
    job: IrqMutex<Job>,
    /// Woken when the process is continued (or killed while stopped).
    resumed: WaitQueue,
    /// When it started, in monotonic nanoseconds (`/proc/<pid>/stat`).
    pub started: u64,
    /// The program file, for `/proc/<pid>/exe`.
    pub executable: IrqMutex<Option<vfs::Path>>,
    /// The arguments and the environment of the program (`/proc/<pid>/cmdline` and
    /// `environ`). Linux reads them from the process's memory; these are copies taken at
    /// `execve`, which `fork` shares.
    pub arguments: IrqMutex<Arc<Strings>>,
    pub environment: IrqMutex<Arc<Strings>>,
    /// The program's path, for the log.
    name: IrqMutex<String>,
    /// The name that `ps` shows.
    command: IrqMutex<String>,
    /// The current directory.
    pub cwd: IrqMutex<vfs::Path>,
    /// What `/` means to the process (`chroot`).
    pub root: IrqMutex<vfs::Path>,
    /// How much of some things it may use (`ulimit`).
    pub limits: IrqMutex<Limits>,
    /// Who the process is, for permission checks; everyone is root until there are users.
    pub credentials: IrqMutex<Credentials>,
    /// Permission bits taken away from new files (`umask`).
    pub umask: AtomicU32,
    /// `None` once the process has exited.
    space: IrqMutex<Option<Arc<AddressSpace>>>,
    pub files: IrqMutex<FdTable>,
    /// How the process ended, once it has.
    exit: IrqMutex<Option<Exit>>,
    /// The parent is gone and nobody will `wait4`: the process is removed when it exits.
    orphan: AtomicBool,
    /// Woken when a child exits (`wait4` waits here).
    children_changed: WaitQueue,
    pub signals: IrqMutex<Signals>,
    /// The alarms it has set, and other timers.
    pub timers: IrqMutex<Timers>,
    /// Whether it ever set one on its CPU time: only then the tick looks for them.
    pub has_cpu_timers: AtomicBool,
    /// How polite it is to others, from -20 to 19 (`nice`). Kept for the program; the
    /// scheduler treats everyone the same so far.
    pub nice: AtomicI32,
    /// The signal it wants when its parent ends (`PR_SET_PDEATHSIG`); 0: none.
    pub parent_death_signal: AtomicU8,
    /// Whether others of the same user may look into it (`PR_SET_DUMPABLE`).
    pub dumpable: AtomicBool,
    /// It gave up getting more rights through `execve`, for good (`PR_SET_NO_NEW_PRIVS`).
    pub no_new_privileges: AtomicBool,
    accounts: IrqMutex<Accounts>,
    /// Page faults that were no mistake: a page came, or was copied.
    pub faults: AtomicU64,
    /// The most memory it was seen to have, in bytes.
    largest_memory: AtomicU64,
    /// The process's task (thread), for signals to wake it.
    task: IrqMutex<Weak<Task>>,
}

/// What a process has used so far (`getrusage`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub time: Split,
    pub faults: u64,
    /// The most memory it had, in bytes.
    pub largest_memory: u64,
    /// How often it left the CPU by itself, and how often it had to.
    pub waits: u64,
    pub preemptions: u64,
}

impl Usage {
    /// Adds what another process used. Memory does not add up: the larger one counts.
    pub fn add(&mut self, other: &Self) {
        self.time.user += other.time.user;
        self.time.system += other.time.system;
        self.faults += other.faults;
        self.largest_memory = self.largest_memory.max(other.largest_memory);
        self.waits += other.waits;
        self.preemptions += other.preemptions;
    }
}

#[derive(Default)]
struct Accounts {
    /// The last answer to "how much time so far": see [`Split::next`].
    time: Split,
    /// Everything, once the process has ended.
    last: Option<Usage>,
    /// What the children used that it has waited for, and theirs.
    children: Usage,
}

/// Job control state.
#[derive(Default)]
struct Job {
    stopped: bool,
    /// What the parent's `wait4` has yet to see.
    report: Option<Report>,
}

#[derive(Clone, Copy)]
enum Report {
    Stopped(u8),
    Continued,
}

/// How a process ended (what `wait4` reports).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// It called `exit` with this status (0..=255).
    Status(u8),
    /// It was killed by this signal.
    Signal(u8),
}

impl Exit {
    /// The status word `wait4` writes (`WIFEXITED`, `WEXITSTATUS`, `WTERMSIG` decode it).
    pub fn wait_status(self) -> u32 {
        match self {
            Self::Status(status) => u32::from(status) << 8,
            Self::Signal(signal) => u32::from(signal),
        }
    }
}

impl core::fmt::Display for Exit {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Status(status) => write!(f, "exited with status {status}"),
            Self::Signal(signal) => write!(f, "killed by signal {signal}"),
        }
    }
}

impl Process {
    pub fn exit(&self) -> Option<Exit> {
        *self.exit.lock()
    }

    pub fn parent(&self) -> u32 {
        self.parent.load(Ordering::Relaxed)
    }

    pub fn name(&self) -> String {
        self.name.lock().clone()
    }

    /// The name that `ps` shows.
    pub fn command(&self) -> String {
        self.command.lock().clone()
    }

    /// Changes it: to the name of the program just started, or to what the program wants
    /// (`PR_SET_NAME`). At most 15 bytes are kept (Linux's `TASK_COMM_LEN` with the NUL).
    pub fn set_command(&self, name: &str) {
        let kept = String::from(&name[..name.floor_char_boundary(15)]);
        *self.command.lock() = kept;
    }

    pub fn group(&self) -> u32 {
        self.group.load(Ordering::Relaxed)
    }

    pub fn session(&self) -> u32 {
        self.session.load(Ordering::Relaxed)
    }

    /// Whether the process is stopped (`/proc/<pid>/stat`).
    pub fn is_stopped(&self) -> bool {
        self.job.lock().stopped
    }

    /// The address space; `ESRCH` once the process has exited (it never runs then).
    pub fn space(&self) -> Result<Arc<AddressSpace>, Errno> {
        self.space.lock().clone().ok_or(ESRCH)
    }

    /// The CPU time it has used.
    pub fn cpu_time(&self) -> Split {
        self.usage_now().time
    }

    /// Everything it has used.
    pub fn usage(&self) -> Usage {
        self.note_memory();
        self.usage_now()
    }

    fn usage_now(&self) -> Usage {
        // Before the lock: this takes others.
        let reading = self.task().map(|task| sched::time_of(&task));
        let mut accounts = self.accounts.lock();
        if let Some(last) = accounts.last {
            return last;
        }
        let reading = reading.unwrap_or_default();
        accounts.time = accounts.time.next(&reading);
        Usage {
            time: accounts.time,
            faults: self.faults.load(Ordering::Relaxed),
            largest_memory: self.largest_memory.load(Ordering::Relaxed),
            waits: reading.waits,
            preemptions: reading.preemptions,
        }
    }

    /// What its children used, as far as it has waited for them, and theirs.
    pub fn children_usage(&self) -> Usage {
        self.accounts.lock().children
    }

    /// Looks how much memory it has now, for the largest amount. Called when somebody asks,
    /// and before the memory goes: a peak in between that is over goes unnoticed.
    fn note_memory(&self) {
        if let Ok(space) = self.space() {
            let bytes = space.tables.resident() * FRAME_SIZE;
            self.largest_memory.fetch_max(bytes, Ordering::Relaxed);
        }
    }

    /// The process's task, while it exists.
    pub fn task(&self) -> Option<Arc<Task>> {
        self.task.lock().upgrade()
    }

    /// A new process record, not yet in the table and without a task.
    fn new(parent: u32, group: u32, session: u32, name: String, space: Arc<AddressSpace>) -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            parent: AtomicU32::new(parent),
            group: AtomicU32::new(group),
            session: AtomicU32::new(session),
            controlling_tty: IrqMutex::new(None),
            executed: AtomicBool::new(false),
            job: IrqMutex::new(Job::default()),
            resumed: WaitQueue::new(),
            started: crate::time::monotonic(),
            executable: IrqMutex::new(None),
            arguments: IrqMutex::new(Arc::new(Strings::default())),
            environment: IrqMutex::new(Arc::new(Strings::default())),
            name: IrqMutex::new(name),
            command: IrqMutex::new(String::new()),
            cwd: IrqMutex::new(vfs::root()),
            root: IrqMutex::new(vfs::root()),
            limits: IrqMutex::new(Limits::new()),
            credentials: IrqMutex::new(Credentials::root()),
            umask: AtomicU32::new(0o022),
            space: IrqMutex::new(Some(space)),
            files: IrqMutex::new(FdTable::default()),
            exit: IrqMutex::new(None),
            orphan: AtomicBool::new(false),
            children_changed: WaitQueue::new(),
            signals: IrqMutex::new(Signals::new()),
            timers: IrqMutex::new(Timers::default()),
            has_cpu_timers: AtomicBool::new(false),
            nice: AtomicI32::new(0),
            parent_death_signal: AtomicU8::new(0),
            dumpable: AtomicBool::new(true),
            no_new_privileges: AtomicBool::new(false),
            accounts: IrqMutex::new(Accounts::default()),
            faults: AtomicU64::new(0),
            largest_memory: AtomicU64::new(0),
            task: IrqMutex::new(Weak::new()),
        }
    }
}

/// Every process that exists, zombies included, by ID.
static TABLE: IrqMutex<BTreeMap<u32, Arc<Process>>> = IrqMutex::new(BTreeMap::new());
/// The ID of init, once started (0: none).
static INIT: AtomicU32 = AtomicU32::new(0);
/// Woken when a process the kernel started (parent 0) exits.
static KERNEL_CHILDREN: WaitQueue = WaitQueue::new();
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// The process of the running task, if it is a user task with one.
pub fn current() -> Option<Arc<Process>> {
    let task = task::current()?;
    sched::thread(&task).process.clone()
}

/// Starts the program at `path` as a new process of the kernel (parent 0) with the given
/// open files.
pub fn spawn(
    path: &str,
    arguments: &[&[u8]],
    environment: &[&[u8]],
    files: FdTable,
) -> Result<Arc<Process>, Errno> {
    let image = load_program(
        &vfs::root(),
        &Credentials::root(),
        path,
        Strings::new(arguments)?,
        Strings::new(environment)?,
    )?;
    let process = Process::new(0, 0, 0, String::from(path), image.space.clone());
    *process.files.lock() = files;
    process.set_command(path.rsplit('/').next().unwrap_or(path));
    *process.executable.lock() = image.executable;
    *process.arguments.lock() = image.arguments;
    *process.environment.lock() = image.environment;
    process.executed.store(true, Ordering::Relaxed);
    // A process started by the kernel leads its own session and group, as init does.
    process.group.store(process.id, Ordering::Relaxed);
    process.session.store(process.id, Ordering::Relaxed);
    let process = Arc::new(process);
    let (entry, stack) = (image.entry, image.stack_pointer);
    let tables = image.space.tables.clone();
    let task = sched::user_task("user", tables, entry, stack, Some(process.clone()));
    start(&process, task.ok_or(ENOMEM)?);
    Ok(process)
}

/// Puts a new process into the table and lets its task run. In this order, so whoever finds
/// the process can already send it signals.
fn start(process: &Arc<Process>, task: Arc<Task>) {
    *process.task.lock() = Arc::downgrade(&task);
    TABLE.lock().insert(process.id, process.clone());
    sched::enqueue(task);
}

/// Makes `process` the init process: orphans go to it, and its end is a kernel panic.
pub fn set_init(process: &Process) {
    INIT.store(process.id, Ordering::Relaxed);
}

/// `fork`: a copy of `parent` that continues from `context` with 0 as the result. Returns
/// the child's ID.
///
/// `EAGAIN` when there are as many processes as there may be, `ENOMEM` when memory is short,
/// as on Linux; nothing has changed then.
///
/// The child finds its ID at `id_address` in its own memory, if one is given. As on Linux,
/// nobody is told when it cannot be written there.
pub fn fork(
    parent: &Arc<Process>,
    context: &UserContext,
    id_address: Option<u64>,
) -> Result<u32, Errno> {
    if TABLE.lock().len() >= pressure::process_limit() {
        return Err(EAGAIN);
    }
    pressure::check()?;
    let reserve = pressure::reserve_for(Some(parent));
    let space = parent.space()?.fork(reserve)?;
    let tables = space.tables.clone();
    let group = parent.group.load(Ordering::Relaxed);
    let session = parent.session.load(Ordering::Relaxed);
    let child = Process::new(parent.id, group, session, parent.name(), space);
    *child.controlling_tty.lock() = parent.controlling_tty.lock().clone();
    *child.executable.lock() = parent.executable.lock().clone();
    *child.arguments.lock() = parent.arguments.lock().clone();
    *child.environment.lock() = parent.environment.lock().clone();
    *child.files.lock() = parent.files.lock().clone();
    *child.command.lock() = parent.command.lock().clone();
    *child.cwd.lock() = parent.cwd.lock().clone();
    *child.root.lock() = parent.root.lock().clone();
    *child.limits.lock() = parent.limits.lock().clone();
    *child.credentials.lock() = parent.credentials.lock().clone();
    child
        .umask
        .store(parent.umask.load(Ordering::Relaxed), Ordering::Relaxed);
    child
        .nice
        .store(parent.nice.load(Ordering::Relaxed), Ordering::Relaxed);
    for (of_child, of_parent) in [
        (&child.dumpable, &parent.dumpable),
        (&child.no_new_privileges, &parent.no_new_privileges),
    ] {
        of_child.store(of_parent.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    *child.signals.lock() = parent.signals.lock().for_child();
    if let Some(address) = id_address {
        let _ = store(&*child.space()?, address, &child.id.to_le_bytes(), reserve);
    }
    let child = Arc::new(child);
    let Some(task) = sched::fork_task(tables, context, child.clone(), reserve) else {
        release(&*child.space()?);
        return Err(ENOMEM);
    };
    start(&child, task);
    Ok(child.id)
}

/// Writes `bytes` into the memory of a process that does not run yet, as if it did so itself:
/// a page it still shares with its parent is copied first.
fn store(
    space: &AddressSpace,
    mut address: u64,
    mut bytes: &[u8],
    reserve: Reserve,
) -> Result<(), FaultError> {
    while !bytes.is_empty() {
        let in_page = (FRAME_SIZE - address % FRAME_SIZE) as usize;
        let (now, rest) = bytes.split_at(in_page.min(bytes.len()));
        space.fault(address, Touch::Write, reserve)?;
        space
            .tables
            .write_bytes(address, now)
            .map_err(|_| FaultError::NotMapped)?;
        address = address.wrapping_add(now.len() as u64);
        bytes = rest;
    }
    Ok(())
}

/// `execve`: replaces the program of the current process. On success the caller's context
/// starts the new program; on failure nothing has changed.
pub fn exec(
    process: &Process,
    context: &mut UserContext,
    path: &str,
    arguments: Strings,
    environment: Strings,
) -> Result<(), Errno> {
    pressure::check()?;
    let cwd = process.cwd.lock().clone();
    let credentials = process.credentials.lock().clone();
    let image = load_program(&cwd, &credentials, path, arguments, environment)?;
    // From here on nothing can fail: the old program is gone.
    process.note_memory();
    timers::delete_all(process, true);
    process.dumpable.store(true, Ordering::Relaxed);
    let old = process.space.lock().replace(image.space.clone());
    *process.name.lock() = String::from(path);
    process.set_command(path.rsplit('/').next().unwrap_or(path));
    let old_program = core::mem::replace(&mut *process.executable.lock(), image.executable);
    drop(old_program);
    *process.arguments.lock() = image.arguments;
    *process.environment.lock() = image.environment;
    process.executed.store(true, Ordering::Relaxed);
    task::replace_space(image.space.tables.clone());
    if let Some(old) = old {
        release(&old);
    }
    task::set_fs_base(0).expect("0 is a user address");
    task::reset_fpu();
    let closed = process.files.lock().take_close_on_exec();
    drop(closed);
    process.signals.lock().reset_handlers();
    // The effective IDs become the saved ones (`man 2 execve`): the new program may switch
    // back to them, but not to IDs only the old program had kept. Set-user-ID and
    // set-group-ID bits of the file are not honoured yet, so the effective IDs stay.
    {
        let mut credentials = process.credentials.lock();
        credentials.saved_user = credentials.effective_user;
        credentials.saved_group = credentials.effective_group;
    }
    context.start_program(image.entry, image.stack_pointer);
    Ok(())
}

/// Lets go of the files mapped in an address space that nobody runs in any more. Someone going
/// through the users of a file may still hold the address space itself for a moment; the files
/// are closed now, so that the program's file can be written to once its end is known.
fn release(space: &AddressSpace) {
    let memory = core::mem::replace(&mut *space.memory.lock(), Memory::new(0));
    drop(memory);
}

/// Ends the current process: releases its memory and files, hands its children to init,
/// tells its parent (`SIGCHLD`), and ends the task. The process stays a zombie until reaped,
/// unless the parent said it will not reap (`SIGCHLD` ignored, or `SA_NOCLDWAIT`).
///
/// It takes the caller's `Arc`: this function never returns, so a reference the caller kept
/// would never be dropped, and the process record would stay on the heap forever.
pub fn exit(process: Arc<Process>, exit: Exit) -> ! {
    let id = process.id;
    if INIT.load(Ordering::Relaxed) == id {
        panic!("init (process {id}) {exit}");
    }
    // In debug builds only: Linux logs no process's end either, and on the console it would
    // come between a program's output and the shell's prompt.
    debug!("process {id} ({}) {exit}", process.name());
    // A session leader's exit hangs up its controlling terminal (`man 2 _exit`).
    if process.session() == id
        && let Some(tty) = controlling_tty(&process)
    {
        tty.disassociate(true);
    }
    // Closing the files may wake others (a pipe's other end), so not under the lock.
    let files = core::mem::take(&mut *process.files.lock());
    drop(files);
    timers::delete_all(&process, false);
    let usage = process.usage();
    process.accounts.lock().last = Some(usage);
    // Before the parent hears of it, as on Linux: it may count on having the memory back.
    let space = process.space.lock().take();
    task::leave_space();
    if let Some(space) = space {
        release(&space);
    }
    leave_filesystems(&process);
    *process.exit.lock() = Some(exit);

    let init = INIT.load(Ordering::Relaxed);
    let mut orphaned = Vec::new();
    let mut to_tell = Vec::new();
    let parent = {
        let mut table = TABLE.lock();
        let mut orphans_exited = false;
        let mut reaped = Vec::new();
        let mut children = Vec::new();
        for (&child_id, child) in table.iter() {
            if child.parent() != id {
                continue;
            }
            children.push(child_id);
            let signal = child.parent_death_signal.load(Ordering::Relaxed);
            if signal != 0 {
                to_tell.push((child.clone(), signal));
            }
            child.parent.store(init, Ordering::Relaxed);
            if init == 0 {
                child.orphan.store(true, Ordering::Relaxed);
                if child.exit().is_some() {
                    reaped.push(child_id);
                }
            } else if child.exit().is_some() {
                orphans_exited = true;
            }
        }
        for child_id in reaped {
            table.remove(&child_id);
        }
        if orphans_exited && let Some(init) = table.get(&init) {
            init.children_changed.wake_all();
        }
        hang_up_orphans(&table, &process, &children, &mut orphaned);
        let parent = table.get(&process.parent()).cloned();
        if parent
            .as_ref()
            .is_some_and(|parent| parent.signals.lock().reaps_children())
        {
            process.orphan.store(true, Ordering::Relaxed);
        }
        if process.orphan.load(Ordering::Relaxed) {
            table.remove(&id);
        }
        parent
    };
    for (child, signal) in to_tell {
        signal::send(&child, signal, signal::from_user(&process));
    }
    // Groups this exit orphaned, with stopped members: they would stay stopped forever, so
    // they get `SIGHUP` (which usually ends them) and `SIGCONT` (POSIX, `man 2 _exit`).
    for group in orphaned {
        signal::send_to_group(group, signal::SIGHUP, signal::from_kernel());
        signal::send_to_group(group, signal::SIGCONT, signal::from_kernel());
    }
    match parent {
        Some(parent) => {
            signal::send(&parent, SIGCHLD, signal::child_info(&process, exit));
            parent.children_changed.wake_all();
        }
        None => KERNEL_CHILDREN.wake_all(),
    }
    // The record lives on while the table (a zombie) or the task's `Thread` holds it.
    drop(process);
    sched::exit_current()
}

/// Lets go of the places in filesystems that an exiting process still has. Its record would
/// hold them until the last user of that is gone, a moment after the parent heard of the exit;
/// but the parent may want to unmount the filesystem at once.
fn leave_filesystems(process: &Process) {
    // A path cannot be empty, and `/` is never unmounted. Nobody gets to see it: /proc looks
    // whether the process still has its memory, which went before.
    let root = vfs::root();
    let program = process.executable.lock().take();
    let cwd = core::mem::replace(&mut *process.cwd.lock(), root.clone());
    let own_root = core::mem::replace(&mut *process.root.lock(), root);
    // Not under the locks: the last user of a removed file also frees its blocks.
    drop((program, cwd, own_root));
}

/// Which children `wait4` waits for.
#[derive(Clone, Copy)]
pub enum Selector {
    Any,
    Process(u32),
    Group(u32),
}

/// What `wait4` reports besides exits (`WUNTRACED`, `WCONTINUED`).
#[derive(Clone, Copy, Default)]
pub struct WaitFor {
    pub stopped: bool,
    pub continued: bool,
}

/// `wait4`: waits for a child of `process` that matches `selector` to exit (or stop or
/// continue, if `also` asks), and returns its ID, its status word, and what it and its own
/// children used. An exited child is removed
/// from the table. With `no_hang`, returns `None` at once if nothing happened. A signal ends
/// the wait (`ERESTARTSYS`).
pub fn wait(
    process: &Process,
    selector: Selector,
    also: WaitFor,
    no_hang: bool,
) -> Result<Option<(u32, u32, Usage)>, Errno> {
    process.children_changed.wait_interruptible(|| {
        let mut table = TABLE.lock();
        let matches = |child: &Process| {
            child.parent() == process.id
                && match selector {
                    Selector::Any => true,
                    Selector::Process(id) => child.id == id,
                    Selector::Group(group) => child.group.load(Ordering::Relaxed) == group,
                }
        };
        let mut any = false;
        let mut found = None;
        for child in table.values() {
            if !matches(child) {
                continue;
            }
            any = true;
            if let Some(exit) = child.exit() {
                found = Some((child.clone(), exit.wait_status(), true));
                break;
            }
            let mut job = child.job.lock();
            let status = match job.report {
                // As the `W*` macros decode it: 0x7f marks "stopped", 0xffff "continued".
                Some(Report::Stopped(signal)) if also.stopped => u32::from(signal) << 8 | 0x7f,
                Some(Report::Continued) if also.continued => 0xffff,
                _ => continue,
            };
            job.report = None;
            found = Some((child.clone(), status, false));
            break;
        }
        match found {
            Some((child, status, exited)) => {
                let mut usage = child.usage();
                usage.add(&child.children_usage());
                if exited {
                    table.remove(&child.id);
                    process.accounts.lock().children.add(&usage);
                }
                Some(Ok(Some((child.id, status, usage))))
            }
            None if !any => Some(Err(ECHILD)),
            None if no_hang => Some(Ok(None)),
            None => None,
        }
    })?
}

/// Stops the current process (a stop signal with the default action) until it is continued
/// or killed. Its parent hears of it through `SIGCHLD` (unless `SA_NOCLDSTOP`) and `wait4`.
pub fn stop(process: &Arc<Process>, signal: u8) {
    {
        let mut job = process.job.lock();
        job.stopped = true;
        job.report = Some(Report::Stopped(signal));
    }
    debug!(
        "process {} ({}) stopped by signal {signal}",
        process.id,
        process.name()
    );
    notify_parent(process, signal::child_stopped(process, Some(signal)));
    // Not interruptible: other signals wait until `SIGCONT`; only `SIGKILL` ends a stop.
    process.resumed.wait_until(|| {
        let stopped = process.job.lock().stopped;
        (!stopped || process.signals.lock().kill_pending()).then_some(())
    });
}

/// `SIGCONT` was sent: a stopped process runs again, and its parent hears of it.
pub fn resume(process: &Process) {
    let was_stopped = {
        let mut job = process.job.lock();
        let was_stopped = job.stopped;
        if was_stopped {
            job.stopped = false;
            job.report = Some(Report::Continued);
        }
        was_stopped
    };
    if was_stopped {
        debug!("process {} ({}) continued", process.id, process.name());
        process.resumed.wake_all();
        notify_parent(process, signal::child_stopped(process, None));
    }
}

/// Tells the parent that `process` stopped or continued.
fn notify_parent(process: &Process, info: signal::Info) {
    let parent = TABLE.lock().get(&process.parent()).cloned();
    if let Some(parent) = parent {
        let quiet = parent.signals.lock().action(SIGCHLD).flags & signal::flags::SA_NOCLDSTOP;
        if quiet == 0 {
            signal::send(&parent, SIGCHLD, info);
        }
        parent.children_changed.wake_all();
    }
}

/// Whether process group `group` is orphaned (or will be once process `ignore` is gone):
/// no living member has a living parent in another group of the same session. Init does
/// not count as such a parent (Linux's `will_become_orphaned_pgrp`).
pub fn is_orphaned_group(group: u32, ignore: Option<u32>) -> bool {
    orphaned_in(&TABLE.lock(), group, ignore)
}

fn orphaned_in(table: &BTreeMap<u32, Arc<Process>>, group: u32, ignore: Option<u32>) -> bool {
    let init = INIT.load(Ordering::Relaxed);
    !table.values().any(|member| {
        Some(member.id) != ignore
            && member.exit().is_none()
            && member.group() == group
            && member.parent() != init
            && table.get(&member.parent()).is_some_and(|parent| {
                parent.exit().is_none()
                    && parent.group() != group
                    && parent.session() == member.session()
            })
    })
}

fn has_stopped_members(table: &BTreeMap<u32, Arc<Process>>, group: u32) -> bool {
    table.values().any(|member| {
        member.group() == group && member.exit().is_none() && member.job.lock().stopped
    })
}

/// The groups that `exiting`'s exit leaves orphaned with stopped members (Linux's
/// `kill_orphaned_pgrp`): its own group, if its parent was that group's link to the
/// session, and the groups of its children (already given to their new parent).
fn hang_up_orphans(
    table: &BTreeMap<u32, Arc<Process>>,
    exiting: &Process,
    children: &[u32],
    groups: &mut Vec<u32>,
) {
    let mut candidates = Vec::new();
    if let Some(parent) = table.get(&exiting.parent())
        && parent.group() != exiting.group()
        && parent.session() == exiting.session()
        && orphaned_in(table, exiting.group(), Some(exiting.id))
    {
        candidates.push(exiting.group());
    }
    for child in children.iter().filter_map(|id| table.get(id)) {
        if child.group() != exiting.group()
            && child.session() == exiting.session()
            && orphaned_in(table, child.group(), None)
        {
            candidates.push(child.group());
        }
    }
    for group in candidates {
        if !groups.contains(&group) && has_stopped_members(table, group) {
            groups.push(group);
        }
    }
}

/// The controlling terminal of `process`, if it has one that still belongs to its session.
pub fn controlling_tty(process: &Process) -> Option<Arc<Tty>> {
    let tty = process.controlling_tty.lock().clone()?;
    (tty.session() == Some(process.session())).then_some(tty)
}

/// The process with ID `id` (zombies too).
pub fn find(id: u32) -> Option<Arc<Process>> {
    TABLE.lock().get(&id).cloned()
}

/// `setsid`: `process` starts a new session and group, both with its own ID, without a
/// controlling terminal. `EPERM` if it already leads a group (its ID would then name two
/// groups).
pub fn new_session(process: &Process) -> Result<u32, Errno> {
    let table = TABLE.lock();
    if table.values().any(|other| other.group() == process.id) {
        return Err(EPERM);
    }
    process.group.store(process.id, Ordering::Relaxed);
    process.session.store(process.id, Ordering::Relaxed);
    *process.controlling_tty.lock() = None;
    Ok(process.id)
}

/// `setpgid(pid, pgid)` with both already defaulted, as Linux checks it: the target is the
/// caller or a child of it that has not called `execve`, in the same session and not a
/// session leader; the group is its own ID or an existing group of the session.
pub fn set_group(caller: &Process, target: u32, group: u32) -> Result<(), Errno> {
    let table = TABLE.lock();
    let process = table.get(&target).ok_or(ESRCH)?;
    if process.id != caller.id {
        if process.parent() != caller.id {
            return Err(ESRCH);
        }
        if process.session() != caller.session() {
            return Err(EPERM);
        }
        if process.executed.load(Ordering::Relaxed) {
            return Err(EACCES);
        }
    }
    if process.session() == process.id {
        return Err(EPERM);
    }
    if group != process.id
        && !table
            .values()
            .any(|other| other.group() == group && other.session() == caller.session())
    {
        return Err(EPERM);
    }
    process.group.store(group, Ordering::Relaxed);
    Ok(())
}

/// Whether any process in session `session` leads or belongs to group `group`.
pub fn group_in_session(group: u32, session: u32) -> Option<bool> {
    let table = TABLE.lock();
    let mut members = table.values().filter(|other| other.group() == group);
    let first = members.next()?;
    Some(first.session() == session || members.any(|other| other.session() == session))
}

/// The process group of `process`, for `wait4(0, …)`.
pub fn group(process: &Process) -> u32 {
    process.group.load(Ordering::Relaxed)
}

/// Whether `process` is init.
pub fn is_init(process: &Process) -> bool {
    INIT.load(Ordering::Relaxed) == process.id
}

/// Every process (zombies too) for which `filter` holds.
pub fn matching(filter: impl Fn(&Process) -> bool) -> Vec<Arc<Process>> {
    let table = TABLE.lock();
    table
        .values()
        .filter(|process| filter(process))
        .cloned()
        .collect()
}

/// Waits until `process`, started by the kernel, exits, and removes it from the table.
#[cfg_attr(
    not(feature = "selftest"),
    expect(
        dead_code,
        reason = "only the user-program tests wait for kernel children"
    )
)]
pub fn wait_kernel_child(process: &Process) -> Exit {
    let exit = KERNEL_CHILDREN.wait_until(|| process.exit());
    TABLE.lock().remove(&process.id);
    exit
}
