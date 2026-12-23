// SPDX-License-Identifier: GPL-2.0-only

//! Keeping decompressed extents between reads. An extent is longer than a page, so whoever
//! reads a file page by page would decompress each one many times without this.
//!
//! The crate has no locks, so the caller decides who may use what is kept, and when: it
//! implements [`Cache`], most simply with a [`Recent`] behind a lock of its own.

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::{Decompressed, Error};

/// Where [`Filesystem::read_cached`](crate::Filesystem::read_cached) gets decompressed
/// extents from.
pub trait Cache {
    /// The extent that byte `offset` of inode `nid` is in: one that was kept, or what
    /// `decompress` returns.
    fn get(
        &self,
        nid: u64,
        offset: u64,
        decompress: &mut dyn FnMut() -> Result<Decompressed, Error>,
    ) -> Result<Arc<Decompressed>, Error>;
}

/// Keeps nothing.
pub struct NoCache;

impl Cache for NoCache {
    fn get(
        &self,
        _nid: u64,
        _offset: u64,
        decompress: &mut dyn FnMut() -> Result<Decompressed, Error>,
    ) -> Result<Arc<Decompressed>, Error> {
        decompress().map(Arc::new)
    }
}

/// The extents used last, up to a number of bytes.
pub struct Recent {
    /// The last used one is at the end.
    extents: Vec<Arc<Decompressed>>,
    limit: usize,
}

impl Recent {
    /// Keeps at most `limit` bytes, or a single extent that is larger.
    pub const fn new(limit: usize) -> Self {
        Self {
            extents: Vec::new(),
            limit,
        }
    }

    /// The kept extent that byte `offset` of inode `nid` is in. It is now the last used.
    pub fn find(&mut self, nid: u64, offset: u64) -> Option<Arc<Decompressed>> {
        let index = self
            .extents
            .iter()
            .position(|extent| extent.bytes_from(nid, offset).is_some())?;
        self.extents.get_mut(index..)?.rotate_left(1);
        self.extents.last().cloned()
    }

    /// Keeps `extent`. Returns those that had to go for it, the ones not used for the longest
    /// time, for the caller to free when it holds no lock.
    #[must_use]
    pub fn keep(&mut self, extent: Arc<Decompressed>) -> Vec<Arc<Decompressed>> {
        let mut room = self.limit.saturating_sub(extent.size());
        // From the last used back: how many of the others still fit.
        let fits = |extent: &&Arc<Decompressed>| match room.checked_sub(extent.size()) {
            Some(left) => {
                room = left;
                true
            }
            None => false,
        };
        let kept = self.extents.iter().rev().take_while(fits).count();
        let old = self.extents.len().saturating_sub(kept);
        let gone = self.extents.drain(..old).collect();
        self.extents.push(extent);
        gone
    }

    /// The bytes it keeps now.
    pub fn size(&self) -> usize {
        self.extents.iter().map(|extent| extent.size()).sum()
    }
}
