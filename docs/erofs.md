# EROFS (stage 3, P5)

EROFS is Linux's read-only filesystem for system images: a finished tree, packed once by
`mkfs.erofs` and never changed. OchraOS will use it for `/usr` in the Stable edition
(`docs/architecture.md`). The format follows Linux's `fs/erofs/` (6.12, and all but the
compressed layouts also in master of December 2026). erofs-utils (`mkfs.erofs`,
`fsck.erofs`, `dump.erofs`) is the independent judge.

Status: done, in two parts: P5a (everything but compression, see "As built in P5a") and P5b
(LZ4, see "As built in P5b"). The plan was accepted on 2026-12-23 (`docs/decisions.md`).

## Shape

As ext4's (`docs/ext4.md`): the format is a crate, `ochra-erofs` in `fs/erofs/`, with the
same rules (`no_std`, no `unsafe`, no panics, no dependencies, fuzzed on the host), and
`kernel/src/fs/erofs.rs` connects it to the VFS and the block cache. The section "Parsing
untrusted images" there holds here too: every field is checked before use, and damage is
an error for that one operation.

## The format in short

- **The superblock** is at byte 1024 of the disk. It says how large a block is (512 bytes to
  4 KiB), where the metadata starts and which inode is the root. It is the only structure
  with a checksum (crc32c): for the rest, EROFS relies on the device below it (dm-verity).
- **An inode's number (nid) is its place.** The inode stands 32 × nid bytes into the
  metadata, so there is no table to look it up in. A *compact* inode takes 32 bytes: its
  owners have 16 bits, and its time is the superblock's plus an offset. An *extended* one
  takes 64 and has both in full. Its extended attributes follow it.
- **Where a file's data is** depends on the inode's layout:
  - *plain*: in consecutive blocks;
  - *inline*: the same, but the last, partly filled block stands right behind the inode.
    So a small file, a short directory or a symlink is read together with its inode;
  - *chunks*: a list of equal pieces, each anywhere on the disk, or a hole;
  - two *compressed* layouts, which differ in the form of their index (next section).
- **A directory** is a file whose blocks can each be read alone: entries of 12 bytes, then
  their names. The names are sorted through the whole directory, so a lookup is a binary
  search, first for the block and then inside it. `.` and `..` are ordinary entries and
  need not come first (`-` sorts before `.`).

## Compressed files

`mkfs.erofs` compresses a file in pieces, so that a read in its middle need not start at its
beginning. It fits as much of the file as it can into a fixed number of blocks on the disk
(one, or more with `-C`), and starts the next piece where that ended:

```
file       |----- extent 0 -----|--- extent 1 ---|------- extent 2 -------|--
clusters   |       |       |       |       |       |       |       |       |
index       head 0  in, 1   head n  in, 1   head m  in, 1   in, 2   head k
disk       | block | block | block | block |
             0       1       2       3
```

- An **extent** (Linux: the logical side of a *pcluster*) is such a piece. It starts at any
  byte of the file; its compressed data starts at a block.
- A **cluster** (*lcluster*) is a piece of the file as long as a block. The index behind the
  inode has an entry for each. *Head*: an extent starts in this cluster, at this byte, and its
  data is at that block. *Inside*: the head is so many clusters back.
- **To read a byte**, take its cluster's entry, go back to the head, and on to the next head,
  which is where the extent ends. Then decompress the extent, whole.
- Where compressed data may take more than one block, the first entry behind a head has the
  number of blocks instead of the distance.
- An extent LZ4 cannot make smaller is stored as it is, in one block.
- **The full index** has 8 bytes an entry. **The compact one**, the default, has 2 or 4: 16 or
  2 entries share one block number, and the blocks of the others follow from it, because a
  file's data is in consecutive blocks.
- **LZ4 data does not fill its blocks up.** The zeros are in front of it (the LZ4 padding
  feature), so it ends where the block ends. Before Linux 5.4 they were behind it; those
  images are read too.

**LZ4** itself is a list of sequences: some bytes as they are, then a reference to bytes that
occurred before, "so far back, so long". `lz4.rs` has the details.

## What is refused

| What | Error | Linux |
| --- | --- | --- |
| no magic, a block size or superblock Linux does not support, unknown incompatible features, a root that is not a directory | `EINVAL` | the same |
| something Linux knows and OchraOS does not read: zstd, LZMA and deflate, more than one device, compressed tails, fragments and shared data, 48-bit block numbers, a metadata box; an unknown inode format or layout | `EOPNOTSUPP`, with a line in the log | what Linux answers when it was built without that part, and for unknown inodes |
| a file with a fragment or a compressed tail although the superblock does not have the feature, or with clusters larger than a block | `EOPNOTSUPP` for that file | reads it; no `mkfs.erofs` makes such an image |
| an extent of more than 12 MiB, or of more than 1 MiB compressed | `EOPNOTSUPP` for that file | the same |
| the superblock's checksum does not match | `EBADMSG` | the same |
| an inconsistent structure | `EUCLEAN` | the same |
| a block past the end of the disk (an image cut short) | `EIO` | the same, when the disk refuses the read |

Extended attributes are stepped over: the kernel has no system calls for them yet.

## Testing

- **On the host** (`fs/erofs/tests/images.rs`): images from `mkfs.erofs` compared with the
  files they were made from, name by name and byte by byte. The variants: compact and
  extended inodes, with and without inline data, chunks with both kinds of entries and
  with holes, blocks of 512 bytes to 4 KiB, no checksum; extended attributes, hard links,
  names on both sides of `.`, directories of up to 5000 files. An image made from a tar
  archive has device nodes and large owners, which would need root otherwise.
- **LZ4 on the host**: six more variants of the same tree, with compressed data of one block
  to 1 MiB, both forms of the index, and blocks of 512 bytes to 4 KiB. The extents of three
  files are compared with those `dump.erofs` finds. The decompressor is also compared with a
  second one that moves one byte at a time (`tests/walk/lz4.rs`), on every length and distance
  around the format's limits.
- **Damage**: every byte of six small images changed four ways, and the images cut off at
  every length; every bit of the superblock against its checksum; every feature bit; every
  compression option and algorithm. Where a changed option still reads, the bytes must be
  right.
- **Fuzzing** (`fs/erofs/fuzz/`, `cargo xtask fuzz erofs`): `image` (the bytes are an image)
  and `patches` (the bytes are changes to a valid one with compressed files, without a
  checksum so they get past the superblock); `lz4` (the bytes are LZ4 data, and both
  decompressors must agree). Crashes become regression tests as for ext4.
- **In QEMU**: the disk `nvme2n3` (`xtask/src/erofs.rs`), made from the same files as the
  ext4 partition and the initramfs, with LZ4HC in up to 64 KiB. `/checks/erofs` mounts it and
  compares the whole tree with `/`, byte by byte, also with several processes at once; the
  `rooterofs` test boots from it to a shell. After every boot the disk must not have changed.

What `mkfs.erofs` 1.7 (CI) cannot make: a compact index with blocks under 4 KiB (its source
gives up on the index and writes the image all the same). That one variant is checked only with a later
version, so on the owner's machine. Its full index comes with LZ4 data in the old form, later
versions' with the new one, so each is checked in one of the two places.

## As built in P5a

- **Always read-only, as on Linux.** A mount for writing succeeds and is read-only (`ro` in
  `/proc/mounts`), so `root=… rw` works too. Linux still opens the device for writing first,
  so a disk that may not be written is `EACCES`; and a disk already mounted cannot be
  mounted for writing as well (`EBUSY`), only read-only. `fsync` is `EINVAL`: Linux's EROFS
  has no such operation.
- **No lock around the volume.** Nothing on the disk changes, so any number of tasks read at
  once; ext4 lets one in at a time. Only the table of inodes in use has a lock, held for a
  lookup and never while reading. Two tasks may read the same inode at once; the first to
  put it into the table wins, so hard links share one page cache.
- **Directory cookies** are byte offsets into the directory, as Linux's: where the next
  entry starts.
- **Times.** EROFS has one time per file, which stands for all three. `mkfs.erofs` drops the
  nanoseconds of a file it gives a compact inode.
- **`root=`** tries EROFS after ext3, ext2 and ext4 when `rootfstype=` is not given.

## As built in P5b

- **What is kept.** A program is read page by page, and an extent has dozens of pages: the 64
  pages of BusyBox are in 3 extents. So the volume keeps the extents it decompressed last, up
  to 4 MiB of them (`Recent` in `fs/erofs/src/cache.rs`, `Extents` in
  `kernel/src/fs/erofs.rs`). Linux puts all pages of an extent into the page cache instead;
  that needs no second copy, and can replace this when the page cache reads ahead.
- **Memory has a limit**, whatever the image says. An extent has at most 12 MiB, 1 MiB
  compressed (Linux's limits), and never more than 255 times its data, the most LZ4 can do;
  that is checked before there is memory for it. A volume decompresses one extent at a time,
  so more readers do not take more memory. When there is none, the read is `ENOMEM`.
- **One at a time** also means that tasks that want the same extent (a program several
  processes start) wait for the first and use its result. Reads that find their extent kept do
  not wait.
- **The index is not trusted.** Every step back goes to an earlier cluster, and the search for
  the head and the end stops after 12 MiB, so an index that leads in circles or nowhere is an
  error, not a hang.
- **The LZ4 padding feature** alone does not refuse the mount or mean anything:
  `mkfs.erofs` 1.7 sets it on every image, also without a single compressed file.
- **Not planned:** zstd, LZMA and deflate (on our libraries LZ4HC with 64 KiB is as small as
  zstd, `docs/decisions.md`), fragments, shared data, compressed tails, more than one device.
