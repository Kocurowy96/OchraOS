// SPDX-License-Identifier: GPL-2.0-only

//! Names and mounts: [`Dentry`], [`Mount`], [`Path`], the path walk, and the directory
//! operations (create, remove, link, rename).
//!
//! A dentry is a name in a directory with the inode it names. Dentries are cached in their
//! parent while something uses them (an open file, a current directory, a mount point), so
//! the same name always gives the same dentry then; mounts are attached to dentries.
//!
//! Every change to a directory's entries happens under that directory dentry's sleeping
//! lock, and so does filling the cache from the filesystem: a lookup cannot cache a name that
//! is being removed. `rename` also takes one global lock first (`docs/vfs.md`).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ochra_frame::sync::IrqMutex;

use super::{Access, Credentials, InodeRef, Metadata, NewNode, Timestamp, may_access, may_delete};
use crate::errno::{
    EBUSY, EEXIST, EINVAL, EISDIR, ELOOP, ENAMETOOLONG, ENOENT, ENOTDIR, EPERM, EXDEV, Errno,
};
use crate::pressure;
use crate::sched::{Mutex, MutexGuard};

/// Longest name of one entry (Linux's `NAME_MAX`).
pub const NAME_MAX: usize = 255;
/// Longest path, with its NUL (Linux's `PATH_MAX`).
pub const PATH_MAX: usize = 4096;
/// Most symbolic links followed in one walk (Linux's `MAXSYMLINKS`).
const MAX_LINKS: usize = 40;

/// A name in a directory and the inode it names.
pub struct Dentry {
    name: IrqMutex<String>,
    /// `None` for the root of a filesystem.
    parent: IrqMutex<Option<Arc<Dentry>>>,
    pub inode: InodeRef,
    /// Children in use, by name.
    children: IrqMutex<BTreeMap<String, Weak<Dentry>>>,
    /// Held while this directory's entries change, and while a lookup fills the cache.
    lock: Mutex<()>,
    /// The name was removed (the inode may live on while open).
    removed: AtomicBool,
}

impl Dentry {
    fn new(name: &str, parent: Option<Arc<Dentry>>, inode: InodeRef) -> Arc<Self> {
        Arc::new(Self {
            name: IrqMutex::new(String::from(name)),
            parent: IrqMutex::new(parent),
            inode,
            children: IrqMutex::new(BTreeMap::new()),
            lock: Mutex::new(()),
            removed: AtomicBool::new(false),
        })
    }

    pub fn metadata(&self) -> Metadata {
        self.inode.metadata()
    }

    fn cached(&self, name: &str) -> Option<Arc<Dentry>> {
        if !self.inode.caches_lookups() {
            return None;
        }
        self.children.lock().get(name).and_then(Weak::upgrade)
    }

    /// The child `name`, from the cache or the filesystem. The caller holds `self.lock`.
    fn lookup_locked(self: &Arc<Self>, name: &str) -> Result<Arc<Dentry>, Errno> {
        if let Some(child) = self.cached(name) {
            return Ok(child);
        }
        let inode = self.inode.lookup(name)?;
        let child = Dentry::new(name, Some(self.clone()), inode);
        let mut children = self.children.lock();
        // Forget entries nobody uses any more while we are here.
        children.retain(|_, child| child.strong_count() > 0);
        children.insert(String::from(name), Arc::downgrade(&child));
        Ok(child)
    }

    fn lookup(self: &Arc<Self>, name: &str) -> Result<Arc<Dentry>, Errno> {
        if let Some(child) = self.cached(name) {
            return Ok(child);
        }
        let _lock = self.lock.lock();
        self.lookup_locked(name)
    }

    /// The name was removed: forget it in the parent and mark it.
    fn forget(&self, name: &str, child: &Arc<Dentry>) {
        child.removed.store(true, Ordering::Relaxed);
        let mut children = self.children.lock();
        if children
            .get(name)
            .is_some_and(|cached| cached.as_ptr() == Arc::as_ptr(child))
        {
            children.remove(name);
        }
    }

    fn parent(&self) -> Option<Arc<Dentry>> {
        self.parent.lock().clone()
    }

    /// Whether `self` is `other` or lies inside it (following parents).
    fn is_within(self: &Arc<Self>, other: &Arc<Dentry>) -> bool {
        let mut current = Some(self.clone());
        while let Some(dentry) = current {
            if Arc::ptr_eq(&dentry, other) {
                return true;
            }
            current = dentry.parent();
        }
        false
    }
}

/// A filesystem attached somewhere in the tree.
pub struct Mount {
    /// Its number in `/proc/<pid>/mountinfo`, never used again.
    id: u64,
    /// The filesystem's root directory.
    pub root: Arc<Dentry>,
    /// The filesystem type (`tmpfs`, `proc`…), and what was mounted (Linux's "source"), for
    /// `/proc/mounts`.
    pub kind: &'static str,
    pub source: String,
    /// Mounted read-only: every change fails with `EROFS`.
    pub read_only: bool,
    /// The filesystem as a whole, for those on a disk.
    pub superblock: Option<Arc<dyn SuperBlock>>,
    /// Where it is attached: the parent mount and the dentry there (`None` for `/`).
    mountpoint: Option<(Arc<Mount>, Arc<Dentry>)>,
    /// Marked by `umount2(MNT_EXPIRE)`: the next such call unmounts it.
    expiring: AtomicBool,
}

impl Mount {
    fn new(new: NewMount, mountpoint: Option<(Arc<Mount>, Arc<Dentry>)>) -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            root: Dentry::new("/", None, new.root),
            kind: new.kind,
            source: new.source,
            read_only: new.read_only,
            superblock: new.superblock,
            mountpoint,
            expiring: AtomicBool::new(false),
        })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// What `statfs` reports.
    pub fn space(&self) -> Space {
        match &self.superblock {
            Some(superblock) => superblock.space(),
            None => crate::fs::memory_space(self.kind),
        }
    }
}

/// How large a filesystem is, and which one (`struct statfs`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Space {
    /// The number that tells what kind it is (`include/uapi/linux/magic.h`).
    pub magic: u64,
    pub block_size: u32,
    pub blocks: u64,
    pub free_blocks: u64,
    /// Free for programs that are not root.
    pub available_blocks: u64,
    /// Inodes, in filesystems with a fixed number of them.
    pub files: u64,
    pub free_files: u64,
    pub id: [u32; 2],
}

/// One mounted filesystem as a whole (Linux's `struct super_block`), for the filesystems
/// on a disk; the in-memory ones need none yet (`docs/vfs.md`).
pub trait SuperBlock: Send + Sync {
    /// Writes everything changed to the disk (`syncfs`, before unmounting).
    fn sync(&self) -> Result<(), Errno>;

    /// What `statfs` reports.
    fn space(&self) -> Space;
}

/// What [`mount`] attaches.
pub struct NewMount {
    pub root: InodeRef,
    pub kind: &'static str,
    pub source: String,
    pub read_only: bool,
    pub superblock: Option<Arc<dyn SuperBlock>>,
}

impl NewMount {
    /// An in-memory filesystem of type `kind`, writable, whose source is its type.
    pub fn memory(root: InodeRef, kind: &'static str) -> Self {
        Self {
            root,
            kind,
            source: String::from(kind),
            read_only: false,
            superblock: None,
        }
    }
}

/// One line of the mount table (`/proc/<pid>/mounts` and `mountinfo`).
pub struct MountInfo {
    pub id: u64,
    /// The mount it is attached to (for `/`: itself).
    pub parent: u64,
    /// The filesystem's device number.
    pub device: u64,
    pub kind: &'static str,
    pub source: String,
    /// Where it is mounted.
    pub at: String,
    pub read_only: bool,
}

/// Every mount but the root one.
static MOUNTS: IrqMutex<Vec<Arc<Mount>>> = IrqMutex::new(Vec::new());
/// `/`.
static ROOT: IrqMutex<Option<Path>> = IrqMutex::new(None);
/// Taken first by every `rename` (`docs/vfs.md`).
static RENAME: Mutex<()> = Mutex::new(());

/// A place in the tree: a dentry in a mount.
#[derive(Clone)]
pub struct Path {
    pub mount: Arc<Mount>,
    pub dentry: Arc<Dentry>,
}

/// Makes a filesystem with root directory `inode` the root of the tree.
pub(super) fn set_root(inode: InodeRef, kind: &'static str) {
    let mount = Mount::new(NewMount::memory(inode, kind), None);
    *ROOT.lock() = Some(Path {
        dentry: mount.root.clone(),
        mount,
    });
}

/// Makes `new` the root of the tree in place of the tmpfs the initramfs was unpacked into,
/// and attaches the kernel's own mounts (`/dev`, `/dev/pts`, `/tmp`, `/proc`, `/sys`) again
/// on the same paths in it. Linux mounts the root disk on `/root`, moves it onto `/` and
/// changes the root into it (`prepare_namespace`); with no process started yet, replacing
/// `/` is the same. Returns the mounts that found no directory to go on, with the error.
pub fn replace_root(new: NewMount) -> Vec<(String, Errno)> {
    // Their names first, while the old root is still `/`.
    let old: Vec<(String, Arc<Mount>)> = core::mem::take(&mut *MOUNTS.lock())
        .into_iter()
        .filter_map(|mount| {
            let at = Path {
                dentry: mount.root.clone(),
                mount: mount.clone(),
            };
            Some((at.absolute_name().ok()?, mount))
        })
        .collect();
    let root_mount = Mount::new(new, None);
    *ROOT.lock() = Some(Path {
        dentry: root_mount.root.clone(),
        mount: root_mount,
    });
    let credentials = Credentials::root();
    let mut failed = Vec::new();
    for (name, old) in old {
        let again = NewMount {
            root: old.root.inode.clone(),
            kind: old.kind,
            source: old.source.clone(),
            read_only: old.read_only,
            superblock: old.superblock.clone(),
        };
        let attached = root()
            .walk(&name, Walk::Follow, &credentials)
            .and_then(|at| mount(&at, again));
        if let Err(error) = attached {
            failed.push((name, error));
        }
    }
    failed
}

/// `/`, the top of the tree.
pub fn root() -> Path {
    ROOT.lock().clone().expect("the root is mounted at boot")
}

/// `/` as the current process sees it (`chroot`): where its absolute paths start, and where
/// `..` stops.
fn own_root() -> Path {
    crate::process::current().map_or_else(root, |process| process.root.lock().clone())
}

/// Attaches `new` on the directory `at`. Its root must be a directory too (Linux's
/// `graft_tree`).
pub fn mount(at: &Path, new: NewMount) -> Result<(), Errno> {
    if !at.metadata().is_directory() || !new.root.metadata().is_directory() {
        return Err(ENOTDIR);
    }
    let mount = Mount::new(new, Some((at.mount.clone(), at.dentry.clone())));
    MOUNTS.lock().push(mount);
    Ok(())
}

/// How `umount2` was asked to unmount (its flags).
#[derive(Clone, Copy, Default)]
pub struct Unmount {
    /// `MNT_DETACH`: take it out of the tree now, with everything mounted below it, even
    /// while it is in use; it goes when the last user lets go ("lazy" unmount).
    pub detach: bool,
    /// `MNT_EXPIRE`: unmount only if unused, and only on the second such call.
    pub expire: bool,
}

/// `umount2`: detaches the filesystem whose root is `path`. `EINVAL` if `path` is not the
/// root of a mount; `EBUSY` if it is in use (a file open on it, a current directory in it,
/// a filesystem mounted inside it), unless detaching. `/` stays.
pub fn unmount(path: &Path, how: Unmount) -> Result<(), Errno> {
    if !Arc::ptr_eq(&path.dentry, &path.mount.root) {
        return Err(EINVAL);
    }
    if path.mount.mountpoint.is_none() {
        return Err(EBUSY);
    }
    if how.expire && how.detach {
        return Err(EINVAL);
    }
    let mut mounts = MOUNTS.lock();
    let inside = |mount: &Arc<Mount>, ancestor: &Arc<Mount>| {
        let mut current = mount.mountpoint.as_ref().map(|(parent, _)| parent.clone());
        while let Some(parent) = current {
            if Arc::ptr_eq(&parent, ancestor) {
                return true;
            }
            current = parent.mountpoint.as_ref().map(|(parent, _)| parent.clone());
        }
        false
    };
    if !how.detach {
        // In use: the table and the caller's `path` hold it; anyone else (an open file, a
        // current directory, a mount on top) is a user.
        let children = mounts.iter().any(|mount| inside(mount, &path.mount));
        if children || Arc::strong_count(&path.mount) > 2 {
            return Err(EBUSY);
        }
        if how.expire && !path.mount.expiring.swap(true, Ordering::Relaxed) {
            return Err(crate::errno::EAGAIN);
        }
    }
    mounts.retain(|mount| !Arc::ptr_eq(mount, &path.mount) && !inside(mount, &path.mount));
    drop(mounts);
    // As in Linux, unmounting does not fail when writing back does: the mount is gone
    // already, and the filesystem logged the error.
    if let Some(superblock) = &path.mount.superblock {
        let _ = superblock.sync();
    }
    Ok(())
}

/// Every mount below the caller's root, `/` first, in mount order.
pub fn mounts() -> Vec<MountInfo> {
    let mut mounts = alloc::vec![root().mount];
    mounts.extend(MOUNTS.lock().iter().cloned());
    let info = |mount: Arc<Mount>| {
        let place = Path {
            dentry: mount.root.clone(),
            mount: mount.clone(),
        };
        let name = place.name_and_state();
        (!name.removed && !name.unreachable).then(|| MountInfo {
            id: mount.id,
            parent: match &mount.mountpoint {
                Some((parent, _)) => parent.id,
                None => mount.id,
            },
            device: mount.root.metadata().device,
            kind: mount.kind,
            source: mount.source.clone(),
            at: name.text,
            read_only: mount.read_only,
        })
    };
    mounts.into_iter().filter_map(info).collect()
}

/// The mount attached at `path`, if any.
fn mounted_on(path: &Path) -> Option<Arc<Mount>> {
    MOUNTS
        .lock()
        .iter()
        .find(|mount| {
            mount.mountpoint.as_ref().is_some_and(|(parent, dentry)| {
                Arc::ptr_eq(parent, &path.mount) && Arc::ptr_eq(dentry, &path.dentry)
            })
        })
        .cloned()
}

/// Whether the last component of a walk follows a symbolic link.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Walk {
    Follow,
    NoFollow,
}

/// A path split for a directory operation: the parent directory and the last name.
pub struct Parent {
    pub directory: Path,
    /// The last component; `.` or `..` when the path ends with one (or is `/`).
    pub name: String,
    /// The path ended with `/`: the entry must be (or become) a directory.
    pub trailing_slash: bool,
}

/// The components of `path`, last first (so `pop` gives the next one).
fn components(path: &str) -> Result<Vec<String>, Errno> {
    let mut parts = Vec::new();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        if part.len() > NAME_MAX {
            return Err(ENAMETOOLONG);
        }
        parts.push(String::from(part));
    }
    parts.reverse();
    Ok(parts)
}

/// A path's name, and what `getcwd` and procfs need to know about it.
struct Name {
    text: String,
    /// It, or a directory on the way, has been removed.
    removed: bool,
    /// It is not below the caller's root (a program changed its root, but not its current
    /// directory): the name is that from the top of the tree.
    unreachable: bool,
}

impl Path {
    /// A place for `inode` that is nowhere in the tree.
    pub(super) fn outside(inode: InodeRef) -> Path {
        let mount = Mount::new(NewMount::memory(inode, "pipefs"), None);
        Path {
            dentry: mount.root.clone(),
            mount,
        }
    }

    /// Whether it is the root of the mount it is in.
    pub fn is_mount_root(&self) -> bool {
        Arc::ptr_eq(&self.dentry, &self.mount.root)
    }

    /// Whether both are the same directory in the same mount.
    fn is(&self, other: &Path) -> bool {
        Arc::ptr_eq(&self.mount, &other.mount) && Arc::ptr_eq(&self.dentry, &other.dentry)
    }

    pub fn inode(&self) -> &InodeRef {
        &self.dentry.inode
    }

    /// `EROFS` if the filesystem here is mounted read-only (Linux's `mnt_want_write`).
    pub fn check_not_read_only(&self) -> Result<(), Errno> {
        if self.mount.read_only {
            Err(crate::errno::EROFS)
        } else {
            Ok(())
        }
    }

    /// [`may_access`] for the inode here (`metadata` is its metadata), and before it Linux's
    /// `sb_permission`: writing a regular file, directory or link on a read-only filesystem
    /// is `EROFS`, whatever the permission bits. Device nodes there stay writable: writing
    /// goes to the device, not the filesystem.
    pub fn may_access(
        &self,
        metadata: &Metadata,
        credentials: &Credentials,
        access: Access,
    ) -> Result<(), Errno> {
        let stored = metadata.is_regular() || metadata.is_directory() || metadata.is_symlink();
        if stored && access.contains(Access::WRITE) {
            self.check_not_read_only()?;
        }
        may_access(metadata, credentials, access)
    }

    pub fn metadata(&self) -> Metadata {
        self.dentry.metadata()
    }

    /// The child `name` of this directory, entering a filesystem mounted there.
    fn child(&self, name: &str) -> Result<Path, Errno> {
        let mut path = Path {
            mount: self.mount.clone(),
            dentry: self.dentry.lookup(name)?,
        };
        while let Some(mount) = mounted_on(&path) {
            path = Path {
                dentry: mount.root.clone(),
                mount,
            };
        }
        Ok(path)
    }

    /// `..`: the parent directory, leaving a mounted filesystem at its root; `/` stays.
    pub fn parent(&self) -> Path {
        let mut path = self.clone();
        loop {
            if Arc::ptr_eq(&path.dentry, &path.mount.root) {
                match &path.mount.mountpoint {
                    Some((mount, dentry)) => {
                        path = Path {
                            mount: mount.clone(),
                            dentry: dentry.clone(),
                        };
                        continue;
                    }
                    None => return path,
                }
            }
            let parent = path
                .dentry
                .parent()
                .expect("only a filesystem root has no parent");
            return Path {
                mount: path.mount,
                dentry: parent,
            };
        }
    }

    /// Looks `path` up from here (from `/` if it is absolute), following symbolic links on
    /// the way and, if `last` says so, at the end.
    pub fn walk(&self, path: &str, last: Walk, credentials: &Credentials) -> Result<Path, Errno> {
        if path.is_empty() {
            return Err(ENOENT);
        }
        if path.len() >= PATH_MAX {
            return Err(ENAMETOOLONG);
        }
        let trailing_slash = path.ends_with('/');
        let root = own_root();
        let start = if path.starts_with('/') { &root } else { self };
        let follow_last = last == Walk::Follow || trailing_slash;
        let found = walk_components(start, &root, components(path)?, follow_last, credentials)?;
        if trailing_slash && !found.metadata().is_directory() {
            return Err(ENOTDIR);
        }
        Ok(found)
    }

    /// Looks up the directory that holds the last component of `path`, and that name.
    pub fn walk_parent(&self, path: &str, credentials: &Credentials) -> Result<Parent, Errno> {
        if path.is_empty() {
            return Err(ENOENT);
        }
        if path.len() >= PATH_MAX {
            return Err(ENAMETOOLONG);
        }
        let root = own_root();
        let start = if path.starts_with('/') { &root } else { self };
        let mut parts = components(path)?;
        let Some(name) = (!parts.is_empty()).then(|| parts.remove(0)) else {
            // `/` itself.
            return Ok(Parent {
                directory: start.clone(),
                name: String::from("."),
                trailing_slash: true,
            });
        };
        let directory = walk_components(start, &root, parts, true, credentials)?;
        if !directory.metadata().is_directory() {
            return Err(ENOTDIR);
        }
        Ok(Parent {
            directory,
            name,
            trailing_slash: path.ends_with('/'),
        })
    }

    /// The absolute path of this place (`getcwd`); `ENOENT` once it has been removed. A place
    /// outside the caller's root is marked, as on Linux.
    pub fn absolute_name(&self) -> Result<String, Errno> {
        let name = self.name_and_state();
        if name.removed {
            return Err(ENOENT);
        }
        Ok(if name.unreachable {
            alloc::format!("(unreachable){}", name.text)
        } else {
            name.text
        })
    }

    /// The same for showing it (`/proc/<pid>/maps`, `exe`): what was removed is marked, as
    /// Linux does.
    pub fn shown_name(&self) -> String {
        let mut name = self.name_and_state();
        if name.removed {
            name.text.push_str(" (deleted)");
        }
        name.text
    }

    fn name_and_state(&self) -> Name {
        let root = own_root();
        let mut names = Vec::new();
        let mut removed = false;
        let mut unreachable = false;
        let mut path = self.clone();
        while !path.is(&root) {
            removed |= path.dentry.removed.load(Ordering::Relaxed);
            let parent = path.parent();
            if Arc::ptr_eq(&parent.dentry, &path.dentry) {
                unreachable = true;
                break;
            }
            // At a mount's root, the name is that of the mount point.
            let mut named = path.clone();
            while Arc::ptr_eq(&named.dentry, &named.mount.root) {
                match &named.mount.mountpoint {
                    Some((mount, dentry)) => {
                        named = Path {
                            mount: mount.clone(),
                            dentry: dentry.clone(),
                        }
                    }
                    None => break,
                }
            }
            names.push(named.dentry.name.lock().clone());
            path = parent;
        }
        let mut text: String = names.iter().rev().flat_map(|name| ["/", name]).collect();
        if text.is_empty() {
            text.push('/');
        }
        Name {
            text,
            removed,
            unreachable,
        }
    }

    /// Whether this directory may get or lose entries: a directory, writable and searchable.
    fn check_writable_directory(&self, credentials: &Credentials) -> Result<Metadata, Errno> {
        // A removed directory takes no new entries (it may still be someone's current one).
        if self.dentry.removed.load(Ordering::Relaxed) {
            return Err(ENOENT);
        }
        let metadata = self.metadata();
        if !metadata.is_directory() {
            return Err(ENOTDIR);
        }
        may_access(&metadata, credentials, Access::WRITE.union(Access::EXECUTE))?;
        Ok(metadata)
    }

    /// Whether `name` is in use as a mount point here.
    fn is_mount_point(&self, dentry: &Arc<Dentry>) -> bool {
        mounted_on(&Path {
            mount: self.mount.clone(),
            dentry: dentry.clone(),
        })
        .is_some()
    }

    /// Creates `name` in this directory with `permissions` (the umask already applied).
    pub fn create(
        &self,
        name: &str,
        node: NewNode,
        permissions: u32,
        credentials: &Credentials,
    ) -> Result<Path, Errno> {
        self.check_writable_directory(credentials)?;
        if name == "." || name == ".." {
            return Err(EEXIST);
        }
        let _lock = self.dentry.lock.lock();
        match self.dentry.lookup_locked(name) {
            Ok(_) => return Err(EEXIST),
            Err(ENOENT) => {}
            Err(error) => return Err(error),
        }
        // As Linux: an existing name is `EEXIST` even on a read-only filesystem.
        self.check_not_read_only()?;
        pressure::check()?;
        let owner = (credentials.effective_user, credentials.effective_group);
        let inode = self.inode().create(name, node, permissions, owner)?;
        touch_directory(self.inode());
        let child = Dentry::new(name, Some(self.dentry.clone()), inode);
        self.dentry
            .children
            .lock()
            .insert(String::from(name), Arc::downgrade(&child));
        Ok(Path {
            mount: self.mount.clone(),
            dentry: child,
        })
    }

    /// Adds `name` in this directory for the file at `target` (a hard link).
    pub fn link(&self, name: &str, target: &Path, credentials: &Credentials) -> Result<(), Errno> {
        self.check_writable_directory(credentials)?;
        if !Arc::ptr_eq(&self.mount, &target.mount) {
            return Err(EXDEV);
        }
        let metadata = target.metadata();
        if metadata.is_directory() {
            return Err(EPERM);
        }
        if name == "." || name == ".." {
            return Err(EEXIST);
        }
        let _lock = self.dentry.lock.lock();
        match self.dentry.lookup_locked(name) {
            Ok(_) => return Err(EEXIST),
            Err(ENOENT) => {}
            Err(error) => return Err(error),
        }
        self.check_not_read_only()?;
        pressure::check()?;
        self.inode().link(name, target.inode())?;
        touch_directory(self.inode());
        touch_changed(target.inode());
        Ok(())
    }

    /// Removes `name` (not a directory) from this directory.
    pub fn unlink(&self, name: &str, credentials: &Credentials) -> Result<(), Errno> {
        let directory = self.check_writable_directory(credentials)?;
        if name == "." || name == ".." {
            return Err(EISDIR);
        }
        // Before looking the name up, as Linux's `do_unlinkat`.
        self.check_not_read_only()?;
        let _lock = self.dentry.lock.lock();
        let victim = self.dentry.lookup_locked(name)?;
        let metadata = victim.metadata();
        if metadata.is_directory() {
            return Err(EISDIR);
        }
        may_delete(&directory, &metadata, credentials)?;
        if self.is_mount_point(&victim) {
            return Err(EBUSY);
        }
        self.inode().unlink(name)?;
        self.dentry.forget(name, &victim);
        touch_directory(self.inode());
        touch_changed(&victim.inode);
        Ok(())
    }

    /// Removes the empty directory `name` from this directory.
    pub fn rmdir(&self, name: &str, credentials: &Credentials) -> Result<(), Errno> {
        let directory = self.check_writable_directory(credentials)?;
        match name {
            "." => return Err(EINVAL),
            ".." => return Err(crate::errno::ENOTEMPTY),
            _ => {}
        }
        self.check_not_read_only()?;
        let _lock = self.dentry.lock.lock();
        let victim = self.dentry.lookup_locked(name)?;
        let metadata = victim.metadata();
        if !metadata.is_directory() {
            return Err(ENOTDIR);
        }
        may_delete(&directory, &metadata, credentials)?;
        if self.is_mount_point(&victim) {
            return Err(EBUSY);
        }
        // Keep the victim's own entries from changing meanwhile.
        let _victim_lock = victim.lock.lock();
        self.inode().rmdir(name)?;
        self.dentry.forget(name, &victim);
        touch_directory(self.inode());
        Ok(())
    }
}

/// Walks `parts` (last first) from `start`; `root` is where absolute links start, and has no
/// parent.
fn walk_components(
    start: &Path,
    root: &Path,
    mut parts: Vec<String>,
    follow_last: bool,
    credentials: &Credentials,
) -> Result<Path, Errno> {
    let mut current = start.clone();
    let mut links = 0;
    while let Some(name) = parts.pop() {
        let metadata = current.metadata();
        if !metadata.is_directory() {
            return Err(ENOTDIR);
        }
        may_access(&metadata, credentials, Access::EXECUTE)?;
        match name.as_str() {
            "." => continue,
            ".." => {
                if !current.is(root) {
                    current = current.parent();
                }
                continue;
            }
            _ => {}
        }
        let next = current.child(&name)?;
        let last = parts.is_empty();
        if next.metadata().is_symlink() && (!last || follow_last) {
            links += 1;
            if links > MAX_LINKS {
                return Err(ELOOP);
            }
            if let Some(place) = next.inode().follow() {
                current = place?;
                continue;
            }
            let target = next.inode().readlink()?;
            if target.is_empty() {
                return Err(ENOENT);
            }
            // The target's components go on top of the rest (both are kept last first),
            // so they are walked before it. An empty list (the target is `/`) leaves us at
            // the root.
            parts.append(&mut components(&target)?);
            if target.starts_with('/') {
                current = root.clone();
            }
            continue;
        }
        current = next;
    }
    Ok(current)
}

/// A change of a directory's entries: its modification and change times.
fn touch_directory(inode: &InodeRef) {
    let now = Timestamp::now();
    let _ = inode.set_metadata(&mut |metadata| {
        metadata.modified = now;
        metadata.changed = now;
    });
}

/// A change of an inode itself (its link count, owner…): its change time.
fn touch_changed(inode: &InodeRef) {
    let now = Timestamp::now();
    let _ = inode.set_metadata(&mut |metadata| metadata.changed = now);
}

/// Locks two directories for `rename`, in the order of `docs/vfs.md`: an ancestor before its
/// descendant; for unrelated directories, the lower address first. One lock if they are the
/// same directory.
fn lock_pair<'a>(
    first: &'a Arc<Dentry>,
    second: &'a Arc<Dentry>,
) -> (MutexGuard<'a, ()>, Option<MutexGuard<'a, ()>>) {
    if Arc::ptr_eq(first, second) {
        return (first.lock.lock(), None);
    }
    let first_goes_first = if second.is_within(first) {
        true
    } else if first.is_within(second) {
        false
    } else {
        Arc::as_ptr(first) < Arc::as_ptr(second)
    };
    if first_goes_first {
        let a = first.lock.lock();
        (a, Some(second.lock.lock()))
    } else {
        let b = second.lock.lock();
        (b, Some(first.lock.lock()))
    }
}

/// What `rename` does with what is at the new name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Rename {
    /// Replaces it, if that is allowed.
    Replace,
    /// Fails with `EEXIST` (`RENAME_NOREPLACE`).
    Keep,
    /// Gives it the old name (`RENAME_EXCHANGE`); there must be something.
    Exchange,
}

/// `rename`: moves `old_name` in `old_directory` to `new_name` in `new_directory`; `how` says
/// what happens to what is there.
pub fn rename(
    old_directory: &Path,
    old_name: &str,
    new_directory: &Path,
    new_name: &str,
    how: Rename,
    credentials: &Credentials,
) -> Result<(), Errno> {
    let old_metadata = old_directory.check_writable_directory(credentials)?;
    let new_metadata = new_directory.check_writable_directory(credentials)?;
    for name in [old_name, new_name] {
        if name == "." || name == ".." {
            return Err(EBUSY);
        }
    }
    if !Arc::ptr_eq(&old_directory.mount, &new_directory.mount) {
        return Err(EXDEV);
    }
    old_directory.check_not_read_only()?;
    let _rename = RENAME.lock();
    let source = {
        let _lock = old_directory.dentry.lock.lock();
        old_directory.dentry.lookup_locked(old_name)?
    };
    let source_metadata = source.metadata();
    // Under the global lock no directory moves, so this check stays true: a directory cannot
    // go into its own subtree.
    if source_metadata.is_directory() && new_directory.dentry.is_within(&source) {
        return Err(EINVAL);
    }
    let _locks = lock_pair(&old_directory.dentry, &new_directory.dentry);
    // Look again under the directory locks: the name may have gone meanwhile.
    let source = old_directory.dentry.lookup_locked(old_name)?;
    let target = match new_directory.dentry.lookup_locked(new_name) {
        Ok(target) => Some(target),
        Err(ENOENT) if how != Rename::Exchange => None,
        Err(error) => return Err(error),
    };
    may_delete(&old_metadata, &source_metadata, credentials)?;
    if old_directory.is_mount_point(&source) {
        return Err(EBUSY);
    }
    if let Some(target) = &target {
        if Arc::ptr_eq(&target.inode, &source.inode)
            || target.metadata().inode == source_metadata.inode
        {
            // Two names of one file: nothing to do (POSIX).
            return Ok(());
        }
        if how == Rename::Keep {
            return Err(EEXIST);
        }
        let target_metadata = target.metadata();
        match (
            source_metadata.is_directory(),
            target_metadata.is_directory(),
        ) {
            _ if how == Rename::Exchange => {}
            (true, false) => return Err(ENOTDIR),
            (false, true) => return Err(EISDIR),
            _ => {}
        }
        may_delete(&new_metadata, &target_metadata, credentials)?;
        if new_directory.is_mount_point(target) {
            return Err(EBUSY);
        }
        if source.is_within(target) {
            // Exchanged, the target would be inside itself.
            return Err(if how == Rename::Exchange {
                EINVAL
            } else {
                EBUSY
            });
        }
    }
    // A directory that changes parent gets a new `..`: that writes the directory itself.
    if source_metadata.is_directory() && !Arc::ptr_eq(&old_directory.dentry, &new_directory.dentry)
    {
        may_access(&source_metadata, credentials, Access::WRITE)?;
    }
    if let (Rename::Exchange, Some(target)) = (how, &target) {
        return exchange(old_directory, &source, new_directory, target);
    }
    old_directory
        .inode()
        .rename(old_name, new_directory.inode(), new_name)?;

    if let Some(target) = &target {
        new_directory.dentry.forget(new_name, target);
    }
    old_directory.dentry.children.lock().remove(old_name);
    *source.name.lock() = String::from(new_name);
    *source.parent.lock() = Some(new_directory.dentry.clone());
    new_directory
        .dentry
        .children
        .lock()
        .insert(String::from(new_name), Arc::downgrade(&source));
    touch_directory(old_directory.inode());
    touch_directory(new_directory.inode());
    touch_changed(&source.inode);
    Ok(())
}

/// The end of [`rename`] with [`Rename::Exchange`], when everything is checked and locked.
fn exchange(
    old_directory: &Path,
    source: &Arc<Dentry>,
    new_directory: &Path,
    target: &Arc<Dentry>,
) -> Result<(), Errno> {
    let old_name = source.name.lock().clone();
    let new_name = target.name.lock().clone();
    old_directory
        .inode()
        .exchange(&old_name, new_directory.inode(), &new_name)?;
    for (dentry, directory, name) in [
        (source, new_directory, new_name),
        (target, old_directory, old_name),
    ] {
        *dentry.parent.lock() = Some(directory.dentry.clone());
        let mut children = directory.dentry.children.lock();
        children.insert(name.clone(), Arc::downgrade(dentry));
        drop(children);
        *dentry.name.lock() = name;
        touch_directory(directory.inode());
        touch_changed(&dentry.inode);
    }
    Ok(())
}
