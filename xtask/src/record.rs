// SPDX-License-Identifier: MIT OR Apache-2.0

//! `cargo xtask record`: the GIF of the boot in the README (`art/boot.gif`).
//!
//! It boots the optimised kernel from the ext4 partition of the test disk (no initramfs,
//! `root=`, as `cargo xtask run --root`), records the serial console with asciinema into
//! `art/boot.cast` (text: the GIF is made from it, and can be made again) and turns that
//! into a GIF with agg.
//!
//! asciinema runs `cargo xtask demo` ([`demo`]) in a terminal of its own. That starts QEMU,
//! shows what OchraOS prints from its banner on (the firmware's screen is not OchraOS),
//! types a few commands into the shell at a person's pace, and stops QEMU.
//!
//! The tools are only needed for this command: asciinema 3 (Arch's `extra`) and agg 1.9
//! (`cargo install --locked --git https://github.com/asciinema/agg --tag v1.9.0`).

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::disk::Disks;
use crate::{Result, build_dir, qemu, root, step};

const CAST: &str = "art/boot.cast";
const GIF: &str = "art/boot.gif";
/// The terminal: wide enough for the kernel's log lines, small enough for a light GIF.
const WINDOW: &str = "100x30";
/// The README should load fast.
const MAX_GIF_BYTES: u64 = 2 * 1024 * 1024;
/// The first line of the kernel's banner: what is shown starts there.
const BANNER: &[u8] = br"/\_____/\";
/// The shell's prompt ends so.
const PROMPT: &[u8] = b"# ";
/// What is typed into the shell, one command after another.
const COMMANDS: &[&str] = &["cat /proc/mounts", "ls /", "cat /written-at-boot", "hello"];
/// How long typing one key takes, and the pause before a command and after the last.
const KEY: Duration = Duration::from_millis(70);
const PAUSE: Duration = Duration::from_millis(1200);
/// Longer than any boot takes, even without KVM.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Builds the image, records the boot and makes the GIF.
pub fn record() -> Result<()> {
    let (image, userspace) = crate::build(crate::Profile::Release, true)?;
    crate::disk::build(&build_dir()?, &userspace.tree)?;
    let relative = |path: &Path| {
        path.strip_prefix(root())
            .unwrap_or(path)
            .display()
            .to_string()
    };
    let xtask = std::env::current_exe()?;

    step(&format!("recording the boot into {CAST} with asciinema"));
    // From the repository's root, with paths relative to it: the recording keeps its
    // command line, and no one's home directory belongs in it.
    let status = Command::new("asciinema")
        .current_dir(root())
        .args(["rec", "--headless", "--quiet", "--overwrite", "--return"])
        .args(["--window-size", WINDOW, "--idle-time-limit", "2"])
        .args([
            "--capture-env",
            "TERM",
            "--title",
            "OchraOS boots from ext4",
        ])
        .arg("--command")
        .arg(format!("{} demo {}", relative(&xtask), relative(&image)))
        .arg(CAST)
        .status()
        .map_err(|error| format!("cannot start asciinema (asciinema 3): {error}"))?;
    if !status.success() {
        return Err(format!("the recording failed ({status})").into());
    }

    step(&format!("making {GIF} with agg"));
    let status = Command::new("agg")
        .current_dir(root())
        .args([
            "--font-size",
            "14",
            "--idle-time-limit",
            "2",
            "--fps-cap",
            "15",
        ])
        .args(["--last-frame-duration", "4", CAST, GIF])
        .status()
        .map_err(|error| format!("cannot start agg (agg 1.9): {error}"))?;
    if !status.success() {
        return Err(format!("agg failed ({status})").into());
    }
    let size = std::fs::metadata(root().join(GIF))?.len();
    eprintln!("    {GIF}: {} KiB", size / 1024);
    if size > MAX_GIF_BYTES {
        return Err(format!("{GIF} is {} KiB, more than 2 MiB", size / 1024).into());
    }
    Ok(())
}

/// What asciinema records: the boot from `image` on fresh test disks, from the kernel's
/// banner on, and the commands typed into the shell.
pub fn demo(image: &Path) -> Result<()> {
    let disks = Disks::at(&build_dir()?);
    disks.refresh()?;
    let mut qemu = qemu::command(image, &disks)?;
    qemu.args(["-display", "none", "-serial", "stdio", "-monitor", "none"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = qemu.spawn()?;
    let result = drive(&mut child);
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Shows QEMU's output and types [`COMMANDS`] once the shell is there.
fn drive(child: &mut Child) -> Result<()> {
    let mut output = child.stdout.take().ok_or("QEMU has no output")?;
    let mut input = child.stdin.take().ok_or("QEMU has no input")?;
    // Everything shown so far, for the waits below.
    let shown = Arc::new(Mutex::new(Vec::new()));
    let reader = {
        let shown = shown.clone();
        std::thread::spawn(move || {
            let mut before_banner = Vec::new();
            let mut buffer = [0; 4096];
            let mut terminal = std::io::stdout();
            while let Ok(count @ 1..) = output.read(&mut buffer) {
                let mut bytes = &buffer[..count];
                if shown.lock().is_ok_and(|shown| shown.is_empty()) {
                    // Firmware output until the banner; from the start of its line on.
                    before_banner.extend_from_slice(bytes);
                    let Some(at) = find(&before_banner, BANNER) else {
                        continue;
                    };
                    let line = before_banner[..at]
                        .iter()
                        .rposition(|&byte| byte == b'\n')
                        .map_or(0, |newline| newline + 1);
                    // A clean screen first: the firmware may have drawn on it.
                    let _ = terminal.write_all(b"\x1b[2J\x1b[H");
                    bytes = &before_banner[line..];
                    let bytes = bytes.to_vec();
                    let _ = terminal.write_all(&bytes);
                    let _ = terminal.flush();
                    if let Ok(mut shown) = shown.lock() {
                        shown.extend_from_slice(&bytes);
                    }
                    continue;
                }
                let _ = terminal.write_all(bytes);
                let _ = terminal.flush();
                if let Ok(mut shown) = shown.lock() {
                    shown.extend_from_slice(bytes);
                }
            }
        })
    };

    // Waits until `done` finds what it looks for in what was shown after `since`; returns
    // where it ends.
    let wait_for = |since: usize, done: &dyn Fn(&[u8]) -> Option<usize>| -> Result<usize> {
        let start = Instant::now();
        loop {
            let length = {
                let shown = shown.lock().map_err(|_| "the reader stopped")?;
                if let Some(end) = done(shown.get(since..).unwrap_or_default()) {
                    return Ok(since + end);
                }
                shown.len()
            };
            if start.elapsed() > TIMEOUT || reader.is_finished() {
                return Err(format!("OchraOS stopped answering ({length} bytes shown)").into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    let after =
        |needle: &'static [u8]| move |shown: &[u8]| find(shown, needle).map(|at| at + needle.len());
    let prompt = |shown: &[u8]| shown.ends_with(PROMPT).then_some(shown.len());
    let mut since = wait_for(0, &after(b"init: starting a shell"))?;
    for command in COMMANDS {
        since = wait_for(since, &prompt)?;
        std::thread::sleep(PAUSE);
        for key in command.bytes() {
            input.write_all(&[key])?;
            input.flush()?;
            std::thread::sleep(KEY);
        }
        input.write_all(b"\r")?;
        input.flush()?;
        // Past the echo of the command, so the prompt waited for next is the new one.
        since = wait_for(since, &after(b"\n"))?;
    }
    wait_for(since, &prompt)?;
    std::thread::sleep(PAUSE * 2);
    Ok(())
}

/// Where `needle` first appears in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
