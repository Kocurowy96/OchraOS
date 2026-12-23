# ext2 and ext4 (stage 3, P4)

The plan for OchraOS's ext2/ext4 driver: reading and writing, without the journal
(`docs/decisions.md`, 2026-11-23), up to booting from an ext4 partition (stage 3 "Done when").
The on-disk format follows Linux's `fs/ext4/` and the kernel.org "ext4 Data Structures and
Algorithms" document. e2fsprogs (`mkfs.ext4`, `debugfs`, `e2fsck`) is the independent judge
of everything the driver writes.

Status: plan accepted 2026-12-12 (decisions in `docs/decisions.md`); P4a (reading) done,
see "As built in P4a"; P4b1 (writing in the crate) done, see "As built in P4b1"; P4b2 (the
kernel side of writing, its tests in QEMU and the checks of the written images in CI) done,
see "As built in P4b2". P4c1 (booting from ext4) done, see "As built in P4c1"; P4c2 (a
GIF of the boot for the README) done.

## Shape

```text
 VFS (SuperBlock, Inode, page cache)          kernel/src/fs/ext4.rs   (adapter, safe Rust)
     │
 ochra-ext4: parse, check, read, write        fs/ext4/                (no_std + alloc, no unsafe,
     │                                                                  no dependencies)
 trait Device: read/write blocks              ── kernel: the block cache (P3b)
                                              ── host: an image file or a Vec<u8> (tests, fuzzing)
```

The format code lives in its own crate, `ochra-ext4` in `fs/ext4/` (`GPL-2.0-only`, part of
the kernel), not in the kernel crate. Every filesystem crate in `fs/` (EROFS too,
`docs/erofs.md`; FAT comes later) follows the same rules: `no_std`, `forbid(unsafe_code)`, the no-panic lints below, no
dependencies, fuzzing. The reason for a separate crate: the kernel only builds for bare metal, and the parser must also
build on the host so that it can be unit-tested against images from `mkfs.ext4` and fuzzed.
The crate knows nothing about the kernel. It reads and writes blocks through a small
`Device` trait and returns its own `Error`. The kernel's adapter maps the crate's errors to
errnos, implements the VFS `Inode` and `SuperBlock` traits, and locks.

ext2 is not a separate driver. It is ext4 without extents, checksums and the other newer
features, so the crate also handles indirect block maps. ext2 comes first (P4a), then the
newer features.

## Parsing untrusted images

A disk image is untrusted input: an image from the internet, a USB stick, or a corrupted
disk. The parser must never panic, never loop forever and never use unbounded memory,
whatever the bytes are. A problem with the image is an error for that one operation, never
a crash.

- **Every field is checked before use.** Examples:
  - the superblock: magic, block size 1–64 KiB, counts against the device size;
  - groups and descriptor sizes;
  - block numbers inside the filesystem and outside its fixed metadata;
  - inode numbers between 1 and `s_inodes_count`;
  - extent headers: magic, `eh_entries <= eh_max`, entries sorted and not overlapping, depth
    at most 5 and falling by exactly one per level;
  - directory entries: `rec_len >= 12`, a multiple of 4 and within the block;
    `name_len <= rec_len - 8`;
  - htree headers: levels, `count <= limit`, sorted hashes;
  - symlink lengths, xattr entries and their values.
- **No panics in the code.** The crate denies the clippy lints `indexing_slicing`,
  `unwrap_used`, `expect_used`, `panic`, `unreachable`, `todo`, `unimplemented` and
  `arithmetic_side_effects`. It uses `get()`, `checked_*` arithmetic and `?` instead.
  `cargo xtask check-unsafe` checks that every crate in `fs/` has these rules. The fuzzer
  builds with overflow checks on, so an overflow the lints missed shows up as a crash
  there.
- **No unbounded work.**
  - Allocations sized from on-disk values are capped (by the block size, the device size,
    fixed limits).
  - Trees are walked with a depth limit, never recursion without a bound.
  - Long walks (a directory, a file's extents) end after as many steps as the structure can
    possibly have.
- **Writes are checked too.** Before writing, the driver checks that a block it is about to
  write belongs to the inode or structure that owns it. A newly allocated block must not be
  fixed metadata (superblock, descriptors, bitmaps, inode tables), so corrupted bitmaps
  cannot make it overwrite the filesystem's own structures.
- **Errors** (the crate's `Error`, mapped by the kernel):

  | Cause | Linux (`fs/ext4/ext4.h`) | OchraOS |
  | --- | --- | --- |
  | corrupted structure | `EFSCORRUPTED` = `EUCLEAN` | `EUCLEAN` |
  | checksum mismatch | `EFSBADCRC` = `EBADMSG` | `EBADMSG` |
  | the disk failed | `EIO` | `EIO` |

  The log names the inode, block and field. A filesystem mounted for writing that meets
  corruption becomes read-only (as with `errors=remount-ro`), and its superblock gets the
  error flag so that `e2fsck` checks it next time.
- **Features.** Unknown `incompat` features refuse the mount. Unknown `ro_compat` features
  allow a read-only mount only (a writable one is `EINVAL`, as Linux's
  `ext4_feature_set_ok`). A filesystem whose journal needs recovery (`needs_recovery`)
  can only be mounted read-only, because OchraOS cannot replay a journal yet: it is read
  as Linux's `norecovery` reads it, and a writable mount is `EINVAL`, as Linux answers
  `norecovery` without `ro`. A filesystem with the `read-only` feature is mounted
  read-only even when writing was asked for, as Linux does (`docs/decisions.md`,
  2026-12-14).

### Fuzzing

- `fs/ext4/fuzz/` (cargo fuzz, libFuzzer, its own pinned nightly: the one exception to rule
  7, `docs/decisions.md`) has a target that mounts an image from the fuzzer's
  bytes. It then walks every directory, reads every file and symlink, lists every xattr and
  runs `statfs`.
- A second target mounts an image built from fuzzer-chosen bytes applied as patches to a
  valid base image. Most random bytes fail at the superblock; patches reach the deeper
  structures.
- **Seeds.** xtask makes them with `mkfs.ext2`/`mkfs.ext4` (no binaries in the repository,
  rule 6). They cover:
  - small and large directories, with and without htree;
  - extents of depth 0–2, indirect blocks;
  - symlinks, xattrs;
  - every block size.
- **Crashes.** Every crash the fuzzer finds becomes a regression test of the ordinary
  `cargo test`, kept as text: the image's size and its non-zero bytes in hex (images are
  mostly zeros), so it does not depend on the e2fsprogs version.
- **When it runs.** In CI, a short run on every push (a few minutes per target) and a longer
  run on a schedule. Locally: `cargo xtask fuzz`.

## Directories with an index (htree)

ext4 indexes large directories by a hash of the name (`dir_index`). The leaf blocks are
ordinary directory blocks. Above them is a tree of index blocks (one or two levels; three
with `largedir`) that hides inside blocks which look like empty directory entries.

- **Reading.**
  - A lookup in an indexed directory follows the hash: legacy, half-MD4 or TEA, signed or
    unsigned as the superblock says.
  - Every index block is checked: levels, `count <= limit`, sorted hashes, a leaf inside
    the directory.
  - A bad index is reported as corruption (and logged). The lookup then falls back to
    scanning the leaves, so a broken index never hides a file.
  - `getdents64` reads the directory in block order, as already planned in `docs/vfs.md`.
- **Writing** (decided: clear the index). The first name added to an indexed directory
  (or a change of its "..") clears its index flag and rewrites every index block as an
  empty leaf block with its checksum tail; removing a name keeps the index (see "As built
  in P4b1"). A bare index block read as a leaf has no tail, and `e2fsck` would report "directory
  has no checksum". Lookups in that directory are then a scan until `e2fsck -D` rebuilds
  the index. New directories never get an index; full htree writes come later.
- **Tests.**
  - xtask adds two directories to the ext4 image:
    - 5000 files, indexed by `e2fsck -fyD`;
    - 10 000 names of 200 characters, hard links to a few files: a two-level index without
      using many inodes.
  - The kernel looks up every name and checks the index against a full scan of the leaves.
  - On OchraOS it adds and removes entries in both, creates a directory with 3000 files and
    removes half of them.
  - After the boot, xtask runs `e2fsck -fn` and compares `debugfs ls` of these directories
    with the expected lists.
  - The same runs on the host against the crate, after every step of a random sequence of
    operations.

## Checksums (`metadata_csum`)

crc32c (Castagnoli) has its own table-driven implementation in the crate, checked with the
standard value (`"123456789"` gives `0xE3069283`). With `metadata_csum`, each structure
below has its own checksum. The seed is crc32c of the UUID, or `s_checksum_seed` with
`metadata_csum_seed`.

| Structure | Checksum |
| --- | --- |
| superblock | `s_checksum`: crc32c(~0, the superblock up to it) |
| group descriptor | `bg_checksum`: low 16 bits of crc32c(seed, group number, the descriptor without the field); crc16 with the older `gdt_csum` |
| block and inode bitmaps | in the group descriptor (`bg_*_bitmap_csum_lo/hi`) |
| inode | `i_checksum_lo/hi`: crc32c(seed, inode number, generation, the whole inode with the fields zeroed) |
| extent tree block | the tail after `eh_max` entries |
| directory leaf block | the 12-byte tail entry (`det_reserved_ft = 0xDE`) |
| htree index block | `dx_tail` after `limit` entries |
| xattr block | `h_checksum`, which includes the block number |

- **Reading.** Every checksum is verified on read. A mismatch is an error, never ignored.
- **Writing.** Metadata is changed only through typed buffers: superblock, descriptor,
  bitmap, inode, extent block, directory block, xattr block. Each computes its checksum
  when it is written back. No code path writes raw metadata bytes, so a forgotten checksum
  is not possible by construction.
- **Order.** A bitmap's checksum lives in its group descriptor, so the descriptor (and then
  the superblock's free counts) is written after the bitmap.
- **Checking after writes.**
  - In test builds, every metadata write is read back and verified.
  - In CI, xtask runs `e2fsck -fn` on the image after the kernel's write tests, and
    `debugfs` compares the contents (names, sizes, modes, owners, data hashes) with what
    the test wrote.
  - The host tests run `e2fsck -fn` after their operation sequences too.

## As built in P4a

Reading works; writing (P4b) does not exist yet, so every mount is read-only.

- **The crate** (`fs/ext4/src/`):
  - `superblock` and `group`: the superblock and group descriptors, with their checksums
    (crc32c, or crc16 with `gdt_csum`).
  - `inode`: inodes, with checksums. Size and block count are read as Linux reads them
    (`ext4_isize`, `ext4_inode_blocks`).
  - `map`: block maps (indirect blocks) and extent trees. Every node is checked as
    `__ext4_ext_check`: header, sorted entries, blocks inside the filesystem, tail
    checksum. A hole in a block map may cover a whole subtree.
  - `directory`: linear directories and htree lookups.
  - `hash`: legacy, half-MD4 and TEA, signed and unsigned.
  - `xattr`: extended attributes in the inode and in a block (`check_xattrs`).
  - `filesystem`: `open` (groups checked, free counts summed, the root directory checked),
    `read_inode`, `read`, `read_link`.
  - `statfs`: computed as `ext4_statfs` does, overhead and reserve included. No syscall
    shows it yet.
- **Inode checks.** `read_inode` checks what Linux's `__ext4_iget` does before an inode is
  used. Numbers below `s_first_ino`, other than the root, are refused. The xattr block
  must be valid. A fast symlink must be NUL-terminated at its size. The extent root or the
  block map pointers must be valid.
- **Lookups.** A lookup in an indexed directory goes through the index: levels and limits
  as `dx_probe`, checksums of the index blocks, and hash collisions followed into the next
  leaf. Any problem with the index (not a disk error) is reported through
  `Device::report` and the leaves are scanned instead. The kernel logs that report as an
  error, so a test fails if the index was not used.
- **The kernel side** (`kernel/src/fs/ext4.rs`):
  - one `Volume` per block device; a second mount of the same device shares it, as Linux
    shares the superblock;
  - one `Ext4Inode` per inode number in use, so hard links share a page cache; an inode
    leaves the table when its last user drops it;
  - pages are read through the disk's block cache;
  - errors become `EUCLEAN`, `EBADMSG`, `ESTALE` and `EIO` and are logged; a filesystem
    the crate cannot read gives `EINVAL` at mount.
- **Mount types.** The types are "ext2", "ext3" and "ext4", as with Linux's ext4 driver.
  As "ext2" or "ext3" it mounts only filesystems without newer `incompat` features
  (`ext2_feature_set_ok`, `ext3_feature_set_ok`); ext3 also needs a journal.
- **Tests.**
  - `fs/ext4/tests/images.rs`: six images made by `mke2fs` from known files are compared
    with those files: names, metadata, contents, xattrs, index levels and `statfs`. The
    variants are ext2 1 KiB, ext3 4 KiB, ext4 1, 2, 4 and 64 KiB, `uninit_bg`, 32 and
    64 bit. Damaged copies must give the right errors.
  - The fuzz regressions are replayed by `cargo test` as well.
  - The kernel's self-test mounts partition 3 of an NVMe test disk through the VFS. It
    compares every file with the initramfs and looks up all 15 000 names in `htree/`
    through the indexes (`htree/links` has two levels).
  - `/checks/ext4` does the same through system calls on SATA: `mount`, `stat`,
    `getdents64`, `read`, `readlink`, `execve` from the disk, `EROFS` for every change,
    `EBUSY` and `umount2`.
- **Fuzzing.**
  - Targets `image` (at most 512 KiB of fuzzer bytes) and `patches` (patches to a 3 MiB
    base image with a journal, 300 files in an indexed directory and a fragmented file).
  - Seeds: ext2, ext4 with 1 KiB blocks, ext4 with crc16 descriptors, ext4 64-bit.
  - Runs with debug assertions, so an arithmetic overflow is a crash.
  - Before P4a: 10 minutes per target, no crash found.

## As built in P4b1

The crate writes ext2, ext3 and ext4; the kernel uses it from P4b2 on.

- **Turning writes on** (`filesystem`): `enable_writes` checks the features (below),
  clears the "clean" state, counts the mount and writes the superblock; `sync` writes the
  superblock with the current free counts; `finish_writes` restores the state the
  filesystem had (a clean unmount); `mark_error` records an error and stops writing.
  Nothing is written before `enable_writes`, nothing outside the filesystem's blocks, and
  the superblock only by its own encoder.
- **Features.** Written: `filetype`, `extent`, `64bit`, `flex_bg`, `metadata_csum_seed`;
  read-only compatible `sparse_super`, `large_file`, `dir_index`'s `btree_dir`,
  `huge_file`, `gdt_csum`, `dir_nlink`, `extra_isize`, `metadata_csum`. Read-only (`EROFS`):
  `largedir`, quotas, `bigalloc`, the read-only flag, project quotas, `verity`, an orphan
  file in use. Refused for writing as by Linux (`Unsupported`, `EINVAL`): a journal that
  needs recovery, an unknown read-only compatible feature. Anything else unknown is not
  mounted. (Changed in P4b2: a journal that needs recovery was `EROFS`.)
- **Encoders.** Superblock, group descriptor and inode are written back from the bytes
  read, with the fields the driver keeps put in and the checksum computed (crc32c, or crc16
  with `gdt_csum`), so fields the driver does not know survive.
- **Allocation** (`allocation`):
  - Bitmaps are checked before use: their checksum, and their free count against the
    descriptor's. A group whose bitmap was never written (`BLOCK_UNINIT`,
    `INODE_UNINIT`) gets one made as `ext4_init_block_bitmap` makes it, marking every
    block of fixed metadata in the group.
  - Blocks: the first run of free blocks from a goal (after the file's previous block, or
    its inode's group), then the following groups. Users leave the blocks kept for root
    and, with extents, Linux's metadata reserve (2 %, at most 4096 blocks); extent and map
    blocks may use everything.
  - A block the bitmap calls free but that holds fixed metadata (superblock copies,
    descriptors, bitmaps, inode tables) is never handed out: that bitmap is corrupt.
    Freeing a free block or inode is corruption too.
  - Inodes: a directory goes to the group with most free blocks among those with at least
    the average of free inodes (a simple form of Linux's Orlov allocator), anything else to
    its parent's group or the next with room. `bg_itable_unused` and the directory counts
    follow; an inode in the used part of the table must look free before it is handed out.
- **Extent trees** (`extent_tree`): an insert joins neighbours that continue it on the
  disk (up to 32 768 blocks, 32 767 unwritten); a full node splits in halves, a full root
  moves into a new block and the tree grows (up to depth 5); an empty node is freed;
  index keys always equal the first key of their child, as `e2fsck` checks. Unwritten
  extents become written by splitting into up to three. Truncation works leaf by leaf from
  the end.
- **Block maps** (`indirect`): map blocks are zeroed before anything points at them;
  truncation frees whole subtrees and zeroes the cut-off pointers of the rest.
- **Data** (`file`):
  - A block is never readable before it holds the file's data: data goes into new blocks
    before they are mapped, and the rest of a new block is zeros.
  - `reserve` (what `write()` will do in P4b2) gives a range blocks ahead of its data:
    unwritten extents, or zeroed blocks with a block map. `write_data` (the page cache's
    writeback) writes into them and marks them written; it writes nothing past the size.
  - `write` is both at once. Running out of space part way is a short write, as on Linux:
    the size covers what was written, and the error comes only when nothing fit.
  - Truncation zeroes the rest of the last block, so the file reads zeros if it grows
    again; growing past the end does the same for the old last block.
  - Sizes are limited as Linux limits them: what the map can address, 2 TiB without
    `huge_file`, 2 GiB without `large_file` (`EFBIG`).
- **Directories** (`directory_write`): a name goes into the first gap large enough (the
  last block first), or a new block; removal merges an entry into the one before it, or
  sets the inode to 0 for the first in a block (`ext4_generic_delete_entry`). Holes in a
  directory are skipped whole. Every block written gets its checksum tail.
  - **Difference from the plan:** removing a name keeps a directory's index; only adding a
    name or changing ".." drops it. A removal does not move any name, so the index still
    says where every remaining name is, and Linux, too, keeps the index on removal. The
    host tests look names up through the kept index after removals.
- **Operations** (`ops`), by inode number, reading inodes from the disk and writing back
  every one they change: `create` (files, directories, fast and slow symlinks, device
  nodes, FIFOs, sockets), `link`, `unlink`, `rmdir`, `rename` (replacing a file or an
  empty directory, refusing to move a directory into itself), `write`, `reserve`,
  `write_data`, `truncate`, `set_attributes`, and `release`, which frees an inode with no
  links (its blocks, its xattr block or its share of one, then the inode) when the kernel
  says it is no longer open. Link counts follow Linux: a directory counts "." and its
  subdirectories' "..", and an inode with no names keeps its blocks until `release`.
  New inodes inherit their directory's flags as `ext4_mask_flags` says.
- **Differences from Linux:**
  - New inodes' generation numbers come from a simple sequence seeded by the UUID and the
    last write time, not from a random number generator (any value works; it only has to
    change when a number is reused).
  - A directory with 65 000 links refuses a new subdirectory (`EMLINK`). Linux lets an
    indexed directory with `dir_nlink` go on (its count becomes 1); here a new name drops
    the index anyway.
  - No orphan list: a file unlinked while open has no links and its blocks until
    `release`, and `e2fsck` reports it as damage until then (as with Linux on a
    filesystem without a journal).
  - Errors map to Linux's: `EROFS`, `ENOSPC`, `EEXIST`, `ENOENT`, `ENOTEMPTY`, `EMLINK`,
    `EFBIG`, `EINVAL`, `ENAMETOOLONG`, `EISDIR`, `ENOTDIR` (`kernel/src/fs/ext4.rs`).
- **Tests** (`fs/ext4/tests/writes.rs`):
  - Five variants made by `mke2fs` (ext2 1 KiB with block maps, ext3 4 KiB with a
    journal, ext4 4 KiB with `metadata_csum`, 64 bit and an orphan file, ext4 1 KiB with
    `metadata_csum_seed`, ext4 2 KiB with crc16 descriptors; three with uninitialised
    groups), each with an indexed directory of 400 files and an xattr block.
  - 300 random steps on each: create, mkdir, symlinks, device nodes, FIFOs, sockets,
    writes (also far past the end), reserve and write-back in random order, truncate,
    link, unlink (half the files stay open, are written and truncated, and are released
    later), rmdir, rename (onto existing names too, with the errors Linux gives), adding
    to and removing from the indexed directory.
  - After every step the crate's whole tree must equal a model in memory (names, types,
    contents, link counts, ".." of every directory), and `e2fsck -fn` must find nothing,
    except while an unlinked file is open (it takes those for damage, above). At the end
    the filesystem is finished, must be clean for `dumpe2fs`, is reopened and compared
    again, and `debugfs rdump` must give back the model.
  - Targeted tests: an extent tree two index levels deep, built back to front, with
    unwritten extents split in three and cut back leaf by leaf; a block map up to triple
    indirect blocks and back; running out of blocks (users, then root) and inodes, with
    `e2fsck` at each point and every count back where it started at the end; an xattr
    block shared by two files; `set_attributes` changing only what it should.
  - `images.rs` compares contents piece by piece: its ext3 image has a sparse file over
    4 GiB, and two copies of it in memory once used up the machine's memory and swap when
    all the tests ran at once.
- **Fuzzing.** A third target, `writes`: patches to the base image, then the changes above
  on whatever the patches left, then the reading walk over the result. The regression
  tests replay every kept image through the changes as well. Three minutes before
  P4b1: no crash (about 2000 runs; the write path is slower to fuzz than reading).

## As built in P4b2

The kernel side is `kernel/src/fs/ext4.rs`; the tests are at the end of this section.

- **Mounting for writing.** Without `MS_RDONLY`, ext2/3/4 mount for writing when the device
  may be written (only QEMU's disks, `docs/security.md`; elsewhere `EACCES`, as Linux
  answers for a read-only block device, and `mount(8)` retries read-only) and the crate can
  write every feature (`EROFS` for one it only reads; `EINVAL` for a journal that needs
  recovery or an unknown read-only compatible feature, as Linux). A filesystem with the
  `read-only` feature is mounted read-only instead, with a line in the log. As "ext2" or
  "ext3" a filesystem mounts for writing only without read-only compatible features those
  types do not know (`EINVAL`, Linux's `ext2_feature_set_ok`), so a filesystem marked
  read-only mounts writable only as "ext4". The host test `writes_refused_as_on_linux`
  checks the three refusals and that nothing is written. A device already mounted gives
  the same volume in the same mode; a second mount in the other mode is `EBUSY` (Linux's
  `get_tree_bdev`).
  One sleeping lock serialises mounting, so one device never gets two volumes.
- **One lock per volume**, as decided for P4b: every operation holds it, reads too. Each
  inode in use keeps a copy of its on-disk inode (shared, behind a spin lock, for `stat`);
  the copies change only under the volume's lock, from the inodes the crate returns. Root
  may use the blocks kept for it (`Context::privileged`).
- **Writing a file.** `write()` first asks the inode to reserve the bytes
  (`Inode::reserve`, `docs/vfs.md`): the crate gives them unwritten extents (zeroed blocks
  with a block map) and grows the file, so `ENOSPC` and `EFBIG` come from `write()`, and a
  write that runs out part way is short. The bytes go into the page cache, and the inode
  joins the volume's dirty list, which keeps it alive (the VFS forgets an inode as soon as
  no one uses it) until its pages are written back with `write_data`.
- **Writeback** of a file holds its page cache's write lock, so no `write` or `truncate`
  comes between a page's copy and its blocks. Blocks of holes that a page would fill with
  zeros only stay holes (`ZerosInHoles::Skip` in the crate): with 1 KiB blocks a page
  spans four, and the zeros around the bytes written are not data. A page that cannot be
  written is not tried again (as Linux): the error is logged and the next `fsync` of the
  file reports it, once.
- **When.** `fsync` writes the file's pages, the superblock and the disk's cache;
  `syncfs` and unmounting the whole volume; `sync` and the `writeback` task (every 5
  seconds) every volume, then every disk's cache.
- **Unlinked while open.** An inode that loses its last name keeps its blocks while it is
  in use. Its last user's `Drop` puts its number on the volume's orphan list (a `Drop` must
  not wait for the lock or the disk), and the next operation on the volume, or the next
  writeback, frees it. One not in use is freed at once. An inode without names also leaves
  the dirty list: its pages are never written, and the list must not keep its blocks
  allocated after its last user has gone (`df` would show the space still used).
- **Unmounting.** The VFS writes the volume back; when its last user goes (at once after
  a plain `umount2`, later after `MNT_DETACH`), the volume leaves its filesystem to be
  finished: orphans freed, the state restored (clean, if it was) and the disk's cache
  written. `umount2` does that before it returns; `sync`, the `writeback` task and the
  next mount do it for a detached one.
- **Errors.** A damaged structure or bad checksum found while changing the filesystem
  marks it as having errors, and nothing more is written (Linux's `errors=remount-ro`).
- **Kernel stacks in debug builds** grew from 32 to 60 KiB (`frame/src/task.rs`): without
  optimisation, the write paths through the VFS, the adapter and the crate took between 32
  and 40 KiB (a double fault in `/checks/write`). Optimised builds keep 32 KiB.

Tests:

- **Three disks made for writing** (`xtask/src/written.rs`), fresh for each boot: ext4 with
  4 KiB blocks, checksums, a journal and the orphan file (`nvme2n1`); ext2 with 1 KiB
  blocks and 128-byte inodes (`sde`, so block maps and inodes without nanoseconds); and a
  small ext2 marked read-only (`nvme2n2`). The first two start with a file to overwrite and
  a directory with an index (400 names).
- **`/checks/write DEVICE TYPE`** (`userspace/checks/write.c`, run by `/init` on both
  writable disks) mounts the disk for writing and uses every call that changes a
  filesystem: files written in pieces that straddle pages, holes, `O_APPEND`, `O_TRUNC`,
  `ftruncate` and `truncate` both ways, a 3 MiB file, a directory of 3000 files with half
  removed, names removed from and added to the indexed directory, `rename` (onto a file,
  a directory to another parent, `EXDEV`), `link`, `symlink`, `mknod`, `chmod`, `chown`,
  `utimensat` with nanoseconds, a file used after its last name went, the filesystem filled
  to `ENOSPC` and emptied again, `fsync`, `fdatasync`, `syncfs`, `sync`, and the errors
  Linux gives. Then it unmounts, mounts again and checks the whole tree from the disk.
- **After the boot** xtask checks both images with `e2fsck -fn` (no problem, state clean)
  and `debugfs`: every name, the file contents piece by piece, modes, owners, the times
  with and without nanoseconds, the device number, the symlink, the link count, the blocks
  of the file with holes. The disk marked read-only must be unchanged, and so must all
  three after the boots that do not run `/checks/write`.
- **`/checks/ext4`** mounts the disk marked read-only: as ext4 for writing it is read-only
  in `/proc/mounts` and every change is `EROFS`; as ext2 for writing it is `EINVAL`.

## As built in P4c1

The kernel boots from ext4 (`root=`, `docs/vfs.md` "As built in P4c"): the stage 3 "Done
when" check, `cargo xtask test rootnvme`.

- **The root partition** is partition 3 of the test disks, made from the same tree as the
  initramfs, which now also has `/proc`, `/sys` and `/sbin/init` (a link to `/init`). Each
  of the four copies of the test disk has GUIDs of its own (`docs/storage.md`), so a
  PARTUUID names one partition.
- **`/init`** sees `/dev/root` at `/` in `/proc/mounts` and checks the root instead of
  running the initramfs checks: a program from the disk, the kernel's mounts on the new
  root, and, mounted for writing, a file it writes and `sync`s. Then the shell, as always.
- **Tests** (`cargo xtask test`, boots without an initramfs):
  - `rootnvme`: `root=PARTUUID=… rootwait rw`, `/sbin/init` from the disk, a command typed
    into the shell; after the boot xtask copies partition 3 out of the image, runs
    `e2fsck -fn` on it and reads the file init wrote with `debugfs`. The rest of the disk
    must be as after every boot.
  - `rootsata`: `root=/dev/sdc3 rw init=/init` on the SATA disk that is not QEMU's: mounted
    read-only after `EACCES`, nothing written (the image is compared byte for byte).
  - `rootbad`, `rootuuid`, `rootnofs`, `initbad`: a PARTUUID that is not there, a
    filesystem UUID, a partition without a filesystem, an `init=` that does not exist;
    each ends in Linux's messages and a panic.
  - The self-test `root` checks every form of `root=` on made-up devices and on the test
    disks.
- **Found on the way:** BusyBox had no `sync` applet, so `sync` in `/init` was "not found"
  since P4b2 (the write checks unmount, so nothing was lost). It is in now, and the tests
  fail on any `: not found` in the log.

## Not in P4

- The journal (replaying it or writing through it). Until then OchraOS writes only to QEMU's
  disks, and mounting for writing marks the filesystem not clean.
- Inline data, `casefold`, encryption, `verity`, `bigalloc`, `meta_bg`, MMP, quotas,
  `largedir` writes: refused or read-only, as their feature flags say.
- Writing the orphan file. Files unlinked while open are freed on the last close. After a
  crash, `e2fsck` finds them, which is fine for a filesystem already marked not clean.

## Pitstops

- **P4a**:
  - the `ochra-ext4` crate (superblock, groups, inodes, block maps and extents,
    directories with htree lookup, symlinks, xattrs, crc32c), read-only;
  - fuzz targets and the CI fuzz job;
  - the VFS `SuperBlock`, `mount` and `umount2` (read-only);
  - ext2 and ext4 test images, the htree test directories.
- **P4b** (done; two pitstops, decided 2026-12-12: P4b1 is the crate and its host tests, P4b2 the
  kernel, writeback and the QEMU and CI tests): writing:
  - allocation (bitmaps, flex_bg), creating and removing inodes;
  - extents (insert, split, truncate), directories (with the htree decision);
  - rename, link, symlink, setattr;
  - every checksum;
  - the not-clean flag;
  - host operation sequences checked by `e2fsck`, kernel write tests, `e2fsck -fn` and
    `debugfs` in CI.
- **P4c** (two pitstops, decided 2026-12-14: P4c1 the boot from ext4, P4c2 the GIF):
  - `root=` (NVMe and SATA);
  - `/sbin/init` or `init=` from the ext4 root;
  - final tests: the stage 3 "Done when" boot;
  - a GIF of the boot for the README (asciinema and agg).

## Decided (2026-12-12)

1. The fuzzing crates pin their own nightly (an exception to rule 7); `libfuzzer-sys` only
   there; the tool `cargo-fuzz`.
2. htree writes: clear the index flag (above).
3. Errors as Linux: `EBADMSG`, `EUCLEAN`, `EIO`.
4. The crate lives in `fs/ext4/`; three pitstops P4a, P4b, P4c (P4b later split into P4b1
   and P4b2).
5. Writing (P4b): one lock per volume; blocks allocated at `write()` as unwritten extents
   until written back; ext2/ext3 written with block maps.
