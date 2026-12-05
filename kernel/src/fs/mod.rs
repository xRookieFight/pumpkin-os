//! Virtual filesystem. Inodes are trait objects, paths are resolved by walking names from the
//! root, and "mounting" is just putting another filesystem's directory inode into a directory.

pub mod cpio;
mod devfs;
mod fat;
pub mod notify;
pub mod file;
pub mod pipe;
mod procfs;
mod tmpfs;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU64, Ordering};

use spin::Once;

use crate::linux::errno::Errno;
use crate::task::{WaitQueue, Wakeup};

pub use devfs::console;
pub use fat::space as fat_space;
pub use file::{File, OpenFile};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    CharDev,
    Fifo,
    Socket,
}

impl Kind {
    /// The S_IFMT bits of st_mode.
    pub fn mode_bits(self) -> u32 {
        match self {
            Kind::File => 0o100000,
            Kind::Dir => 0o040000,
            Kind::Symlink => 0o120000,
            Kind::CharDev => 0o020000,
            Kind::Fifo => 0o010000,
            Kind::Socket => 0o140000,
        }
    }

    /// The DT_* value getdents64 reports.
    pub fn dirent_type(self) -> u8 {
        match self {
            Kind::Fifo => 1,
            Kind::CharDev => 2,
            Kind::Dir => 4,
            Kind::File => 8,
            Kind::Symlink => 10,
            Kind::Socket => 12,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Metadata {
    pub ino: u64,
    pub size: u64,
    /// Permission bits only, the type comes from `Inode::kind`.
    pub perm: u32,
    pub nlink: u64,
    pub rdev: u64,
    /// Realtime nanoseconds.
    pub mtime: u64,
}

pub struct DirEntry {
    pub name: String,
    pub ino: u64,
    pub kind: Kind,
}

pub type FsResult<T> = Result<T, Errno>;

// Any so a filesystem can recognise its own inodes (FAT's rename needs the target directory)
pub trait Inode: Any + Send + Sync {
    fn kind(&self) -> Kind;
    fn metadata(&self) -> Metadata;

    fn read_at(&self, _off: u64, _buf: &mut [u8]) -> FsResult<usize> {
        Err(if self.kind() == Kind::Dir { Errno::EISDIR } else { Errno::EINVAL })
    }
    fn write_at(&self, _off: u64, _data: &[u8]) -> FsResult<usize> {
        Err(if self.kind() == Kind::Dir { Errno::EISDIR } else { Errno::EINVAL })
    }
    fn truncate(&self, _len: u64) -> FsResult<()> {
        Err(Errno::EINVAL)
    }
    fn set_mtime(&self, _ns: u64) {}

    fn lookup(&self, _name: &str) -> FsResult<Arc<dyn Inode>> {
        Err(Errno::ENOTDIR)
    }
    /// Creates a new empty file, directory or symlink called `name`. EEXIST if taken.
    fn create(&self, _name: &str, _kind: Kind, _perm: u32) -> FsResult<Arc<dyn Inode>> {
        Err(Errno::ENOTDIR)
    }
    /// Puts an existing inode under `name`, replacing what was there (rename's second half).
    fn link(&self, _name: &str, _inode: Arc<dyn Inode>) -> FsResult<()> {
        Err(Errno::ENOTDIR)
    }
    /// Moves `name` here to `dst_name` in `dst`, replacing what's there. The default is link then
    /// unlink, which is right for filesystems whose inodes live in memory.
    fn rename(&self, name: &str, dst: &Arc<dyn Inode>, dst_name: &str) -> FsResult<()> {
        let node = self.lookup(name)?;
        dst.link(dst_name, node)?;
        self.unlink(name)
    }
    /// Removes `name`. Directories must be empty.
    fn unlink(&self, _name: &str) -> FsResult<()> {
        Err(Errno::ENOTDIR)
    }
    fn readdir(&self) -> FsResult<Vec<DirEntry>> {
        Err(Errno::ENOTDIR)
    }
    fn readlink(&self) -> FsResult<String> {
        Err(Errno::EINVAL)
    }
    fn set_link_target(&self, _target: &str) -> FsResult<()> {
        Err(Errno::EINVAL)
    }

    /// Devices hand out their own open file; everything else gets a plain offset based one.
    fn open_device(&self) -> Option<Arc<dyn File>> {
        None
    }

}

static ROOT: Once<Arc<dyn Inode>> = Once::new();
static NEXT_INO: AtomicU64 = AtomicU64::new(2);

pub fn next_ino() -> u64 {
    NEXT_INO.fetch_add(1, Ordering::Relaxed)
}

pub fn now() -> u64 {
    crate::linux::time::now_ns(0)
}

/// Builds the root filesystem: a tmpfs with /dev, /tmp and /proc, then the initramfs on top.
pub fn init(initramfs: Option<&[u8]>) {
    let root: Arc<dyn Inode> = tmpfs::new_root();
    ROOT.call_once(|| root.clone());
    root.link("dev", devfs::new()).unwrap();
    root.link("proc", procfs::new()).unwrap();
    for dir in ["tmp", "data"] {
        root.create(dir, Kind::Dir, 0o755).unwrap();
    }
    if let Some(image) = initramfs {
        match cpio::unpack(image, &root) {
            Ok(n) => kprintln!("initramfs: {n} entries"),
            Err(e) => kprintln!("initramfs: unpack failed: {e}"),
        }
    }
    // without a disk /data stays a tmpfs directory and the world lives in RAM
    if let Some(data) = fat::mount() {
        root.link("data", data).unwrap();
    }
}

/// Writes everything out and marks the data disk clean. Nothing can touch /data afterwards.
pub fn shutdown() {
    fat::unmount();
}

pub fn root() -> Arc<dyn Inode> {
    ROOT.get().expect("fs not initialised").clone()
}

const MAX_SYMLINKS: usize = 8;

/// Turns `path` (relative to `cwd` unless absolute) into a normalised absolute path,
/// following symlinks on the way. The last component is followed only if `follow` is set.
pub fn canonicalize(cwd: &str, path: &str, follow: bool) -> FsResult<String> {
    if path.is_empty() {
        return Err(Errno::ENOENT);
    }
    let mut pending: Vec<String> = Vec::new();
    push_components(&mut pending, path);
    let mut out: Vec<String> = Vec::new();
    if !path.starts_with('/') {
        out.extend(cwd.split('/').filter(|c| !c.is_empty()).map(String::from));
    }
    let mut hops = 0;
    while let Some(c) = pending.pop() {
        match c.as_str() {
            "." => continue,
            ".." => {
                out.pop();
                continue;
            }
            _ => {}
        }
        out.push(c);
        let last = pending.is_empty();
        if last && !follow {
            break;
        }
        let Ok(node) = lookup_components(&out) else {
            // missing is fine for the last component (O_CREAT, mkdir), not before it
            if last {
                break;
            }
            return Err(Errno::ENOENT);
        };
        if node.kind() == Kind::Symlink {
            hops += 1;
            if hops > MAX_SYMLINKS {
                return Err(Errno::ELOOP);
            }
            let target = node.readlink()?;
            out.pop();
            if target.starts_with('/') {
                out.clear();
            }
            push_components(&mut pending, &target);
        } else if !last && node.kind() != Kind::Dir {
            return Err(Errno::ENOTDIR);
        }
    }
    let mut s = String::new();
    for c in &out {
        s.push('/');
        s.push_str(c);
    }
    if s.is_empty() {
        s.push('/');
    }
    Ok(s)
}

/// Pushes the components of `path` onto a stack in reverse, so popping yields them in order.
fn push_components(stack: &mut Vec<String>, path: &str) {
    let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    for c in comps.into_iter().rev() {
        stack.push(String::from(c));
    }
}

fn lookup_components(comps: &[String]) -> FsResult<Arc<dyn Inode>> {
    let mut node = root();
    for c in comps {
        node = node.lookup(c)?;
    }
    Ok(node)
}

/// Looks up an absolute, already canonical path.
pub fn lookup(abs: &str) -> FsResult<Arc<dyn Inode>> {
    let mut node = root();
    for c in abs.split('/').filter(|c| !c.is_empty()) {
        node = node.lookup(c)?;
    }
    Ok(node)
}

/// Splits a canonical path into its parent directory inode and final name.
pub fn parent_of(abs: &str) -> FsResult<(Arc<dyn Inode>, String)> {
    let (dir, name) = abs.rsplit_once('/').ok_or(Errno::EINVAL)?;
    if name.is_empty() {
        // that's "/" itself
        return Err(Errno::EBUSY);
    }
    let parent = lookup(if dir.is_empty() { "/" } else { dir })?;
    if parent.kind() != Kind::Dir {
        return Err(Errno::ENOTDIR);
    }
    Ok((parent, String::from(name)))
}

/// Everyone blocked on any kind of I/O waits here; any change in readiness wakes them all and
/// they re-check. Crude, but correct, and there are only a few dozen threads.
static IO_EVENTS: WaitQueue = WaitQueue::new();

pub fn io_wait(deadline: Option<u64>) -> Wakeup {
    IO_EVENTS.wait(deadline)
}

pub fn io_notify() {
    IO_EVENTS.wake_all();
}
