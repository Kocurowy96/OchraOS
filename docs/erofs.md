# EROFS (stage 3, P5)

EROFS is Linux's read-only filesystem for system images: a finished tree, packed once by
`mkfs.erofs` and never changed. OchraOS will use it for `/usr` in the Stable edition
(`docs/architecture.md`). The format follows Linux's `fs/erofs/` (checked in 6.12 and in
master of December 2026). erofs-utils (`mkfs.erofs`, `fsck.erofs`, `dump.erofs`) is the
independent judge.

Status: plan accepted 2026-12-23 (`docs/decisions.md`). P5a (everything but compression)
done, see "As built in P5a"; P5b (LZ4) is next.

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
  - two *compressed* layouts (P5b).
- **A directory** is a file whose blocks can each be read alone: entries of 12 bytes, then
  their names. The names are sorted through the whole directory, so a lookup is a binary
  search, first for the block and then inside it. `.` and `..` are ordinary entries and
  need not come first (`-` sorts before `.`).

## What is refused

| What | Error | Linux |
| --- | --- | --- |
| no magic, a block size or superblock Linux does not support, unknown incompatible features, a root that is not a directory | `EINVAL` | the same |
| something Linux knows and OchraOS does not read: compression settings, more than one device, compressed tails, fragments and shared data, 48-bit block numbers, a metadata box; an unknown inode format or layout | `EOPNOTSUPP`, with a line in the log | what Linux answers when it was built without that part, and for unknown inodes |
| a compressed file on a disk that mounts (until P5b) | `EOPNOTSUPP` for that file | the same without `CONFIG_EROFS_FS_ZIP` |
| the superblock's checksum does not match | `EBADMSG` | the same |
| an inconsistent structure | `EUCLEAN` | the same |
| a block past the end of the disk (an image cut short) | `EIO` | the same, when the disk refuses the read |

The LZ4 padding feature (`lz4_0padding`) does not refuse the mount: `mkfs.erofs` 1.7 sets it
on every image, also without a single compressed file.

Extended attributes are stepped over: the kernel has no system calls for them yet.

## Plan for P5b: LZ4

- An LZ4 decompressor of our own, in the crate and under its rules, with a fuzz target of
  its own, and the map from a file's bytes to its compressed blocks (`zmap.c`).
- A cache of the last decompressed extent. Without one, reading a file page by page would
  decompress a whole cluster again for each page.
- A limit on the memory a cluster may take, whatever the image says.
- Not planned: zstd, LZMA and deflate (on our libraries LZ4HC with 64 KiB clusters is as
  small as zstd, `docs/decisions.md`), fragments, dedupe, compressed tails, more than one
  device.
- The `rooterofs` boot test moves to an image with LZ4. Done when CI boots to a shell from
  it and every file is the same as on the host.

## Testing

- **On the host** (`fs/erofs/tests/images.rs`): images from `mkfs.erofs` compared with the
  files they were made from, name by name and byte by byte. The variants: compact and
  extended inodes, with and without inline data, chunks with both kinds of entries and
  with holes, blocks of 512 bytes to 4 KiB, no checksum; extended attributes, hard links,
  names on both sides of `.`, directories of up to 5000 files. An image made from a tar
  archive has device nodes and large owners, which would need root otherwise.
- **Damage**: every byte of three small images changed four ways, and the images cut off at
  every length; every bit of the superblock against its checksum; every feature bit.
- **Fuzzing** (`fs/erofs/fuzz/`, `cargo xtask fuzz erofs`): `image` (the bytes are an image)
  and `patches` (the bytes are changes to a valid one, without a checksum so they get past
  the superblock). Crashes become regression tests as for ext4.
- **In QEMU**: the disk `nvme2n3` (`xtask/src/erofs.rs`), made from the same files as the
  ext4 partition and the initramfs. `/checks/erofs` mounts it and compares the whole tree
  with `/`, and the `rooterofs` test boots from it. After every boot the disk must not
  have changed.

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
