// SPDX-License-Identifier: GPL-2.0-only

//! Self-test of `root=` (`fs::root`): every form Linux's `early_lookup_bdev` takes, on
//! made-up devices and on the test disks, whose partitions each have a GUID of their own
//! (`xtask/src/disk.rs`), and the texts it must refuse.

use alloc::string::String;
use alloc::vec::Vec;

use crate::block::{self, PartitionInfo};
use crate::errno::{EINVAL, ENODEV, ENXIO, Errno};
use crate::fs::root::{Candidate, lookup, options};

/// What `lookup` gives: a major and minor number, or an error.
type Found = Result<(u32, u32), Errno>;

/// `root=`: the parser on its own, then on the test disks.
pub fn check_root() {
    check_options();
    check_made_up();
    check_test_disks();
    log::info!("self-test root: ok");
}

/// `ro` is the default; the last of `ro` and `rw` counts.
fn check_options() {
    let given = options("console=ttyS0 root=PARTUUID=ab rw rootfstype=ext4,ext2 rootwait");
    assert_eq!(
        (given.root, given.types, given.read_only),
        ("PARTUUID=ab", Some("ext4,ext2"), false)
    );
    let given = options("rw quiet ro");
    assert_eq!((given.root, given.types, given.read_only), ("", None, true));
}

/// Two disks of two partitions each; the second disk's GUIDs start like the first's.
fn check_made_up() {
    let entry = |disk: &str, number: u32, uuid: &str, label: &str| PartitionInfo {
        disk: String::from(disk),
        number,
        uuid: String::from(uuid),
        label: String::from(label),
    };
    let entries = [
        entry("vda", 1, "0fc63daf-8483-4772-8e79-3d69d8477de4", "boot"),
        entry("vda", 2, "a1b2c3d4-0000-4000-8000-000000000002", "root"),
        entry("vdb", 1, "a1b2c3d4-0000-4000-8000-000000000011", "root"),
        entry("vdb", 2, "a1b2c3d4-0000-4000-8000-000000000012", "data"),
    ];
    let devices = [
        Candidate {
            name: "vda",
            number: (254, 0),
            partition: None,
        },
        Candidate {
            name: "vda1",
            number: (254, 1),
            partition: Some(&entries[0]),
        },
        Candidate {
            name: "vda2",
            number: (254, 2),
            partition: Some(&entries[1]),
        },
        Candidate {
            name: "vdb",
            number: (254, 16),
            partition: None,
        },
        Candidate {
            name: "vdb1",
            number: (254, 17),
            partition: Some(&entries[2]),
        },
        Candidate {
            name: "vdb2",
            number: (254, 18),
            partition: Some(&entries[3]),
        },
    ];
    let cases: [(&str, Found); 27] = [
        // Names in /dev, partitions and whole disks.
        ("/dev/vda2", Ok((254, 2))),
        ("/dev/vdb", Ok((254, 16))),
        ("/dev/vdc", Err(ENODEV)),
        ("/dev/", Err(ENODEV)),
        // PARTUUID: any case, the beginning is enough, the first match wins.
        (
            "PARTUUID=a1b2c3d4-0000-4000-8000-000000000012",
            Ok((254, 18)),
        ),
        (
            "PARTUUID=A1B2C3D4-0000-4000-8000-000000000012",
            Ok((254, 18)),
        ),
        ("PARTUUID=0fc63daf", Ok((254, 1))),
        ("PARTUUID=a1b2c3d4", Ok((254, 2))),
        (
            "PARTUUID=a1b2c3d4-0000-4000-8000-0000000000123",
            Err(ENODEV),
        ),
        ("PARTUUID=ffffffff-0000-4000-8000-000000000002", Err(ENODEV)),
        ("PARTUUID=", Err(EINVAL)),
        // PARTNROFF: another partition of the same disk, never of another disk.
        (
            "PARTUUID=a1b2c3d4-0000-4000-8000-000000000002/PARTNROFF=-1",
            Ok((254, 1)),
        ),
        (
            "PARTUUID=a1b2c3d4-0000-4000-8000-000000000011/PARTNROFF=1",
            Ok((254, 18)),
        ),
        (
            "PARTUUID=a1b2c3d4-0000-4000-8000-000000000002/PARTNROFF=1",
            Err(ENXIO),
        ),
        (
            "PARTUUID=a1b2c3d4-0000-4000-8000-000000000002/PARTNROFF=x",
            Err(EINVAL),
        ),
        ("PARTUUID=a1b2c3d4/OFFSET=1", Err(EINVAL)),
        // PARTLABEL: exactly, the first match wins.
        ("PARTLABEL=root", Ok((254, 2))),
        ("PARTLABEL=data", Ok((254, 18))),
        ("PARTLABEL=Root", Err(ENODEV)),
        // Numbers, taken as they are: decimal pairs, or a dev_t in hex.
        ("259:3", Ok((259, 3))),
        ("8:35", Ok((8, 35))),
        ("0803", Ok((8, 3))),
        ("0x10303", Ok((259, 3))),
        ("", Ok((0, 0))),
        ("4096:0", Err(EINVAL)),
        ("8:3x", Err(EINVAL)),
        // A filesystem UUID is not a device for the kernel.
        ("UUID=1234-5678", Err(EINVAL)),
    ];
    for (root, expected) in cases {
        assert_eq!(
            lookup(root, &devices),
            expected,
            "self-test root: root={root}"
        );
    }
}

/// The test disks: the GUIDs `xtask/src/disk.rs` gives them, as Linux writes GUIDs.
fn check_test_disks() {
    let nodes = block::nodes();
    let devices: Vec<Candidate> = nodes
        .iter()
        .map(|node| Candidate {
            name: node.device.name(),
            number: (node.major, node.minor),
            partition: node.partition.as_ref(),
        })
        .collect();
    let cases = [
        ("PARTUUID=4f434852-4100-4000-8000-000000000003", (259, 3)),
        ("PARTUUID=4F434852-4100-4000-8000-000000000013", (259, 7)),
        ("PARTUUID=4f434852-4100-4000-8000-000000000023", (8, 19)),
        ("PARTUUID=4f434852-4100-4000-8000-000000000033", (8, 35)),
        (
            "PARTUUID=4f434852-4100-4000-8000-000000000033/PARTNROFF=-2",
            (8, 33),
        ),
        ("PARTLABEL=ochra-root", (259, 3)),
        ("/dev/sdc3", (8, 35)),
        ("/dev/nvme2n1", (259, 9)),
    ];
    for (root, expected) in cases {
        assert_eq!(
            lookup(root, &devices),
            Ok(expected),
            "self-test root: root={root} on the test disks"
        );
    }
}
