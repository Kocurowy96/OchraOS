// SPDX-License-Identifier: GPL-2.0-only

//! `/proc` (`man 5 proc`): the kernel's view of processes and of the system, as text files
//! made when they are opened.
//!
//! What a process may learn about another one follows Linux: `environ`, `maps`, the `fd`
//! directory and the `exe`/`cwd` links need the caller to be allowed to inspect the target
//! ([`may_inspect`], Linux's `ptrace_may_access`), and no file shows a kernel address
//! (`kstkesp`, `kstkeip` and `wchan` in `stat` are always 0, docs/security.md).
//!
//! Differences from Linux: `cmdline` and `environ` are copies taken at `execve`, not read
//! from the process's memory; and `mounts` and `mountinfo` name the mounts as the reader
//! sees them, not the process they are asked about.
//!
//! The links in `fd`, `exe`, `cwd` and `root` lead to the file itself, not to the name they
//! show: it may have been removed since, or never had one (a pipe). See
//! [`Inode::follow`](crate::vfs::Inode::follow).

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::Ordering;

use ochra_frame::arch::cpu;
use ochra_frame::mm::{FRAME_SIZE, frames};
use ochra_frame::sync::IrqMutex;

use super::synthetic::{self, Attributes, Contents, Entry, Listing, Maker, MayOpen};
use crate::block;
use crate::epoll;
use crate::errno::{EACCES, EINVAL, ENOENT, ESRCH, Errno};
use crate::exec::Strings;
use crate::file::{File, OpenFile, flags, major_minor};
use crate::hostname;
use crate::memory::MappedFile;
use crate::pressure;
use crate::process::number::{self, Identity};
use crate::process::{self, Process};
use crate::quota;
use crate::sched;
use crate::signal::{self, Masks};
use crate::syscall::{ABI_TARGET_RELEASE, SYSTEM_NAME, VERSION};
use crate::thread::{self, Thread};
use crate::time::{self, NANOSECONDS_PER_SECOND, user_ticks};
use crate::vfs::{self, InodeRef, Path, anonymous_device, mounts};

/// The device number of procfs, made once.
fn device() -> u64 {
    static DEVICE: IrqMutex<Option<u64>> = IrqMutex::new(None);
    *DEVICE.lock().get_or_insert_with(anonymous_device)
}

/// Inode numbers: the root 1, the system files 2.., a process's files `pid << 16 | n`, its
/// descriptors `pid << 16 | 0x1000 | fd`.
fn attributes(inode: u64, permissions: u32, owner: (u32, u32)) -> Attributes {
    Attributes {
        device: device(),
        inode,
        permissions,
        owner,
    }
}

fn text(make: impl Fn() -> Result<String, Errno> + Send + Sync + 'static) -> Contents {
    Box::new(move || make().map(String::into_bytes))
}

fn system_file(inode: u64, make: fn() -> Result<String, Errno>) -> InodeRef {
    synthetic::file(attributes(inode, 0o444, (0, 0)), text(make))
}

/// The root of procfs, to mount on `/proc`.
pub fn root() -> InodeRef {
    synthetic::directory(attributes(1, 0o555, (0, 0)), Box::new(Root))
}

/// The files about the system, in listing order, and how to make each.
const SYSTEM: &[(&str, Maker)] = &[
    ("self", || {
        synthetic::symlink(
            attributes(2, 0o777, (0, 0)),
            Box::new(|| {
                let process = process::current().ok_or(ENOENT)?;
                Ok(process.id.to_string())
            }),
        )
    }),
    ("cmdline", || system_file(10, command_line)),
    ("cpuinfo", || system_file(3, cpuinfo)),
    ("filesystems", || system_file(4, filesystems)),
    ("meminfo", || system_file(5, meminfo)),
    ("mounts", || {
        synthetic::symlink(
            attributes(6, 0o777, (0, 0)),
            Box::new(|| Ok("self/mounts".to_string())),
        )
    }),
    ("partitions", || system_file(9, partitions)),
    ("thread-self", || {
        synthetic::symlink(
            attributes(12, 0o777, (0, 0)),
            Box::new(|| {
                let process = process::current().ok_or(ENOENT)?;
                let thread = thread::current().ok_or(ENOENT)?;
                Ok(format!("{}/task/{}", process.id, thread.id()))
            }),
        )
    }),
    ("sys", || {
        synthetic::directory(attributes(11, 0o555, (0, 0)), Box::new(SETTINGS))
    }),
    ("uptime", || system_file(7, uptime)),
    ("version", || system_file(8, version)),
];

/// `/proc`: the system files, then a directory per process.
struct Root;

impl Listing for Root {
    fn entries(&self) -> Result<Vec<Entry>, Errno> {
        let mut entries = SYSTEM.entries()?;
        for process in process::matching(|_| true) {
            entries.push(Entry {
                cookie: 1000 + u64::from(process.id),
                name: process.id.to_string(),
                inode: process_directory(&process),
            });
        }
        Ok(entries)
    }

    fn lookup(&self, name: &str) -> Result<InodeRef, Errno> {
        if let Ok(id) = name.parse::<u32>() {
            return process::find(id)
                .map(|process| process_directory(&process))
                .ok_or(ENOENT);
        }
        SYSTEM.lookup(name)
    }
}

/// Whether the caller may see private things about `target` (its environment, memory map,
/// open files): Linux's `ptrace_may_access` with `PTRACE_MODE_READ_FSCREDS`. Itself, root,
/// or a caller whose user and group match all of the target's real, effective and saved
/// ones. Everything runs as root for now; the check is here so it stays when users come.
pub fn may_inspect(target: &Process) -> Result<(), Errno> {
    let Some(caller) = process::current() else {
        return Ok(());
    };
    if caller.id == target.id {
        return Ok(());
    }
    let caller = thread::credentials();
    if caller.is_root() {
        return Ok(());
    }
    if !target.dumpable.load(Ordering::Relaxed) {
        return Err(EACCES);
    }
    let target = target.credentials();
    let user = caller.effective_user;
    let group = caller.effective_group;
    let same_user = [target.user, target.effective_user, target.saved_user]
        .iter()
        .all(|&id| id == user);
    let same_group = [target.group, target.effective_group, target.saved_group]
        .iter()
        .all(|&id| id == group);
    if same_user && same_group {
        Ok(())
    } else {
        Err(EACCES)
    }
}

/// The process that a file here tells of, or one of its threads. Not only the number: whoever still
/// has a file of an old process open must not see into the one that has its number now.
#[derive(Clone)]
struct Subject {
    process: Identity,
    /// For the files in `/proc/<pid>/task/<tid>`.
    thread: Option<Weak<Thread>>,
}

/// What a [`Subject`] stands for, while it exists.
struct Seen {
    process: Arc<Process>,
    /// The one meant, or the main thread for a process as a whole.
    thread: Arc<Thread>,
    whole: bool,
}

impl core::ops::Deref for Seen {
    type Target = Process;

    fn deref(&self) -> &Process {
        &self.process
    }
}

impl Subject {
    fn new(process: &Arc<Process>) -> Self {
        Self {
            process: process.identity(),
            thread: None,
        }
    }

    /// A process exists until its parent has waited for it, a thread until it ends.
    fn find(&self) -> Result<Seen, Errno> {
        let process = process::find_again(self.process).ok_or(ENOENT)?;
        let thread = match &self.thread {
            None => process.main(),
            Some(thread) => {
                let thread = thread.upgrade().ok_or(ENOENT)?;
                let listed = process.thread(thread.id());
                listed
                    .filter(|listed| Arc::ptr_eq(listed, &thread))
                    .ok_or(ENOENT)?
            }
        };
        Ok(Seen {
            process,
            thread,
            whole: self.thread.is_none(),
        })
    }

    /// The same for reading a file that is open: its name was found, only the process is gone.
    fn read(&self) -> Result<Seen, Errno> {
        self.find().map_err(|_| ESRCH)
    }

    /// The first of the inode numbers of its files.
    fn inodes(&self) -> u64 {
        /// Apart from those of the process, whose ID is also that of its main thread.
        const OF_THREAD: u64 = 0x800;
        match self.thread.as_ref().and_then(Weak::upgrade) {
            Some(thread) => u64::from(thread.id()) << 16 | OF_THREAD,
            None => u64::from(self.process.number()) << 16,
        }
    }
}

fn owner(process: &Process) -> (u32, u32) {
    let credentials = process.credentials();
    (credentials.effective_user, credentials.effective_group)
}

/// What a process's directory holds; `inspect` marks the files that need [`may_inspect`].
struct ProcessFile {
    name: &'static str,
    number: u64,
    kind: ProcessKind,
}

enum ProcessKind {
    File {
        permissions: u32,
        inspect: bool,
        make: fn(&Seen) -> Result<String, Errno>,
    },
    Bytes {
        permissions: u32,
        inspect: bool,
        make: fn(&Seen) -> Result<Vec<u8>, Errno>,
    },
    Link(fn(&Seen) -> Result<Path, Errno>),
    /// The thread's name, which its process may change.
    Command,
    Descriptors,
    /// The threads, for a process.
    Threads,
}

const PROCESS_FILES: &[ProcessFile] = &[
    ProcessFile {
        name: "cmdline",
        number: 1,
        kind: ProcessKind::Bytes {
            permissions: 0o444,
            inspect: false,
            make: |process| strings(process, &process.arguments),
        },
    },
    ProcessFile {
        name: "cwd",
        number: 2,
        kind: ProcessKind::Link(|process| Ok(process.cwd.lock().clone())),
    },
    ProcessFile {
        name: "environ",
        number: 3,
        kind: ProcessKind::Bytes {
            permissions: 0o400,
            inspect: true,
            make: |process| strings(process, &process.environment),
        },
    },
    ProcessFile {
        name: "exe",
        number: 4,
        kind: ProcessKind::Link(|process| process.executable.lock().clone().ok_or(ENOENT)),
    },
    ProcessFile {
        name: "fd",
        number: 5,
        kind: ProcessKind::Descriptors,
    },
    ProcessFile {
        name: "maps",
        number: 6,
        kind: ProcessKind::File {
            permissions: 0o444,
            inspect: true,
            make: maps,
        },
    },
    ProcessFile {
        name: "stat",
        number: 7,
        kind: ProcessKind::File {
            permissions: 0o444,
            inspect: false,
            make: stat,
        },
    },
    ProcessFile {
        name: "status",
        number: 8,
        kind: ProcessKind::File {
            permissions: 0o444,
            inspect: false,
            make: status,
        },
    },
    ProcessFile {
        name: "comm",
        number: 9,
        kind: ProcessKind::Command,
    },
    ProcessFile {
        name: "mountinfo",
        number: 10,
        kind: ProcessKind::File {
            permissions: 0o444,
            inspect: false,
            make: |_| Ok(mount_information()),
        },
    },
    ProcessFile {
        name: "mounts",
        number: 11,
        kind: ProcessKind::File {
            permissions: 0o444,
            inspect: false,
            make: |_| Ok(mount_table()),
        },
    },
    ProcessFile {
        name: "root",
        number: 12,
        kind: ProcessKind::Link(|process| Ok(process.root.lock().clone())),
    },
    ProcessFile {
        name: "task",
        number: 13,
        kind: ProcessKind::Threads,
    },
];

/// The bytes of `strings`, or nothing once the process has exited (a zombie's `cmdline` is
/// empty).
fn strings(process: &Process, strings: &IrqMutex<Arc<Strings>>) -> Result<Vec<u8>, Errno> {
    let mut bytes = Vec::new();
    if process.exit().is_none() {
        // Not copied under the lock, which would keep interrupts off for long.
        let strings = strings.lock().clone();
        pressure::reserve_room(&mut bytes, strings.bytes().len())?;
        bytes.extend_from_slice(strings.bytes());
    }
    Ok(bytes)
}

/// `/proc/<pid>`.
fn process_directory(process: &Arc<Process>) -> InodeRef {
    let inode = u64::from(process.id) << 16;
    synthetic::directory(
        attributes(inode, 0o555, owner(process)),
        Box::new(ProcessDirectory(Subject::new(process))),
    )
}

/// `/proc/<pid>`, or `/proc/<pid>/task/<tid>`, which has nearly the same files.
struct ProcessDirectory(Subject);

impl ProcessDirectory {
    fn files(&self) -> impl Iterator<Item = &'static ProcessFile> {
        let whole = self.0.thread.is_none();
        PROCESS_FILES
            .iter()
            .filter(move |file| whole || !matches!(file.kind, ProcessKind::Threads))
    }

    fn make(&self, file: &ProcessFile) -> Result<InodeRef, Errno> {
        let subject = self.0.clone();
        let target = subject.find()?;
        let inode = subject.inodes() | file.number;
        let owner = owner(&target);
        let may_open = |inspect: bool| -> MayOpen {
            let subject = self.0.clone();
            Box::new(move || match inspect {
                true => may_inspect(&*subject.find()?),
                false => Ok(()),
            })
        };
        Ok(match file.kind {
            ProcessKind::File {
                permissions,
                inspect,
                make,
            } => synthetic::guarded_file(
                attributes(inode, permissions, owner),
                Box::new(move || make(&subject.read()?).map(String::into_bytes)),
                may_open(inspect),
            ),
            ProcessKind::Bytes {
                permissions,
                inspect,
                make,
            } => synthetic::guarded_file(
                attributes(inode, permissions, owner),
                Box::new(move || make(&subject.read()?)),
                may_open(inspect),
            ),
            ProcessKind::Link(place) => synthetic::link_to_place(
                attributes(inode, 0o777, owner),
                {
                    let subject = subject.clone();
                    Box::new(move || Ok(inspected(&subject, place)?.shown_name()))
                },
                Box::new(move || inspected(&subject, place)),
            ),
            ProcessKind::Command => synthetic::writable_file(
                attributes(inode, 0o644, owner),
                {
                    let subject = subject.clone();
                    Box::new(move || Ok((subject.read()?.thread.name() + "\n").into_bytes()))
                },
                Arc::new(move |name| match process::current() {
                    Some(current) if current.identity() == subject.process => {
                        let name = String::from_utf8_lossy(name);
                        subject.find()?.thread.set_name(&name);
                        Ok(())
                    }
                    _ => Err(EINVAL),
                }),
            ),
            ProcessKind::Threads => synthetic::directory(
                attributes(inode, 0o555, owner),
                Box::new(ThreadDirectories(subject)),
            ),
            ProcessKind::Descriptors => synthetic::directory(
                attributes(inode, 0o500, owner),
                Box::new(Descriptors(subject)),
            ),
        })
    }
}

/// Something private of a process: only for those who may inspect it, and gone once the
/// process has exited (as Linux's `exe` and `cwd` of a zombie).
fn inspected<T>(subject: &Subject, get: impl Fn(&Seen) -> Result<T, Errno>) -> Result<T, Errno> {
    let target = subject.find()?;
    may_inspect(&target)?;
    let found = get(&target)?;
    // Afterwards: an exiting process gives up its memory first, then the rest. As long as it
    // has its memory, what was found is still true.
    target.space().map_err(|_| ENOENT)?;
    Ok(found)
}

impl Listing for ProcessDirectory {
    fn entries(&self) -> Result<Vec<Entry>, Errno> {
        self.files()
            .map(|file| {
                Ok(Entry {
                    cookie: file.number + 2,
                    name: file.name.to_string(),
                    inode: self.make(file)?,
                })
            })
            .collect()
    }

    fn lookup(&self, name: &str) -> Result<InodeRef, Errno> {
        let file = self.files().find(|file| file.name == name);
        self.make(file.ok_or(ENOENT)?)
    }

    fn process(&self) -> Option<Identity> {
        self.0.thread.is_none().then_some(self.0.process)
    }
}

/// `/proc/<pid>/task`: a directory per thread.
struct ThreadDirectories(Subject);

impl ThreadDirectories {
    fn directory(&self, process: &Process, thread: &Arc<Thread>) -> InodeRef {
        let subject = Subject {
            thread: Some(Arc::downgrade(thread)),
            ..self.0.clone()
        };
        synthetic::directory(
            attributes(subject.inodes(), 0o555, owner(process)),
            Box::new(ProcessDirectory(subject)),
        )
    }
}

impl Listing for ThreadDirectories {
    fn entries(&self) -> Result<Vec<Entry>, Errno> {
        let target = self.0.find()?;
        let mut entries = Vec::new();
        target.for_each_thread(|thread| {
            entries.push(Entry {
                // After `.` and `..`, in the order of the list, which that of the numbers need not be.
                cookie: 3 + thread.place.load(Ordering::Relaxed),
                name: thread.id().to_string(),
                inode: self.directory(&target, thread),
            });
        });
        Ok(entries)
    }

    fn lookup(&self, name: &str) -> Result<InodeRef, Errno> {
        let target = self.0.find()?;
        let thread = name.parse().ok().and_then(|id| target.thread(id));
        Ok(self.directory(&target, &thread.ok_or(ENOENT)?))
    }
}

/// `/proc/<pid>/fd`: a link per open descriptor, to its file.
struct Descriptors(Subject);

impl Descriptors {
    /// The link for descriptor `fd` of `target`, which is open as `file`.
    fn link(&self, target: &Process, fd: u64, file: &OpenFile) -> InodeRef {
        // Linux: read and write permission as the file was opened, both with x; and none for
        // one opened with `O_PATH`.
        let permissions = match file.file.access_mode() {
            _ if file.is_place() => 0o100,
            flags::O_RDONLY => 0o500,
            flags::O_WRONLY => 0o300,
            _ => 0o700,
        };
        let subject = self.0.clone();
        let inode = subject.inodes() | 0x1000 | fd;
        // Looked up again when it is followed: the descriptor may be closed by then.
        let open = move || {
            inspected(&subject, |process| {
                let file = process.files.lock().file_or_place(fd);
                file.map_err(|_| ENOENT)
            })
        };
        synthetic::link_to_place(
            attributes(inode, permissions, owner(target)),
            {
                let open = open.clone();
                Box::new(move || Ok(describe(open()?.file.as_ref())))
            },
            Box::new(move || Ok(vfs::place_of(open()?.file.as_ref()))),
        )
    }
}

impl Listing for Descriptors {
    fn entries(&self) -> Result<Vec<Entry>, Errno> {
        let target = self.0.find()?;
        may_inspect(&target)?;
        // Not made under the lock, which would keep interrupts off for long.
        let files: Vec<(u64, Arc<OpenFile>)> = target
            .files
            .lock()
            .descriptors()
            .map(|(fd, descriptor)| (fd, descriptor.file.clone()))
            .collect();
        Ok(files
            .into_iter()
            .map(|(fd, file)| Entry {
                cookie: fd + 3,
                name: fd.to_string(),
                inode: self.link(&target, fd, &file),
            })
            .collect())
    }

    fn lookup(&self, name: &str) -> Result<InodeRef, Errno> {
        let fd: u64 = name.parse().map_err(|_| ENOENT)?;
        let target = self.0.find()?;
        may_inspect(&target)?;
        let file = target.files.lock().file_or_place(fd);
        Ok(self.link(&target, fd, &*file.map_err(|_| ENOENT)?))
    }
}

/// What a descriptor's link shows: the file's path, `pipe:[inode]` for a pipe (and the same
/// for a socket), what it is for one that is nowhere in the tree, or the terminal's node for a
/// terminal opened without a path (init's console).
fn describe(file: &dyn File) -> String {
    if let Some(path) = file.path() {
        return path.shown_name();
    }
    let metadata = file.stat();
    if file.pipe().is_some() {
        return format!("pipe:[{}]", metadata.inode);
    }
    if file.socket().is_some() {
        return format!("socket:[{}]", metadata.inode);
    }
    if let Some(label) = file.label() {
        return format!("anon_inode:{label}");
    }
    match major_minor(metadata.rdev) {
        (5, 1) => "/dev/console".to_string(),
        (4, 64) => "/dev/ttyS0".to_string(),
        (5, 2) => "/dev/ptmx".to_string(),
        (136, index) => format!("/dev/pts/{index}"),
        _ => "anon_inode:[unknown]".to_string(),
    }
}

/// The state letter and name of `/proc/<pid>/stat` and `status`.
fn state(seen: &Seen) -> (char, &'static str) {
    // Not as soon as the last thread has ended: a program that sees a zombie counts on its memory
    // and its files being gone. (The main thread stays, as a zombie, when it ends before others.)
    let ended = seen.thread.ended.load(Ordering::Relaxed);
    if ended && (seen.exit().is_some() || seen.outlived_main()) {
        ('Z', "zombie")
    } else if seen.thread.stopped.load(Ordering::Relaxed) {
        ('T', "stopped")
    } else if thread::current().is_some_and(|current| Arc::ptr_eq(&current, &seen.thread)) {
        ('R', "running")
    } else {
        // Waiting or ready to run: there is no record of which, yet.
        ('S', "sleeping")
    }
}

/// The memory of a process, in bytes: how much address space is mapped, and how much of it
/// has pages now (shared ones count for everyone who has them, as in Linux).
fn memory_size(process: &Process) -> (u64, u64) {
    process.space().map_or((0, 0), |space| {
        let size = space.memory.lock().size();
        (size, space.tables.resident() * FRAME_SIZE)
    })
}

/// `/proc/<pid>/stat`: 52 fields on one line (`man 5 proc_pid_stat`).
fn stat(process: &Seen) -> Result<String, Errno> {
    let (state, _) = state(process);
    let terminal = process::controlling_tty(process);
    let tty_nr = terminal.as_ref().map_or(0, |tty| {
        let (major, minor) = major_minor(tty.device);
        // Linux's `new_encode_dev`.
        (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
    });
    let foreground = terminal
        .as_ref()
        .and_then(|tty| tty.foreground())
        .map(Identity::number)
        .map_or(-1, i64::from);
    let start = user_ticks(process.started);
    let (size, resident) = memory_size(process);
    let thread = &process.thread;
    let Masks {
        pending,
        blocked,
        ignored,
        caught,
        ..
    } = signal::masks(process, thread);
    let exit_code = process.exit().map_or(0, |exit| exit.wait_status());
    let mut line = format!(
        "{} ({}) {} {} {} {} {} {}",
        thread.id(),
        thread.name(),
        state,
        process.parent(),
        process.group(),
        process.session(),
        tty_nr,
        foreground,
    );
    // flags, minflt, cminflt, majflt, cmajflt
    let own = match process.whole {
        true => process.usage(),
        false => process.usage_of_thread(thread),
    };
    let children = process.children_usage();
    let _ = write!(line, " 0 {} {} 0 0", own.faults, children.faults);
    // utime, stime, cutime, cstime
    for time in [
        own.time.user,
        own.time.system,
        children.time.user,
        children.time.system,
    ] {
        let _ = write!(line, " {}", user_ticks(time));
    }
    // priority, nice, num_threads, itrealvalue
    let nice = thread.nice.load(Ordering::Relaxed);
    let threads = process.with_threads(|threads| threads.len());
    let _ = write!(line, " {} {nice} {threads} 0", 20 + nice);
    let _ = write!(line, " {start} {size} {}", resident / FRAME_SIZE);
    // rsslim (unlimited), startcode, endcode, startstack, kstkesp, kstkeip: no addresses.
    line.push_str(" 18446744073709551615 0 0 0 0 0");
    // The obsolete signal fields, then wchan, nswap, cnswap (wchan is never an address).
    let _ = write!(line, " {pending} {blocked} {ignored} {caught} 0 0 0");
    // exit_signal (SIGCHLD), processor, rt_priority, policy, delayacct_blkio_ticks,
    // guest_time, cguest_time, then the data, brk, argument and environment addresses.
    line.push_str(" 17 0 0 0 0 0 0 0 0 0 0 0 0 0");
    let _ = writeln!(line, " {exit_code}");
    Ok(line)
}

/// `/proc/<pid>/status`: the same, by name.
fn status(process: &Seen) -> Result<String, Errno> {
    let (letter, state) = state(process);
    let thread = &process.thread;
    let credentials = thread.credentials.lock().clone();
    let mut text = String::new();
    // As on Linux, or a program could give itself a name that holds the other lines as well.
    let name = thread.name().replace('\\', "\\\\").replace('\n', "\\n");
    let _ = writeln!(text, "Name:\t{name}");
    let umask = process.umask.load(Ordering::Relaxed);
    let _ = writeln!(text, "Umask:\t{umask:04o}");
    let _ = writeln!(text, "State:\t{letter} ({state})");
    let _ = writeln!(text, "Tgid:\t{}", process.id);
    text.push_str("Ngid:\t0\n");
    let _ = writeln!(text, "Pid:\t{}", thread.id());
    let _ = writeln!(text, "PPid:\t{}", process.parent());
    text.push_str("TracerPid:\t0\n");
    let user = credentials.effective_user;
    let group = credentials.effective_group;
    let _ = writeln!(
        text,
        "Uid:\t{}\t{user}\t{}\t{user}",
        credentials.user, credentials.saved_user
    );
    let _ = writeln!(
        text,
        "Gid:\t{}\t{group}\t{}\t{group}",
        credentials.group, credentials.saved_group
    );
    let highest = process
        .files
        .lock()
        .descriptors()
        .map(|(fd, _)| fd + 1)
        .max()
        .unwrap_or(0);
    let _ = writeln!(text, "FDSize:\t{}", highest.next_power_of_two().max(64));
    text.push_str("Groups:\t");
    for group in credentials.groups.iter() {
        let _ = write!(text, "{group} ");
    }
    text.push('\n');
    if process.exit().is_none() {
        let (size, resident) = memory_size(process);
        let _ = writeln!(text, "VmSize:\t{:8} kB", size / 1024);
        let _ = writeln!(text, "VmRSS:\t{:8} kB", resident / 1024);
    }
    let threads = process.with_threads(|threads| threads.len());
    let _ = writeln!(text, "Threads:\t{threads}");
    let masks = signal::masks(process, thread);
    for (name, mask) in [
        ("SigPnd", masks.pending),
        ("ShdPnd", masks.shared_pending),
        ("SigBlk", masks.blocked),
        ("SigIgn", masks.ignored),
        ("SigCgt", masks.caught),
    ] {
        let _ = writeln!(text, "{name}:\t{mask:016x}");
    }
    Ok(text)
}

/// `/proc/<pid>/maps`: one line per area (see `Memory::regions`).
fn maps(process: &Seen) -> Result<String, Errno> {
    /// The longest line without a name, about.
    const LINE: usize = 90;
    // A process that has exited has no memory, but its `maps` can still be read.
    let Ok(space) = process.space() else {
        return Ok(String::new());
    };
    // The files' names are looked up without the lock.
    let regions = space.memory.lock().regions()?;
    let mut text = String::new();
    // There may be tens of thousands of lines.
    pressure::room_for(regions.len() * LINE)?;
    for region in regions {
        let access = region.access;
        let flag = |on: bool, letter: char| if on { letter } else { '-' };
        let start = text.len();
        let (device, inode, name) = match &region.file {
            None => (0, 0, String::from(region.name)),
            Some(file) => {
                let metadata = file.inode().metadata();
                (metadata.device, metadata.inode, mapped_name(file))
            }
        };
        let (major, minor) = major_minor(device);
        let _ = write!(
            text,
            "{:08x}-{:08x} {}{}{}{} {:08x} {major:02x}:{minor:02x} {inode} ",
            region.start,
            region.end,
            flag(access.readable, 'r'),
            flag(access.writable, 'w'),
            flag(access.executable, 'x'),
            if region.shared { 's' } else { 'p' },
            region.offset,
        );
        if !name.is_empty() {
            // Linux pads the name to column 73.
            while text.len() - start < 72 {
                text.push(' ');
            }
            text.push(' ');
            text.push_str(&name);
        }
        text.push('\n');
    }
    Ok(text)
}

/// The name of a mapped file: its path, or what Linux says when it has none.
fn mapped_name(file: &MappedFile) -> String {
    let Some(file) = file.open_file() else {
        return String::from("/dev/zero (deleted)");
    };
    let name = file.file.path().map(|path| path.shown_name());
    // A line break in a name would look like the next line.
    name.unwrap_or_default().replace('\n', "\\012")
}

/// `/proc/cpuinfo`: a block per CPU (the boot CPU's identity for all).
fn cpuinfo() -> Result<String, Errno> {
    let identity = cpu::identity();
    let trim = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .trim_matches(|c: char| c == '\0' || c == ' ')
            .to_string()
    };
    let vendor = trim(&identity.vendor);
    let model_name = trim(&identity.brand);
    let cpus = time::cpus();
    let mut text = String::new();
    for index in 0..cpus {
        let _ = writeln!(text, "processor\t: {index}");
        let _ = writeln!(text, "vendor_id\t: {vendor}");
        let _ = writeln!(text, "cpu family\t: {}", identity.family);
        let _ = writeln!(text, "model\t\t: {}", identity.model);
        let _ = writeln!(text, "model name\t: {model_name}");
        let _ = writeln!(text, "stepping\t: {}", identity.stepping);
        text.push_str("physical id\t: 0\n");
        let _ = writeln!(text, "siblings\t: {cpus}");
        let _ = writeln!(text, "core id\t\t: {index}");
        let _ = writeln!(text, "cpu cores\t: {cpus}");
        text.push_str("fpu\t\t: yes\n\n");
    }
    Ok(text)
}

/// `/proc/filesystems`: the kinds of filesystems the kernel has (`nodev`: not on a disk).
/// `mount` without `-t` tries those on disks in this order.
fn filesystems() -> Result<String, Errno> {
    let without_disk = ["tmpfs", "proc", "sysfs", "devpts"].map(|kind| format!("nodev\t{kind}\n"));
    let on_disk = super::DISK_FILESYSTEMS.map(|kind| format!("\t{kind}\n"));
    Ok(without_disk.into_iter().chain(on_disk).collect())
}

/// `/proc/meminfo`: physical memory, in kB, as Linux formats it.
fn meminfo() -> Result<String, Errno> {
    let stats = frames::stats();
    let files = vfs::cache_stats();
    let (buffers, _) = block::cached();
    let kilobytes = |frames: u64| frames * FRAME_SIZE / 1024;
    let mut text = String::new();
    for (name, value) in [
        ("MemTotal:", kilobytes(stats.total)),
        ("MemFree:", kilobytes(stats.free)),
        // What programs can still get.
        ("MemAvailable:", kilobytes(pressure::available())),
        ("Buffers:", kilobytes(buffers)),
        ("Cached:", kilobytes(files.on_disk + files.in_memory)),
        ("SwapCached:", 0),
        ("SwapTotal:", 0),
        ("SwapFree:", 0),
        ("Dirty:", kilobytes(files.dirty)),
        ("Shmem:", kilobytes(files.in_memory)),
    ] {
        let _ = writeln!(text, "{name:<16}{value:>8} kB");
    }
    Ok(text)
}

/// `ro` or `rw`.
fn access(mount: &vfs::MountInfo) -> &'static str {
    if mount.read_only { "ro" } else { "rw" }
}

/// `text` with the characters that would end a field, or start an escape, as octal numbers.
fn escaped(text: &str) -> String {
    let mut escaped = String::new();
    for character in text.chars() {
        match character {
            ' ' | '\t' | '\n' | '\\' => {
                let _ = write!(escaped, "\\{:03o}", character as u32);
            }
            _ => escaped.push(character),
        }
    }
    escaped
}

/// `/proc/<pid>/mounts`: one line per mount, as `fstab` writes them.
fn mount_table() -> String {
    let line = |mount: vfs::MountInfo| {
        format!(
            "{} {} {} {},relatime 0 0\n",
            escaped(&mount.source),
            escaped(&mount.at),
            mount.kind,
            access(&mount)
        )
    };
    mounts().into_iter().map(line).collect()
}

/// `/proc/<pid>/mountinfo`: the same with the mounts' and devices' numbers.
fn mount_information() -> String {
    let line = |mount: vfs::MountInfo| {
        let (major, minor) = major_minor(mount.device);
        format!(
            "{} {} {major}:{minor} / {} {access},relatime - {} {} {access}\n",
            mount.id,
            mount.parent,
            escaped(&mount.at),
            mount.kind,
            escaped(&mount.source),
            access = access(&mount)
        )
    };
    mounts().into_iter().map(line).collect()
}

/// The kernel's command line, for `/proc/cmdline`.
static COMMAND_LINE: IrqMutex<&'static str> = IrqMutex::new("");

/// Keeps the kernel's command line for `/proc/cmdline`. Call once, before init starts.
pub fn set_command_line(command_line: &'static str) {
    *COMMAND_LINE.lock() = command_line;
}

/// `/proc/cmdline`: what the bootloader passed to the kernel.
fn command_line() -> Result<String, Errno> {
    Ok(format!("{}\n", *COMMAND_LINE.lock()))
}

/// `/proc/uptime`: seconds since boot, and seconds the CPUs were idle, all together.
fn uptime() -> Result<String, Errno> {
    let [up, idle] = [time::monotonic(), sched::idle_time()].map(|time| {
        let hundredths = time / (NANOSECONDS_PER_SECOND / 100);
        format!("{}.{:02}", hundredths / 100, hundredths % 100)
    });
    Ok(format!("{up} {idle}\n"))
}

/// `/proc/sys`: settings of the kernel, as files (`sysctl`).
const SETTINGS: &[(&str, Maker)] = &[
    ("fs", || {
        synthetic::directory(attributes(30, 0o555, (0, 0)), Box::new(FILE_SETTINGS))
    }),
    ("kernel", || {
        synthetic::directory(attributes(20, 0o555, (0, 0)), Box::new(KERNEL_SETTINGS))
    }),
];

const FILE_SETTINGS: &[(&str, Maker)] = &[
    ("epoll", || {
        synthetic::directory(attributes(31, 0o555, (0, 0)), Box::new(EPOLL_SETTINGS))
    }),
    ("pipe-user-pages-hard", || {
        number_file(33, quota::hard, quota::set_hard)
    }),
    ("pipe-user-pages-soft", || {
        number_file(34, quota::soft, quota::set_soft)
    }),
];

const EPOLL_SETTINGS: &[(&str, Maker)] = &[("max_user_watches", || {
    number_file(32, epoll::max_watches, epoll::set_max_watches)
})];

const KERNEL_SETTINGS: &[(&str, Maker)] = &[
    ("domainname", || name_file(21, &hostname::DOMAIN)),
    ("hostname", || name_file(22, &hostname::HOST)),
    ("pid_max", || {
        number_file(26, || u64::from(number::max()), number::set_max)
    }),
    ("osrelease", || {
        system_file(23, || Ok(format!("{ABI_TARGET_RELEASE}\n")))
    }),
    ("ostype", || {
        system_file(24, || Ok(format!("{SYSTEM_NAME}\n")))
    }),
    ("version", || system_file(25, || Ok(format!("{VERSION}\n")))),
];

/// A number that root can change.
fn number_file(inode: u64, get: fn() -> u64, set: fn(u64) -> Result<(), Errno>) -> InodeRef {
    synthetic::writable_file(
        attributes(inode, 0o644, (0, 0)),
        Box::new(move || Ok(format!("{}\n", get()).into_bytes())),
        Arc::new(move |text| {
            let text = core::str::from_utf8(text).map_err(|_| EINVAL)?;
            let number: i64 = text.trim().parse().map_err(|_| EINVAL)?;
            set(u64::try_from(number).map_err(|_| EINVAL)?)
        }),
    )
}

/// A name of the machine: root can write a new one.
fn name_file(inode: u64, name: &'static hostname::Name) -> InodeRef {
    synthetic::writable_file(
        attributes(inode, 0o644, (0, 0)),
        Box::new(|| {
            let mut line = name.get();
            line.push(b'\n');
            Ok(line)
        }),
        Arc::new(|text| {
            // One line, as `echo` writes it.
            name.set(text.split(|&byte| byte == b'\n').next().unwrap_or(text));
            Ok(())
        }),
    )
}

/// `/proc/partitions`: the disks and their partitions.
fn partitions() -> Result<String, Errno> {
    Ok(crate::block::file::partitions())
}

/// `/proc/version`: the release `uname -r` gives, then what really runs.
fn version() -> Result<String, Errno> {
    Ok(format!(
        "Linux version {ABI_TARGET_RELEASE} ({VERSION}) #1 SMP\n"
    ))
}
