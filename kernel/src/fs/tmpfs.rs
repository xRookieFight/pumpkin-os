//! In memory filesystem. The root, /tmp and everything unpacked from the initramfs live here.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use spin::Mutex;

use super::{DirEntry, FsResult, Inode, Kind, Metadata, next_ino, now};
use crate::linux::errno::Errno;

pub fn new_root() -> Arc<dyn Inode> {
    Arc::new(Dir::new(0o755))
}

struct Common {
    ino: u64,
    perm: u32,
    mtime: Mutex<u64>,
}

impl Common {
    fn new(perm: u32) -> Self {
        Self { ino: next_ino(), perm, mtime: Mutex::new(now()) }
    }

    fn meta(&self, size: u64, nlink: u64) -> Metadata {
        Metadata { ino: self.ino, size, perm: self.perm, nlink, rdev: 0, mtime: *self.mtime.lock() }
    }
}

pub struct Dir {
    common: Common,
    entries: Mutex<BTreeMap<String, Arc<dyn Inode>>>,
}

impl Dir {
    fn new(perm: u32) -> Self {
        Self { common: Common::new(perm), entries: Mutex::new(BTreeMap::new()) }
    }
}

impl Inode for Dir {
    fn kind(&self) -> Kind {
        Kind::Dir
    }

    fn metadata(&self) -> Metadata {
        self.common.meta(4096, 2)
    }

    fn lookup(&self, name: &str) -> FsResult<Arc<dyn Inode>> {
        self.entries.lock().get(name).cloned().ok_or(Errno::ENOENT)
    }

    fn create(&self, name: &str, kind: Kind, perm: u32) -> FsResult<Arc<dyn Inode>> {
        check_name(name)?;
        let mut entries = self.entries.lock();
        if entries.contains_key(name) {
            return Err(Errno::EEXIST);
        }
        let node: Arc<dyn Inode> = match kind {
            Kind::Dir => Arc::new(Dir::new(perm)),
            Kind::File => Arc::new(File::new(perm)),
            Kind::Symlink => Arc::new(Symlink::new()),
            _ => return Err(Errno::EINVAL),
        };
        entries.insert(String::from(name), node.clone());
        *self.common.mtime.lock() = now();
        Ok(node)
    }

    fn link(&self, name: &str, inode: Arc<dyn Inode>) -> FsResult<()> {
        check_name(name)?;
        let mut entries = self.entries.lock();
        if let Some(old) = entries.get(name)
            && old.kind() == Kind::Dir
            && !old.readdir()?.is_empty()
        {
            return Err(Errno::ENOTEMPTY);
        }
        entries.insert(String::from(name), inode);
        *self.common.mtime.lock() = now();
        Ok(())
    }

    fn unlink(&self, name: &str) -> FsResult<()> {
        let mut entries = self.entries.lock();
        let node = entries.get(name).ok_or(Errno::ENOENT)?;
        if node.kind() == Kind::Dir && !node.readdir()?.is_empty() {
            return Err(Errno::ENOTEMPTY);
        }
        entries.remove(name);
        *self.common.mtime.lock() = now();
        Ok(())
    }

    fn readdir(&self) -> FsResult<Vec<DirEntry>> {
        Ok(self
            .entries
            .lock()
            .iter()
            .map(|(name, n)| DirEntry { name: name.clone(), ino: n.metadata().ino, kind: n.kind() })
            .collect())
    }

    fn set_mtime(&self, ns: u64) {
        *self.common.mtime.lock() = ns;
    }

}

pub struct File {
    common: Common,
    data: Mutex<Vec<u8>>,
}

impl File {
    fn new(perm: u32) -> Self {
        Self { common: Common::new(perm), data: Mutex::new(Vec::new()) }
    }
}

impl Inode for File {
    fn kind(&self) -> Kind {
        Kind::File
    }

    fn metadata(&self) -> Metadata {
        self.common.meta(self.data.lock().len() as u64, 1)
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> FsResult<usize> {
        let data = self.data.lock();
        let off = off as usize;
        if off >= data.len() {
            return Ok(0);
        }
        let n = buf.len().min(data.len() - off);
        buf[..n].copy_from_slice(&data[off..off + n]);
        Ok(n)
    }

    fn write_at(&self, off: u64, src: &[u8]) -> FsResult<usize> {
        let mut data = self.data.lock();
        let off = off as usize;
        let end = off.checked_add(src.len()).ok_or(Errno::EINVAL)?;
        let cur = data.len();
        if end > cur {
            data.try_reserve(end - cur).map_err(|_| Errno::ENOSPC)?;
            data.resize(end, 0);
        }
        data[off..end].copy_from_slice(src);
        *self.common.mtime.lock() = now();
        Ok(src.len())
    }

    fn truncate(&self, len: u64) -> FsResult<()> {
        let mut data = self.data.lock();
        let len = len as usize;
        let cur = data.len();
        if len > cur {
            data.try_reserve(len - cur).map_err(|_| Errno::ENOSPC)?;
        }
        data.resize(len, 0);
        data.shrink_to_fit();
        *self.common.mtime.lock() = now();
        Ok(())
    }

    fn set_mtime(&self, ns: u64) {
        *self.common.mtime.lock() = ns;
    }

}

pub struct Symlink {
    common: Common,
    target: Mutex<String>,
}

impl Symlink {
    fn new() -> Self {
        Self { common: Common::new(0o777), target: Mutex::new(String::new()) }
    }
}

impl Inode for Symlink {
    fn kind(&self) -> Kind {
        Kind::Symlink
    }

    fn metadata(&self) -> Metadata {
        self.common.meta(self.target.lock().len() as u64, 1)
    }

    fn readlink(&self) -> FsResult<String> {
        Ok(self.target.lock().clone())
    }

    fn set_link_target(&self, target: &str) -> FsResult<()> {
        *self.target.lock() = String::from(target);
        Ok(())
    }

}

fn check_name(name: &str) -> FsResult<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(Errno::EINVAL);
    }
    if name.len() > 255 {
        return Err(Errno::ENAMETOOLONG);
    }
    Ok(())
}
