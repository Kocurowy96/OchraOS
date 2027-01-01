// SPDX-License-Identifier: MIT OR Apache-2.0

//! `cargo xtask test-arch`: runs the scripts in `userspace/arch/cases/` with Arch Linux's
//! bash, in OchraOS and on the host, and compares what they print.
//!
//! Every script gets a virtual machine of its own, a few of them at once: so one that hangs or
//! brings the kernel down does not hide what the others would have shown.
//!
//! In OchraOS the root filesystem is the Arch disk (`root=PARTUUID=`), and the results are
//! written to it, so they also pass through our ext4. They are read back with `debugfs`, after
//! `e2fsck` has found the filesystem in order.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::{directory, image, packages};
use crate::test::{Typing, keep_failed_log, watch};
use crate::{
    Profile, Result, build_dir, build_kernel, ext4, limine, qemu, run as run_command, step,
};

/// python and its libraries need more room than the 256 MiB of the other tests.
const MEMORY: &str = "1G";

/// For the boot, the script (which ends after 30 s at the latest, see `userspace/arch/run`) and
/// writing the results.
const TIMEOUT: Duration = Duration::from_secs(60);

/// How many machines run at once: each has four CPUs and [`MEMORY`]. Two on CI's runner with its
/// four CPUs, as a script waits for something now and then; at most four, for the memory.
fn machines_at_once() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    (cpus / 4).clamp(2, 4)
}

/// Nothing is typed; the log is complete when `/tests/init` says so.
const UNTIL_DONE: Typing = Typing {
    case: "arch",
    steps: &[],
    until: &["arch: tests done"],
};

/// Programs of coreutils that no script needs to run, and why.
const NOT_TESTED: [(&str, &str); 1] = [(
    "logname",
    "says who logged in, which on the host is whoever runs the tests",
)];

/// Runs the scripts named in `arguments`, or all.
pub fn run(arguments: &[String]) -> Result<()> {
    let all = cases()?;
    for name in arguments {
        if !all.contains(name) {
            return Err(format!("no Arch test {name:?}; there are: {}", all.join(", ")).into());
        }
    }
    let names = if arguments.is_empty() {
        check_coverage(&all)?;
        all
    } else {
        arguments.to_vec()
    };
    qemu::accelerator()?;
    let files = image::files()?;
    // Both at once: the host is done long before the first machine has booted.
    let (expected, results) = std::thread::scope(|scope| {
        let host =
            scope.spawn(|| on_the_host(&files, &names).map_err(|problem| problem.to_string()));
        let results = in_ochraos(&files, &names);
        (host.join().expect("does not panic"), results)
    });
    let (expected, results) = (expected?, results?);

    let mut missing = BTreeMap::new();
    let mut failed = Vec::new();
    for (name, result) in names.iter().zip(results) {
        let passed = match result {
            Ok(result) => {
                count_missing_syscalls(&result.log, &mut missing);
                same(name, &expected.join(name), &result.output)
            }
            Err(problem) => {
                eprintln!("    FAILED: {name}: {problem}");
                false
            }
        };
        if !passed {
            failed.push(name.as_str());
        }
    }
    // Not a failure: programs often have another way.
    for (message, count) in missing {
        eprintln!("    {message} ({count} times)");
    }
    if failed.is_empty() {
        step(&format!("all {} Arch tests passed", names.len()));
        return Ok(());
    }
    Err(format!("Arch tests failed: {}", failed.join(", ")).into())
}

/// Whether the script `name` printed the same on both systems; shows the difference if not.
fn same(name: &str, expected: &Path, output: &Path) -> bool {
    let read = |path: &Path| std::fs::read(path).ok();
    // Nothing on either side is not the same result: the script has tried nothing.
    if read(expected).is_some_and(|text| !text.is_empty()) && read(expected) == read(output) {
        eprintln!("    ok   {name}");
        return true;
    }
    eprintln!("    FAILED: {name} (- Linux, + OchraOS)");
    // Its exit status says that they differ, which we know.
    let _ = Command::new("diff")
        .args(["--unified=1", "--text", "--new-file"])
        .args([expected, output])
        .status();
    false
}

/// The names of the scripts, sorted.
fn cases() -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(crate::root().join("userspace/arch/cases"))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(name) = name.strip_suffix(".sh") {
            names.push(String::from(name));
        }
    }
    names.sort();
    Ok(names)
}

/// Every program of coreutils must appear in some script, so that none is forgotten when the
/// package brings a new one.
fn check_coverage(cases: &[String]) -> Result<()> {
    let mut words = BTreeSet::new();
    for case in cases {
        let path = crate::root().join(format!("userspace/arch/cases/{case}.sh"));
        let text = std::fs::read_to_string(path)?;
        let is_part = |letter: char| letter.is_ascii_alphanumeric() || "[-_".contains(letter);
        words.extend(text.split(|letter| !is_part(letter)).map(String::from));
    }
    let missing: Vec<String> = packages::programs("coreutils")?
        .into_iter()
        .filter(|program| !words.contains(program))
        .filter(|program| NOT_TESTED.iter().all(|(name, _)| name != program))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!("no Arch test runs: {}", missing.join(", ")).into())
}

/// An empty directory in `build/arch/`.
fn empty(name: &str) -> Result<PathBuf> {
    let dir = directory()?.join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn on_the_host(files: &Path, names: &[String]) -> Result<PathBuf> {
    step("running the Arch tests on the host (bwrap)");
    let results = empty("results-linux")?;
    let mut bwrap = image::container(files, false)?;
    bwrap
        .arg("--bind")
        .arg(&results)
        .args(["/results", "/tests/run", "/results"])
        .args(names);
    run_command(&mut bwrap)?;
    Ok(results)
}

/// Adds up which syscalls the programs tried that the kernel does not have (it says so when
/// booted with `debug`).
fn count_missing_syscalls(log: &str, counts: &mut BTreeMap<String, usize>) {
    for line in log.lines().filter(|line| line.contains("not implemented")) {
        let message = line.rsplit_once(']').map_or(line, |(_, message)| message);
        *counts.entry(String::from(message.trim())).or_default() += 1;
    }
}

/// What a script left behind in OchraOS.
struct Ran {
    /// The file with what it printed.
    output: PathBuf,
    /// The serial log.
    log: String,
}

/// What became of one script; the problem as text, as it comes from another thread.
type Outcome = std::result::Result<Ran, String>;

/// Runs every script in a machine of its own; the results in the order of `names`.
fn in_ochraos(files: &Path, names: &[String]) -> Result<Vec<Outcome>> {
    let kernel = build_kernel(&[], Profile::Release)?;
    let bootloader = limine::build(&build_dir()?)?;
    let disk = directory()?.join("disk.img");
    image::disk(files, &disk)?;
    let machines = empty("machines")?;

    step("running the Arch tests in OchraOS");
    let next = AtomicUsize::new(0);
    let results: Mutex<BTreeMap<&String, Outcome>> = Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        for _ in 0..machines_at_once().min(names.len()) {
            scope.spawn(|| {
                while let Some(name) = names.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let result =
                        in_a_machine(name, &machines.join(name), &disk, &kernel, &bootloader)
                            .map_err(|problem| problem.to_string());
                    results
                        .lock()
                        .expect("no thread panics")
                        .insert(name, result);
                }
            });
        }
    });
    let mut results = results.into_inner().expect("no thread panics");
    Ok(names
        .iter()
        .filter_map(|name| results.remove(name))
        .collect())
}

/// Boots OchraOS from a copy of the Arch disk to run the script `name`, with the machine's
/// files in the new directory `dir`.
fn in_a_machine(
    name: &str,
    dir: &Path,
    arch_disk: &Path,
    kernel: &Path,
    bootloader: &Path,
) -> Result<Ran> {
    std::fs::create_dir(dir)?;
    let boot = dir.join("boot.img");
    let command_line = format!(
        "root=PARTUUID={} rw init=/tests/init arch.case={name} debug",
        image::PARTITION_ID
    );
    crate::image::create(&boot, kernel, bootloader, None, &command_line)?;
    let disk = dir.join("disk.img");
    // Where the filesystem can (btrfs, XFS), the copy shares its blocks with the original; and
    // holes stay holes.
    run_command(
        Command::new("cp")
            .args(["--reflink=auto", "--sparse=always"])
            .args([arch_disk, &disk]),
    )?;

    let mut machine = qemu::machine(&boot, MEMORY)?;
    for (drive, image, device) in [
        ("boot", &boot, "ide-hd,bus=ide.0,serial=OCHRA-BOOT"),
        ("arch", &disk, "nvme,serial=OCHRA-ARCH"),
    ] {
        machine
            .arg("-drive")
            .arg(format!(
                "if=none,id={drive},format=raw,file={}",
                image.display()
            ))
            .arg("-device")
            .arg(format!("{device},drive={drive}"));
    }
    let (log, errors) = watch(machine, Some(&UNTIL_DONE), TIMEOUT)?;
    if !log.contains(UNTIL_DONE.until[0]) || log.contains("KERNEL PANIC") {
        let case = format!("arch-{name}");
        let kept = keep_failed_log(&case, "the script did not end", &log, &errors)?;
        let lines: Vec<&str> = log.lines().collect();
        let end = lines[lines.len().saturating_sub(12)..].join("\n");
        return Err(format!("the script did not end; see {}\n{end}", kept.display()).into());
    }
    std::fs::write(dir.join("serial.log"), &log)?;

    let filesystem = image::filesystem(&disk);
    ext4::check(&filesystem)?;
    let output = dir.join("output");
    let debugfs = ext4::e2fsprogs("debugfs")
        .arg("-R")
        .arg(format!("dump /results/{name} {}", output.display()))
        .arg(&filesystem)
        .output()?;
    if !debugfs.status.success() {
        return Err(format!("debugfs failed ({})", debugfs.status).into());
    }
    // Only the output is of interest now, and the images are large.
    std::fs::remove_file(&disk)?;
    std::fs::remove_file(&boot)?;
    Ok(Ran { output, log })
}
