// SPDX-License-Identifier: GPL-2.0-only

//! The root filesystem from a disk, as Linux's `prepare_namespace` mounts it
//! (`init/do_mounts.c`).
//!
//! When the initramfs has no `/init` (or no initramfs was loaded), the kernel mounts the
//! filesystem that `root=` names in place of the initramfs's tmpfs, and starts init from
//! it (`main.rs`). With an `/init` in the initramfs, `root=` is left to that program, as
//! on Linux.
//!
//! `root=` takes the forms Linux's kernel knows (`early_lookup_bdev`):
//! - `/dev/nvme0n1p3`: the device of that name;
//! - `PARTUUID=<guid>`: the partition whose GPT entry has this unique GUID, in any case;
//!   like Linux, the beginning of a GUID is enough. With `/PARTNROFF=<n>` after it: the
//!   partition `n` numbers further on the same disk;
//! - `PARTLABEL=<name>`: the partition with this name in its GPT entry;
//! - `259:3`: a major and a minor number, in decimal; or Linux's old `dev_t` in hex
//!   (`0803` is 8:3). A number is taken as it is, whether or not such a device exists.
//!
//! `UUID=` (a filesystem's UUID) is not one of them: on Linux an initramfs resolves it
//! (`blkid`), and the kernel says so when it is given.
//!
//! The other options: `rootfstype=` (filesystem types to try, separated by commas), `ro`
//! (the default) and `rw`, and `rootwait`, which changes nothing here: every disk is found
//! before init starts, so there is nothing to wait for.
//!
//! A root that cannot be mounted ends in a panic, after the messages Linux prints and a
//! list of every disk and partition with its PARTUUID, so the right `root=` can be read off
//! the screen.

use alloc::string::String;
use alloc::vec::Vec;

use log::{info, warn};

use crate::block::{self, PartitionInfo};
use crate::errno::{EACCES, EINVAL, ENODEV, ENXIO, Errno};
use crate::fs::ext4;
use crate::vfs::{self, NewMount};

/// The filesystems on block devices, in the order Linux registers them (its ext4 driver
/// serves ext3 and ext2 too): what is tried when `rootfstype=` is not given.
const FILESYSTEMS: [&str; 3] = ["ext3", "ext2", "ext4"];

/// What the kernel command line says about the root.
pub struct Options<'a> {
    /// `root=`, empty if not given.
    pub root: &'a str,
    /// `rootfstype=`.
    pub types: Option<&'a str>,
    /// `ro` (the default) or `rw`, whichever comes last.
    pub read_only: bool,
}

/// Reads the root options from the kernel command line.
pub fn options(command_line: &str) -> Options<'_> {
    let mut options = Options {
        root: "",
        types: None,
        read_only: true,
    };
    for argument in command_line.split_whitespace() {
        match argument {
            "ro" => options.read_only = true,
            "rw" => options.read_only = false,
            _ => {
                if let Some(root) = argument.strip_prefix("root=") {
                    options.root = root;
                } else if let Some(types) = argument.strip_prefix("rootfstype=") {
                    options.types = Some(types);
                }
            }
        }
    }
    options
}

/// A block device as `root=` sees it.
pub struct Candidate<'a> {
    /// Its name in `/dev`.
    pub name: &'a str,
    /// Major and minor number.
    pub number: (u32, u32),
    pub partition: Option<&'a PartitionInfo>,
}

/// The device number `root` stands for (Linux's `early_lookup_bdev`), among `devices`.
/// `EINVAL` when it is none of the forms above; `ENODEV` or `ENXIO` when no device matches.
pub fn lookup(root: &str, devices: &[Candidate]) -> Result<(u32, u32), Errno> {
    if let Some(uuid) = root.strip_prefix("PARTUUID=") {
        by_partuuid(uuid, devices)
    } else if let Some(label) = root.strip_prefix("PARTLABEL=") {
        devices
            .iter()
            .find(|device| device.partition.is_some_and(|entry| entry.label == label))
            .map(|device| device.number)
            .ok_or(ENODEV)
    } else if let Some(name) = root.strip_prefix("/dev/") {
        devices
            .iter()
            .find(|device| device.name == name)
            .map(|device| device.number)
            .ok_or(ENODEV)
    } else {
        by_number(root)
    }
}

/// `PARTUUID=<guid>[/PARTNROFF=<n>]` (Linux's `devt_from_partuuid`).
fn by_partuuid(text: &str, devices: &[Candidate]) -> Result<(u32, u32), Errno> {
    let (uuid, offset) = match text.split_once('/') {
        Some((uuid, rest)) => {
            let offset = rest
                .strip_prefix("PARTNROFF=")
                .and_then(|offset| offset.parse::<i32>().ok())
                .ok_or(EINVAL)?;
            (uuid, offset)
        }
        None => (text, 0),
    };
    if uuid.is_empty() {
        return Err(EINVAL);
    }
    // As Linux's `strncasecmp` over the length given: the beginning is enough.
    let matching = |device: &&Candidate| {
        device.partition.is_some_and(|entry| {
            entry
                .uuid
                .get(..uuid.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(uuid))
        })
    };
    let found = devices.iter().find(matching).ok_or(ENODEV)?;
    let count = devices.iter().filter(matching).count();
    if count > 1 {
        // Linux takes the first one too, but says nothing.
        warn!(
            "root=PARTUUID={uuid}: {count} partitions match; using the first, {}",
            found.name
        );
    }
    let Some(entry) = found.partition else {
        return Err(ENODEV);
    };
    if offset == 0 {
        return Ok(found.number);
    }
    let wanted = i64::from(entry.number) + i64::from(offset);
    devices
        .iter()
        .find(|device| {
            device
                .partition
                .is_some_and(|other| other.disk == entry.disk && i64::from(other.number) == wanted)
        })
        .map(|device| device.number)
        .ok_or(ENXIO)
}

/// `major:minor` in decimal, or a `dev_t` in hex (Linux's `devt_from_devnum`).
fn by_number(text: &str) -> Result<(u32, u32), Errno> {
    if let Some((major, minor)) = text.split_once(':') {
        let decimal = |digits: &str| {
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            digits.parse::<u32>().ok()
        };
        let (major, minor) = (decimal(major).ok_or(EINVAL)?, decimal(minor).ok_or(EINVAL)?);
        // `MKDEV` keeps 12 bits of the major and 20 of the minor; Linux refuses more.
        if major >= 1 << 12 || minor >= 1 << 20 {
            return Err(EINVAL);
        }
        return Ok((major, minor));
    }
    // `simple_strtoul(text, 16)`: an optional `0x`, hex digits, nothing after them. Like
    // Linux, an empty text is 0 (no device), and too many digits wrap around.
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    let mut value: u64 = 0;
    for byte in digits.bytes() {
        let digit = char::from(byte).to_digit(16).ok_or(EINVAL)?;
        value = value.wrapping_mul(16).wrapping_add(u64::from(digit));
    }
    // `new_decode_dev` of the low 32 bits.
    let value = value as u32;
    Ok((
        (value & 0xf_ff00) >> 8,
        (value & 0xff) | ((value >> 12) & 0xf_ff00),
    ))
}

/// Mounts the root that `options` name and makes it `/` (Linux's `mount_root_generic`):
/// each filesystem type in turn; for writing first if `rw` was given, then read-only (a
/// disk that may not be written, `EACCES`, so mounts read-only, as on Linux). Panics when
/// nothing mounts, as Linux does.
pub fn mount_root(options: &Options) {
    let nodes = block::nodes();
    let candidates: Vec<Candidate> = nodes
        .iter()
        .map(|node| Candidate {
            name: node.device.name(),
            number: (node.major, node.minor),
            partition: node.partition.as_ref(),
        })
        .collect();
    // Linux goes on with device number 0 when `root=` names nothing, and fails to open it.
    let number = lookup(options.root, &candidates).unwrap_or((0, 0));
    drop(candidates);
    let block = alloc::format!("unknown-block({},{})", number.0, number.1);
    let types: Vec<&str> = match options.types {
        Some(types) => types.split(',').filter(|kind| !kind.is_empty()).collect(),
        None => FILESYSTEMS.to_vec(),
    };

    let mut read_only = options.read_only;
    loop {
        for kind in &types {
            match mount_as(number, kind, read_only) {
                Ok(()) => return,
                Err(EACCES | EINVAL) => continue,
                Err(error) => {
                    // Opening the device failed (or the type is unknown): no use trying more.
                    warn!(
                        "VFS: Cannot open root device \"{}\" or {block}: error -{error}",
                        options.root
                    );
                    if options.root.starts_with("UUID=") {
                        warn!(
                            "VFS: root=UUID= names a filesystem, which an initramfs resolves \
                             (as on Linux); use root=PARTUUID="
                        );
                    }
                    warn!(
                        "Please append a correct \"root=\" boot option; here are the available \
                         partitions:"
                    );
                    list_partitions(&nodes);
                    warn!("List of all bdev filesystems:");
                    for kind in FILESYSTEMS {
                        warn!(" {kind}");
                    }
                    panic!("VFS: Unable to mount root fs on {block}");
                }
            }
        }
        if read_only {
            break;
        }
        read_only = true;
    }
    warn!("List of all partitions:");
    list_partitions(&nodes);
    let tried: String = types.iter().map(|kind| alloc::format!(" {kind}")).collect();
    warn!("No filesystem could mount root, tried: {tried}");
    panic!(
        "VFS: Unable to mount root fs on \"{}\" or {block}",
        options.root
    );
}

/// Mounts the device `number` as `kind` and makes it the root (Linux's `do_mount_root`).
fn mount_as(number: (u32, u32), kind: &str, read_only: bool) -> Result<(), Errno> {
    let kind = *FILESYSTEMS
        .iter()
        .find(|known| **known == kind)
        .ok_or(ENODEV)?;
    let node = block::find_number(number.0, number.1).ok_or(ENXIO)?;
    let name = String::from(node.device.name());
    let mounted = ext4::mount(node, &name, kind, read_only)?;
    info!(
        "VFS: Mounted root ({kind} filesystem){} on device {}:{}.",
        if mounted.read_only { " readonly" } else { "" },
        number.0,
        number.1
    );
    // As on Linux, the root's source is the device file it mounts from, `/dev/root`.
    let lost = vfs::replace_root(NewMount {
        root: mounted.root,
        kind,
        source: String::from("/dev/root"),
        read_only: mounted.read_only,
        superblock: Some(mounted.superblock),
    });
    for (at, error) in lost {
        warn!("vfs: the root filesystem has no {at} to mount on (errno {error})");
    }
    Ok(())
}

/// Every disk and partition, as Linux's `printk_all_partitions`: the device number (in hex,
/// `0803`, or `103:00003` when a part is over 255), the size in KiB, the name, and a
/// partition's PARTUUID; a disk's driver.
fn list_partitions(nodes: &[alloc::sync::Arc<block::Node>]) {
    for node in nodes {
        let number = if node.major <= 0xff && node.minor <= 0xff {
            alloc::format!("{:02x}{:02x}", node.major, node.minor)
        } else {
            alloc::format!("{:03x}:{:05x}", node.major, node.minor)
        };
        let kib = node.device.blocks() * u64::from(node.device.block_size()) / 1024;
        let name = node.device.name();
        match &node.partition {
            Some(entry) => warn!("  {number} {kib:>10} {name} {}", entry.uuid),
            None => {
                let driver = if name.starts_with("nvme") {
                    "nvme"
                } else {
                    "sd"
                };
                warn!("{number} {kib:>10} {name}  driver: {driver}");
            }
        }
    }
}
