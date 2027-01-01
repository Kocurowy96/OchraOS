// SPDX-License-Identifier: MIT OR Apache-2.0

//! `cargo xtask fuzz`: fuzzes the filesystem parsers (`fs/*/fuzz/`, `docs/ext4.md`,
//! `docs/erofs.md`).
//!
//! A fuzzer feeds a program millions of generated inputs and keeps those that reach new
//! code, mutating them further; libFuzzer does this inside the process, guided by
//! instrumentation the compiler adds (which needs the nightly pinned in
//! `rust-toolchain.toml` of each fuzzing crate). Any panic is a crash, saved as a file.
//!
//! This command makes the seeds (small filesystems from the format's own `mkfs`, so the
//! fuzzer starts from valid images) and the base image that the targets other than `image`
//! patch, then runs each target for a while. A crash becomes a regression test of the
//! ordinary `cargo test` with `--regression`.

mod erofs;
mod ext4;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Result, build_dir, root, step};

/// A filesystem format with a fuzzing crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Ext4,
    Erofs,
}

impl Format {
    const ALL: [Self; 2] = [Self::Ext4, Self::Erofs];

    /// Its name, and that of its crate's directory in `fs/`.
    fn name(self) -> &'static str {
        match self {
            Self::Ext4 => "ext4",
            Self::Erofs => "erofs",
        }
    }

    /// Its fuzz targets (`fs/<name>/fuzz/fuzz_targets/`).
    fn targets(self) -> &'static [&'static str] {
        match self {
            Self::Ext4 => &["image", "patches", "writes"],
            Self::Erofs => &["image", "patches", "lz4"],
        }
    }

    fn from_name(name: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|format| format.name() == name)
            .ok_or_else(|| format!("unknown format {name} (known: ext4, erofs)").into())
    }

    fn target(self, name: &str) -> Result<&'static str> {
        let targets = self.targets();
        let found = targets.iter().find(|target| **target == name);
        found.copied().ok_or_else(|| {
            let known = targets.join(", ");
            format!(
                "unknown {} fuzz target {name} (known: {known})",
                self.name()
            )
            .into()
        })
    }

    /// The fuzzing crate.
    fn dir(self) -> PathBuf {
        root().join("fs").join(self.name()).join("fuzz")
    }

    fn base_image(self, work: &Path) -> Result<PathBuf> {
        match self {
            Self::Ext4 => ext4::base_image(work),
            Self::Erofs => erofs::base_image(work),
        }
    }

    fn seeds(self, work: &Path) -> Result<Vec<(&'static str, PathBuf)>> {
        match self {
            Self::Ext4 => ext4::seeds(work),
            Self::Erofs => erofs::seeds(work),
        }
    }
}

/// The `image` target's images are at most this large, seeds included.
const MAX_LEN: u64 = 512 * 1024;
const DEFAULT_SECONDS: u64 = 60;

/// What `cargo xtask fuzz` was asked to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// Fuzz each of these targets for `seconds`.
    Run {
        formats: Vec<(Format, Vec<&'static str>)>,
        seconds: u64,
    },
    /// Turn a crash file into a regression test.
    Regression {
        format: Format,
        target: &'static str,
        crash: PathBuf,
    },
}

/// `[format [target…]] [--time SECONDS]` or `--regression <format> <target> <crash file>`.
/// Without a format, every target of every format; without a target, all of the format's.
pub fn parse(arguments: &[String]) -> Result<Request> {
    if arguments.first().map(String::as_str) == Some("--regression") {
        let [_, format, target, crash] = arguments else {
            return Err(
                "usage: cargo xtask fuzz --regression <format> <target> <crash file>".into(),
            );
        };
        let format = Format::from_name(format)?;
        return Ok(Request::Regression {
            format,
            target: format.target(target)?,
            crash: PathBuf::from(crash),
        });
    }
    let mut chosen: Option<(Format, Vec<&'static str>)> = None;
    let mut seconds = DEFAULT_SECONDS;
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        if argument == "--time" {
            let value = rest.next().ok_or("--time needs a number of seconds")?;
            seconds = value
                .parse()
                .map_err(|_| format!("--time: not a number of seconds: {value}"))?;
        } else if let Some((format, targets)) = &mut chosen {
            targets.push(format.target(argument)?);
        } else {
            chosen = Some((Format::from_name(argument)?, Vec::new()));
        }
    }
    let formats = match chosen {
        Some((format, targets)) if targets.is_empty() => vec![(format, format.targets().to_vec())],
        Some(chosen) => vec![chosen],
        None => Format::ALL
            .iter()
            .map(|format| (*format, format.targets().to_vec()))
            .collect(),
    };
    Ok(Request::Run { formats, seconds })
}

pub fn run(request: &Request) -> Result<()> {
    match request {
        Request::Run { formats, seconds } => {
            for (format, targets) in formats {
                let work = work_dir(*format)?;
                let base = base_image(*format, &work)?;
                let seeds = seeds(*format, &work)?;
                for target in targets {
                    fuzz(*format, &work, &base, &seeds, target, *seconds)?;
                }
            }
            Ok(())
        }
        Request::Regression {
            format,
            target,
            crash,
        } => {
            let base = base_image(*format, &work_dir(*format)?)?;
            regression(*format, &base, target, crash)
        }
    }
}

fn work_dir(format: Format) -> Result<PathBuf> {
    let work = build_dir()?.join("fuzz").join(format.name());
    std::fs::create_dir_all(&work)?;
    Ok(work)
}

fn base_image(format: Format, work: &Path) -> Result<PathBuf> {
    let name = format.name();
    step(&format!("making the {name} base image with mkfs"));
    format.base_image(work)
}

/// Puts the seeds of the `image` target in one directory.
fn seeds(format: Format, work: &Path) -> Result<PathBuf> {
    step(&format!("making the {} seeds with mkfs", format.name()));
    let dir = work.join("seeds");
    std::fs::create_dir_all(&dir)?;
    for (name, image) in format.seeds(work)? {
        if std::fs::metadata(&image)?.len() > MAX_LEN {
            return Err(format!("seed {name} is larger than -max_len").into());
        }
        std::fs::copy(&image, dir.join(format!("{name}.img")))?;
    }
    Ok(dir)
}

/// Runs one target; a crash fails the command and says how to keep it as a test.
fn fuzz(
    format: Format,
    work: &Path,
    base: &Path,
    seeds: &Path,
    target: &str,
    seconds: u64,
) -> Result<()> {
    let name = format.name();
    step(&format!("fuzzing {name}, `{target}`, for {seconds} s"));
    let corpus = work.join("corpus").join(target);
    let artifacts = work.join("artifacts").join(target);
    std::fs::create_dir_all(&corpus)?;
    std::fs::create_dir_all(&artifacts)?;
    let mut command = cargo(format, base)?;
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
    // It reports on stderr, which goes on to the terminal, but for one number.
    let mut child = command.stderr(Stdio::piped()).spawn()?;
    let mut runs: u64 = 0;
    for line in BufReader::new(child.stderr.take().ok_or("no stderr")?).split(b'\n') {
        let line = line?;
        let line = String::from_utf8_lossy(&line);
        if let Some(count) = line.strip_prefix("stat::number_of_executed_units:") {
            runs = count.trim().parse()?;
        }
        eprintln!("{line}");
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(format!(
            "the fuzzer found a problem ({status}); the input is in {}. Make it a regression \
             test with: cargo xtask fuzz --regression {name} {target} <file>",
            artifacts.display()
        )
        .into());
    }
    if runs == 0 {
        return Err(format!("the fuzzer has tried nothing for {name}, `{target}`").into());
    }
    eprintln!("    ok ({runs} inputs)");
    Ok(())
}

/// Writes the image a crash input stands for into the crate's `fuzz/regressions/`.
fn regression(format: Format, base: &Path, target: &str, crash: &Path) -> Result<()> {
    let name = crash
        .file_name()
        .ok_or("the crash file has no name")?
        .to_string_lossy();
    let output = format
        .dir()
        .join("regressions")
        .join(format!("{target}-{name}.txt"));
    step(&format!("writing {}", output.display()));
    let mut command = cargo(format, base)?;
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
fn cargo(format: Format, base: &Path) -> Result<Command> {
    let mut command = Command::new("rustup");
    command
        .current_dir(format.dir())
        .args(["run", &pinned_channel(format)?, "cargo"])
        // `cargo xtask` runs under the stable toolchain, which rustup and cargo announce
        // to their children; the nightly must not inherit that.
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("CARGO")
        .env("OCHRA_FUZZ_BASE", base);
    Ok(command)
}

/// The `channel` of the fuzzing crate's `rust-toolchain.toml`, the one place it is written.
fn pinned_channel(format: Format) -> Result<String> {
    let path = format.dir().join("rust-toolchain.toml");
    let text = std::fs::read_to_string(&path)?;
    text.lines()
        .find_map(|line| line.trim().strip_prefix("channel = "))
        .map(|value| value.trim_matches('"').to_string())
        .ok_or_else(|| format!("no channel in {}", path.display()).into())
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
        let ext4 = (Format::Ext4, vec!["image", "patches", "writes"]);
        let erofs = (Format::Erofs, vec!["image", "patches", "lz4"]);
        assert_eq!(
            parse(&[]).unwrap(),
            Request::Run {
                formats: vec![ext4, erofs.clone()],
                seconds: DEFAULT_SECONDS,
            }
        );
        assert_eq!(
            parse(&strings(&["erofs", "--time", "600"])).unwrap(),
            Request::Run {
                formats: vec![erofs],
                seconds: 600
            }
        );
        assert_eq!(
            parse(&strings(&["ext4", "patches"])).unwrap(),
            Request::Run {
                formats: vec![(Format::Ext4, vec!["patches"])],
                seconds: DEFAULT_SECONDS
            }
        );
        assert_eq!(
            parse(&strings(&["--regression", "ext4", "image", "crash-1"])).unwrap(),
            Request::Regression {
                format: Format::Ext4,
                target: "image",
                crash: PathBuf::from("crash-1")
            }
        );
        for bad in [
            &["nothing"][..],
            &["image"],
            &["erofs", "writes"],
            &["--time"],
            &["--time", "soon"],
            &["--regression", "ext4", "image"],
            &["--regression", "image", "crash-1"],
        ] {
            assert!(parse(&strings(bad)).is_err(), "{bad:?}");
        }
    }

    /// One nightly for every fuzzing crate, so CI and people install one.
    #[test]
    fn the_channel_is_a_dated_nightly() {
        let channel = pinned_channel(Format::Ext4).unwrap();
        assert!(channel.starts_with("nightly-20"), "{channel}");
        assert_eq!(pinned_channel(Format::Erofs).unwrap(), channel);
    }
}
