// SPDX-License-Identifier: GPL-2.0-only

//! Places for open files that have no name in any filesystem: pipes, and the console that init
//! starts with. The links in `/proc/<pid>/fd` lead to such a file all the same (a shell gives
//! `/dev/fd/63` to a program as the name of a pipe), so opening one must find the file itself.

use alloc::sync::Arc;
use core::any::Any;

use super::{Inode, InodeRef, Metadata, Path};
use crate::errno::{EPERM, Errno};
use crate::file::File;
use crate::pipe::{self, Pipe};

/// The inode of a file without a name.
struct Unnamed {
    metadata: Metadata,
    pipe: Option<Arc<Pipe>>,
}

/// Where `file` is: the place it was opened at, or for one without a name, a place of its own.
pub fn place_of(file: &dyn File) -> Path {
    if let Some(path) = file.path() {
        return path;
    }
    let inode: InodeRef = Arc::new(Unnamed {
        metadata: file.stat(),
        pipe: file.pipe().cloned(),
    });
    Path::outside(inode)
}

impl Inode for Unnamed {
    fn metadata(&self) -> Metadata {
        self.metadata
    }

    fn set_metadata(&self, _change: &mut dyn FnMut(&mut Metadata)) -> Result<(), Errno> {
        Err(EPERM)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn open(&self, _path: &Path, access_mode: u32) -> Option<Result<Arc<dyn File>, Errno>> {
        self.pipe
            .as_ref()
            .map(|pipe| Ok(pipe::open(pipe, access_mode)))
    }
}
