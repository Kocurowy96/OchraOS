# ext2 and ext4 (stage 3, P4)

The plan for OchraOS's ext2/ext4 driver: reading and writing, without the journal
(`docs/decisions.md`, 2026-11-23), up to booting from an ext4 partition (stage 3 "Done when").
The on-disk format follows Linux's `fs/ext4/` and the kernel.org "ext4 Data Structures and
Algorithms" document. e2fsprogs (`mkfs.ext4`, `debugfs`, `e2fsck`) is the independent judge
of everything the driver writes.

Status: plan accepted 2026-12-12 (decisions in `docs/decisions.md`); P4a (reading) done,
see "As built in P4a"; P4b next.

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
the kernel), not in the kernel crate. Every filesystem crate in `fs/` (EROFS and FAT come
later) follows the same rules: `no_std`, `forbid(unsafe_code)`, the no-panic lints below, no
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
  allow a read-only mount only. A filesystem whose journal needs recovery
  (`needs_recovery`) is mounted read-only, because OchraOS cannot replay a journal yet.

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
- **Writing** (decided: clear the index). The first change to an indexed directory clears
  its index flag and rewrites every index block as an empty leaf block with its checksum
  tail. A bare index block read as a leaf has no tail, and `e2fsck` would report "directory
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
- **P4b**: writing:
  - allocation (bitmaps, flex_bg), creating and removing inodes;
  - extents (insert, split, truncate), directories (with the htree decision);
  - rename, link, symlink, setattr;
  - every checksum;
  - the not-clean flag;
  - host operation sequences checked by `e2fsck`, kernel write tests, `e2fsck -fn` and
    `debugfs` in CI.
- **P4c**:
  - `root=` (NVMe and SATA);
  - `/sbin/init` or `init=` from the ext4 root;
  - final tests: the stage 3 "Done when" boot.

## Decided (2026-12-12)

1. The fuzzing crates pin their own nightly (an exception to rule 7); `libfuzzer-sys` only
   there; the tool `cargo-fuzz`.
2. htree writes: clear the index flag (above).
3. Errors as Linux: `EBADMSG`, `EUCLEAN`, `EIO`.
4. The crate lives in `fs/ext4/`; three pitstops P4a, P4b, P4c.
