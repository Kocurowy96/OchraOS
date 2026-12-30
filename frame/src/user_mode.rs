// SPDX-License-Identifier: GPL-2.0-only

//! User mode (ring 3): entering it, coming back from it, and touching user memory.
//!
//! The kernel crate decides what a syscall does and what happens to a program that faults;
//! it registers two handlers ([`set_syscall_handler`], [`set_fault_handler`]) and sees the
//! user's registers only through [`UserContext`], which cannot be turned into something that
//! would crash the kernel on the way back (e.g. a kernel code selector).
//!
//! User memory is reached only through [`copy_from_user`] and [`copy_to_user`]. They check
//! that the whole range lies in the user half, open SMAP for the copy alone (`stac`/`clac`:
//! with SMAP on, the kernel faults on any user page otherwise), and survive bad pointers: if
//! the copy faults (an unmapped or read-only page), the page fault handler finds the
//! faulting instruction in the fixup table and continues at the copy's error path, so the
//! syscall returns `EFAULT` instead of crashing the kernel.

use core::arch::asm;
use core::fmt;
use core::sync::atomic::Ordering;

use spin::Once;

use crate::arch::cpu::SMAP_ENABLED;
use crate::arch::exceptions::{self, ExceptionFrame};
use crate::arch::gdt::{USER_CODE, USER_DATA};
use crate::arch::interrupts;
use crate::arch::syscall::SYSCALL_VECTOR;
use crate::mm::user::USER_END;

/// The user's registers at a syscall or fault, as the kernel crate may see and change them.
#[repr(transparent)]
pub struct UserContext(ExceptionFrame);

impl UserContext {
    /// The syscall number (RAX).
    pub fn syscall_number(&self) -> u64 {
        self.0.rax
    }

    /// Syscall argument `index` (0–5: RDI, RSI, RDX, R10, R8, R9).
    pub fn argument(&self, index: usize) -> u64 {
        match index {
            0 => self.0.rdi,
            1 => self.0.rsi,
            2 => self.0.rdx,
            3 => self.0.r10,
            4 => self.0.r8,
            5 => self.0.r9,
            _ => panic!("syscalls have six arguments, not {}", index + 1),
        }
    }

    /// Sets the syscall result (RAX): a value, or `-errno` as `u64`.
    pub fn set_result(&mut self, value: u64) {
        self.0.rax = value;
    }

    pub fn instruction_pointer(&self) -> u64 {
        self.0.rip
    }

    pub fn stack_pointer(&self) -> u64 {
        self.0.rsp
    }

    /// Where the program continues. An address outside the user half is caught before
    /// returning (the program then faults instead).
    pub fn set_instruction_pointer(&mut self, address: u64) {
        self.0.rip = address;
    }

    pub fn set_stack_pointer(&mut self, address: u64) {
        self.0.rsp = address;
    }

    /// Starts a new program in this context (`execve`): every general register zero, except
    /// the instruction and stack pointers; flags as at the first entry to user mode.
    pub fn start_program(&mut self, entry: u64, stack: u64) {
        let fresh = fresh_frame(entry, stack);
        self.0 = ExceptionFrame {
            vector: self.0.vector,
            error_code: self.0.error_code,
            ..fresh
        };
    }

    /// The general registers, instruction pointer and flags (for a signal frame).
    pub fn registers(&self) -> Registers {
        let f = &self.0;
        Registers {
            r8: f.r8,
            r9: f.r9,
            r10: f.r10,
            r11: f.r11,
            r12: f.r12,
            r13: f.r13,
            r14: f.r14,
            r15: f.r15,
            rdi: f.rdi,
            rsi: f.rsi,
            rbp: f.rbp,
            rbx: f.rbx,
            rdx: f.rdx,
            rax: f.rax,
            rcx: f.rcx,
            rsp: f.rsp,
            rip: f.rip,
            rflags: f.rflags,
        }
    }

    /// Sets the registers (to run a signal handler, or back from one: `rt_sigreturn`). The
    /// values may come from the program. Of the flags, only those a program may change
    /// itself are taken (Linux's `FIX_EFLAGS`); interrupts stay on and the I/O privilege
    /// level stays 0, so the program cannot gain anything. The selectors are not touched.
    pub fn set_registers(&mut self, registers: &Registers) {
        let f = &mut self.0;
        f.r8 = registers.r8;
        f.r9 = registers.r9;
        f.r10 = registers.r10;
        f.r11 = registers.r11;
        f.r12 = registers.r12;
        f.r13 = registers.r13;
        f.r14 = registers.r14;
        f.r15 = registers.r15;
        f.rdi = registers.rdi;
        f.rsi = registers.rsi;
        f.rbp = registers.rbp;
        f.rbx = registers.rbx;
        f.rdx = registers.rdx;
        f.rax = registers.rax;
        f.rcx = registers.rcx;
        f.rsp = registers.rsp;
        f.rip = registers.rip;
        f.rflags = registers.rflags & USER_FLAGS | FIXED_FLAGS;
    }

    pub(crate) fn frame(&self) -> &ExceptionFrame {
        &self.0
    }

    /// # Safety
    ///
    /// `frame` must describe user mode.
    unsafe fn from_frame(frame: &mut ExceptionFrame) -> &mut Self {
        // SAFETY: `UserContext` is a `repr(transparent)` wrapper of `ExceptionFrame`.
        unsafe { &mut *(frame as *mut ExceptionFrame).cast::<Self>() }
    }
}

/// The user registers a signal frame saves (`struct sigcontext` in Linux).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Registers {
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rsp: u64,
    pub rip: u64,
    pub rflags: u64,
}

/// The flags a user program may set: CF, PF, AF, ZF, SF, TF, DF, OF, RF and AC (Linux's
/// `FIX_EFLAGS`). AC is harmless in ring 3; the kernel clears it on every entry.
pub const USER_FLAGS: u64 = 1 << 0
    | 1 << 2
    | 1 << 4
    | 1 << 6
    | 1 << 7
    | 1 << 8
    | 1 << 10
    | 1 << 11
    | 1 << 16
    | exceptions::ALIGNMENT_CHECK_FLAG;
/// Always set in user mode: IF (bit 9, interrupts on) and bit 1, which is always one.
const FIXED_FLAGS: u64 = 1 << 9 | 1 << 1;

/// A CPU exception raised by a user program.
#[derive(Clone, Copy, Debug)]
pub struct UserFault {
    pub vector: u8,
    pub error_code: u64,
    /// For a page fault: the address the program tried to access.
    pub address: Option<u64>,
}

impl fmt::Display for UserFault {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(exceptions::name(u64::from(self.vector)).0)?;
        if let Some(address) = self.address {
            write!(f, " at {address:#x}")?;
        }
        Ok(())
    }
}

/// What the kernel does just before any return to user mode (after a syscall, interrupt or
/// exception): deliver pending signals, for example. It may change the context.
pub type ReturnHandler = fn(&mut UserContext);
/// What the kernel does for a syscall.
pub type SyscallHandler = fn(&mut UserContext);
/// What the kernel does when a user program faults. If it returns, the program continues
/// from the (possibly changed) context: the faulting instruction runs again, so the handler
/// must have fixed the cause (e.g. mapped the missing stack page), changed the context (e.g.
/// to run a signal handler), or else never return (end the task).
pub type FaultHandler = fn(&mut UserContext, UserFault);

static SYSCALL_HANDLER: Once<SyscallHandler> = Once::new();
static FAULT_HANDLER: Once<FaultHandler> = Once::new();
static RETURN_HANDLER: Once<ReturnHandler> = Once::new();

pub fn set_syscall_handler(handler: SyscallHandler) {
    SYSCALL_HANDLER.call_once(|| handler);
}

pub fn set_fault_handler(handler: FaultHandler) {
    FAULT_HANDLER.call_once(|| handler);
}

pub fn set_return_handler(handler: ReturnHandler) {
    RETURN_HANDLER.call_once(|| handler);
}

/// Handles a syscall, interrupt or exception that came from user mode, runs the return
/// handler, then checks that the frame is fit to return to user mode. Interrupts are off on
/// entry and on return.
pub(crate) fn handle(frame: &mut ExceptionFrame) {
    match frame.vector {
        SYSCALL_VECTOR => {
            let handler = *SYSCALL_HANDLER
                .get()
                .expect("no syscall handler registered");
            interrupts::enable();
            // SAFETY: the frame came from user mode.
            handler(unsafe { UserContext::from_frame(frame) });
            interrupts::disable();
        }
        vector if vector >= u64::from(interrupts::FIRST_VECTOR) => interrupts::dispatch(frame),
        vector => {
            let fault = UserFault {
                vector: vector as u8,
                error_code: frame.error_code,
                address: (vector == exceptions::PAGE_FAULT).then(exceptions::read_cr2),
            };
            report_fault(frame, fault);
        }
    }
    loop {
        if let Some(handler) = RETURN_HANDLER.get() {
            interrupts::enable();
            // SAFETY: the frame came from user mode.
            handler(unsafe { UserContext::from_frame(frame) });
            interrupts::disable();
        }
        // `iretq` to an address in the kernel half would fault in ring 0; treat it as the
        // program's own general protection fault instead (which may run a signal handler,
        // so the return handler runs again).
        if frame.rip < USER_END {
            break;
        }
        let fault = UserFault {
            vector: exceptions::GENERAL_PROTECTION as u8,
            error_code: 0,
            address: None,
        };
        report_fault(frame, fault);
    }
}

fn report_fault(frame: &mut ExceptionFrame, fault: UserFault) {
    let handler = *FAULT_HANDLER.get().expect("no fault handler registered");
    interrupts::enable();
    // SAFETY: the frame came from user mode.
    handler(unsafe { UserContext::from_frame(frame) }, fault);
    interrupts::disable();
}

/// Starts executing user code at `entry` with the stack pointer `stack`, in the current
/// task's address space. Never returns: the task continues in user mode.
pub fn enter(entry: u64, stack: u64) -> ! {
    resume(fresh_frame(entry, stack))
}

/// The registers of a program about to start at `entry` with the stack pointer `stack`.
fn fresh_frame(entry: u64, stack: u64) -> ExceptionFrame {
    let mut frame = ExceptionFrame::zeroed();
    frame.rip = entry;
    frame.cs = u64::from(USER_CODE);
    frame.rflags = FIXED_FLAGS;
    frame.rsp = stack;
    frame.ss = u64::from(USER_DATA);
    frame
}

/// Continues in user mode with the registers `frame` (a copy made for `fork`). Never
/// returns.
pub(crate) fn resume(mut frame: ExceptionFrame) -> ! {
    interrupts::disable();
    // Check the address now, as `handle` does for every return to user mode.
    while frame.rip >= USER_END {
        let fault = UserFault {
            vector: exceptions::GENERAL_PROTECTION as u8,
            error_code: 0,
            address: None,
        };
        report_fault(&mut frame, fault);
    }
    // SAFETY: the frame describes user mode (user selectors, RIP in the user half), lives on
    // this task's kernel stack, and interrupts are off.
    unsafe { exceptions::return_to_user(&frame) }
}

/// A user pointer that is outside the user half or points to memory that is not mapped (or
/// not writable, for a write).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadAddress;

/// Copies are done in pieces of this size, each with interrupts off (see `copy`).
const CHUNK: usize = 4096;

/// Copies `destination.len()` bytes from user address `source`.
pub fn copy_from_user(destination: &mut [u8], source: u64) -> Result<(), BadAddress> {
    check_range(source, destination.len())?;
    for (index, chunk) in destination.chunks_mut(CHUNK).enumerate() {
        let from = source + (index * CHUNK) as u64;
        // SAFETY: `from..from + len` is in the user half (checked above), so a fault there is
        // a page fault that the fixup table turns into an error; `chunk` is valid kernel
        // memory for writes.
        unsafe { copy(chunk.as_mut_ptr(), from as *const u8, chunk.len()) }?;
    }
    Ok(())
}

/// Copies `source` to user address `destination`.
pub fn copy_to_user(destination: u64, source: &[u8]) -> Result<(), BadAddress> {
    check_range(destination, source.len())?;
    for (index, chunk) in source.chunks(CHUNK).enumerate() {
        let to = destination + (index * CHUNK) as u64;
        // SAFETY: as in `copy_from_user`, with the roles swapped.
        unsafe { copy(to as *mut u8, chunk.as_ptr(), chunk.len()) }?;
    }
    Ok(())
}

/// Changes the 32-bit number at user address `address` from `expected` to `new`, in one go for
/// every thread that looks at it. If it is another number, that one is returned as the inner
/// error and stays. `address` must be a multiple of 4, and the page must be writable already: as
/// with [`load_from_user`], nothing is waited for.
pub fn compare_exchange_user(
    address: u64,
    expected: u32,
    new: u32,
) -> Result<Result<(), u32>, BadAddress> {
    check_range(address, size_of::<u32>())?;
    if !address.is_multiple_of(size_of::<u32>() as u64) {
        return Err(BadAddress);
    }
    let smap = SMAP_ENABLED.load(Ordering::Relaxed);
    // As in `copy`: no interrupt while SMAP is open.
    let were_enabled = interrupts::disable();
    if smap {
        // SAFETY: `stac` exists because SMAP is on; `clac` follows below on every path.
        unsafe { asm!("stac", options(nomem, nostack)) };
    }
    let found: u32;
    let failed: u32;
    // SAFETY: the address is in the user half (checked above), so the write touches no memory of
    // the kernel, and a fault at label 2 is a page fault that continues at label 3 (fixup
    // table). `cmpxchg` leaves the number it found in EAX.
    unsafe {
        asm!(
            "2:",
            "lock cmpxchg dword ptr [{address}], {new:e}",
            "xor {failed:e}, {failed:e}",
            "jmp 4f",
            "3:",
            "mov {failed:e}, 1",
            "4:",
            ".pushsection .ochra_fixup, \"a\"",
            ".balign 4",
            ".long 2b - .",
            ".long 3b - .",
            ".popsection",
            new = in(reg) new,
            failed = lateout(reg) failed,
            address = in(reg) address,
            inout("eax") expected => found,
            options(nostack),
        );
    }
    if smap {
        // SAFETY: as for `stac`.
        unsafe { asm!("clac", options(nomem, nostack)) };
    }
    if were_enabled {
        interrupts::enable();
    }
    if failed != 0 {
        Err(BadAddress)
    } else if found == expected {
        Ok(Ok(()))
    } else {
        Ok(Err(found))
    }
}

/// Reads the 32-bit number at user address `address` in one go: a program that changes it with
/// an atomic instruction at the same time is seen either before or after, never halfway.
/// `address` must be a multiple of 4. Never waits, so it may be used while interrupts are off.
pub fn load_from_user(address: u64) -> Result<u32, BadAddress> {
    check_range(address, size_of::<u32>())?;
    if !address.is_multiple_of(size_of::<u32>() as u64) {
        return Err(BadAddress);
    }
    let smap = SMAP_ENABLED.load(Ordering::Relaxed);
    // As in `copy`: no interrupt while SMAP is open.
    let were_enabled = interrupts::disable();
    if smap {
        // SAFETY: `stac` exists because SMAP is on; `clac` follows below on every path.
        unsafe { asm!("stac", options(nomem, nostack)) };
    }
    let value: u32;
    let failed: u32;
    // SAFETY: the address is in the user half (checked above), so a fault at label 2 is a page
    // fault that continues at label 3 (fixup table).
    unsafe {
        asm!(
            "2:",
            "mov {value:e}, dword ptr [{address}]",
            "xor {failed:e}, {failed:e}",
            "jmp 4f",
            "3:",
            "mov {failed:e}, 1",
            "4:",
            ".pushsection .ochra_fixup, \"a\"",
            ".balign 4",
            ".long 2b - .",
            ".long 3b - .",
            ".popsection",
            value = inout(reg) 0u32 => value,
            failed = lateout(reg) failed,
            address = in(reg) address,
            options(nostack, readonly),
        );
    }
    if smap {
        // SAFETY: as for `stac`.
        unsafe { asm!("clac", options(nomem, nostack)) };
    }
    if were_enabled {
        interrupts::enable();
    }
    if failed == 0 {
        Ok(value)
    } else {
        Err(BadAddress)
    }
}

fn check_range(address: u64, length: usize) -> Result<(), BadAddress> {
    match address.checked_add(length as u64) {
        Some(end) if end <= USER_END => Ok(()),
        _ => Err(BadAddress),
    }
}

/// Copies `length` bytes with `rep movsb`; a page fault on the way ends the copy with an
/// error. Interrupts are off meanwhile: an interrupt does not clear the AC flag that `stac`
/// sets, so its handler would run with SMAP open.
///
/// # Safety
///
/// One side must be valid kernel memory for the access; the other must lie in the user half.
unsafe fn copy(destination: *mut u8, source: *const u8, length: usize) -> Result<(), BadAddress> {
    let were_enabled = interrupts::disable();
    let failed: u32;
    if SMAP_ENABLED.load(Ordering::Relaxed) {
        // SAFETY: guaranteed by the caller; a fault at label 2 continues at label 3 (fixup
        // table), which closes SMAP again. `stac`/`clac` exist because SMAP is on.
        unsafe {
            asm!(
                "stac",
                "2:",
                "rep movsb",
                "clac",
                "xor {failed:e}, {failed:e}",
                "jmp 4f",
                "3:",
                "clac",
                "mov {failed:e}, 1",
                "4:",
                ".pushsection .ochra_fixup, \"a\"",
                ".balign 4",
                ".long 2b - .",
                ".long 3b - .",
                ".popsection",
                failed = out(reg) failed,
                inout("rcx") length => _,
                inout("rsi") source => _,
                inout("rdi") destination => _,
                options(nostack),
            );
        }
    } else {
        // SAFETY: as above, without SMAP to open.
        unsafe {
            asm!(
                "2:",
                "rep movsb",
                "xor {failed:e}, {failed:e}",
                "jmp 4f",
                "3:",
                "mov {failed:e}, 1",
                "4:",
                ".pushsection .ochra_fixup, \"a\"",
                ".balign 4",
                ".long 2b - .",
                ".long 3b - .",
                ".popsection",
                failed = out(reg) failed,
                inout("rcx") length => _,
                inout("rsi") source => _,
                inout("rdi") destination => _,
                options(nostack),
            );
        }
    }
    if were_enabled {
        interrupts::enable();
    }
    if failed == 0 { Ok(()) } else { Err(BadAddress) }
}

/// One entry of the fixup table: two offsets, each relative to its own field.
#[repr(C)]
struct Fixup {
    instruction: i32,
    continue_at: i32,
}

/// For a page fault in kernel mode: if it happened in a user memory copy, makes the frame
/// continue at the copy's error path and returns `true`.
pub(crate) fn fix_up(frame: &mut ExceptionFrame) -> bool {
    unsafe extern "C" {
        // SAFETY: defined by `linker.ld` around the `.ochra_fixup` section; only their
        // addresses are used.
        safe static __ochra_fixup_start: u8;
        safe static __ochra_fixup_end: u8;
    }
    let start = &raw const __ochra_fixup_start as usize;
    let end = &raw const __ochra_fixup_end as usize;
    let count = (end - start) / size_of::<Fixup>();
    // SAFETY: the section holds `count` `Fixup` entries (4-byte aligned, written by the
    // `asm!` blocks above) and is read-only data for the kernel's whole life.
    let table = unsafe { core::slice::from_raw_parts(start as *const Fixup, count) };
    for entry in table {
        let field = |offset: &i32| (offset as *const i32 as i64 + i64::from(*offset)) as u64;
        if field(&entry.instruction) == frame.rip {
            frame.rip = field(&entry.continue_at);
            return true;
        }
    }
    false
}
