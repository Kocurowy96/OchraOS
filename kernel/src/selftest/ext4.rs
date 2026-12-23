// SPDX-License-Identifier: GPL-2.0-only

//! Self-test of ext4 through the VFS, on the filesystem `cargo xtask` puts on partition 3
//! of the test disks (`xtask/src/ext4.rs`, whose names and constants this repeats; they
//! must change together). It is made from the same files as the initramfs, so mounted, it
//! must show what the root tmpfs shows: every name, type, mode, size, link target and byte.
//! Besides, `htree/` holds directories with a directory index; every name in them is looked
//! up through it. Changes are refused (`EROFS`), and so is mounting it as ext2 or ext3, or
//! for writing beside the read-only mount (`EBUSY`); a busy mount stays, and an unmount puts the directory under it back.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::errno::{EBUSY, EINVAL, ENOENT, EROFS};
use crate::fs::ext4;
use crate::vfs::{self, Credentials, InodeRef, NewMount, NewNode, Path, Unmount, Walk, mode};

/// Every timestamp in the filesystem (`TIME` in xtask).
const TIME: u64 = 1_764_547_200;
/// The files of `htree/many` and the links of `htree/links` (`MANY_FILES`, `LINKS`).
const MANY_FILES: usize = 5000;
const LINKS: usize = 10_000;
/// What `htree/target` holds (`TARGET_DATA`).
const TARGET_DATA: &[u8] = b"one inode, many names\n";
/// Names in the filesystem's root that the initramfs does not have.
const ONLY_ON_DISK: [&str; 2] = ["lost+found", "htree"];
/// Names in the root tmpfs that the initramfs does not have: the mount points `vfs::init`
/// makes when the initramfs lacks them.
const ONLY_IN_MEMORY: [&str; 4] = ["dev", "proc", "sys", "tmp"];
/// The partition this test mounts: the first NVMe test disk's (`/checks/ext4` takes SATA's).
const DEVICE: &str = "nvme0n1p3";
/// Where it is mounted, in `/tmp`.
const MOUNT_POINT: &str = "ext4-selftest";

/// `file-00042`, as `many_name` in xtask.
fn many_name(index: usize) -> String {
    format!("file-{index:05}")
}

/// `link-00042-xxx…` (200 bytes), as `link_name` in xtask.
fn link_name(index: usize) -> String {
    format!("{:x<200}", format!("link-{index:05}-"))
}

pub fn check_ext4() {
    let credentials = Credentials::root();
    let tmp = vfs::root()
        .walk("/tmp", Walk::Follow, &credentials)
        .expect("self-test ext4: /tmp");
    let at = tmp
        .create(MOUNT_POINT, NewNode::Directory, 0o755, &credentials)
        .expect("self-test ext4: a mount point in /tmp");
    let node = crate::block::find_node(DEVICE).expect("self-test ext4: no partition 3");
    let volume = ext4::mount(node.clone(), DEVICE, "ext4", true).expect("self-test ext4: mount");
    vfs::mount(
        &at,
        NewMount {
            root: volume.root,
            kind: "ext4",
            source: format!("/dev/{DEVICE}"),
            read_only: volume.read_only,
            superblock: Some(volume.superblock),
        },
    )
    .expect("self-test ext4: attaching it");
    drop(at);

    let mounted = tmp
        .walk(MOUNT_POINT, Walk::Follow, &credentials)
        .expect("self-test ext4: walking into it");
    assert_eq!(
        mounted.metadata().device,
        crate::file::device(u64::from(node.major), u64::from(node.minor)),
        "self-test ext4: st_dev is not the partition's"
    );
    // Booted without an initramfs (from the root disk), the root tmpfs is still empty here:
    // nothing to compare with.
    let compared = if vfs::is_executable("/init") {
        compare(mounted.inode(), vfs::root().inode(), "", true)
    } else {
        0
    };
    let looked_up = check_htree(&mounted, &credentials);
    check_read_only(&mounted, &credentials);

    // Mounting the device again gives the same volume, so the same inodes.
    let again = ext4::mount(node.clone(), DEVICE, "ext4", true)
        .expect("self-test ext4: second mount")
        .root;
    assert!(
        Arc::ptr_eq(&again, mounted.inode()),
        "self-test ext4: a second mount has inodes of its own"
    );
    drop(again);
    // One volume, one mode: not for writing while it is mounted read-only.
    assert_eq!(
        ext4::mount(node.clone(), DEVICE, "ext4", false).err(),
        Some(EBUSY),
        "self-test ext4: a writable mount beside a read-only one"
    );
    // Linux mounts it as ext4 only: it has extents, 64-bit block numbers and more.
    for kind in ["ext2", "ext3"] {
        assert_eq!(
            ext4::mount(node.clone(), DEVICE, kind, true).err(),
            Some(EINVAL),
            "self-test ext4: mounted as {kind}"
        );
    }

    // In use (another `Path` in it, as an open file would hold), it stays.
    let user = mounted.clone();
    assert_eq!(
        vfs::unmount(&mounted, Unmount::default()).err(),
        Some(EBUSY),
        "self-test ext4: unmounting while in use"
    );
    drop(user);
    vfs::unmount(&mounted, Unmount::default()).expect("self-test ext4: unmount");
    drop(mounted);
    let under = tmp
        .walk(MOUNT_POINT, Walk::Follow, &credentials)
        .expect("self-test ext4: the mount point after the unmount");
    assert_eq!(
        under.metadata().device,
        tmp.metadata().device,
        "self-test ext4: still mounted after the unmount"
    );
    drop(under);
    tmp.rmdir(MOUNT_POINT, &credentials)
        .expect("self-test ext4: removing the mount point");
    log::info!(
        "self-test ext4: ok ({compared} files the same as in the initramfs, \
         {looked_up} names found through directory indexes)"
    );
}

/// Every entry of the directory `inode`, past the cookies of `read_directory`.
fn entries(inode: &InodeRef, path: &str) -> Vec<vfs::DirectoryEntry> {
    let mut all = Vec::new();
    let mut after = 0;
    loop {
        let more = inode
            .read_directory(after, 1000)
            .unwrap_or_else(|error| panic!("self-test ext4: listing /{path}: errno {error}"));
        let Some(last) = more.last() else {
            return all;
        };
        assert!(
            last.cookie > after,
            "self-test ext4: /{path} lists backwards"
        );
        after = last.cookie;
        all.extend(more);
    }
}

/// The whole contents of the regular file `inode`.
fn contents(inode: &InodeRef, path: &str) -> Vec<u8> {
    let size = inode.metadata().size;
    let mut bytes = vec![0; size as usize];
    let cache = inode
        .page_cache()
        .unwrap_or_else(|| panic!("self-test ext4: /{path} has no page cache"));
    let count = cache
        .read(inode.as_ref(), 0, &mut bytes, size)
        .unwrap_or_else(|error| panic!("self-test ext4: reading /{path}: errno {error}"));
    assert_eq!(count as u64, size, "self-test ext4: reading /{path}");
    bytes
}

/// Compares `disk` (from ext4) with `memory` (the same file in the root tmpfs), and below
/// it if it is a directory; returns how many files were compared. `top`: the roots, where
/// the two differ by [`ONLY_ON_DISK`] and [`ONLY_IN_MEMORY`].
fn compare(disk: &InodeRef, memory: &InodeRef, path: &str, top: bool) -> usize {
    let on_disk = disk.metadata();
    let in_memory = memory.metadata();
    assert_eq!(
        on_disk.mode, in_memory.mode,
        "self-test ext4: mode of /{path}"
    );
    assert_eq!(
        (on_disk.user, on_disk.group),
        (0, 0),
        "self-test ext4: owner of /{path}"
    );
    for (what, time) in [
        ("accessed", on_disk.accessed),
        ("modified", on_disk.modified),
        ("changed", on_disk.changed),
    ] {
        assert_eq!(
            (time.seconds, time.nanoseconds),
            (TIME, 0),
            "self-test ext4: {what} time of /{path}"
        );
    }
    match on_disk.file_type() {
        mode::REGULAR => {
            assert_eq!(
                on_disk.size, in_memory.size,
                "self-test ext4: size of /{path}"
            );
            assert_eq!(on_disk.links, 1, "self-test ext4: links of /{path}");
            assert!(
                contents(disk, path) == contents(memory, path),
                "self-test ext4: the contents of /{path} differ"
            );
            1
        }
        mode::SYMLINK => {
            assert_eq!(
                disk.readlink(),
                memory.readlink(),
                "self-test ext4: the target of /{path}"
            );
            assert_eq!(
                on_disk.size, in_memory.size,
                "self-test ext4: size of /{path}"
            );
            1
        }
        mode::DIRECTORY => {
            let mut compared = 1;
            let mut subdirectories = 0;
            let listed = entries(disk, path);
            for entry in &listed {
                let name = entry.name.as_str();
                let child = format!("{path}{name}");
                let found = disk
                    .lookup(name)
                    .unwrap_or_else(|error| panic!("self-test ext4: /{child}: errno {error}"));
                let metadata = found.metadata();
                assert_eq!(
                    (entry.inode, entry.kind),
                    (metadata.inode, metadata.directory_type()),
                    "self-test ext4: the entry of /{child}"
                );
                subdirectories += usize::from(metadata.is_directory());
                if top && ONLY_ON_DISK.contains(&name) {
                    continue;
                }
                let other = memory.lookup(name).unwrap_or_else(|error| {
                    panic!("self-test ext4: /{child} is not in the initramfs (errno {error})")
                });
                compared += compare(&found, &other, &format!("{child}/"), false);
            }
            assert_eq!(
                on_disk.links as usize,
                2 + subdirectories,
                "self-test ext4: links of the directory /{path}"
            );
            // And nothing is missing: the initramfs has no name that ext4 lacks.
            for entry in entries(memory, path) {
                let name = entry.name.as_str();
                assert!(
                    listed.iter().any(|on_disk| on_disk.name == name)
                        || (top && ONLY_IN_MEMORY.contains(&name)),
                    "self-test ext4: /{path}{name} is not on the disk"
                );
            }
            compared
        }
        other => panic!("self-test ext4: /{path} has the type {other:o}"),
    }
}

/// The indexed directories of `htree/`: each name is found, and listed, once; names that
/// are not there are not found. Returns how many names were looked up.
fn check_htree(mounted: &Path, credentials: &Credentials) -> usize {
    let walk = |path: &str| {
        mounted
            .walk(path, Walk::Follow, credentials)
            .unwrap_or_else(|error| panic!("self-test ext4: {path}: errno {error}"))
    };
    let target = walk("htree/target");
    let target_inode = target.metadata().inode;
    assert_eq!(
        target.metadata().links as usize,
        LINKS + 1,
        "self-test ext4: links of htree/target"
    );
    assert!(
        contents(target.inode(), "htree/target") == TARGET_DATA,
        "self-test ext4: the contents of htree/target"
    );

    // `inode` of each name, by `Inode::lookup` (a walk would also fill the dentry cache).
    let lookup = |directory: &Path, name: &str| {
        directory
            .inode()
            .lookup(name)
            .map(|inode| inode.metadata().inode)
    };

    let many = walk("htree/many");
    let mut numbers = Vec::with_capacity(MANY_FILES);
    for index in 0..MANY_FILES {
        let name = many_name(index);
        let number = lookup(&many, &name)
            .unwrap_or_else(|error| panic!("self-test ext4: htree/many/{name}: errno {error}"));
        numbers.push(number);
    }
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(
        numbers.len(),
        MANY_FILES,
        "self-test ext4: files sharing inodes"
    );
    for name in ["file-05000", "file-0000", "file-000000", "File-00000"] {
        assert_eq!(
            lookup(&many, name).err(),
            Some(ENOENT),
            "self-test ext4: htree/many/{name} was found"
        );
    }
    let listed = entries(many.inode(), "htree/many/");
    assert_eq!(
        listed.len(),
        MANY_FILES,
        "self-test ext4: listing htree/many"
    );

    let links = walk("htree/links");
    for index in 0..LINKS {
        let name = link_name(index);
        assert_eq!(
            lookup(&links, &name),
            Ok(target_inode),
            "self-test ext4: link {index} in htree/links"
        );
    }
    let mut seen = vec![false; LINKS];
    for entry in entries(links.inode(), "htree/links/") {
        let index: usize = entry.name[5..10].parse().expect("a link's number");
        assert!(
            entry.name == link_name(index) && !seen[index] && entry.inode == target_inode,
            "self-test ext4: listing htree/links: {}",
            entry.name
        );
        seen[index] = true;
    }
    assert!(
        seen.iter().all(|seen| *seen),
        "self-test ext4: htree/links lists too few"
    );
    let mut longer = link_name(0);
    longer.push('x');
    let mut shorter = link_name(LINKS - 1);
    shorter.pop();
    for name in [longer, shorter, link_name(LINKS)] {
        assert_eq!(
            lookup(&links, &name).err(),
            Some(ENOENT),
            "self-test ext4: htree/links/{name} was found"
        );
    }
    MANY_FILES + LINKS
}

/// Nothing may change on the read-only mount.
fn check_read_only(mounted: &Path, credentials: &Credentials) {
    let htree = mounted
        .walk("htree", Walk::Follow, credentials)
        .expect("self-test ext4: htree");
    let refused = [
        (
            "create",
            htree
                .create("new", NewNode::Directory, 0o755, credentials)
                .err(),
        ),
        ("unlink", htree.unlink("target", credentials).err()),
        ("rmdir", htree.rmdir("many", credentials).err()),
    ];
    for (what, error) in refused {
        assert_eq!(
            error,
            Some(EROFS),
            "self-test ext4: {what} on a read-only mount"
        );
    }
}
