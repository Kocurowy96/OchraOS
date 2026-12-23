// SPDX-License-Identifier: GPL-2.0-only

//! What can go wrong, as the kernel maps it to Linux's errnos (`docs/erofs.md`).

use core::fmt;

/// Why an operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not an EROFS filesystem: no superblock magic (`EINVAL` from `mount`, as Linux).
    NotErofs,
    /// A superblock Linux does not mount either: a block size it has no support for, a root
    /// that is not a directory (`EINVAL`).
    Invalid(&'static str),
    /// Incompatible features neither this driver nor Linux knows, as bits (`EINVAL`).
    UnknownFeatures(u32),
    /// Something Linux knows but this driver does not read, such as a file compressed with
    /// zstd (`EOPNOTSUPP`, Linux's answer when it was built without that part).
    Unsupported(&'static str),
    /// A structure on the disk is inconsistent (Linux: `EFSCORRUPTED`, `EUCLEAN`).
    Corrupted(Problem),
    /// The superblock's checksum does not match (Linux: `EBADMSG`).
    BadChecksum,
    /// The image refers to a byte past the end of the device, as one cut short does (`EIO`:
    /// Linux finds out when the disk refuses the read).
    PastTheEnd(u64),
    /// The device could not be read (`EIO`).
    Io,
    /// No memory for a decompressed extent (`ENOMEM`).
    NoMemory,
    /// Something else where a directory is needed (`ENOTDIR`).
    NotDirectory,
    /// Something else where a symbolic link is needed (`EINVAL`).
    NotSymlink,
}

/// Where a problem was found, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Problem {
    pub what: &'static str,
    /// The inode's number, if it is about one.
    pub nid: Option<u64>,
}

impl Error {
    pub(crate) const fn corrupted(what: &'static str) -> Self {
        Self::Corrupted(Problem { what, nid: None })
    }

    /// Adds the inode's number to a problem that does not name one yet.
    pub(crate) fn in_inode(self, nid: u64) -> Self {
        match self {
            Self::Corrupted(problem) => Self::Corrupted(Problem {
                nid: problem.nid.or(Some(nid)),
                ..problem
            }),
            other => other,
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(nid) = self.nid {
            write!(f, "inode {nid}: ")?;
        }
        f.write_str(self.what)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotErofs => f.write_str("not an EROFS filesystem"),
            Self::Invalid(what) => f.write_str(what),
            Self::UnknownFeatures(bits) => write!(f, "unknown incompatible features {bits:#x}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Corrupted(problem) => write!(f, "corrupted: {problem}"),
            Self::BadChecksum => f.write_str("bad checksum: superblock"),
            Self::PastTheEnd(offset) => write!(f, "byte {offset} is past the end of the device"),
            Self::Io => f.write_str("I/O error"),
            Self::NoMemory => f.write_str("out of memory"),
            Self::NotDirectory => f.write_str("not a directory"),
            Self::NotSymlink => f.write_str("not a symbolic link"),
        }
    }
}
