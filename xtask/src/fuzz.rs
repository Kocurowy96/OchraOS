// SPDX-License-Identifier: MIT OR Apache-2.0

//! `cargo xtask fuzz`: fuzzes the ext4 parser (`fs/ext4/fuzz/`, `docs/ext4.md`).
//!
//! A fuzzer feeds a program millions of generated inputs and keeps those that reach new
//! code, mutating them further; libFuzzer does this inside the process, guided by
//! instrumentation the compiler adds (which needs the nightly pinned in
//! `fs/ext4/fuzz/rust-toolchain.toml`). Any panic is a crash, saved as a file.
//!
//! This command makes the seeds (small filesystems from `mkfs.ext4`, so the fuzzer starts
//! from valid images) and the base image of the `patches` and `writes` targets, then runs
//! each target for a while. A crash becomes a regression test of the ordinary `cargo test` with
//! `--regression`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::ext4::{check, debugfs, e2fsprogs};
use crate::{Result, build_dir, root, step};

/// The fuzz targets (`fs/ext4/fuzz/fuzz_targets/`).
const TARGETS: &[&str] = &["image", "patches", "writes"];
/// The `image` target's images are at most this large, seeds included.
const MAX_LEN: u64 = 512 * 1024;
const DEFAULT_SECONDS: u64 = 60;
/// The UUID and hash seed of every image, so the seeds are the same on every run.
const UUID: &str = "4f434852-4100-4000-8000-0000000f0220";

/// What `cargo xtask fuzz` was asked to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// Fuzz each target for `seconds`.
    Run { targets: Vec<String>, seconds: u64 },
    /// Turn a crash file into a regression test.
    Regression { target: String, crash: PathBuf },
}

/// `[target…] [--time SECONDS]` or `--regression <target> <crash file>`.
pub fn parse(arguments: &[String]) -> Result<Request> {
    if arguments.first().map(String::as_str) == Some("--regression") {
        let [_, target, crash] = arguments else {
            return Err("usage: cargo xtask fuzz --regression <target> <crash file>".into());
        };
        check_target(target)?;
        return Ok(Request::Regression {
            target: target.clone(),
            crash: PathBuf::from(crash),
        });
    }
    let mut targets = Vec::new();
    let mut seconds = DEFAULT_SECONDS;
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        if argument == "--time" {
            let value = rest.next().ok_or("--time needs a number of seconds")?;
            seconds = value
                .parse()
                .map_err(|_| format!("--time: not a number of seconds: {value}"))?;
        } else {
            check_target(argument)?;
            targets.push(argument.clone());
        }
    }
    if targets.is_empty() {
        targets = TARGETS.iter().map(|target| target.to_string()).collect();
    }
    Ok(Request::Run { targets, seconds })
}

fn check_target(target: &str) -> Result<()> {
    if TARGETS.contains(&target) {
        Ok(())
    } else {
        Err(format!(
            "unknown fuzz target {target} (known: {})",
            TARGETS.join(", ")
        )
        .into())
    }
}

pub fn run(request: &Request) -> Result<()> {
    let work = build_dir()?.join("fuzz/ext4");
    std::fs::create_dir_all(&work)?;
    let base = base_image(&work)?;
    match request {
        Request::Run { targets, seconds } => {
            let seeds = seeds(&work)?;
            for target in targets {
                fuzz(&work, &base, &seeds, target, *seconds)?;
            }
            Ok(())
        }
        Request::Regression { target, crash } => regression(&base, target, crash),
    }
}

/// Runs one target; a crash fails the command and says how to keep it as a test.
fn fuzz(work: &Path, base: &Path, seeds: &Path, target: &str, seconds: u64) -> Result<()> {
    step(&format!("fuzzing `{target}` for {seconds} s"));
    let corpus = work.join("corpus").join(target);
    let artifacts = work.join("artifacts").join(target);
    std::fs::create_dir_all(&corpus)?;
    std::fs::create_dir_all(&artifacts)?;
    let mut command = cargo(base)?;
    // Debug assertions also turn on overflow checks: an overflow the lints missed is a
    // crash here (docs/ext4.md).
    command
        .args(["fuzz", "run", "--debug-assertions", target])
        .arg(&corpus);
    if target == "image" {
        command.arg(seeds);
    }
    command.arg("--").args([
        format!("-max_total_time={seconds}"),
        format!("-max_len={MAX_LEN}"),
        String::from("-timeout=10"),
        String::from("-rss_limit_mb=2048"),
        String::from("-print_final_stats=1"),
        format!("-artifact_prefix={}/", artifacts.display()),
    ]);
    let status = command.status()?;
    if !status.success() {
        return Err(format!(
            "the fuzzer found a problem ({status}); the input is in {}. Make it a regression \
             test with: cargo xtask fuzz --regression {target} <file>",
            artifacts.display()
        )
        .into());
    }
    Ok(())
}

/// Writes the image a crash input stands for into `fs/ext4/fuzz/regressions/`.
fn regression(base: &Path, target: &str, crash: &Path) -> Result<()> {
    let name = crash
        .file_name()
        .ok_or("the crash file has no name")?
        .to_string_lossy();
    let output = fuzz_dir()
        .join("regressions")
        .join(format!("{target}-{name}.txt"));
    step(&format!("writing {}", output.display()));
    let mut command = cargo(base)?;
    command
        .args([
            "run",
            "--quiet",
            "--release",
            "--bin",
            "to-regression",
            "--",
            target,
        ])
        .arg(std::path::absolute(crash)?)
        .arg(&output);
    crate::run(&mut command)
}

/// `cargo` with the fuzzing crate's pinned nightly, in its directory.
fn cargo(base: &Path) -> Result<Command> {
    let mut command = Command::new("rustup");
    command
        .current_dir(fuzz_dir())
        .args(["run", &pinned_channel()?, "cargo"])
        // `cargo xtask` runs under the stable toolchain, which rustup and cargo announce
        // to their children; the nightly must not inherit that.
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("CARGO")
        .env("OCHRA_EXT4_FUZZ_BASE", base);
    Ok(command)
}

fn fuzz_dir() -> PathBuf {
    root().join("fs/ext4/fuzz")
}

/// The `channel` of `fs/ext4/fuzz/rust-toolchain.toml`, the one place it is written.
fn pinned_channel() -> Result<String> {
    let path = fuzz_dir().join("rust-toolchain.toml");
    let text = std::fs::read_to_string(&path)?;
    text.lines()
        .find_map(|line| line.trim().strip_prefix("channel = "))
        .map(|value| value.trim_matches('"').to_string())
        .ok_or_else(|| format!("no channel in {}", path.display()).into())
}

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

/// The `patches` target's base: everything at once, with a journal, an indexed directory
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

fn seeds(work: &Path) -> Result<PathBuf> {
    step("making the fuzzing seeds with mkfs");
    let dir = work.join("seeds");
    std::fs::create_dir_all(&dir)?;
    for layout in SEEDS {
        let image = make(work, layout)?;
        let size = std::fs::metadata(&image)?.len();
        if size > MAX_LEN {
            return Err(format!("seed {} is larger than -max_len", layout.name).into());
        }
        std::fs::copy(&image, dir.join(format!("{}.img", layout.name)))?;
    }
    Ok(dir)
}

fn base_image(work: &Path) -> Result<PathBuf> {
    step("making the base image of the `patches` target with mkfs");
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

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(arguments: &[&str]) -> Vec<String> {
        arguments
            .iter()
            .map(|argument| argument.to_string())
            .collect()
    }

    #[test]
    fn requests_are_parsed() {
        let all = Request::Run {
            targets: strings(&["image", "patches", "writes"]),
            seconds: DEFAULT_SECONDS,
        };
        assert_eq!(parse(&[]).unwrap(), all);
        assert_eq!(
            parse(&strings(&["patches", "--time", "600"])).unwrap(),
            Request::Run {
                targets: strings(&["patches"]),
                seconds: 600
            }
        );
        assert_eq!(
            parse(&strings(&["--regression", "image", "crash-1"])).unwrap(),
            Request::Regression {
                target: String::from("image"),
                crash: PathBuf::from("crash-1")
            }
        );
        assert!(parse(&strings(&["nothing"])).is_err());
        assert!(parse(&strings(&["--time"])).is_err());
        assert!(parse(&strings(&["--time", "soon"])).is_err());
        assert!(parse(&strings(&["--regression", "image"])).is_err());
    }

    #[test]
    fn the_channel_is_a_dated_nightly() {
        let channel = pinned_channel().unwrap();
        assert!(channel.starts_with("nightly-20"), "{channel}");
    }
}
