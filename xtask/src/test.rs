// SPDX-License-Identifier: MIT OR Apache-2.0

//! `cargo xtask test`: boots the kernel in QEMU without a window and checks the serial log.
//!
//! The kernel is built with the `selftest` feature, and booted once per [`CASES`] entry with a
//! different kernel command line: a normal boot, and boots that deliberately crash the kernel
//! to check that the crash report is right. Some cases boot the release kernel instead
//! (`Case::profile`), which has no self-tests.
//!
//! The kernel never shuts the machine down; it halts. So QEMU's serial output is read line by
//! line, and QEMU is stopped once the kernel prints a line that means "nothing more will
//! come" (or after a timeout). Each log is saved as `build/test-<name>.log`; the log of a
//! failed boot, with QEMU's own error output, is also kept as `build/failed/<name>-<time>.log`,
//! so a rare failure is not overwritten by the next run.
//!
//! `cargo xtask test boot onecpu --repeat 10` boots only the named cases, each ten times; the
//! checks across boots then run on every log of the cases they need, and are left out when
//! those cases were not booted.
//!
//! The `usertests` boot runs the syscall test programs (`userspace/tests/`) in OchraOS; their
//! output and exit status must be exactly what the same binaries give on the host Linux.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::disk::{self, Disks};
use crate::{Profile, Result, build_dir, build_kernel, image, limine, qemu, step, userspace};

struct Case {
    name: &'static str,
    /// Kernel command line.
    command_line: &'static str,
    /// Extra QEMU arguments (a later `-cpu` replaces the default one).
    qemu_args: &'static [&'static str],
    /// Whether the boot image has the initramfs; without it the kernel boots from the disk
    /// `root=` names.
    initramfs: bool,
    /// Which kernel: with the self-tests ([`Profile::Debug`]), or the one people run, compiled
    /// with other optimisations and with smaller stacks.
    profile: Profile,
    /// Lines that must appear in the log, in this order (each matched as a substring).
    expected: &'static [&'static str],
    /// Lines that must appear somewhere in the kernel log, in any order.
    anywhere: &'static [&'static str],
}

/// Lines that must appear in every boot, before the kernel does anything case-specific.
const BOOT: &[&str] = &[
    r"/\_____/\",
    "OchraOS",
    "bootloader: Limine",
    "GDT, TSS and IDT loaded",
    "CPU protections:",
    "random: ChaCha20 seeded",
    "physical memory:",
    "page tables:",
    "heap:",
    "interrupts: legacy PIC masked, local APIC in",
    "timer: local APIC timer at 100 Hz",
    // The test disks (`disk.rs`) as two NVMe controllers; the second one claims to be
    // Intel's, and its disk's primary GPT header is damaged.
    "acpi: revision 2",
    "ioapic: GSIs 0..=23 masked",
    "ttyS0: input by interrupt (IRQ 4, GSI 4",
    "pci: 9 functions on 1 buses",
    "nvme0: QEMU NVMe Ctrl (serial OCHRA-DISK-0",
    "up to 512 KiB per command",
    "nvme0: MSI-X, vector",
    "nvme0n1: 131072 blocks of 512 bytes (64 MiB), writable",
    "nvme0n1: GPT (primary header), 3 partitions: nvme0n1p1 \"ochra-pattern\" 16384 KiB",
    "nvme1: QEMU NVMe Ctrl (serial OCHRA-DISK-1",
    "up to 16 KiB per command",
    "nvme1: MSI-X, vector",
    "nvme1n1: 131072 blocks of 512 bytes (64 MiB), read-only (not a QEMU disk)",
    // The large disk, 2 TiB and 16 GiB (sparse), as nvme1's second namespace and on SATA.
    "nvme1n2: 4328521728 blocks of 512 bytes (2113536 MiB), read-only (not a QEMU disk)",
    "nvme1n1: the primary GPT header is bad (the header CRC32 does not match); using the backup",
    "nvme1n1: GPT (backup header), 3 partitions",
    "nvme1n2: no partitions",
    // The filesystems `/checks/write` changes (`written.rs`): ext4 on nvme2's first
    // namespace, one marked read-only on its second, and ext2 on SATA port 4. The EROFS
    // disk is nvme2's third namespace (`erofs.rs`).
    "nvme2: QEMU NVMe Ctrl (serial OCHRA-DISK-2",
    "nvme2n1: 65536 blocks of 512 bytes (32 MiB), writable",
    "nvme2n2: 8192 blocks of 512 bytes (4 MiB), writable",
    "nvme2n3: 16384 blocks of 512 bytes (8 MiB), writable",
    "nvme2n1: no partitions",
    "nvme2n2: no partitions",
    "nvme2n3: no partitions",
    // The q35 machine's SATA controller: the boot image on port 0, then the test disks; the
    // second one has a model other than QEMU's.
    "ahci0: AHCI 1.0, 6 ports implemented",
    "ahci0: MSI, vector",
    "sda: QEMU HARDDISK (serial OCHRA-BOOT",
    "sda: port 0, 131072 blocks of 512 bytes (64 MiB), writable",
    "sdb: QEMU HARDDISK (serial OCHRA-SATA-1",
    "sdb: port 1, 131072 blocks of 512 bytes (64 MiB), writable",
    "sdc: OCHRA FOREIGN DISK (serial OCHRA-SATA-2",
    "sdc: port 2, 131072 blocks of 512 bytes (64 MiB), read-only (not a QEMU disk)",
    "sdd: OCHRA BIG DISK (serial OCHRA-SATA-3",
    "sdd: port 3, 4328521728 blocks of 512 bytes (2113536 MiB), read-only (not a QEMU disk)",
    "sde: QEMU HARDDISK (serial OCHRA-SATA-4",
    "sde: port 4, 32768 blocks of 512 bytes (16 MiB), writable",
    "sda: no partitions",
    "sdb: GPT (primary header), 3 partitions: sdb1 \"ochra-pattern\" 16384 KiB",
    "sdc: GPT (primary header), 3 partitions",
    "sdd: no partitions",
    "sde: no partitions",
    "storage: 23 block devices",
    "self-test random: ok",
    "self-test frames: ok",
    "self-test heap: ok",
    "self-test cpus: ok",
    "self-test interrupts: ok",
    "self-test timer: ok",
    "self-test user space: ok",
    "self-test terminal: ok",
    "self-test acpi: ok",
    "self-test pci: ok",
    "self-test block layer: ok",
    "self-test ahci error recovery: ok (sdb)",
    "self-test block cache: ok",
    "self-test disks: ok",
    "self-test root: ok",
    "self-test ext4: ok (",
    "breakpoint (int3) at",
];

const CASES: &[Case] = &[
    Case {
        name: "boot",
        // `/init` runs `/checks/write` only when asked.
        command_line: "ochra.checks=write",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "started /init as process 1",
            "init: running as process 1",
            "Hello from musl",
            "init: /bin/hello exited with status 0",
            "init: pipeline OCHRA",
            "init: counted 5 lines",
            "init: sum of squares 14",
            "init: false gave 1",
            "init: subshell gave 7",
            "init: background job gave 9",
            "init: trap ran for USR1",
            "init: ochra ochra ochra from yes",
            "init: here-document with 42",
            "init: files ochra tree/branch tree/link note",
            "init: /tmp holds 2 entries again",
            // The disks: /proc/partitions as Linux formats it, the block device files, and
            // the pattern partitions read whole (their checksums: `check_partition_sums`).
            "major minor  #blocks  name",
            " 259        0      65536 nvme0n1",
            " 259        1      16384 nvme0n1p1",
            " 259        2       8192 nvme0n1p2",
            " 259        3      38912 nvme0n1p3",
            " 259        4      65536 nvme1n1",
            " 259        5      16384 nvme1n1p1",
            " 259        6       8192 nvme1n1p2",
            " 259        7      38912 nvme1n1p3",
            " 259        8 2164260864 nvme1n2",
            " 259        9      32768 nvme2n1",
            " 259       10       4096 nvme2n2",
            " 259       11       8192 nvme2n3",
            "   8        0      65536 sda",
            "   8       16      65536 sdb",
            "   8       17      16384 sdb1",
            "   8       18       8192 sdb2",
            "   8       19      38912 sdb3",
            "   8       32      65536 sdc",
            "   8       33      16384 sdc1",
            "   8       34       8192 sdc2",
            "   8       35      38912 sdc3",
            "   8       48 2164260864 sdd",
            "   8       64      16384 sde",
            "blockdev: all 180 checks passed",
            "ext4: all checks passed (",
            "erofs: all checks passed (",
            "/dev/sdc3 on /tmp/mnt type ext4 (ro,relatime)",
            "init: mounted one inode, many names, 5000 files",
            "write (nvme2n1, ext4): all ",
            "write (sde, ext2): all ",
            "init: nvme0n1p1 sha256 ",
            "init: nvme1n1p1 sha256 ",
            "init: sdb1 sha256 ",
            "init: sdc1 sha256 ",
            "init: checks done",
            "init: starting a shell",
            // Job control on the console: Ctrl-C, Ctrl-Z, jobs, fg.
            "sleeping 42",
            "interrupted 130",
            "stopping 42",
            "Stopped",
            "listed 2",
            // The continued job slept on until Ctrl-C (130: killed by SIGINT).
            "shell got 42 after 130",
            "init: the shell exited with status 3",
            "init: starting a shell",
        ],
        anywhere: &[
            // `yes`, ended by SIGPIPE when `head` is done (the kernel logs it).
            "(/bin/yes) killed by signal 13",
            // The jobs typed into the interactive shell.
            "(/bin/sleep) killed by signal 2",
            "(/bin/sleep) stopped by signal 20",
            "(/bin/sleep) continued",
            "smp: 4 CPUs",
            "cpu 1 online",
            "cpu 2 online",
            "cpu 3 online",
            "hello from ring 3",
            "user task hello exited with status 0",
            "self-test disk reader 1: 40 reads checked",
            "self-test disk reader 2: 40 reads checked",
            "self-test disk reader 3: 40 reads checked",
            "self-test disk interrupts: ok",
            "self-test lock contention: ok",
            "self-test epoll: ok",
            // The keys typed on the console came by interrupt.
            "ttyS0: first input interrupt",
            "boot finished, idling",
        ],
    },
    // The syscall test programs; their results are compared with the host afterwards.
    Case {
        name: "usertests",
        command_line: "test=usertests",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "programs finished",
            "no frames or heap memory leaked",
            "boot finished, idling",
        ],
        anywhere: &[],
    },
    // Init must never end: the kernel panics, as Linux does. `/bin/hello` exits at once.
    Case {
        name: "initexit",
        command_line: "rdinit=/bin/hello",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "started /bin/hello as process 1",
            "Hello from musl",
            "KERNEL PANIC",
            "init (process 1) exited with status 0",
        ],
        anywhere: &[],
    },
    Case {
        name: "pagefault",
        command_line: "test=pagefault",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "CPU EXCEPTION: Page fault (#PF, vector 14)",
            "stopped 3 other CPUs",
            "write to a non-present page, in kernel mode",
            "address  0x00000000deadbeef",
            // Nothing is mapped in the lower half, so the walk ends at its first entry.
            "pml4e 0x0\n",
            "system halted",
        ],
        anywhere: &[],
    },
    Case {
        name: "doublefault",
        command_line: "test=doublefault",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "CPU EXCEPTION: Double fault (#DF, vector 8)",
            "stopped 3 other CPUs",
            "system halted",
        ],
        anywhere: &[],
    },
    Case {
        name: "wx",
        command_line: "test=wx",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "CPU EXCEPTION: Page fault (#PF, vector 14)",
            "write to a page without the needed permission, in kernel mode",
            "system halted",
        ],
        anywhere: &[],
    },
    Case {
        name: "nx",
        command_line: "test=nx",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "CPU EXCEPTION: Page fault (#PF, vector 14)",
            "instruction fetch from a page without the needed permission, in kernel mode",
            "system halted",
        ],
        anywhere: &[],
    },
    Case {
        name: "guardpage",
        command_line: "test=guardpage",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "CPU EXCEPTION: Page fault (#PF, vector 14)",
            "write to a non-present page, in kernel mode",
            "system halted",
        ],
        anywhere: &[],
    },
    Case {
        name: "smep",
        command_line: "test=smep",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "CPU EXCEPTION: Page fault (#PF, vector 14)",
            "instruction fetch from a page without the needed permission, in kernel mode",
            "address  0x0000000010000000",
            "  pte 0x",
            "system halted",
        ],
        anywhere: &[],
    },
    Case {
        name: "smap",
        command_line: "test=smap",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "CPU EXCEPTION: Page fault (#PF, vector 14)",
            "read from a page without the needed permission, in kernel mode",
            "address  0x0000000010000000",
            "system halted",
        ],
        anywhere: &[],
    },
    // User programs that break the rules are killed; the kernel carries on.
    Case {
        name: "userkernel",
        command_line: "test=userkernel",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &["boot finished, idling"],
        anywhere: &["user task kernel killed: Page fault at 0xffff800000000000"],
    },
    Case {
        name: "userhlt",
        command_line: "test=userhlt",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &["boot finished, idling"],
        anywhere: &["user task hlt killed: General protection"],
    },
    // An AP takes a double fault: it must land on that AP's own interrupt stack.
    Case {
        name: "apdoublefault",
        command_line: "test=apdoublefault",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "CPU EXCEPTION: Double fault (#DF, vector 8)",
            "on cpu 1",
            "stopped 3 other CPUs",
            "system halted",
        ],
        anywhere: &[],
    },
    // A task overflows its stack into the guard page.
    Case {
        name: "taskstack",
        command_line: "test=taskstack",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "CPU EXCEPTION: Double fault (#DF, vector 8)",
            "stopped 3 other CPUs",
            "system halted",
        ],
        anywhere: &[],
    },
    // A machine with a single core still boots (a later `-smp` replaces the default one).
    Case {
        name: "onecpu",
        command_line: "",
        qemu_args: &["-smp", "1"],
        initramfs: true,
        profile: Profile::Debug,
        expected: &["boot finished, idling"],
        anywhere: &["smp: 1 CPUs, 0 started besides the boot CPU"],
    },
    // Programs that use up all memory (`userspace/checks/lowmemory.c`): only they are killed
    // or get errors, and the shell answers all the while (docs/memory.md).
    Case {
        name: "lowmemory",
        command_line: "",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Debug,
        expected: &[
            "init: starting a shell",
            "Out of memory: Killed process",
            "lowmemory: a fork bomb is running, shell?",
            "shell answers 42 beside the bomb",
            "lowmemory: everybody watches the terminal, shell?",
            "shell answers 45 while watched",
            "lowmemory: memory is short, shell?",
            "shell answers 43 without memory",
            "lowmemory: it is over, shell?",
            "shell answers 44 as before",
            "lowmemory: all 50 checks passed",
        ],
        anywhere: &["boot finished, idling"],
    },
    // The release kernel: the checks of `boot` and `lowmemory` in one boot.
    Case {
        name: "release",
        command_line: "debug ochra.checks=write",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Release,
        expected: &[
            "blockdev: all 180 checks passed",
            "ext4: all checks passed (",
            "erofs: all checks passed (",
            "write (nvme2n1, ext4): all 170 checks passed",
            "write (sde, ext2): all 170 checks passed",
            "init: checks done",
            "init: starting a shell",
            "Out of memory: Killed process",
            "shell answers 42 beside the bomb",
            "shell answers 45 while watched",
            "shell answers 43 without memory",
            "shell answers 44 as before",
            "lowmemory: all 70 checks passed",
        ],
        anywhere: &["boot finished, idling"],
    },
    // Init, too, runs out of memory: it may use a part of the reserve, then it waits (a kernel
    // without init cannot go on, so it is not killed) until somebody else gives memory back.
    // Without the self-tests, which need memory at the same time.
    Case {
        name: "lowmemoryinit",
        command_line: "rdinit=/checks/lowmemory",
        qemu_args: &[],
        initramfs: true,
        profile: Profile::Release,
        expected: &[
            "started /checks/lowmemory as process 1",
            "lowmemory: init asks for more than there is",
            "Out of memory: init waits until some is freed",
            "lowmemory: a child gives memory back",
            "lowmemory: init has its memory",
        ],
        anywhere: &["boot finished, idling"],
    },
    // The same boot on a CPU without x2APIC, so the xAPIC (memory-mapped) path is tested too.
    Case {
        name: "xapic",
        command_line: "",
        qemu_args: &["-cpu", "max,-x2apic"],
        initramfs: true,
        profile: Profile::Debug,
        expected: &["boot finished, idling"],
        anywhere: &["local APIC in xAPIC mode"],
    },
    // Stage 3 "Done when": the system boots from ext4 on a virtual disk. No initramfs, so the
    // kernel mounts the partition `root=` names (partition 3 of the NVMe test disk), for
    // writing, and starts `/sbin/init` from it (`docs/vfs.md`); init writes a file there,
    // which xtask finds in the image afterwards (`disk::check_root`).
    Case {
        name: ROOT_WRITTEN,
        command_line: "root=PARTUUID=4f434852-4100-4000-8000-000000000003 rootwait rw",
        qemu_args: &[],
        initramfs: false,
        profile: Profile::Debug,
        expected: &[
            "VFS: Mounted root (ext4 filesystem) on device 259:3.",
            "started /sbin/init as process 1",
            "init: running as process 1",
            "init: root /dev/root / ext4 rw,relatime 0 0",
            "Hello from musl",
            "init: /bin/hello from the root disk exited with status 0",
            // The log loses the space at the end of the line.
            "init: mounted on / /dev /dev/pts /tmp /proc /sys",
            "init: wrote 35 bytes to the root disk",
            "init: checks done",
            "init: starting a shell",
            "written by init from the root disk",
            "shell on the root disk 42",
        ],
        anywhere: &[
            "vfs: root is an empty tmpfs (no initramfs)",
            "boot finished, idling",
        ],
    },
    // The root on a disk that may not be written (SATA, not QEMU's model), asked for
    // writing: like Linux, the kernel mounts it read-only after `EACCES`. The name in /dev,
    // and init named by `init=`.
    Case {
        name: "rootsata",
        command_line: "root=/dev/sdc3 rw init=/init",
        qemu_args: &[],
        initramfs: false,
        profile: Profile::Debug,
        expected: &[
            "VFS: Mounted root (ext4 filesystem) readonly on device 8:35.",
            "started /init as process 1",
            "init: root /dev/root / ext4 ro,relatime 0 0",
            "init: the root disk is read-only",
            "init: checks done",
            "init: starting a shell",
            "shell on the root disk 42",
        ],
        anywhere: &["boot finished, idling"],
    },
    // The root on EROFS, asked for writing: mounted, but read-only, as on Linux. The type is
    // found by trying each.
    Case {
        name: "rooterofs",
        command_line: "root=/dev/nvme2n3 rw",
        qemu_args: &[],
        initramfs: false,
        profile: Profile::Debug,
        expected: &[
            "VFS: Mounted root (erofs filesystem) readonly on device 259:11.",
            "started /sbin/init as process 1",
            "init: root /dev/root / erofs ro,relatime 0 0",
            "Hello from musl",
            "init: /bin/hello from the root disk exited with status 0",
            "init: mounted on / /dev /dev/pts /tmp /proc /sys",
            "init: the root disk is read-only",
            "init: checks done",
            "init: starting a shell",
            "shell on the root disk 42",
        ],
        anywhere: &["boot finished, idling"],
    },
    // A `root=` that names no device: Linux's messages, every partition with its PARTUUID
    // to choose from, and a panic.
    Case {
        name: "rootbad",
        command_line: "root=PARTUUID=4f434852-4100-4000-8000-0000000000ff",
        qemu_args: &[],
        initramfs: false,
        profile: Profile::Debug,
        expected: &[
            "VFS: Cannot open root device \"PARTUUID=4f434852-4100-4000-8000-0000000000ff\" \
             or unknown-block(0,0): error -6",
            "Please append a correct \"root=\" boot option; here are the available partitions:",
            "103:00000      65536 nvme0n1  driver: nvme",
            "  103:00003      38912 nvme0n1p3 4f434852-4100-4000-8000-000000000003",
            "0810      65536 sdb  driver: sd",
            "  0813      38912 sdb3 4f434852-4100-4000-8000-000000000023",
            "  0823      38912 sdc3 4f434852-4100-4000-8000-000000000033",
            "List of all bdev filesystems:",
            " ext3",
            " ext2",
            " ext4",
            " erofs",
            "KERNEL PANIC",
            "VFS: Unable to mount root fs on unknown-block(0,0)",
        ],
        anywhere: &[],
    },
    // `root=UUID=` is for an initramfs, as on Linux: the kernel says so.
    Case {
        name: "rootuuid",
        command_line: "root=UUID=4f434852-0000-4000-8000-000000000003",
        qemu_args: &[],
        initramfs: false,
        profile: Profile::Debug,
        expected: &[
            "VFS: Cannot open root device \"UUID=4f434852-0000-4000-8000-000000000003\" or \
             unknown-block(0,0): error -6",
            "VFS: root=UUID= names a filesystem, which an initramfs resolves (as on Linux); \
             use root=PARTUUID=",
            "KERNEL PANIC",
            "VFS: Unable to mount root fs on unknown-block(0,0)",
        ],
        anywhere: &[],
    },
    // A partition without a filesystem: every type tried, then a panic.
    Case {
        name: "rootnofs",
        command_line: "root=/dev/nvme0n1p1",
        qemu_args: &[],
        initramfs: false,
        profile: Profile::Debug,
        expected: &[
            "List of all partitions:",
            "  103:00001      16384 nvme0n1p1 4f434852-4100-4000-8000-000000000001",
            "No filesystem could mount root, tried:  ext3 ext2 ext4 erofs",
            "KERNEL PANIC",
            "VFS: Unable to mount root fs on \"/dev/nvme0n1p1\" or unknown-block(259,1)",
        ],
        anywhere: &[],
    },
    // An `init=` that does not exist on the root: a panic, as on Linux.
    Case {
        name: "initbad",
        command_line: "root=PARTUUID=4f434852-4100-4000-8000-000000000003 init=/missing",
        qemu_args: &[],
        initramfs: false,
        profile: Profile::Debug,
        expected: &[
            "VFS: Mounted root (ext4 filesystem) readonly on device 259:3.",
            "KERNEL PANIC",
            "Requested init /missing failed (error -2).",
        ],
        anywhere: &[],
    },
];

/// Text that must never appear, except where a case expects it. `: not found` is the
/// shell's answer to a command that is not there (a BusyBox applet left out).
const FORBIDDEN: &[&str] = &["KERNEL PANIC", "CPU EXCEPTION", "ERROR", ": not found"];

/// After one of these lines the kernel prints nothing more (except, for a panic, the message).
const FINAL_LINES: &[&str] = &["idling", "system halted", "KERNEL PANIC"];

/// Keys typed on the serial console during a boot (as if on a terminal), step by step; that
/// boot is complete only when every line in `until` has appeared (or on a crash), since
/// `/init` keeps running after the kernel reports "idling".
pub struct Typing {
    pub case: &'static str,
    pub steps: &'static [Keys],
    pub until: &'static [&'static str],
}

/// One step: `keys` are typed once a line containing `after` appears (after the previous
/// step was typed) and `delay` has passed. The delay gives the shell time to hand the
/// terminal to a job (or take it back): a Ctrl-C typed while the shell's line editor still
/// has the terminal in raw mode would be read as a character, not become a signal.
pub struct Keys {
    after: &'static str,
    delay: Duration,
    keys: &'static str,
}

const NOW: Duration = Duration::ZERO;
const SETTLE: Duration = Duration::from_millis(1500);

/// A job that says it runs, then sleeps in the foreground (`exec`, so the job's process is
/// `sleep` itself). The arithmetic makes the job's line differ from the typed command.
const SLEEPING_JOB: &str = "sh -c 'echo sleeping $((6*7)); exec sleep 100'\r";
const STOPPING_JOB: &str = "sh -c 'echo stopping $((6*7)); exec sleep 100'\r";

/// Runs `/checks/lowmemory` in the background, so that the shell is there meanwhile. `kill` and
/// `echo` are built into the shell; the last answer takes a new process (`seq`).
const LOW_MEMORY: &[Keys] = &[
    Keys {
        after: "init: starting a shell",
        delay: NOW,
        keys: "/checks/lowmemory & check=$!\r",
    },
    Keys {
        after: "a fork bomb is running, shell?",
        delay: NOW,
        keys: "echo shell answers $((6 * 7)) beside the bomb; kill -USR1 $check\r",
    },
    Keys {
        after: "everybody watches the terminal, shell?",
        delay: NOW,
        keys: "echo shell answers $((6 * 7 + 3)) while watched; kill -USR1 $check\r",
    },
    Keys {
        after: "memory is short, shell?",
        delay: NOW,
        keys: "echo shell answers $((6 * 7 + 1)) without memory; kill -USR1 $check\r",
    },
    Keys {
        after: "it is over, shell?",
        delay: NOW,
        keys: "echo shell answers $(seq 44 44) as before; kill -USR1 $check\r",
    },
];

const TYPING: &[Typing] = &[
    Typing {
        case: "boot",
        // Enter sends a carriage return, as on a real terminal. Ctrl-C is 0x03, Ctrl-Z 0x1a.
        steps: &[
            Keys {
                after: "init: starting a shell",
                delay: NOW,
                keys: SLEEPING_JOB,
            },
            Keys {
                after: "sleeping 42",
                delay: SETTLE,
                keys: "\x03",
            },
            // The terminal echoes ^C; the shell ends the line.
            Keys {
                after: "^C",
                delay: SETTLE,
                keys: "echo interrupted $?\r",
            },
            Keys {
                after: "interrupted 130",
                delay: NOW,
                keys: STOPPING_JOB,
            },
            Keys {
                after: "stopping 42",
                delay: SETTLE,
                keys: "\x1a",
            },
            // ash reports the job as "[1]+  Stopped  sh -c ...".
            Keys {
                after: "Stopped",
                delay: SETTLE,
                keys: "jobs; echo listed $((1+1))\r",
            },
            Keys {
                after: "listed 2",
                delay: NOW,
                keys: "fg\r",
            },
            // `fg` prints the job's command, then gives it the terminal and continues it.
            Keys {
                after: "exec sleep 100",
                delay: SETTLE,
                keys: "\x03",
            },
            Keys {
                after: "^C",
                delay: SETTLE,
                keys: "echo shell got $((6 * 7)) after $?\rexit 3\r",
            },
        ],
        until: &["init: the shell exited with status 3", "idling"],
    },
    Typing {
        case: "lowmemory",
        steps: LOW_MEMORY,
        until: &["lowmemory: finished", "idling"],
    },
    Typing {
        case: "release",
        steps: LOW_MEMORY,
        until: &["lowmemory: finished", "idling"],
    },
    Typing {
        case: "lowmemoryinit",
        steps: &[],
        until: &["lowmemory: init has its memory", "idling"],
    },
    // The shell on a root disk answers.
    Typing {
        case: ROOT_WRITTEN,
        steps: &[Keys {
            after: "init: starting a shell",
            delay: NOW,
            keys: "cat /written-at-boot; echo shell on the root disk $((6 * 7))\r",
        }],
        until: &["shell on the root disk 42", "idling"],
    },
    Typing {
        case: "rootsata",
        steps: &[Keys {
            after: "init: starting a shell",
            delay: NOW,
            keys: "echo shell on the root disk $((6 * 7))\r",
        }],
        until: &["shell on the root disk 42", "idling"],
    },
    Typing {
        case: "rooterofs",
        steps: &[Keys {
            after: "init: starting a shell",
            delay: NOW,
            keys: "echo shell on the root disk $((6 * 7))\r",
        }],
        until: &["shell on the root disk 42", "idling"],
    },
];

/// On the kernel command line: `/init` runs `/checks/write`.
const WRITE_CHECKS: &str = "ochra.checks=write";

/// The case that boots from the NVMe disk's root partition mounted for writing; after it,
/// xtask checks that partition on its own (`disk::check_root`).
const ROOT_WRITTEN: &str = "rootnvme";

/// Generous, so the test also passes without KVM (CI has it, a contributor's machine may not).
const BOOT_TIMEOUT: Duration = Duration::from_secs(90);

/// A boot that takes longer gets a warning: tests that are added should not bring it near the
/// limit without anyone noticing.
const LONG_BOOT: Duration = Duration::from_secs(60);

/// How long to keep reading after a final line, to catch the rest of a panic message.
const DRAIN_TIME: Duration = Duration::from_millis(500);

/// What `cargo xtask test` runs: some of the [`CASES`] (all by default), each booted
/// `repeat` times, to chase a failure that comes only now and then.
pub struct Selection {
    cases: Vec<&'static Case>,
    repeat: u32,
    /// The programs that the `usertests` case runs, separated by commas; `None`: all.
    programs: Option<String>,
}

/// Reads `[case…] [--repeat N] [--programs a,b]` from the command line.
pub fn parse(arguments: &[String]) -> Result<Selection> {
    let mut cases = Vec::new();
    let mut repeat = 1;
    let mut programs = None;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if argument == "--repeat" {
            repeat = arguments
                .next()
                .and_then(|count| count.parse().ok())
                .filter(|count| *count > 0)
                .ok_or("--repeat needs a number of times, at least 1")?;
        } else if argument == "--programs" {
            let names = arguments.next().ok_or("--programs needs names")?;
            programs = Some(names.clone());
        } else if let Some(case) = CASES.iter().find(|case| case.name == argument) {
            if !cases.iter().any(|chosen: &&Case| chosen.name == case.name) {
                cases.push(case);
            }
        } else {
            let names: Vec<&str> = CASES.iter().map(|case| case.name).collect();
            return Err(
                format!("no test case {argument:?}; there are: {}", names.join(", ")).into(),
            );
        }
    }
    if cases.is_empty() {
        cases = CASES.iter().collect();
    }
    Ok(Selection {
        cases,
        repeat,
        programs,
    })
}

pub fn run(selection: &Selection) -> Result<()> {
    qemu::accelerator()?;
    // First the release kernel: the last build is the one a debugger finds.
    let release = |case: &&Case| case.profile == Profile::Release;
    let release_kernel = selection
        .cases
        .iter()
        .any(release)
        .then(|| build_kernel(&[], Profile::Release))
        .transpose()?;
    // Self-tests exist only in debug builds (the feature refuses release).
    let debug_kernel = build_kernel(&["selftest"], Profile::Debug)?;
    let bootloader = limine::build(&build_dir()?)?;
    let userspace::Built {
        initramfs,
        programs,
        tree,
    } = userspace::build()?;
    let image = build_dir()?.join("test.img");
    let disks = disk::build(&build_dir()?, &tree)?;

    let mut failed: Vec<String> = Vec::new();
    let mut passed = 0;
    let mut kernel_addresses = Vec::new();
    // The logs the checks across boots look at, by case name.
    let mut logs: Vec<(&str, String)> = Vec::new();
    for round in 1..=selection.repeat {
        let suffix = if selection.repeat > 1 {
            format!(" (round {round} of {})", selection.repeat)
        } else {
            String::new()
        };
        for case in &selection.cases {
            let kernel = match &release_kernel {
                Some(kernel) if release(case) => kernel,
                _ => &debug_kernel,
            };
            let with_initramfs = case.initramfs.then_some(initramfs.as_path());
            let command_line = match &selection.programs {
                Some(names) if case.name == "usertests" => {
                    format!("{} programs={names}", case.command_line)
                }
                _ => String::from(case.command_line),
            };
            image::create(&image, kernel, &bootloader, with_initramfs, &command_line)?;
            step(&format!("test {}: booting{suffix}", case.name));
            let typing = TYPING.iter().find(|typing| typing.case == case.name);
            disks.refresh()?;
            let started = Instant::now();
            let (log, qemu_errors) = boot(&image, &disks, case.qemu_args, typing)?;
            let took = started.elapsed();
            std::fs::write(build_dir()?.join(format!("test-{}.log", case.name)), &log)?;
            kernel_addresses.extend(kernel_virtual_address(&log));

            // What the kernel wrote must be on the disk, and nothing else may have changed.
            // After a boot that did not ask `/init` for `/checks/write` the filesystems it writes
            // must be as they were.
            let disk = if log.contains("self-test disks: ok") {
                disks.check_writes(case.name == ROOT_WRITTEN)
            } else {
                Ok(())
            }
            .and_then(|()| disks.check_filesystems(case.command_line.contains(WRITE_CHECKS)));
            match check(case, &log).and(disk.map_err(|problem| format!("disk image: {problem}"))) {
                Ok(()) => {
                    eprintln!("    ok ({} s)", took.as_secs());
                    if took > LONG_BOOT {
                        eprintln!(
                            "    warning: that is close to the limit of {} s",
                            BOOT_TIMEOUT.as_secs()
                        );
                    }
                    passed += 1;
                }
                Err(problem) => {
                    eprintln!("    FAILED: {problem}");
                    let kept = keep_failed_log(case.name, &problem, &log, &qemu_errors)?;
                    eprintln!("    full log: {}", kept.display());
                    failed.push(format!("{}{suffix}", case.name));
                }
            }
            logs.push((case.name, log));
        }
    }
    let logs_of = |name: &str| -> Vec<&String> {
        logs.iter()
            .filter(|(case, _)| *case == name)
            .map(|(_, log)| log)
            .collect()
    };
    // Runs `test` once per log of case `name` (none if that case was not booted).
    let mut across =
        |title: &str,
         name: &str,
         test: &mut dyn FnMut(&str) -> std::result::Result<String, String>| {
            for log in logs_of(name) {
                step(&format!("test {title}"));
                match test(log) {
                    Ok(note) => {
                        eprintln!("    ok ({note})");
                        passed += 1;
                    }
                    Err(problem) => {
                        eprintln!("    FAILED: {problem}");
                        failed.push(String::from(title.split(':').next().unwrap_or(title)));
                    }
                }
            }
        };

    // On one CPU, A and B can only make progress together if the timer switches between them.
    across(
        "scheduler: on one CPU, tasks A and B take turns",
        "onecpu",
        &mut |log| {
            check_interleaving(log).map(|switches| format!("{switches} switches between A and B"))
        },
    );
    // Stage 1.5 "Done when": with four CPUs, the tasks run on more than one of them.
    across("smp: tasks run on more than one CPU", "boot", &mut |log| {
        check_cpus_used(log).map(|cpus| format!("task steps ran on {} CPUs: {cpus:?}", cpus.len()))
    });
    // Stage 3: a partition read whole through /dev is what the host sees in the image.
    let sum = disks.pattern_sha256()?;
    across(
        "disks: partitions read through /dev match the image",
        "boot",
        &mut |log| check_partition_sums(log, &sum).map(|()| PATTERN_PARTITIONS.join(", ")),
    );
    // Stage 2: Linux programs behave the same on OchraOS as on Linux.
    let chosen = |name: &str| match &selection.programs {
        Some(names) => names.split(',').any(|other| other == name),
        None => true,
    };
    let tests: Vec<&userspace::Program> = programs
        .iter()
        .filter(|program| program.path.strip_prefix("/tests/").is_some_and(chosen))
        .collect();
    let mut on_host = Vec::new();
    if !logs_of("usertests").is_empty() {
        step("running the test programs on the host");
        let mut log = HostLog::create()?;
        for program in &tests {
            log.note(&program.path)?;
            on_host.push(host_result(program, &mut log)?);
        }
        log.note("all done")?;
    }
    across(
        "linux abi: user programs give the same results as on the host",
        "usertests",
        &mut |log| {
            let mut differences = Vec::new();
            for (program, on_host) in tests.iter().zip(&on_host) {
                let name = &program.path["/tests/".len()..];
                let on_host = match on_host {
                    Ok(outcome) => outcome,
                    Err(problem) => {
                        differences.push(format!("{name}: {problem}"));
                        continue;
                    }
                };
                match result_in_log(log, name) {
                    Some(in_ochra) if in_ochra == *on_host => {}
                    Some(in_ochra) => differences.push(format!(
                        "{name}:\n      host:    {}\n      OchraOS: {}",
                        on_host.describe(),
                        in_ochra.describe()
                    )),
                    None => differences.push(format!("{name}: no result in the log")),
                }
            }
            if differences.is_empty() {
                Ok(format!("{} programs", tests.len()))
            } else {
                Err(differences.join("\n    "))
            }
        },
    );

    // KASLR: Limine picks a new random address at every boot. The chance that all boots land
    // on the same one by accident is negligible (the offset is chosen in 4 KiB steps).
    // (A release kernel does not say where it is.)
    if kernel_addresses.len() >= 2 {
        step("test kaslr: comparing the kernel addresses of all boots");
        kernel_addresses.sort();
        kernel_addresses.dedup();
        if kernel_addresses.len() >= 2 {
            eprintln!("    ok ({} different addresses)", kernel_addresses.len());
            passed += 1;
        } else {
            eprintln!("    FAILED: the kernel was loaded at the same address every time");
            failed.push(String::from("kaslr"));
        }
    }

    // The boots that only crash the kernel end before any task does, and measure nothing.
    if logs
        .iter()
        .any(|(case, log)| *case == "boot" || stack_use(log).is_some())
    {
        step("test stack: kernel stacks keep a quarter free in all boots");
        match check_stacks(&logs) {
            Ok(note) => {
                eprintln!("    ok (at most {note})");
                passed += 1;
            }
            Err(problem) => {
                eprintln!("    FAILED: {problem}");
                failed.push(String::from("stack"));
            }
        }
    }

    if failed.is_empty() {
        step(&format!("all {passed} tests passed"));
        Ok(())
    } else {
        Err(format!(
            "{} of {} tests failed: {} (logs in build/test-<name>.log, failures in build/failed/)",
            failed.len(),
            passed + failed.len(),
            failed.join(", ")
        )
        .into())
    }
}

/// The pattern partitions of the test disks, as `/init` names them.
const PATTERN_PARTITIONS: [&str; 4] = ["nvme0n1p1", "nvme1n1p1", "sdb1", "sdc1"];

/// The SHA-256 sums `/init` printed for the pattern partitions of the test disks (read
/// whole with `dd`) must be `expected`, the host's sum of that partition in the image.
fn check_partition_sums(log: &str, expected: &str) -> std::result::Result<(), String> {
    let log = strip_ansi(log);
    for partition in PATTERN_PARTITIONS {
        let prefix = format!("init: {partition} sha256 ");
        let sum = log
            .lines()
            .find_map(|line| line.split_once(&prefix).map(|(_, sum)| sum.trim()))
            .ok_or(format!("no sum for {partition} in the boot log"))?;
        if sum != expected {
            return Err(format!("{partition}: {sum}, the image has {expected}"));
        }
    }
    Ok(())
}

/// How a test program ended and what it wrote to stdout.
#[derive(PartialEq, Eq)]
struct Outcome {
    /// `exit <status>` or `signal <number>`, as the kernel logs it.
    ending: String,
    output: Vec<u8>,
}

impl Outcome {
    fn describe(&self) -> String {
        format!(
            "{}, output {:?}",
            self.ending,
            String::from_utf8_lossy(&self.output)
        )
    }
}

/// What a test program gives on Linux. Most run on the host as the kernel runs them:
/// `argv[0]` is their path in the initramfs, and the environment is empty.
///
/// A program named `*_root` must start as root, as the kernel's user tests do. Its result is
/// kept in `userspace/tests/<name>.expected` (its output after a header of `#` lines; it
/// must exit with 0), so a host
/// without root can still compare. When this host can run it as root (xtask runs as root,
/// or `OCHRA_ROOT_ON_HOST=sudo`, as CI sets, for `sudo -n`), it runs, and the file must
/// match: a file that went out of date fails here, with the host's output in
/// `build/<name>.host-output`.
fn host_result(
    program: &userspace::Program,
    log: &mut HostLog,
) -> Result<std::result::Result<Outcome, String>> {
    let name = &program.path[program.path.rfind('/').map_or(0, |slash| slash + 1)..];
    if !name.ends_with("_root") {
        return run_on_host(program, false, log).map(Ok);
    }
    let file = crate::root().join(format!("userspace/tests/{name}.expected"));
    let text =
        std::fs::read_to_string(&file).map_err(|error| format!("{}: {error}", file.display()))?;
    // Leading lines that start with `#` are its header (licence, what it is).
    let output: String = text
        .split_inclusive('\n')
        .skip_while(|line| line.starts_with('#'))
        .collect();
    let expected = Outcome {
        ending: String::from("exit 0"),
        output: output.into_bytes(),
    };
    let use_sudo = match std::env::var("OCHRA_ROOT_ON_HOST").as_deref() {
        Ok("sudo") => {
            // Otherwise sudo's own refusal would look like a wrong expected file.
            let works = Command::new("sudo")
                .args(["-n", "true"])
                .stdin(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if !works {
                return Err("OCHRA_ROOT_ON_HOST=sudo, but sudo -n true fails (a password?)".into());
            }
            true
        }
        Ok(other) => return Err(format!("OCHRA_ROOT_ON_HOST={other}: only sudo is known").into()),
        Err(_) if host_is_root()? => false,
        Err(_) => return Ok(Ok(expected)),
    };
    let on_host = run_on_host(program, use_sudo, log)?;
    if on_host == expected {
        return Ok(Ok(expected));
    }
    let kept = build_dir()?.join(format!("{name}.host-output"));
    std::fs::write(&kept, &on_host.output)?;
    Ok(Err(format!(
        "{} is out of date: the host gives {} (output in {})",
        file.display(),
        on_host.ending,
        kept.display()
    )))
}

/// Whether xtask itself runs as root (the effective ID on the `Uid:` line of its status).
fn host_is_root() -> Result<bool> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let effective = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|ids| ids.split_whitespace().nth(1))
        .ok_or("no Uid: line in /proc/self/status")?;
    Ok(effective == "0")
}

/// How long a test program may take on the host. All are done in a few seconds, even on a slow
/// one; without a limit, one that hangs there would keep CI busy for hours and say nothing.
const HOST_TIMEOUT: Duration = Duration::from_secs(60);

/// What the test programs do on the host, line by line, in `build/test-host.log`. In CI the whole
/// machine sometimes stands still in this step, and then what xtask prints is lost with it; this
/// file is among the logs that are kept.
struct HostLog {
    file: File,
    started: Instant,
}

impl HostLog {
    fn create() -> Result<Self> {
        let mut log = Self {
            file: File::create(build_dir()?.join("test-host.log"))?,
            started: Instant::now(),
        };
        log.note_machine(None)?;
        Ok(log)
    }

    fn note(&mut self, text: &str) -> Result<()> {
        let seconds = self.started.elapsed().as_secs_f64();
        writeln!(self.file, "[{seconds:9.3}] {text}")?;
        Ok(())
    }

    /// What the machine is busy with: data that has yet to go to the disk, how long tasks had to
    /// wait for the CPU, the disk or memory, and where `child` is in the kernel.
    fn note_machine(&mut self, child: Option<&Child>) -> Result<()> {
        // A host may lack some of these files: then they are not worth an error.
        let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
        let memory = read("/proc/meminfo");
        let wanted = ["MemAvailable:", "Dirty:", "Writeback:"];
        for line in memory.lines() {
            if wanted.iter().any(|name| line.starts_with(name)) {
                self.note(&format!("    {line}"))?;
            }
        }
        for what in ["cpu", "io", "memory"] {
            for line in read(&format!("/proc/pressure/{what}")).lines() {
                self.note(&format!("    {what}: {line}"))?;
            }
        }
        if let Some(child) = child {
            let id = child.id();
            let status = read(&format!("/proc/{id}/status"));
            let state = status.lines().find(|line| line.starts_with("State:"));
            let place = read(&format!("/proc/{id}/wchan"));
            self.note(&format!("    {} in {place}", state.unwrap_or("State: ?")))?;
        }
        Ok(())
    }
}

/// Runs `program` on the host (as root through `sudo -n` if `sudo`).
fn run_on_host(program: &userspace::Program, sudo: bool, log: &mut HostLog) -> Result<Outcome> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    let mut command = if sudo {
        // `env -i`: an empty environment for the program, whatever sudo sets.
        let mut command = Command::new("sudo");
        command.args(["-n", "--", "env", "-i"]).arg(&program.file);
        command
    } else {
        let mut command = Command::new(&program.file);
        command.arg0(&program.path).env_clear();
        command
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    // Read on a thread of its own, so that this one can wait with a time limit.
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count @ 1..) = stdout.read(&mut buffer) {
            if sender.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    /// How long to wait before a look at the clock, and at the machine.
    const TICK: Duration = Duration::from_secs(5);
    let deadline = Instant::now() + HOST_TIMEOUT;
    let mut output = Vec::new();
    loop {
        let asked = Instant::now();
        let wait = deadline.saturating_duration_since(asked).min(TICK);
        match receiver.recv_timeout(wait) {
            Ok(bytes) => output.extend(bytes),
            // The program and all it started have ended, or at least closed their output.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let late = asked.elapsed().saturating_sub(wait);
                if late > Duration::from_secs(1) {
                    log.note(&format!("    xtask itself did not run for {late:.1?}"))?;
                }
                log.note_machine(Some(&child))?;
                if Instant::now() < deadline {
                    continue;
                }
                // With `sudo` this may fail, and what the program started goes on either way:
                // the error is what matters.
                let _ = child.kill();
                return Err(format!(
                    "{} hangs on the host, after it wrote {:?}",
                    program.path,
                    String::from_utf8_lossy(&output)
                )
                .into());
            }
        }
    }
    let status = child.wait()?;
    let ending = match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => return Err(format!("{}: no exit status", program.path).into()),
    };
    Ok(Outcome { ending, output })
}

/// Finds `user test <name>: <ending>, output <hex>` in the log.
fn result_in_log(log: &str, name: &str) -> Option<Outcome> {
    let log = strip_ansi(log);
    let prefix = format!("user test {name}: ");
    let line = log
        .lines()
        .find_map(|line| Some(&line[line.find(&prefix)? + prefix.len()..]))?;
    // An empty output leaves nothing after "output" (the trailing space is trimmed).
    let (ending, hex) = line.trim_end().split_once(", output")?;
    let hex = hex.trim_start();
    let output = (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(hex.get(index..index + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(Outcome {
        ending: ending.to_string(),
        output,
    })
}

/// Saves the log of a failed boot under `build/failed/`, with the reason and QEMU's error
/// output, and returns its path.
pub fn keep_failed_log(name: &str, problem: &str, log: &str, qemu_errors: &str) -> Result<PathBuf> {
    let dir = build_dir()?.join("failed");
    std::fs::create_dir_all(&dir)?;
    let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let path = dir.join(format!("{name}-{time}.log"));
    let text = format!(
        "test {name} failed: {problem}\n\n--- serial output ---\n{log}\n--- QEMU stderr ---\n{qemu_errors}\n"
    );
    std::fs::write(&path, text)?;
    Ok(path)
}

/// Boots `image` headless and returns the serial output with colour codes removed, and
/// QEMU's own error output.
fn boot(
    image: &Path,
    disks: &Disks,
    extra_args: &[&str],
    typing: Option<&Typing>,
) -> Result<(String, String)> {
    let mut qemu = qemu::command(image, disks)?;
    qemu.args(extra_args);
    watch(qemu, typing, BOOT_TIMEOUT)
}

/// Starts QEMU headless and follows its serial output until the kernel is done, QEMU exits, or
/// `timeout` runs out. Returns the serial output and QEMU's own error output.
pub fn watch(
    mut qemu: Command,
    typing: Option<&Typing>,
    timeout: Duration,
) -> Result<(String, String)> {
    qemu.args(["-display", "none", "-serial", "stdio", "-monitor", "none"])
        // QEMU's stdin is the serial port's input.
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = qemu.spawn()?;

    // QEMU's own messages (e.g. "KVM not available"), read on their own thread so a full
    // pipe can never block QEMU.
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    // Read QEMU's output on a separate thread, so the main thread can wait with a timeout.
    let stdout = child.stdout.take().expect("stdout is piped");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n') {
            let Ok(line) = line else { break };
            // The UART sends "\r\n"; firmware output may not be valid UTF-8.
            let line = String::from_utf8_lossy(&line).trim_end().to_string();
            if sender.send(strip_ansi(&line)).is_err() {
                break;
            }
        }
    });

    let stdin = child.stdin.take().expect("stdin is piped");
    let result = collect(&receiver, typing, timeout, stdin);
    stop(&mut child);
    let qemu_errors = errors.join().unwrap_or_default();
    Ok((result?, qemu_errors))
}

/// Collects lines until the kernel is done, QEMU exits, or the timeout runs out; types the
/// keys of each step of `typing` on the console when its line appears.
fn collect(
    lines: &mpsc::Receiver<String>,
    typing: Option<&Typing>,
    timeout: Duration,
    mut console: impl std::io::Write,
) -> Result<String> {
    // In the log too, for whoever reads it later: times mean nothing without it.
    let mut log = format!("[xtask: QEMU accelerator: {}]\n", qemu::accelerator()?);
    let deadline = Instant::now() + timeout;
    let mut finished = false;
    let mut next_step = 0;
    loop {
        let wait = if finished {
            DRAIN_TIME
        } else {
            deadline.saturating_duration_since(Instant::now())
        };
        match lines.recv_timeout(wait) {
            Ok(line) => {
                log.push_str(&line);
                log.push('\n');
                let crashed = ["system halted", "KERNEL PANIC"]
                    .iter()
                    .any(|end| line.contains(end));
                finished |= match typing {
                    Some(typing) => crashed || typing.until.iter().all(|until| log.contains(until)),
                    None => FINAL_LINES.iter().any(|end| line.contains(end)),
                };
                if let Some(step) = typing.and_then(|typing| typing.steps.get(next_step))
                    && line.contains(step.after)
                {
                    // QEMU's output keeps coming meanwhile: the reader thread queues it.
                    std::thread::sleep(step.delay);
                    console.write_all(step.keys.as_bytes())?;
                    console.flush()?;
                    next_step += 1;
                }
            }
            // QEMU exited (e.g. a triple fault with `-no-reboot`): the log is complete.
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(log),
            Err(mpsc::RecvTimeoutError::Timeout) if finished => return Ok(log),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Ok(log + "\n[xtask: timed out waiting for the kernel]\n");
            }
        }
    }
}

fn stop(child: &mut Child) {
    // QEMU may already be gone; either way we only need it not to be running any more.
    let _ = child.kill();
    let _ = child.wait();
}

/// Whether a line of [`BOOT`] comes from the self-tests.
fn is_self_test(line: &str) -> bool {
    line.starts_with("self-test") || line.starts_with("breakpoint")
}

/// The deepest use of a kernel stack in a log, and the size of the stacks, in bytes. The
/// kernel looks at the stack of every task that ends (`sched::exit_current`).
fn stack_use(log: &str) -> Option<(u64, u64)> {
    log.lines()
        .filter_map(|line| {
            let (deepest, rest) = line
                .split_once("kernel stack: at most ")?
                .1
                .split_once(" of ")?;
            let size = rest.split_once(" bytes")?.0;
            Some((deepest.parse().ok()?, size.parse().ok()?))
        })
        .max()
}

/// Every kernel stack must have kept a quarter of its size free in every boot: paths that no
/// test takes, or an interrupt at the worst moment, may need more. The guard page below only
/// turns an overflow into a crash.
fn check_stacks(logs: &[(&str, String)]) -> std::result::Result<String, String> {
    let mut deepest: BTreeMap<u64, (u64, &str)> = BTreeMap::new();
    for (case, log) in logs {
        if let Some((used, size)) = stack_use(log) {
            let entry = deepest.entry(size).or_insert((used, case));
            *entry = (*entry).max((used, case));
        }
    }
    let list: Vec<String> = deepest
        .iter()
        .map(|(size, (used, case))| format!("{used} of {size} bytes in {case}"))
        .collect();
    let list = list.join(", ");
    if deepest.is_empty() {
        return Err(String::from("no log says how much of a stack was used"));
    }
    if deepest.iter().any(|(size, (used, _))| *used > size / 4 * 3) {
        Err(format!("less than a quarter left: {list}"))
    } else {
        Ok(list)
    }
}

/// Checks the expected lines (in order) and the forbidden ones.
fn check(case: &Case, log: &str) -> std::result::Result<(), String> {
    // Firmware and bootloader output comes first; the kernel log starts at the banner.
    let banner = BOOT[0];
    let Some(start) = log.find(banner) else {
        return Err(format!("the kernel banner {banner:?} never appeared"));
    };
    let kernel_log = &log[start..];

    let mut rest = kernel_log;
    let boot = BOOT
        .iter()
        .filter(|line| case.profile == Profile::Debug || !is_self_test(line));
    for expected in boot.chain(case.expected) {
        match rest.find(expected) {
            Some(position) => rest = &rest[position + expected.len()..],
            None => return Err(format!("missing (or out of order): {expected:?}")),
        }
    }

    for line in case.anywhere {
        if !kernel_log.contains(line) {
            return Err(format!("missing: {line:?}"));
        }
    }

    for forbidden in FORBIDDEN {
        let allowed = case.expected.iter().any(|line| line.contains(forbidden));
        if !allowed && kernel_log.contains(forbidden) {
            return Err(format!("unexpected {forbidden:?} in the log"));
        }
    }
    Ok(())
}

/// Checks that the steps of tasks A and B interleave: only their order counts, never timing.
/// Each task waits for a timer tick after every step, so with round-robin switching on every
/// tick they alternate; we only require more switches than running one after the other would
/// give (1), so an occasional double step on a slow machine still passes.
fn check_interleaving(log: &str) -> std::result::Result<usize, String> {
    let tasks: Vec<char> = log
        .lines()
        .filter_map(|line| line.split("task ").nth(1))
        .filter_map(|rest| rest.strip_suffix(" of 5").and(rest.chars().next()))
        .collect();
    for name in ['A', 'B'] {
        let steps = tasks.iter().filter(|&&task| task == name).count();
        if steps != 5 {
            return Err(format!("task {name} logged {steps} of 5 steps"));
        }
    }
    let switches = tasks.windows(2).filter(|pair| pair[0] != pair[1]).count();
    if switches < 4 {
        return Err(format!(
            "only {switches} switches between A and B: {tasks:?}"
        ));
    }
    Ok(switches)
}

/// The CPUs (from the `cpuN]` log prefix) on which tasks A and B logged their steps. Only the
/// set counts, never timing: which CPU picks a task up after a tick is up to the scheduler.
fn check_cpus_used(log: &str) -> std::result::Result<Vec<u32>, String> {
    let mut cpus: Vec<u32> = log
        .lines()
        .filter(|line| line.contains("task A: step") || line.contains("task B: step"))
        .filter_map(|line| line.split(" cpu").nth(1)?.split(']').next()?.parse().ok())
        .collect();
    let steps = cpus.len();
    if steps != 10 {
        return Err(format!("tasks A and B logged {steps} of 10 steps"));
    }
    cpus.sort();
    cpus.dedup();
    if cpus.len() < 2 {
        return Err(format!("all task steps ran on cpu {cpus:?}"));
    }
    Ok(cpus)
}

/// The virtual address from the log line "loaded at physical …, virtual 0x…".
fn kernel_virtual_address(log: &str) -> Option<String> {
    let line = log
        .lines()
        .find(|line| line.contains("loaded at physical"))?;
    let address = line.split("virtual ").nth(1)?;
    Some(address.trim().to_string())
}

/// Removes ANSI escape sequences (`ESC [ … letter`), i.e. the colours.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Skip up to and including the final letter of the sequence.
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{CASES, parse};

    fn arguments(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn no_arguments_run_every_case_once() {
        let selection = parse(&[]).expect("valid");
        assert_eq!(selection.cases.len(), CASES.len());
        assert_eq!(selection.repeat, 1);
    }

    #[test]
    fn named_cases_and_repeat() {
        let selection = parse(&arguments("onecpu boot --repeat 3 onecpu")).expect("valid");
        let names: Vec<&str> = selection.cases.iter().map(|case| case.name).collect();
        assert_eq!(names, ["onecpu", "boot"]);
        assert_eq!(selection.repeat, 3);
    }

    #[test]
    fn bad_arguments_are_refused() {
        for bad in [
            "nope",
            "--repeat",
            "--repeat 0",
            "--repeat many",
            "boot --repeat -1",
        ] {
            assert!(parse(&arguments(bad)).is_err(), "{bad:?} was accepted");
        }
    }
}
