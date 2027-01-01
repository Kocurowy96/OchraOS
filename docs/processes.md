# Processes, signals and time

How OchraOS runs programs, and where it differs from Linux on purpose. The reasons for the
decisions are in `docs/decisions.md`. Memory is described in `docs/memory.md`, files in
`docs/vfs.md`.

## Processes and threads

What runs is a thread; a process is what its threads share. The kernel has a record for each:

| `Process` (`kernel/src/process.rs`) | `Thread` (`kernel/src/thread.rs`) |
| --- | --- |
| memory, open files, current directory, root | registers and kernel stack (its task) |
| limits, umask, parent, group, session | thread ID, name (`comm`), nice value |
| the program and its arguments | user and group IDs |
| signal actions, signals sent to the process | signal mask, signals sent to the thread |
| timers | the alternate signal stack, a syscall to restart |
| what ended children used | CPU time, page faults |

The main thread has the ID of the process. It stays in the list even after it has ended, as on
Linux. The IDs of processes and threads are the same numbers.

Each thread has user and group IDs of its own, as on Linux: `setuid` changes only the caller's,
and the C library has every thread call it. For others (`kill`, `/proc`) those of the main thread
count.

### Numbers

The number of a process (its PID) is used again some time after the process is gone. So a number
is a poor name: who remembers one and comes back later may find somebody else. The kernel keeps
two things apart (`kernel/src/process/number.rs`):

- A **role** has the number: a thread, a process, a process group, a session. When the last role
  under a number is over, the number is free. A process has its role until its parent has waited
  for it, and a group or session until its last member is gone, which may be long after the
  process that it is named after.
- An **identity** remembers who had it: the number, and a serial number that never repeats. It
  keeps nothing from being used again; otherwise a program could use up the numbers with what it
  remembers of dead processes. Whoever has one can always tell whether the process or group that
  has the number now is still the same.

Linux has one object for both, `struct pid`, which can outlive its number.

Who keeps a number for longer than one look at the process table, and how:

| Who | What it keeps |
| --- | --- |
| a process: itself, its group, its session | roles |
| a thread | a role; at `execve` it takes over that of the main thread and gives up its own |
| a terminal: session, foreground group | identities, so Ctrl-C never reaches a later group with that number |
| `wait4` for one child or a group, while it sleeps | an identity, looked up once at the start |
| groups that an exit leaves stopped and orphaned | identities; they get their signals after the table is unlocked |
| the parent's number | only the number: children get a new parent before it is free |
| a descriptor of a process (`pidfd`) | an identity, and a share in a small record of its end (below) |
| a file or directory of `/proc/<pid>` that is open | an identity, and a weak reference to the thread |
| a timer that signals one thread | a weak reference to the thread |
| the sender in `siginfo` | only the number, as on Linux: it says who it was |

Everything else (`kill`, `tgkill`, `prlimit`, `setpriority`, the CPU-time clocks) looks a process
up once and then works with its record: what `kill` has checked the rights for is what gets the
signal.

Numbers are given out in a circle, as on Linux, not the lowest free one first, so it takes long
until one comes back. After the first time around those below 300 are left alone. They are below
`/proc/sys/kernel/pid_max`, which root can set to between 301 and 4194304. If none is free, `fork`
and `clone` fail with `EAGAIN`.

Which ones are in use is a bitmap of 512 KiB, with a second one that says which words of the
first are full. Giving a number back frees no memory and waits for nothing, as it may happen in an
interrupt handler or under any other lock. The search goes on under the lock: with all but one of
the 4 million in use it takes 6 microseconds (self-test, in the kernel compiled for debugging).

### A process as a descriptor

`pidfd_open`, or `clone` with `CLONE_PIDFD`, gives a descriptor that means the same process for
ever (`kernel/src/pidfd.rs`). Event loops use it: the end of a child is one more file to wait for
with `poll` or `epoll`, next to their sockets and timers.

A program may have thousands of them for processes that are long gone, and all that time they must
cost nobody anything that is scarce. So the descriptor keeps neither the number nor the process's
record, but two small things:

- the **identity**, to find the process as long as there is one;
- a share in the process's **`Life`**: how far it has come, and a queue of those who wait for the
  next step. It is the only part of a process that can outlive it.

The end of a process has **two moments**, often far apart, and the descriptor tells of each:

1. **It has ended** (`Ended`): all its threads are gone, and it is a zombie until somebody waits
   for it. The descriptor is ready from now on. **The number is still taken:** `kill` finds the
   zombie, and no new process gets its number.
2. **It has been collected** (`Gone`): its parent has waited for it, or there is nobody who ever
   will. Now the number is free, and nothing leads to the process any more.

| The process | Its number | `poll` says | `waitid(P_PIDFD)` by its parent | `pidfd_send_signal` |
| --- | --- | --- | --- | --- |
| runs, or is stopped | taken | nothing | waits | sends it |
| has ended | **still taken** | `POLLIN` | takes it | 0, without effect, as `kill` |
| has been collected | free, perhaps somebody else's | `POLLIN` and `POLLHUP` | `ECHILD` | `ESRCH`, whoever has the number now |

- The order at the first moment: the exit status is there, then the descriptor is ready, then the
  parent gets `SIGCHLD`. Who was woken by the descriptor finds the child with `WNOHANG`.
- At the second: the number is free, then `POLLHUP` is told.
- **It gives no rights.** Anyone may open one of any process. At every signal the sender's user is
  checked as it is then, as for `kill`; so a program that has given up root cannot use what it
  opened before.
- A program may make up the `siginfo_t` of its signal, but to others it cannot pretend that the
  kernel, `kill` or `tkill` has sent it.

**Known differences from Linux 6.12,** which is our target; all are planned for stage 5:

| Missing | Here | What it needs |
| --- | --- | --- |
| descriptors of a single thread: `PIDFD_THREAD`, and `CLONE_PIDFD` together with `CLONE_THREAD` (both since Linux 6.9) | `EINVAL` | a `Life` for each thread, too |
| `pidfd_getfd`, a copy of another process's descriptor | `ENOSYS` | the check of `/proc/<pid>/fd` (`may_inspect`), and the same rules as `SCM_RIGHTS`, which comes in stage 5 |
| `/proc/<pid>/fdinfo`, where the C library looks up the number for a descriptor (`pidfd_getpid`) | no such directory | the number as the reader sees it, -1 once the process has been collected |

### Starting one

`clone3`, `clone`, `fork` and `vfork` (`kernel/src/syscall/clone.rs`) all lead to one of two
things. Linux has a flag for everything the new one may share with its maker, and allows many
mixtures; here only those work that make a thread or a process. C libraries and language runtimes
use no others.

| | Shares | Used by |
| --- | --- | --- |
| a thread | everything in the left column above | `pthread_create` |
| a process | nothing (memory is copied when someone writes) | `fork` |
| a process with `CLONE_VM` | memory | `vfork`, `posix_spawn` |

With `CLONE_VFORK` the parent sleeps until the child has started another program or has ended.
Nothing of its memory has to be copied, and the child may use its stack. That makes starting a
program from a large one much cheaper.

With `CLONE_PIDFD` the parent gets a descriptor of the new process together with its number. If
there is no room for it, or no place to write it to, no process is started.

The new thread gets its stack, its thread pointer (the FS register, where thread-local variables
are) and a word in memory: when it ends, the kernel sets that word to 0 and wakes whoever waits
there with a futex. This is all that `pthread_join` is.

### Ending, stopping, starting another program

No thread can be ended from outside: it may hold locks, or be in the middle of a change. So these
three are orders (`kernel/src/process/threads.rs`), and each thread carries them out itself, on
its way back to user mode, where it holds nothing. Whoever gives one wakes all threads; those
that sleep in a syscall give it up.

- **`exit_group`, or a signal that kills:** all threads end. The last one gives back the memory
  and the files, and only then the parent hears of it. `exit` ends just one thread. If the last
  one ends that way, its status is that of the process, as on new versions of Linux.
- **`execve`:** all other threads end first. The one that called it becomes the main thread and
  takes over its ID, which is the process's; its own is free.
- **`SIGSTOP` and its relatives:** all threads wait for `SIGCONT`, and the parent hears of it
  when the last one does. A thread waits for a mark of its own to go away. If the order were what
  counts, then a second stop right after `SIGCONT` would find a thread that has not woken up yet:
  it would sleep on without being counted, and the parent would wait for ever.

### Locks

Locks are taken in this order: the process table, a process's list of threads, its signals, a
thread's own signals. That of the numbers in use comes after all others. Sending a signal
allocates nothing, as it may happen in an interrupt or when there is no memory left.

## Starting a program

`execve` (`kernel/src/exec.rs`) loads an ELF file by mapping it from the page cache. If the
file names an **interpreter** (`PT_INTERP`; for programs of a distribution this is glibc's
`ld.so`, the dynamic linker), the kernel loads that too and starts it instead of the program.
It loads the libraries and then jumps to the program.

What the interpreter needs to know comes on the stack, in the **auxiliary vector**: pairs of a
type and a value. `AT_PHDR` and `AT_ENTRY` tell of the program, `AT_BASE` where the interpreter
itself is. Our vector has Linux's order. It leaves out what the kernel does not have: the vDSO
(`AT_SYSINFO_EHDR`) and `rseq` (`AT_RSEQ_*`).

Errors are Linux's: `ENOENT` for a missing interpreter (the confusing "No such file" for a
program that is there), `ELIBBAD` for one that is no ELF file.

## Futexes

`futex` (`kernel/src/futex.rs`) is how programs wait for a number in their memory to change.
Every lock of a C library is built on it; a lock nobody waits for never enters the kernel.

- A futex in private memory is known by its address space and address, one in shared memory by
  the file (page cache) and the position in it, so processes find each other wherever they
  mapped it.
- The number is compared and the waiter joins the list under one lock, so no wake-up is lost.
- There are `WAIT`, `WAKE`, `REQUEUE`, `CMP_REQUEUE`, `WAKE_OP` and the two with bit masks. The
  priority-inheriting ones give `ENOSYS`: the scheduler has no priorities to inherit.
- **Robust locks** (`set_robust_list`): a thread keeps a list, in its own memory, of the locks it
  has. When it ends, however that happens, the kernel goes through the list, marks each lock and
  wakes one who waits for it; that one then learns that the data may be half changed. The list is
  the program's, so it may be nonsense: the kernel follows at most 2048 entries, and changes a
  number only if the thread's ID is in it. After an `execve` from a thread that is not the main
  one its locks stay locked, as on Linux: it has the number of the process by then.

## Signals

- A signal sent to the process (`kill`, a terminal, a timer) is delivered to a thread that does
  not block it: the main thread if it can take it, or else the one that has been there longest.
  If that one blocks the signal at the last moment, or ends, another one is woken. One for a
  thread (`tgkill`, an error in its own code, `SIGPIPE`) waits for that thread. The two wait
  apart, so the same signal may be pending in both places (`ShdPnd` and `SigPnd` in
  `/proc/<pid>/status`), and its handler then runs twice.
- `SA_ONSTACK` and `sigaltstack`: a handler may run on a stack of its own, for instance to
  report that the normal one is full. If the handler's frame does not fit on it, the process
  gets `SIGSEGV`.
- `sigaction` handlers learn who sent a signal and, for `SIGCHLD`, how much CPU time the child
  used (`si_uid`, `si_utime`, `si_stime`).
- `sigwait` and its relatives (`rt_sigtimedwait`) take a signal without a handler. A thread that
  waits like this for a blocked signal counts as one that can take it.
- Not there: queued real-time signals (one of each kind can be pending), `sigqueue`.

## Timers

`alarm`, `setitimer` and `timer_create` (`kernel/src/timers.rs`) send signals when their time
comes. Those on real time stand in one queue for all processes; the timer tick compares the
clock with the first of them and wakes a kernel task, which sends the signals. Those on CPU
time are checked by the tick that interrupts their process.

All are as precise as the tick, 10 ms. A periodic timer keeps to its grid, so it does not drift.
If a signal of a POSIX timer is still pending when the next is due, that one is counted
(`timer_getoverrun`), not sent. A timer can count the CPU time of one thread, and can send its
signal to one (`SIGEV_THREAD_ID`).

## CPU time

How long a process ran is exact: the scheduler reads the clock at every switch. Its division
into user and system time is an estimate: each tick notes which of the two it interrupted, and
the total is divided in that proportion. Linux's usual configuration does the same. Neither
number ever goes back.

`getrusage`, `times`, `wait4`, the CPU-time clocks and `/proc/<pid>/stat` all read the same
numbers. The peak memory (`ru_maxrss`) is noted when a process gives memory back, so it is not
exact. Major page faults (those that read the disk) are counted as minor ones.

All of this is measured for each thread. A process adds up its threads, and keeps what those have
used that are gone.

## Limits

All limits of `getrlimit`/`prlimit64` can be read, set and inherited. Two are enforced
(`kernel/src/limits.rs`): the number of descriptors and the size of files (`SIGXFSZ`). Memory and
the number of processes and threads are limited for the whole system instead (`docs/memory.md`).

`nice` and the scheduling calls keep and return their values, but the scheduler still treats
everyone the same.

## `/proc/<pid>`

A file in `/proc` makes its contents when it is read from the start, not when it is opened.
A shell opens the file for `< /proc/self/cmdline` before the program starts, and the program
must see its own command line there.

`/proc/<pid>/task` has a directory for each thread, with the same files. What belongs to the
process is the same in all of them; the ID, the name, the state, the signals and the CPU time are
the thread's. `/proc/thread-self` leads to the caller's.

After a change of the user or group, only root may look into the private files of a process
(`environ`, `fd`, `maps`…): it may still hold secrets from before. `prctl(PR_SET_DUMPABLE)`
says the same by hand.
