// SPDX-License-Identifier: MIT OR Apache-2.0

//! The root filesystem's files, described once and written in two forms: the initramfs (a
//! cpio archive, `cpio`) and a directory on the host from which `mkfs.ext4 -d` fills the
//! ext4 test partition (`disk`). Everything belongs to root; modes are given explicitly, so
//! the host's umask and owner never leak in.

use std::path::Path;

use crate::Result;
use crate::cpio::Archive;

pub enum Node {
    Directory,
    File { permissions: u32, data: Vec<u8> },
    Symlink { target: String },
}

/// Paths without a leading slash (`bin/busybox`), in the order they were added: a
/// directory always before what is in it.
#[derive(Default)]
pub struct Tree {
    pub entries: Vec<(String, Node)>,
}

impl Tree {
    pub fn directory(&mut self, path: &str) {
        self.entries.push((path.to_string(), Node::Directory));
    }

    pub fn file(&mut self, path: &str, permissions: u32, data: Vec<u8>) {
        self.entries
            .push((path.to_string(), Node::File { permissions, data }));
    }

    pub fn symlink(&mut self, path: &str, target: &str) {
        let target = target.to_string();
        self.entries
            .push((path.to_string(), Node::Symlink { target }));
    }

    /// The tree as a cpio archive.
    pub fn archive(&self) -> Vec<u8> {
        let mut archive = Archive::default();
        for (path, node) in &self.entries {
            match node {
                Node::Directory => archive.directory(path),
                Node::File { permissions, data } => archive.file(path, *permissions, data),
                Node::Symlink { target } => archive.symlink(path, target),
            }
        }
        archive.finish()
    }

    /// Writes the tree into `dir`, which must not exist yet.
    pub fn write_to(&self, dir: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        std::fs::create_dir(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
        for (path, node) in &self.entries {
            let at = dir.join(path);
            match node {
                Node::Directory => {
                    std::fs::create_dir(&at)?;
                    std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755))?;
                }
                Node::File { permissions, data } => {
                    std::fs::write(&at, data)?;
                    std::fs::set_permissions(&at, std::fs::Permissions::from_mode(*permissions))?;
                }
                Node::Symlink { target } => std::os::unix::fs::symlink(target, &at)?,
            }
        }
        Ok(())
    }
}
