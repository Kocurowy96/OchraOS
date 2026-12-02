// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sources fetched from Git at a pinned tag (musl, BusyBox). The checked-out commit must be
//! exactly the pinned one, so a moved tag cannot slip other code in.
//!
//! When the project's own server cannot be reached, a mirror may stand in: from it only the
//! pinned commit is fetched, by its hash (mirrors do not always carry the tags), and the
//! same check follows. A mirror can therefore make the build fail, never change what it
//! builds.

use std::path::Path;
use std::process::Command;

use crate::{Result, run, step};

/// A pinned source. To upgrade: change `tag` and `commit`; the commit is printed by
/// `git ls-remote <repository> <tag>` (for an annotated tag, the line ending in `^{}`).
pub struct Pinned {
    pub name: &'static str,
    pub repository: &'static str,
    pub tag: &'static str,
    pub commit: &'static str,
    /// Tried in order when `repository` fails (docs/decisions.md, 2026-12-02).
    pub mirrors: &'static [&'static str],
}

impl Pinned {
    /// Clones the source into `dest` unless it is already there, then checks the commit.
    pub fn fetch(&self, dest: &Path) -> Result<()> {
        if !dest.exists() {
            step(&format!("fetching {} {}", self.name, self.tag));
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut result = self.clone_tag(dest);
            for mirror in self.mirrors {
                let Err(error) = &result else {
                    break;
                };
                eprintln!(
                    "    {} failed ({error}); trying the mirror {mirror}",
                    self.repository
                );
                if dest.exists() {
                    std::fs::remove_dir_all(dest)?;
                }
                result = self.fetch_commit(mirror, dest);
            }
            result?;
        }
        self.verify(dest)
    }

    /// The tag from the project's own repository.
    fn clone_tag(&self, dest: &Path) -> Result<()> {
        run(Command::new("git")
            .args([
                "clone",
                "--quiet",
                "--depth",
                "1",
                "--branch",
                self.tag,
                self.repository,
            ])
            .arg(dest)
            .env("GIT_ADVICE", "0"))
    }

    /// Only the pinned commit, by its hash, from `mirror`.
    fn fetch_commit(&self, mirror: &str, dest: &Path) -> Result<()> {
        let git = |arguments: &[&str]| {
            let mut command = Command::new("git");
            command
                .arg("-C")
                .arg(dest)
                .args(arguments)
                .env("GIT_ADVICE", "0");
            command
        };
        std::fs::create_dir_all(dest)?;
        run(&mut git(&["init", "--quiet"]))?;
        run(&mut git(&[
            "fetch",
            "--quiet",
            "--depth",
            "1",
            mirror,
            self.commit,
        ]))?;
        run(&mut git(&["checkout", "--quiet", "--detach", "FETCH_HEAD"]))
    }

    /// Fails unless the checked-out commit is the pinned one.
    fn verify(&self, source: &Path) -> Result<()> {
        let output = Command::new("git")
            .arg("-C")
            .arg(source)
            .args(["rev-parse", "HEAD"])
            .output()?;
        let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if commit != self.commit {
            return Err(format!(
                "{} {} is commit {commit}, expected {}; delete {} to fetch it again",
                self.name,
                self.tag,
                self.commit,
                source.display()
            )
            .into());
        }
        Ok(())
    }
}
