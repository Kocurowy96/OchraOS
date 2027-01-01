# Storage design (stage 3, P3)

How OchraOS finds disks and reads and writes them: ACPI tables, PCI, the NVMe and AHCI
drivers, the block layer with its cache, GPT partitions and block device files. Filesystems
on disks (ext2/ext4 in P4, EROFS in P5) sit on top of the block layer.

```text
 block device files (/dev/nvme0n1p1…)        ext4, EROFS (P4, P5)
              │                                     │
              └──────────── block cache ────────────┘
                                │
                 BlockDevice: whole disks, GPT partitions
                                │
                   NVMe driver │ AHCI driver           (kernel, safe Rust)
                                │
     PCI config space, MMIO regions, DMA frames, MSI/MSI-X, ACPI tables (ochra-frame)
```

The drivers' logic (queues, commands, errors) is safe Rust in the kernel. Everything that
touches hardware directly is in `ochra-frame`, behind small safe types (rule 3 in
`CLAUDE.md`).

## ACPI tables

Limine passes the address of the RSDP. `ochra-frame` reads the XSDT (or the RSDT on ACPI 1.0)
and checks every table's checksum; a table with a wrong checksum is ignored and logged. Two
tables are used, both plain data (no AML interpreter):

- **MCFG**: where each PCI segment's configuration space is in memory (ECAM).
- **MADT**: the I/O APICs and the interrupt source overrides (which legacy IRQ arrives on
  which I/O APIC input, with what polarity and trigger). Only the I/O APIC uses it (P3b).

## PCI

PCI devices are found through ECAM: each function has 4 KiB of configuration space at a
fixed address. The kernel starts at each MCFG segment's first bus and follows PCI-to-PCI
bridges to the buses behind them (numbered by the firmware), as Linux does, so only buses
that exist are read and mapped (1 MiB each). On every bus it looks at every device and
function (functions 1–7 only on multi-function devices), and records the vendor and device
IDs, class, BARs and capabilities.

- **BARs** are decoded (memory or I/O, 32- or 64-bit, prefetchable) and sized the standard
  way: memory decoding off, all ones written, the size read back, the old value restored.
- **Capabilities** are walked with a bound on the list length, so a looping list from a
  broken device cannot hang the kernel. MSI (ID 5) and MSI-X (ID 0x11) are used.
- A driver claims a device by class (NVMe: 01:08:02, AHCI: 01:06:01), then enables memory
  decoding and bus mastering for it. Devices nobody claims stay as the firmware left them.

`ochra-frame` gives safe access:

- `pci::Function`: configuration reads and writes of 8, 16 and 32 bits inside its 4 KiB;
- `Mmio`: a BAR mapped uncached, with volatile 32- and 64-bit reads and writes at offsets
  checked against its length. `ochra-frame` refuses to map a BAR that overlaps RAM in the
  memory map;
- `DmaFrame`: one 4 KiB frame a device may read or write, with its physical address. It is
  given back to the frame allocator only when no command uses it any more; after a command
  timed out it is never given back (leaked), because the device may still write into it.

### DMA and the compiler

A device writes memory without the CPU, so the compiler must not assume a buffer is
unchanged while a command runs. Drivers read completion entries with volatile reads and an
acquire fence before they look at the data; the CPU's caches are coherent with DMA on x86,
so no cache flushing is needed. Devices are not confined (no IOMMU yet, `docs/security.md`).

## Interrupts

Devices interrupt through MSI or MSI-X only: a message is a write to the local APIC's
address with the vector as data, so no I/O APIC and no AML (needed for legacy INTx routing)
are involved. Vectors 0x50–0xEF are handed out by the kernel; a vector's handler finds its
device through a table. Messages go to the boot CPU for now.

The I/O APIC is used for the serial port only: COM1's receive interrupt (P3b), with the
timer tick still polling as a backstop.

## NVMe

The NVMe driver follows the NVMe base specification (2.0):

1. Disable the controller (`CC.EN = 0`), wait for `CSTS.RDY = 0` (at most `CAP.TO` × 500 ms).
2. Set up the admin queues (`AQA`, `ASQ`, `ACQ`), choose 4 KiB pages, the NVM command set,
   64-byte submission and 16-byte completion entries, enable, wait for `CSTS.RDY = 1`.
3. Identify the controller (model, serial, firmware, maximum transfer size `MDTS`, number of
   namespaces) and the active namespaces (size, LBA format: 512 or 4096 bytes).
4. Create one I/O completion queue and one I/O submission queue, with
   `min(CAP.MQES + 1, 64)` entries.

Commands:

- **Read** and **Write** move whole LBAs into or out of frames described by PRPs: PRP1 is the
  first page (it may start inside the page), PRP2 the second page, or, for more than two
  pages, a PRP list (a frame of 512 physical addresses). Requests larger than `MDTS` (and
  than 1 MiB, so one PRP list page is always enough) are split. All of these paths are
  tested, including transfers that cross page boundaries.
- **Flush** after writes, when the block layer is asked to make data durable.
- Completions are matched by command ID; the phase bit tells new entries from old ones. A
  status other than success becomes `EIO` (logged with its code). A command that does not
  complete within its timeout marks the controller failed: every later request gets `EIO`.
- `CSTS.CFS` (controller fatal status) also marks it failed. Resetting a failed controller
  comes later. If starting a controller fails once it is enabled, its queue frames are
  leaked with it: it may still read and write them.

P3a polls the completion queue; P3b adds MSI-X (one vector for the admin queue, one for the
I/O queue). A waiting task sleeps on a wait queue; the interrupt handler takes the new
completions, records their status and wakes the waiters.

## AHCI

The AHCI driver (Serial ATA AHCI 1.3.1) handles the SATA controller (QEMU's ICH9): HBA reset,
AHCI mode, and for every implemented port with a device present (`SSTS.DET = 3`, signature
of an ATA disk): stop the port, set up its command list, received-FIS area and one command
table, start it. Commands are ATA: IDENTIFY DEVICE, READ DMA EXT, WRITE DMA EXT (48-bit LBA)
and FLUSH CACHE EXT, with the data described by a PRDT. Errors (`PxIS` error bits, `PxTFD`
error status) become `EIO`, and the port is recovered (AHCI 1.3.1, 6.2.2.1: stop it, clear
`PxSERR` and `PxIS`, a COMRESET if the device is still busy, start it); a port that cannot
be recovered, or a command that times out (30 s), marks the port failed. Interrupts: MSI,
one message for the whole HBA; the handler clears each port's `PxIS` before its bit in
`IS`.

## Block layer

`BlockDevice` is a trait with the logical block size, the number of blocks, whether writing
is allowed, and `read`, `write` and `flush` of whole blocks into or out of frames.

- **Disks**: one `BlockDevice` per NVMe namespace or SATA disk.
- **Partitions**: a `BlockDevice` that is a window onto its disk: block numbers are moved by
  the partition's start, and every request is checked to lie inside it.
- **Bounds checks** never overflow: a request for `count` blocks at `lba` is refused unless
  `count <= blocks` and `lba <= blocks - count` (so `lba + count` is never computed in a way
  that could wrap). Tests cover requests near `u64::MAX`, for partitions and whole disks.

### Writing only to virtual disks

Until ext4 has a journal, OchraOS writes only to QEMU's disks (`docs/security.md`). Writing
is allowed only on an NVMe controller with QEMU's PCI vendor ID (`1b36`) or on a SATA disk
whose IDENTIFY model is "QEMU HARDDISK". Every other disk is read-only, and the log says so.
There is no switch to change this.

### Block cache

One cache per disk, in 4 KiB pages keyed by their byte offset on the disk, so a disk and its
partitions share the same pages and always agree. Pages are frames; reads and writes go
between the device and the page directly (no copy).

- A page is read from the disk the first time it is needed; a write marks it dirty.
- Writeback: `sync`, `syncfs` and `fsync` on a block device file, `BLKFLSBUF`, and a kernel
  task every 5 seconds write dirty pages back, then send a flush to the device.
- A limit on cached pages: beyond it, clean pages not used for longest are dropped (dirty ones
  are written back first). The first memory pressure handling in the kernel; it keeps
  `dd if=/dev/nvme0n1` from filling memory.
- A page being read or written by the device is marked busy; others wait for it, without
  holding the cache's lock, so requests for other pages go on.
- Filesystems (P4) read their metadata through the same cache. File contents go through the
  page cache only (`docs/vfs.md`).

### GPT

Partitions come from the GUID partition table, read when a disk is found:

- LBA 0 must hold a protective MBR (one partition of type `0xEE`); other MBRs are not read
  (no MBR partitions for now).
- The primary header (LBA 1) and its partition entry array are checked: signature,
  revision, header size, header CRC32, `MyLBA`, entry size (at least 128 bytes), entries CRC32,
  usable range inside the disk. If any check fails, the backup header (at `AlternateLBA`, the
  last LBA) is used instead, and the log says which one was taken. If both fail, the disk
  has no partitions.
- Every used entry must lie in the usable range and not overlap another; bad entries are
  skipped with a log line. Names (UTF-16) and type GUIDs are kept for the log and later for
  `root=`.

CRC32 (the IEEE polynomial, as in GPT) is a small function in the kernel, checked against
known values.

## Block device files

Block devices appear in `/dev` as Linux names them, with Linux's device numbers:

| Device | Name | Major:minor |
| --- | --- | --- |
| NVMe namespace 1 of the first controller | `nvme0n1` | 259:0 |
| its partitions | `nvme0n1p1`, `nvme0n1p2`… | 259:1, 259:2… |
| first SATA disk | `sda` | 8:0 |
| its partitions | `sda1`, `sda2`… | 8:1, 8:2… |
| second SATA disk | `sdb` | 8:16 |
| 17th SATA disk | `sdq` | 65:0 |
| a SATA disk's partitions past the 15th | `sda16`… | 259:N |

SATA disks are named and numbered as Linux's `sd` driver does: in the order found, `sda` to
`sdz`, then `sdaa`; 16 numbers per disk under majors 8, 65–71 and 128–135; partitions past
the 15th, and NVMe disks, get the next free number under 259.

`/proc/partitions` lists them (`major minor #blocks name`, blocks of 1 KiB).

A block device file can be read and written at any byte offset, through the block cache (a
partial block is read, changed and written back), as on Linux without `O_DIRECT`:

- `read`/`pread` at or past the end return 0; a read is cut at the end;
- `write`/`pwrite` past the end fail with `ENOSPC`; a write that reaches the end is cut;
- `lseek` with `SEEK_END` uses the device size;
- on a read-only disk, writing fails with `EPERM` (even an empty write), as on Linux;
- ioctls: `BLKGETSIZE64` (bytes), `BLKGETSIZE` (512-byte sectors), `BLKSSZGET` (logical block
  size), `BLKPBSZGET` (physical block size), `BLKROGET` (read-only), `BLKFLSBUF` (write back).

The exact errors are checked against Linux's source when each call is implemented (rule 2).

## Disk images for tests

`cargo xtask` builds the test disks without root, from tools that are independent of the
kernel's code, so a misreading of GPT in the kernel cannot be hidden by the same misreading
in the image builder:

- `sfdisk` (util-linux) writes the GPT, from a script with fixed disk and partition GUIDs.
  Each of the four copies of the test disk (`nvme0n1`, `nvme1n1`, `sdb`, `sdc`) has GUIDs
  of its own, which end in the disk's number and the partition's
  (`4F434852-4100-4000-8000-000000000023` is partition 3 of disk 2, `sdb`), so
  `root=PARTUUID=` names exactly one partition;
- `mkfs.ext4 -d` (e2fsprogs) makes the ext4 partition from a directory, with every feature
  given by `-O` (none taken from the host's `mke2fs.conf`), a fixed UUID and hash seed, and
  `E2FSPROGS_FAKE_TIME` for the timestamps, so the image does not depend on the host;
- `e2fsck -fn` checks it on every build, locally and in CI.

The layout (64 MiB, GPT):

| Partition | Name | Contents |
| --- | --- | --- |
| 1 | `ochra-pattern` | every 8-byte word holds a value computed from its byte offset on the disk, so any read can be checked |
| 2 | `ochra-scratch` | zeros; the kernel's write tests write here, and `xtask` checks the result in the image file after the boot |
| 3 | `ochra-root` | ext4 (P3c) with the same files as the initramfs, for the root filesystem in P4 |

Each boot gets a fresh copy once the kernel writes (P3b), so boots do not depend on each
other. A second image has a damaged primary GPT header, so the backup header is tested too.
It is always attached read-only: the firmware (OVMF) repairs a damaged primary header from
the backup when it can write, before the kernel ever sees the disk. The NVMe disk and the
SATA disks get their own copies.

The test machine (`xtask/src/qemu.rs`):

| Where | Disk | Writable for the kernel |
| --- | --- | --- |
| `nvme0`, namespace 1 (`nvme0n1`) | fresh copy of the test disk | yes (QEMU's vendor ID) |
| `nvme1`, namespace 1 (`nvme1n1`) | the damaged copy, `mdts=2`, QEMU `readonly=on` | no (claims to be Intel's) |
| `nvme1`, namespace 2 (`nvme1n2`) | the large disk, QEMU `readonly=on` | no |
| `nvme2`, namespace 1 (`nvme2n1`) | ext4 for `/checks/write` (`docs/ext4.md`), no partition table | yes |
| `nvme2`, namespace 2 (`nvme2n2`) | ext2 marked read-only, no partition table | yes |
| `nvme2`, namespace 3 (`nvme2n3`) | EROFS (`docs/erofs.md`), no partition table | yes, but nothing ever writes it |
| SATA port 0 (`sda`) | the boot image (FAT32, no partition table) | yes ("QEMU HARDDISK") |
| SATA port 1 (`sdb`) | fresh copy of the test disk | yes ("QEMU HARDDISK") |
| SATA port 2 (`sdc`) | fresh copy of the test disk, model "OCHRA FOREIGN DISK" | no |
| SATA port 3 (`sdd`) | the large disk, model "OCHRA BIG DISK" | no |
| SATA port 4 (`sde`) | ext2 for `/checks/write`, no partition table | yes ("QEMU HARDDISK") |

QEMU's SATA disks cannot be read-only, so after each boot xtask checks that `sdc` is still
the template byte for byte (and `sdd` still has its markers).

The large disk has 2^32 + 2^25 blocks (2 TiB and 16 GiB) in a sparse file, so block numbers
above 2^32 are tested: bytes 3 and 4 of a 48-bit ATA block number, the upper half of NVMe's.
It is zeros except four marker blocks, each holding the pattern of its own byte offsets and
each with another byte of its block number set; a byte lost on the way to the disk reads
zeros instead. Each file takes a few KiB on the host.

## Tests

- Self-tests: ACPI tables found and their checksums right; the PCI devices QEMU's q35
  machine has; NVMe Identify (model, serial set by `xtask`, size); GPT partitions as built;
  reads of the pattern at many offsets and sizes, including transfers crossing page
  boundaries (one page, two pages, PRP lists, more than `MDTS`); write, flush, read back;
  bounds checks including `lba + count` overflow, on partitions and whole disks; several
  tasks doing I/O at once; the corrupted primary header.
- A C test program uses the block device files (`read`, `pread`, `pwrite`, `lseek`, the
  ioctls, errors past the end). It cannot be compared with the host (that would need root
  and a device), so `xtask` computes the expected output from the image layout.
- After the boot, `xtask` reads the image file on the host and checks what the kernel wrote.
- The boot test runs BusyBox: `cat /proc/partitions`, and `dd` of a partition through
  `sha256sum`, compared with the sum `xtask` computes on the host.

## As built in P3a

- `ochra-frame`: `acpi` (RSDP from Limine, XSDT/RSDT, every table checked and copied to the
  heap; a table outside the direct map is mapped uncached for the copy, one in bad memory is
  never read), `pci` (MCFG, ECAM mapped per bus on first use, checked configuration access),
  `mm::mmio::Mmio` (refuses ranges that overlap the direct map), `mm::dma::DmaFrame`.
- Kernel: `pci.rs` (the walk, BAR sizing, capabilities), `nvme.rs` (polling, one I/O queue
  pair, reads), `block/` (`BlockDevice`, `check_range`, `DmaBuffer`, partitions, GPT,
  CRC32), `storage.rs` (runs it all at boot, before the scheduler starts).
- Test machine: two NVMe controllers, both read-only for now. `nvme0` has the disk as built,
  `nvme1` the copy with the damaged primary header and `mdts=2` (16 KiB per command), so the
  splitting of reads is tested with small transfers too.
- Self-tests: ACPI tables and checksums; the exact list of PCI functions of q35, with BARs
  and the MSI/MSI-X capabilities; CRC32; `check_range` with `lba + count` overflows; buffers
  across pages; the devices, partitions and GUIDs as `sfdisk` wrote them; the primary/backup
  choice; pattern reads (inside a page, across one boundary, PRP lists, larger than either
  controller's limit, across a partition's start); requests past the end of partitions and
  disks, including overflows and a partition start plus block that wraps to 0; no frames
  leaked by reading; three tasks reading both disks at once.
- The self-tests were checked against three deliberately broken versions (a naive
  `lba + count` check, a shifted PRP list, a partition without its own bounds check): each
  one made them fail.
- The MADT is read with the I/O APIC (P3b).

## As built in P3b

- Interrupt vectors: `kernel/src/irq.rs` hands out 0x50–0xEF, each with a handler and a
  counter (named as in `/proc/interrupts`: `nvme0q1`, `ttyS0`). MSI messages go to the boot
  CPU's local APIC (`ochra_frame::arch::apic::msi_message`).
- I/O APIC: `kernel/src/ioapic.rs` maps every I/O APIC from the MADT and masks all inputs;
  interrupt source overrides give an ISA IRQ's GSI, polarity and trigger mode. Only COM1 is
  routed (IRQ 4, vector 0x50): typed bytes arrive by interrupt, and the timer tick still
  polls as a backstop. ACPI setup moved to `kernel/src/acpi.rs`.
- NVMe: MSI-X entry 0 for the admin queue, 1 for the I/O queue (created with interrupts
  enabled). A task waits on the controller's wait queue and the tick, so a lost interrupt
  costs a tick, never a hang; before the scheduler starts, commands are polled as in P3a.
  Writes (`NVM_WRITE`) and flushes (`NVM_FLUSH`) use the same paths and splitting as reads.
- Writing only to QEMU's disks: a namespace is writable only on vendor `1b36` and when its
  NSATTR does not say write-protected. The test machine's second controller claims to be
  Intel's (`use-intel-id=on`, 8086:5845), so it is the "real disk" the kernel must never
  write: every write to it gives `EPERM` before anything reaches the controller. (QEMU's
  `readonly=on` alone does not set NSATTR, so a write would only fail at the device.)
- Test disks: every boot gets a fresh writable copy of the template (`disk-boot.img`); after
  a boot whose disk self-test ran, xtask compares the whole image with the template plus
  exactly the blocks the self-test wrote. The damaged disk stays read-only, because OVMF
  repairs a bad primary GPT header on a disk it can write.
- Block cache (`kernel/src/block/cache.rs`): one per disk, at most 2048 pages (8 MiB); when
  full it drops pages used longest ago down to 7/8 of that, so the sort is not paid for
  every new page. A page has its own lock and an atomic dirty flag; the `writeback` task
  runs every 5 seconds (from P4b2 it lives in `kernel/src/fs/mod.rs` and writes the
  filesystems back before the caches). From stage 4, P1b on, clean pages also go when memory
  is short (`docs/memory.md`).
- Block device files (`kernel/src/block/file.rs`): root's nodes in `/dev` with mode 0660,
  numbers 259:N in the order found; `read`, `write`, `pread`, `pwrite`, `lseek` (also
  `SEEK_DATA`/`SEEK_HOLE`), the six ioctls and `fsync`, with Linux's errors (`blkdev_*` in
  `block/fops.c`, `block/ioctl.c`). Root may also `mknod` block device nodes.
- `fsync` and `fdatasync` write a block device's cache back; tmpfs files and directories
  accept them and do nothing; files with no `fsync` operation on Linux (pipes, terminals,
  `/dev/null`, `/dev/urandom`, procfs) give `EINVAL`. `syncfs` only checks the descriptor
  (every filesystem is in memory; a block device node lives in the `/dev` tmpfs, whose
  `syncfs` does not touch disks, as on Linux). `sync` writes back every disk.
- `read`, `pread64` and `pwrite64` now move the whole count (up to Linux's `MAX_RW_COUNT`)
  instead of at most 64 KiB per call; a read stops early only on a pipe or terminal that has
  no more bytes yet, as on Linux. Found by the block device test.
- Tests: kernel self-tests of writes in every shape (inside a page, across pages, PRP lists,
  over nvme0's limit, the last block) with read-back, refused writes (past the end,
  overflowing, the read-only disk); MSI-X interrupts counted after the reader tasks; the
  cache (byte reads across pages, a 16 MiB read through an 8 MiB cache, a write that
  reaches the disk only on writeback, `drop_pages`). `/checks/blockdev` (64 checks, run by
  `/init`) covers the block device files from user space; `/init` prints
  `/proc/partitions` and the SHA-256 of both pattern partitions read with `dd`, which xtask
  compares with the image. `/tests/sync` and `/tests/transfers` are compared with the host.
- Not yet: `pwritev2`/`preadv2` (musl's `pwrite` tries `pwritev2` first and falls back on
  `ENOSYS`). The checks for a user who is not root (`EACCES` when opening a node, for
  `BLKFLSBUF`) came with `setuid`, right after P3b.

## As built in P3c

- Kernel: `ahci.rs` (HBA reset, ports, IDENTIFY, reads, writes, flushes, error recovery,
  MSI), `Device::enable_msi` in `pci.rs` (one message, 32- or 64-bit, masking), `sd` names
  and numbers in the block layer (`block::Numbering`, `block::scsi_disk_name`).
- One command at a time per port, in slot 0, up to 256 KiB (at most 65 PRDT entries; the
  frame has room for 120). A command waits on the port's wait queue and the tick, like
  NVMe's; before the scheduler starts it polls. Ports are set up one after another; an
  empty port costs at most 100 ms at boot (QEMU's links are up at once; Linux waits up to
  2 s for a slow link).
- A disk is writable only if its IDENTIFY model is "QEMU HARDDISK"; the boot image (`sda`)
  is one, but nothing writes to it.
- The ext4 partition (`xtask/src/ext4.rs`): `mkfs.ext4 -d` from the initramfs's files
  (`xtask/src/tree.rs` writes them once as a cpio archive and once as a directory), with
  `-O none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,64bit,flex_bg,
  sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum,orphan_file` (what
  e2fsprogs 1.47 turns on for ext4), 4 KiB blocks, 256-byte inodes, 2048 inodes, a 4 MiB
  journal, no reserved blocks, our own `mke2fs.conf` (`MKE2FS_CONFIG`), fixed UUID
  (`4f434852-4100-4000-8000-0000000000e4`), hash seed and label (`ochra-root`), and
  `E2FSPROGS_FAKE_TIME` (2025-12-01). `-d` copies owners and times from the host's files,
  so `debugfs` then sets every inode to root and that time. `e2fsck -fn` must find it
  clean, or the build stops. CI installs e2fsprogs 1.47.0 (Ubuntu 24.04).
- The block cache flushes a disk only when something was written to it since its last
  flush. Before, the `writeback` task flushed every writable disk every 5 seconds; with
  three of them it held memory long enough while it waited that the user tests' leak check
  saw it (32 heap bytes, in two of five boots).
- Tests: the PCI self-test as before (the AHCI function, its BARs and MSI capability);
  the disk self-tests now cover four test disks (`nvme0n1`, `nvme1n1`, `sdb`, `sdc`) for
  reads, bounds, ext4 and, on the writable ones, writes; the boot image on `sda` (FAT32
  boot sector); `sd` device numbers and names (`sdz`, `sdaa`, `sdzz`, `sdaaa`); the ext4
  superblock on every test disk (magic, inode and block counts, block size, UUID, label);
  the large disk on NVMe and SATA (markers, a read across one, its end); an error from the
  disk (a read past its end sent straight to the driver: `EIO`, the port recovered once,
  reads work again); the readers on all four disks, with interrupts counted for `ahci0`
  too. `/checks/blockdev` covers both kinds of disk (180 checks); `/init` prints the
  SHA-256 of all four pattern partitions; xtask checks the images after each boot (`sdb`
  like `nvme0n1`, `sdc` unchanged, `sdd`'s markers).
- Checked against deliberately broken versions: byte 4 of the ATA block number dropped,
  the upper half of NVMe's dropped (both: wrong data at the large disk's third marker),
  and no recovery after an error (the recovery count). QEMU's HBA keeps going after an
  error where a real one stops the port, so the tests show that recovery runs and works,
  not that it is needed.

## Not in P3

- More than one I/O queue (one per CPU), NVMe controller reset after a failure, hot-plug.
- AHCI: native command queuing (NCQ, 32 slots), port multipliers, ATAPI (CD/DVD), link
  power management, resetting a failed port later; ports set up in parallel.
- MBR partition tables, `BLKRRPART` (re-reading partitions), `/sys/block`.
- `O_DIRECT`.
- IOMMU (VT-d / AMD-Vi).
- virtio-blk and virtio-scsi (stage 5, with virtio-net).
