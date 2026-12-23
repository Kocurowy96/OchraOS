// SPDX-License-Identifier: MIT OR Apache-2.0

//! The images the ext4 fuzzer starts from: small filesystems from `mkfs.ext4`.

use std::path::{Path, PathBuf};

use crate::Result;
use crate::ext4::{check, debugfs, e2fsprogs};

/// One filesystem made by mkfs.
struct Layout {
    name: &'static str,
    block_size: u32,
    inode_size: u32,
    features: &'static str,
    hash: &'static str,
    kilobytes: u64,
    inodes: u32,
    /// Files in `many/`, one-block pieces of `fragmented.bin`.
    many: usize,
    fragments: usize,
    journal: bool,
}

/// The UUID and hash seed of every image, so the seeds are the same on every run.
const UUID: &str = "4f434852-4100-4000-8000-0000000f0220";

const EXT4_FEATURES: &str = "none,ext_attr,dir_index,filetype,extent,flex_bg,sparse_super,\
large_file,huge_file,dir_nlink,extra_isize,metadata_csum";

/// The seeds: one per kind of filesystem, small enough for `-max_len`.
const SEEDS: &[Layout] = &[
    Layout {
        name: "ext2",
        block_size: 1024,
        inode_size: 128,
        features: "none,ext_attr,dir_index,filetype,sparse_super,large_file",
        hash: "legacy",
        kilobytes: 256,
        inodes: 128,
        many: 80,
        fragments: 20,
        journal: false,
    },
    Layout {
        name: "ext4-1k",
        block_size: 1024,
        inode_size: 256,
        features: EXT4_FEATURES,
        hash: "half_md4",
        kilobytes: 256,
        inodes: 128,
        many: 80,
        fragments: 30,
        journal: false,
    },
    Layout {
        name: "ext4-2k-crc16",
        block_size: 2048,
        inode_size: 256,
        features: "none,ext_attr,dir_index,filetype,extent,flex_bg,sparse_super,large_file,\
huge_file,dir_nlink,extra_isize,uninit_bg",
        hash: "tea",
        kilobytes: 512,
        inodes: 128,
        many: 80,
        fragments: 10,
        journal: false,
    },
    Layout {
        name: "ext4-4k-64bit",
        block_size: 4096,
        inode_size: 256,
        features: "none,ext_attr,dir_index,filetype,extent,64bit,flex_bg,sparse_super,\
large_file,huge_file,dir_nlink,extra_isize,metadata_csum,metadata_csum_seed",
        hash: "tea",
        kilobytes: 512,
        inodes: 64,
        many: 40,
        fragments: 8,
        journal: false,
    },
];

/// The base image of the `patches` and `writes` targets: everything at once, with a journal, an indexed directory
/// and an extent tree two levels deep.
const BASE: Layout = Layout {
    name: "base",
    block_size: 1024,
    inode_size: 256,
    features: "none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,64bit,\
flex_bg,sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum",
    hash: "half_md4",
    kilobytes: 3072,
    inodes: 512,
    many: 300,
    fragments: 400,
    journal: true,
};

/// The seeds: each one's name and image.
pub fn seeds(work: &Path) -> Result<Vec<(&'static str, PathBuf)>> {
    SEEDS
        .iter()
        .map(|layout| Ok((layout.name, make(work, layout)?)))
        .collect()
}

pub fn base_image(work: &Path) -> Result<PathBuf> {
    make(work, &BASE)
}

/// Makes the filesystem `layout` describes, with a fixed set of files; returns its path.
fn make(work: &Path, layout: &Layout) -> Result<PathBuf> {
    let dir = work.join("make").join(layout.name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    let files = dir.join("files");
    write_files(&files, layout)?;
    let stanza = format!(
        "\t\tinode_size = {}\n\t\thash_alg = {}\n",
        layout.inode_size, layout.hash
    );
    let types: String = ["ext2", "ext3", "ext4", "small", "floppy", "default"]
        .iter()
        .map(|kind| format!("\t{kind} = {{\n{stanza}\t}}\n"))
        .collect();
    let config = dir.join("mke2fs.conf");
    std::fs::write(&config, format!("[fs_types]\n{types}"))?;

    let image = dir.join("image");
    std::fs::File::create(&image)?.set_len(layout.kilobytes * 1024)?;
    let mut mkfs = e2fsprogs("mke2fs");
    mkfs.env("MKE2FS_CONFIG", &config)
        .args(["-q", "-F", "-t", "ext4"])
        .args(["-b", &layout.block_size.to_string()])
        .args(["-I", &layout.inode_size.to_string()])
        .args(["-N", &layout.inodes.to_string()])
        .args(["-O", layout.features])
        .args([
            "-E",
            &format!("lazy_itable_init=0,lazy_journal_init=0,hash_seed={UUID}"),
        ])
        .args(["-U", UUID]);
    if layout.journal {
        mkfs.args(["-J", "size=1"]);
    }
    mkfs.arg("-d").arg(&files).arg(&image);
    crate::run(&mut mkfs)?;

    // A device node, and xattrs in the inode and in a block.
    let big = dir.join("big-value");
    std::fs::write(&big, vec![b'v'; (layout.block_size as usize / 2).min(2000)])?;
    let commands = format!(
        "mknod chr c 1 3\n\
         ea_set /hello.txt user.color red\n\
         ea_set /dir security.label secret\n\
         ea_set -f {} /medium.bin user.big\n",
        big.display()
    );
    debugfs(&image, &dir.join("commands.debugfs"), &commands)?;
    // Index the larger directories (exit status 1: something changed), then check.
    let status = e2fsprogs("e2fsck")
        .args(["-f", "-y", "-D"])
        .arg(&image)
        .status()?;
    if !matches!(status.code(), Some(0 | 1)) {
        return Err(format!("e2fsck -fyD failed on the {} image ({status})", layout.name).into());
    }
    check(&image)?;
    Ok(image)
}

fn write_files(files: &Path, layout: &Layout) -> Result<()> {
    std::fs::create_dir_all(files.join("dir/nested"))?;
    std::fs::write(files.join("hello.txt"), "Hello, ext4!\n")?;
    std::fs::write(files.join("empty"), "")?;
    std::fs::write(files.join("medium.bin"), vec![b'm'; 20_000])?;
    std::fs::write(files.join("dir/nested/deep.txt"), "deep\n")?;
    std::os::unix::fs::symlink("hello.txt", files.join("link-fast"))?;
    let long_target = format!("dir/{}/deep.txt", "x".repeat(100));
    std::os::unix::fs::symlink(long_target, files.join("link-slow"))?;
    std::fs::create_dir(files.join("many"))?;
    for index in 0..layout.many {
        // Non-ASCII names too: signed and unsigned hashes differ on them.
        let name = if index % 3 == 0 {
            format!("zażółć-{index:04}")
        } else {
            format!("file-{index:04}")
        };
        std::fs::write(files.join("many").join(name), "")?;
    }
    // Pieces separated by holes: one extent each (mke2fs -d skips blocks of zeros).
    let block = layout.block_size as usize;
    let mut fragmented = vec![0; (2 * layout.fragments).saturating_sub(1) * block];
    for piece in 0..layout.fragments {
        fragmented[2 * piece * block..(2 * piece + 1) * block].fill(b'f');
    }
    std::fs::write(files.join("fragmented.bin"), fragmented)?;
    Ok(())
}
