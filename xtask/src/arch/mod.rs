// SPDX-License-Identifier: MIT OR Apache-2.0

//! Arch Linux as a test of the kernel (stage 4): its own bash, coreutils and python, linked
//! against glibc and loaded by its `ld.so`, run in OchraOS and on the host, and must print the
//! same.
//!
//! - [`packages`]: which packages, where from, and their signatures;
//! - [`image`]: the root filesystem made of them, as a directory and as a disk;
//! - [`test`]: `cargo xtask test-arch`.
//!
//! These tests are apart from `cargo xtask test`: they need more memory and time, and a
//! download of about 56 MiB the first time.

pub mod image;
pub mod packages;
pub mod test;

use std::path::PathBuf;

use crate::{Result, build_dir};

/// Where everything about Arch Linux goes.
fn directory() -> Result<PathBuf> {
    Ok(build_dir()?.join("arch"))
}
