// SPDX-License-Identifier: GPL-2.0-only

//! The changes the kernel asks for: creating, linking, unlinking and renaming files,
//! writing and truncating them, and freeing a file once nothing uses it.
//!
//! Every operation names inodes by number and reads them from the disk, which is the truth
//! while the kernel holds the volume's lock; it writes back every inode it changes and
//! returns the ones the caller may hold a copy of. Linux's link counting is kept:
//! a directory counts "." and each subdirectory's "..", and a file whose last name goes
//! keeps its blocks until [`release`](Filesystem::release), when it is no longer open.
//!
//! The VFS checks permissions and most argument errors first; the checks here keep the
//! filesystem consistent whatever the caller does.

use crate::allocation::Reserve;
use crate::directory::MAX_NAME;
use crate::file::ZerosInHoles;
use crate::filesystem::{Filesystem, ROOT};
use crate::inode::{BLOCK_SIZE, FileType, Inode, Time, flags};
use crate::superblock::incompat;
use crate::{Device, Error};

/// How far up `rename` follows ".." looking for the directory it moves.
const MAX_DEPTH: u32 = 4096;

/// Linux's `EXT4_LINK_MAX`: the most links a file may have.
pub const LINK_MAX: u16 = 65000;

/// The flags a new regular file does not take over from its directory (Linux's
/// `EXT4_REG_FLMASK` leaves out synchronous directories, top of hierarchy, case folding
/// and project inheritance).
const NOT_FOR_FILES: u32 = 0x0001_0000 | 0x0002_0000 | 0x4000_0000 | 0x2000_0000;
/// The only flags other new files take over (`EXT4_OTHER_FLMASK`): no dump, no atime.
const FOR_OTHERS: u32 = 0x0000_0040 | 0x0000_0080;

/// Who asks and when.
#[derive(Clone, Copy, Debug)]
pub struct Context {
    /// The time to record.
    pub now: Time,
    /// Whether the caller may use the blocks kept for root (`CAP_SYS_RESOURCE`, or the
    /// user or group `s_resuid`/`s_resgid` name).
    pub privileged: bool,
}

impl Context {
    fn reserve(&self) -> Reserve {
        if self.privileged {
            Reserve::Privileged
        } else {
            Reserve::User
        }
    }
}

/// A new inode's attributes, as the VFS works them out.
#[derive(Clone, Copy, Debug)]
pub struct NewInode {
    pub file_type: FileType,
    /// The permission bits and the set-user-ID, set-group-ID and sticky bits.
    pub permissions: u16,
    pub uid: u32,
    pub gid: u32,
    /// For a device node, its number as `st_rdev` encodes it.
    pub device: u64,
}

/// What [`create`](Filesystem::create) changed.
#[derive(Clone, Debug)]
pub struct Created {
    pub inode: Inode,
    pub parent: Inode,
}

/// What [`unlink`](Filesystem::unlink) and [`rmdir`](Filesystem::rmdir) changed: the inode
/// that lost a name (to release once it has no links and is not open), and the directory.
#[derive(Clone, Debug)]
pub struct Removed {
    pub inode: Inode,
    pub parent: Inode,
}

/// What [`rename`](Filesystem::rename) changed: the inode that moved, both directories
/// (the same one twice if it stayed), and the inode the new name named before, if any (to
/// release once it has no links and is not open).
#[derive(Clone, Debug)]
pub struct Renamed {
    pub moved: Inode,
    pub old_parent: Inode,
    pub new_parent: Inode,
    pub replaced: Option<Inode>,
}

impl<D: Device> Filesystem<D> {
    /// Creates `name` in directory `parent`: a file, directory, symlink (to `target`),
    /// device node, FIFO or socket.
    pub fn create(
        &mut self,
        parent: u32,
        name: &[u8],
        new: NewInode,
        target: &[u8],
        context: Context,
    ) -> Result<Created, Error> {
        check_name(name)?;
        let mut directory = self.read_directory_for_change(parent)?;
        if self.lookup(&directory, name)?.is_some() {
            return Err(Error::Exists);
        }
        let is_directory = new.file_type == FileType::Directory;
        if is_directory && directory.links >= LINK_MAX {
            return Err(Error::TooManyLinks);
        }
        let symlink_is_fast = target.len() < BLOCK_SIZE;
        if new.file_type == FileType::Symlink {
            // The target and its zero byte must fit in a block (Linux's `ext4_symlink`).
            if target.is_empty() {
                return Err(Error::NotFound);
            }
            if target.len() >= self.block_len() {
                return Err(Error::NameTooLong);
            }
        }

        let number = self.allocate_inode(parent, is_directory)?;
        let generation = self.next_generation();
        let mut inode = Inode::new(
            number,
            new.file_type,
            generation,
            context.now,
            &self.superblock,
        )?;
        inode.permissions = new.permissions & 0o7777;
        inode.uid = new.uid;
        inode.gid = new.gid;
        inode.flags = inherited_flags(directory.flags, new.file_type);
        let mapped = match new.file_type {
            FileType::Regular | FileType::Directory => true,
            FileType::Symlink => !symlink_is_fast,
            _ => false,
        };
        if mapped && self.superblock.has_incompat(incompat::EXTENTS) {
            inode.flags |= flags::EXTENTS;
            Self::init_extent_root(&mut inode)?;
        }
        let made = self.fill_new_inode(&mut inode, &new, parent, target, context);
        let added = made.and_then(|()| {
            self.write_inode(&inode)?;
            self.add_entry(
                &mut directory,
                name,
                number,
                new.file_type,
                context.reserve(),
            )
        });
        if let Err(error) = added {
            // Undo: the inode goes back, with whatever blocks it got.
            inode.links = 0;
            let _ = self.free_inode_and_blocks(&mut inode, context);
            return Err(error);
        }
        if is_directory {
            increase_links(&mut directory);
        }
        directory.modified = context.now;
        directory.changed = context.now;
        self.write_inode(&directory)?;
        Ok(Created {
            inode,
            parent: directory,
        })
    }

    /// Adds the name `name` in directory `parent` for inode `number` (not a directory).
    pub fn link(
        &mut self,
        number: u32,
        parent: u32,
        name: &[u8],
        context: Context,
    ) -> Result<Created, Error> {
        check_name(name)?;
        let mut inode = self.read_inode(number)?;
        if inode.is_directory() {
            return Err(Error::IsDirectory);
        }
        if inode.links >= LINK_MAX {
            return Err(Error::TooManyLinks);
        }
        let mut directory = self.read_directory_for_change(parent)?;
        if self.lookup(&directory, name)?.is_some() {
            return Err(Error::Exists);
        }
        self.add_entry(
            &mut directory,
            name,
            number,
            inode.file_type,
            context.reserve(),
        )?;
        inode.links = inode.links.saturating_add(1);
        inode.changed = context.now;
        self.write_inode(&inode)?;
        directory.modified = context.now;
        directory.changed = context.now;
        self.write_inode(&directory)?;
        Ok(Created {
            inode,
            parent: directory,
        })
    }

    /// Removes the name `name` (not a directory) from directory `parent`.
    pub fn unlink(&mut self, parent: u32, name: &[u8], context: Context) -> Result<Removed, Error> {
        check_name(name)?;
        let mut directory = self.read_directory_for_change(parent)?;
        let number = self.lookup(&directory, name)?.ok_or(Error::NotFound)?;
        let mut inode = self.read_inode(number)?;
        if inode.is_directory() {
            return Err(Error::IsDirectory);
        }
        self.remove_entry(&directory, name)?;
        inode.links = inode.links.saturating_sub(1);
        inode.changed = context.now;
        self.write_inode(&inode)?;
        directory.modified = context.now;
        directory.changed = context.now;
        self.write_inode(&directory)?;
        Ok(Removed {
            inode,
            parent: directory,
        })
    }

    /// Removes the empty directory `name` from directory `parent`.
    pub fn rmdir(&mut self, parent: u32, name: &[u8], context: Context) -> Result<Removed, Error> {
        check_name(name)?;
        let mut directory = self.read_directory_for_change(parent)?;
        let number = self.lookup(&directory, name)?.ok_or(Error::NotFound)?;
        let mut inode = self.read_inode(number)?;
        if !inode.is_directory() {
            return Err(Error::NotDirectory);
        }
        if !self.is_empty_directory(&inode)? {
            return Err(Error::NotEmpty);
        }
        self.remove_entry(&directory, name)?;
        // Its own "." and its name both go (Linux's `ext4_rmdir` clears the count).
        inode.links = 0;
        inode.changed = context.now;
        self.write_inode(&inode)?;
        decrease_links(&mut directory);
        directory.modified = context.now;
        directory.changed = context.now;
        self.write_inode(&directory)?;
        Ok(Removed {
            inode,
            parent: directory,
        })
    }

    /// Renames `old_name` in `old_parent` to `new_name` in `new_parent`, replacing what
    /// `new_name` named (a file by a file, an empty directory by a directory).
    pub fn rename(
        &mut self,
        old_parent: u32,
        old_name: &[u8],
        new_parent: u32,
        new_name: &[u8],
        context: Context,
    ) -> Result<Renamed, Error> {
        check_name(old_name)?;
        check_name(new_name)?;
        let old_directory = self.read_directory_for_change(old_parent)?;
        let new_directory = self.read_directory_for_change(new_parent)?;
        let number = self
            .lookup(&old_directory, old_name)?
            .ok_or(Error::NotFound)?;
        let mut moved = self.read_inode(number)?;
        let target = self.lookup(&new_directory, new_name)?;
        let unchanged = Renamed {
            moved: moved.clone(),
            old_parent: old_directory.clone(),
            new_parent: new_directory.clone(),
            replaced: None,
        };
        // The same name, or two names of one inode: nothing to do (POSIX).
        if target == Some(number) {
            return Ok(unchanged);
        }
        let moves_directory = moved.is_directory();
        let changes_parent = old_parent != new_parent;
        let mut replaced = match target {
            Some(target) => Some(self.read_inode(target)?),
            None => None,
        };
        if let Some(replaced) = &replaced {
            match (moves_directory, replaced.is_directory()) {
                (true, false) => return Err(Error::NotDirectory),
                (false, true) => return Err(Error::IsDirectory),
                (true, true) if !self.is_empty_directory(replaced)? => return Err(Error::NotEmpty),
                _ => {}
            }
        }
        if moves_directory && changes_parent {
            self.check_not_inside(number, new_parent)?;
            if replaced.is_none() && new_directory.links >= LINK_MAX {
                return Err(Error::TooManyLinks);
            }
        }

        // The new name first, so the inode always has one of its names.
        let mut new_directory = new_directory;
        match &mut replaced {
            Some(replaced) => {
                self.replace_entry(&new_directory, new_name, number, moved.file_type)?;
                replaced.links = if replaced.is_directory() {
                    0
                } else {
                    replaced.links.saturating_sub(1)
                };
                replaced.changed = context.now;
                self.write_inode(replaced)?;
            }
            None => {
                self.add_entry(
                    &mut new_directory,
                    new_name,
                    number,
                    moved.file_type,
                    context.reserve(),
                )?;
            }
        }
        if moves_directory && changes_parent && replaced.is_none() {
            increase_links(&mut new_directory);
        }
        new_directory.modified = context.now;
        new_directory.changed = context.now;
        self.write_inode(&new_directory)?;

        // The old directory again from the disk: it may be the new one, just changed.
        let mut old_directory = self.read_directory_for_change(old_parent)?;
        self.remove_entry(&old_directory, old_name)?;
        if moves_directory {
            // A directory replaced in the same directory loses the parent a link too.
            if changes_parent || replaced.is_some() {
                decrease_links(&mut old_directory);
            }
        }
        old_directory.modified = context.now;
        old_directory.changed = context.now;
        self.write_inode(&old_directory)?;

        if moves_directory && changes_parent {
            self.set_parent(&mut moved, new_parent)?;
        }
        moved.changed = context.now;
        self.write_inode(&moved)?;
        let new_directory = self.read_directory_for_change(new_parent)?;
        Ok(Renamed {
            moved,
            old_parent: old_directory,
            new_parent: new_directory,
            replaced,
        })
    }

    /// Writes `data` at byte `offset` of file `number`, growing it if the data goes past its
    /// end; returns the inode and how many bytes went in. Like Linux, a write that runs out
    /// of space part way is short, not a failure: the file keeps what was written.
    pub fn write(
        &mut self,
        number: u32,
        offset: u64,
        data: &[u8],
        context: Context,
    ) -> Result<(Inode, usize), Error> {
        let mut inode = self.read_regular_for_change(number)?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::FileTooLarge)?;
        if end > self.max_file_size(&inode) {
            return Err(Error::FileTooLarge);
        }
        if offset > inode.size {
            self.zero_tail(&inode, inode.size)?;
        }
        let mut done = 0;
        let result = self.write_into(
            &mut inode,
            offset,
            data,
            context.reserve(),
            ZerosInHoles::Allocate,
            &mut done,
        );
        if done > 0 {
            inode.size = inode.size.max(offset.saturating_add(done as u64));
            inode.modified = context.now;
            inode.changed = context.now;
        }
        self.write_inode(&inode)?;
        match result {
            Err(error) if done == 0 => Err(error),
            _ => Ok((inode, done)),
        }
    }

    /// Gives file `number` blocks for the bytes `offset..offset + length` ahead of their
    /// data (unwritten extents, or zeroed blocks with a block map) and grows it to cover
    /// them: what `write()` does before the page cache writes the data back with
    /// [`write_data`](Self::write_data). Returns the inode and how many of the bytes got
    /// blocks: when the space runs out part way, the file grows only over those.
    pub fn reserve(
        &mut self,
        number: u32,
        offset: u64,
        length: u64,
        context: Context,
    ) -> Result<(Inode, u64), Error> {
        let mut inode = self.read_regular_for_change(number)?;
        let end = offset.checked_add(length).ok_or(Error::FileTooLarge)?;
        if end > self.max_file_size(&inode) {
            return Err(Error::FileTooLarge);
        }
        if length == 0 {
            return Ok((inode, 0));
        }
        if offset > inode.size {
            self.zero_tail(&inode, inode.size)?;
        }
        let block_bytes = self.superblock.block_bytes();
        let first = u32::try_from(offset.checked_div(block_bytes).unwrap_or(0))
            .map_err(|_| Error::FileTooLarge)?;
        let last = end.div_ceil(block_bytes);
        let count = u32::try_from(last.saturating_sub(u64::from(first)))
            .map_err(|_| Error::FileTooLarge)?;
        let mut blocks = 0;
        let result = self.reserve_blocks(&mut inode, first, count, context.reserve(), &mut blocks);
        // The bytes the blocks with disk blocks cover.
        let covered = u64::from(first)
            .saturating_add(blocks)
            .saturating_mul(block_bytes)
            .min(end)
            .saturating_sub(offset);
        if covered > 0 {
            inode.size = inode.size.max(offset.saturating_add(covered));
            inode.modified = context.now;
            inode.changed = context.now;
        }
        self.write_inode(&inode)?;
        match result {
            Err(error) if covered == 0 => Err(error),
            _ => Ok((inode, covered)),
        }
    }

    /// Writes `data` back at byte `offset` of file `number` (the page cache's writeback):
    /// only what is inside the file's size; neither the size nor the times change. A block
    /// of a hole that would get only zeros stays a hole: the zeros around the bytes a page
    /// holds are not data, and must not use space.
    pub fn write_data(
        &mut self,
        number: u32,
        offset: u64,
        data: &[u8],
        context: Context,
    ) -> Result<Inode, Error> {
        let mut inode = self.read_regular_for_change(number)?;
        let inside = inode.size.saturating_sub(offset);
        let count = usize::try_from(inside).map_or(data.len(), |inside| inside.min(data.len()));
        let data = data.get(..count).unwrap_or(&[]);
        if data.is_empty() {
            return Ok(inode);
        }
        let mut done = 0;
        let result = self.write_into(
            &mut inode,
            offset,
            data,
            context.reserve(),
            ZerosInHoles::Skip,
            &mut done,
        );
        self.write_inode(&inode)?;
        result.map(|()| inode)
    }

    /// Makes file `number` `size` bytes long.
    pub fn truncate(&mut self, number: u32, size: u64, context: Context) -> Result<Inode, Error> {
        let mut inode = self.read_regular_for_change(number)?;
        if size == inode.size {
            return Ok(inode);
        }
        self.set_size(&mut inode, size)?;
        inode.modified = context.now;
        inode.changed = context.now;
        self.write_inode(&inode)?;
        Ok(inode)
    }

    /// Frees inode `number` and its blocks if it has no links left; the kernel calls this
    /// when the last user of the inode goes.
    pub fn release(&mut self, number: u32, context: Context) -> Result<(), Error> {
        let mut inode = self.read_inode_for_change(number)?;
        if inode.links > 0 {
            return Ok(());
        }
        self.free_inode_and_blocks(&mut inode, context)
    }

    /// Writes `inode` with its changed attributes (`chmod`, `chown`, `utimes`): permissions,
    /// owner and times; nothing else of it is taken.
    pub fn set_attributes(&mut self, inode: &Inode) -> Result<Inode, Error> {
        let mut stored = self.read_inode_for_change(inode.number)?;
        stored.permissions = inode.permissions & 0o7777;
        stored.uid = inode.uid;
        stored.gid = inode.gid;
        stored.accessed = inode.accessed;
        stored.modified = inode.modified;
        stored.changed = inode.changed;
        self.write_inode(&stored)?;
        Ok(stored)
    }

    /// Frees `inode`'s blocks, its xattr block and the inode (Linux's `ext4_evict_inode`
    /// and `ext4_free_inode`): it keeps its type, with no size and a deletion time.
    fn free_inode_and_blocks(&mut self, inode: &mut Inode, context: Context) -> Result<(), Error> {
        self.free_from(inode, 0)?;
        if inode.uses_extents() {
            Self::init_extent_root(inode)?;
        }
        if inode.xattr_block != 0 {
            self.release_xattr_block(inode)?;
        }
        inode.size = 0;
        inode.deleted = u32::try_from(context.now.seconds.max(0)).unwrap_or(u32::MAX);
        self.write_inode(inode)?;
        self.free_inode(inode.number, inode.is_directory())
    }

    /// What `create` adds to the new inode for its type: links, a directory's first block,
    /// a symlink's target, a device number.
    fn fill_new_inode(
        &mut self,
        inode: &mut Inode,
        new: &NewInode,
        parent: u32,
        target: &[u8],
        context: Context,
    ) -> Result<(), Error> {
        inode.links = 1;
        match new.file_type {
            FileType::Directory => {
                inode.links = 2;
                self.init_directory(inode, parent, context.reserve())?;
            }
            FileType::Symlink if target.len() < BLOCK_SIZE => {
                // A fast symlink: the target in `i_block`, a zero byte after it.
                let mut block = [0; BLOCK_SIZE];
                if let Some(place) = block.get_mut(..target.len()) {
                    place.copy_from_slice(target);
                }
                inode.block = block;
                inode.size = target.len() as u64;
            }
            FileType::Symlink => {
                let mut block = alloc::vec![0; self.block_len()];
                if let Some(place) = block.get_mut(..target.len()) {
                    place.copy_from_slice(target);
                }
                self.put_new_block(inode, 0, &block, context.reserve())?;
                inode.size = target.len() as u64;
            }
            FileType::CharacterDevice | FileType::BlockDevice => inode.set_device(new.device),
            FileType::Regular | FileType::Fifo | FileType::Socket => {}
        }
        Ok(())
    }

    /// A directory to change: in use, a directory.
    fn read_directory_for_change(&self, number: u32) -> Result<Inode, Error> {
        let directory = self.read_inode_for_change(number)?;
        if !directory.is_directory() {
            return Err(Error::NotDirectory);
        }
        if directory.links == 0 {
            // Removed while still open: nothing may be added (Linux: ENOENT).
            return Err(Error::NotFound);
        }
        Ok(directory)
    }

    /// A regular file whose data is to change (it may have no names left but be open).
    fn read_regular_for_change(&self, number: u32) -> Result<Inode, Error> {
        let inode = self.read_inode_for_change(number)?;
        match inode.file_type {
            FileType::Regular => Ok(inode),
            FileType::Directory => Err(Error::IsDirectory),
            _ => Err(Error::BadName),
        }
    }

    /// Refuses to move directory `moved` into `destination` when `destination` is
    /// `moved` or below it: walks up from `destination` by "..".
    fn check_not_inside(&self, moved: u32, destination: u32) -> Result<(), Error> {
        let mut current = destination;
        // Each step goes one directory up. A path is at most 4096 bytes (PATH_MAX), so no
        // directory a process can reach is 4096 levels deep: more steps mean a loop.
        for _ in 0..MAX_DEPTH {
            if current == moved {
                return Err(Error::BadName);
            }
            if current == ROOT {
                return Ok(());
            }
            let directory = self.read_inode(current)?;
            current = self
                .lookup(&directory, b"..")?
                .ok_or(Error::corrupted("directory without \"..\"").in_inode(current))?;
        }
        Err(Error::corrupted("directories form a loop"))
    }

    /// A generation number for a new inode (Linux takes a random one; any value works, it
    /// only has to differ from the last inode with the same number, for NFS).
    fn next_generation(&mut self) -> u32 {
        self.generation = self
            .generation
            .wrapping_mul(1_103_515_245)
            .wrapping_add(12_345);
        self.generation
    }
}

/// A name a directory can hold.
fn check_name(name: &[u8]) -> Result<(), Error> {
    if name.len() > MAX_NAME {
        return Err(Error::NameTooLong);
    }
    if name.is_empty()
        || name == b"."
        || name == b".."
        || name.iter().any(|byte| *byte == b'/' || *byte == 0)
    {
        return Err(Error::BadName);
    }
    Ok(())
}

/// The flags a new inode of `file_type` takes over from its directory's (Linux's
/// `ext4_mask_flags`).
fn inherited_flags(parent: u32, file_type: FileType) -> u32 {
    let inherited = parent & flags::INHERITED;
    match file_type {
        FileType::Directory => inherited,
        FileType::Regular => inherited & !NOT_FOR_FILES,
        _ => inherited & FOR_OTHERS,
    }
}

/// One more subdirectory. A directory at 1 has too many to count and stays there (Linux's
/// `dir_nlink`; the driver refuses to reach the limit, so only a directory Linux made can
/// be there).
fn increase_links(directory: &mut Inode) {
    if directory.links != 1 {
        directory.links = directory.links.saturating_add(1);
    }
}

/// One subdirectory less; a count of 1 (uncounted) or 2 (none left) stays (Linux's
/// `ext4_dec_count`).
fn decrease_links(directory: &mut Inode) {
    if directory.links > 2 {
        directory.links = directory.links.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_checked() {
        assert_eq!(check_name(b"file"), Ok(()));
        for bad in [&b""[..], b".", b"..", b"a/b", b"a\0b"] {
            assert_eq!(check_name(bad), Err(Error::BadName));
        }
        assert_eq!(check_name(&[b'x'; 255]), Ok(()));
        assert_eq!(check_name(&[b'x'; 256]), Err(Error::NameTooLong));
    }

    #[test]
    fn files_take_fewer_flags_than_directories() {
        let parent = flags::INHERITED;
        assert_eq!(
            inherited_flags(parent, FileType::Directory),
            flags::INHERITED
        );
        assert_eq!(inherited_flags(parent, FileType::Regular) & 0x0001_0000, 0);
        assert_eq!(inherited_flags(parent, FileType::Fifo), FOR_OTHERS);
    }
}
