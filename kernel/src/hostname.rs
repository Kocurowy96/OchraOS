// SPDX-License-Identifier: GPL-2.0-only

//! The names of the machine and of its domain (`uname`, `/proc/sys/kernel/hostname`). The
//! kernel only keeps them; user space sets them at boot, usually from `/etc/hostname`.

use alloc::vec::Vec;

use ochra_frame::sync::IrqMutex;

/// The longest name (`__NEW_UTS_LEN`).
pub const LONGEST: usize = 64;

/// One of the two names: any bytes but NUL, which ends it.
pub struct Name(IrqMutex<([u8; LONGEST], usize)>);

pub static HOST: Name = Name::none();
pub static DOMAIN: Name = Name::none();

impl Name {
    /// What Linux calls a machine that nobody has named yet.
    const NONE: &[u8] = b"(none)";

    const fn none() -> Self {
        let mut bytes = [0; LONGEST];
        let (start, _) = bytes.split_at_mut(Self::NONE.len());
        start.copy_from_slice(Self::NONE);
        Self(IrqMutex::new((bytes, Self::NONE.len())))
    }

    pub fn get(&self) -> Vec<u8> {
        let name = self.0.lock();
        name.0[..name.1].to_vec()
    }

    /// Changes it. What is longer than a name can be is cut off.
    pub fn set(&self, name: &[u8]) {
        let end = name.iter().position(|&byte| byte == 0);
        let name = &name[..end.unwrap_or(name.len()).min(LONGEST)];
        let mut bytes = [0; LONGEST];
        bytes[..name.len()].copy_from_slice(name);
        *self.0.lock() = (bytes, name.len());
    }
}
