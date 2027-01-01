// SPDX-License-Identifier: GPL-2.0-only

//! Runs the test programs on the host, whose Linux says what is right.
//!
//! In CI the whole machine sometimes stood still in this step, for up to 24 minutes, and what
//! xtask had printed was lost with the log of the step. So everything here has a time limit, and
//! one for its output, and nothing waits for a program that does not end even when it is killed (one that waits for the
//! disk does not, until the disk answers). A log of its own, `build/test-host.log`, says what ran
//! and what the machine was busy with; CI keeps it whatever happens.

use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crate::test::Outcome;
use crate::{Result, build_dir, userspace};

/// How long a test program may take. All are done in a few seconds, even on a slow host; without
/// a limit, one that hangs there would keep CI busy for hours and say nothing.
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(60);

/// How much it may write. The most so far are 27 KiB. One that had lost its way wrote 1.4 GB in its
/// 60 seconds, and CI stood still over the error that quoted it.
const MOST_OUTPUT: usize = 1 << 20;

/// How long the disk may take to write what the boots have left.
const SYNC_TIMEOUT: Duration = Duration::from_secs(180);

/// How often the log gets a look at the machine.
const TICK: Duration = Duration::from_secs(3);

/// How long a killed program has to be gone, and the log to be written at the end.
const LAST_WAIT: Duration = Duration::from_secs(3);

/// The host, and the log of what happens on it.
pub struct Host {
    /// To the thread that writes the log: it may have to wait for the disk, xtask must not.
    lines: Sender<String>,
    written: mpsc::Receiver<()>,
    started: Instant,
}

impl Host {
    pub fn new() -> Result<Self> {
        let path = build_dir()?.join("test-host.log");
        let mut file = std::fs::File::create(&path)?;
        let (lines, received) = mpsc::channel::<String>();
        let (done, written) = mpsc::channel();
        std::thread::spawn(move || {
            for line in received {
                // Without the log the tests can still go on.
                let _ = file.write_all(line.as_bytes());
            }
            let _ = done.send(());
        });
        let host = Self {
            lines,
            written,
            started: Instant::now(),
        };
        host.note(&format!("before the first program, on {}", processor()));
        host.note_machine("");
        Ok(host)
    }

    fn note(&self, text: &str) {
        let seconds = self.started.elapsed().as_secs_f64();
        // The writer is there as long as `self` is.
        let _ = self.lines.send(format!("[{seconds:9.3}] {text}\n"));
    }

    /// Notes how the machine does, and `about`. On a thread of its own: `df` has to be started for
    /// it, which may take long on a machine that stands still.
    fn note_machine(&self, about: &str) {
        let seconds = self.started.elapsed().as_secs_f64();
        let (lines, about) = (self.lines.clone(), String::from(about));
        std::thread::spawn(move || {
            let _ = lines.send(format!("[{seconds:9.3}]     {}{about}\n", machine()));
        });
    }

    /// Runs `sync`: whatever is written after this is little, so a program that waits for the
    /// disk does not wait for the images of 26 boots. Returns how long it took.
    pub fn sync(&self) -> Result<Duration> {
        let started = Instant::now();
        let outcome = self.watch("sync", Command::new("sync"), false, SYNC_TIMEOUT)?;
        self.note_machine("");
        if outcome.ending != "exit 0" {
            return Err(format!("sync on the host: {}", outcome.ending).into());
        }
        Ok(started.elapsed())
    }

    /// Runs `program` (as root through `sudo -n` if `sudo`).
    pub fn run(&self, program: &userspace::Program, sudo: bool) -> Result<Outcome> {
        let command = if sudo {
            // `env -i`: an empty environment for the program, whatever sudo sets.
            let mut command = Command::new("sudo");
            command.args(["-n", "--", "env", "-i"]).arg(&program.file);
            command
        } else {
            use std::os::unix::process::CommandExt;
            let mut command = Command::new(&program.file);
            command.arg0(&program.path).env_clear();
            command
        };
        self.watch(&program.path, command, sudo, PROGRAM_TIMEOUT)
    }

    /// Runs `command`, whose output it returns, and notes how the machine does meanwhile.
    fn watch(
        &self,
        name: &str,
        mut command: Command,
        sudo: bool,
        limit: Duration,
    ) -> Result<Outcome> {
        self.note(name);
        self.note_machine("");
        // Pipes of its own for both: if it inherited stderr and could not be killed, whoever
        // reads the output of xtask would wait for it.
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("cannot start {name}: {error}"))?;
        let (sender, receiver) = mpsc::channel();
        forward(child.stdout.take(), false, &sender);
        forward(child.stderr.take(), true, &sender);
        drop(sender);

        let deadline = Instant::now() + limit;
        let mut output = Vec::new();
        let mut errors = 0;
        let mut open = true;
        let status = loop {
            // Its output ends before it does; then only the end is left to wait for.
            if !open && let Some(status) = child.try_wait()? {
                break status;
            }
            let asked = Instant::now();
            let tick = if open { TICK } else { Duration::from_millis(5) };
            let wait = deadline.saturating_duration_since(asked).min(tick);
            if open {
                match receiver.recv_timeout(wait) {
                    Ok((true, bytes)) => {
                        errors += bytes.len();
                        std::io::stderr().write_all(&bytes)?;
                    }
                    Ok((false, bytes)) => output.extend(bytes),
                    // The program and all it started have ended, or at least closed their output.
                    Err(RecvTimeoutError::Disconnected) => open = false,
                    Err(RecvTimeoutError::Timeout) => {
                        let late = asked.elapsed().saturating_sub(wait);
                        if late > Duration::from_secs(1) {
                            self.note(&format!("    xtask itself did not run for {late:.1?}"));
                        }
                        self.note_machine(&format!("; {name} {}", place_of(&child)));
                    }
                }
            } else {
                std::thread::sleep(wait);
            }
            let why = if output.len().max(errors) > MOST_OUTPUT {
                "writes without an end"
            } else if Instant::now() >= deadline {
                "hangs"
            } else {
                continue;
            };
            return Err(self.give_up(name, why, &mut child, sudo, &output).into());
        };
        Ok(Outcome {
            ending: ending(status),
            output,
        })
    }

    /// Kills a program that has no end, but does not wait for that for long. Returns what to report.
    fn give_up(
        &self,
        name: &str,
        why: &str,
        child: &mut Child,
        sudo: bool,
        output: &[u8],
    ) -> String {
        let before = place_of(child);
        if sudo {
            // It is root's. (What it started may stay; the error is what matters.)
            let id = child.id().to_string();
            let _ = Command::new("sudo")
                .args(["-n", "kill", "-KILL", &id])
                .stdin(Stdio::null())
                .spawn();
        } else {
            let _ = child.kill();
        }
        let killed = Instant::now();
        let mut gone = false;
        while !gone && killed.elapsed() < LAST_WAIT {
            gone = matches!(child.try_wait(), Ok(Some(_)));
            std::thread::sleep(Duration::from_millis(20));
        }
        let after = match gone {
            true => String::from("killed"),
            false => format!("SIGKILL does not end it: {}", place_of(child)),
        };
        let problem = format!(
            "{name} {why} on the host ({before}; {after}), after it wrote {}",
            quoted(output)
        );
        self.note(&problem);
        self.note_machine("");
        problem
    }
}

impl Drop for Host {
    /// Lets the log be written, unless the disk does not answer.
    fn drop(&mut self) {
        self.note("the end");
        let (closed, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.lines, closed));
        let _ = self.written.recv_timeout(LAST_WAIT);
    }
}

/// `output` for an error: the beginning and the end, if it is long.
fn quoted(output: &[u8]) -> String {
    const FIRST: usize = 4000;
    const LAST: usize = 1000;
    let text = |bytes| format!("{:?}", String::from_utf8_lossy(bytes));
    if output.len() <= FIRST + LAST {
        return text(output);
    }
    format!(
        "{} bytes: {} … {}",
        output.len(),
        text(&output[..FIRST]),
        text(&output[output.len() - LAST..])
    )
}

/// Reads one of the outputs on a thread of its own, so that the main one can wait with a limit.
fn forward(from: Option<impl Read + Send + 'static>, is_error: bool, to: &Sender<(bool, Vec<u8>)>) {
    let to = to.clone();
    std::thread::spawn(move || {
        let Some(mut from) = from else { return };
        let mut buffer = [0; 4096];
        while let Ok(count @ 1..) = from.read(&mut buffer) {
            if to.send((is_error, buffer[..count].to_vec())).is_err() {
                break;
            }
        }
    });
}

fn ending(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => String::from("no exit status"),
    }
}

/// A file of `/proc`; empty if this host has none: then it is not worth an error.
fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Whether `child` runs, sleeps or waits for the disk (`D`), and where in the kernel.
fn place_of(child: &Child) -> String {
    let id = child.id();
    let status = read(&format!("/proc/{id}/status"));
    let state = status.lines().find_map(|line| line.strip_prefix("State:"));
    let place = read(&format!("/proc/{id}/wchan"));
    format!("is {} at {place}", state.unwrap_or("gone").trim())
}

/// What the processor is, and whether it has five levels of page tables: then programs on Linux can
/// have addresses above 2^47. The machines of CI are not all the same.
fn processor() -> String {
    let all = read("/proc/cpuinfo");
    let field = |name: &str| {
        let line = all.lines().find(|line| line.starts_with(name));
        line.and_then(|line| line.split_once(": "))
            .map_or("?", |(_, value)| value)
    };
    let five = field("flags").split(' ').any(|flag| flag == "la57");
    let levels = if five { "five" } else { "four" };
    format!("{}, {levels} levels of page tables", field("model name"))
}

/// What the machine is busy with, in one line: memory, data that has yet to go to the disk, the
/// part of the last ten seconds in which every task had to wait for something, and the room on
/// the disks.
fn machine() -> String {
    let mut line = String::new();
    let memory = read("/proc/meminfo");
    for name in ["MemAvailable:", "Dirty:", "Writeback:"] {
        let kib = memory
            .lines()
            .find_map(|entry| entry.strip_prefix(name)?.trim().strip_suffix(" kB"))
            .and_then(|number| number.parse::<u64>().ok());
        let mib = kib.map_or(String::from("?"), |kib| (kib / 1024).to_string());
        let _ = write!(line, "{name} {mib} MiB, ");
    }
    for what in ["io", "memory"] {
        let pressure = read(&format!("/proc/pressure/{what}"));
        let part = pressure
            .lines()
            .find_map(|entry| entry.strip_prefix("full avg10=")?.split(' ').next())
            .unwrap_or("?");
        let _ = write!(line, "waits for {what}: {part} %, ");
    }
    for path in [crate::root(), Path::new("/tmp")] {
        let _ = write!(line, "free in {}: {}, ", path.display(), free_space(path));
    }
    line.truncate(line.trim_end_matches(", ").len());
    line
}

/// The free room on the filesystem that `path` is on, as `df` says.
fn free_space(path: &Path) -> String {
    let output = Command::new("df")
        .args(["--output=avail", "--block-size=1M"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let text = output.map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
    match text.unwrap_or_default().lines().nth(1) {
        Some(mib) => format!("{} MiB", mib.trim()),
        None => String::from("?"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    /// Without a log file, which belongs to `cargo xtask test`.
    fn host() -> (Host, mpsc::Receiver<String>) {
        let (lines, received) = mpsc::channel();
        let (_, written) = mpsc::channel();
        let started = Instant::now();
        let host = Host {
            lines,
            written,
            started,
        };
        (host, received)
    }

    #[test]
    fn output_and_ending() {
        let (host, _log) = host();
        let limit = Duration::from_secs(20);
        let outcome = host
            .watch("a", shell("echo out; exit 3"), false, limit)
            .unwrap();
        assert_eq!(
            (outcome.ending.as_str(), &outcome.output[..]),
            ("exit 3", &b"out\n"[..])
        );
        let outcome = host.watch("b", shell("kill -9 $$"), false, limit).unwrap();
        assert_eq!(outcome.ending, "signal 9");
    }

    #[test]
    fn output_without_an_end_is_cut() {
        for script in ["exec yes ochra", "echo first; exec yes ochra >&2"] {
            let (host, _log) = host();
            let started = Instant::now();
            let result = host.watch("/tests/yes", shell(script), false, Duration::from_secs(60));
            let error = result.err().expect("it has no end").to_string();
            assert!(
                error.starts_with("/tests/yes writes without an end on the host"),
                "{error}"
            );
            assert!(error.len() < 10_000, "{} bytes", error.len());
            assert!(started.elapsed() < Duration::from_secs(20));
        }
    }

    #[test]
    fn a_program_that_hangs_is_named() {
        let (host, log) = host();
        let limit = Duration::from_millis(300);
        for script in ["echo first; exec sleep 100", "exec sleep 100 >&- 2>&-"] {
            let started = Instant::now();
            let result = host.watch("/tests/sleeper", shell(script), false, limit);
            let error = result.err().expect("it hangs").to_string();
            assert!(
                error.starts_with("/tests/sleeper hangs on the host (is S"),
                "{error}"
            );
            assert!(started.elapsed() < Duration::from_secs(10));
        }
        drop(host);
        let log: String = log.iter().collect();
        assert!(
            log.contains("/tests/sleeper hangs") && log.contains("Dirty:"),
            "{log}"
        );
    }
}
