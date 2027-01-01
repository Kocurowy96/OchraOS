// SPDX-License-Identifier: MIT OR Apache-2.0

//! `cargo xtask` — the OchraOS build helper.
//!
//! Everything it produces goes to `build/` in the repository root (ignored by git).

mod arch;
mod busybox;
mod check_unsafe;
mod cpio;
mod disk;
mod erofs;
mod ext4;
mod fuzz;
mod git;
mod host;
mod image;
mod limine;
mod musl;
mod qemu;
mod record;
mod test;
mod tree;
mod userspace;
mod written;

use std::error::Error;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Errors are only ever printed, so a boxed error with a readable message is enough.
type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "\
usage: cargo xtask <command>

commands:
  build [--release]  build the kernel and the bootable image
  run [--release] [--root]
                     boot in QEMU (UEFI via OVMF), serial output in the terminal;
                     --root: without the initramfs, from the ext4 partition of the
                     test disk (root=PARTUUID=…)
  record             record the boot from ext4 into art/boot.cast (asciinema) and
                     make art/boot.gif from it (agg)
  test [case…] [--repeat N] [--programs a,b]
                     boot in QEMU headless and check the serial log: every case, or
                     only those named (boot, usertests, onecpu…), each N times
  test-arch [script…]
                     boot from a disk with Arch Linux and compare what its programs print
                     with the same programs on the host, in a container (bwrap); all
                     scripts in userspace/arch/cases, or only those named
  arch-list          make xtask/arch-packages.txt again: which packages of Arch Linux the
                     tests use; checks their PGP signatures (needs an Arch-based host)
  check-unsafe       fail if `unsafe` appears in code outside frame/, and check the
                     no-panic rules of the crates in fs/
  fuzz [format [target…]] [--time SECONDS]
                     fuzz the filesystem crates (ext4: image, patches, writes; erofs: image,
                     patches, lz4; 60 s each by default) with the nightly pinned in fs/*/fuzz/
  fuzz --regression <format> <target> <crash file>
                     keep a crash the fuzzer found as a regression test

--release builds an optimised kernel without debug output (no addresses in the log).";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let command = arguments.first().map(String::as_str);
    if matches!(command, Some("test" | "test-arch" | "fuzz")) {
        let result = match command {
            Some("test") => {
                test::parse(&arguments[1..]).and_then(|selection| test::run(&selection))
            }
            Some("test-arch") => arch::test::run(&arguments[1..]),
            _ => fuzz::parse(&arguments[1..]).and_then(|request| fuzz::run(&request)),
        };
        return finish(result);
    }
    // `demo` is what `record` has asciinema run: not for people.
    if command == Some("demo") {
        return match arguments.get(1) {
            Some(image) if arguments.len() == 2 => finish(record::demo(Path::new(image))),
            _ => {
                eprintln!("{USAGE}");
                ExitCode::FAILURE
            }
        };
    }
    let flags = &arguments[arguments.len().min(1)..];
    let allowed: &[&str] = match command {
        Some("build") => &["--release"],
        Some("run") => &["--release", "--root"],
        _ => &[],
    };
    let mut seen = Vec::new();
    for flag in flags {
        if !allowed.contains(&flag.as_str()) || seen.contains(&flag) {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
        seen.push(flag);
    }
    let has = |flag: &str| flags.iter().any(|given| given == flag);
    let profile = if has("--release") {
        Profile::Release
    } else {
        Profile::Debug
    };
    let result = match command {
        Some("build") => build(profile, false).map(|_| ()),
        Some("run") => build(profile, has("--root")).and_then(|(image, userspace)| {
            // Fresh disks for every run (`disk::build` copies the template).
            let disks = disk::build(&build_dir()?, &userspace.tree)?;
            qemu::run(&image, &disks)
        }),
        Some("arch-list") => arch::packages::make_list(),
        Some("check-unsafe") => check_unsafe::run(),
        Some("record") => record::record(),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    finish(result)
}

/// The exit code for `result`, with the error printed. Also into `build/test-error.log`: CI has
/// lost the output of a step before, but keeps that file.
fn finish(result: Result<()>) -> ExitCode {
    let kept = build_dir().map(|build| build.join("test-error.log"));
    if let Ok(kept) = &kept {
        // The one of the last run. Usually there is none.
        let _ = std::fs::remove_file(kept);
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: error: {error}");
            if let Ok(kept) = kept {
                let _ = std::fs::write(kept, format!("{error}\n"));
            }
            ExitCode::FAILURE
        }
    }
}

/// The kernel command line of a boot from the ext4 partition of the NVMe test disk (as the
/// test `rootnvme`): no initramfs, so the kernel mounts it, for writing.
const ROOT_COMMAND_LINE: &str = "root=PARTUUID=4f434852-4100-4000-8000-000000000003 rw";

/// Which cargo profile the kernel is built with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    Debug,
    Release,
}

/// Builds the kernel, Limine and the boot image `build/ochraos.img`, with the initramfs or,
/// for `from_disk`, without it and with [`ROOT_COMMAND_LINE`]. Returns the image path and
/// the user programs.
fn build(profile: Profile, from_disk: bool) -> Result<(PathBuf, userspace::Built)> {
    let kernel = build_kernel(&[], profile)?;
    let bootloader = limine::build(&build_dir()?)?;
    let userspace = userspace::build()?;
    let image = build_dir()?.join("ochraos.img");
    if from_disk {
        image::create(&image, &kernel, &bootloader, None, ROOT_COMMAND_LINE)?;
    } else {
        image::create(&image, &kernel, &bootloader, Some(&userspace.initramfs), "")?;
    }
    Ok((image, userspace))
}

/// Compiles the kernel crate for bare metal with the given cargo features and returns the
/// path of the ELF file.
fn build_kernel(features: &[&str], profile: Profile) -> Result<PathBuf> {
    step("building the kernel");
    // `cargo xtask` runs under cargo, which tells us which cargo binary it is.
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut command = Command::new(cargo);
    command.current_dir(root()).args([
        "build",
        "--package",
        "kernel",
        "--target",
        "x86_64-unknown-none",
    ]);
    if !features.is_empty() {
        command.arg("--features").arg(features.join(","));
    }
    let directory = match profile {
        Profile::Debug => "debug",
        Profile::Release => {
            command.arg("--release");
            "release"
        }
    };
    run(&mut command)?;
    Ok(root()
        .join("target/x86_64-unknown-none")
        .join(directory)
        .join("kernel"))
}

/// `build/` in the repository root, created if needed.
fn build_dir() -> Result<PathBuf> {
    let dir = root().join("build");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The repository root (the parent of the `xtask/` directory).
fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask/ is inside the repository root")
}

/// Prints a progress line, so long steps (building Limine) do not look like a hang.
fn step(message: &str) {
    eprintln!("==> {message}");
}

/// Runs a command and turns a non-zero exit status into an error.
fn run(command: &mut Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .map_err(|error| format!("cannot start `{program}`: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{program}` failed ({status})").into())
    }
}

/// Like [`run`], but appends the command's output to `log` instead of printing it.
/// On failure the end of the log is printed, so the cause shows up in CI output too.
fn run_logged(command: &mut Command, log: &Path) -> Result<()> {
    let file = OpenOptions::new().create(true).append(true).open(log)?;
    command.stdout(file.try_clone()?).stderr(file);
    run(command).map_err(|error| {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        eprintln!("--- last lines of {} ---", log.display());
        for line in &lines[lines.len().saturating_sub(20)..] {
            eprintln!("{line}");
        }
        format!("{error}; full output in {}", log.display()).into()
    })
}
