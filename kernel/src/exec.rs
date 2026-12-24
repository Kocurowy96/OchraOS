// SPDX-License-Identifier: GPL-2.0-only

//! Loading a program from its file into a new address space ("exec"), as Linux does:
//!
//! 0. a file that starts with `#!` is a script: the program to run is the interpreter named
//!    on that line, with the script's path as an argument (`man 2 execve`, "Interpreter
//!    scripts");
//! 1. read the ELF headers and map the segments (at a random address if the program is
//!    position independent — ASLR);
//!    A dynamically linked program names its interpreter (`PT_INTERP`), the dynamic linker
//!    `ld.so`, which is mapped next to it;
//! 2. build the initial stack: the argument and environment strings, then, from the stack
//!    pointer up: `argc`, the `argv` pointers, `NULL`, the `envp` pointers, `NULL`, and the
//!    auxiliary vector ("auxv": pairs of type and value that tell the C library about the
//!    program and the system, `man 3 getauxval`);
//! 3. run it from the ELF entry point with that stack pointer. With an interpreter, that one
//!    starts instead: it finds the program through the auxiliary vector (`AT_PHDR`,
//!    `AT_ENTRY`), loads the libraries, and jumps to the program itself.
//!
//! Nothing is copied from the file: the segments are private mappings of it, so a page comes
//! from the page cache when the program touches it, and all processes that run the program share
//! what they do not change. Pages that hold nothing from the file (`.bss`, the stack below the
//! arguments) are not made here either.
//!
//! While a program runs, nobody can open its file for writing (`ETXTBSY`): its code would
//! change under it.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use ochra_frame::arch::cpu;
use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::Reserve;
use ochra_frame::mm::user::{USER_END, UserAccess, UserSpace};
use ochra_frame::random;

use crate::elf::{self, Elf, Kind};
use crate::errno::{E2BIG, EACCES, EINVAL, EIO, ELIBBAD, ELOOP, ENOEXEC, ENOMEM, Errno};
use crate::file::{OpenFile, flags};
use crate::memory::{
    AddressSpace, FaultError, MappedFile, Memory, STACK_LIMIT, Touch, page_down, page_up,
};
use crate::pressure;
use crate::vfs::{self, Access, Credentials, DenyWrite, InodeRef, VfsFile, Walk, may_access};

/// The argument or environment strings of a program, one after another, each with its NUL:
/// the way they are on its stack and in `/proc/<pid>/cmdline`.
#[derive(Default)]
pub struct Strings {
    bytes: Vec<u8>,
    count: usize,
}

impl Strings {
    pub fn new(strings: &[&[u8]]) -> Result<Self, Errno> {
        let mut all = Self::default();
        for text in strings {
            all.push(text)?;
        }
        Ok(all)
    }

    /// Adds a string (given without a NUL, and with none inside).
    pub fn push(&mut self, text: &[u8]) -> Result<(), Errno> {
        pressure::reserve_room(&mut self.bytes, text.len() + 1)?;
        self.bytes.extend_from_slice(text);
        self.bytes.push(0);
        self.count += 1;
        Ok(())
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// The strings, without their NULs.
    fn iter(&self) -> impl Iterator<Item = &[u8]> {
        self.bytes
            .split_inclusive(|&byte| byte == 0)
            .map(|text| &text[..text.len() - 1])
    }
}

/// A program loaded into a new address space, ready to run.
pub struct Image {
    pub space: Arc<AddressSpace>,
    pub entry: u64,
    pub stack_pointer: u64,
    pub executable: Option<vfs::Path>,
    pub arguments: Arc<Strings>,
    pub environment: Arc<Strings>,
}

/// Most interpreters in a row (a script whose interpreter is a script…), as in Linux.
const MAX_INTERPRETERS: usize = 4;
/// How much of a script's first line counts (Linux's `BINPRM_BUF_SIZE`).
const SCRIPT_LINE: usize = 256;

/// Loads the program at `path` (relative to `cwd`) with the given arguments and
/// environment, as `credentials` may.
pub fn load_program(
    cwd: &vfs::Path,
    credentials: &Credentials,
    path: &str,
    mut arguments: Strings,
    environment: Strings,
) -> Result<Image, Errno> {
    let mut file_path = String::from(path);
    for _ in 0..=MAX_INTERPRETERS {
        let file = ProgramFile::open(cwd, credentials, &file_path)?;
        let mut start = [0; SCRIPT_LINE];
        let length = file.read(0, &mut start)?;
        let start = &start[..length];
        let Some((interpreter, argument)) = script_interpreter(start, file.size)? else {
            return load_elf(cwd, credentials, &file, start, path, arguments, environment);
        };
        // The interpreter gets: its own name, the optional argument from the `#!` line,
        // the script's path, then the original arguments after the first.
        let mut new_arguments = Strings::new(&[interpreter.as_bytes()])?;
        if let Some(argument) = argument {
            new_arguments.push(argument.as_bytes())?;
        }
        new_arguments.push(file_path.as_bytes())?;
        for text in arguments.iter().skip(1) {
            new_arguments.push(text)?;
        }
        arguments = new_arguments;
        file_path = String::from(interpreter);
    }
    Err(ELOOP)
}

/// The file of a program being loaded.
struct ProgramFile {
    path: vfs::Path,
    inode: InodeRef,
    size: u64,
    /// From before the first byte is read, so that what was checked is what runs.
    deny_write: DenyWrite,
}

impl ProgramFile {
    /// Opens the program at `path`: a regular file that `credentials` may execute.
    /// Set-user-ID and set-group-ID bits are ignored until there are users
    /// (`docs/security.md`).
    fn open(cwd: &vfs::Path, credentials: &Credentials, path: &str) -> Result<Self, Errno> {
        let path = cwd.walk(path, Walk::Follow, credentials)?;
        let metadata = path.metadata();
        if !metadata.is_regular() {
            return Err(EACCES);
        }
        may_access(&metadata, credentials, Access::EXECUTE)?;
        let inode = path.inode().clone();
        let deny_write = inode.page_cache().ok_or(EACCES)?.deny_write()?;
        vfs::touch_accessed(&path);
        Ok(Self {
            path,
            size: inode.metadata().size,
            inode,
            deny_write,
        })
    }

    /// The file for mapping its segments.
    fn mapped(&self) -> Result<Arc<MappedFile>, Errno> {
        let file = VfsFile::new(self.path.clone(), flags::O_RDONLY, false)?;
        MappedFile::new(&OpenFile::new(Arc::new(file), 0))?.ok_or(EACCES)
    }

    /// Reads from `offset` into `buffer`; returns how much there was.
    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, Errno> {
        let cache = self.inode.page_cache().ok_or(EACCES)?;
        cache.read(self.inode.as_ref(), offset, buffer, self.size)
    }

    /// The same, but a file that ends before `buffer` is full is a broken program.
    fn read_exact(&self, offset: u64, buffer: &mut [u8]) -> Result<(), Errno> {
        if self.read(offset, buffer)? < buffer.len() {
            return Err(ENOEXEC);
        }
        Ok(())
    }
}

/// For a script (`#!interpreter [argument]` on its first line): the interpreter and the
/// argument, which is the rest of the line (spaces inside included). `None` for any other
/// file. `start` is the first [`SCRIPT_LINE`] bytes of the file, which has `size`.
fn script_interpreter(start: &[u8], size: u64) -> Result<Option<(&str, Option<&str>)>, Errno> {
    let Some(rest) = start.strip_prefix(b"#!") else {
        return Ok(None);
    };
    // A line longer than the buffer would cut the interpreter's name: refused, as Linux.
    let line = match rest.iter().position(|&byte| byte == b'\n') {
        Some(end) => &rest[..end],
        None if size > SCRIPT_LINE as u64 => return Err(ENOEXEC),
        None => rest,
    };
    // Linux handles the line as a C string, which ends at the first NUL.
    let line = line.split(|&byte| byte == 0).next().unwrap_or(line);
    let line = core::str::from_utf8(line).map_err(|_| ENOEXEC)?;
    let line = line.trim_matches([' ', '\t']);
    let (interpreter, argument) = match line.split_once([' ', '\t']) {
        Some((interpreter, argument)) => (interpreter, Some(argument.trim_matches([' ', '\t']))),
        None => (line, None),
    };
    if interpreter.is_empty() {
        return Err(ENOEXEC);
    }
    let argument = argument.filter(|argument| !argument.is_empty());
    Ok(Some((interpreter, argument)))
}

/// Loads the ELF program `file`, which starts with the bytes `start`; `path` is what
/// `execve` was given (for `AT_EXECFN`).
fn load_elf(
    cwd: &vfs::Path,
    credentials: &Credentials,
    file: &ProgramFile,
    start: &[u8],
    path: &str,
    arguments: Strings,
    environment: Strings,
) -> Result<Image, Errno> {
    let elf = read_headers(file, start)?;
    let interpreter = match elf.interpreter {
        Some((offset, length)) => {
            let mut name = alloc::vec![0; length];
            file.read_exact(offset, &mut name)?;
            Some(open_interpreter(cwd, credentials, &name)?)
        }
        None => None,
    };
    let layout = Layout::random();
    let space = AddressSpace::new(layout.mmap_base)?;
    let loaded = load(&space, &elf, file, layout.pie_base)?;
    // Where `mmap` would put it: at the top, with the libraries it loads below it.
    let interpreter = match &interpreter {
        Some((file, elf)) => {
            let span = elf.span()?;
            let base = space.memory.lock().place(0, span.end - span.start, 0)?;
            Some(load(&space, elf, file, base)?)
        }
        None => None,
    };
    let mut memory = space.memory.lock();
    memory.set_program(file.deny_write.clone());
    memory.set_brk_start(loaded.end + layout.brk_gap);
    let stack_pointer = build_stack(
        &space.tables,
        &mut memory,
        layout.stack_top,
        path,
        &arguments,
        &environment,
        &loaded,
        interpreter
            .as_ref()
            .map_or(0, |interpreter| interpreter.bias),
        credentials,
    )?;
    drop(memory);
    Ok(Image {
        space,
        entry: interpreter.as_ref().unwrap_or(&loaded).entry,
        stack_pointer,
        executable: Some(file.path.clone()),
        arguments: Arc::new(arguments),
        environment: Arc::new(environment),
    })
}

/// Reads the headers of the ELF file `file`, which starts with the bytes `start`.
fn read_headers(file: &ProgramFile, start: &[u8]) -> Result<Elf, Errno> {
    let header = elf::parse_header(start)?;
    let mut table = alloc::vec![0; header.table_size];
    file.read_exact(header.table_offset, &mut table)?;
    elf::parse(&header, &table, file.size)
}

/// Opens the interpreter with the path `name` (as in the program's file, with its NUL). Like
/// any program, it must be executable; one that is not a proper ELF file gives `ELIBBAD`.
/// What the interpreter itself names as its interpreter does not count.
fn open_interpreter(
    cwd: &vfs::Path,
    credentials: &Credentials,
    name: &[u8],
) -> Result<(ProgramFile, Elf), Errno> {
    let name = name.strip_suffix(b"\0").ok_or(ENOEXEC)?;
    // Linux handles it as a C string, which ends at the first NUL.
    let name = name.split(|&byte| byte == 0).next().unwrap_or(name);
    let name = core::str::from_utf8(name).map_err(|_| ENOEXEC)?;
    let file = ProgramFile::open(cwd, credentials, name)?;
    let mut start = [0; elf::HEADER_SIZE];
    // A file shorter than an ELF header: `EIO`, as in Linux.
    if file.read(0, &mut start)? < start.len() {
        return Err(EIO);
    }
    let elf = read_headers(&file, &start)
        .map_err(|error| if error == ENOEXEC { ELIBBAD } else { error })?;
    Ok((file, elf))
}

/// Where things go in a new address space; random within the ranges Linux uses on x86-64,
/// so addresses look familiar in a debugger.
struct Layout {
    pie_base: u64,
    stack_top: u64,
    mmap_base: u64,
    brk_gap: u64,
}

impl Layout {
    fn random() -> Self {
        // Linux's TASK_SIZE: the last user page is never mapped.
        const TOP: u64 = USER_END - FRAME_SIZE;
        // Random page counts: 28 bits (1 TiB) for the program and mmap, 22 bits (16 GiB)
        // for the stack, as Linux's defaults (`mmap_rnd_bits`, `STACK_RND_MASK`).
        let pages = |bits: u32| (random::u64() & ((1 << bits) - 1)) * FRAME_SIZE;
        let stack_randomness = 1 << (22 + 12);
        // ELF_ET_DYN_BASE: two thirds of the way up, far from both NULL and the stack.
        let pie_base = page_down(TOP / 3 * 2) + pages(28);
        let stack_top = TOP - pages(22);
        // Room for the largest stack plus its random shift, at least 128 MiB (as Linux).
        let gap = (STACK_LIMIT + stack_randomness).max(128 * 1024 * 1024);
        let mmap_base = TOP - gap - pages(28);
        // The heap starts up to 32 MiB past the program (Linux's `arch_randomize_brk`).
        let brk_gap = pages(13);
        Self {
            pie_base,
            stack_top,
            mmap_base,
            brk_gap,
        }
    }
}

/// What the loader found out, for the stack and the task.
struct Loaded {
    entry: u64,
    /// How far the file's addresses were moved (what `AT_BASE` says about the interpreter).
    bias: u64,
    /// Where the program headers are in memory (0 if no segment loads them).
    header_address: u64,
    header_count: u16,
    /// The first page past the program.
    end: u64,
}

/// Maps the ELF segments, with their permissions; those of a position-independent file from
/// `base` on.
fn load(
    space: &Arc<AddressSpace>,
    elf: &Elf,
    file: &ProgramFile,
    base: u64,
) -> Result<Loaded, Errno> {
    let bias = match elf.kind {
        Kind::Fixed => 0,
        Kind::PositionIndependent => base.checked_sub(elf.span()?.start).ok_or(ENOEXEC)?,
    };
    let mapped = file.mapped()?;
    // Addresses that cannot be mapped are the file's fault.
    let map = |start, end, access, file| {
        space
            .map_program(start, end, access, file)
            .map_err(|error| if error == EINVAL { ENOEXEC } else { error })
    };
    let mut program_end = 0;
    for segment in &elf.segments {
        let access = UserAccess {
            readable: true,
            writable: segment.writable,
            executable: segment.executable,
        };
        let address = segment.address + bias;
        let start = page_down(address);
        let end = page_up(address + segment.memory_size).ok_or(ENOEXEC)?;
        // Whole pages of the file, so what is around the segment in the file is there too. Two
        // segments may share a page of addresses; it is the later one's then, as on Linux.
        // (Linkers put them next to each other in the file as well, so it holds both.)
        let mut file_end = start;
        if segment.file_size > 0 {
            let data_end = address + segment.file_size;
            file_end = page_up(data_end).ok_or(ENOEXEC)?;
            map(
                start,
                file_end,
                access,
                Some((&mapped, segment.offset / FRAME_SIZE)),
            )?;
            // The rest of the last page is `.bss` if the segment has one: zeros.
            if segment.memory_size > segment.file_size && segment.writable {
                zero(space, data_end, file_end)?;
            }
        }
        if file_end < end {
            map(file_end, end, access, None)?;
        }
        program_end = end;
    }
    Ok(Loaded {
        // A wrong address is the program's problem: it faults at once.
        entry: elf.entry.wrapping_add(bias),
        bias,
        header_address: elf
            .header_address
            .map_or(0, |address| address.wrapping_add(bias)),
        header_count: elf.header_count,
        end: program_end,
    })
}

/// Zeroes `start..end`, which is in one page that the program may write to.
fn zero(space: &AddressSpace, start: u64, end: u64) -> Result<(), Errno> {
    const ZEROS: [u8; FRAME_SIZE as usize] = [0; FRAME_SIZE as usize];
    if start == end {
        return Ok(());
    }
    // As if the program wrote to it: the page becomes its own copy.
    space
        .fault(start, Touch::Write, Reserve::Keep)
        .map_err(|error| match error {
            FaultError::NoMemory => ENOMEM,
            _ => EIO,
        })?;
    space
        .tables
        .write_bytes(start, &ZEROS[..(end - start) as usize])
        .map_err(|_| ENOMEM)
}

/// Auxiliary vector types (`include/uapi/linux/auxvec.h`).
mod auxv {
    pub const NULL: u64 = 0;
    pub const PHDR: u64 = 3;
    pub const PHENT: u64 = 4;
    pub const PHNUM: u64 = 5;
    pub const PAGESZ: u64 = 6;
    pub const BASE: u64 = 7;
    pub const FLAGS: u64 = 8;
    pub const ENTRY: u64 = 9;
    pub const UID: u64 = 11;
    pub const EUID: u64 = 12;
    pub const GID: u64 = 13;
    pub const EGID: u64 = 14;
    pub const PLATFORM: u64 = 15;
    pub const HWCAP: u64 = 16;
    pub const CLKTCK: u64 = 17;
    pub const SECURE: u64 = 23;
    pub const RANDOM: u64 = 25;
    pub const HWCAP2: u64 = 26;
    pub const EXECFN: u64 = 31;
    pub const MINSIGSTKSZ: u64 = 51;
}

/// Writes the initial stack below `top` and returns the stack pointer for the program.
///
/// From the top down: eight zero bytes, the program's path, the environment strings, the
/// arguments, 16 random bytes (`AT_RANDOM`), the name of the platform, a random gap, and the table of pointers that
/// the stack pointer points to.
#[allow(clippy::too_many_arguments)] // Each of them is one more thing the stack tells.
fn build_stack(
    space: &UserSpace,
    memory: &mut Memory,
    top: u64,
    path: &str,
    arguments: &Strings,
    environment: &Strings,
    loaded: &Loaded,
    interpreter_base: u64,
    credentials: &Credentials,
) -> Result<u64, Errno> {
    let strings = path.len() + 1 + environment.bytes().len() + arguments.bytes().len();
    let pointers = (arguments.count() + environment.count()) * size_of::<u64>();
    // Linux allows a quarter of the stack limit for arguments and environment.
    if (strings + pointers) as u64 > STACK_LIMIT / 4 {
        return Err(E2BIG);
    }
    let execfn = top - 8 - (path.len() as u64 + 1);
    let environment_start = execfn - environment.bytes().len() as u64;
    let arguments_start = environment_start - arguments.bytes().len() as u64;
    let mut random_bytes = [0; 16];
    random::fill(&mut random_bytes);
    let random_address = arguments_start - random_bytes.len() as u64;
    // The kind of CPU, for `$PLATFORM` in library paths.
    const PLATFORM: &[u8] = b"x86_64\0";
    let platform = random_address - PLATFORM.len() as u64;

    // In the order Linux has them, which programs do not need, but people compare.
    let auxiliary = [
        (auxv::MINSIGSTKSZ, crate::signal::SMALLEST_STACK),
        // What the CPU can do: the bits of CPUID leaf 1, EDX. The C library asks CPUID itself.
        (auxv::HWCAP, u64::from(cpu::features())),
        (auxv::PAGESZ, FRAME_SIZE),
        (auxv::CLKTCK, crate::time::USER_HZ),
        (auxv::PHDR, loaded.header_address),
        (auxv::PHENT, u64::from(elf::PROGRAM_HEADER_SIZE)),
        (auxv::PHNUM, u64::from(loaded.header_count)),
        // The interpreter's address; 0 without one.
        (auxv::BASE, interpreter_base),
        (auxv::FLAGS, 0),
        (auxv::ENTRY, loaded.entry),
        (auxv::UID, u64::from(credentials.user)),
        (auxv::EUID, u64::from(credentials.effective_user)),
        (auxv::GID, u64::from(credentials.group)),
        (auxv::EGID, u64::from(credentials.effective_group)),
        (auxv::SECURE, 0),
        (auxv::RANDOM, random_address),
        // What the kernel lets programs do, such as setting the FS base themselves
        // (`wrfsbase`): nothing yet.
        (auxv::HWCAP2, 0),
        (auxv::EXECFN, execfn),
        (auxv::PLATFORM, platform),
        (auxv::NULL, 0),
    ];
    // `argc`, both lists of pointers with their NULLs, and the auxiliary vector.
    let words = 1 + arguments.count() + 1 + environment.count() + 1 + 2 * auxiliary.len();
    // A random shift of up to 8 KiB (Linux's `arch_align_stack`); the stack pointer must be
    // 16-byte aligned at the entry point.
    let table_end = platform - random::u64() % 8192;
    let stack_pointer = (table_end - words as u64 * 8) & !15;

    memory.map_stack(top, stack_pointer)?;
    memory.fill(space, random_address, &random_bytes)?;
    memory.fill(space, platform, PLATFORM)?;
    memory.fill(space, arguments_start, arguments.bytes())?;
    memory.fill(space, environment_start, environment.bytes())?;
    // The byte after the path stays zero: its NUL.
    memory.fill(space, execfn, path.as_bytes())?;

    let mut table = WordWriter {
        memory,
        space,
        address: stack_pointer,
        buffer: [0; 512],
        used: 0,
    };
    table.push(arguments.count() as u64)?;
    for (strings, start) in [
        (arguments, arguments_start),
        (environment, environment_start),
    ] {
        let mut address = start;
        for text in strings.iter() {
            table.push(address)?;
            address += text.len() as u64 + 1;
        }
        table.push(0)?;
    }
    for (kind, value) in auxiliary {
        table.push(kind)?;
        table.push(value)?;
    }
    table.flush()?;
    Ok(stack_pointer)
}

/// Writes 64-bit words one after another into a new program's memory, some at a time: the
/// pointer lists can be long, and need no copy in the kernel.
struct WordWriter<'a> {
    memory: &'a Memory,
    space: &'a UserSpace,
    /// Where the buffered bytes go.
    address: u64,
    buffer: [u8; 512],
    used: usize,
}

impl WordWriter<'_> {
    fn push(&mut self, word: u64) -> Result<(), Errno> {
        if self.used == self.buffer.len() {
            self.flush()?;
        }
        self.buffer[self.used..self.used + 8].copy_from_slice(&word.to_le_bytes());
        self.used += 8;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Errno> {
        self.memory
            .fill(self.space, self.address, &self.buffer[..self.used])?;
        self.address += self.used as u64;
        self.used = 0;
        Ok(())
    }
}
