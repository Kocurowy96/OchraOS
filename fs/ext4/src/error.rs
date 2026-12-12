// SPDX-License-Identifier: GPL-2.0-only

//! What can go wrong, as the kernel maps it to Linux's errnos (`docs/ext4.md`).

use core::fmt;

/// Why an operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not an ext2/3/4 filesystem: no superblock magic (`EINVAL` from `mount`, as Linux).
    NotExt4,
    /// A feature this driver cannot handle; the filesystem is not mounted (`EINVAL`).
    Unsupported(&'static str),
    /// A structure on the disk is inconsistent (Linux: `EFSCORRUPTED`, `EUCLEAN`).
    Corrupted(Problem),
    /// A checksum does not match (Linux: `EFSBADCRC`, `EBADMSG`).
    BadChecksum(Problem),
    /// A directory entry names an inode that is not in use (Linux: `ESTALE`).
    Stale(u32),
    /// The device could not be read (`EIO`).
    Io,
}

/// Where a problem was found, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Problem {
    pub what: &'static str,
    pub inode: Option<u32>,
    pub block: Option<u64>,
}

impl Error {
    pub(crate) fn corrupted(what: &'static str) -> Self {
        Self::Corrupted(Problem {
            what,
            inode: None,
            block: None,
        })
    }

    pub(crate) fn bad_checksum(what: &'static str) -> Self {
        Self::BadChecksum(Problem {
            what,
            inode: None,
            block: None,
        })
    }

    /// Adds the inode number to a problem that does not name one yet.
    pub(crate) fn in_inode(self, inode: u32) -> Self {
        self.map_problem(|problem| Problem {
            inode: problem.inode.or(Some(inode)),
            ..problem
        })
    }

    /// Adds the block number to a problem that does not name one yet.
    pub(crate) fn in_block(self, block: u64) -> Self {
        self.map_problem(|problem| Problem {
            block: problem.block.or(Some(block)),
            ..problem
        })
    }

    fn map_problem(self, change: impl FnOnce(Problem) -> Problem) -> Self {
        match self {
            Self::Corrupted(problem) => Self::Corrupted(change(problem)),
            Self::BadChecksum(problem) => Self::BadChecksum(change(problem)),
            other => other,
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(inode) = self.inode {
            write!(f, "inode {inode}: ")?;
        }
        if let Some(block) = self.block {
            write!(f, "block {block}: ")?;
        }
        f.write_str(self.what)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotExt4 => f.write_str("not an ext2/ext3/ext4 filesystem"),
            Self::Unsupported(feature) => write!(f, "unsupported: {feature}"),
            Self::Corrupted(problem) => write!(f, "corrupted: {problem}"),
            Self::BadChecksum(problem) => write!(f, "bad checksum: {problem}"),
            Self::Stale(inode) => write!(f, "inode {inode} is not in use"),
            Self::Io => f.write_str("I/O error"),
        }
    }
}
