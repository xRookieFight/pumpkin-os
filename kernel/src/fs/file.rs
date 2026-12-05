//! Open files and per process fd tables.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use spin::Mutex;

use super::{FsResult, Inode, Kind, Metadata};
use crate::linux::errno::Errno;

pub const O_ACCMODE: u32 = 3;
pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_APPEND: u32 = 0o2000;
pub const O_NONBLOCK: u32 = 0o4000;

/// What poll and epoll care about.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Ready {
    pub read: bool,
    pub write: bool,
    pub hangup: bool,
    pub error: bool,
}

/// An open file description: the thing an fd points at. Several fds (dup, fork) can share one.
pub trait File: Send + Sync {
    /// May block unless `nonblock` is set, in which case it returns EAGAIN.
    fn read(&self, _buf: &mut [u8], _nonblock: bool) -> FsResult<usize> {
        Err(Errno::EINVAL)
    }
    fn write(&self, _data: &[u8], _nonblock: bool) -> FsResult<usize> {
        Err(Errno::EINVAL)
    }
    fn pread(&self, _buf: &mut [u8], _off: u64) -> FsResult<usize> {
        Err(Errno::ESPIPE)
    }
    fn pwrite(&self, _data: &[u8], _off: u64) -> FsResult<usize> {
        Err(Errno::ESPIPE)
    }
    fn seek(&self, _off: i64, _whence: u32) -> FsResult<u64> {
        Err(Errno::ESPIPE)
    }
    fn kind(&self) -> Kind;
    fn metadata(&self) -> Metadata {
        Metadata::default()
    }
    fn ioctl(&self, _req: u64, _arg: u64) -> Result<u64, Errno> {
        Err(Errno::ENOTTY)
    }
    fn ready(&self) -> Ready {
        Ready { read: true, write: true, ..Ready::default() }
    }
    /// Changes whenever something happened on the file (data in, space freed, peer gone).
    /// Edge triggered epoll uses it to re-report a readiness that never visibly dropped.
    fn event_count(&self) -> u64 {
        0
    }
    /// The inode behind this file, if any (fchdir, ftruncate, getdents).
    fn inode(&self) -> Option<Arc<dyn Inode>> {
        None
    }
    /// Absolute path it was opened as, for *at() calls relative to a directory fd.
    fn path(&self) -> Option<&str> {
        None
    }
    fn getdents(&self) -> FsResult<Vec<super::DirEntry>> {
        Err(Errno::ENOTDIR)
    }
    /// Physical memory behind the file and its size, for files mmap can map straight in.
    fn mmap_phys(&self) -> Option<(u64, u64)> {
        None
    }
    fn as_socket(&self) -> Option<&dyn crate::net::socket::Socket> {
        None
    }
    fn as_epoll(&self) -> Option<&crate::linux::epoll::Epoll> {
        None
    }
    fn as_inotify(&self) -> Option<&super::notify::Inotify> {
        None
    }
}

/// File description shared between dup'd fds: the file plus its status flags.
pub struct OpenFile {
    pub file: Arc<dyn File>,
    status: AtomicU32,
}

impl OpenFile {
    pub fn new(file: Arc<dyn File>, status: u32) -> Arc<Self> {
        Arc::new(Self { file, status: AtomicU32::new(status) })
    }

    pub fn status(&self) -> u32 {
        self.status.load(Ordering::Relaxed)
    }

    /// F_SETFL: only O_APPEND and O_NONBLOCK can change after open.
    pub fn set_status(&self, flags: u32) {
        let keep = self.status() & !(O_APPEND | O_NONBLOCK);
        self.status.store(keep | (flags & (O_APPEND | O_NONBLOCK)), Ordering::Relaxed);
    }

    pub fn nonblock(&self) -> bool {
        self.status() & O_NONBLOCK != 0
    }

    pub fn readable(&self) -> bool {
        self.status() & O_ACCMODE != O_WRONLY
    }

    pub fn writable(&self) -> bool {
        self.status() & O_ACCMODE != O_RDONLY
    }
}

/// A regular file or directory opened by path, reading and writing at its own offset.
pub struct InodeFile {
    inode: Arc<dyn Inode>,
    path: String,
    offset: Mutex<u64>,
    append: bool,
    /// Something was written through this open file, so closing it is an inotify CLOSE_WRITE.
    written: core::sync::atomic::AtomicBool,
}

impl InodeFile {
    pub fn new(inode: Arc<dyn Inode>, path: String, append: bool) -> Arc<Self> {
        Arc::new(Self { inode, path, offset: Mutex::new(0), append, written: Default::default() })
    }

    fn wrote(&self) {
        self.written.store(true, core::sync::atomic::Ordering::Relaxed);
        super::notify::event(&self.path, super::notify::IN_MODIFY, false);
    }
}

impl Drop for InodeFile {
    fn drop(&mut self) {
        if self.written.load(core::sync::atomic::Ordering::Relaxed) {
            super::notify::event(&self.path, super::notify::IN_CLOSE_WRITE, false);
        }
    }
}

const SEEK_SET: u32 = 0;
const SEEK_CUR: u32 = 1;
const SEEK_END: u32 = 2;

impl File for InodeFile {
    fn read(&self, buf: &mut [u8], _nonblock: bool) -> FsResult<usize> {
        let mut off = self.offset.lock();
        let n = self.inode.read_at(*off, buf)?;
        *off += n as u64;
        Ok(n)
    }

    fn write(&self, data: &[u8], _nonblock: bool) -> FsResult<usize> {
        let mut off = self.offset.lock();
        if self.append {
            *off = self.inode.metadata().size;
        }
        let n = self.inode.write_at(*off, data)?;
        *off += n as u64;
        self.wrote();
        Ok(n)
    }

    fn pread(&self, buf: &mut [u8], off: u64) -> FsResult<usize> {
        self.inode.read_at(off, buf)
    }

    fn pwrite(&self, data: &[u8], off: u64) -> FsResult<usize> {
        let n = self.inode.write_at(off, data)?;
        self.wrote();
        Ok(n)
    }

    fn seek(&self, delta: i64, whence: u32) -> FsResult<u64> {
        let mut off = self.offset.lock();
        let base = match whence {
            SEEK_SET => 0,
            SEEK_CUR => *off as i64,
            SEEK_END => self.inode.metadata().size as i64,
            _ => return Err(Errno::EINVAL),
        };
        let new = base.checked_add(delta).filter(|&n| n >= 0).ok_or(Errno::EINVAL)?;
        *off = new as u64;
        Ok(new as u64)
    }

    fn kind(&self) -> Kind {
        self.inode.kind()
    }

    fn metadata(&self) -> Metadata {
        self.inode.metadata()
    }

    fn inode(&self) -> Option<Arc<dyn Inode>> {
        Some(self.inode.clone())
    }

    fn path(&self) -> Option<&str> {
        Some(&self.path)
    }

    fn getdents(&self) -> FsResult<Vec<super::DirEntry>> {
        self.inode.readdir()
    }

}

#[derive(Clone)]
struct Slot {
    file: Arc<OpenFile>,
    cloexec: bool,
}

pub const MAX_FDS: usize = 65536;

#[derive(Clone, Default)]
pub struct FdTable {
    slots: Vec<Option<Slot>>,
}

impl FdTable {
    /// Takes the lowest free fd at or above `min`.
    pub fn insert_from(&mut self, min: usize, file: Arc<OpenFile>, cloexec: bool) -> Result<usize, Errno> {
        let fd = (min..MAX_FDS).find(|&i| self.slots.get(i).is_none_or(Option::is_none)).ok_or(Errno::EMFILE)?;
        self.set(fd, file, cloexec);
        Ok(fd)
    }

    pub fn insert(&mut self, file: Arc<OpenFile>, cloexec: bool) -> Result<usize, Errno> {
        self.insert_from(0, file, cloexec)
    }

    /// Puts `file` at exactly `fd`, dropping whatever was there (dup2).
    pub fn set(&mut self, fd: usize, file: Arc<OpenFile>, cloexec: bool) {
        if self.slots.len() <= fd {
            self.slots.resize(fd + 1, None);
        }
        self.slots[fd] = Some(Slot { file, cloexec });
    }

    pub fn get(&self, fd: usize) -> Result<Arc<OpenFile>, Errno> {
        self.slots.get(fd).and_then(|s| s.as_ref()).map(|s| s.file.clone()).ok_or(Errno::EBADF)
    }

    pub fn remove(&mut self, fd: usize) -> Result<Arc<OpenFile>, Errno> {
        self.slots.get_mut(fd).and_then(Option::take).map(|s| s.file).ok_or(Errno::EBADF)
    }

    pub fn cloexec(&self, fd: usize) -> Result<bool, Errno> {
        self.slots.get(fd).and_then(|s| s.as_ref()).map(|s| s.cloexec).ok_or(Errno::EBADF)
    }

    /// What execve does to the table: every close on exec fd goes.
    pub fn close_on_exec(&mut self) {
        for slot in &mut self.slots {
            if slot.as_ref().is_some_and(|s| s.cloexec) {
                *slot = None;
            }
        }
    }

    pub fn set_cloexec(&mut self, fd: usize, on: bool) -> Result<(), Errno> {
        let slot = self.slots.get_mut(fd).and_then(|s| s.as_mut()).ok_or(Errno::EBADF)?;
        slot.cloexec = on;
        Ok(())
    }
}
