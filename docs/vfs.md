# VFS design (stage 3)

The virtual filesystem (VFS) is the layer between file syscalls and the filesystems
(tmpfs, devtmpfs, ext2/ext4, EROFS, later `/proc` and `/sys`). It follows Linux's model,
simplified, because the syscalls it serves follow Linux.

```text
 syscalls (open, read, getdents64, rename, mmap…)
     │
 path walk ── dentry cache ── mount table
     │
 Inode (one trait, one implementation per filesystem) ── page cache (regular files)
     │
 filesystem: tmpfs │ devtmpfs │ ext2/ext4 ── block cache ── NVMe / AHCI
```

## Objects

| Object | What it is | Lives |
| --- | --- | --- |
| `SuperBlock` | one mounted filesystem: its root inode, device number (`st_dev`), flags (read-only), `sync`, `statfs` | as long as it is mounted or a file on it is open |
| `Inode` | a file, directory, link or device node: its metadata and operations | while referenced (dentry, open file, page cache) |
| `Dentry` | a name in a directory pointing to an inode; children cached by name | cache; dropped when unused (no eviction under pressure in stage 3) |
| `Mount` | a superblock attached at a dentry of another mount | the mount table |
| `VfsFile` | one `open`: dentry + mount + position + flags; implements the existing `File` trait | shared by `dup`/`fork` through `OpenFile` |

Pipes and the console stay `File`s outside the VFS; a device node (`/dev/null`) opens the
device's `File`, as in stage 2.

### `Inode`

A trait object (`Arc<dyn Inode>`) per filesystem, with:

- metadata under a lock: `mode` (type and permissions), `uid`, `gid`, `size`, `nlink`,
  `atime`/`mtime`/`ctime`, `rdev`, inode number;
- directory operations: `lookup`, `create`, `mkdir`, `mknod`, `symlink`, `link`, `unlink`,
  `rmdir`, `rename`, `readdir`;
- `readlink` for links;
- for regular files: `read_page(index, &mut Frame)` and `write_page(index, &Frame)` (the
  page cache calls these; tmpfs never needs them), `truncate`;
- `setattr` (`chmod`, `chown`, `utimensat`).

The VFS checks permissions and the arguments before calling a filesystem, so filesystems
only store and fetch.

## Page cache

Every regular file's data goes through its inode's page cache: a map from page index to a
cached page (one 4 KiB frame, "up to date" and "dirty" flags).

- `read` copies from cached pages, reading missing ones from the filesystem first.
- `write` fills or changes cached pages, marks them dirty and updates `size` and `mtime`.
- Writeback (`fsync`, `sync`, unmount, and a periodic flush) writes dirty pages back through
  `write_page`. tmpfs has nowhere to write back: its pages are the file.
- Pages are reference-counted (`Arc`), and `mmap` of a file maps the same frames into
  processes (stage 4, P1b: read-only or copy-on-write for `MAP_PRIVATE`, shared for
  `MAP_SHARED`), so programs and libraries are loaded without copying.
- Clean pages are given back when memory is short (stage 4, P1b). Both are described in
  `docs/memory.md`.

Disks get a separate block cache (P3) for metadata (superblock, inode tables, directories,
bitmaps); file contents never pass through it twice.

## Path walk

Lookup goes component by component from the root or the current directory (or a directory
descriptor for the `…at` calls), as the stage 2 initramfs code does now:

- `.` and `..` (`..` at a mount's root goes to the parent mount; at `/` it stays);
- crossing into a mount when a dentry is a mount point;
- symbolic links followed in the middle, and at the end unless `O_NOFOLLOW`/`AT_SYMLINK_NOFOLLOW`
  (at most 40, `ELOOP`);
- search (execute) permission checked on every directory passed.

The current directory and the root (`chroot` later) are a mount + dentry per process.

## Permissions

Stored and checked from P1, although every process runs as root for now:

- each process has credentials: real, effective and saved user and group IDs, and
  supplementary groups (all 0 for now), plus its `umask`;
- new inodes get the effective user ID, the group of the effective group ID (setgid
  directories later), and `mode & !umask`;
- `may_access(inode, credentials, read/write/execute)` follows Linux: owner, group, then
  other bits; root may read and write anything and search any directory, but may execute a
  file only if some execute bit is set;
- `may_access` is the only place that decides about access: every syscall asks it, nothing
  checks mode bits itself. It has a hook for later policy (Ochra Guard), called after the
  mode bits allow the access and able only to refuse it, as Linux security modules (LSM) do.
  It does not know the program, the place of the file or the kind of access yet
  (`docs/security.md`, "What the hook of today lacks");
- `may_delete(directory, victim, credentials)` adds the sticky bit rule (restricted
  deletion): in a directory with mode bit `S_ISVTX` (as `/tmp`, mode 1777) only the owner
  of the entry, the owner of the directory or root may remove or rename it;
- `chmod` only for the owner or root; `chown` only for root (for now);
- `execve` requires execute permission and a regular file on a mount without `noexec`. It
  ignores the setuid and setgid bits until there are real users (`docs/security.md`).

## Locking

Filesystem operations may sleep (disk I/O from P3), so they must not run under `IrqMutex`
(which keeps interrupts off). A sleeping lock, `sched::Mutex<T>` built on `WaitQueue`, guards
each inode's metadata and directory contents and each page cache. Short structures (the
mount table, reference counts) keep spin locks.

Rules that prevent deadlocks:

- a parent directory is locked before its child;
- `rename` takes one global rename lock first. Under it, it checks that a directory is not
  moved into its own subtree (`EINVAL`), then locks the two directories: if one is an
  ancestor of the other, the ancestor first; only for unrelated directories does the address
  decide the order (as Linux's `lock_rename`);
- the page cache lock is never held while calling into the filesystem for another inode;
- with mapped files (stage 4, P1b): a file's write lock, then a process's memory lock, then
  the cache's pages, which are only *tried* under a memory lock (`docs/memory.md`).

## Root filesystem and boot

- At boot the kernel mounts a tmpfs at `/` and unpacks the initramfs cpio into it (as
  Linux's rootfs), so the root is writable from the start;
- `/tmp` is a tmpfs with mode 1777 (sticky, writable by all);
- a devtmpfs is mounted at `/dev` with `null`, `zero`, `full`, `random`, `urandom`,
  `console`, `tty`, `ptmx` and `ttyS0`, and devpts at `/dev/pts`;
- the kernel also mounts procfs at `/proc` and sysfs at `/sys` (`mount(2)` exists since
  P4a, but `/init` does not mount them yet);
- with no `/init` in the initramfs (or no initramfs), the kernel mounts the disk `root=`
  names in place of the tmpfs and starts init from it (P4c, "As built in P4c" below); with
  an `/init` in the initramfs, `root=` is left to it, as on Linux (`switch_root` from an
  initramfs comes in stage 4, step P5).

## Directory reading

`getdents64` returns entries with an offset cookie (`d_off`) that later calls continue from.
tmpfs gives every entry a stable cookie at creation (an increasing counter), so entries
created or removed during a listing neither repeat nor hide others; `.` and `..` are 1 and
2. ext2/ext4 and EROFS use the byte offset within the directory, as Linux does (hashed
`dir_index` directories are read linearly, which is still correct).

## Time

Inode times come from the wall clock (RTC at boot plus the TSC); see the P1 clock work.

`atime` follows Linux's default `relatime`: a read updates it only if it is older than
`mtime` or `ctime`, or more than a day old. Reads therefore rarely cause writes.

## As built in P1

Where the code (`kernel/src/vfs/`, `kernel/src/fs/tmpfs.rs`) differs from the design above,
and what is still missing:

- **No `SuperBlock` object yet.** A `Mount` holds the root dentry of a filesystem; tmpfs keeps
  its device number and inode counter privately. The superblock (read-only flag, `sync`,
  `statfs`, mount flags such as `noexec`) comes with the first disk filesystem in P4.
- **One `create` instead of `create`/`mkdir`/`mknod`/`symlink`.** `Inode::create` takes a
  `NewNode` (regular file, directory, symbolic link or character device). `setattr` is
  `set_metadata`, which takes a closure that changes the metadata under the inode's lock.
  `write_page` and `truncate` join the trait with the first filesystem that has a backing
  store (P4); tmpfs needs neither.
- **Locks.** Each dentry has a sleeping lock (`sched::Mutex`) held while its directory's
  entries change and while a lookup fills the dentry cache; `rename` takes the global rename
  lock and then the two directory locks as described above. Inside tmpfs, metadata and
  directory maps are short spin locks, because tmpfs never sleeps; a disk filesystem will
  sleep only under the VFS's sleeping locks. A page cache has a second sleeping lock that
  keeps a write (or truncate) and its size update together, so `O_APPEND` writes do not mix.
- **Pages** are filled when they enter the cache, under the cache's lock, so there is no "up
  to date" flag; the "dirty" flag is set but not used until writeback (P4).
- **`/dev`** is a plain tmpfs in which the kernel creates the device nodes at boot (no
  separate devtmpfs). A device opened through its node is a `DeviceNode`: reads and writes go
  to the device, `fstat`/`fchmod`/`fchown` to the node. `/dev/tty` is the caller's
  controlling terminal (since P2).
- **`chown`** follows Linux rather than "root only": an owner may also change the group to one
  of its own groups. It clears set-user-ID (and set-group-ID if the group may execute), as
  Linux does.
- **Names are UTF-8** strings: a path with other bytes cannot be found (`ENOENT`) or created.
  Linux allows any byte but `/` and NUL; this is lifted when a program needs it.
- **Not yet:** FIFOs, sockets and block device nodes (`mknod` refuses them); changing
  `O_APPEND` with `fcntl(F_SETFL)`; `RENAME_EXCHANGE`; `statx`; `noexec`; file locks.
- `relatime` is implemented but not compared with the host in the tests: the result depends
  on the host's mount options (the owner's `/tmp` is `noatime`).

## As built in P2

- **Synthetic filesystems** (`kernel/src/fs/synthetic.rs`): procfs, sysfs and devpts store
  nothing. A directory is a `Listing` that makes its entries when listed or looked up (with
  stable cookies: fixed entries in order, then e.g. `1000 + pid` in `/proc`); a file's
  contents are made by a read from its start (as Linux's `seq_file`; until stage 4, P2, when it
  was opened), and later reads go on in the same text, so a file read once through is one
  consistent snapshot; files report size 0 and refuse every change
  (`EPERM`). `Inode::open` lets such a filesystem make its own open files; the VFS asks it
  before the usual regular-file and device paths.
- **No dentry cache for them**: a directory can say its entries must not be cached
  (`Inode::caches_lookups`, Linux's `d_revalidate`), so a walk always asks it again; a
  closed pty or a reaped process is gone at once even while an old path to it is in use.
- **Mounts** record their kind and source (`/proc/mounts`); there are no mount options yet.
- **`/proc`** (`kernel/src/fs/procfs.rs`): see the deviations in `docs/decisions.md`
  (2026-11-24) and the access rules in `docs/security.md`.

## As built in P4a

- **`SuperBlock`** is a trait a disk filesystem gives its mounts. For now it has only
  `sync`, called at unmount. The device number stays in each inode's metadata. `statfs`
  and the mount options come with the calls that need them.
- **`Mount`** records:
  - its source (`/dev/sdb3`, or what `mount` was given for tmpfs);
  - its type;
  - whether it is read-only;
  - its superblock;
  - the "expiring" mark of `MNT_EXPIRE`.
- **Read-only mounts** refuse changes as Linux's `mnt_want_write` does, in Linux's order.
  - `create` and `link` check for an existing name first (`EEXIST` wins).
  - `unlink`, `rmdir` and `rename` refuse before the lookup.
  - `chmod`, `chown`, `utimensat` and `truncate` refuse too, and so does an `open` that
    could write: write access, `O_TRUNC` or `O_CREAT`.
  - Permission checks follow `sb_permission`: asking to write a regular file, directory
    or link on a read-only filesystem is `EROFS`, whatever the mode bits, while device
    nodes stay writable.
  - `atime` is not updated there.
- **`mount(2)`** (`kernel/src/syscall/mounts.rs`):
  - It checks in Linux's order: strings, target, magic flags, `MS_NOUSER`, root, flags,
    type, source.
  - It mounts ext2/3/4 from a block device (read-only only: without `MS_RDONLY` it is
    `EROFS`, after which `mount(8)` retries read-only), new tmpfs instances (`mode=`; the
    size options are accepted but not enforced), procfs and sysfs.
  - Remounting, bind mounts, moving and propagation flags are `EINVAL`.
- **`umount2(2)`**:
  - A mount is busy (`EBUSY`) while anything but the mount table and the caller holds it
    (an open file, a current directory, a walk in progress) or something is mounted
    inside it.
  - `MNT_DETACH` takes it and everything below it out of the tree at once. The
    filesystem goes when its last user lets go.
  - `MNT_EXPIRE` unmounts only on the second call; the first one is `EAGAIN`.
  - `/` stays (`EBUSY`).
- **Tests:** `userspace/tests/mount_root.c` (compared with Linux under sudo in CI), the
  kernel's ext4 self-test and `/checks/ext4` (`docs/ext4.md`).

## As built in P4b2

- **Reserving before writing.** `Inode::reserve(offset, length)` runs before `write()`
  puts bytes into the page cache, under the cache's write lock. A disk filesystem gives the
  bytes blocks there and returns how many may be written, so a full filesystem fails the
  write (`ENOSPC`) or makes it short, instead of losing a page at writeback. tmpfs keeps
  the default (all of them). If nothing then fits in memory, the size goes back to what it
  was.
- **Writeback** is the filesystem's: `PageCache::dirty_pages` lists the dirty pages, and
  `Page::take_for_writeback` copies one and marks it clean under its frame's lock, so a
  write after the copy makes it dirty again. ext4 does it on `fsync`, `syncfs`, `sync`,
  unmounting and every 5 seconds (`docs/ext4.md`). The `writeback` task moved from the
  block layer to `kernel/src/fs/mod.rs`: it writes the filesystems back first, then the
  disks' caches, and so does `sync()`.
- **`truncate`** changes the size before it drops the pages past the end, so a read in
  between stops at the new end and cannot bring such a page back from the disk.
- **`syncfs`** writes back the superblock of the file's mount (nothing for filesystems in
  memory).
- **Unmounting** does not fail when writing back does (the mount is gone already, as on
  Linux); the filesystem logs the error.
- **`mount(2)`** mounts ext2/3/4 for writing (`docs/ext4.md`), and since P5a EROFS, always
  read-only (`docs/erofs.md`).

## As built in P4c

The root disk, as Linux's `prepare_namespace` and `kernel_init` (`init/do_mounts.c`,
`init/main.c`); code in `kernel/src/fs/root.rs` and `kernel/src/main.rs`.

- **Which init.** The initramfs's `/init` (or `rdinit=`) when root can run it. Otherwise
  the kernel mounts the root disk, then starts `init=`, which must start (a panic
  otherwise: `Requested init … failed (error -2).`), or else the first of `/sbin/init`,
  `/etc/init`, `/bin/init` and `/bin/sh` that starts (`No working init found` if none).
- **`root=`** takes the forms Linux's kernel knows (`early_lookup_bdev`): `/dev/<name>`;
  `PARTUUID=<guid>` (any case, the beginning of a GUID is enough, `/PARTNROFF=<n>` for
  another partition of the same disk); `PARTLABEL=<name>`; `major:minor`, or an old
  `dev_t` in hex (`0803`). Where several partitions match, the first is used, as on
  Linux, with a warning Linux does not give. `UUID=` names a filesystem; on Linux an
  initramfs resolves it, and the kernel says so and suggests `PARTUUID=`.
- **Mounting.** Read-only unless `rw` is given (`ro` is the default, as on Linux). Each type
  of `rootfstype=` in turn, or every block filesystem in Linux's order (ext3, ext2, ext4,
  erofs);
  a type that does not fit (`EINVAL`) or a disk that may not be written (`EACCES`) moves
  on to the next, and a writable mount that found none tries again read-only. So `rw` on
  a disk that is not QEMU's mounts it read-only (`docs/security.md`). The log says
  `VFS: Mounted root (ext4 filesystem) readonly on device 8:35.`, as Linux's.
- **The new root.** It replaces the tmpfs at `/` (Linux mounts it on `/root`, moves it onto
  `/` and changes the root into it; with no process started yet, replacing `/` is the
  same). The kernel's own mounts (`/dev`, `/dev/pts`, `/tmp`, `/proc`, `/sys`) are attached
  again at the same paths on it, so those directories must exist on the disk. In
  `/proc/mounts` the root's source is `/dev/root`, as on Linux.
- **When it fails**, the kernel prints Linux's messages and panics: `VFS: Cannot open root
  device "…" or unknown-block(0,0): error -6` and the list of every disk and partition
  with its size and PARTUUID (Linux's `printk_all_partitions`, with the driver's name for
  disks) when the device is not found; `No filesystem could mount root, tried:  ext3 ext2
  ext4 erofs` when no type mounts it.
- **`rootwait`** is accepted and changes nothing: every disk is found before init starts,
  so there is nothing to wait for. Linux would wait for a device that never comes.

## As built in stage 4, P1b

- **`Backing`** says where a page cache's file lives: on a disk (its clean pages may go) or in
  memory (tmpfs and shared anonymous memory: they stay).
- **Writeback** changed for mapped files: `PageCache::write_back` holds the file's write lock,
  takes the right to write away from everyone who maps the file, and hands the dirty pages to
  the filesystem. It gives the lock back to the caller, so ext4 takes the file off its list of
  dirty files before anyone can make a page dirty again.
- **`write` with little memory** writes dirty pages back and goes on, as often as needed: a file
  may be longer than the memory that is left.
- **`File::mapping`** says what `mmap` of an open file gives: a file, zeros (`/dev/zero`), or
  `ENODEV`. `/proc/<pid>/maps` shows the files; `(deleted)` marks one without a name.
- `pread` and `pwrite` work on `/dev/zero`, `/dev/null`, `/dev/full` and `/dev/urandom`.

## As built in stage 4, P2

- **`O_PATH`** opens a place instead of a file: the descriptor works for the `…at` calls,
  `fstat`, `fchdir` and `/proc/self/fd`, everything else gives `EBADF`.
- **Magic links**: `/proc/<pid>/fd/N`, `exe`, `cwd` and `root` lead to the file itself
  (`Inode::follow`, Linux's `nd_jump_link`), not to the path that `readlink` shows. So they
  also work for deleted files and for those without a name (`vfs/unnamed.rs`): bash passes
  pipes to programs as `/dev/fd/63`.
- **FIFOs** (`mkfifo`) work on tmpfs and ext4. The node stores nothing; whoever has it open
  shares one `Pipe`, found by device and inode.
- **`statx`**, `statfs`, `faccessat2`; `st_blocks` counts what a file really takes, with ext4's
  tree blocks and without holes.
- **Copying**: `preadv2`/`pwritev2`, `sendfile`, `copy_file_range`; `fallocate` makes room for a
  file ahead (mode 0; on tmpfs it takes the memory). Punching holes gives `EOPNOTSUPP`.
- **`renameat2`** with `RENAME_NOREPLACE`, and `RENAME_EXCHANGE` on tmpfs (`EINVAL` on ext4).
- **Extended attributes** are not there: the calls say so (`EOPNOTSUPP`, an empty list), as a
  filesystem without them does on Linux.
- **`chroot`**: every process has a root directory, as Linux does it; `..` stops there.
- **`Inode::metadata` may be called with the page cache's lock held**, so it must not take that
  lock; tmpfs counts its pages in an atomic.

## Not there yet

File locks (`flock`, `fcntl` locks), `inotify`, extended attributes and ACLs, quotas,
`O_DIRECT`, `splice`, `O_TMPFILE`, holes with `SEEK_HOLE` on ext4.
