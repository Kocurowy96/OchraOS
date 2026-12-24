// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which packages of Arch Linux the tests use, and where they come from.
//!
//! They come from the Arch Linux Archive, which keeps the repositories as they were on every
//! day, so the tests give the same results next year. Which packages, and what is in them, is
//! fixed by a list in the repository, `xtask/arch-packages.txt`:
//!
//! - `cargo xtask arch-list` makes it ([`make_list`]). Only then it is decided whether the
//!   packages are Arch's: each one's PGP signature is checked against Arch's own keyring.
//! - Every build ([`packages`]) downloads what is missing and compares the SHA-256 with the
//!   list, no more. That needs no keys and no pacman, so it also works on CI's Ubuntu.
//!
//! Everything goes to `build/arch/`; nothing is installed on the host, and the user's own GnuPG
//! directory is not touched.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::directory;
use crate::{Result, root, run, step};

/// The day whose repositories are used. To upgrade: change it, then `cargo xtask arch-list`.
const DAY: &str = "2026/12/20";
const ARCHIVE: &str = "https://archive.archlinux.org/repos";
const REPOSITORIES: [&str; 2] = ["core", "extra"];
/// What is wanted; pacman adds what these need.
const WANTED: [&str; 3] = ["bash", "coreutils", "python"];

/// Arch's keys as the package `archlinux-keyring` installs them: all packagers' keys, the main
/// keys (whose signatures make a packager's key valid), and the keys no longer trusted.
const KEYRING: &str = "/usr/share/pacman/keyrings/archlinux.gpg";
const MAIN_KEYS: &str = "/usr/share/pacman/keyrings/archlinux-trusted";
const REVOKED_KEYS: &str = "/usr/share/pacman/keyrings/archlinux-revoked";

/// One line of the list.
struct Package {
    repository: String,
    name: String,
    version: String,
    file: String,
    sha256: String,
}

impl Package {
    fn url(&self) -> String {
        let Self {
            repository, file, ..
        } = self;
        format!("{ARCHIVE}/{DAY}/{repository}/os/x86_64/{file}")
    }
}

pub fn list_file() -> PathBuf {
    root().join("xtask/arch-packages.txt")
}

/// The files of all packages on the list, downloaded if they are not there yet. Each one has
/// the SHA-256 the list says.
pub fn packages() -> Result<Vec<PathBuf>> {
    let list = read_list(&std::fs::read_to_string(list_file())?)?;
    let dir = directory()?.join("packages");
    std::fs::create_dir_all(&dir)?;
    let files: Vec<PathBuf> = list.iter().map(|package| dir.join(&package.file)).collect();
    let missing: Vec<(String, PathBuf)> = list
        .iter()
        .zip(&files)
        .filter(|(_, file)| !file.exists())
        .map(|(package, file)| (package.url(), file.clone()))
        .collect();
    if !missing.is_empty() {
        step(&format!("downloading {} Arch packages", missing.len()));
        download(&missing)?;
    }
    let sums = sha256(&files)?;
    for ((package, file), sum) in list.iter().zip(&files).zip(sums) {
        if sum != package.sha256 {
            std::fs::remove_file(file)?;
            return Err(format!(
                "{} has SHA-256 {sum}, the list says {}; the file was deleted",
                package.file, package.sha256
            )
            .into());
        }
    }
    Ok(files)
}

/// The programs in `/usr/bin` that the package `name` installs.
pub fn programs(name: &str) -> Result<Vec<String>> {
    let list = read_list(&std::fs::read_to_string(list_file())?)?;
    let index = list
        .iter()
        .position(|package| package.name == name)
        .ok_or_else(|| format!("no package {name} on the list"))?;
    let output = Command::new("tar")
        .args(["--list", "--zstd", "--force-local", "--file"])
        .arg(&packages()?[index])
        .output()?;
    if !output.status.success() {
        return Err(format!("tar cannot list {name} ({})", output.status).into());
    }
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .filter_map(|line| line.strip_prefix("usr/bin/"))
        .filter(|program| !program.is_empty())
        .map(String::from)
        .collect())
}

/// The list's lines: `repository name version file sha256`; `#` starts a comment.
fn read_list(text: &str) -> Result<Vec<Package>> {
    text.lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let fields: Vec<String> = line.split_whitespace().map(String::from).collect();
            let [repository, name, version, file, sha256] = <[String; 5]>::try_from(fields)
                .map_err(|_| format!("arch-packages.txt: five fields expected: {line}"))?;
            // It becomes a path under `build/`.
            if file.contains('/') || file.starts_with('.') || sha256.len() != 64 {
                return Err(format!("arch-packages.txt: bad file name or sum: {line}").into());
            }
            Ok(Package {
                repository,
                name,
                version,
                file,
                sha256,
            })
        })
        .collect()
}

/// Makes the list: asks pacman which packages [`WANTED`] needs on [`DAY`], downloads them with
/// their signatures, checks these, and writes the list. Needs pacman and Arch's keyring, so an
/// Arch-based host.
pub fn make_list() -> Result<()> {
    let dir = directory()?;
    let mut list = resolve(&dir)?;
    let packages = dir.join("packages");
    std::fs::create_dir_all(&packages)?;

    let mut wanted = Vec::new();
    for package in &list {
        for (url, file) in [
            (package.url(), package.file.clone()),
            (package.url() + ".sig", package.file.clone() + ".sig"),
        ] {
            let file = packages.join(file);
            if !file.exists() {
                wanted.push((url, file));
            }
        }
    }
    step(&format!(
        "downloading {} files of {} packages",
        wanted.len(),
        list.len()
    ));
    download(&wanted)?;

    let keys = Keys::prepare(&dir.join("gnupg"))?;
    step("checking the signatures");
    let files: Vec<PathBuf> = list.iter().map(|one| packages.join(&one.file)).collect();
    for file in &files {
        keys.verify(file)?;
    }
    for ((package, file), sum) in list.iter_mut().zip(&files).zip(sha256(&files)?) {
        // The database has a sum too. It is not signed, but if the two differ something is odd.
        if sum != package.sha256 {
            return Err(format!("{} is not the file in the database", file.display()).into());
        }
    }

    let mut text = format!(
        "\
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Packages of Arch Linux as of {DAY}: {wanted}, and what they need.
# Made by `cargo xtask arch-list` (xtask/src/arch/), which checked their PGP signatures
# against Arch's keyring. Do not edit.
#
# repository name version file sha256
",
        wanted = WANTED.join(", ")
    );
    for package in &list {
        let Package {
            repository,
            name,
            version,
            file,
            sha256,
        } = package;
        text += &format!("{repository} {name} {version} {file} {sha256}\n");
    }
    std::fs::write(list_file(), text)?;
    step(&format!(
        "{} packages, all signed by Arch's packagers; wrote {}",
        list.len(),
        list_file().display()
    ));
    Ok(())
}

/// Which packages are needed: pacman reads the databases of that day, and an empty list of
/// what is installed.
fn resolve(dir: &Path) -> Result<Vec<Package>> {
    let database = dir.join("database");
    if database.exists() {
        std::fs::remove_dir_all(&database)?;
    }
    for name in ["sync", "local", "cache"] {
        std::fs::create_dir_all(database.join(name))?;
    }
    step(&format!("downloading the package databases of {DAY}"));
    let databases: Vec<(String, PathBuf)> = REPOSITORIES
        .iter()
        .map(|name| {
            let file = format!("{name}.db");
            (
                format!("{ARCHIVE}/{DAY}/{name}/os/x86_64/{file}"),
                database.join("sync").join(file),
            )
        })
        .collect();
    download(&databases)?;

    // The host's own configuration has other repositories. The signatures are checked later,
    // by us: pacman only prints names here.
    let mut configuration = String::from("[options]\nArchitecture = x86_64\nSigLevel = Never\n");
    for name in REPOSITORIES {
        configuration += &format!("[{name}]\nServer = file:///nowhere\n");
    }
    let file = database.join("pacman.conf");
    std::fs::write(&file, configuration)?;
    let output = Command::new("pacman")
        .args(["-Sp", "--noconfirm", "--print-format", "%r %n %v %f %h"])
        .arg("--config")
        .arg(&file)
        .arg("--dbpath")
        .arg(&database)
        .arg("--cachedir")
        .arg(database.join("cache"))
        .args(WANTED)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("cannot start pacman: {error}"))?;
    if !output.status.success() {
        return Err(format!("pacman failed ({})", output.status).into());
    }
    let mut list = read_list(&String::from_utf8(output.stdout)?)?;
    list.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(list)
}

/// A GnuPG directory of our own, set up as `pacman-key` does it: a packager's key counts when
/// three of Arch's main keys have signed it.
struct Keys {
    home: PathBuf,
    revoked: Vec<String>,
}

impl Keys {
    fn prepare(home: &Path) -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        step("setting up Arch's keys");
        if home.exists() {
            std::fs::remove_dir_all(home)?;
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(home)?;
        let keys = Self {
            home: home.to_path_buf(),
            revoked: std::fs::read_to_string(REVOKED_KEYS)?
                .lines()
                .map(String::from)
                .collect(),
        };
        // Our own key exists only to say "these main keys are really Arch's".
        run(keys.gpg().args([
            "--quick-generate-key",
            "OchraOS package list",
            "ed25519",
            "cert",
            "never",
        ]))?;
        run(keys.gpg().args(["--import", KEYRING]))?;
        run(keys.gpg().args(["--import-ownertrust", MAIN_KEYS]))?;
        for line in std::fs::read_to_string(MAIN_KEYS)?.lines() {
            let fingerprint = line.split(':').next().unwrap_or_default();
            run(keys.gpg().args(["--yes", "--quick-lsign-key", fingerprint]))?;
        }
        run(keys.gpg().arg("--check-trustdb"))?;
        Ok(keys)
    }

    fn gpg(&self) -> Command {
        let mut gpg = Command::new("gpg");
        gpg.arg("--homedir")
            .arg(&self.home)
            .args(["--batch", "--quiet", "--no-tty", "--no-auto-check-trustdb"])
            .args(["--pinentry-mode", "loopback", "--passphrase", ""])
            .args(["--trust-model", "pgp", "--marginals-needed", "3"])
            // Never ask a key server: only the keys in the keyring count.
            .args(["--no-auto-key-retrieve", "--no-auto-key-locate"])
            .stdin(Stdio::null());
        gpg
    }

    /// Fails unless `file` has a good signature by a key that Arch's main keys vouch for.
    fn verify(&self, file: &Path) -> Result<()> {
        let mut signature = file.as_os_str().to_owned();
        signature.push(".sig");
        let output = self
            .gpg()
            .args(["--status-fd", "1", "--verify"])
            .arg(signature)
            .arg(file)
            .output()?;
        let status = String::from_utf8_lossy(&output.stdout).into_owned();
        judge(&status, &self.revoked)
            .and_then(|()| match output.status.success() {
                true => Ok(()),
                false => Err(format!("gpg failed ({})", output.status)),
            })
            .map_err(|problem| {
                let said = String::from_utf8_lossy(&output.stderr);
                format!("{}: {problem}\n{said}", file.display()).into()
            })
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        // The agent that `gpg` started for this directory.
        let _ = Command::new("gpgconf")
            .arg("--homedir")
            .arg(&self.home)
            .args(["--kill", "all"])
            .status();
    }
}

/// Reads gpg's status lines (`doc/DETAILS` in GnuPG): exactly one signature, valid, by a fully
/// trusted key that is not on Arch's list of revoked ones.
fn judge(status: &str, revoked: &[String]) -> std::result::Result<(), String> {
    let mut lines: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for line in status.lines() {
        if let Some(line) = line.strip_prefix("[GNUPG:] ") {
            let (keyword, rest) = line.split_once(' ').unwrap_or((line, ""));
            lines.entry(keyword).or_default().push(rest);
        }
    }
    for bad in [
        "BADSIG",
        "ERRSIG",
        "EXPSIG",
        "EXPKEYSIG",
        "REVKEYSIG",
        "NO_PUBKEY",
    ] {
        if lines.contains_key(bad) {
            return Err(format!("the signature is not good ({bad})"));
        }
    }
    let [valid] = lines.get("VALIDSIG").map_or(&[][..], Vec::as_slice) else {
        return Err(String::from("not exactly one valid signature"));
    };
    if !lines.contains_key("GOODSIG") || !lines.contains_key("TRUST_FULLY") {
        return Err(String::from(
            "Arch's main keys do not vouch for the signer's key",
        ));
    }
    // The first field is the key that signed, the last one the primary key it belongs to.
    let mut fingerprints = valid.split(' ');
    let signer = fingerprints.next().unwrap_or_default();
    let primary = fingerprints.next_back().unwrap_or(signer);
    if [signer, primary]
        .iter()
        .any(|key| revoked.iter().any(|one| one == key))
    {
        return Err(format!("the signer's key {primary} was revoked by Arch"));
    }
    Ok(())
}

/// Downloads every `(url, file)`, a few at a time. A file appears under its name only when it
/// is complete.
fn download(wanted: &[(String, PathBuf)]) -> Result<()> {
    let partial = |file: &Path| file.with_added_extension("partial");
    if wanted.is_empty() {
        return Ok(());
    }
    let mut curl = Command::new("curl");
    curl.args(["--fail", "--location", "--silent", "--show-error"])
        .args(["--proto", "=https", "--tlsv1.2", "--retry", "3"])
        .args(["--parallel", "--parallel-max", "4", "--fail-early"]);
    for (url, file) in wanted {
        curl.arg("--output").arg(partial(file)).arg(url);
    }
    run(&mut curl)?;
    for (_, file) in wanted {
        std::fs::rename(partial(file), file)?;
    }
    Ok(())
}

/// The SHA-256 of each file, in order.
fn sha256(files: &[PathBuf]) -> Result<Vec<String>> {
    let output = Command::new("sha256sum").args(files).output()?;
    if !output.status.success() {
        return Err(format!(
            "sha256sum failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let sums: Vec<String> = String::from_utf8(output.stdout)?
        .lines()
        .filter_map(|line| Some(line.split_whitespace().next()?.to_string()))
        .collect();
    if sums.len() != files.len() {
        return Err("sha256sum did not print a line for each file".into());
    }
    Ok(sums)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGNER: &str = "1111111111111111111111111111111111111111";
    const PRIMARY: &str = "2222222222222222222222222222222222222222";

    fn status(lines: &[&str]) -> String {
        lines
            .iter()
            .map(|line| format!("[GNUPG:] {line}\n"))
            .collect()
    }

    fn valid() -> String {
        format!("VALIDSIG {SIGNER} 2026-12-01 1764547200 0 4 0 22 10 00 {PRIMARY}")
    }

    #[test]
    fn a_good_signature_by_a_trusted_key_passes() {
        let good = status(&["NEWSIG", "GOODSIG 1 A", &valid(), "TRUST_FULLY 0 pgp"]);
        assert_eq!(judge(&good, &[]), Ok(()));
        assert_eq!(judge(&good, &[String::from("33")]), Ok(()));
    }

    #[test]
    fn everything_else_is_refused() {
        let valid = valid();
        let refused: &[&[&str]] = &[
            &[],
            &["GOODSIG 1 A", "TRUST_FULLY 0 pgp"],
            &["GOODSIG 1 A", &valid, "TRUST_MARGINAL 0 pgp"],
            &["GOODSIG 1 A", &valid, "TRUST_UNDEFINED 0 pgp"],
            &["GOODSIG 1 A", &valid, "TRUST_NEVER 0 pgp"],
            &["EXPKEYSIG 1 A", &valid, "TRUST_FULLY 0 pgp"],
            &["REVKEYSIG 1 A", &valid, "TRUST_FULLY 0 pgp"],
            &["BADSIG 1 A", "TRUST_FULLY 0 pgp"],
            // Two signatures: one good one must not cover for the other.
            &["GOODSIG 1 A", &valid, &valid, "TRUST_FULLY 0 pgp"],
            &["GOODSIG 1 A", &valid, "TRUST_FULLY 0 pgp", "BADSIG 1 B"],
        ];
        for lines in refused {
            assert!(judge(&status(lines), &[]).is_err(), "{lines:?}");
        }
    }

    #[test]
    fn a_revoked_key_is_refused() {
        let good = status(&["GOODSIG 1 A", &valid(), "TRUST_FULLY 0 pgp"]);
        for key in [SIGNER, PRIMARY] {
            assert!(judge(&good, &[String::from(key)]).is_err());
        }
    }

    #[test]
    fn the_list_is_read_strictly() {
        let sum = "a".repeat(64);
        let good = format!("# comment\n\ncore bash 5.3-1 bash-5.3-1.pkg.tar.zst {sum}\n");
        let list = read_list(&good).expect("a good list");
        assert_eq!(list.len(), 1);
        assert_eq!((&*list[0].name, &*list[0].version), ("bash", "5.3-1"));
        for bad in [
            format!("core bash 5.3-1 ../bash.pkg.tar.zst {sum}"),
            format!("core bash 5.3-1 .bash {sum}"),
            format!("core bash 5.3-1 {sum}"),
            String::from("core bash 5.3-1 bash.pkg.tar.zst abc"),
        ] {
            assert!(read_list(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_list_in_the_repository_is_readable() {
        let text = std::fs::read_to_string(list_file()).expect("arch-packages.txt");
        let list = read_list(&text).expect("a good list");
        for name in WANTED {
            assert!(list.iter().any(|package| package.name == name), "{name}");
        }
    }
}
