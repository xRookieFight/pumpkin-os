//! In memory filesystem. The root, /tmp and everything unpacked from the initramfs live here.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use spin::Mutex;

use super::{DirEntry, FsResult, Inode, Kind, Metadata, next_ino, now};
use crate::linux::errno::Errno;
use crate::mm::{frame, phys_to_virt};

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
    data: Mutex<Pages>,
}

impl File {
    fn new(perm: u32) -> Self {
        Self { common: Common::new(perm), data: Mutex::new(Pages::default()) }
    }
}

impl Inode for File {
    fn kind(&self) -> Kind {
        Kind::File
    }

    fn metadata(&self) -> Metadata {
        self.common.meta(self.data.lock().len, 1)
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> FsResult<usize> {
        Ok(self.data.lock().read(off, buf))
    }

    fn write_at(&self, off: u64, src: &[u8]) -> FsResult<usize> {
        self.data.lock().write(off, src)?;
        *self.common.mtime.lock() = now();
        Ok(src.len())
    }

    fn truncate(&self, len: u64) -> FsResult<()> {
        self.data.lock().truncate(len)?;
        *self.common.mtime.lock() = now();
        Ok(())
    }

    fn set_mtime(&self, ns: u64) {
        *self.common.mtime.lock() = ns;
    }
}

const PAGE: u64 = 4096;

/// File contents as loose physical pages, so big files (the 100+ MiB Pumpkin binary, worlds)
/// come out of the frame allocator instead of the small kernel heap. 0 means a hole that reads
/// as zeros; the frame allocator never hands out page 0.
#[derive(Default)]
struct Pages {
    pages: Vec<u64>,
    len: u64,
}

impl Pages {
    fn read(&self, off: u64, buf: &mut [u8]) -> usize {
        if off >= self.len {
            return 0;
        }
        let n = (buf.len() as u64).min(self.len - off) as usize;
        let mut done = 0;
        while done < n {
            let at = off + done as u64;
            let (idx, inner) = ((at / PAGE) as usize, (at % PAGE) as usize);
            let take = (PAGE as usize - inner).min(n - done);
            let dst = &mut buf[done..done + take];
            match self.pages[idx] {
                0 => dst.fill(0),
                phys => unsafe {
                    core::ptr::copy_nonoverlapping(phys_to_virt(phys).add(inner), dst.as_mut_ptr(), take);
                },
            }
            done += take;
        }
        n
    }

    fn write(&mut self, off: u64, src: &[u8]) -> FsResult<()> {
        let end = off.checked_add(src.len() as u64).ok_or(Errno::EINVAL)?;
        self.grow_index(end)?;
        let mut done = 0;
        while done < src.len() {
            let at = off + done as u64;
            let (idx, inner) = ((at / PAGE) as usize, (at % PAGE) as usize);
            let take = (PAGE as usize - inner).min(src.len() - done);
            if self.pages[idx] == 0 {
                self.pages[idx] = frame::alloc_zeroed(1).ok_or(Errno::ENOSPC)?;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(src[done..].as_ptr(), phys_to_virt(self.pages[idx]).add(inner), take);
            }
            done += take;
        }
        self.len = self.len.max(end);
        Ok(())
    }

    fn truncate(&mut self, len: u64) -> FsResult<()> {
        if len > self.len {
            // growing just extends with a hole
            self.grow_index(len)?;
        } else {
            let keep = len.div_ceil(PAGE) as usize;
            for phys in self.pages.drain(keep..) {
                if phys != 0 {
                    frame::free(phys, 1);
                }
            }
            self.pages.shrink_to_fit();
            // the tail of the last kept page must read as zeros if the file grows again
            if len % PAGE != 0
                && let Some(&phys) = self.pages.last()
                && phys != 0
            {
                let inner = (len % PAGE) as usize;
                unsafe { core::ptr::write_bytes(phys_to_virt(phys).add(inner), 0, PAGE as usize - inner) };
            }
        }
        self.len = len;
        Ok(())
    }

    fn grow_index(&mut self, end: u64) -> FsResult<()> {
        let need = end.div_ceil(PAGE) as usize;
        if need > self.pages.len() {
            self.pages.try_reserve(need - self.pages.len()).map_err(|_| Errno::ENOSPC)?;
            self.pages.resize(need, 0);
        }
        Ok(())
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        for &phys in &self.pages {
            if phys != 0 {
                frame::free(phys, 1);
            }
        }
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
