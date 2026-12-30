// SPDX-License-Identifier: GPL-2.0-only

//! The scheduler: which task runs next, and tasks that wait (block) and end. Round-robin —
//! every task gets one time slice (one timer tick) in turn. All CPUs share one run queue, so
//! a task may continue on a different CPU after every tick. The mechanism (task stacks, the
//! context switch, making sure two CPUs never run the same task) is in `ochra_frame::task`.
//!
//! Every CPU also has its own idle task, which is never in the queue: a CPU runs it only when
//! the queue is empty, and leaves it as soon as there is work. A wake-up that queues a task
//! while some CPU idles sends that CPU an IPI, so the task runs at once instead of at that
//! CPU's next timer tick (as Linux's reschedule IPI).
//!
//! Every task has a [`Record`] with its scheduling state. All state changes happen
//! under the run queue lock, so they are seen in one order by every CPU:
//!
//! ```text
//!            schedule()               wait queue: prepare_sleep()      block()
//!   Ready <-------------> Running ------------------------> Sleeping ---------> Blocked
//!     ^ ^     picked                ^   wake() before block()  |                    |
//!     | |                           +--------------------------+                    |
//!     | +---------------------- schedule(): preempted ---------+                    |
//!     +---------------------------------- wake(): back into the queue --------------+
//! ```
//!
//! "Sleeping" means: about to block, but still running. A wake-up that comes in that window
//! (from another CPU, or an interrupt) simply cancels the sleep, so it is never lost; a
//! timer tick in that window queues the task as if it had been woken. A task registers in
//! wait queues only once it is sleeping, so no wake-up can reach it before then. Only a
//! "Blocked" task is off the CPU and out of the queue; waking it puts it back in the queue,
//! and `task::switch_to` makes the next CPU wait until the old one has really left it.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use log::debug;
use ochra_frame::arch::{apic, interrupts};
use ochra_frame::cpu_local;
use ochra_frame::mm::frames::Reserve;
use ochra_frame::mm::user::UserSpace;
use ochra_frame::sync::{IrqMutex, TryMutex, TryMutexGuard};
use ochra_frame::task::{self, Differences, Task};

use crate::cpu_time::{Leaving, Reading, Stopwatch};
use crate::epoll::Watch;
use crate::errno::{ERESTARTSYS, Errno};
use crate::file::events;
use crate::process::Process;
use crate::thread::Thread;

/// The scheduler's record of a task.
pub struct Record {
    /// One of the `state` constants; changed only under the `RUN_QUEUE` lock.
    state: AtomicU8,
    /// The thread that the task runs (`None` for kernel tasks).
    pub user: Option<UserThread>,
    /// A CPU's idle task: never queued, never blocks.
    idle: bool,
    /// How long a kernel task has run; a thread has its own (see [`Record::stopwatch`]).
    kernel_time: Stopwatch,
}

/// A thread and the process it belongs to.
#[derive(Clone)]
pub struct UserThread {
    pub process: Arc<Process>,
    pub thread: Arc<Thread>,
}

mod state {
    pub const RUNNING: u8 = 0;
    pub const READY: u8 = 1;
    pub const SLEEPING: u8 = 2;
    pub const BLOCKED: u8 = 3;
    pub const EXITED: u8 = 4;
}

impl Record {
    fn new(user: Option<UserThread>) -> Arc<Self> {
        Self::with(user, false)
    }

    fn with(user: Option<UserThread>, idle: bool) -> Arc<Self> {
        Arc::new(Self {
            // Becomes `READY` when queued.
            state: AtomicU8::new(state::READY),
            user,
            idle,
            kernel_time: Stopwatch::default(),
        })
    }

    fn stopwatch(&self) -> &Stopwatch {
        match &self.user {
            Some(user) => &user.thread.stopwatch,
            None => &self.kernel_time,
        }
    }
}

/// The scheduler's record of `task`.
pub fn record(task: &Task) -> &Record {
    task.data()
        .and_then(|data| data.downcast_ref::<Record>())
        .expect("every task is created by the scheduler, with a Record")
}

/// The interrupt vector of the reschedule IPI, sent to an idle CPU when there is work.
pub const RESCHEDULE_VECTOR: u8 = 0x31;

/// Tasks waiting for a CPU, and what the scheduler knows about every CPU. One lock for both:
/// whether a CPU idles changes together with the queue.
struct RunQueue {
    /// Tasks waiting for a CPU, in the order they will get it. Neither the running tasks nor
    /// the idle tasks are here.
    ready: VecDeque<Arc<Task>>,
    /// Indexed by the CPU's logical index; made by [`init`], filled in by
    /// [`spawn_idle_tasks`] and [`start`].
    cpus: Vec<Cpu>,
}

#[derive(Default)]
struct Cpu {
    /// Runs when the queue is empty.
    idle: Option<Arc<Task>>,
    apic_id: u32,
    /// Runs its idle task and has not been sent a reschedule IPI since: it may be sent one.
    can_kick: bool,
}

impl RunQueue {
    /// The task CPU `cpu` runs next: the first one in the queue, or its idle task. Marks it
    /// running. `leaving` is the one that had the CPU, and why it goes.
    fn next(&mut self, cpu: usize, leaving: Option<(&Record, Leaving)>) -> Arc<Task> {
        let now = crate::time::monotonic();
        if let Some((leaving, why)) = leaving {
            leaving.stopwatch().stop(now, why);
        }
        let slot = &mut self.cpus[cpu];
        let next = match self.ready.pop_front() {
            Some(task) => {
                slot.can_kick = false;
                task
            }
            None => {
                slot.can_kick = true;
                slot.idle
                    .clone()
                    .expect("sched::spawn_idle_tasks gives every CPU an idle task")
            }
        };
        let record = record(&next);
        record.state.store(state::RUNNING, Ordering::Relaxed);
        record.stopwatch().start(now);
        next
    }

    /// An idle CPU to send a reschedule IPI to (its APIC ID), if there is one. It will not be
    /// picked again until it has looked at the queue.
    fn kick_idle_cpu(&mut self) -> Option<u32> {
        let cpu = self.cpus.iter_mut().find(|cpu| cpu.can_kick)?;
        cpu.can_kick = false;
        Some(cpu.apic_id)
    }
}

static RUN_QUEUE: IrqMutex<RunQueue> = IrqMutex::new(RunQueue {
    ready: VecDeque::new(),
    cpus: Vec::new(),
});

/// Puts a new task at the end of the queue.
pub fn enqueue(task: Arc<Task>) {
    let kick = {
        let mut queue = RUN_QUEUE.lock();
        queue.ready.push_back(task);
        queue.kick_idle_cpu()
    };
    if let Some(apic_id) = kick {
        apic::send_to(apic_id, RESCHEDULE_VECTOR);
    }
}

/// Creates a kernel task and puts it at the end of the queue. The kernel's own tasks start
/// at boot, when there is memory for them.
pub fn spawn(name: &'static str, entry: fn() -> !) {
    let task = task::spawn(name, entry, Some(Record::new(None)));
    enqueue(task.expect("out of memory for a kernel task"));
}

/// Creates a user task (see `task::spawn_user`) that runs `user`, for the caller to
/// [`enqueue`]. `None` if there is no memory for its kernel stack.
pub fn user_task(
    name: &'static str,
    space: Arc<UserSpace>,
    entry: u64,
    stack: u64,
    user: Option<UserThread>,
) -> Option<Arc<Task>> {
    task::spawn_user(name, space, entry, stack, Some(Record::new(user)))
}

/// The same for a forked process or a new thread (see `task::fork_user`).
pub fn fork_task(
    space: Arc<UserSpace>,
    context: &ochra_frame::user_mode::UserContext,
    differences: Differences,
    user: UserThread,
    reserve: Reserve,
) -> Option<Arc<Task>> {
    let record = Record::new(Some(user));
    task::fork_user("user", space, context, differences, Some(record), reserve)
}

/// What `stopwatch` shows now.
pub fn read(stopwatch: &Stopwatch) -> Reading {
    // The lock: another CPU may be about to stop it.
    let _queue = RUN_QUEUE.lock();
    stopwatch.read(crate::time::monotonic())
}

/// Nanoseconds the CPUs had nothing to do, all of them together.
pub fn idle_time() -> u64 {
    let queue = RUN_QUEUE.lock();
    let now = crate::time::monotonic();
    let idle = queue.cpus.iter().filter_map(|cpu| cpu.idle.as_ref());
    idle.map(|task| record(task).stopwatch().read(now).ran)
        .sum()
}

/// A timer tick, which interrupted this CPU in user mode or in the kernel.
pub fn count_tick(user_mode: bool) {
    if let Some(current) = task::current() {
        let record = record(&current);
        record.stopwatch().tick(user_mode);
        if let Some(user) = &record.user {
            crate::timers::check_cpu_timers(&user.process);
        }
    }
}

/// Whether the code runs in a task (and so may sleep), rather than on the boot path before
/// the scheduler starts.
pub fn in_task() -> bool {
    task::current().is_some()
}

/// Set by the boot CPU once the first tasks are queued; the other CPUs wait for it.
static READY: AtomicBool = AtomicBool::new(false);

/// Makes room for `cpus` CPUs. Call once, on the boot CPU, before the other CPUs start: from
/// then on the scheduler's records never grow, so the other CPUs do not allocate while
/// they start (the boot self-tests count frames and heap bytes meanwhile).
pub fn init(cpus: u32) {
    RUN_QUEUE
        .lock()
        .cpus
        .resize_with(cpus as usize, Cpu::default);
}

/// Creates one idle task per CPU, running `idle`: it runs when there is nothing else to do,
/// and should sleep until the next interrupt (a task queued meanwhile comes with a reschedule
/// IPI). Call once, on the boot CPU, before [`start`].
pub fn spawn_idle_tasks(idle: fn() -> !) {
    let cpus = RUN_QUEUE.lock().cpus.len();
    let tasks: Vec<Arc<Task>> = (0..cpus)
        .map(|_| {
            task::spawn("idle", idle, Some(Record::with(None, true)))
                .expect("out of memory for an idle task")
        })
        .collect();
    let mut queue = RUN_QUEUE.lock();
    for (cpu, task) in queue.cpus.iter_mut().zip(tasks) {
        cpu.idle = Some(task);
    }
}

/// Starts scheduling on this CPU: runs the first queued task (or its idle task), and the
/// caller's code never continues. The boot CPU calls it once the first tasks are queued; the
/// other CPUs call it right away and wait (taking interrupts) until the boot CPU gets here.
pub fn start(boot_cpu: bool) -> ! {
    let cpu = cpu_local::cpu_index() as usize;
    RUN_QUEUE.lock().cpus[cpu].apic_id = cpu_local::apic_id();
    if boot_cpu {
        interrupts::set_handler(RESCHEDULE_VECTOR, |_| schedule());
        READY.store(true, Ordering::Release);
    }
    while !READY.load(Ordering::Acquire) {
        interrupts::wait();
    }
    // Interrupts off until the task runs: a tick in between would find no current task and
    // do nothing, but the popped task must not wait outside the queue for long.
    interrupts::disable();
    let first = RUN_QUEUE.lock().next(cpu, None);
    task::start(first)
}

/// Gives the CPU to the next task in the queue, if there is one. Called on every timer tick,
/// by the reschedule IPI, and by `sched_yield`.
pub fn schedule() {
    // Interrupts stay off from looking at the current task until the switch: a timer tick in
    // between would queue the current task twice.
    let were_enabled = interrupts::disable();
    if let Some(current) = task::current() {
        let next = {
            let mut queue = RUN_QUEUE.lock();
            let cpu = cpu_local::cpu_index() as usize;
            let record = record(&current);
            match record.state.load(Ordering::Relaxed) {
                // Nothing else to run: go on (an idle CPU may be sent an IPI again).
                state::RUNNING | state::SLEEPING if queue.ready.is_empty() => {
                    if record.idle {
                        queue.cpus[cpu].can_kick = true;
                    }
                    None
                }
                // A sleeping task is preempted like a running one, never blocked here: it may
                // not have checked its condition yet since it registered, and an event that
                // came before the registration would then never wake it (Linux keeps a
                // preempted task on the run queue too). Back on a CPU, it finds itself
                // running, so `block` returns and the wait checks again.
                state::RUNNING | state::SLEEPING => {
                    record.state.store(state::READY, Ordering::Relaxed);
                    if !record.idle {
                        queue.ready.push_back(current.clone());
                    }
                    Some(queue.next(cpu, Some((record, Leaving::Preempted))))
                }
                _ => None,
            }
        };
        drop(current);
        // The queue lock is released before switching: the next task will need it.
        if let Some(next) = next {
            task::switch_to(next);
        }
    }
    if were_enabled {
        interrupts::enable();
    }
}

/// The current task is about to block: from now on a [`wake`] cancels the block.
fn prepare_sleep(current: &Task) {
    let _queue = RUN_QUEUE.lock();
    record(current)
        .state
        .store(state::SLEEPING, Ordering::Relaxed);
}

/// The reason to block went away before blocking: keep running.
fn cancel_sleep(current: &Task) {
    let _queue = RUN_QUEUE.lock();
    let record = record(current);
    if record.state.load(Ordering::Relaxed) == state::SLEEPING {
        record.state.store(state::RUNNING, Ordering::Relaxed);
    }
}

/// Leaves the CPU until [`wake`], unless a wake-up already came since [`prepare_sleep`].
fn block(current: &Task) {
    let were_enabled = interrupts::disable();
    let next = {
        let mut queue = RUN_QUEUE.lock();
        let record = record(current);
        (record.state.load(Ordering::Relaxed) == state::SLEEPING).then(|| {
            record.state.store(state::BLOCKED, Ordering::Relaxed);
            let cpu = cpu_local::cpu_index() as usize;
            queue.next(cpu, Some((record, Leaving::ToWait)))
        })
    };
    if let Some(next) = next {
        task::switch_to(next);
    }
    if were_enabled {
        interrupts::enable();
    }
}

/// Makes `task` run again if it sleeps or is blocked. May be called from any CPU and from
/// interrupt handlers.
pub fn wake(task: &Arc<Task>) {
    let kick = {
        let mut queue = RUN_QUEUE.lock();
        let record = record(task);
        match record.state.load(Ordering::Relaxed) {
            state::SLEEPING => {
                record.state.store(state::RUNNING, Ordering::Relaxed);
                None
            }
            state::BLOCKED => {
                record.state.store(state::READY, Ordering::Relaxed);
                queue.ready.push_back(task.clone());
                queue.kick_idle_cpu()
            }
            _ => None,
        }
    };
    // After the lock: the IPI's handler on the other CPU takes it at once.
    if let Some(apic_id) = kick {
        apic::send_to(apic_id, RESCHEDULE_VECTOR);
    }
}

/// The most of its kernel stack any task that has ended used, in bytes.
static DEEPEST_STACK: AtomicU64 = AtomicU64::new(0);

/// Logs how much of its kernel stack the current task used, if that is more than any task
/// before. A stack that is too small shows only when it overflows (the guard page then stops
/// the kernel), so `cargo xtask test` checks these numbers for a margin.
fn measure_stack() {
    let used = task::stack_use();
    if DEEPEST_STACK.fetch_max(used.deepest, Ordering::Relaxed) < used.deepest {
        debug!(
            "kernel stack: at most {} of {} bytes used so far",
            used.deepest, used.size
        );
    }
}

/// Ends the current task: it never runs again, and is freed once it has left the CPU.
pub fn exit_current() -> ! {
    measure_stack();
    interrupts::disable();
    let current = task::current().expect("a task is running");
    let next = {
        let mut queue = RUN_QUEUE.lock();
        let record = record(&current);
        record.state.store(state::EXITED, Ordering::Relaxed);
        let cpu = cpu_local::cpu_index() as usize;
        queue.next(cpu, Some((record, Leaving::ToWait)))
    };
    drop(current);
    task::exit_to(next)
}

/// Tasks waiting for something (data in a pipe, a child to exit…), and the watches of epolls
/// that are to hear of it.
///
/// The waiter checks its condition, marks itself sleeping, registers, and checks again
/// before it blocks; whoever makes the condition true does so *before* calling
/// [`WaitQueue::wake_all`]. So a wake-up can never fall between the check and the block
/// (see [`wait_any`]).
///
/// A wake-up may come from an interrupt handler, and from within another one (a file wakes an
/// epoll, which wakes the epoll that watches it). So it only looks at what is in the queue,
/// under the queue's lock: it allocates nothing, and it neither takes nor drops a reference to
/// a task or a watch, whose end may be work (a task's kernel stack is unmapped on every CPU).
/// Whoever put something into a queue takes it out, and once that is done, no wake-up is using
/// it any more: `docs/events.md`.
pub struct WaitQueue {
    waiting: IrqMutex<Waiting>,
}

struct Waiting {
    tasks: Vec<Arc<Task>>,
    /// By their addresses: a file can have very many, and each is to be found quickly.
    watches: BTreeMap<usize, Arc<Watch>>,
}

impl WaitQueue {
    pub const fn new() -> Self {
        Self {
            waiting: IrqMutex::new(Waiting {
                tasks: Vec::new(),
                watches: BTreeMap::new(),
            }),
        }
    }

    /// Blocks until `ready` returns `Some`, and returns that. `ready` runs again after every
    /// wake-up (which may be for someone else's reason).
    pub fn wait_until<T>(&self, mut ready: impl FnMut() -> Option<T>) -> T {
        loop {
            if let Some(value) = ready() {
                return value;
            }
            let current = task::current().expect("only tasks wait");
            // Sleeping *before* registering: see `wait_any`.
            prepare_sleep(&current);
            self.register(&current);
            if let Some(value) = ready() {
                cancel_sleep(&current);
                self.remove(&current);
                return value;
            }
            block(&current);
            self.remove(&current);
        }
    }

    /// Like [`wait_until`](Self::wait_until), but gives up with `ERESTARTSYS` when a signal
    /// is to be delivered to the current process: the syscall then ends (and may be run
    /// again, see `signal::on_return`). `signal::send` wakes the task itself, so a signal
    /// that comes while it waits is never missed.
    pub fn wait_interruptible<T>(&self, mut ready: impl FnMut() -> Option<T>) -> Result<T, Errno> {
        self.wait_until(|| match ready() {
            Some(value) => Some(Ok(value)),
            None if crate::signal::interrupted() => Some(Err(ERESTARTSYS)),
            None => None,
        })
    }

    fn register(&self, task: &Arc<Task>) {
        self.waiting.lock().tasks.push(task.clone());
    }

    /// Wakes every waiter: anything may have changed.
    pub fn wake_all(&self) {
        self.wake_for(events::ANY);
    }

    /// Wakes every waiter because of `events`, as `poll` calls them. The tasks look for
    /// themselves; a watch hears of it only if it asked for one of these.
    pub fn wake_for(&self, events: u32) {
        let waiting = self.waiting.lock();
        for task in &waiting.tasks {
            wake(task);
        }
        for watch in waiting.watches.values() {
            watch.notify(events);
        }
    }

    fn remove(&self, task: &Arc<Task>) {
        let mut waiting = self.waiting.lock();
        waiting.tasks.retain(|waiter| !Arc::ptr_eq(waiter, task));
        if waiting.tasks.is_empty() {
            // An empty queue keeps no memory.
            waiting.tasks = Vec::new();
        }
    }

    /// From now on `watch` hears of every wake-up, until [`remove_watch`](Self::remove_watch).
    pub fn add_watch(&self, watch: &Arc<Watch>) {
        let mut waiting = self.waiting.lock();
        waiting.watches.insert(watch.address(), watch.clone());
    }

    /// Takes `watch` out. When this returns, no wake-up is telling it anything, nor will.
    pub fn remove_watch(&self, watch: &Arc<Watch>) {
        let removed = self.waiting.lock().watches.remove(&watch.address());
        // Outside the lock, and never the last one: the caller has one too.
        drop(removed);
    }
}

/// Blocks until `ready` returns `Some`, waiting in all of `queues` at once (`poll`, a read
/// with a timeout): a wake-up from any of them makes `ready` run again.
///
/// The task is registered in every queue *before* `ready` runs, so an event that comes
/// while the registration goes on is never lost: either `ready` sees it, or the event's
/// `wake_all` finds the task in its queue and cancels the sleep.
///
/// It stays registered until it takes itself out, however often it is woken: where the
/// condition can be taken back by someone else before `ready` runs (a lock another task
/// grabs), the next wake-up finds it, too.
///
/// `ready` may itself wait for something else (a [`Mutex`]). The task then comes back from it
/// awake, so it does not block here but looks once more.
pub fn wait_any<T>(queues: &[&WaitQueue], mut ready: impl FnMut() -> Option<T>) -> T {
    let current = task::current().expect("only tasks wait");
    loop {
        prepare_sleep(&current);
        for queue in queues {
            queue.register(&current);
        }
        let value = ready();
        if value.is_some() {
            cancel_sleep(&current);
        } else {
            block(&current);
        }
        for queue in queues {
            queue.remove(&current);
        }
        if let Some(value) = value {
            return value;
        }
    }
}

/// Like [`wait_any`], but gives up with `ERESTARTSYS` when a signal is to be delivered.
pub fn wait_any_interruptible<T>(
    queues: &[&WaitQueue],
    mut ready: impl FnMut() -> Option<T>,
) -> Result<T, Errno> {
    wait_any(queues, || match ready() {
        Some(value) => Some(Ok(value)),
        None if crate::signal::interrupted() => Some(Err(ERESTARTSYS)),
        None => None,
    })
}

/// A lock for work that may block (disk I/O, waiting for a page): a task that finds it taken
/// sleeps until it is free, instead of spinning with interrupts off as `IrqMutex` does. Only
/// for tasks, never in interrupt handlers.
pub struct Mutex<T> {
    inner: TryMutex<T>,
    /// Tasks waiting for the lock; woken when it is released.
    waiters: WaitQueue,
}

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self {
            inner: TryMutex::new(value),
            waiters: WaitQueue::new(),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        let guard = self.waiters.wait_until(|| self.inner.try_lock());
        MutexGuard {
            guard: Some(guard),
            waiters: &self.waiters,
        }
    }

    /// The lock if it is free, without waiting: for work that can as well be done elsewhere
    /// (reclaiming memory), by a task that may hold any other lock.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        Some(MutexGuard {
            guard: Some(self.inner.try_lock()?),
            waiters: &self.waiters,
        })
    }
}

/// Access to the data of a locked [`Mutex`]; unlocking (and waking the waiters) happens on
/// drop.
pub struct MutexGuard<'a, T> {
    /// Always `Some` until dropped.
    guard: Option<TryMutexGuard<'a, T>>,
    waiters: &'a WaitQueue,
}

impl<T> core::ops::Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.guard.as_ref().expect("held until dropped")
    }
}

impl<T> core::ops::DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().expect("held until dropped")
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        // Unlock first, then wake: a woken task must find the lock free.
        self.guard = None;
        self.waiters.wake_all();
    }
}
