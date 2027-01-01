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
//! What runs in a process are its threads (`thread.rs`); what they do together, such as ending,
//! is in `process/threads.rs`.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

use log::debug;
use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::Reserve;
use ochra_frame::sync::IrqMutex;
use ochra_frame::task::{self, Differences};
use ochra_frame::user_mode::UserContext;

use crate::cpu_time::{Reading, Split};
use crate::errno::{EACCES, EAGAIN, ECHILD, ENOMEM, EPERM, ESRCH, Errno};
use crate::exec::{Strings, load_program};
use crate::file::{Descriptor, FdTable, OpenFile};
use crate::futex;
use crate::limits::Limits;
use crate::memory::{AddressSpace, FaultError, Touch};
use crate::pidfd::{Life, ProcessFile, Stage};
use crate::pressure;
use crate::sched::{self, UserThread, WaitQueue};
use crate::signal::{self, AlternateStack, SIGCHLD, Signals, code};
use crate::syscall::write_user;
use crate::thread::Thread;
use crate::timers::{self, Timers};
use crate::tty::Tty;
use crate::vfs::{self, Credentials};

pub mod number;
mod threads;

use number::{Identity, Name, Role};
use threads::Threads;
pub use threads::{Order, leave, start_thread};

pub struct Process {
    /// Its number. Another process may get it once this one is gone and waited for: whoever comes
    /// back to a process later keeps [`Process::identity`], or a reference to it.
    pub id: u32,
    own: Name,
    /// The parent's ID; 0 if the kernel started the process (or it was orphaned without
    /// an init to take it). Only a number, but never an old one: a process that ends gives its
    /// children another parent before it gives up its number.
    parent: AtomicU32,
    /// The process group: inherited, changed by `setpgid` and `setsid`.
    group: Name,
    /// The session: inherited, changed by `setsid`.
    session: Name,
    /// The controlling terminal (inherited). It counts only while the terminal still belongs
    /// to this process's session: see [`controlling_tty`].
    pub controlling_tty: IrqMutex<Option<Arc<Tty>>>,
    /// Whether the process has called `execve` (its parent may no longer move it to another
    /// group, `setpgid` gives `EACCES`).
    executed: AtomicBool,
    /// That it stopped or continued, if `wait4` has not reported that yet. (Its end is in `exit`.)
    report: IrqMutex<Option<Change>>,
    /// Woken when the process is continued. (Whoever ends it wakes the threads themselves.)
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
    /// The current directory.
    pub cwd: IrqMutex<vfs::Path>,
    /// What `/` means to the process (`chroot`).
    pub root: IrqMutex<vfs::Path>,
    /// How much of some things it may use (`ulimit`).
    pub limits: IrqMutex<Limits>,
    /// Permission bits taken away from new files (`umask`).
    pub umask: AtomicU32,
    /// `None` once the process has exited.
    space: IrqMutex<Option<Arc<AddressSpace>>>,
    pub files: IrqMutex<FdTable>,
    /// How the process ended, once it has.
    exit: IrqMutex<Option<Exit>>,
    /// The same for descriptors of the process, which may outlive this record (`pidfd.rs`).
    pub life: Arc<Life>,
    /// The parent is gone and nobody will `wait4`: the process is removed when it exits.
    orphan: AtomicBool,
    /// Woken when a child exits (`wait4` waits here).
    children_changed: WaitQueue,
    /// This lock comes before that of `signals`, and that one before the threads' own.
    threads: IrqMutex<Threads>,
    /// Whether the threads have orders: see [`Process::order`].
    has_orders: AtomicBool,
    /// Woken when a thread has ended.
    thread_ended: WaitQueue,
    /// It no longer runs in the memory it was started with: a parent that lent it its own
    /// (`vfork`) can go on.
    memory_left: AtomicBool,
    left_memory: WaitQueue,
    pub signals: IrqMutex<Signals>,
    /// The alarms it has set, and other timers.
    pub timers: IrqMutex<Timers>,
    /// Whether it ever set one on its CPU time: only then the tick looks for them.
    pub has_cpu_timers: AtomicBool,
    /// The signal it wants when its parent ends (`PR_SET_PDEATHSIG`); 0: none.
    pub parent_death_signal: AtomicU8,
    /// Whether others of the same user may look into it (`PR_SET_DUMPABLE`).
    pub dumpable: AtomicBool,
    accounts: IrqMutex<Accounts>,
    /// The most memory it was seen to have, in bytes.
    largest_memory: AtomicU64,
}

/// What a process, or a thread, has used so far (`getrusage`).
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

/// What happened to a process, for its parent.
#[derive(Clone, Copy)]
pub enum Change {
    Ended(Exit),
    /// By this signal.
    Stopped(u8),
    Continued,
}

impl Change {
    /// The status word of `wait4`, as the `W*` macros decode it.
    pub fn wait_status(self) -> u32 {
        match self {
            Self::Ended(exit) => exit.wait_status(),
            Self::Stopped(signal) => u32::from(signal) << 8 | 0x7f,
            Self::Continued => 0xffff,
        }
    }

    /// The same in the two parts that `siginfo_t` has for it: `si_code` and `si_status`.
    pub fn code_and_status(self) -> (i32, i32) {
        match self {
            Self::Ended(Exit::Status(status)) => (code::CLD_EXITED, status.into()),
            Self::Ended(Exit::Signal(signal)) => (code::CLD_KILLED, signal.into()),
            Self::Stopped(signal) => (code::CLD_STOPPED, signal.into()),
            Self::Continued => (code::CLD_CONTINUED, signal::SIGCONT.into()),
        }
    }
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

    /// The name for a line in the log. It is the path of the program, so whoever started it has
    /// chosen it: it must not end the line and begin one that looks like the kernel's, or change
    /// the colours of the terminal.
    pub fn name_for_log(&self) -> String {
        const MOST: usize = 100;
        let name = self.name();
        name.chars()
            .take(MOST)
            .flat_map(char::escape_debug)
            .collect()
    }

    /// The main thread, whose ID is that of the process.
    pub fn main(&self) -> Arc<Thread> {
        self.threads.lock().list[0].clone()
    }

    /// The thread with ID `id`, if it is one of this process.
    pub fn thread(&self, id: u32) -> Option<Arc<Thread>> {
        let threads = self.threads.lock();
        threads
            .list
            .iter()
            .find(|thread| thread.id() == id)
            .cloned()
    }

    /// If it was started with `vfork`, lets the parent go on.
    fn leave_parents_memory(&self) {
        self.memory_left.store(true, Ordering::Release);
        self.left_memory.wake_all();
    }

    /// What counts as the process's user and group for others: those of its main thread.
    pub fn credentials(&self) -> Credentials {
        self.main().credentials.lock().clone()
    }

    /// Calls `look` with all its threads, the main one first (that one is there even after it
    /// has ended). Under a lock, without a copy: signals are also sent when there is no memory.
    pub fn with_threads<T>(&self, look: impl FnOnce(&[Arc<Thread>]) -> T) -> T {
        look(&self.threads.lock().list)
    }

    pub fn identity(&self) -> Identity {
        self.own.identity()
    }

    /// The numbers of its group and its session. As long as it is in the table they belong to
    /// nobody else, so two processes there with the same number are in the same group.
    pub fn group(&self) -> u32 {
        self.group.number()
    }

    pub fn session(&self) -> u32 {
        self.session.number()
    }

    /// The same for those who keep them for longer.
    pub fn group_identity(&self) -> Identity {
        self.group.identity()
    }

    pub fn session_identity(&self) -> Identity {
        self.session.identity()
    }

    /// Gives up its numbers, after it was taken out of the table: at once, and not when the
    /// last reference to the record goes. Its parent may be at the limit, and be waiting for
    /// this to start another one.
    fn give_up_numbers(&self) {
        self.group.give_up();
        self.session.give_up();
        self.main().number.give_up();
        self.own.give_up();
        // Last: whoever hears of this may count on the number being free.
        self.life.advance(Stage::Gone);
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
        // Before the lock below: this takes others.
        let (reading, faults) = {
            let threads = self.threads.lock();
            let (mut reading, mut faults) = (threads.past, threads.past_faults);
            for thread in &threads.list {
                reading.add(&thread.reading());
                faults += thread.faults.load(Ordering::Relaxed);
            }
            (reading, faults)
        };
        let mut accounts = self.accounts.lock();
        if let Some(last) = accounts.last {
            return last;
        }
        accounts.time = accounts.time.next(&reading);
        self.usage_of(accounts.time, &reading, faults)
    }

    /// Only what `thread` has used of it.
    pub fn usage_of_thread(&self, thread: &Thread) -> Usage {
        self.note_memory();
        let faults = thread.faults.load(Ordering::Relaxed);
        self.usage_of(thread.cpu_time(), &thread.reading(), faults)
    }

    fn usage_of(&self, time: Split, reading: &Reading, faults: u64) -> Usage {
        Usage {
            time,
            faults,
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

    /// A new process record with its main thread, not yet in the table.
    fn new(
        main: Thread,
        number: Role,
        parent: u32,
        group: Role,
        session: Role,
        name: String,
        space: Arc<AddressSpace>,
    ) -> Self {
        Self {
            id: number.identity().number(),
            own: Name::new(number),
            parent: AtomicU32::new(parent),
            group: Name::new(group),
            session: Name::new(session),
            controlling_tty: IrqMutex::new(None),
            executed: AtomicBool::new(false),
            report: IrqMutex::new(None),
            resumed: WaitQueue::new(),
            started: crate::time::monotonic(),
            executable: IrqMutex::new(None),
            arguments: IrqMutex::new(Arc::new(Strings::default())),
            environment: IrqMutex::new(Arc::new(Strings::default())),
            name: IrqMutex::new(name),
            cwd: IrqMutex::new(vfs::root()),
            root: IrqMutex::new(vfs::root()),
            limits: IrqMutex::new(Limits::new()),
            umask: AtomicU32::new(0o022),
            space: IrqMutex::new(Some(space)),
            files: IrqMutex::new(FdTable::default()),
            exit: IrqMutex::new(None),
            life: Arc::new(Life::new()),
            orphan: AtomicBool::new(false),
            children_changed: WaitQueue::new(),
            threads: IrqMutex::new(Threads::new(main)),
            has_orders: AtomicBool::new(false),
            thread_ended: WaitQueue::new(),
            memory_left: AtomicBool::new(false),
            left_memory: WaitQueue::new(),
            signals: IrqMutex::new(Signals::new()),
            timers: IrqMutex::new(Timers::default()),
            has_cpu_timers: AtomicBool::new(false),
            parent_death_signal: AtomicU8::new(0),
            dumpable: AtomicBool::new(true),
            accounts: IrqMutex::new(Accounts::default()),
            largest_memory: AtomicU64::new(0),
        }
    }
}

/// Every process that exists, zombies included, by ID.
static TABLE: IrqMutex<BTreeMap<u32, Arc<Process>>> = IrqMutex::new(BTreeMap::new());
/// The ID of init, once started (0: none).
static INIT: AtomicU32 = AtomicU32::new(0);
/// Woken when a process the kernel started (parent 0) exits.
static KERNEL_CHILDREN: WaitQueue = WaitQueue::new();

/// Takes a process out of the table: nobody can find it any more, and its number is free.
fn forget(table: &mut BTreeMap<u32, Arc<Process>>, id: u32) {
    // First out, then the number: nobody may get it while the old process can still be found.
    if let Some(process) = table.remove(&id) {
        process.give_up_numbers();
    }
}

/// The process of the running task, if it is a user task with one.
pub fn current() -> Option<Arc<Process>> {
    let task = task::current()?;
    let user = sched::record(&task).user.as_ref()?;
    Some(user.process.clone())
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
    let number = number::allocate()?;
    let main = Thread::new(number.clone());
    main.set_name(file_name(path));
    // A process started by the kernel leads its own session and group, as init does.
    let (group, session) = (number.clone(), number.clone());
    let space = image.space.clone();
    let process = Process::new(main, number, 0, group, session, String::from(path), space);
    *process.files.lock() = files;
    *process.executable.lock() = image.executable;
    *process.arguments.lock() = image.arguments;
    *process.environment.lock() = image.environment;
    process.executed.store(true, Ordering::Relaxed);
    let user = main_thread_of(Arc::new(process));
    let process = user.process.clone();
    let (entry, stack) = (image.entry, image.stack_pointer);
    let tables = image.space.tables.clone();
    let task = sched::user_task("user", tables, entry, stack, Some(user));
    start(&process, task.ok_or(ENOMEM)?);
    Ok(process)
}

/// The name of a program in its path: what `ps` shows.
fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn main_thread_of(process: Arc<Process>) -> UserThread {
    let thread = process.main();
    UserThread { process, thread }
}

/// Puts a new process into the table and lets its main thread run. In this order, so whoever
/// finds the process can already send it signals.
fn start(process: &Arc<Process>, task: Arc<task::Task>) {
    process.main().set_task(&task);
    let old = TABLE.lock().insert(process.id, process.clone());
    debug_assert!(old.is_none(), "two processes have number {}", process.id);
    sched::enqueue(task);
}

/// Makes `process` the init process: orphans go to it, and its end is a kernel panic.
pub fn set_init(process: &Process) {
    INIT.store(process.id, Ordering::Relaxed);
}

/// How many processes and threads there are, zombies too: each may need some of the reserve.
fn tasks() -> usize {
    TABLE.lock().len() + threads::others()
}

/// What `clone` is asked for, apart from the kind of thing it makes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Request {
    /// The new process runs in the memory of the caller's (`CLONE_VM`).
    pub share_memory: bool,
    /// The caller waits until it does so no more (`CLONE_VFORK`).
    pub wait: bool,
    /// Signals with a handler get their default action (`CLONE_CLEAR_SIGHAND`).
    pub reset_handlers: bool,
    pub differences: Differences,
    /// Where to write its ID: in the caller's memory, and in its own.
    pub id_for_parent: Option<u64>,
    pub id_for_child: Option<u64>,
    /// Where to write a descriptor of the new process (`CLONE_PIDFD`).
    pub descriptor: Option<u64>,
    /// See [`Thread::clear_at_end`].
    pub clear_at_end: Option<u64>,
}

/// `fork`: a copy of `parent` with one thread, a copy of `caller`, that continues from
/// `context` with 0 as the result, and otherwise as `request` says. Returns the child's ID.
///
/// `EAGAIN` when there are as many processes as there may be, `ENOMEM` when memory is short,
/// as on Linux; nothing has changed then.
pub fn fork(
    parent: &Arc<Process>,
    caller: &Thread,
    context: &UserContext,
    request: &Request,
) -> Result<u32, Errno> {
    if tasks() >= pressure::process_limit() {
        return Err(EAGAIN);
    }
    pressure::check()?;
    let number = number::allocate()?;
    let reserve = pressure::reserve_for(Some(parent));
    let space = match request.share_memory {
        true => parent.space()?.share(),
        false => parent.space()?.fork(reserve)?,
    };
    // From here on nobody else can get these numbers, whatever happens to the parent.
    let group = parent.group.role().ok_or(ESRCH)?;
    let session = parent.session.role().ok_or(ESRCH)?;
    let main = caller.copy(number.clone());
    if request.share_memory && !request.wait {
        // Both would use it at the same time.
        main.signals.lock().alternate_stack = AlternateStack::default();
    }
    let clear_at_end = request.clear_at_end.unwrap_or(0);
    main.clear_at_end.store(clear_at_end, Ordering::Relaxed);
    let child = Process::new(
        main,
        number,
        parent.id,
        group,
        session,
        parent.name(),
        space.clone(),
    );
    *child.controlling_tty.lock() = parent.controlling_tty.lock().clone();
    *child.executable.lock() = parent.executable.lock().clone();
    *child.arguments.lock() = parent.arguments.lock().clone();
    *child.environment.lock() = parent.environment.lock().clone();
    *child.files.lock() = parent.files.lock().clone();
    *child.cwd.lock() = parent.cwd.lock().clone();
    *child.root.lock() = parent.root.lock().clone();
    *child.limits.lock() = parent.limits.lock().clone();
    child
        .umask
        .store(parent.umask.load(Ordering::Relaxed), Ordering::Relaxed);
    child
        .dumpable
        .store(parent.dumpable.load(Ordering::Relaxed), Ordering::Relaxed);
    let mut signals = parent.signals.lock().for_child();
    if request.reset_handlers {
        signals.reset_handlers();
    }
    *child.signals.lock() = signals;
    // As on Linux, nobody is told when the ID cannot be written there.
    if let Some(address) = request.id_for_child {
        let _ = store(&space, address, &child.id.to_le_bytes(), reserve);
    }
    let child = Arc::new(child);
    let user = main_thread_of(child.clone());
    let tables = space.tables.clone();
    // The last two things that can fail, before anyone can find the child.
    let task = sched::fork_task(tables, context, request.differences, user, reserve)
        .ok_or(ENOMEM)
        .and_then(|task| match request.descriptor {
            Some(address) => give_descriptor(parent, &child, address).map(|()| task),
            None => Ok(task),
        });
    let task = match task {
        Ok(task) => task,
        Err(error) => {
            space.leave();
            return Err(error);
        }
    };
    if let Some(address) = request.id_for_parent {
        let _ = write_user(address, &child.id.to_le_bytes());
    }
    start(&child, task);
    if request.wait {
        // Not for signals, only if this thread is to end: the child uses its stack.
        child.left_memory.wait_until(|| {
            let left = child.memory_left.load(Ordering::Acquire);
            (left || parent.order(caller) == Order::End).then_some(())
        });
    }
    Ok(child.id)
}

/// Gives `process` a descriptor of `child`, and writes its number to `address`.
fn give_descriptor(process: &Process, child: &Process, address: u64) -> Result<(), Errno> {
    let file = OpenFile::new(ProcessFile::new(child), 0);
    let descriptor = Descriptor {
        file: file.clone(),
        close_on_exec: true,
    };
    let fd = process.files.lock().insert(descriptor, 0)?;
    write_user(address, &(fd as u32).to_le_bytes()).inspect_err(|_| {
        // Unless another thread has closed it and uses the number for something else.
        let mut table = process.files.lock();
        let ours = table.get(fd).is_ok_and(|it| Arc::ptr_eq(&it.file, &file));
        let removed = ours.then(|| table.remove(fd));
        drop(table);
        drop(removed);
    })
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

/// `execve`: replaces the program of the current process, whose running thread is `thread`. On
/// success the caller's context starts the new program, and `thread` is the only one; on failure
/// nothing has changed.
pub fn exec(
    process: &Process,
    thread: &Arc<Thread>,
    context: &mut UserContext,
    path: &str,
    arguments: Strings,
    environment: Strings,
) -> Result<(), Errno> {
    pressure::check()?;
    let cwd = process.cwd.lock().clone();
    let credentials = thread.credentials.lock().clone();
    let image = load_program(&cwd, &credentials, path, arguments, environment)?;
    process.become_only_thread(thread)?;
    // From here on nothing can fail: the old program is gone.
    futex::leave_behind(process, thread);
    process.note_memory();
    timers::delete_all(process, true);
    process.dumpable.store(true, Ordering::Relaxed);
    let old = process.space.lock().replace(image.space.clone());
    *process.name.lock() = String::from(path);
    thread.set_name(file_name(path));
    let old_program = core::mem::replace(&mut *process.executable.lock(), image.executable);
    drop(old_program);
    *process.arguments.lock() = image.arguments;
    *process.environment.lock() = image.environment;
    process.executed.store(true, Ordering::Relaxed);
    task::replace_space(image.space.tables.clone());
    if let Some(old) = old {
        old.leave();
    }
    process.leave_parents_memory();
    task::set_fs_base(0).expect("0 is a user address");
    task::reset_fpu();
    let closed = process.files.lock().take_close_on_exec();
    drop(closed);
    process.signals.lock().reset_handlers();
    // It was in the old program's memory.
    thread.signals.lock().alternate_stack = AlternateStack::default();
    // The effective IDs become the saved ones (`man 2 execve`): the new program may switch
    // back to them, but not to IDs only the old program had kept. Set-user-ID and
    // set-group-ID bits of the file are not honoured yet, so the effective IDs stay.
    {
        let mut credentials = thread.credentials.lock();
        credentials.saved_user = credentials.effective_user;
        credentials.saved_group = credentials.effective_group;
    }
    context.start_program(image.entry, image.stack_pointer);
    Ok(())
}

/// Ends the current process, with its last thread: releases its memory and files, hands its
/// children to init, tells its parent (`SIGCHLD`), and ends the task. The process stays a zombie
/// until reaped, unless the parent said it will not reap (`SIGCHLD` ignored, or `SA_NOCLDWAIT`).
///
/// It takes the caller's `Arc`: see [`leave`].
fn exit(process: Arc<Process>, exit: Exit) -> ! {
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
    if let Some(space) = space {
        space.leave();
    }
    process.leave_parents_memory();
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
            forget(&mut table, child_id);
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
            forget(&mut table, id);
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
    process.life.advance(Stage::Ended);
    match parent {
        Some(parent) => {
            let info = signal::child_info(&process, Change::Ended(exit));
            signal::send(&parent, SIGCHLD, info);
            parent.children_changed.wake_all();
        }
        None => KERNEL_CHILDREN.wake_all(),
    }
    // The record lives on while the table (a zombie) or the scheduler's record of the task
    // holds it.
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

/// Which children `wait` waits for. Not by number: while it sleeps, another thread may wait for
/// the same child, and a new one get its number.
#[derive(Clone, Copy)]
pub enum Selector {
    Any,
    Process(Identity),
    Group(Identity),
}

impl Selector {
    /// The process that has number `id` now. `ECHILD` if there is none.
    pub fn process(id: u32) -> Result<Self, Errno> {
        let table = TABLE.lock();
        let process = table.get(&id).ok_or(ECHILD)?;
        Ok(Self::Process(process.identity()))
    }

    /// The same for the group that has number `id`.
    pub fn group(id: u32) -> Result<Self, Errno> {
        let table = TABLE.lock();
        let member = table.values().find(|process| process.group() == id);
        Ok(Self::Group(member.ok_or(ECHILD)?.group_identity()))
    }
}

/// What `wait` looks for, and how.
#[derive(Clone, Copy, Default)]
pub struct WaitFor {
    /// Children that ended (`WEXITED`), stopped (`WSTOPPED`), continued (`WCONTINUED`).
    pub ended: bool,
    pub stopped: bool,
    pub continued: bool,
    /// Only look: the next call finds the same (`WNOWAIT`).
    pub keep: bool,
    /// Do not wait if nothing has happened yet (`WNOHANG`).
    pub no_hang: bool,
}

/// What `wait` found.
pub struct Found {
    pub child: u32,
    /// Its real user.
    pub user: u32,
    pub change: Change,
    /// What it used, and its own children.
    pub usage: Usage,
}

/// `wait4` and `waitid`: waits until something happens to a child of `process` that matches
/// `selector`. A child that has ended is then removed from the table. `None` if nothing happened
/// and the caller does not want to wait; `ECHILD` if there is no child to wait for. A signal ends
/// the wait (`ERESTARTSYS`).
pub fn wait(
    process: &Process,
    selector: Selector,
    options: WaitFor,
) -> Result<Option<Found>, Errno> {
    process.children_changed.wait_interruptible(|| {
        let mut table = TABLE.lock();
        let matches = |child: &Process| {
            child.parent() == process.id
                && match selector {
                    Selector::Any => true,
                    Selector::Process(process) => child.identity() == process,
                    Selector::Group(group) => child.group_identity() == group,
                }
        };
        let mut any = false;
        let mut found = None;
        for child in table.values() {
            if !matches(child) {
                continue;
            }
            if let Some(exit) = child.exit() {
                if options.ended {
                    found = Some((child.clone(), Change::Ended(exit)));
                    break;
                }
                // Nothing else will happen to it, so it is not worth waiting for.
                continue;
            }
            any = true;
            let mut report = child.report.lock();
            let change = match *report {
                Some(change @ Change::Stopped(_)) if options.stopped => change,
                Some(change @ Change::Continued) if options.continued => change,
                _ => continue,
            };
            if !options.keep {
                *report = None;
            }
            found = Some((child.clone(), change));
            break;
        }
        match found {
            Some((child, change)) => {
                let mut usage = child.usage();
                usage.add(&child.children_usage());
                if matches!(change, Change::Ended(_)) && !options.keep {
                    forget(&mut table, child.id);
                    process.accounts.lock().children.add(&usage);
                }
                Some(Ok(Some(Found {
                    child: child.id,
                    user: child.credentials().user,
                    change,
                    usage,
                })))
            }
            None if !any => Some(Err(ECHILD)),
            None if options.no_hang => Some(Ok(None)),
            None => None,
        }
    })?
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
    table
        .values()
        .any(|member| member.group() == group && member.exit().is_none() && member.is_stopped())
}

/// The groups that `exiting`'s exit leaves orphaned with stopped members (Linux's
/// `kill_orphaned_pgrp`): its own group, if its parent was that group's link to the
/// session, and the groups of its children (already given to their new parent). Not their numbers:
/// the signals are sent when the table is free again.
fn hang_up_orphans(
    table: &BTreeMap<u32, Arc<Process>>,
    exiting: &Process,
    children: &[u32],
    groups: &mut Vec<Identity>,
) {
    let mut candidates = Vec::new();
    if let Some(parent) = table.get(&exiting.parent())
        && parent.group() != exiting.group()
        && parent.session() == exiting.session()
        && orphaned_in(table, exiting.group(), Some(exiting.id))
    {
        candidates.push(exiting.group_identity());
    }
    for child in children.iter().filter_map(|id| table.get(id)) {
        if child.group() != exiting.group()
            && child.session() == exiting.session()
            && orphaned_in(table, child.group(), None)
        {
            candidates.push(child.group_identity());
        }
    }
    for group in candidates {
        if !groups.contains(&group) && has_stopped_members(table, group.number()) {
            groups.push(group);
        }
    }
}

/// The controlling terminal of `process`, if it has one that still belongs to its session.
pub fn controlling_tty(process: &Process) -> Option<Arc<Tty>> {
    let tty = process.controlling_tty.lock().clone()?;
    (tty.session() == Some(process.session_identity())).then_some(tty)
}

/// The process with ID `id` (zombies too).
pub fn find(id: u32) -> Option<Arc<Process>> {
    TABLE.lock().get(&id).cloned()
}

/// The process that `identity` was taken from, if it still exists.
pub fn find_again(identity: Identity) -> Option<Arc<Process>> {
    find(identity.number()).filter(|process| process.identity() == identity)
}

/// The thread with ID `id`, and its process.
pub fn find_thread(id: u32) -> Option<UserThread> {
    let table = TABLE.lock();
    if let Some(process) = table.get(&id) {
        return Some(main_thread_of(process.clone()));
    }
    table.values().find_map(|process| {
        Some(UserThread {
            process: process.clone(),
            thread: process.thread(id)?,
        })
    })
}

/// `setsid`: `process` starts a new session and group, both with its own ID, without a
/// controlling terminal. `EPERM` if it already leads a group (its ID would then name two
/// groups).
pub fn new_session(process: &Process) -> Result<u32, Errno> {
    let table = TABLE.lock();
    if table.values().any(|other| other.group() == process.id) {
        return Err(EPERM);
    }
    let own = || process.own.role().ok_or(ESRCH);
    process.group.change(own()?);
    process.session.change(own()?);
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
    let role = if group == process.id {
        process.own.role()
    } else {
        table
            .values()
            .find(|other| other.group() == group && other.session() == caller.session())
            .and_then(|member| member.group.role())
    };
    process.group.change(role.ok_or(EPERM)?);
    Ok(())
}

/// The group with number `group`, if it is one of session `session`: `ESRCH` if there is no such
/// group, `EPERM` if it is in another session. (All members of a group are in the same one.)
pub fn group_in_session(group: u32, session: u32) -> Result<Identity, Errno> {
    let table = TABLE.lock();
    let member = table.values().find(|other| other.group() == group);
    let member = member.ok_or(ESRCH)?;
    match member.session() == session {
        true => Ok(member.group_identity()),
        false => Err(EPERM),
    }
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
    forget(&mut TABLE.lock(), process.id);
    exit
}
