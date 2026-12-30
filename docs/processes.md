# Processes, signals and time

How OchraOS runs programs, and where it differs from Linux on purpose. The reasons for the
decisions are in `docs/decisions.md`. Memory is described in `docs/memory.md`, files in
`docs/vfs.md`.

## Processes and threads

What runs is a thread; a process is what its threads share. The kernel has a record for each
(stage 4, P3a). Programs cannot start a second thread yet (`clone3` comes with P3b), but
everything is already kept where it belongs:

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

Locks are taken in this order: the process table, a process's list of threads, its signals, a
thread's own signals. Sending a signal allocates nothing, as it may happen in an interrupt or
when there is no memory left.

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
- There are `WAIT`, `WAKE`, `REQUEUE`, `CMP_REQUEUE` and the two with bit masks. `WAKE_OP`,
  robust lists give `ENOSYS` until P3b. So do the priority-inheriting ones, for longer: the
  scheduler has no priorities to inherit.

## Signals

- A signal sent to the process (`kill`, a terminal, a timer) is delivered to a thread that does
  not block it. One for a thread (`tgkill`, an error in its own code, `SIGPIPE`) waits for that
  thread. The two wait apart, so the same signal may be pending in both places (`ShdPnd` and
  `SigPnd` in `/proc/<pid>/status`), and its handler then runs twice.
- `SA_ONSTACK` and `sigaltstack`: a handler may run on a stack of its own, for instance to
  report that the normal one is full. If the handler's frame does not fit on it, the process
  gets `SIGSEGV`.
- `sigaction` handlers learn who sent a signal and, for `SIGCHLD`, how much CPU time the child
  used (`si_uid`, `si_utime`, `si_stime`).
- Not there: queued real-time signals (one of each kind can be pending), `sigqueue`,
  `sigtimedwait`, `waitid`.

## Timers

`alarm`, `setitimer` and `timer_create` (`kernel/src/timers.rs`) send signals when their time
comes. Those on real time stand in one queue for all processes; the timer tick compares the
clock with the first of them and wakes a kernel task, which sends the signals. Those on CPU
time are checked by the tick that interrupts their process.

All are as precise as the tick, 10 ms. A periodic timer keeps to its grid, so it does not drift.
If a signal of a POSIX timer is still pending when the next is due, that one is counted
(`timer_getoverrun`), not sent.

## CPU time

How long a process ran is exact: the scheduler reads the clock at every switch. Its division
into user and system time is an estimate: each tick notes which of the two it interrupted, and
the total is divided in that proportion. Linux's usual configuration does the same. Neither
number ever goes back.

`getrusage`, `times`, `wait4`, the CPU-time clocks and `/proc/<pid>/stat` all read the same
numbers. The peak memory (`ru_maxrss`) is noted when a process gives memory back, so it is not
exact. Major page faults (those that read the disk) are counted as minor ones.

## Limits

All limits of `getrlimit`/`prlimit64` can be read, set and inherited. Two are enforced
(`kernel/src/limits.rs`): the number of descriptors and the size of files (`SIGXFSZ`). Memory and
the number of processes are limited for the whole system instead (`docs/memory.md`).

`nice` and the scheduling calls keep and return their values, but the scheduler still treats
everyone the same.

## `/proc/<pid>`

A file in `/proc` makes its contents when it is read from the start, not when it is opened.
A shell opens the file for `< /proc/self/cmdline` before the program starts, and the program
must see its own command line there.

After a change of the user or group, only root may look into the private files of a process
(`environ`, `fd`, `maps`…): it may still hold secrets from before. `prctl(PR_SET_DUMPABLE)`
says the same by hand.
