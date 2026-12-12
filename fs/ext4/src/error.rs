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
    /// The device could not be read or written (`EIO`).
    Io,
    /// A change on a filesystem (or device) that may only be read: not opened for
    /// writing, or with a feature this driver can only read (`EROFS`).
    ReadOnly(&'static str),
    /// No free block or inode left (`ENOSPC`).
    NoSpace,
    /// A name that is already in the directory (`EEXIST`).
    Exists,
    /// A name that is not in the directory (`ENOENT`).
    NotFound,
    /// A directory that still holds entries (`ENOTEMPTY`).
    NotEmpty,
    /// A file with as many links as it may have (`EMLINK`).
    TooManyLinks,
    /// Past the largest file this filesystem can hold (`EFBIG`).
    FileTooLarge,
    /// A name that is empty, too long, "." or "..", or holds `/` or a zero byte; or a
    /// directory moved into itself (`EINVAL`; the VFS checks both before, so this only
    /// guards the crate's own callers).
    BadName,
    /// A name longer than 255 bytes, or a symlink target longer than a block
    /// (`ENAMETOOLONG`).
    NameTooLong,
    /// A directory where the change needs something else (`EISDIR`).
    IsDirectory,
    /// Something else where the change needs a directory (`ENOTDIR`).
    NotDirectory,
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
            Self::ReadOnly(why) => write!(f, "read-only: {why}"),
            Self::NoSpace => f.write_str("no space left"),
            Self::Exists => f.write_str("the name exists"),
            Self::NotFound => f.write_str("no such name"),
            Self::NotEmpty => f.write_str("the directory is not empty"),
            Self::TooManyLinks => f.write_str("too many links"),
            Self::FileTooLarge => f.write_str("file too large"),
            Self::BadName => f.write_str("not a valid name"),
            Self::NameTooLong => f.write_str("name too long"),
            Self::IsDirectory => f.write_str("is a directory"),
            Self::NotDirectory => f.write_str("not a directory"),
        }
    }
}
