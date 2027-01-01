# Sockets: pairs of them, so far

What `socketpair` gives, and what is refused until there are sockets with names (stage 5). The
code: `kernel/src/socket.rs` (what a pair does), `kernel/src/syscall/sockets.rs` (the system
calls), `kernel/src/byte_queue.rs` (the bytes that wait, shared with pipes).

Event loops need them: asyncio wakes itself through a pair, and `multiprocessing` makes its pipes
that go both ways of one.

## The three kinds

| | `SOCK_STREAM` | `SOCK_DGRAM` | `SOCK_SEQPACKET` |
| --- | --- | --- | --- |
| A read gets | bytes, as in a pipe | one message | one message |
| The rest of it, if the buffer is short | stays | is lost (`MSG_TRUNC` tells) | is lost (`MSG_TRUNC` tells) |
| The other end is closed: reading | what is left, then 0 | what is left, then it waits | what is left, then 0 |
| The other end is closed: writing | `EPIPE` and `SIGPIPE` | `ECONNREFUSED` once, then `ENOTCONN` | `EPIPE` without a signal |
| It was closed with something unread | `ECONNRESET` once, **after** what is left | nobody is told | `ECONNRESET` once, **before** what is left |

All of this was looked up by trying it on Linux, as the manual does not say most of it;
`userspace/tests/socketpair.c` has each line of it.

## How it works

- **Both ends are under one lock.** What one end sends waits at the other. Closing an end or
  shutting it down changes what both may do, and nobody sees one half of that. No program's memory
  is touched under the lock, as that may have to wait for a disk.
- **How much fits:** 212992 bytes each way, as on Linux. One more piece goes in as long as there
  is any room, or a long message would never fit next to a short one. A message counts 768 bytes
  more than it is long; otherwise a program could send any number of empty ones, and the kernel
  would have to remember them all.
- **The bytes are in pages of their own,** not on the kernel's heap, and never from the reserve:
  when memory is short, sending fails with `ENOMEM`.
- **A wake-up for room comes late,** when three quarters are free, also as on Linux. Otherwise two
  programs that are equally fast would wake each other for every byte.
- **A small write is never torn apart.** A stream takes 32 KiB at a time, each in one go, so what
  several programs send at once is not mixed within that.
- **Nothing is lost at a bad address:** bytes of a stream are taken only once they have arrived in
  the program's memory. Until then no other reader gets in between. A message is gone, as on
  Linux.

## What a user may keep in them

What waits in all sockets and pipes of one user has a limit, in the same count as the pipes alone
(`docs/memory.md`, "What a user may keep in pipes and sockets", with the numbers and the most that
it can be). Linux has no such limit for sockets; as far as we know it only counts them for a
control group. Without one, a single program could keep all the memory, 0.8 MiB in each pair.

- **Above the soft limit** only a little waits at each end: 8 KiB, or one message of any length.
  So everything goes on, slower, and nobody waits for ever for a message that never fits.
- **The hard limit is on from the start**, and it is the one in
  `/proc/sys/fs/pipe-user-pages-hard`, whose name on Linux means only pipes. 0 switches it off, for
  both. When a user gets there, the log names the program that has the most.
- **Above the hard limit** a send fails with `ENOBUFS` and a new pair with `ENFILE`. It does not
  wait, also if the program would: nobody knows whether any of the others will ever read.
- **What counts** are pages: those with bytes in them, one for the list of messages if there are
  any, and one for the pair. An idle pair is one page, so a desktop with thousands of them is far
  from any limit. (A pipe counts what it can hold, as on Linux. There are fewer of them.)
- **Who it counts for** is the user who made the pair, as for pipes: whoever sends, after `fork`
  as well, and after `setuid`. What root has made has no limits, whoever has it now.

**Room may come from elsewhere.** When the user closes or reads something else, there is room
again in a socket that nobody has touched. So whoever waits for room, in `send`, `poll` or
`epoll`, waits at two queues: that of the socket, and one for all sockets of the user. To say
"there is room" for every message of somebody who is just at the limit would wake everyone each
time; so the little lasts until the user is down to three quarters of the soft limit. (Those in
an epoll are limited by `max_user_watches`, `docs/events.md`.)

`poll` and `epoll` never promise too much: when they say that there is room, a send works (or
fails with an error, but does not wait). The other way round they are careful, as Linux is: only
three quarters of room count as room.

## Who is at the other end

`SO_PEERCRED` says who made the pair: process, user and group **as they were then,** and not who
has the other end now. It is the same on Linux. The kernel keeps the process as an *identity*
(`docs/processes.md`), which does not hold the number back. So the number in the answer may be
somebody else's by now, and a program must not take it as proof of who that is. Ochra Guard will
ask for the identity, not for the number.

## What is refused

A message can carry more than bytes. A program that is told "sent" counts on that, so what is
missing **fails, and nothing of the message arrives:**

| | Here | On Linux 6.12 | Planned |
| --- | --- | --- | --- |
| descriptors with a message (`SCM_RIGHTS`) | `EOPNOTSUPP` | they arrive | stage 5, with Guard's rules for them (`docs/security.md`) |
| the sender's credentials with a message (`SCM_CREDENTIALS`) | `EOPNOTSUPP` | they arrive, checked | stage 5 |
| asking for them (`SO_PASSCRED`) | `ENOPROTOOPT` | the kernel adds them to each message | stage 5 |
| the other end as a `pidfd` (`SO_PEERPIDFD`, `SO_PASSPIDFD`) | `ENOPROTOOPT` | a descriptor | stage 5 |
| `socket`, `bind`, `listen`, `connect`, `accept` | `ENOSYS` | | stage 5 |
| one byte that overtakes the others (`MSG_OOB`) | `EOPNOTSUPP` | for streams | when a program needs it |
| options that can be set (`SO_SNDBUF`, `SO_RCVTIMEO`…) | `ENOPROTOOPT` | | stage 5 |

Three small things more: a user's sockets have a limit together (above); a full socket counts
messages with a fixed 768 bytes, while Linux counts what it really uses, so the number of short
messages that fit is not exactly the same; and `fchmod` and `fchown` fail on a socket, as on a
pipe.

## Tests

| Test | What |
| --- | --- |
| `userspace/tests/socketpair.c` | every kind, one step at a time, and everything that is refused |
| `userspace/tests/socketpair_wait.c` | with processes and threads: what ends a wait, several senders and receivers at once, `epoll` with `EPOLLET`, `SO_PEERCRED` after the maker is gone |
| `userspace/checks/sockets.c` | above the limits of a user: what still fits, who hears of room, what is given back; only in OchraOS, as Linux has no such limit |
| `userspace/checks/lowmemory.c` | memory runs out through pairs, empty and full ones; one user keeps all they can, and a neighbour wants 16 MiB |

The first two are compared with the host's Linux. For what is refused here and works there, the
test asks "does it arrive, or does nothing?", so it will stay right when stage 5 adds it.
