# Events: waiting for many files at once

How programs wait for files, and how the kernel makes sure that no event gets lost on the way.
The code: `kernel/src/sched.rs` (wait queues), `kernel/src/epoll.rs`, `eventfd.rs`, `timerfd.rs`,
and the system calls in `kernel/src/syscall/{poll,events}.rs`.

## What there is

| | What it is |
|---|---|
| `poll`, `select` | the program names all files each time; the kernel asks all of them each time |
| `epoll` | the kernel remembers the files, and looks only at those where something happened |
| `eventfd` | a counter as a file: "there is something to do", between threads or processes |
| `timerfd` | a timer as a file |
| `socketpair` | two files that are connected to each other (`docs/sockets.md`) |
| `pidfd` | a process as a file, which is ready when the process has ended (`docs/processes.md`) |

Every file that can be waited for has one or more **wait queues** and a function `poll`, which
tells what it is ready for now. Whoever changes something in the file first changes it, then wakes
the queue. A wake-up says "look again", never "it is ready": someone else may have been faster.

A wake-up has a subject: `wake_for(READABLE)` or `wake_for(WRITABLE)`, or `wake_all` when
anything may have changed. Tasks do not care, they look. An epoll does: with `EPOLLET` a program
that waits for room to write must not hear of every write.

## How an event reaches `epoll_wait`

A **watch** is one descriptor that an epoll watches: which events, what to tell the program, and
whether it is on the epoll's **ready list**. It stands in the queues of its file.

1. Somebody writes to a pipe and wakes the pipe's queue.
2. The queue tells every watch in it. The watch puts itself onto the ready list of its epoll,
   unless it is there, and wakes the epoll's own queue.
3. `epoll_wait` takes watches off the list, asks their files, and reports those that are ready.

After it was reported, a watch goes back to the end of the list (level-triggered), or not
(`EPOLLET`), or is silent until `EPOLL_CTL_MOD` (`EPOLLONESHOT`).

### Why no event gets lost

An event can come at any moment on another CPU. Three rules, always the same idea: *first be there
to hear it, then look*.

- **Adding.** First the watch goes into the file's queues, then the file is asked. An event before
  that is seen by asking, one after it comes through the queue. The other way round, one in
  between would be neither.
- **Looking.** `epoll_wait` first marks the watch as "not on the list", then asks the file. An
  event in between puts it back.
- **Changing.** `EPOLL_CTL_MOD` first writes down what the program wants, then asks the file.

The moment that the rules are about can be shorter than the way of an event, and then a test that
just tries often does not find a mistake. So there is a file in the self-test whose event comes
*always* right after it was asked.

## Who ends a watch, and who frees it

A watch belongs to the **open file**, not to the descriptor's number, as on Linux: while a copy of
the descriptor is open (`dup`, `fork`), its events keep coming, although the program closed the
number that it added. Three places hold a reference to it: the table of the epoll, the list of the
open file, and each queue of the file.

It ends in one of three ways, always in the task that asks for it:

| | Out of the queues | Out of the ready list | Out of the table |
|---|---|---|---|
| `EPOLL_CTL_DEL` | the caller | the caller | the caller |
| the last descriptor of the file is closed | the one who closes | the one who closes | the one who closes |
| the epoll is closed | the one who closes | (the list goes whole) | (the table goes whole) |

If the file and the epoll are closed at the same moment on two CPUs, neither can get hold of the
other. Then the one who closes the file takes the watch out of the queues (it still has the file),
and the one who closes the epoll frees the list.

### When it ends in the middle of a wake-up

The one who wakes may be an interrupt handler (a key was typed), or hold a lock of another queue
(an epoll in an epoll). It must not get to free anything: the end of a watch takes locks and gives
memory back, and the end of a *task* that waited unmaps its kernel stack on every CPU, which waits
for CPUs that may be spinning for the very lock that is held.

So a wake-up **owns nothing**. It goes through the queue under the queue's lock and only borrows
what is in it. It takes no reference and drops none; it does not allocate either (the ready list
always has room for every watch, made when the watch was added). What follows from that:

- To take a watch out of a queue, one needs the queue's lock. So when `remove_watch` returns, no
  wake-up is using the watch, and none will: the one who ends it waits for the one who wakes, for
  a moment, and never the other way round.
- The reference that the queue had is dropped after that, by the task that ends the watch, and it
  is not the last one.
- Then the watch is marked as gone, under its own lock, and taken off the ready list. An
  `epoll_wait` that is just reporting it finds the mark and does not put it back.

The same holds for tasks: a wake-up leaves them in the queue, and each takes itself out when it
runs. (Before, the wake-up took them out, and with that the last reference to a task that ended
meanwhile could be dropped by an interrupt handler.)

In debug builds the end of a watch checks that interrupts are on, which they are neither in a
handler nor under a spin lock. The self-test wakes a queue from interrupts on two CPUs while a
third adds and ends watches; with a wake-up that takes references of its own it fails at once.

### Closing a file while `epoll_wait` asks it

A watch must not keep its file open, so it has only a weak reference, and `epoll_wait` makes it a
real one while it asks the file. If the program closes the file at that moment, that is the last
one, and the file closes in the middle of `epoll_wait`. That is why closing a file takes no lock
that `epoll_wait` holds.

## Locks

In the order in which they may be taken together:

1. an epoll's `turn` (its holder may sleep): one `epoll_wait` that looks through the list, or one
   change of the watches, at a time. From an epoll to the ones it watches;
2. `LINKING` (its holder may sleep, but does not for long): one new link in the whole system at a
   time;
3. the locks of the file that is asked;
4. the lock of a queue: from the file's to the epoll's, and to the one of the epoll above it;
5. a watch's state, then the ready list.

1 goes down and 4 goes up. They never meet, because a wake-up holds none of 1–3. Neither can go in
a circle, because there are no circles of epolls.

## Epolls in epolls, and how many

An epoll is a file, and another epoll can watch it. One event then goes up every way there is, in
one go, with interrupts off, so there are limits, the ones of Linux:

- At most five epolls stand one on the other, counted through the whole chain, whichever end is
  joined last. More, or a circle: `ELOOP`.
- From one file there are at most 500 ways through two epolls, 100 through three, 50 through four
  and 10 through five. More: `EINVAL`. The ways are counted from every file below the new link,
  each epoll once, so that the check itself stays quick however the ways split and join.
- One user has at most `/proc/sys/fs/epoll/max_user_watches` watches. More: `ENOSPC`. At first that
  is what fits into a 25th of the memory, **but at most 65536**. Linux has no such cap, nor any
  limit for how many epolls watch one file directly: on a machine with 16 GiB a user could put
  over three million watches on one terminal. Here 39000 of them make a key take 3 ms, so three
  million would make it a quarter of a second, with interrupts off. Root can raise the limit.

`EPOLLEXCLUSIVE` is accepted with Linux's rules for it, but everyone is woken: Linux promises "at
least one".

## `eventfd` and `timerfd`

A write of 0 to an eventfd is an event, too: whoever waits for reading with `EPOLLET` hears of it.

A periodic timerfd rings **once** and then not again until the program has read it or asked for
the time left. The times in between are computed, not counted, so a timer that nobody reads costs
nothing, and an epoll with `EPOLLET` hears of it once. It is Linux's way, and not in its manual.
All times are kept on the clock that the program chose: with a first time long ago the count covers
the time before the machine started, too.

Timers are as precise as the tick, 10 ms.

## What is different from Linux

- The default of `max_user_watches` has a cap (above).
- `EPOLLEXCLUSIVE` wakes everyone.
- `TFD_TIMER_CANCEL_ON_SET` is accepted and has no effect: nobody can set the clock yet.
- Linux 7 saves the wake-up for a write to a pipe that still has data, if all epolls on it are
  level-triggered; older versions and OchraOS do not. It shows only for an epoll with `EPOLLET` on
  top of a level-triggered one.
- `/proc/<pid>/fdinfo` (stage 5) and `poll` on files in `/proc` are not there yet.

## Tests

| Test | What |
|---|---|
| `userspace/tests/{eventfd,timerfd,epoll}.c` | one step at a time, compared with the host's Linux |
| `userspace/tests/epoll_race.c` | an event at the moment of nine other things, and two epolls that are to watch each other, on several CPUs; every wait has a limit, so a lost event is a failure and not a program that hangs |
| `userspace/tests/epoll_nest.c` | the limits, compared with the host, while someone types on the terminal at the bottom |
| `kernel/src/selftest/events.rs` | the same races without system calls in between, the worst moments every time, ends of watches under interrupts |
| `userspace/checks/lowmemory.c` | memory runs out through epolls; a user has all the watches there may be on the shell's terminal, and it answers |
