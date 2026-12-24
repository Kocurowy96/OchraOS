// SPDX-License-Identifier: GPL-2.0-only

//! Extended attributes (`man 7 xattr`): more facts about a file, as names with values. No
//! filesystem here has them yet. These syscalls say so as Linux does for such a filesystem:
//! listing gives nothing, everything else `EOPNOTSUPP`. Programs that copy files (`cp -a`)
//! ask, and go on without them.

use super::paths::{lookup, read_path};
use super::{SyscallResult, files, read_string};
use crate::errno::{EOPNOTSUPP, ERANGE, Errno};

/// The directory that relative paths start from: the current one.
const AT_FDCWD: i32 = -100;

/// The file, as the first argument of these calls names it.
#[derive(Clone, Copy)]
pub enum Target {
    Path(u64),
    /// A path whose last part is not followed if it is a link (`lgetxattr`…).
    Link(u64),
    Descriptor(u64),
}

impl Target {
    fn check(self) -> Result<(), Errno> {
        match self {
            Self::Path(address) => lookup(AT_FDCWD, &read_path(address)?, true).map(drop),
            Self::Link(address) => lookup(AT_FDCWD, &read_path(address)?, false).map(drop),
            Self::Descriptor(fd) => files::open_file(fd).map(drop),
        }
    }
}

/// `getxattr`, `setxattr`, `removexattr` and the like, for the attribute named at `name`.
pub fn one(target: Target, name: u64) -> SyscallResult {
    /// `XATTR_NAME_MAX`
    const LONGEST: usize = 255;
    match read_string(name, LONGEST) {
        Ok(name) if name.is_empty() => return Err(ERANGE),
        Ok(_) => {}
        Err(None) => return Err(ERANGE),
        Err(Some(error)) => return Err(error),
    }
    target.check()?;
    Err(EOPNOTSUPP)
}

/// `listxattr` and the like: no names.
pub fn list(target: Target) -> SyscallResult {
    target.check()?;
    Ok(0)
}
